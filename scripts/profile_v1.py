"""Repeatable offline v1.0 profiling suite for YouTube Investigator.

Separates client/transport, MCP/Pydantic serialization, SQLite/FTS5/WAL/pooling,
audit-lock contention, Python SQLite UDFs, ingestion/parsers, analysis, semantic
search, and media/FFmpeg boundaries on deterministic synthetic corpora.
"""

from __future__ import annotations

import argparse
import asyncio
import cProfile
import io
import json
import logging
import math
import os
import platform
import pstats
import shutil
import sqlite3
import subprocess
import tempfile
import threading
import wave
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from importlib.metadata import version
from pathlib import Path
from statistics import mean
from time import perf_counter

import benchmark_service
import benchmark_swarm

from youtube_investigator.analysis import AnalysisRequest, Entity, analyze
from youtube_investigator.config import Settings
from youtube_investigator.evidence import Provenance, Segment
from youtube_investigator.ingestion import Investigator
from youtube_investigator.mcp_server import create_server
from youtube_investigator.operations import measured
from youtube_investigator.parsers import parse_document
from youtube_investigator.readers import readers
from youtube_investigator.results import ResultRequest, research_results
from youtube_investigator.search import search_clause
from youtube_investigator.semantic import SemanticRequest, _candidates, _embed, _load, _tokens
from youtube_investigator.semantic import semantic_search as run_semantic_search
from youtube_investigator.storage import Store, version_id
from youtube_investigator.transcription import decode

ALL_SECTIONS = (
    "layers",
    "serialization",
    "transport",
    "concurrency",
    "udf",
    "parsers",
    "analysis",
    "semantic",
    "media",
)


def pct(values_ms: list[float], p: int) -> float:
    if not values_ms:
        return 0.0
    ordered = sorted(values_ms)
    idx = max(0, math.ceil(p * len(ordered) / 100) - 1)
    return round(ordered[idx], 3)


def stats(values_ms: list[float], wall_s: float | None = None) -> dict:
    total_s = wall_s if wall_s is not None else sum(values_ms) / 1000.0
    return {
        "n": len(values_ms),
        "mean_ms": round(mean(values_ms), 3) if values_ms else 0.0,
        "p50_ms": pct(values_ms, 50),
        "p95_ms": pct(values_ms, 95),
        "p99_ms": pct(values_ms, 99),
        "max_ms": round(max(values_ms), 3) if values_ms else 0.0,
        "calls_per_sec": round(len(values_ms) / total_s, 1) if total_s > 0 else 0.0,
    }


def seed_multilingual(db: Path, videos: int, passages: int) -> list[str]:
    """Seed deterministic synthetic passages with EN, RO diacritics, acronyms, and CJK tokens."""
    store = Store(db)
    provenance = Provenance(
        origin="Synthetic v1.0 profiling corpus",
        extraction_method="fixture",
        language="en",
        languages=["en", "ro", "ja"],
        channel="SyntheticProfileChannel",
        title="Synthetic Profiling Record",
        published_at="2026-01-15T12:00:00Z",
    )
    sources = []
    for i in range(videos):
        rows = []
        for j in range(passages):
            parts = [f"Synthetic record{i} item{j}"]
            parts.append("budget" if j % 10 == 0 else "minutes")
            if j % 10 == 0:
                # 10% broad Romanian noun with diacritics + mixed spelling
                parts.append("primărie universitate" if j % 20 == 0 else "primarie universitati")
            elif j % 10 == 3:
                # False friend for Romanian accent-sensitive check (primarii vs primării)
                parts.append("primarii asistenta")
            if j % 50 == 0:
                parts.append("AI policy EU")
            elif j % 50 == 1:
                parts.append("j'ai un avis sur ai")
            if j == passages - 1 and i == videos - 1:
                # Rare CJK token on the very last passage (forces near-100% scan in substring mode)
                parts.append("人工知能 予算案")
            elif j % 25 == 0:
                parts.append("会議記録")
            rows.append(Segment(start=j * 3, end=j * 3 + 3, text=" ".join(parts)))
        receipt = store.save(f"syn{i:08d}", rows, provenance)
        sources.append(receipt.source_id)
    return sources


def enable_wal(db: Path) -> None:
    with closing(sqlite3.connect(db, timeout=15)) as conn:
        conn.execute("PRAGMA journal_mode=WAL")


def _clean_settings(db: Path, **overrides) -> Settings:
    class ProfileSettings(Settings):
        @classmethod
        def settings_customise_sources(cls, settings_cls, init_settings, **kwargs):
            return (init_settings,)

    return ProfileSettings(evidence_db=db, youtube_provider="fixture", **overrides)


