"""Offline synthetic read benchmark. See docs/benchmark.md for methodology."""

import argparse
import asyncio
import json
import math
import multiprocessing
import os
import platform
import sqlite3
import sys
import tempfile
import threading
from collections import Counter
from collections.abc import Awaitable, Callable
from concurrent.futures import ProcessPoolExecutor, ThreadPoolExecutor
from dataclasses import dataclass
from datetime import timedelta
from importlib.metadata import version
from pathlib import Path
from statistics import mean
from time import perf_counter

from youtube_investigator.config import Settings
from youtube_investigator.evidence import Provenance, Segment
from youtube_investigator.storage import Store

LIMIT = 5
TIMEOUT = 300
Targets = list[tuple[int, str]]
Request = Callable[[str, dict], Awaitable[dict]]
Run = dict[str, list["Sample"]]


def seed(db: Path, videos: int, passages: int) -> list[str]:
    store = Store(db)
    provenance = Provenance(origin="Synthetic swarm benchmark", extraction_method="fixture")
    sources = []
    for i in range(videos):
        rows = [
            Segment(
                start=j * 3,
                end=j * 3 + 3,
                text=f"Synthetic record{i} item{j} {'budget' if j % 10 == 0 else 'minutes'}",
            )
            for j in range(passages)
        ]
        receipt = store.save(f"syn{i:08d}", rows, provenance)
        if receipt.duplicate or receipt.segments != passages:
            raise RuntimeError("Unexpected synthetic ingest receipt")
        sources.append(receipt.source_id)
    return sources


@dataclass
class Sample:
    start: float
    end: float
    error: str | None
    size: int | None


def summarize(samples: list[Sample]) -> dict:
    elapsed = max(s.end for s in samples) - min(s.start for s in samples)
    times = sorted((s.end - s.start) * 1000 for s in samples if not s.error)
    sizes = [s.size for s in samples if s.size is not None]

    def percentile(p: int) -> float | None:
        return round(times[math.ceil(p * len(times) / 100) - 1], 3) if times else None

    return {
        "attempts": len(samples),
        "errors": len(samples) - len(times),
        "error_types": dict(Counter(s.error for s in samples if s.error)),
        "elapsed_seconds": round(elapsed, 6),
        "successes_per_second": round(len(times) / elapsed, 3),
        "p50_ms": percentile(50),
        "p95_ms": percentile(95),
        "mean_structured_bytes": round(mean(sizes), 1) if sizes else None,
    }


def initialize(barrier: threading.Barrier) -> None:
    global ready
    ready = barrier


def validate(
    phase: str, result: dict, query: str, evidence_id: str, args: argparse.Namespace
) -> None:
    if phase == "lookup":
        if not result or result["evidence_id"] != evidence_id:
            raise ValueError("Unexpected citation")
        return
    expected = args.passages_per_video
    if phase == "broad":
        expected = args.videos * math.ceil(expected / 10)
    if phase in ("compact", "full"):
        if result["format"] != phase:
            raise ValueError("Unexpected research format")
        rows = result["items"]
    else:
        rows = result["result"]
    if len(rows) != min(LIMIT, expected):
        raise ValueError("Unexpected number of hits")
    for row in rows:
        if phase == "compact":
            source, ordinal, _, _, text, url = row
            citation = f"{result['sources'][source]}:{ordinal}"
            if result["videos"][source] not in url:
                raise ValueError("Unexpected compact citation url")
        else:
            citation, text = row["evidence_id"], row["text"]
        if query not in text.split() or not citation:
            raise ValueError("Unexpected search hit")
        if phase != "broad" and citation.partition(":")[0] != evidence_id.partition(":")[0]:
            raise ValueError("Unexpected source")


async def measure(args: argparse.Namespace, targets: Targets, call: Request) -> Run:
    phases = ["targeted", "lookup", "broad"]
    if args.research:
        phases.extend(["compact", "full"])
    results = {}
    for phase in phases:
        samples = []
        ready.wait(timeout=TIMEOUT)
        for i, evidence_id in targets:
            query = "budget" if phase == "broad" else f"record{i}"
            if phase == "lookup":
                name, params = "get_evidence", {"evidence_id": evidence_id}
            elif phase in ("compact", "full"):
                name = "research_results"
                params = {"request": {"query": query, "format": phase, "limit": LIMIT}}
            else:
                name, params = "find_evidence", {"query": query, "limit": LIMIT}
            start = perf_counter()
            try:
                result = await call(name, params)
                end = perf_counter()
                validate(phase, result, query, evidence_id, args)
                size = len(json.dumps(result, ensure_ascii=False, separators=(",", ":")).encode())
                samples.append(Sample(start, end, None, size))
            except (
                ValueError,
                TypeError,
                LookupError,
                RuntimeError,
                OSError,
                sqlite3.Error,
            ) as exc:
                samples.append(Sample(start, perf_counter(), type(exc).__name__, None))
        results[phase] = samples
    ready.wait(timeout=TIMEOUT)
    return results


