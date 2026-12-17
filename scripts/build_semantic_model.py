"""Build a validated local SEMANTIC_MODEL JSON file from aligned vectors or a local model."""

import argparse
import json
import sqlite3
from contextlib import closing
from pathlib import Path

from youtube_investigator.search import _fold, _words
from youtube_investigator.semantic import _load
from youtube_investigator.sources import ACTIVE, now


def _from_vec(paths: list[Path], max_words: int, precision: int) -> dict[str, list[float]]:
    vectors: dict[str, list[float]] = {}
    dimension = None
    per_file = max(1, max_words // len(paths))
    for path in paths:
        added = 0
        with path.open("r", encoding="utf-8") as stream:
            first = stream.readline().split()
            if len(first) != 2 or not first[0].isdigit() or not first[1].isdigit():
                stream.seek(0)
            for line in stream:
                if added >= per_file or len(vectors) >= max_words:
                    break
                parts = line.rstrip().split()
                if len(parts) < 2:
                    continue
                word = _fold(parts[0])
                tokens = _words(word)
                if not 1 <= len(tokens) <= 8 or " ".join(tokens) in vectors:
                    continue
                try:
                    coords = [round(float(x), precision) for x in parts[1:]]
                except ValueError:
                    continue
                if dimension is None:
                    dimension = len(coords)
                if len(coords) != dimension or not any(coords):
                    continue
                vectors[" ".join(tokens)] = coords
                added += 1
    return vectors


def _corpus_vocab(db_path: Path, max_words: int) -> list[str]:
    counts: dict[str, int] = {}
    # Read-only, and only sources still inside their retention window.
    with closing(sqlite3.connect(f"{db_path.absolute().as_uri()}?mode=ro", uri=True)) as db:
        for (text,) in db.execute(
            "SELECT p.text FROM passages p JOIN sources s ON s.id=p.source_id WHERE " + ACTIVE,
            (now().isoformat(timespec="microseconds"),),
        ):
            for word in _words(_fold(text)):
                if len(word) >= 2:
                    counts[word] = counts.get(word, 0) + 1
    return [
        word for word, _ in sorted(counts.items(), key=lambda item: (-item[1], item[0]))[:max_words]
    ]


def _from_sentence_transformer(
    model_name: str, words: list[str], precision: int
) -> dict[str, list[float]]:
    from sentence_transformers import SentenceTransformer

    model = SentenceTransformer(model_name)
    encoded = model.encode(words, normalize_embeddings=True, show_progress_bar=False)
    vectors = {}
    for word, vec in zip(words, encoded, strict=True):
        coords = [round(float(x), precision) for x in vec.tolist()]
        if any(coords):
            vectors[word] = coords
    return vectors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path, help="Output JSON file path")
    parser.add_argument("--name", required=True, help="Operator label for the semantic model")
    parser.add_argument("--revision", default="1", help="Model revision label")
    parser.add_argument(
        "--vec",
        nargs="+",
        type=Path,
        help="Aligned fastText/MUSE .vec files (e.g. wiki.multi.en.vec wiki.multi.ro.vec)",
    )
    parser.add_argument(
        "--sentence-transformer",
        help="Local or HuggingFace SentenceTransformer model (e.g. sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2)",
    )
    parser.add_argument(
        "--db",
        type=Path,
        help="Optional SQLite evidence DB to extract vocabulary from when using --sentence-transformer",
    )
    parser.add_argument(
        "--wordlist",
        type=Path,
        help="Optional newline-separated UTF-8 wordlist when using --sentence-transformer",
    )
    parser.add_argument(
        "--max-words", type=int, default=4000, help="Maximum vector entries (<= 50000)"
    )
    parser.add_argument("--precision", type=int, default=4, help="Decimal rounding places")
    args = parser.parse_args()

    if bool(args.vec) == bool(args.sentence_transformer):
        parser.error("Supply exactly one of --vec or --sentence-transformer")
    if args.vec:
        vectors = _from_vec(args.vec, args.max_words, args.precision)
    else:
        words: list[str] = []
        if args.db:
            words.extend(_corpus_vocab(args.db, args.max_words))
        if args.wordlist:
            words.extend(
                line.strip()
                for line in args.wordlist.read_text(encoding="utf-8").splitlines()
                if line.strip()
            )
        deduped = list(dict.fromkeys(" ".join(_words(_fold(w))) for w in words if _words(_fold(w))))
        if not deduped:
            parser.error("Provide --db and/or --wordlist with at least one word")
        vectors = _from_sentence_transformer(
            args.sentence_transformer, deduped[: args.max_words], args.precision
        )

    payload = {
        "name": args.name,
        "revision": args.revision,
        "vectors": vectors,
        "translations": {},
    }
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(
        json.dumps(payload, ensure_ascii=False, separators=(",", ":")), encoding="utf-8"
    )
    _, _, info = _load(args.output)
    print(json.dumps({"written": str(args.output), "entries": len(vectors), **info}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