def profile_layers(db: Path, sources: list[str], passages_per_video: int, iters: int) -> dict:
    """Separate raw SQLite/FTS5, Store materialization, research_results, and audit overhead."""
    settings = _clean_settings(db, reader_pool_size=8)
    store = Store(db, settings=settings)
    n_src = len(sources)
    report: dict[str, dict] = {}

    with readers(db, size=8).pooled():
        # 1. Raw SQLite FTS5 targeted query (5 rows, fetchall only, no Store.evidence)
        clause_t, _, _ = search_clause("record0", None, None, None, None)
        sql_t = (
            "SELECT p.ordinal,p.start,p.end,p.text,p.speaker,p.confidence,p.source_id,"
            "coalesce(p.language,s.language) language,s.languages,s.video,s.origin,s.added,"
            "s.channel,s.title,s.published_at,s.extraction_method,s.track_id,s.model,"
            "s.model_revision,s.acquisition "
            "FROM passages p JOIN sources s ON s.id=p.source_id "
            "AND (s.expires_at IS NULL OR s.expires_at>?) " + clause_t + " LIMIT ? OFFSET ?"
        )
        raw_t = []
        with readers(db, size=8).read() as conn:
            for k in range(iters):
                q = f'"record{k % n_src}"'
                t0 = perf_counter()
                rows = conn.execute(sql_t, ["2026-12-16T00:00:00.000000+00:00", q, 5, 0]).fetchall()
                raw_t.append((perf_counter() - t0) * 1000)
                assert len(rows) == 5
        report["raw_sqlite_fts5_targeted"] = stats(raw_t)

        # 2. Store.search targeted (includes pool acquire, search_clause, Store.evidence)
        store_t = []
        for k in range(iters):
            t0 = perf_counter()
            rows = store.search(f"record{k % n_src}", limit=5)
            store_t.append((perf_counter() - t0) * 1000)
            assert len(rows) == 5
        report["store_search_targeted"] = stats(store_t)

        # 3. Raw SQLite lookup vs Store.lookup
        raw_l = []
        sql_l = (
            "SELECT p.ordinal,p.start,p.end,p.text,p.speaker,p.confidence,p.source_id,"
            "coalesce(p.language,s.language) language,s.languages,s.video,s.origin,s.added,"
            "s.channel,s.title,s.published_at,s.extraction_method,s.track_id,s.model,"
            "s.model_revision,s.acquisition "
            "FROM passages p JOIN sources s ON s.id=p.source_id "
            "AND (s.expires_at IS NULL OR s.expires_at>?) "
            "WHERE s.id=? AND p.ordinal=? LIMIT 1 OFFSET 0"
        )
        with readers(db, size=8).read() as conn:
            for k in range(iters):
                sid = sources[k % n_src]
                ord_n = k % passages_per_video + 1
                t0 = perf_counter()
                row = conn.execute(
                    sql_l, ["2026-12-16T00:00:00.000000+00:00", sid, ord_n]
                ).fetchall()
                raw_l.append((perf_counter() - t0) * 1000)
                assert len(row) == 1
        report["raw_sqlite_lookup"] = stats(raw_l)

        store_l = []
        for k in range(iters):
            eid = f"{sources[k % n_src]}:{k % passages_per_video + 1}"
            t0 = perf_counter()
            row = store.lookup(eid)
            store_l.append((perf_counter() - t0) * 1000)
            assert row is not None
        report["store_lookup"] = stats(store_l)

        # 4. research_results compact vs full (fetches window of 101 hits!)
        for fmt in ("compact", "full"):
            rr_times = []
            for k in range(iters):
                req = ResultRequest(query=f"record{k % n_src}", limit=5, format=fmt)
                t0 = perf_counter()
                res = research_results(store, req)
                rr_times.append((perf_counter() - t0) * 1000)
                assert len(res["items"]) == 5
            report[f"research_results_{fmt}"] = stats(rr_times)

        # 5. Store.search broad ("budget" = 10% of corpus)
        broad_n = min(iters, 40)
        broad_t = []
        for _ in range(broad_n):
            t0 = perf_counter()
            rows = store.search("budget", limit=5)
            broad_t.append((perf_counter() - t0) * 1000)
            assert len(rows) == 5
        report["store_search_broad_budget"] = stats(broad_t)

        # 6. Audit wrapper overhead (operations.measured) on single-client lookup & targeted search
        audit_settings = _clean_settings(
            db, reader_pool_size=8, audit_calls=True, actor_requests_per_minute=10000
        )
        audit_store = Store(db, settings=audit_settings)
        audit_l = []
        for k in range(min(iters, 100)):
            eid = f"{sources[k % n_src]}:{k % passages_per_video + 1}"
            t0 = perf_counter()
            res = measured(audit_store, "get_evidence", lambda eid=eid: audit_store.lookup(eid))
            audit_l.append((perf_counter() - t0) * 1000)
            assert res is not None
        report["measured_audit_lookup_wal"] = stats(audit_l)

    return report


