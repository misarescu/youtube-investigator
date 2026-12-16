import argparse
import json
import sqlite3
import sys
from pathlib import Path
from typing import get_args

from pydantic import ValidationError

from . import findings
from .analysis import AnalysisRequest
from .analysis import analyze as run_analyze
from .config import Settings, configure_logging
from .coordination import TaskRequest, coordinate
from .events import EventRequest, notify
from .events import events as run_events
from .ingestion import BatchIngestRequest, Investigator
from .maintenance import MaintenanceRequest, maintenance
from .monitor import MonitorRequest, monitor
from .operations import DiagnosticsRequest, diagnostics, measured
from .providers import Discovery
from .reports import AuditRequest, ExportRequest
from .reports import audit_citations as run_audit_citations
from .reports import export_evidence as run_export_evidence
from .results import ResultRequest, research_results
from .search import Match, WordMode
from .semantic import SemanticRequest
from .semantic import semantic_search as run_semantic_search
from .speakers import SpeakerRequest
from .speakers import speaker_turns as run_speaker_turns
from .worker import supervise
from .workflow import RunRequest, investigate

REQUESTS = {
    "maintenance": (MaintenanceRequest, maintenance),
    "diagnostics": (DiagnosticsRequest, lambda app, request: diagnostics(app.store, request)),
    "monitor": (MonitorRequest, monitor),
    "export-evidence": (
        ExportRequest,
        lambda app, request: run_export_evidence(app.store, request),
    ),
    "audit-citations": (AuditRequest, lambda app, request: run_audit_citations(app.store, request)),
    "events": (EventRequest, lambda app, request: run_events(app.store, request)),
    "notify": (EventRequest, lambda app, request: notify(app.store, request)),
    "semantic-search": (
        SemanticRequest,
        lambda app, request: run_semantic_search(app.store, request),
    ),
    "analyze": (AnalysisRequest, lambda app, request: run_analyze(app.store, request)),
    "speaker-turns": (SpeakerRequest, lambda app, request: run_speaker_turns(app.store, request)),
    "submit-finding": (
        findings.Finding,
        lambda app, request: findings.submit_finding(app.store, request, app.settings.agent_name),
    ),
    "review-finding": (
        findings.Review,
        lambda app, request: findings.review_finding(app.store, request, app.settings.agent_name),
    ),
    "findings": (findings.FindingQuery, lambda app, request: findings.findings(app.store, request)),
    "research-results": (ResultRequest, lambda app, request: research_results(app.store, request)),
    "investigate": (RunRequest, investigate),
    "ingest-batch": (BatchIngestRequest, lambda app, request: app.ingest_batch(request)),
    "coordinate": (
        TaskRequest,
        lambda app, request: coordinate(app.store, request, app.settings.agent_name),
    ),
}


def parser() -> argparse.ArgumentParser:
    root = argparse.ArgumentParser(
        prog="yt-investigator", description="Local YouTube evidence index"
    )
    commands = root.add_subparsers(dest="command", required=True)
    discover = commands.add_parser("discover")
    discover.add_argument("query", nargs="?")
    start = commands.add_parser("start-investigation", help="Save 1–20 queries without dispatch")
    start.add_argument("queries", nargs="+")
    start.add_argument("--daily-budget", type=int, default=10)
    start.add_argument("--page-size", type=int, default=10)
    for action in (discover, start):
        action.add_argument("--channel-id")
        action.add_argument("--published-after")
        action.add_argument("--published-before")
    resume = commands.add_parser("resume-investigation", help="Attempt one discovery page")
    status = commands.add_parser("investigation-status", help="Inspect progress and matching IDs")
    for action in (resume, status):
        action.add_argument("investigation_id")
    status.add_argument("--limit", type=int, default=20)
    status.add_argument("--offset", type=int, default=0)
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
    ingest.add_argument(
        "--languages", help="Comma-separated BCP-47 tags for mixed-language sources (e.g. fr,pl)"
    )
    ingest.add_argument("--duration", type=float)
    ingest.add_argument("--channel", help="Caller-supplied channel label (no 30-day API expiry)")
    ingest.add_argument("--title", help="Caller-supplied video title (no 30-day API expiry)")
    ingest.add_argument("--published-at", help="Caller-supplied ISO-8601 publication date/time")
    ingest.add_argument(
        "--enrich", action="store_true", help="Fetch channel and publication date from the provider"
    )
    ingest.add_argument(
        "--no-expiry",
        action="store_true",
        help="Opt out of automatic 30-day expiry on enriched local imports (never live captions)",
    )
    inventory = commands.add_parser("sources")
    languages = commands.add_parser("languages", help="Count active segments by language tag")
    languages.add_argument("--video")
    languages.add_argument("--source-id")
    for option in ("video", "source-id", "extraction-method", "added-after", "added-before"):
        inventory.add_argument("--" + option)
    for name in ("source", "refresh-source", "delete-source"):
        action = commands.add_parser(name)
        action.add_argument("source_id")
        if name == "delete-source":
            action.add_argument("--confirm", action="store_true")
    set_langs = commands.add_parser(
        "set-languages", help="Set multi-language BCP-47 tags on an existing source"
    )
    set_langs.add_argument("source_id")
    set_langs.add_argument("languages", nargs="+")
    expiry = commands.add_parser(
        "expire-sources", help="Preview expired IDs unless --apply is given"
    )
    expiry.add_argument("--apply", dest="dry_run", action="store_false")
    expiry.add_argument("--limit", type=int, default=100)
    submit = commands.add_parser("submit-job")
    submit.add_argument("video")
    submit.add_argument("file")
    submit.add_argument("--origin", required=True)
    submit.add_argument("--language")
    acquire = commands.add_parser("acquire-audio", help="Queue a rights-holder archive recording")
    acquire.add_argument("video")
    acquire.add_argument("--language")
    for action in (submit, acquire):
        action.add_argument("--priority", type=int, default=0)
    acquire.add_argument("--confirm", action="store_true", help="Confirm permission to transcribe")
    for name in ("job-status", "cancel-job", "retry-job"):
        commands.add_parser(name).add_argument("job_id")
    jobs = commands.add_parser("jobs")
    jobs.add_argument("--state")
    for action in (jobs, inventory, languages):
        action.add_argument("--limit", type=int, default=20)
        action.add_argument("--offset", type=int, default=0)
    commands.add_parser("worker").add_argument("--once", action="store_true")
    search = commands.add_parser("search")
    search.add_argument("query")
    search.add_argument(
        "--alternative",
        dest="alternatives",
        action="append",
        help="Also match this complete query or translation. Repeat as needed.",
    )
    search.add_argument(
        "--match",
        choices=get_args(Match),
        default="all",
        help="Require all or any query words in a segment",
    )
    search.add_argument(
        "--word-mode",
        choices=get_args(WordMode),
        default="exact",
        help="Match whole words, prefixes, substrings within unspaced text or common Romanian noun forms",
    )
    search.add_argument(
        "--accent-insensitive",
        action="store_true",
        help="Fold diacritics in romanian or substring word modes",
    )
    search.add_argument(
        "--case-sensitive",
        action="store_true",
        help="Match exact letter case (recommended for short acronyms like AI or IA)",
    )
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
    for name in REQUESTS:
        commands.add_parser(name).add_argument("request", help="JSON request or - for stdin")
    return root


