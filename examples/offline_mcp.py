"""Run a real stdio client against an isolated, credential-free server."""

import asyncio
import json
import sys
import tempfile
from pathlib import Path

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client


async def demo() -> None:
    with tempfile.TemporaryDirectory() as work:
        params = StdioServerParameters(
            command=sys.executable,
            args=[str(Path(__file__).resolve().parents[1] / "server.py")],
            env={"YOUTUBE_PROVIDER": "fixture", "EVIDENCE_DB": str(Path(work) / "demo.sqlite3")},
        )
        async with stdio_client(params) as (read, write), ClientSession(read, write) as session:
            await session.initialize()

            async def call(tool: str, **arguments):
                reply = await session.call_tool(tool, arguments)
                if reply.isError or reply.structuredContent is None:
                    raise RuntimeError(f"{tool} failed: {reply.content}")
                data = reply.structuredContent
                return data.get("result", data)

            # Keep each query's page token independent and merge results by canonical ID.
            videos = {}
            for query in ("revenue", "fictional hearing"):
                page = await call("search_videos", query=query)
                videos.update({v["video_id"]: v for v in page["videos"]})
            video = next(iter(videos))
            metadata = await call("get_video_metadata", video=video)
            tracks = await call("list_caption_tracks", video=video)
            receipt = await call(
                "ingest_video",
                video=video,
                track_id=tracks[0]["track_id"],
                origin="Synthetic demo only",
                enrich=True,
            )
            hits = await call("search_transcripts", query="revenue", source_id=receipt["source_id"])
            evidence = await call("get_evidence", evidence_id=hits[0]["evidence_id"])
            context = await call("get_context", source_id=receipt["source_id"], start=10, end=25)
            print(
                json.dumps(
                    {"metadata": metadata, "evidence": evidence, "context_segments": len(context)},
                    indent=2,
                )
            )


if __name__ == "__main__":
    asyncio.run(demo())