async def profile_serialization(
    db: Path, sources: list[str], passages_per_video: int, iters: int
) -> dict:
    """Measure ProfileServer.call_tool MCP/Pydantic cost across MCP_TEXT_CONTENT modes."""
    n_src = len(sources)
    report: dict[str, dict] = {}
    with readers(db, size=8).pooled():
        for mode in ("pretty", "compact", "omit"):
            settings = _clean_settings(db, reader_pool_size=8, mcp_text_content=mode)
            server = create_server(Investigator(settings))
            mode_report = {}
            cases = [
                (
                    "find_evidence_5",
                    "find_evidence",
                    lambda k: {"query": f"record{k % n_src}", "limit": 5},
                ),
                (
                    "find_evidence_20",
                    "find_evidence",
                    lambda k: {"query": f"record{k % n_src}", "limit": 20},
                ),
                (
                    "get_evidence",
                    "get_evidence",
                    lambda k: {"evidence_id": f"{sources[k % n_src]}:{k % passages_per_video + 1}"},
                ),
                (
                    "research_compact_5",
                    "research_results",
                    lambda k: {
                        "request": {"query": f"record{k % n_src}", "limit": 5, "format": "compact"}
                    },
                ),
                (
                    "research_full_5",
                    "research_results",
                    lambda k: {
                        "request": {"query": f"record{k % n_src}", "limit": 5, "format": "full"}
                    },
                ),
            ]
            for label, tool_name, make_args in cases:
                times = []
                wire_bytes = []
                text_bytes = []
                for k in range(iters):
                    args = make_args(k)
                    t0 = perf_counter()
                    res = await server.call_tool(tool_name, args)
                    times.append((perf_counter() - t0) * 1000)
                    wire = len(res.model_dump_json().encode())
                    wire_bytes.append(wire)
                    tb = sum(len(block.text.encode()) for block in res.content)
                    text_bytes.append(tb)
                entry = stats(times)
                entry["mean_wire_bytes"] = round(mean(wire_bytes), 1)
                entry["mean_text_content_bytes"] = round(mean(text_bytes), 1)
                mode_report[label] = entry
            report[mode] = mode_report
    return report


async def profile_transport(
    db: Path,
    sources: list[str],
    videos: int,
    passages_per_video: int,
    clients: int,
    rounds: int,
    include_http: bool,
) -> dict:
    """Compare stdio vs in-process ASGI vs loopback TCP (--http) and MCP_TEXT_CONTENT modes."""
    report: dict[str, dict] = {}
    # 1. Core vs stdio via benchmark_swarm helpers on a smaller client count (cap stdio at 8)
    stdio_clients = min(clients, 8)
    swarm_rounds = min(rounds, 10)

    def _run_swarm(mode: str, research: bool) -> dict:
        ns = argparse.Namespace(
            mode=mode,
            clients=stdio_clients,
            videos=videos,
            passages_per_video=passages_per_video,
            rounds=swarm_rounds,
            research=research,
        )
        if mode == "stdio":
            import multiprocessing
            from concurrent.futures import ProcessPoolExecutor

            ctx = multiprocessing.get_context("spawn")
            pool = ProcessPoolExecutor(
                stdio_clients,
                mp_context=ctx,
                initializer=benchmark_swarm.initialize,
                initargs=(ctx.Barrier(stdio_clients),),
            )
        else:
            pool = ThreadPoolExecutor(
                stdio_clients,
                initializer=benchmark_swarm.initialize,
                initargs=(threading.Barrier(stdio_clients),),
            )
        with pool:
            futures = []
            for client in range(stdio_clients):
                targets = []
                for r in range(swarm_rounds):
                    index = r * stdio_clients + client
                    i = index % videos
                    ordinal = index % passages_per_video + 1
                    targets.append((i, f"{sources[i]}:{ordinal}"))
                futures.append(pool.submit(benchmark_swarm.worker, db, ns, targets))
            runs = [f.result() for f in futures]
        return {
            phase: benchmark_swarm.summarize([s for r in runs for s in r[phase]])
            for phase in runs[0]
        }

    report["core_threads"] = _run_swarm("core", research=False)
    report["stdio_subprocesses"] = _run_swarm("stdio", research=True)

    # 2. In-process ASGI (pretty vs omit)
    for text_mode in ("pretty", "omit"):
        svc_args = argparse.Namespace(
            clients=clients,
            videos=videos,
            passages_per_video=passages_per_video,
            rounds=rounds,
            wal=True,
            http=False,
            pool_size=8,
            require_targets=False,
            period=0.2,
            text_content=text_mode,
        )
        report[f"asgi_wal_{text_mode}"] = await benchmark_service.run(svc_args, db, sources)

    # 3. Real loopback TCP via Uvicorn (--http)
    if include_http:
        for text_mode in ("pretty", "omit"):
            svc_args = argparse.Namespace(
                clients=clients,
                videos=videos,
                passages_per_video=passages_per_video,
                rounds=rounds,
                wal=True,
                http=True,
                pool_size=8,
                require_targets=False,
                period=0.2,
                text_content=text_mode,
            )
            report[f"loopback_http_wal_{text_mode}"] = await benchmark_service.run(
                svc_args, db, sources
            )
    else:
        report["loopback_http_wal_pretty"] = {"skipped": "pass --http to measure loopback TCP"}
    return report


