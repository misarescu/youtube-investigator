"""Optional, request-local phrase embeddings over active evidence."""

import hashlib
import json
import math
from pathlib import Path
from threading import Lock
from typing import Annotated, Literal

from pydantic import BaseModel, ConfigDict, Field

from . import sources
from .evidence import Language, Limit, SourceId, video_id
from .imports import read_import
from .search import _fold, _words, keywords, language_condition
from .storage import Store

Phrase = Annotated[str, Field(min_length=1, max_length=256, pattern=r"\S")]
Vector = Annotated[list[float], Field(min_length=1, max_length=1024)]
Tokens = tuple[str, ...]


class SemanticRequest(BaseModel):
    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True, strict=True)
    query: str = Field(max_length=1024)
    mode: Literal["semantic", "hybrid"] = "hybrid"
    translate_to: Language | None = None
    rerank: bool = False
    video: str | None = Field(None, max_length=2048)
    source_id: SourceId | None = None
    language: Language | None = None
    candidate_limit: int = Field(250, ge=1, le=500)
    limit: Limit = 20


class _Model(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True, allow_inf_nan=False)
    name: Phrase
    revision: Phrase
    vectors: dict[Phrase, Vector] = Field(min_length=1, max_length=50000)
    translations: dict[Phrase, dict[Language, Phrase]] = Field(
        default_factory=dict, max_length=10000
    )


def _tokens(text: str) -> Tokens:
    return tuple(_words(_fold(text)))


def _unique(pairs: list[tuple]) -> dict:
    values = dict(pairs)
    if len(values) != len(pairs):
        raise ValueError("Duplicate key")
    return values


def _unit(values: list[float]) -> list[float] | None:
    norm = math.hypot(*values)
    if not math.isfinite(norm):
        raise ValueError("Invalid norm")
    return [v / norm for v in values] if norm else None


# The parsed model, kept until its file changes. Parsing up to 16 MiB of JSON for
# every search would let a caller spend seconds of processor time per request.
_loaded: dict[tuple, tuple] = {}
_loaded_lock = Lock()


def _load(path: Path | None):
    if path is None:
        raise ValueError(
            "Semantic search disabled. Configure SEMANTIC_MODEL with a local vector JSON file (see docs/semantic.md)."
        )
    try:
        stat = path.stat()
        stamp = (str(path), stat.st_dev, stat.st_ino, stat.st_size, stat.st_mtime_ns)
        with _loaded_lock:
            if stamp in _loaded:
                vectors, translations, info = _loaded[stamp]
                return vectors, translations, dict(info)
        data = read_import(path.parent, path.name, 16 * 1024**2)
        model = _Model.model_validate(json.loads(data.decode(), object_pairs_hook=_unique))
        dimension = len(next(iter(model.vectors.values())))
        vectors = {}
        for phrase, vector in model.vectors.items():
            key = _tokens(phrase)
            unit = _unit(vector)
            if not 1 <= len(key) <= 8 or key in vectors or len(vector) != dimension or not unit:
                raise ValueError("Invalid phrase vector")
            vectors[key] = unit
        translations = {}
        for phrase, targets in model.translations.items():
            for tag, text in targets.items():
                pair = (_tokens(phrase), tag.lower())
                if not pair[0] or not _tokens(text) or pair in translations:
                    raise ValueError("Invalid translation")
                translations[pair] = text
    except (ValueError, OSError, RecursionError, OverflowError):
        raise ValueError("Invalid or unreadable SEMANTIC_MODEL. Check format and bounds") from None
    info = {
        "name": model.name,
        "revision": model.revision,
        "sha256": hashlib.sha256(data).hexdigest(),
        "dimensions": dimension,
    }
    with _loaded_lock:
        _loaded.clear()
        _loaded[stamp] = (vectors, translations, info)
    return vectors, translations, dict(info)


def _embed(words: Tokens, vectors: dict[Tokens, Vector], width: int) -> list[float] | None:
    seen = set()
    i = 0
    while i < len(words):
        for size in range(min(width, len(words) - i), 0, -1):
            phrase = words[i : i + size]
            if phrase in vectors:
                seen.add(phrase)
                i += size
                break
        else:
            i += 1
    if not seen:
        return None
    return _unit([math.fsum(col) for col in zip(*(vectors[key] for key in sorted(seen)))])


