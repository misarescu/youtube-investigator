"""Bounded, citation-only snapshots. Never persist a second copy of evidence."""

import json
import time
from collections import Counter
from contextlib import closing
from typing import Annotated, Literal
from uuid import uuid4

from pydantic import BaseModel, ConfigDict, Field, model_validator

from .evidence import Language, Limit, Offset, SourceId, video_id
from .operations import savings
from .search import (
    AccentInsensitive,
    Alternatives,
    CaseSensitive,
    MatchOption,
    WordModeOption,
    acronym_warnings,
)
from .storage import Store

SCHEMA = (
    """CREATE TABLE result_sets(
        id TEXT PRIMARY KEY, expires REAL NOT NULL, citations TEXT NOT NULL, partial INTEGER NOT NULL)""",
    "CREATE INDEX results_expiry ON result_sets(expires)",
)
SetId = Annotated[str, Field(pattern=r"^[a-f0-9]{32}$")]
Citation = Annotated[str, Field(pattern=r"^[0-9a-f]{64}:[1-9][0-9]{0,8}$")]
Format = Literal["compact", "standard", "full"]


class ResultRequest(BaseModel):
    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True)
    query: str | None = Field(None, max_length=1024)
    alternatives: Alternatives | None = None
    word_mode: WordModeOption = "exact"
    match: MatchOption = "all"
    accent_insensitive: AccentInsensitive = False
    case_sensitive: CaseSensitive = False
    evidence_ids: list[Citation] | None = Field(None, min_length=1, max_length=100)
    set_id: SetId | None = None
    operation: Literal["union", "intersection", "exclude"] | None = None
    other_id: SetId | None = None
    video: str | None = Field(None, max_length=2048)
    source_id: SourceId | None = None
    channel: str | None = Field(None, max_length=256)
    language: Language | None = None
    sort: Literal["rank", "time", "publication", "channel"] = "rank"
    group_by: Literal["channel", "video_id", "language"] | None = None
    format: Format = "compact"
    limit: Limit = 20
    offset: Offset = 0
    save: bool = False
    max_bytes: int = Field(262144, ge=512, le=2097152)
    max_tokens: int | None = Field(None, ge=128, le=524288)

    @model_validator(mode="after")
    def check_inputs(self):
        if sum(value is not None for value in (self.query, self.set_id, self.evidence_ids)) != 1:
            raise ValueError("Supply query, set_id or evidence_ids")
        if bool(self.operation) != bool(self.other_id):
            raise ValueError("Supply operation and other_id together")
        if self.query is None and (
            self.alternatives is not None
            or self.word_mode != "exact"
            or self.match != "all"
            or self.accent_insensitive
            or self.case_sensitive
        ):
            raise ValueError("Search controls require query")
        if self.video is not None:
            self.video = video_id(self.video)
        return self


def size(value: object) -> int:
    return len(json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode())


def save_set(store: Store, ids: list[str], partial: bool = False) -> str:
    if len(ids) > 1000:
        raise ValueError("Result set exceeds 1000 citations; narrow the filters")
    key = uuid4().hex
    with closing(store.connect()) as db, db:
        db.execute("BEGIN IMMEDIATE")
        now = time.time()
        db.execute("DELETE FROM result_sets WHERE expires<=?", (now,))
        if db.execute("SELECT count(*) FROM result_sets").fetchone()[0] >= 10000:
            raise ValueError("Result set capacity reached")
        db.execute(
            "INSERT INTO result_sets VALUES(?,?,?,?)", (key, now + 86400, json.dumps(ids), partial)
        )
    return key


def load_set(store: Store, key: str) -> tuple[list[str], bool]:
    with closing(store.connect()) as db:
        row = db.execute(
            "SELECT citations,partial FROM result_sets WHERE id=? AND expires>?", (key, time.time())
        ).fetchone()
        if row is None:
            raise ValueError("Result set unavailable or expired")
        return json.loads(row["citations"]), bool(row["partial"])


def render(rows: list[dict], mode: Format) -> dict:
    if mode == "full":
        return {"items": rows}
    if mode == "standard":
        fields = (
            "evidence_id",
            "video_id",
            "text",
            "start",
            "end",
            "timestamp_url",
            "speaker",
            "language",
            "origin",
            "extraction_method",
        )
        return {"items": [{key: row[key] for key in fields} for row in rows]}
    sources = {}
    videos = []
    items = []
    for row in rows:
        index = sources.get(row["source_id"])
        if index is None:
            index = len(sources)
            sources[row["source_id"]] = index
            videos.append(row["video_id"])
        items.append(
            [
                index,
                int(row["evidence_id"].split(":")[1]),
                row["start"],
                row["end"],
                row["text"],
                f"https://youtu.be/{row['video_id']}?t={int(row['start'])}",
            ]
        )
    return {
        "sources": list(sources),
        "videos": videos,
        "columns": ["source_index", "ordinal", "start", "end", "text", "url"],
        "items": items,
    }


