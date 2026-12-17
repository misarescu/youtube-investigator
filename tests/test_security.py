"""Regression tests for the v1.2 security review.

Request origin checks, body and time limits, bounded parsing and decoding,
audit of refused calls and private file modes.
"""

import asyncio
import hashlib
import logging
import os
import sqlite3
import sys
import time
from contextlib import closing

import httpx
import pytest
from fastapi.testclient import TestClient

from youtube_investigator import parsers, semantic
from youtube_investigator.api import create_app as create_api
from youtube_investigator.config import Settings, configure_logging
from youtube_investigator.mcp_server import create_server
from youtube_investigator.parsers import parse_document
from youtube_investigator.providers import ProviderError
from youtube_investigator.providers import youtube as provider_module
from youtube_investigator.providers.youtube import MAX_RETRY_SECONDS, YouTube, retry_seconds
from youtube_investigator.readers import READ_LIMIT, readers
from youtube_investigator.remote import (
    MAX_BODY_BYTES,
    TOOLS,
    RemoteSettings,
    _Caller,
    _Endpoint,
)
from youtube_investigator.remote import create_app as create_remote
from youtube_investigator.storage import Store
from youtube_investigator.transcription import decode
from youtube_investigator.web import PROTECT, Window

URL = "http://127.0.0.1:8765/mcp"
TOKEN = hashlib.sha256(b"offline fixture reader").hexdigest()
AUTH = ("Authorization", f"Bearer {TOKEN}")
ENDLESS = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c) SELECT count(*) FROM c"

posix = pytest.mark.skipif(sys.platform == "win32", reason="POSIX file modes and shell scripts")


def protected(response) -> bool:
    return all(response.headers[name.decode()] == value.decode() for name, value in PROTECT)


def remote(requests_per_minute=60, **options):
    actor = {
        "name": "reader",
        "role": "reader",
        "requests_per_minute": requests_per_minute,
        "sha256": hashlib.sha256(TOKEN.encode()).hexdigest(),
    }
    return create_remote(
        RemoteSettings(youtube_provider="fixture", remote_actors=[actor], **options)
    )


# Parsers


def test_hostile_transcripts_parse_in_linear_time():
    started = time.perf_counter()
    # A voice tag that never closes used to backtrack exponentially.
    cue = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\n<v" + b".a" * 5000 + b"\n"
    try:
        parse_document(cue, "vtt")
    except ValueError:
        pass
    # Cues that share one start time used to rescan every later cue.
    same = b"".join(b"0:01\nword\n" for _ in range(60_000))
    rows, _ = parse_document(same, "yt_transcript", max_segments=60_000)
    assert len(rows) == 60_000
    assert {row.end for row in rows} == {2.0}
    assert time.perf_counter() - started < 10


def test_spoken_labels_compile_a_fixed_number_of_patterns():
    parsers._label_shape.cache_clear()
    lines = []
    for second in range(1, 20_000):
        hours, rest = divmod(second, 3600)
        minutes, seconds = divmod(rest, 60)
        spoken = ", ".join(
            f"{value} {unit}{'' if value == 1 else 's'}"
            for value, unit in ((hours, "hour"), (minutes, "minute"), (seconds, "second"))
            if value
        )
        lines.append(f"{hours}:{minutes:02}:{seconds:02}\n{spoken}\nword {second}\n")
    rows, _ = parse_document("".join(lines).encode(), "yt_transcript")
    assert len(rows) == 19_999
    assert rows[0].text == "word 1"
    # One pattern per combination of units shown, never one per timestamp.
    assert parsers._label_shape.cache_info().currsize <= 64


# Media decoding


def fake_ffmpeg(tmp_path, monkeypatch, script):
    folder = tmp_path / "bin"
    folder.mkdir()
    tool = folder / "ffmpeg"
    tool.write_text("#!/bin/sh\n" + script)
    tool.chmod(0o755)
    monkeypatch.setenv("PATH", f"{folder}{os.pathsep}{os.environ['PATH']}")
    media = tmp_path / "media.wav"
    media.write_bytes(b"synthetic")
    return media