def profile_concurrency(
    db: Path, sources: list[str], passages_per_video: int, burst_clients: int
) -> dict:
    """Separate pure SQLite WAL + reader pool scaling from audit_calls write-lock contention."""
    n_src = len(sources)
    report: dict[str, dict] = {}
    calls_per_client = 10

    # Sweep READER_POOL_SIZE for pure concurrent Store.search (no audit writes)
    pool_sweep = {}
    for pool_size in (1, 4, 8, 16):
        # Use a dedicated temporary copy? No, same DB, just instantiate fresh Readers or resize
        # Note: readers() registry only grows max_connections; isolate per pool_size via symlink!
        with tempfile.TemporaryDirectory(prefix="yi-pool-") as tmp:
            link = Path(tmp) / f"p{pool_size}.sqlite3"
            os.symlink(db.resolve(), link)
            for ext in ("-wal", "-shm"):
                src_ext = Path(str(db.resolve()) + ext)
                if src_ext.exists():
                    os.symlink(src_ext, Path(str(link) + ext))
            settings = _clean_settings(link, reader_pool_size=pool_size)
            store = Store(link, settings=settings)
            with readers(link, size=pool_size).pooled():
                barrier = threading.Barrier(burst_clients)

                def _worker(
                    cid: int,
                    _barrier: threading.Barrier = barrier,
                    _store: Store = store,
                ) -> list[float]:
                    _barrier.wait()
                    out = []
                    for r in range(calls_per_client):
                        k = cid * calls_per_client + r
                        t0 = perf_counter()
                        rows = _store.search(f"record{k % n_src}", limit=5)
                        out.append((perf_counter() - t0) * 1000)
                        assert len(rows) == 5
                    return out

                t_start = perf_counter()
                with ThreadPoolExecutor(max_workers=burst_clients) as ex:
                    all_lat = [
                        t
                        for chunk in [
                            f.result()
                            for f in [ex.submit(_worker, c) for c in range(burst_clients)]
                        ]
                        for t in chunk
                    ]
                wall = perf_counter() - t_start
            pool_sweep[f"pool_{pool_size}"] = stats(all_lat, wall_s=wall)
    report["pure_pooled_reads_wal"] = pool_sweep

    # Contrast burst with audit_calls=False vs audit_calls=True (WAL enabled)
    for audit in (False, True):
        settings = _clean_settings(
            db, reader_pool_size=8, audit_calls=audit, actor_requests_per_minute=10000
        )
        store = Store(db, settings=settings)
        with readers(db, size=8).pooled():
            barrier = threading.Barrier(burst_clients)

            def _burst_worker(
                cid: int,
                _barrier: threading.Barrier = barrier,
                _store: Store = store,
                _audit: bool = audit,
            ) -> float:
                _barrier.wait()
                eid = f"{sources[cid % n_src]}:{cid % passages_per_video + 1}"
                t0 = perf_counter()
                if _audit:
                    res = measured(_store, "get_evidence", lambda: _store.lookup(eid))
                else:
                    res = _store.lookup(eid)
                dt = (perf_counter() - t0) * 1000
                assert res is not None
                return dt

            t_start = perf_counter()
            with ThreadPoolExecutor(max_workers=burst_clients) as ex:
                lats = [
                    f.result() for f in [ex.submit(_burst_worker, c) for c in range(burst_clients)]
                ]
            wall = perf_counter() - t_start
        report[f"burst_{burst_clients}_lookup_audit_{audit}"] = stats(lats, wall_s=wall)
    return report