async def stdio_run(db: Path, args: argparse.Namespace, targets: Targets) -> Run:
    from mcp import ClientSession, StdioServerParameters
    from mcp.client.stdio import stdio_client

    env = {"YOUTUBE_PROVIDER": "fixture", "EVIDENCE_DB": str(db), "MCP_PROFILE": "complete"}
    if getattr(args, "text_content", None):
        env["MCP_TEXT_CONTENT"] = args.text_content
    if getattr(args, "rust_bin", None):
        params = StdioServerParameters(command=args.rust_bin, args=[], env=env)
    else:
        params = StdioServerParameters(
            command=sys.executable,
            args=[str(Path(__file__).resolve().parents[1] / "server.py")],
            env=env,
        )
    async with (
        stdio_client(params) as (read, write),
        ClientSession(read, write, read_timeout_seconds=timedelta(seconds=TIMEOUT)) as session,
    ):
        await session.initialize()
        await session.list_tools()

        async def call(name, arguments):
            reply = await session.call_tool(name, arguments)
            if reply.isError or reply.structuredContent is None:
                raise RuntimeError("MCP tool failed")
            return reply.structuredContent

        await call("get_evidence", {"evidence_id": targets[0][1]})
        return await measure(args, targets, call)


def worker(db: Path, args: argparse.Namespace, targets: Targets) -> Run:
    try:
        if args.mode == "stdio":
            return asyncio.run(stdio_run(db, args, targets))
        store = Store(db)

        async def call(name, arguments):
            if name == "get_evidence":
                return store.lookup(**arguments)
            return {"result": store.search(**arguments)}

        return asyncio.run(measure(args, targets, call))
    except BaseException:
        ready.abort()
        raise


def benchmark(args: argparse.Namespace, db: Path) -> dict:
    start = perf_counter()
    sources = seed(db, args.videos, args.passages_per_video)
    seed_seconds = perf_counter() - start
    if args.mode == "stdio":
        context = multiprocessing.get_context("spawn")
        pool = ProcessPoolExecutor(
            args.clients,
            mp_context=context,
            initializer=initialize,
            initargs=(context.Barrier(args.clients),),
        )
    else:
        pool = ThreadPoolExecutor(
            args.clients, initializer=initialize, initargs=(threading.Barrier(args.clients),)
        )
    with pool:
        futures = []
        for client in range(args.clients):
            targets = []
            for r in range(args.rounds):
                index = r * args.clients + client
                i = index % args.videos
                ordinal = index % args.passages_per_video + 1
                targets.append((i, f"{sources[i]}:{ordinal}"))
            futures.append(pool.submit(worker, db, args, targets))
        runs = [future.result() for future in futures]

    return {
        "synthetic": True,
        "config": vars(args),
        "python": platform.python_version(),
        "sqlite": sqlite3.sqlite_version,
        "mcp": version("mcp") if args.mode == "stdio" else None,
        "platform": platform.system(),
        "architecture": platform.machine(),
        "logical_cpus": os.cpu_count(),
        "passages": args.videos * args.passages_per_video,
        "seed_seconds": round(seed_seconds, 3),
        "database_bytes": db.stat().st_size,
        "phases": {
            phase: summarize([sample for run in runs for sample in run[phase]]) for phase in runs[0]
        },
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=["stdio", "core"], default="stdio")
    parser.add_argument("--clients", type=int, default=2)
    parser.add_argument("--videos", type=int, default=20)
    parser.add_argument("--passages-per-video", type=int, default=100)
    parser.add_argument("--rounds", type=int, default=5, help="Calls per client per phase")
    parser.add_argument("--research", action="store_true", help="Add compact and full MCP phases")
    parser.add_argument(
        "--text-content",
        choices=["pretty", "compact", "omit"],
        default=None,
        help="Optional MCP_TEXT_CONTENT setting for stdio subprocesses",
    )
    parser.add_argument(
        "--rust-bin",
        default=None,
        help="Path to compiled yt-investigator-mcp binary to benchmark instead of Python server.py",
    )
    args = parser.parse_args()
    if min(args.clients, args.videos, args.passages_per_video, args.rounds) < 1:
        parser.error("All counts must be positive")
    if args.passages_per_video > 100_000 or args.videos > 100_000_000:
        parser.error("Use at most 100,000 passages per video and 100,000,000 videos")
    if args.research and args.mode != "stdio":
        parser.error("--research requires --mode stdio")
    if args.rust_bin and args.mode != "stdio":
        parser.error("--rust-bin requires --mode stdio")
    for key in list(os.environ):
        if key.lower() in Settings.model_fields:
            del os.environ[key]
    os.environ["YOUTUBE_PROVIDER"] = "fixture"
    with tempfile.TemporaryDirectory(prefix="yi-synthetic-") as directory:
        report = benchmark(args, Path(directory) / "benchmark.sqlite3")
    print(json.dumps(report, indent=2))
    return int(any(phase["errors"] for phase in report["phases"].values()))


if __name__ == "__main__":
    sys.exit(main())