@posix
def test_decoder_output_is_counted_not_trusted(tmp_path, monkeypatch):
    media = fake_ffmpeg(tmp_path, monkeypatch, "exec yes aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n")
    started = time.perf_counter()
    with media.open("rb") as stream, pytest.raises(ValueError, match="MAX_MEDIA_SECONDS"):
        decode(stream, Settings(max_media_seconds=1, decode_timeout=30))
    assert time.perf_counter() - started < 10


@posix
def test_decoder_is_stopped_at_its_deadline(tmp_path, monkeypatch):
    media = fake_ffmpeg(tmp_path, monkeypatch, "exec sleep 60\n")
    started = time.perf_counter()
    with media.open("rb") as stream, pytest.raises(ValueError, match="Media decode timeout"):
        decode(stream, Settings(decode_timeout=1))
    assert time.perf_counter() - started < 10


@posix
def test_decoder_receives_no_credentials(tmp_path, monkeypatch):
    seen = tmp_path / "seen.env"
    media = fake_ffmpeg(tmp_path, monkeypatch, f"env > '{seen}'\nprintf ab\n")
    monkeypatch.setenv("YOUTUBE_API_KEY", "secret-api-key")
    monkeypatch.setenv("NOTIFICATION_TOKEN", "secret-notification-token")
    with media.open("rb") as stream:
        assert decode(stream, Settings()) == b"ab"
    names = {line.split("=", 1)[0] for line in seen.read_text().splitlines()}
    assert "PATH" in names
    assert not names & {"YOUTUBE_API_KEY", "NOTIFICATION_TOKEN", "EVIDENCE_DB", "HOME"}


def test_decoder_must_resolve_to_an_absolute_path(tmp_path, monkeypatch):
    monkeypatch.setenv("PATH", "")
    media = tmp_path / "media.wav"
    media.write_bytes(b"synthetic")
    with media.open("rb") as stream, pytest.raises(ValueError, match="Install FFmpeg"):
        decode(stream, Settings())


# Local API


def test_local_api_refuses_requests_a_web_page_could_cause(app):
    with TestClient(create_api(app), base_url="http://127.0.0.1") as client:
        path = "/search?query=evidence"
        plain = client.get(path)
        assert plain.status_code == 200
        assert protected(plain)
        assert client.get(path, headers={"Host": "localhost"}).status_code == 200
        # Typed into the address bar, or fetched by a page this API served.
        for value in ("none", "same-origin"):
            assert client.get(path, headers={"Sec-Fetch-Site": value}).status_code == 200
        for name, value in (
            ("Origin", "https://evil.example"),
            ("Origin", "null"),
            ("Sec-Fetch-Site", "cross-site"),
            ("Sec-Fetch-Site", "same-site"),
        ):
            refused = client.get(path, headers={name: value})
            assert refused.status_code == 403, (name, value)
            assert protected(refused)
            assert "evidence_id" not in refused.text
        # A name that resolves to loopback (DNS rebinding) is not this server.
        for host in ("evil.example", "testserver", "127.0.0.1.evil.example"):
            refused = client.get(path, headers={"Host": host})
            assert refused.status_code == 400, host
            assert protected(refused)
        # The interactive pages would load third-party scripts into this origin.
        assert client.get("/docs").status_code == 404
        assert client.get("/redoc").status_code == 404


# Remote MCP endpoint


def test_remote_endpoint_checks_the_peer_before_reading_its_body():
    app = remote()

    async def chunks():
        yield b"{}"

    async def run():
        async with (
            app.lifespan_context(app),
            httpx.AsyncClient(transport=httpx.ASGITransport(app=app)) as client,
        ):
            for value in ("cross-site", "same-site"):
                refused = await client.post(URL, headers=[AUTH, ("Sec-Fetch-Site", value)])
                assert refused.status_code == 403
                assert protected(refused)
            # No credential: refused from the request head, whatever the size.
            huge = b"x" * (MAX_BODY_BYTES + 1)
            assert (await client.post(URL, content=huge)).status_code == 401
            assert (await client.post(URL, headers=[AUTH], content=huge)).status_code == 413
            assert (await client.post(URL, headers=[AUTH], content=chunks())).status_code == 411
            for length in ("-1", "1e3", "+5", ""):
                refused = await client.post(URL, headers=[AUTH, ("Content-Length", length)])
                assert refused.status_code == 411, length
            accepted = await client.post(
                URL,
                headers=[AUTH, ("Accept", "application/json, text/event-stream")],
                json={"jsonrpc": "2.0", "id": 1, "method": "ping"},
            )
            assert accepted.status_code == 200
            assert protected(accepted)

    asyncio.run(run())


