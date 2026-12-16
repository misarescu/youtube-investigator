import argparse
import json
import sqlite3
import sys
from pathlib import Path

from pydantic import ValidationError

from .config import Settings, configure_logging
from .ingestion import Investigator
from .providers import Discovery


def parser() -> argparse.ArgumentParser:
    root = argparse.ArgumentParser(
        prog="yt-investigator", description="Local YouTube evidence index"
    )
    commands = root.add_subparsers(dest="command", required=True)
    discover = commands.add_parser("discover")
    discover.add_argument("query", nargs="?")
    discover.add_argument("--channel-id")
    discover.add_argument("--published-after")
    discover.add_argument("--published-before")
    comments = commands.add_parser("comments")
    for action in (discover, comments):
        action.add_argument("--page-token")
        action.add_argument("--limit", type=int, default=10)
    ingest = commands.add_parser("ingest")
    for action in (
        commands.add_parser("metadata"),
        commands.add_parser("tracks"),
        comments,
        ingest,
    ):
        action.add_argument("video")
    ingest.add_argument("file", nargs="?")
    ingest.add_argument("--track-id")
    ingest.add_argument("--origin", required=True)
    ingest.add_argument("--language")
    ingest.add_argument("--duration", type=float)
    ingest.add_argument("--enrich", action="store_true")
    search = commands.add_parser("search")
    search.add_argument("query")
    for key in ("video", "source-id", "channel", "language"):
        search.add_argument("--" + key)
    context = commands.add_parser("context")
    transcript = commands.add_parser("transcript")
    for action in (context, transcript):
        action.add_argument("source_id")
    for key in ("start", "end"):
        context.add_argument(key, type=float)
    for action in (search, context, transcript):
        action.add_argument("--limit", type=int, default=20 if action is search else 100)
        action.add_argument("--offset", type=int, default=0)
    commands.add_parser("evidence").add_argument("evidence_id")
    return root


def run(args: argparse.Namespace):
    settings = Settings()
    if settings.import_root is None:
        settings.import_root = Path.cwd()
    app = Investigator(settings)
    params = vars(args).copy()
    command = params.pop("command")
    match command:
        case "discover":
            return app.provider.search(Discovery(**params)).model_dump()
        case "metadata":
            return app.provider.metadata(args.video)
        case "tracks":
            return [t.model_dump() for t in app.provider.tracks(args.video)]
        case "comments":
            return app.provider.comments(**params).model_dump()
        case "ingest":
            return app.ingest(**params).model_dump()
        case "search":
            return app.store.search(**params)
        case "context":
            return app.store.context(**params)
        case "transcript":
            return app.store.transcript(**params)
        case "evidence":
            result = app.store.lookup(args.evidence_id)
            if result is None:
                raise ValueError("Evidence not found")
            return result
    raise ValueError("Unknown command")


def main():
    configure_logging()
    try:
        result = run(parser().parse_args())
    except (ValueError, RuntimeError, sqlite3.Error) as exc:
        message = str(exc)
        if isinstance(exc, ValidationError):
            message = " | ".join(
                f"{e['loc']}: {e['msg']}" for e in exc.errors(include_input=False)[:5]
            )
        print(
            json.dumps({"error": message, "retry_after": getattr(exc, "retry_after", None)}),
            file=sys.stderr,
        )
        return 2
    print(json.dumps(result, ensure_ascii=False, indent=2))
    return 0
