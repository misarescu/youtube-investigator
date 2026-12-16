"""Opt-in, redacted MCP smoke check. No arguments prints the live quota estimate."""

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
from pydantic import BaseModel, ConfigDict, Field

from youtube_investigator.evidence import Language, source_url
from youtube_investigator.providers import ChannelId, TrackId
from youtube_investigator.search import keywords


class Target(BaseModel):
    model_config = ConfigDict(hide_input_in_errors=True, str_strip_whitespace=True)
    channel_id: ChannelId
    video_id: str = Field(pattern=r"^[a-zA-Z0-9_-]{11}$")
    query: str = Field(min_length=1, max_length=256)
    track_id: TrackId
    language: Language
    term: str = Field(min_length=1, max_length=1024)


def check(condition: bool) -> None:
    if not condition:
        raise RuntimeError("Smoke check failed")


async def verify(session: ClientSession, target: Target, report: dict) -> None:
    async def call(tool, **params):
        report["step"] = tool
        reply = await session.call_tool(tool, params)
        check(not reply.isError and reply.structuredContent is not None)
        data = reply.structuredContent
        return data.get("result", data)

    plan = await call(
        "start_investigation",
        queries=[target.query],
        daily_budget=1,
        channel_id=target.channel_id,
        page_size=20,
    )
    page = await call("resume_investigation", investigation_id=plan["investigation_id"])
    video = target.video_id
    check(page["provider"] == report["provider"] and page["spent"] == 1)
    check(any(v["video_id"] == video for v in page["videos"]))
    meta = await call("get_video_metadata", video=video)
    check(meta["id"] == video and meta["snippet"]["channelId"] == target.channel_id)
    tracks = await call("list_caption_tracks", video=video)
    check(
        any(t["track_id"] == target.track_id and t["language"] == target.language for t in tracks)
    )
    args = {
        "video": video,
        "track_id": target.track_id,
        "origin": "Synthetic smoke" if report["provider"] == "fixture" else "Authorized smoke",
    }
    first = await call("ingest_video", **args)
    check(not first["duplicate"] and first["segments"] > 0)
    sid = first["source_id"]
    hits = await call("find_evidence", query=target.term, source_id=sid, limit=1)
    check(len(hits) == 1)
    hit = hits[0]
    citation = await call("get_evidence", evidence_id=hit["evidence_id"])
    check(
        citation == hit
        and citation["video_id"] == video
        and citation["source_id"] == sid
        and citation["language"] == target.language
        and citation["track_id"] == target.track_id
        and citation["verification_status"] == "unverified"
        and 0 <= citation["start"] < citation["end"]
        and citation["timestamp_url"] == f"{source_url(video)}&t={int(citation['start'])}s"
    )
    ordinal = int(citation["evidence_id"].split(":")[1])
    check(await call("get_transcript", source_id=sid, offset=ordinal - 1, limit=1) == hits)
    repeat = await call("ingest_video", **args)
    # Reacquiring identical live captions renews their deadlines without changing evidence.
    source = await call("get_source", source_id=sid)
    for field in ("refresh_after", "expires_at"):
        check(repeat[field] == source[field])
        if report["provider"] == "youtube":
            check(first[field] <= repeat[field])
        else:
            check(first[field] is None and repeat[field] is None)
    check(
        repeat
        == {
            **first,
            "duplicate": True,
            "refresh_after": source["refresh_after"],
            "expires_at": source["expires_at"],
        }
    )
    check(await call("get_evidence", evidence_id=hit["evidence_id"]) == hit)
    tail = await call("get_transcript", source_id=sid, offset=first["segments"] - 1, limit=2)
    check(len(tail) == 1 and tail[0]["evidence_id"] == f"{sid}:{first['segments']}")


async def run(live: bool, report: dict, errors: TextIO) -> None:
    with tempfile.TemporaryDirectory() as work:
        env = {
            "YOUTUBE_PROVIDER": report["provider"],
            "EVIDENCE_DB": str(Path(work) / "smoke.sqlite3"),
        }
        if live:
            target = Target(
                **{field: os.environ["SMOKE_" + field.upper()] for field in Target.model_fields}
            )
            keywords(target.term)
            for name in ("YOUTUBE_API_KEY", "YOUTUBE_OAUTH_TOKEN"):
                check(bool(os.environ.get(name, "").strip()))
                env[name] = os.environ[name]
        else:
            target = Target(
                channel_id="UC" + "0" * 22,
                video_id="abcdefghijk",
                query="revenue",
                track_id="demo-en",
                language="en",
                term="revenue",
            )
        report["step"] = "initialize"
        params = StdioServerParameters(
            command=sys.executable,
            args=[str(Path(__file__).resolve().parents[1] / "server.py")],
            env=env,
        )
        async with (
            stdio_client(params, errlog=errors) as (read, write),
            ClientSession(read, write) as session,
        ):
            await session.initialize()
            await verify(session, target, report)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--live", action="store_true", help="Use the authorized target from SMOKE_* variables"
    )
    mode.add_argument("--fixture", action="store_true", help="Use the synthetic video offline")
    args = parser.parse_args()
    # search.list has a dedicated bucket. videos.list + 3 captions.list + 2 captions.download.
    if not args.live and not args.fixture:
        print(json.dumps({"live_search_calls": 1, "other_units": 1 + 3 * 50 + 2 * 200}))
        return 0
    report = {
        "provider": "youtube" if args.live else "fixture",
        "date": datetime.now(UTC).date().isoformat(),
        "step": "configuration",
    }
    logging.disable(logging.CRITICAL)
    try:
        with open(os.devnull, "w") as errors:
            asyncio.run(run(args.live, report, errors))
    except Exception:  # noqa: BLE001
        # Never echo exception groups, client payloads, identifiers, queries or source text.
        print(json.dumps({**report, "outcome": "failed"}), file=sys.stderr)
        return 1
    del report["step"]
    print(json.dumps({**report, "outcome": "passed"}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