def profile_udf(db: Path, iters: int) -> dict:
    """Profile exact, broad, case-sensitive, romanian, and substring UDF queries + cProfile."""
    settings = _clean_settings(db, reader_pool_size=4)
    store = Store(db, settings=settings)
    cases = [
        ("exact_targeted", {"query": "record0", "word_mode": "exact"}),
        ("exact_broad_budget", {"query": "budget", "word_mode": "exact"}),
        ("exact_case_sensitive_AI", {"query": "AI", "word_mode": "exact", "case_sensitive": True}),
        (
            "romanian_broad_accent_sensitive",
            {"query": "primărie", "word_mode": "romanian", "accent_insensitive": False},
        ),
        (
            "romanian_broad_accent_insensitive",
            {"query": "primărie", "word_mode": "romanian", "accent_insensitive": True},
        ),
        (
            "romanian_broad_case_sensitive",
            {
                "query": "primărie",
                "word_mode": "romanian",
                "accent_insensitive": False,
                "case_sensitive": True,
            },
        ),
        (
            "romanian_phrase_broad",
            {
                "query": "primărie universitate",
                "match": "phrase",
                "word_mode": "romanian",
                "accent_insensitive": True,
            },
        ),
        (
            "substring_common_early_exit",
            {"query": "会議記録", "word_mode": "substring", "accent_insensitive": False},
        ),
        (
            "substring_rare_full_scan_sensitive",
            {"query": "人工知能", "word_mode": "substring", "accent_insensitive": False},
        ),
        (
            "substring_rare_full_scan_accent_insensitive",
            {"query": "人工知能", "word_mode": "substring", "accent_insensitive": True},
        ),
    ]
    report: dict[str, dict] = {}
    with readers(db, size=4).pooled():
        for label, kwargs in cases:
            runs = (
                min(iters, 5)
                if "substring_rare" in label or "romanian_broad" in label
                else min(iters, 20)
            )
            lats = []
            hit_count = 0
            for _ in range(runs):
                t0 = perf_counter()
                rows = store.search(limit=5, **kwargs)
                lats.append((perf_counter() - t0) * 1000)
                hit_count = len(rows)
            entry = stats(lats)
            entry["hits"] = hit_count
            report[label] = entry

        # Capture cProfile top-10 cumulative functions on broad Romanian accent_insensitive
        pr = cProfile.Profile()
        pr.enable()
        store.search("primărie", limit=5, word_mode="romanian", accent_insensitive=True)
        pr.disable()
        buf = io.StringIO()
        pstats.Stats(pr, stream=buf).sort_stats("tottime").print_stats(10)
        report["cprofile_romanian_broad_tottime"] = buf.getvalue().strip().splitlines()

        # Capture cProfile top-10 tottime on rare substring full scan
        pr2 = cProfile.Profile()
        pr2.enable()
        store.search("人工知能", limit=5, word_mode="substring", accent_insensitive=True)
        pr2.disable()
        buf2 = io.StringIO()
        pstats.Stats(pr2, stream=buf2).sort_stats("tottime").print_stats(10)
        report["cprofile_substring_full_scan_tottime"] = buf2.getvalue().strip().splitlines()
    return report


