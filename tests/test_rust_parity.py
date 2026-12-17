"""Cross-implementation parity tests driving the compiled Rust v1.0 binaries."""

import asyncio
import hashlib
import json
import os
import secrets
import socket
import sqlite3
import subprocess
import sys
import time
from contextlib import closing
from datetime import datetime, timedelta
from pathlib import Path

import httpx
import pytest
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

from youtube_investigator.config import Settings
from youtube_investigator.evidence import Chapter, Provenance, Segment
from youtube_investigator.storage import (
    Store,
    _create_index,
    _create_investigations,
    _create_lifecycle,
    version_id,
)

ROOT = Path(__file__).resolve().parents[1]
RUST_CLI = ROOT / "target" / "release" / "yt-investigator"
RUST_MCP = ROOT / "target" / "release" / "yt-investigator-mcp"

pytestmark = pytest.mark.skipif(
    not (RUST_CLI.is_file() and RUST_MCP.is_file()),
    reason="Rust release binaries not built; run `cargo build --release --bins`",
)


def _run_cli(args: list[str], env: dict[str, str]) -> dict | list:
    proc = subprocess.run(
        [str(RUST_CLI), *args],
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    return json.loads(proc.stdout)


def test_rust_stdio_contract_v3_and_all_45_schemas(tmp_path):
    """Exact parity of all 45 MCP schemas and golden v3.json replay over real stdio MCP."""
    golden = json.loads((ROOT / "contracts/v3.json").read_text(encoding="utf-8"))
    contract = json.loads(
        subprocess.check_output([sys.executable, str(ROOT / "scripts/contracts.py")])
    )
    params = StdioServerParameters(
        command=str(RUST_MCP),
        args=[],
        env={
            "YOUTUBE_PROVIDER": "fixture",
            "EVIDENCE_DB": str(tmp_path / "rust-replay.sqlite3"),
            "MCP_PROFILE": "complete",
        },
    )

    async def replay():
        async with stdio_client(params) as (read, write), ClientSession(read, write) as session:
            await session.initialize()
            advertised = (await session.list_tools()).tools
            assert len(advertised) == 45
            assert contract["tools"] == {
                tool.name: {"inputSchema": tool.inputSchema, "outputSchema": tool.outputSchema}
                for tool in advertised
            }
            stamps = {}
            for case in golden["calls"]:
                reply = await session.call_tool(case["name"], case["arguments"])
                assert reply.isError is case["isError"], (case["name"], reply.content)
                actual = reply.structuredContent
                expected = case["structuredContent"]
                if case["name"] == "get_source":
                    stamp = actual["added"]
                    assert datetime.fromisoformat(stamp).utcoffset() == timedelta(0)
                    stamps[actual["source_id"]] = (stamp, expected["added"])
                if actual is not None:
                    for row in actual.get("result", [actual]):
                        for field in ("added", "extracted_at"):
                            if field in row:
                                stamp, recorded = stamps[row["source_id"]]
                                assert row[field] == stamp
                                row[field] = recorded
                assert actual == expected, case["name"]

    asyncio.run(replay())


def test_rust_v01_sha256_and_schema0_to_12_migration_parity(tmp_path):
    """Rust produces bit-for-bit identical v0.1–v0.13 SHA-256 digests and upgrades legacy schema 0 DBs."""
    # 1. Compare SHA-256 source_id across Python and Rust for identical inputs (including chapters & annotations)
    py_db = tmp_path / "py.sqlite3"
    rs_db = tmp_path / "rs.sqlite3"
    py_store = Store(py_db, settings=Settings(evidence_db=py_db, youtube_provider="fixture"))
    rows = [
        Segment(start=0.0, end=3.5, text="Hello world"),
        Segment(start=3.5, end=7.0, text="Primărie București", speaker="S1", language="ro"),
    ]
    chapters = [Chapter(start=0.0, title="Intro")]
    py_plain = py_store.save(
        "abcdefghijk",
        [Segment(start=0.0, end=5.0, text="Legacy v0.1 quote.")],
        Provenance(origin="manual"),
    )
    py_rich = py_store.save(
        "abcdefghijk",
        rows,
        Provenance(origin="annotated", language="ro", languages=["ro", "en"], title="Test Title"),
        chapters=chapters,
    )

    params = StdioServerParameters(
        command=str(RUST_MCP),
        args=[],
        env={"YOUTUBE_PROVIDER": "fixture", "EVIDENCE_DB": str(rs_db), "MCP_PROFILE": "complete"},
    )

    async def check_hashes():
        async with stdio_client(params) as (read, write), ClientSession(read, write) as session:
            await session.initialize()
            r1 = await session.call_tool(
                "ingest_transcript",
                {
                    "video": "abcdefghijk",
                    "origin": "manual",
                    "segments": [{"start": 0.0, "end": 5.0, "text": "Legacy v0.1 quote."}],
                },
            )
            assert not r1.isError
            assert r1.structuredContent["source_id"] == py_plain.source_id

            r2 = await session.call_tool(
                "ingest_transcript",
                {
                    "video": "abcdefghijk",
                    "origin": "annotated",
                    "language": "ro",
                    "languages": ["ro", "en"],
                    "title": "Test Title",
                    "chapters": [{"start": 0.0, "title": "Intro"}],
                    "segments": [
                        {"start": 0.0, "end": 3.5, "text": "Hello world"},
                        {
                            "start": 3.5,
                            "end": 7.0,
                            "text": "Primărie București",
                            "speaker": "S1",
                            "language": "ro",
                        },
                    ],
                },
            )
            assert not r2.isError
            assert r2.structuredContent["source_id"] == py_rich.source_id

    asyncio.run(check_hashes())

    # 2. Build a legacy v0.1 schema-0 SQLite DB, upgrade it with Rust CLI, and verify citations survive
    v01_db = tmp_path / "legacy_v01.sqlite3"
    conn = sqlite3.connect(v01_db)
    conn.execute("CREATE TABLE sources (id TEXT PRIMARY KEY, video TEXT, origin TEXT, added TEXT)")
    conn.execute(
        "CREATE VIRTUAL TABLE segments USING fts5(source_id UNINDEXED, video UNINDEXED, start UNINDEXED, end UNINDEXED, text)"
    )
    conn.execute(
        "INSERT INTO sources VALUES(?,?,?,?)",
        (py_plain.source_id, "abcdefghijk", "manual", "2025-01-01T00:00:00+00:00"),
    )
    conn.execute(
        "INSERT INTO segments VALUES(?,?,?,?,?)",
        (py_plain.source_id, "abcdefghijk", 0.0, 5.0, "Legacy v0.1 quote."),
    )
    conn.commit()
    conn.close()

    env = {"YOUTUBE_PROVIDER": "fixture", "EVIDENCE_DB": str(v01_db)}
    maint = _run_cli(["maintenance", "{}"], env)
    assert maint["backup"]["schema"] == 12
    assert maint["backup"]["fts"] == "ok"
    found = _run_cli(["search", "Legacy"], env)
    assert len(found) == 1
    assert found[0]["evidence_id"] == f"{py_plain.source_id}:1"
    assert found[0]["text"] == "Legacy v0.1 quote."


def test_rust_romanian_substring_and_case_sensitive_search(tmp_path):
    """Verify native Rust SQLite UDFs match v0.13 Romanian, substring, and case-sensitive semantics."""
    db = tmp_path / "search.sqlite3"
    env = {"YOUTUBE_PROVIDER": "fixture", "EVIDENCE_DB": str(db)}
    params = StdioServerParameters(
        command=str(RUST_MCP),
        args=[],
        env={**env, "MCP_PROFILE": "complete", "MCP_TEXT_CONTENT": "omit"},
    )

    async def check():
        async with stdio_client(params) as (read, write), ClientSession(read, write) as session:
            await session.initialize()
            ing = await session.call_tool(
                "ingest_transcript",
                {
                    "video": "abcdefghijk",
                    "origin": "Synthetic multilingual test",
                    "segments": [
                        {"start": 0.0, "end": 3.0, "text": "Bugetul primăriei și asistenți"},
                        {"start": 3.0, "end": 6.0, "text": "Primarii discută despre AI"},
                        {"start": 6.0, "end": 9.0, "text": "J'ai un avis sur ai et primarie"},
                        {"start": 9.0, "end": 12.0, "text": "人工知能の予算案について"},
                    ],
                },
            )
            assert not ing.isError
            # MCP_TEXT_CONTENT=omit produces empty content list while preserving structuredContent
            assert ing.content == []

            # Romanian accent-sensitive: primărie matches primăriei (seg 1), NOT primarii (seg 2) or primarie (seg 3)
            r_sens = await session.call_tool(
                "find_evidence",
                {"query": "primărie", "word_mode": "romanian", "accent_insensitive": False},
            )
            assert [row["start"] for row in r_sens.structuredContent["result"]] == [0.0]

            # Romanian accent-insensitive: matches all 3 (primăriei, Primarii, primarie)
            r_insens = await session.call_tool(
                "find_evidence",
                {"query": "primărie", "word_mode": "romanian", "accent_insensitive": True},
            )
            assert sorted(row["start"] for row in r_insens.structuredContent["result"]) == [
                0.0,
                3.0,
                6.0,
            ]

            # Case-sensitive acronym AI: matches seg 2 ("AI"), NOT seg 3 ("j'ai" / "ai")
            r_ai = await session.call_tool(
                "find_evidence",
                {"query": "AI", "word_mode": "exact", "case_sensitive": True},
            )
            assert [row["start"] for row in r_ai.structuredContent["result"]] == [3.0]

            # Substring CJK unspaced script
            r_cjk = await session.call_tool(
                "find_evidence",
                {"query": "人工知能", "word_mode": "substring"},
            )
            assert [row["start"] for row in r_cjk.structuredContent["result"]] == [9.0]

    asyncio.run(check())


def test_rust_remote_http_mcp_auth_rbac_and_audit(tmp_path):
    """Exercise Rust Streamable HTTP MCP over loopback TCP with auth, RBAC, WAL, and audit."""
    db = tmp_path / "remote.sqlite3"
    token = secrets.token_urlsafe(32)
    actors = [
        {
            "name": "reader-1",
            "role": "reader",
            "sha256": hashlib.sha256(token.encode()).hexdigest(),
        }
    ]
    with socket.socket() as sock:
        try:
            sock.bind(("127.0.0.1", 0))
            sock.listen(1)
            port = sock.getsockname()[1]
            with socket.create_connection(("127.0.0.1", port), timeout=1):
                pass
        except OSError:
            pytest.skip("Loopback TCP blocked in sandbox")

    # Seed one fixture track via CLI
    cli_env = {"YOUTUBE_PROVIDER": "fixture", "EVIDENCE_DB": str(db)}
    receipt = _run_cli(
        ["ingest", "abcdefghijk", "--track-id", "demo-en", "--origin", "synthetic"], cli_env
    )
    sid = receipt["source_id"]

    proc = subprocess.Popen(
        [str(RUST_CLI), "remote"],
        env={
            "YOUTUBE_PROVIDER": "fixture",
            "EVIDENCE_DB": str(db),
            "REMOTE_WAL": "true",
            "REMOTE_PORT": str(port),
            "REMOTE_ACTORS": json.dumps(actors),
            "MCP_TEXT_CONTENT": "omit",
        },
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    try:
        base = f"http://127.0.0.1:{port}"
        headers = {
            "Authorization": f"Bearer {token}",
            "Accept": "application/json, text/event-stream",
            "MCP-Protocol-Version": "2025-11-25",
        }
        deadline = time.monotonic() + 5.0
        ready = False
        while time.monotonic() < deadline:
            try:
                r = httpx.post(
                    f"{base}/mcp",
                    headers=headers,
                    json={
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "initialize",
                        "params": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": {},
                            "clientInfo": {"name": "parity", "version": "1"},
                        },
                    },
                    trust_env=False,
                )
                if r.status_code == 200:
                    ready = True
                    break
            except httpx.HTTPError:
                time.sleep(0.05)
        assert ready, "Rust remote HTTP MCP did not start"

        # Missing auth -> 401
        r401 = httpx.post(
            f"{base}/mcp", json={"jsonrpc": "2.0", "id": 2, "method": "ping"}, trust_env=False
        )
        assert r401.status_code == 401

        # Origin header -> 403
        r403 = httpx.post(
            f"{base}/mcp",
            headers={**headers, "Origin": "https://evil.example"},
            json={"jsonrpc": "2.0", "id": 3, "method": "ping"},
            trust_env=False,
        )
        assert r403.status_code == 403

        # Reader lookup succeeds with omit text content
        r_ok = httpx.post(
            f"{base}/mcp",
            headers=headers,
            json={
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "get_evidence", "arguments": {"evidence_id": f"{sid}:1"}},
            },
            trust_env=False,
        )
        assert r_ok.status_code == 200
        body = r_ok.json()
        assert body["result"]["isError"] is False
        assert body["result"]["content"] == []
        assert body["result"]["structuredContent"]["evidence_id"] == f"{sid}:1"

        # Reader RBAC denies diagnostics
        r_deny = httpx.post(
            f"{base}/mcp",
            headers=headers,
            json={
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {"name": "diagnostics", "arguments": {"request": {}}},
            },
            trust_env=False,
        )
        assert r_deny.json()["result"]["isError"] is True
    finally:
        proc.terminate()
        proc.wait(timeout=5)