def test_remote_endpoint_limits_requests_per_actor():
    # One request a minute allows 4 * 1 + 60 requests of any kind.
    app = remote(requests_per_minute=1)

    async def run():
        async with (
            app.lifespan_context(app),
            httpx.AsyncClient(transport=httpx.ASGITransport(app=app)) as client,
        ):
            for _ in range(64):
                assert (await client.post(URL, headers=[AUTH])).status_code == 400
            limited = await client.post(URL, headers=[AUTH])
            assert limited.status_code == 429
            assert limited.headers["Retry-After"] == "60"
            assert protected(limited)

    asyncio.run(run())


def test_remote_endpoint_limits_calls_in_flight_per_actor():
    async def run():
        entered = asyncio.Event()
        release = asyncio.Event()

        async def slow(scope, receive, send):
            assert not any(name.lower() == b"authorization" for name, _ in scope["headers"])
            entered.set()
            await release.wait()
            await send({"type": "http.response.start", "status": 200, "headers": []})
            await send({"type": "http.response.body", "body": b"done"})

        key = hashlib.sha256(TOKEN.encode()).hexdigest()
        endpoint = _Endpoint("127.0.0.1:8765", {key: _Caller(slow, 60, concurrency=1)})
        async with httpx.AsyncClient(transport=httpx.ASGITransport(app=endpoint)) as client:
            first = asyncio.create_task(client.post(URL, headers=[AUTH]))
            await entered.wait()
            busy = await client.post(URL, headers=[AUTH])
            assert busy.status_code == 429
            assert busy.headers["Retry-After"] == "1"
            release.set()
            assert (await first).status_code == 200
            assert (await client.post(URL, headers=[AUTH])).status_code == 200

    asyncio.run(run())


def test_request_window_counts_one_minute(monkeypatch):
    window = Window(2)
    assert window.admit() and window.admit()
    assert not window.admit()
    start = time.monotonic()
    monkeypatch.setattr(time, "monotonic", lambda: start + 61)
    assert window.admit()
    assert not Window(0).admit()


def test_refused_tool_calls_are_audited_without_storing_the_requested_name(tmp_path):
    from youtube_investigator.ingestion import Investigator

    app = Investigator(Settings(youtube_provider="fixture", audit_calls=True, agent_name="reader"))
    server = create_server(app, allowed=TOOLS["reader"])
    injected = "x'; DROP TABLE audit_log; --\n# HELP forged"
    for name in (injected, "maintenance", "no_such_tool"):
        with pytest.raises(Exception, match="Unknown tool"):
            asyncio.run(server.call_tool(name, {}))
    with closing(app.store.connect()) as db:
        rows = [tuple(row) for row in db.execute("SELECT operation,outcome FROM audit_log")]
    assert rows == [("refused", "error")] * 3


def test_refused_calls_stay_inside_the_actor_request_window():
    from youtube_investigator.ingestion import Investigator
    from youtube_investigator.operations import refused

    app = Investigator(
        Settings(
            youtube_provider="fixture",
            audit_calls=True,
            agent_name="reader",
            actor_requests_per_minute=2,
        )
    )
    for _ in range(5):
        refused(app.store)
    with closing(app.store.connect()) as db:
        assert db.execute("SELECT count(*) FROM audit_log").fetchone()[0] == 2