def profile_parsers_and_ingest(segments_count: int = 10_000) -> dict:
    """Profile parsers.parse_document across formats and Store.save sub-stages."""
    # Build synthetic transcripts of `segments_count` cues
    json_payload = json.dumps(
        [
            {
                "start": i * 2.0,
                "end": i * 2.0 + 2.0,
                "text": f"Segment {i} discussing budget policy",
            }
            for i in range(segments_count)
        ]
    ).encode()

    srt_lines = []
    vtt_lines = ["WEBVTT", ""]
    yt_standalone = ["Transcript"]
    yt_glued = []
    for i in range(segments_count):
        s0 = i * 2
        s1 = s0 + 2
        h0, rem0 = divmod(s0, 3600)
        m0, sec0 = divmod(rem0, 60)
        h1, rem1 = divmod(s1, 3600)
        m1, sec1 = divmod(rem1, 60)
        srt_lines.append(
            f"{i + 1}\n{h0:02d}:{m0:02d}:{sec0:02d},000 --> {h1:02d}:{m1:02d}:{sec1:02d},000\n"
            f"Segment {i} discussing budget policy\n"
        )
        vtt_lines.append(
            f"{h0:02d}:{m0:02d}:{sec0:02d}.000 --> {h1:02d}:{m1:02d}:{sec1:02d}.000\n"
            f"<v Speaker1>Segment {i} discussing budget policy\n"
        )
        ts = f"{h0}:{m0:02d}:{sec0:02d}" if h0 else f"{m0}:{sec0:02d}"
        yt_standalone.append(f"{ts}\nSegment {i} discussing budget policy")
        parts = []
        if h0:
            parts.append(f"{h0} {'hour' if h0 == 1 else 'hours'}")
        if m0:
            parts.append(f"{m0} {'minute' if m0 == 1 else 'minutes'}")
        if sec0 or not (h0 or m0):
            parts.append(f"{sec0} {'second' if sec0 == 1 else 'seconds'}")
        spoken = ", ".join(parts)
        yt_glued.append(f"{ts}{spoken}Segment {i} discussing budget policy")

    srt_payload = "\n".join(srt_lines).encode()
    vtt_payload = "\n".join(vtt_lines).encode()
    yt_standalone_payload = "\n".join(yt_standalone).encode()
    yt_glued_payload = "\n".join(yt_glued).encode()

    report: dict[str, dict | float] = {"segments": segments_count}
    for label, fmt, payload in (
        ("parse_json", "json", json_payload),
        ("parse_srt", "srt", srt_payload),
        ("parse_vtt", "vtt", vtt_payload),
        ("parse_yt_standalone", "yt_transcript", yt_standalone_payload),
        ("parse_yt_glued_clipboard", "yt_transcript", yt_glued_payload),
    ):
        t0 = perf_counter()
        rows, _ = parse_document(payload, fmt)
        dt = (perf_counter() - t0) * 1000
        assert len(rows) == segments_count
        report[label] = {
            "bytes": len(payload),
            "ms": round(dt, 3),
            "segments_per_sec": round(segments_count / (dt / 1000), 1),
        }

    # Sub-stage breakdown of Store.save on 10k segments
    rows, _ = parse_document(json_payload, "json")
    prov = Provenance(origin="Synthetic ingest benchmark", extraction_method="import")

    t0 = perf_counter()
    _ = sum(len(s.model_dump_json().encode()) for s in rows)
    t_byte_check = (perf_counter() - t0) * 1000

    t0 = perf_counter()
    sorted_rows = sorted(rows, key=lambda s: s.start)
    t_sort = (perf_counter() - t0) * 1000

    t0 = perf_counter()
    _ = version_id("abcdefghijk", prov, sorted_rows, [])
    t_hash = (perf_counter() - t0) * 1000

    with tempfile.TemporaryDirectory(prefix="yi-ingest-") as tmp:
        db = Path(tmp) / "ingest.sqlite3"
        store = Store(db, settings=_clean_settings(db))
        t0 = perf_counter()
        store.save("abcdefghijk", rows, prov)
        t_save_total = (perf_counter() - t0) * 1000

    report["store_save_breakdown_ms"] = {
        "pydantic_byte_limit_check_ms": round(t_byte_check, 3),
        "stable_sort_ms": round(t_sort, 3),
        "version_id_sha256_ms": round(t_hash, 3),
        "total_store_save_ms": round(t_save_total, 3),
        "sqlite_insert_and_fts_est_ms": round(
            max(0.0, t_save_total - t_byte_check - t_sort - t_hash), 3
        ),
    }
    return report