@pytest.mark.parametrize("version", [3, 4, 5])
@pytest.mark.parametrize("broken", [False, True])
def test_rust_upgrade_schema3_4_5_to_12_and_rollback(tmp_path, version, broken):
    """Rust migrates schema 3, 4, and 5 DBs to schema 12 transactionally and rolls back on failure."""
    path = tmp_path / f"legacy_v{version}_{broken}.db"
    rows = [Segment(start=1.1, end=2.0, text="Synthetic migration evidence")]
    sid = version_id("abcdefghijk", Provenance(origin="fixture"), rows)
    with closing(sqlite3.connect(path)) as db, db:
        _create_index(db, set())
        _create_investigations(db)
        _create_lifecycle(db)
        db.execute(
            "INSERT INTO sources(id,video,origin,added) VALUES(?,?,?,?)",
            (sid, "abcdefghijk", "fixture", "2026-01-01"),
        )
        db.execute(
            "INSERT INTO passages(source_id,ordinal,start,end,text) VALUES(?,1,1.1,2,?)",
            (sid, rows[0].text),
        )
        db.execute(
            "INSERT INTO media_jobs(id,video,state,created) VALUES(?,?,'queued',0)",
            ("a" * 32, "abcdefghijk"),
        )
        if version >= 4:
            db.execute("ALTER TABLE sources ADD COLUMN acquisition TEXT")
            db.execute("ALTER TABLE media_jobs ADD COLUMN input_kind TEXT NOT NULL DEFAULT 'local'")
            db.execute("PRAGMA user_version=4")
        if version == 5:
            db.execute("ALTER TABLE sources ADD COLUMN chapters TEXT NOT NULL DEFAULT '[]'")
            db.execute("PRAGMA user_version=5")
        if broken and version == 5:
            db.execute("CREATE TABLE result_sets(conflict TEXT)")
        elif broken and version == 4:
            db.execute("ALTER TABLE sources ADD COLUMN chapters TEXT")
        elif broken:
            db.execute("ALTER TABLE media_jobs ADD COLUMN input_kind TEXT")

    env = {"YOUTUBE_PROVIDER": "fixture", "EVIDENCE_DB": str(path)}
    if broken:
        proc = subprocess.run(
            [str(RUST_CLI), "maintenance", "{}"],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        assert proc.returncode != 0
        with closing(sqlite3.connect(path)) as db:
            assert db.execute("PRAGMA user_version").fetchone()[0] == version
            assert db.execute("SELECT id FROM sources").fetchone()[0] == sid
        return

    maint = _run_cli(["maintenance", "{}"], env)
    assert maint["backup"]["schema"] == 12
    assert maint["backup"]["fts"] == "ok"
    found = _run_cli(["search", "synthetic"], env)
    assert len(found) == 1
    assert found[0]["evidence_id"] == f"{sid}:1"
    with closing(sqlite3.connect(path)) as db:
        assert db.execute("PRAGMA user_version").fetchone()[0] == 12
        assert db.execute("SELECT chapters FROM sources").fetchone()[0] == "[]"
        assert db.execute("SELECT title,enriched,languages FROM sources").fetchone() == (
            None,
            0,
            None,
        )


def test_rust_upgrade_schema10_to_12_preserves_enriched_flag(tmp_path):
    """Rust upgrades schema 10 DBs to schema 12 and backfills enriched=1 for channel-bearing rows."""
    path = tmp_path / "v10.db"
    rows = [Segment(start=1.1, end=2.0, text="Synthetic migration evidence")]
    store = Store(path)
    sid_plain = store.ingest("abcdefghijk", [rows[0].model_dump()], "fixture")["source_id"]
    sid_enriched = store.save(
        "abcdefghijk",
        rows,
        Provenance(origin="enriched-demo", channel="Two Minute Papers"),
        enriched=True,
    ).source_id
    with closing(sqlite3.connect(path)) as db, db:
        db.execute("PRAGMA foreign_keys=OFF")
        db.execute("ALTER TABLE sources DROP COLUMN languages")
        db.execute("ALTER TABLE sources DROP COLUMN title")
        db.execute("ALTER TABLE sources DROP COLUMN enriched")
        db.execute("PRAGMA user_version=10")

    env = {"YOUTUBE_PROVIDER": "fixture", "EVIDENCE_DB": str(path)}
    maint = _run_cli(["maintenance", "{}"], env)
    assert maint["backup"]["schema"] == 12
    assert maint["backup"]["fts"] == "ok"
    with closing(sqlite3.connect(path)) as db:
        assert db.execute("PRAGMA user_version").fetchone()[0] == 12
        flags = dict(db.execute("SELECT id,enriched FROM sources").fetchall())
        assert flags == {sid_plain: 0, sid_enriched: 1}


@pytest.mark.parametrize("archive_name", ["v1.json", "v2.json"])
def test_rust_archived_contracts_v1_v2_replay_parity_with_python(tmp_path, archive_name):
    """Rust and Python produce identical outputs when replaying archived contracts/v1.json and v2.json."""
    archived = json.loads((ROOT / "contracts" / archive_name).read_text(encoding="utf-8"))
    py_params = StdioServerParameters(
        command=sys.executable,
        args=[str(ROOT / "server.py")],
        env={
            "YOUTUBE_PROVIDER": "fixture",
            "EVIDENCE_DB": str(tmp_path / f"py_{archive_name}.sqlite3"),
            "MCP_PROFILE": "complete",
        },
    )
    rs_params = StdioServerParameters(
        command=str(RUST_MCP),
        args=[],
        env={
            "YOUTUBE_PROVIDER": "fixture",
            "EVIDENCE_DB": str(tmp_path / f"rs_{archive_name}.sqlite3"),
            "MCP_PROFILE": "complete",
        },
    )

    def normalize(obj):
        if isinstance(obj, dict):
            return {
                k: (
                    "<TS>"
                    if k in ("added", "extracted_at") and isinstance(v, str)
                    else normalize(v)
                )
                for k, v in obj.items()
            }
        if isinstance(obj, list):
            return [normalize(item) for item in obj]
        return obj

    async def run_one(params):
        outputs = []
        async with stdio_client(params) as (read, write), ClientSession(read, write) as session:
            await session.initialize()
            for case in archived["calls"]:
                reply = await session.call_tool(case["name"], case["arguments"])
                if archive_name != "v1.json":
                    assert reply.isError is case["isError"], (
                        archive_name,
                        case["name"],
                        reply.content,
                    )
                outputs.append((case["name"], reply.isError, normalize(reply.structuredContent)))
        return outputs

    py_out = asyncio.run(run_one(py_params))
    rs_out = asyncio.run(run_one(rs_params))
    assert rs_out == py_out


def _serve_and_call(command, args, db, calls, text_content="pretty"):
    params = StdioServerParameters(
        command=command,
        args=args,
        env={
            "YOUTUBE_PROVIDER": "fixture",
            "EVIDENCE_DB": str(db),
            "MCP_PROFILE": "complete",
            "MCP_TEXT_CONTENT": text_content,
        },
    )

    async def run():
        async with stdio_client(params) as (read, write), ClientSession(read, write) as session:
            await session.initialize()
            replies = []
            for name, arguments in calls:
                reply = await session.call_tool(name, arguments)
                replies.append(
                    (
                        reply.isError,
                        json.dumps(reply.structuredContent, ensure_ascii=False),
                        [block.text for block in reply.content],
                    )
                )
            return replies

    return asyncio.run(run())


def test_rust_python_export_audit_text_and_summary_parity(tmp_path):
    """Exports, audit key order, list_sources summary, accent default and pretty text blocks match byte for byte."""
    seed = tmp_path / "seed.sqlite3"
    store = Store(seed)
    receipt = store.save(
        "abcdefghijk",
        [
            Segment(start=0.0, end=3.5, text='Bugetul primăriei și "asistenți" <b>&</b>'),
            Segment(start=3.5, end=6.0, text="=SUM(A1) Primarii discută despre AI"),
            Segment(start=6.0, end=9.25, text="\u200b+cmd J'ai un avis sur ai et primarie 😀"),
        ],
        Provenance(origin="Synthetic parity fixture", language="ro"),
        chapters=[Chapter(start=0.0, title="Început")],
    )
    sid = receipt.source_id
    ids = [f"{sid}:1", f"{sid}:2", f"{sid}:3"]
    calls = [
        ("export_evidence", {"request": {"evidence_ids": ids, "confirm": True, "format": fmt}})
        for fmt in ("json", "jsonl", "csv", "markdown", "html", "graphml", "bundle")
    ]
    calls += [
        (
            "audit_citations",
            {
                "request": {
                    "claims": [
                        {"text": "gone", "citations": [{"evidence_id": f"{sid}:99"}]},
                        {
                            "text": "quoted",
                            "citations": [{"evidence_id": ids[0], "quote": "Bugetul"}],
                        },
                        {"text": "plain", "citations": [{"evidence_id": ids[1], "start": 3.5}]},
                        {"text": "bad", "citations": [{"evidence_id": ids[2], "quote": "nope"}]},
                        {"text": "none", "citations": []},
                    ]
                }
            },
        ),
        ("list_sources", {"view": "summary"}),
        ("list_sources", {}),
        ("find_evidence", {"query": "primărie", "word_mode": "romanian"}),
        (
            "find_evidence",
            {"query": "primărie", "word_mode": "romanian", "accent_insensitive": True},
        ),
        ("find_evidence", {"query": "zzzzzz"}),
        ("get_transcript", {"source_id": sid}),
    ]
    outputs = {}
    for name, command, args in (
        ("python", sys.executable, [str(ROOT / "server.py")]),
        ("rust", str(RUST_MCP), []),
    ):
        db = tmp_path / f"{name}.sqlite3"
        db.write_bytes(seed.read_bytes())
        outputs[name] = _serve_and_call(command, args, db, calls)
    for (name, _), py, rs in zip(calls, outputs["python"], outputs["rust"], strict=True):
        assert not py[0], (name, py)
        assert rs == py, name
    romanian = json.loads(outputs["rust"][10][1])["result"]
    assert len(romanian) == 1 and len(json.loads(outputs["rust"][11][1])["result"]) == 3
    assert outputs["rust"][12][2] == []


@pytest.mark.skipif(
    not os.environ.get("RAW_PANEL_DUMPS"),
    reason="Set RAW_PANEL_DUMPS to a directory of authorized raw panel dumps (*.txt)",
)
def test_rust_python_raw_panel_dump_parity(tmp_path):
    """Opt-in: Rust and Python import every local raw panel dump identically, with and without duration."""
    from youtube_investigator.parsers import parse_document

    root = Path(os.environ["RAW_PANEL_DUMPS"])
    dumps = sorted(root.glob("*.txt"))
    assert dumps
    for dump in dumps:
        rows, _ = parse_document(dump.read_bytes(), "txt")
        for duration in (None, rows[-1].start + 30):
            want, want_chapters = parse_document(dump.read_bytes(), "txt", duration=duration)
            env = {
                "YOUTUBE_PROVIDER": "fixture",
                "EVIDENCE_DB": str(tmp_path / f"{dump.stem}-{duration}.sqlite3"),
                "IMPORT_ROOT": str(root),
            }
            args = ["ingest", dump.stem, dump.name, "--origin", "Raw panel parity"]
            receipt = _run_cli(args + (["--duration", str(duration)] if duration else []), env)
            got = []
            while True:
                page = _run_cli(
                    ["transcript", receipt["source_id"], "--offset", str(len(got))], env
                )
                got += page
                if len(page) < 100:
                    break
            source = _run_cli(["source", receipt["source_id"]], env)
            assert [(r["start"], r["end"], r["text"], r.get("language")) for r in got] == [
                (s.start, s.end, s.text, s.language) for s in want
            ], dump.name
            assert [(c["start"], c["title"]) for c in source["chapters"]] == [
                (c.start, c.title) for c in want_chapters
            ], dump.name
