"""Check an authorized archive recording through MCP and the local worker, without uploads."""

import argparse
import asyncio
import json
import logging
import os
import sys
import tempfile
from datetime import UTC, datetime
from pathlib import Path
from typing import TextIO

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

from youtube_investigator.config import Settings
from youtube_investigator.evidence import source_url, video_id
from youtube_investigator.jobs import Jobs
from youtube_investigator.search import keywords
from youtube_investigator.storage import Store
from youtube_investigator.worker import supervise


async def run(work: Path, report: dict, errors: TextIO) -> None:
    video = video_id(os.environ["SMOKE_VIDEO_ID"])
    term = os.environ["SMOKE_TERM"]
    keywords(term)
    settings = Settings(evidence_db=work / "smoke.sqlite3", import_root=None)
    if not settings.audio_archive_root or not Path(settings.whisper_model).is_dir():
        raise ValueError("Missing archive or local model")
    server = StdioServerParameters(
        command=sys.executable,
        args=[str(Path(__file__).resolve().parents[1] / "server.py")],
        env={
            "EVIDENCE_DB": str(settings.evidence_db),
            "AUDIO_ARCHIVE_ROOT": str(settings.audio_archive_root),
            "WHISPER_MODEL": settings.whisper_model,
            "MAX_MEDIA_BYTES": str(settings.max_media_bytes),
            "MAX_MEDIA_SECONDS": str(settings.max_media_seconds),
        },
    )
    report["step"] = "initialize"
    async with (
        stdio_client(server, errlog=errors) as (read, write),
        ClientSession(read, write) as session,
    ):
        await session.initialize()

        async def call(tool, **params):
            report["step"] = tool
            reply = await session.call_tool(tool, params)
            if reply.isError or reply.structuredContent is None:
                raise RuntimeError("Tool failed")
            data = reply.structuredContent
            return data.get("result", data)

        job = await call(
            "acquire_audio", video=video, confirm=True, language=os.getenv("SMOKE_LANGUAGE")
        )
        report["step"] = "worker"
        supervise(Jobs(Store(settings=settings)), once=True)
        result = await call("job_status", job_id=job["job_id"])
        if result["state"] != "completed" or not result["source_id"]:
            raise RuntimeError("Transcription failed")
        sid = result["source_id"]
        source = await call("get_source", source_id=sid)
        hits = await call("find_evidence", query=term, source_id=sid, limit=1)
        hit = hits[0]
        citation = await call("get_evidence", evidence_id=hit["evidence_id"])
        if not (
            hit == citation
            and hit["video_id"] == video
            and hit["source_id"] == sid
            and hit["verification_status"] == "unverified"
            and hit["acquisition"] == source["acquisition"]
            and hit["acquisition"]["method"] == "owner_archive"
            and hit["timestamp_url"] == f"{source_url(video)}&t={int(hit['start'])}s"
        ):
            raise RuntimeError("Citation mismatch")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--confirm", action="store_true", required=True, help="Confirm permission")
    parser.parse_args()
    logging.disable(logging.CRITICAL)
    report = {"date": datetime.now(UTC).date().isoformat(), "step": "configuration"}
    try:
        with tempfile.TemporaryDirectory() as work, open(os.devnull, "w") as errors:
            asyncio.run(run(Path(work), report, errors))
    except Exception:  # noqa: BLE001
        # Never echo client payloads, identifiers, paths, search terms or transcript text.
        print(json.dumps({**report, "outcome": "failed"}), file=sys.stderr)
        return 1
    print(json.dumps({"date": report["date"], "outcome": "passed"}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