def run(args: argparse.Namespace):
    settings = Settings()
    if settings.import_root is None and args.command in ("ingest", "ingest-batch"):
        settings.import_root = Path.cwd()
    app = Investigator(settings)
    params = vars(args).copy()
    command = params.pop("command")
    if command in REQUESTS:
        raw = sys.stdin.buffer.read(262145) if args.request == "-" else args.request.encode()
        if len(raw) > 262144:
            raise ValueError("Request exceeds 256 KiB")
        contract, operation = REQUESTS[command]
        payload = contract.model_validate_json(raw)
        if settings.audit_calls and command not in {"diagnostics", "maintenance"}:
            return measured(app.store, command, lambda: operation(app, payload))
        return operation(app, payload)
    match command:
        case "languages":
            return [item.model_dump() for item in app.sources.list_languages(**params)]
        case "sources":
            return [source.model_dump() for source in app.sources.list_sources(**params)]
        case "source":
            return app.sources.inspect(**params).model_dump()
        case "set-languages":
            return app.sources.set_languages(**params).model_dump()
        case "refresh-source":
            return app.refresh_source(**params).model_dump()
        case "delete-source":
            return app.sources.delete(**params).model_dump()
        case "expire-sources":
            return app.sources.expire(**params).model_dump()
        case "submit-job":
            return app.jobs.submit(**params).model_dump()
        case "acquire-audio":
            return app.jobs.acquire_audio(**params).model_dump()
        case "job-status":
            return app.jobs.status(**params).model_dump()
        case "jobs":
            return [job.model_dump() for job in app.jobs.list_jobs(**params)]
        case "cancel-job":
            return app.jobs.cancel(**params).model_dump()
        case "retry-job":
            return app.jobs.retry(**params).model_dump()
        case "worker":
            return supervise(app.jobs, **params)
        case "start-investigation":
            return app.investigations.start(**params).model_dump(mode="json")
        case "resume-investigation":
            return app.investigations.resume(**params).model_dump(mode="json")
        case "investigation-status":
            return app.investigations.status(**params).model_dump(mode="json")
        case "discover":
            if params.get("channel_id"):
                params["channel_id"] = app.provider.resolve_channel(params["channel_id"])
            return app.provider.search(Discovery(**params)).model_dump()
        case "metadata":
            return app.provider.metadata(args.video)
        case "tracks":
            return [t.model_dump() for t in app.provider.tracks(args.video)]
        case "comments":
            return app.provider.comments(**params).model_dump()
        case "ingest":
            if params.get("languages"):
                params["languages"] = [
                    tag.strip() for tag in params["languages"].split(",") if tag.strip()
                ]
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
                f"{e['loc']}: {e['msg'].removeprefix('Value error, ')}"
                for e in exc.errors(include_input=False)[:5]
            )
        print(
            json.dumps({"error": message, "retry_after": getattr(exc, "retry_after", None)}),
            file=sys.stderr,
        )
        return 2
    print(json.dumps(result, ensure_ascii=False, indent=2))
    return 0
