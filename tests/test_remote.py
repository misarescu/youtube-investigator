import asyncio
import hashlib
import json
from contextlib import asynccontextmanager
from threading import Barrier

import httpx
import pytest
from mcp import ClientSession
from mcp.client.streamable_http import streamable_http_client
from pydantic import ValidationError

from youtube_investigator.remote import TOOLS, RemoteSettings, create_app
from youtube_investigator.storage import Store

URL = "http://127.0.0.1:8765/mcp"


def token(name):
    return hashlib.sha256(f"offline fixture {name}".encode()).hexdigest()


def actor(name, role):
    return {"name": name, "role": role, "sha256": hashlib.sha256(token(name).encode()).hexdigest()}


@pytest.fixture(autouse=True)
def remote_env(monkeypatch):
    monkeypatch.delenv("REMOTE_ACTORS", raising=False)
    monkeypatch.delenv("REMOTE_PORT", raising=False)
    monkeypatch.delenv("REMOTE_WAL", raising=False)
    monkeypatch.setenv("YOUTUBE_PROVIDER", "fixture")


def test_fail_closed(monkeypatch):
    reader = actor("alice", "reader")
    for actors in (
        [],
        [actor("local", "worker")],
        [actor("alice", "owner")],
        [reader, actor("alice", "administrator")],
        [reader, {**reader, "name": "bob"}],
        [{**reader, "sha256": "bad"}],
        [{**reader, "workspace": "/tmp"}],
    ):
        with pytest.raises(ValidationError):
            RemoteSettings(remote_actors=actors)
    with pytest.raises(ValidationError):
        RemoteSettings()
    monkeypatch.setenv("REMOTE_ACTORS", json.dumps([reader]))
    assert RemoteSettings().remote_actors[0].name == "alice"
    monkeypatch.delenv("EVIDENCE_DB")
    with pytest.raises(ValidationError):
        RemoteSettings()
    with pytest.raises(ValidationError):
        RemoteSettings(evidence_db="relative.db")


@asynccontextmanager
async def session(app, name):
    async with (
        httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app),
            headers={"Authorization": f"Bearer {token(name)}"},
        ) as client,
        streamable_http_client(URL, http_client=client) as (read, write, session_id),
        ClientSession(read, write) as mcp,
    ):
        await mcp.initialize()
        assert session_id() is None
        yield mcp


def test_request_boundary(caplog):
    app = create_app(RemoteSettings(remote_actors=[actor("alice", "reader")]))
    auth = ("Authorization", f"Bearer {token('alice')}")

    async def run():
        async with (
            app.lifespan_context(app),
            httpx.AsyncClient(transport=httpx.ASGITransport(app=app)) as client,
        ):
            for headers in ([], [auth, auth], [("Authorization", f"Bearer {token('other')}")]):
                response = await client.post(URL, headers=headers)
                assert response.status_code == 401
                assert response.headers["WWW-Authenticate"] == "Bearer"
            for header, status in (("Host", 421), ("Origin", 403)):
                response = await client.post(URL, headers=[auth, (header, "untrusted.invalid")])
                assert response.status_code == status
            assert (await client.get(URL, headers=[auth])).status_code == 405
            assert (await client.post(URL + "?workspace=other", headers=[auth])).status_code == 403
            assert (await client.post(URL, headers=[auth])).status_code == 400

    asyncio.run(run())
    assert token("alice") not in caplog.text


def test_privileged_tools_are_scoped_even_before_registration():
    for tool, roles in {
        "investigate": {"investigator"},
        "list_caption_tracks": {"investigator"},
        "analyze": {"investigator"},
        "submit_finding": {"investigator"},
        "coordinate": {"worker", "administrator"},
        "review_finding": {"reviewer"},
        "audit_citations": {"reviewer", "administrator"},
        "export_evidence": {"reviewer", "administrator"},
        "events": {"administrator"},
    }.items():
        assert {role for role, tools in TOOLS.items() if tool in tools} == roles


def test_roles_and_workspace_isolation(tmp_path):
    roles = ["reader", "investigator", "worker", "reviewer", "administrator"]
    app = create_app(RemoteSettings(remote_actors=[actor(role, role) for role in roles]))
    other = create_app(
        RemoteSettings(evidence_db=tmp_path / "other.db", remote_actors=[actor("other", "reader")])
    )

    async def run():
        async with app.lifespan_context(app), other.lifespan_context(other):
            plan = {
                "request": {
                    "search": {"query": "revenue"},
                    "discovery": ["revenue"],
                    "authorized_tracks": {"abcdefghijk": "demo-en"},
                    "origin": "Synthetic fixture",
                }
            }
            for role in roles:
                async with session(app, role) as client:
                    tools = {t.name for t in (await client.list_tools()).tools}
                    assert not tools.intersection(
                        {
                            "delete_source",
                            "expire_sources",
                            "ingest_video",
                            "ingest_transcript",
                            "refresh_source",
                            "acquire_audio",
                            "submit_job",
                            "retry_job",
                            "cancel_job",
                        }
                    )
                    assert ("investigate" in tools) == (role == "investigator")
                    assert ("coordinate" in tools) == (role in {"worker", "administrator"})
                    result = await client.call_tool("investigate", plan)
                    if role == "investigator":
                        assert not result.isError, result.content
                        assert result.structuredContent["coverage"]["indexed"] == 1
                    else:
                        assert result.isError
                    if role == "worker":
                        result = await client.call_tool(
                            "coordinate",
                            {
                                "request": {"action": "create", "title": "Synthetic task"},
                                "actor": "administrator",
                            },
                        )
                        assert not result.isError, result.content
                        assert result.structuredContent["creator"] == "worker"
            async with session(app, "reader") as reader, session(other, "other") as outsider:
                args = {"request": {"query": "revenue"}}
                found = await reader.call_tool("research_results", args)
                assert found.structuredContent["items"]
                empty = await outsider.call_tool("research_results", args)
                assert empty.structuredContent["items"] == []
                source = found.structuredContent["sources"][0]
                assert (await outsider.call_tool("get_source", {"source_id": source})).isError
                denied = await reader.call_tool(
                    "delete_source", {"source_id": source, "confirm": True}
                )
                assert denied.isError
                assert not (await reader.call_tool("get_source", {"source_id": source})).isError

    asyncio.run(run())


@pytest.mark.parametrize("wal", [False, True])
def test_simultaneous_clients_keep_separate_identities(monkeypatch, wal):
    identities = [actor("alice", "reader"), actor("bob", "worker")]
    settings = RemoteSettings(remote_actors=identities, remote_wal=wal)
    app = create_app(settings)
    from contextlib import closing

    with closing(Store(settings=settings).connect()) as db:
        assert db.execute("PRAGMA journal_mode").fetchone()[0] == ("wal" if wal else "delete")
    barrier = Barrier(2, timeout=5)
    original = Store.search_window

    def search(store, query, **kwargs):
        assert store.settings.agent_name == query
        barrier.wait()
        return original(store, query, **kwargs)

    monkeypatch.setattr(Store, "search_window", search)

    async def request(name):
        async with session(app, name) as client:
            result = await client.call_tool("research_results", {"request": {"query": name}})
            assert not result.isError, result.content

    async def run():
        async with app.lifespan_context(app):
            await asyncio.gather(request("alice"), request("bob"))

    asyncio.run(run())