def page(
    rows: list[dict],
    request: ResultRequest,
    truncated: bool,
    key: str | None,
    *,
    is_query_search: bool = False,
) -> dict:
    budget = min(
        request.max_bytes, 4 * request.max_tokens if request.max_tokens else request.max_bytes
    )
    meta = {
        "format": request.format,
        "total": len(rows),
        "truncated": truncated,
        "verification_status": "unverified",
    }
    if key:
        meta["set_id"] = key
    if request.group_by:
        counts = Counter(row[request.group_by] for row in rows)
        meta["groups"] = list(counts.items())
    start = request.offset
    candidates = rows[start : start + request.limit]

    def build(count: int) -> dict:
        end = start + count
        next_offset = end if end < len(rows) else None
        return {
            **meta,
            "partial": (next_offset is not None) or (is_query_search and truncated),
            "next_offset": next_offset,
            **render(candidates[:count], request.format),
        }

    # Fast path: most pages fit within budget on the first check without binary search.
    full_page = build(len(candidates))
    if size(full_page) <= budget:
        best = full_page
    else:
        low, high = 0, len(candidates) - 1
        best = None
        while low <= high:
            count = (low + high) // 2
            result = build(count)
            if size(result) <= budget:
                best = result
                low = count + 1
            else:
                high = count - 1
    if best is None or (candidates and not best["items"]):
        raise ValueError("Increase response budget to fit metadata and one complete passage")
    if savings.get() is not None and request.format != "full":
        saved = size(render(candidates[: len(best["items"])], "full")) - size(
            render(candidates[: len(best["items"])], request.format)
        )
        savings.set(saved)
    return best


def _matches_language(row: dict, language: str) -> bool:
    prefix = language.lower() + "-"
    primary = row.get("language")
    if primary and (primary.lower() + "-").startswith(prefix):
        return True
    langs = row.get("languages") or []
    return any((tag.lower() + "-").startswith(prefix) for tag in langs)


def research_results(
    store: Store,
    request: ResultRequest,
    *,
    videos: list[str] | None = None,
    reuse_set_id: str | None = None,
) -> dict:
    truncated = False
    warnings: list[str] = []
    if request.query is not None:
        if not request.query.strip():
            raise ValueError("Search query cannot be empty. Provide at least one word to search.")
        hits = store.search_window(
            request.query,
            videos=videos,
            video=request.video,
            source_id=request.source_id,
            language=request.language,
            channel=request.channel,
            alternatives=request.alternatives,
            match=request.match,
            word_mode=request.word_mode,
            accent_insensitive=request.accent_insensitive,
            case_sensitive=request.case_sensitive,
        )
        ids = [row["evidence_id"] for row in hits[:100]]
        truncated = len(hits) > 100
        warnings = acronym_warnings(
            request.query, request.alternatives, case_sensitive=request.case_sensitive
        )
    elif request.set_id:
        ids, truncated = load_set(store, request.set_id)
    else:
        ids = list(dict.fromkeys(request.evidence_ids or []))
    if request.other_id:
        other, incomplete = load_set(store, request.other_id)
        truncated = truncated or incomplete
        membership = set(other)
        if request.operation == "union":
            ids = list(dict.fromkeys([*ids, *other]))
        else:
            ids = [
                key for key in ids if (key in membership) == (request.operation == "intersection")
            ]
    rows = hits[:100] if request.query and not request.other_id else store.resolve(ids)
    if not request.query or request.other_id:
        for field in ("video", "source_id", "channel"):
            value = getattr(request, field)
            if value is not None:
                rows = [row for row in rows if row[field] == value]
        if request.language:
            rows = [row for row in rows if _matches_language(row, request.language)]
    if request.sort == "time":
        rows.sort(
            key=lambda row: (row["video_id"], row["start"], int(row["evidence_id"].split(":")[1]))
        )
    elif request.sort == "publication":
        rows.sort(key=lambda row: row["published_at"] or "", reverse=True)
    elif request.sort == "channel":
        rows.sort(key=lambda row: row["channel"] or "")
    result = page(
        rows,
        request,
        truncated,
        "0" * 32 if request.save else None,
        is_query_search=bool(request.query and not request.other_id),
    )
    if request.save:
        final_ids = [row["evidence_id"] for row in rows]
        reused = None
        if reuse_set_id:
            try:
                existing_ids, existing_truncated = load_set(store, reuse_set_id)
                if existing_ids == final_ids and existing_truncated == truncated:
                    reused = reuse_set_id
            except ValueError:
                reused = None
        result["set_id"] = reused or save_set(store, final_ids, truncated)
    if warnings:
        result["warnings"] = warnings
    return result