def profile_analysis() -> dict:
    """Profile worst-case bounded analyze() (100 passages, ~85 KB, 32 entities)."""
    with tempfile.TemporaryDirectory(prefix="yi-analyze-") as tmp:
        db = Path(tmp) / "analyze.sqlite3"
        store = Store(db, settings=_clean_settings(db))
        prov = Provenance(
            origin="Synthetic analysis benchmark",
            extraction_method="fixture",
            published_at="2026-05-01T00:00:00Z",
        )
        segments = []
        for i in range(100):
            neg = "not " if i % 2 else ""
            amt = f"${10 + (i % 5)} million"
            day = f"202{4 + (i % 3)}-0{(i % 9) + 1}-15"
            text = (
                f"In Bucharest and London on {day}, Minister Alpha said Law nr. {100 + i % 10} "
                f"will {neg}promise {amt} for AI and EU infrastructure projects. "
                + ("Additional policy discussion on fiscal allocation and regional oversight. " * 9)
            )
            segments.append(
                Segment(start=i * 10.0, end=i * 10.0 + 9.0, text=text, speaker=f"SPEAKER_{i % 4}")
            )
        receipt = store.save("abcdefghijk", segments, prov)
        eids = [f"{receipt.source_id}:{i + 1}" for i in range(100)]
        entities = [
            Entity(
                name=f"Entity{k}" if k > 2 else ["Minister Alpha", "AI", "EU"][k],
                kind="person" if k == 0 else "organization",
                aliases=[f"Alias{k}A", f"Alias{k}B"],
            )
            for k in range(32)
        ]

        t0 = perf_counter()
        resolved = store.resolve(eids)
        resolve_ms = (perf_counter() - t0) * 1000
        total_chars = sum(len(r["text"]) for r in resolved)

        out = {
            "passages": len(eids),
            "total_chars": total_chars,
            "entities": len(entities),
            "store_resolve_100_ms": round(resolve_ms, 3),
        }
        for fmt in ("compact", "full"):
            req = AnalysisRequest(evidence_ids=eids, entities=entities, format=fmt)
            lats = []
            for _ in range(5):
                t0 = perf_counter()
                res = analyze(store, req)
                lats.append((perf_counter() - t0) * 1000)
            entry = stats(lats)
            entry["conflicts"] = len(res["potential_conflicts"])
            entry["repeats"] = len(res["repeated_quotes"])
            out[f"analyze_{fmt}"] = entry

        pr = cProfile.Profile()
        pr.enable()
        analyze(store, AnalysisRequest(evidence_ids=eids, entities=entities, format="compact"))
        pr.disable()
        buf = io.StringIO()
        pstats.Stats(pr, stream=buf).sort_stats("tottime").print_stats(10)
        out["cprofile_tottime"] = buf.getvalue().strip().splitlines()
    return out


def profile_semantic(db: Path) -> dict:
    """Profile semantic_search cold/repeated load vs embedding & hybrid fusion."""
    out: dict[str, dict] = {}
    with tempfile.TemporaryDirectory(prefix="yi-sem-") as tmp:
        for vocab_size, dims in ((2_000, 64), (10_000, 64)):
            model_path = Path(tmp) / f"model_{vocab_size}x{dims}.json"
            vectors = {}
            for i in range(vocab_size):
                phrase = (
                    "budget"
                    if i == 0
                    else "minutes"
                    if i == 1
                    else "synthetic"
                    if i == 2
                    else f"record{i}"
                )
                vec = [round(math.sin((i + 1) * (d + 1) * 0.13), 4) for d in range(dims)]
                vectors[phrase] = vec
            payload = {
                "name": f"synthetic-{vocab_size}x{dims}",
                "revision": "v1-profile",
                "vectors": vectors,
                "translations": {},
            }
            model_path.write_text(json.dumps(payload), encoding="utf-8")
            file_bytes = model_path.stat().st_size

            settings = _clean_settings(db, semantic_model=model_path)
            store = Store(db, settings=settings)
            req = SemanticRequest(query="synthetic budget", mode="hybrid", candidate_limit=500)

            t0 = perf_counter()
            loaded_vectors, _, _ = _load(model_path)
            load_ms = (perf_counter() - t0) * 1000

            t0 = perf_counter()
            rows, _, _ = _candidates(store, req, '"synthetic" OR "budget"')
            cand_ms = (perf_counter() - t0) * 1000

            width = max(map(len, loaded_vectors))
            t0 = perf_counter()
            for row in rows:
                _embed(_tokens(row["text"]), loaded_vectors, width)
            embed_ms = (perf_counter() - t0) * 1000

            lats = []
            for _ in range(3):
                t0 = perf_counter()
                res = run_semantic_search(store, req)
                lats.append((perf_counter() - t0) * 1000)
            out[f"vocab_{vocab_size}x{dims}"] = {
                "model_bytes": file_bytes,
                "candidates": len(rows),
                "load_model_ms": round(load_ms, 3),
                "db_candidates_ms": round(cand_ms, 3),
                "embed_500_passages_ms": round(embed_ms, 3),
                "total_semantic_search": stats(lats),
                "returned_items": len(res["items"]),
            }
    return out


