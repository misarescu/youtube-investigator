"""Check or regenerate the raw YouTube panel parity fixtures from the Python parser."""

import argparse
import json
import sys
from pathlib import Path

from youtube_investigator.parsers import parse_document

FIXTURES = Path(__file__).resolve().parents[1] / "tests" / "fixtures" / "raw_panel"


def expected(path: Path) -> dict:
    rows, chapters = parse_document(path.read_bytes(), "txt")
    return {
        "segments": [row.model_dump(mode="json", exclude_none=True) for row in rows],
        "chapters": [chapter.model_dump(mode="json") for chapter in chapters],
    }


def render(path: Path) -> str:
    return json.dumps(expected(path), ensure_ascii=False, indent=2) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true", help="rewrite *.expected.json files")
    args = parser.parse_args()
    stale = []
    for source in sorted(FIXTURES.glob("*.txt")):
        target = source.with_suffix(".expected.json")
        body = render(source)
        if args.write:
            target.write_text(body, encoding="utf-8")
        elif not target.is_file() or target.read_text(encoding="utf-8") != body:
            stale.append(target.name)
    if stale:
        print(f"Stale raw panel fixtures: {', '.join(stale)}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