def test_sdk_request_logs_are_dropped(caplog):
    configure_logging()
    root = logging.getLogger()
    try:
        sdk = logging.LogRecord(
            "root", logging.WARNING, "/site-packages/mcp/server/lowlevel/server.py", 1,
            "Failed to validate request: %s", ("private query",), None,
        )  # fmt: skip
        own = logging.LogRecord(
            "youtube_investigator.jobs", logging.WARNING,
            "/app/youtube_investigator/jobs.py", 1, "worker stopped", (), None,
        )  # fmt: skip
        assert not root.filter(sdk)
        assert root.filter(own)
    finally:
        for item in list(root.filters):
            root.removeFilter(item)


# Storage


def test_a_read_past_its_deadline_is_stopped(app, tmp_path):
    pool = readers(app.store.path)
    with pytest.raises(ValueError) as stopped, pool.read(0) as db:
        db.execute(ENDLESS).fetchone()
    assert str(stopped.value) == READ_LIMIT
    with app.store.read() as db:
        assert db.execute("SELECT 1").fetchone()[0] == 1
        # Readers cannot write.
        with pytest.raises(sqlite3.OperationalError):
            db.execute("CREATE TABLE t(x)")
    # A reader cannot be made to create a database.
    absent = tmp_path / "absent.sqlite3"
    with pytest.raises(sqlite3.OperationalError), readers(absent).read():
        pass
    assert not absent.exists()


def test_remote_reads_default_to_a_shorter_deadline():
    assert Settings().read_timeout == 30
    actor = {"name": "reader", "role": "reader", "sha256": "0" * 64}
    assert RemoteSettings(remote_actors=[actor]).read_timeout == 10
    for value in (0, 3601):
        with pytest.raises(ValueError):
            Settings(read_timeout=value)


@posix
def test_a_new_database_is_readable_by_its_owner_only(tmp_path):
    path = tmp_path / "private.sqlite3"
    store = Store(path)
    assert path.stat().st_mode & 0o777 == 0o600
    # An existing file keeps the mode its operator chose.
    path.chmod(0o640)
    store.connect().close()
    assert path.stat().st_mode & 0o777 == 0o640


# Providers


def test_a_provider_cannot_impose_a_wait_longer_than_a_day():
    assert retry_seconds("30") == 30
    assert retry_seconds("0") == 1
    assert retry_seconds("999999999") == MAX_RETRY_SECONDS
    assert retry_seconds("Fri, 31 Dec 9999 23:59:59 GMT") == MAX_RETRY_SECONDS
    assert retry_seconds("Thu, 01 Jan 1970 00:00:00 GMT") == 1
    assert retry_seconds("soon") == 60


def test_provider_download_is_uncompressed_and_bounded_in_time(monkeypatch):
    seen = []

    def slow():
        yield b'{"items":'
        time.sleep(0.05)
        yield b"[]}"

    def handler(request):
        seen.append(request.headers["Accept-Encoding"])
        return httpx.Response(200, content=slow())

    provider = YouTube(Settings(youtube_api_key="test-key"), httpx.MockTransport(handler))
    assert provider.api("search", q="one") == {"items": []}
    assert seen == ["identity"]
    # The whole response has one deadline, however slowly it arrives.
    monkeypatch.setattr(provider_module, "TIMEOUT", 0.01)
    with pytest.raises(ProviderError, match="network request failed"):
        provider.api("search", q="two")


# Semantic model


def test_semantic_model_is_parsed_once_until_its_file_changes(tmp_path, monkeypatch):
    path = tmp_path / "model.json"
    path.write_text('{"name":"m","revision":"1","vectors":{"alpha":[1,0]},"translations":{}}')
    reads = []
    original = semantic.read_import

    def counting(*args, **kwargs):
        reads.append(args)
        return original(*args, **kwargs)

    monkeypatch.setattr(semantic, "read_import", counting)
    semantic._loaded.clear()
    first = semantic._load(path)
    first[2]["name"] = "changed by a caller"
    second = semantic._load(path)
    assert len(reads) == 1
    assert second[2]["name"] == "m"
    path.write_text('{"name":"m","revision":"22","vectors":{"alpha":[1,0]},"translations":{}}')
    assert semantic._load(path)[2]["revision"] == "22"
    assert len(reads) == 2