def profile_media_boundary() -> dict:
    """Measure Python wrapper vs native C/C++ boundary for FFmpeg decode and PCM->float32."""
    out: dict[str, object] = {}
    ffmpeg_path = shutil.which("ffmpeg")
    out["ffmpeg_available"] = bool(ffmpeg_path)
    if ffmpeg_path:
        ver = subprocess.run(
            ["ffmpeg", "-version"], capture_output=True, text=True, check=False
        ).stdout.splitlines()
        out["ffmpeg_version"] = ver[0] if ver else "unknown"
        with tempfile.TemporaryDirectory(prefix="yi-media-") as tmp:
            wav_path = Path(tmp) / "tone_10s.wav"
            with wave.open(str(wav_path), "wb") as wf:
                wf.setnchannels(1)
                wf.setsampwidth(2)
                wf.setframerate(16000)
                wf.writeframes(b"\x00\x01" * (16000 * 10))
            settings = _clean_settings(Path(tmp) / "unused.db")
            lats = []
            pcm = b""
            for _ in range(5):
                with wav_path.open("rb") as fh:
                    t0 = perf_counter()
                    pcm = decode(fh, settings)
                    lats.append((perf_counter() - t0) * 1000)
            out["ffmpeg_fd_decode_10s_wav"] = stats(lats)
            out["pcm_bytes"] = len(pcm)
            try:
                import numpy as np

                np_lats = []
                for _ in range(20):
                    t0 = perf_counter()
                    arr = np.frombuffer(pcm, dtype="<i2").astype(np.float32) / 32768
                    np_lats.append((perf_counter() - t0) * 1000)
                out["numpy_pcm_to_float32_10s"] = stats(np_lats)
                out["numpy_samples"] = int(arr.size)
            except ImportError:
                out["numpy_pcm_to_float32_10s"] = {"skipped": "numpy not installed"}
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--videos", type=int, default=200)
    parser.add_argument("--passages-per-video", type=int, default=500)
    parser.add_argument("--clients", type=int, default=32)
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--iters", type=int, default=200)
    parser.add_argument(
        "--http", action="store_true", help="Include loopback TCP Uvicorn benchmark"
    )
    parser.add_argument(
        "--sections",
        nargs="+",
        choices=ALL_SECTIONS,
        default=list(ALL_SECTIONS),
        help="Subset of profiling sections to run",
    )
    parser.add_argument(
        "--reuse-db",
        type=Path,
        default=None,
        help="Optional persistent path for synthetic DB (seeds if missing, reuses if present)",
    )
    args = parser.parse_args()

    logging.disable(logging.INFO)
    os.environ["YOUTUBE_PROVIDER"] = "fixture"

    def _run_with_db(db: Path) -> dict:
        seed_s = 0.0
        if db.exists() and db.stat().st_size > 0:
            with closing(sqlite3.connect(db)) as conn:
                sources = [r[0] for r in conn.execute("SELECT id FROM sources ORDER BY rowid")]
        else:
            t0 = perf_counter()
            sources = seed_multilingual(db, args.videos, args.passages_per_video)
            seed_s = perf_counter() - t0
        enable_wal(db)
        passages = args.videos * args.passages_per_video
        report: dict[str, object] = {
            "synthetic": True,
            "environment": {
                "python": platform.python_version(),
                "sqlite": sqlite3.sqlite_version,
                "mcp": version("mcp"),
                "pydantic": version("pydantic"),
                "platform": platform.platform(),
                "machine": platform.machine(),
                "logical_cpus": os.cpu_count(),
            },
            "corpus": {
                "videos": len(sources),
                "passages_per_video": args.passages_per_video,
                "total_passages": passages,
                "seed_seconds": round(seed_s, 3),
                "database_bytes": db.stat().st_size,
            },
            "results": {},
        }
        res = report["results"]
        assert isinstance(res, dict)
        if "layers" in args.sections:
            res["layers"] = profile_layers(db, sources, args.passages_per_video, args.iters)
        if "serialization" in args.sections:
            res["serialization"] = asyncio.run(
                profile_serialization(db, sources, args.passages_per_video, min(args.iters, 100))
            )
        if "transport" in args.sections:
            res["transport"] = asyncio.run(
                profile_transport(
                    db,
                    sources,
                    len(sources),
                    args.passages_per_video,
                    args.clients,
                    args.rounds,
                    args.http,
                )
            )
        if "concurrency" in args.sections:
            res["concurrency"] = profile_concurrency(
                db, sources, args.passages_per_video, args.clients
            )
        if "udf" in args.sections:
            res["udf"] = profile_udf(db, args.iters)
        if "parsers" in args.sections:
            res["parsers"] = profile_parsers_and_ingest(10_000)
        if "analysis" in args.sections:
            res["analysis"] = profile_analysis()
        if "semantic" in args.sections:
            res["semantic"] = profile_semantic(db)
        if "media" in args.sections:
            res["media"] = profile_media_boundary()
        return report

    if args.reuse_db is not None:
        args.reuse_db.parent.mkdir(parents=True, exist_ok=True)
        report = _run_with_db(args.reuse_db)
    else:
        with tempfile.TemporaryDirectory(prefix="yi-profile-v1-") as tmp:
            report = _run_with_db(Path(tmp) / "profile.sqlite3")

    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
