"""Exercise authenticated stateless MCP over ASGI, without a network or live provider."""

import argparse
import asyncio
import hashlib
import json
import logging
import os
import platform
import secrets
import socket
import sqlite3
import tempfile
import threading
from contextlib import AsyncExitStack
from pathlib import Path
from time import perf_counter

import httpx
import uvicorn
from benchmark_swarm import LIMIT, Sample, seed, summarize, validate

from youtube_investigator.remote import RemoteSettings, create_app


async def run(args: argparse.Namespace, db: Path, sources: list[str]) -> dict:
    tokens = [secrets.token_urlsafe(32) for _ in range(args.clients)]
    roles = [
        {
            "name": f"synthetic-{index}",
            "role": "reader",
            "sha256": hashlib.sha256(token.encode()).hexdigest(),
        }
        for index, token in enumerate(tokens)
    ]
    port = 8765
    if args.http:
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
    app = create_app(
        RemoteSettings(
            evidence_db=db,
            remote_actors=roles,
            youtube_provider="fixture",
            remote_wal=args.wal,
            remote_port=port,
            reader_pool_size=args.pool_size,
        )
    )
    server = None
    thread = None
    if args.http:
        config = uvicorn.Config(
            app, host="127.0.0.1", port=port, access_log=False, log_level="error", ws="none"
        )
        server = uvicorn.Server(config)
        thread = threading.Thread(target=server.run, daemon=True)
        thread.start()
        deadline = perf_counter() + 10
        while not server.started and perf_counter() < deadline:
            await asyncio.sleep(0.02)
        if not server.started:
            raise RuntimeError("HTTP benchmark server did not start")
    phases = {}
    citations = {}
    try:
        async with AsyncExitStack() as stack:
            if not args.http:
                await stack.enter_async_context(app.lifespan_context(app))
            clients = []
            for token in tokens:
                client_kwargs = {
                    "base_url": f"http://127.0.0.1:{port}",
                    "headers": {
                        "Authorization": "Bearer " + token,
                        "Accept": "application/json, text/event-stream",
                        "MCP-Protocol-Version": "2025-11-25",
                    },
                    "trust_env": False,
                }
                if not args.http:
                    client_kwargs["transport"] = httpx.ASGITransport(app=app)
                client = await stack.enter_async_context(httpx.AsyncClient(**client_kwargs))
                response = await client.post(
                    "/mcp",
                    json={
                        "jsonrpc": "2.0",
                        "id": 0,
                        "method": "initialize",
                        "params": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": {},
                            "clientInfo": {"name": "offline", "version": "1"},
                        },
                    },
                )
                if "result" not in response.raise_for_status().json():
                    raise RuntimeError("Client initialization failed")
                initialized = await client.post(
                    "/mcp", json={"jsonrpc": "2.0", "method": "notifications/initialized"}
                )
                initialized.raise_for_status()
                clients.append(client)

            async def sample(index: int, phase: str, due: float) -> Sample:
                video = index * 7919 % len(sources)
                target = sources[video] + ":" + str(index % args.passages_per_video + 1)
                query = f"record{video}"
                if phase == "lookup":
                    name, params = "get_evidence", {"evidence_id": target}
                elif phase == "targeted":
                    name, params = "find_evidence", {"query": query, "limit": LIMIT}
                else:
                    name, params = (
                        "research_results",
                        {"request": {"query": query, "limit": LIMIT, "format": phase}},
                    )
                await asyncio.sleep(max(0, due - perf_counter()))
                try:
                    reply = await clients[index % args.clients].post(
                        "/mcp",
                        json={
                            "jsonrpc": "2.0",
                            "id": index + 1,
                            "method": "tools/call",
                            "params": {"name": name, "arguments": params},
                        },
                    )
                    body = reply.raise_for_status().json()
                    result = body["result"]["structuredContent"]
                    end = perf_counter()
                    if body["id"] != index + 1 or body["result"].get("isError"):
                        raise ValueError("Invalid response")
                    validate(phase, result, query, target, args)
                    if phase == "compact":
                        citations[index] = [
                            (result["sources"][row[0]] + ":" + str(row[1]), *row[2:5])
                            for row in result["items"]
                        ]
                    if phase == "full" and citations[index] != [
                        (row["evidence_id"], row["start"], row["end"], row["text"])
                        for row in result["items"]
                    ]:
                        raise ValueError("Compact ordering or evidence mismatch")
                    size = len(
                        json.dumps(result, ensure_ascii=False, separators=(",", ":")).encode()
                    )
                    return Sample(due, end, None, size)
                except (ValueError, TypeError, LookupError, httpx.HTTPError, RuntimeError) as error:
                    return Sample(due, perf_counter(), type(error).__name__, None)

            for phase in (
                "targeted",
                "lookup",
                "compact",
                "full",
                "burst_targeted",
                "burst_lookup",
            ):
                burst = phase.startswith("burst")
                count = args.clients if burst else args.clients * args.rounds
                start = perf_counter()
                interval = 0 if burst else args.period / args.clients
                samples = await asyncio.gather(
                    *(
                        sample(index, phase.removeprefix("burst_"), start + interval * index)
                        for index in range(count)
                    )
                )
                phases[phase] = summarize(samples)
    finally:
        if server is not None:
            server.should_exit = True
        if thread is not None:
            thread.join(timeout=5)
    compact = phases["compact"]["mean_structured_bytes"]
    full = phases["full"]["mean_structured_bytes"]
    savings = round(1 - compact / full, 4) if compact and full else 0
    passed = not any(phase["errors"] for phase in phases.values()) and (
        phases["targeted"]["p95_ms"] < 100 and phases["lookup"]["p95_ms"] < 25 and savings >= 0.7
    )
    return {
        "compact_byte_reduction": savings,
        "steady_targets_met": passed,
        "synthetic": True,
        "transport": (
            "Streamable HTTP MCP via loopback TCP" if args.http else "Streamable HTTP MCP via ASGI"
        ),
        "config": vars(args),
        "python": platform.python_version(),
        "sqlite": sqlite3.sqlite_version,
        "platform": platform.platform(),
        "logical_cpus": os.cpu_count(),
        "database_bytes": db.stat().st_size,
        "phases": phases,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--clients", type=int, default=5)
    parser.add_argument("--videos", type=int, default=20)
    parser.add_argument("--passages-per-video", type=int, default=100)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--wal", action="store_true", help="Use the remote service WAL option")
    parser.add_argument(
        "--http",
        action="store_true",
        help="Run over a real local Uvicorn loopback HTTP server instead of in-process ASGI",
    )
    parser.add_argument(
        "--pool-size",
        type=int,
        default=8,
        help="SQLite read connection pool size (1–32)",
    )
    parser.add_argument(
        "--require-targets",
        action="store_true",
        help="Fail on missed steady-state latency or byte targets",
    )
    parser.add_argument(
        "--period", type=float, default=1.0, help="Seconds per agent request outside burst phases"
    )
    args = parser.parse_args()
    if not (
        1 <= args.clients <= 128
        and 1 <= args.videos <= 100000
        and 1 <= args.passages_per_video <= 100000
        and 1 <= args.rounds <= 25
        and 0.1 <= args.period <= 30
    ):
        parser.error("Counts or period outside benchmark limits")
    for key in list(os.environ):
        if key.lower() in RemoteSettings.model_fields:
            del os.environ[key]
    os.environ["YOUTUBE_PROVIDER"] = "fixture"
    logging.disable(logging.INFO)
    with tempfile.TemporaryDirectory() as work:
        db = Path(work) / "synthetic.db"
        sources = seed(db, args.videos, args.passages_per_video)
        report = asyncio.run(run(args, db, sources))
    print(json.dumps(report, indent=2))
    return int(
        any(phase["errors"] for phase in report["phases"].values())
        or (args.require_targets and not report["steady_targets_met"])
    )


if __name__ == "__main__":
    raise SystemExit(main())