def _candidates(store: Store, request: SemanticRequest, expression: str):
    filters = [sources.ACTIVE]
    params = []
    if request.source_id:
        filters.append("p.source_id=?")
        params.append(request.source_id)
    if request.video is not None:
        filters.append("s.video=?")
        params.append(video_id(request.video))
    if request.language:
        lang_sql, lang_params = language_condition(request.language)
        filters.append(lang_sql)
        params.extend(lang_params)
    with store.read() as db:
        stamp = sources.read_snapshot(db, request.source_id)
        if not db.in_transaction:
            db.execute("BEGIN")
        rows = db.execute(
            """SELECT p.id,p.source_id,p.ordinal,p.text FROM passages p
            JOIN sources s ON s.id=p.source_id WHERE """
            + " AND ".join(filters)
            + " ORDER BY p.id LIMIT ?",
            [stamp, *params, request.candidate_limit + 1],
        ).fetchall()
        partial = len(rows) > request.candidate_limit
        if partial:
            rows.pop()
        ranks = {}
        if rows and request.mode == "hybrid":
            marks = ",".join("?" for _ in rows)
            hits = db.execute(
                f"""SELECT rowid FROM transcript_fts WHERE transcript_fts MATCH ?
                AND rowid IN ({marks}) ORDER BY bm25(transcript_fts),rowid""",
                [expression, *(row["id"] for row in rows)],
            )
            ranks = {hit[0]: rank for rank, hit in enumerate(hits, 1)}
    return rows, ranks, partial


def semantic_search(store: Store, request: SemanticRequest) -> dict:
    """Rank active passages without persisting vectors or altering the source record."""
    if not request.query.strip():
        raise ValueError("Search query cannot be empty. Provide at least one word to search.")
    vectors, translations, model = _load(store.settings.semantic_model)
    width = max(map(len, vectors))
    queries = [_tokens(request.query)]
    translation = None
    if request.translate_to:
        text = translations.get((queries[0], request.translate_to.lower()))
        if not text:
            raise ValueError("No dictionary translation for this query and target language")
        translation = {"language": request.translate_to, "text": text, "method": "query_dictionary"}
        queries.append(_tokens(text))
    alternatives = [translation["text"]] if translation else None
    expression = keywords(request.query, "any", alternatives=alternatives)
    embeddings = [v for q in queries if (v := _embed(q, vectors, width))]
    if not embeddings:
        raise ValueError("Query has no usable embedding in SEMANTIC_MODEL")
    rows, lexical, partial = _candidates(store, request, expression)
    items = {}
    positive = {}
    for row in rows:
        key = row["id"]
        words = _tokens(row["text"])
        passage = _embed(words, vectors, width)
        cosine = None
        if passage:
            cosine = max(math.fsum(x * y for x, y in zip(q, passage)) for q in embeddings)
            cosine = max(-1.0, min(1.0, cosine))
            if cosine > 0:
                positive[key] = cosine
        if key not in positive and key not in lexical:
            continue
        coverage = None
        if request.rerank:
            terms = set(words)
            coverage = max(len(terms.intersection(q)) / len(set(q)) for q in queries)
        items[key] = {
            "cosine": cosine,
            "lexical_rank": lexical.get(key),
            "semantic_rank": None,
            "rrf": None,
            "rerank_score": coverage,
        }
    for rank, key in enumerate(sorted(positive, key=positive.get, reverse=True), 1):
        items[key]["semantic_rank"] = rank
    if request.mode == "hybrid":
        for item in items.values():
            ranks = (item["lexical_rank"], item["semantic_rank"])
            item["rrf"] = sum(1 / (60 + rank) for rank in ranks if rank)
    score = "rrf" if request.mode == "hybrid" else "cosine"
    ordered = sorted(
        items, key=lambda k: (items[k]["rerank_score"] or 0, items[k][score]), reverse=True
    )
    ids = {row["id"]: f"{row['source_id']}:{row['ordinal']}" for row in rows}
    winners = ordered[: request.limit]
    evidence = store.resolve([ids[key] for key in winners])
    return {
        "model": model,
        "mode": request.mode,
        "embedding": "longest_phrase_unit_mean_v1",
        "fusion": "bm25_any_cosine_rrf_60" if request.mode == "hybrid" else None,
        "reranker": "query_word_coverage" if request.rerank else None,
        "query": request.query,
        "query_translation": translation,
        "candidates": len(rows),
        "partial": partial,
        "total": len(items),
        "items": [
            {"evidence": hit, **items[key]} for key, hit in zip(winners, evidence, strict=True)
        ],
    }
