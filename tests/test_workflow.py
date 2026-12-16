import asyncio
import sys
from contextlib import closing

import pytest
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

from youtube_investigator.ingestion import Investigator
from youtube_investigator.workflow import RunRequest, investigate

VIDEO = "abcdefghijk"
PLAN = {
    "search": {"query": "revenue", "save": True},
    "discovery": ["revenue"],
    "origin": "Synthetic fixture",
    "authorized_tracks": {VIDEO: "demo-en"},
}


def test_one_call_and_limits(app):
    app.store.ingest(
        "bbbbbbbbbbb", [{"text": "revenue", "start": 0, "end": 1}], "Synthetic unrelated"
    )
    result = investigate(app, RunRequest(**PLAN))
    assert result["state"] == "complete" and result["results"]["total"] == 1
    assert result["results"]["items"][0][2] == 12 and not result["incomplete"]
    local = investigate(app, RunRequest(search={"query": "revenue", "limit": 1, "save": True}))
    assert local["results"]["total"] == 2
    # Paging (partial=True) must not mark coverage as incomplete when search is not truncated.
    assert local["results"]["partial"] is True and local["results"]["truncated"] is False
    assert local["run_id"] and local["scope"] == "local_index"
    assert local["coverage"]["indexed"] == 2
    assert set(local["coverage"]["accessible"]) == {VIDEO, "bbbbbbbbbbb"}
    assert not local["incomplete"]
    # Local runs support uniform resume (reusing set_id) and cancel via run_id.
    resumed = investigate(app, RunRequest(run_id=local["run_id"]))
    assert resumed["run_id"] == local["run_id"] and resumed["results"]["total"] == 2
    assert resumed["results"]["set_id"] == local["results"]["set_id"]
    assert investigate(app, RunRequest(run_id=local["run_id"], cancel=True))["state"] == "cancelled"
    with pytest.raises(ValueError, match="cancelled"):
        investigate(app, RunRequest(run_id=local["run_id"]))
    local_ro = investigate(app, RunRequest(search={"query": "revenue", "language": "ro"}))
    assert local_ro["coverage"]["untranslated"] == sorted([VIDEO, "bbbbbbbbbbb"])
    assert local_ro["incomplete"]
    # Discovery without authorized_tracks labels unattempted videos as not_attempted, not inaccessible.
    unattempted = investigate(app, RunRequest(discovery=["revenue"], search={"query": "revenue"}))
    assert unattempted["coverage"]["not_attempted"] == []  # VIDEO already indexed above
    empty = investigate(app, RunRequest(search={"query": "revenue"}, discovery=["nomatch"]))
    assert empty["results"]["total"] == 0
    with pytest.raises(ValueError):
        RunRequest(**{**PLAN, "origin": None})


def test_language_gap_and_discovery_budget(app):
    result = investigate(
        app, RunRequest(**{**PLAN, "search": {"query": "revenue", "language": "ro"}})
    )
    assert result["coverage"]["accessible"] == [VIDEO]
    assert result["coverage"]["inaccessible"] == []
    assert result["coverage"]["untranslated"] == [VIDEO]
    assert result["results"]["total"] == 0 and result["incomplete"]
    empty = investigate(
        app, RunRequest(discovery=["revenue"], search={"query": "absent", "language": "en"})
    )
    assert empty["results"]["total"] == 0 and not empty["incomplete"]
    limited = investigate(
        app, RunRequest(discovery=["one", "two"], daily_budget=1, search={"query": "revenue"})
    )
    assert limited["budget_limited"] and limited["incomplete"] and limited["spent"] == 1


def test_discovery_without_tracks_reports_not_attempted_not_inaccessible(app):
    result = investigate(app, RunRequest(discovery=["revenue"], search={"query": "revenue"}))
    assert result["coverage"]["inaccessible"] == []
    assert result["coverage"]["not_attempted"] == [VIDEO]
    assert result["coverage"]["unindexed"] == [VIDEO]
    assert result["incomplete"]


def test_recovery_and_fencing(app):
    first = investigate(app, RunRequest(**PLAN, steps=1))
    assert first["state"] == "ready" and not app.store.search("revenue")
    request = RunRequest(run_id=first["run_id"])
    with pytest.raises(ValueError, match="unavailable"):
        investigate(Investigator(app.settings.model_copy(update={"agent_name": "other"})), request)
    with closing(app.store.connect()) as db, db:
        db.execute("UPDATE runs SET until=9999999999")
    with pytest.raises(ValueError, match="busy"):
        investigate(app, request)
    with closing(app.store.connect()) as db, db:
        db.execute("UPDATE runs SET until=0")
    assert investigate(Investigator(app.settings), request)["coverage"]["indexed"] == 1
    assert investigate(app, RunRequest(run_id=first["run_id"], cancel=True))["state"] == "cancelled"
    with pytest.raises(ValueError, match="cancelled"):
        investigate(app, request)


def test_real_stdio_tasks_and_run(app):
    async def run():
        params = StdioServerParameters(
            command=sys.executable,
            args=["server.py"],
            env={"EVIDENCE_DB": str(app.store.path), "YOUTUBE_PROVIDER": "fixture"},
        )
        async with stdio_client(params) as (read, write), ClientSession(read, write) as session:
            await session.initialize()

            async def call(tool, **values):
                result = await session.call_tool(tool, {"request": values})
                assert not result.isError, result.content
                return result.structuredContent

            created = await call("coordinate", action="create", title="synthetic")
            claim = await call("coordinate", action="claim")
            assert claim["task_id"] == created["task_id"]
            found = await call("investigate", **PLAN)
            report = await call("analyze", set_id=found["results"]["set_id"])
            assert report["format"] == "compact"
            reference = report["claims"][0]["evidence_id"]
            bundle = await call(
                "export_evidence", confirm=True, evidence_ids=[reference], format="bundle"
            )
            assert bundle["count"] == 1
            audit = await call(
                "audit_citations",
                claims=[{"text": "Synthetic", "citations": [{"evidence_id": reference}]}],
            )
            assert audit["verification_status"] == "unverified"
            assert (await call("events"))["items"]
            subscription = await call("monitor", action="create", query="revenue")
            await call("monitor", action="tick", monitor_id=subscription["monitor_id"])
            created_finding = await call(
                "submit_finding",
                kind="annotation",
                statement="synthetic",
                evidence_ids=[reference],
                model="local",
                method="fixture",
                version="1",
            )
            assert (await call("findings", finding_id=created_finding["finding_id"]))["items"][0][
                "actor"
            ] == "local"
            await call(
                "coordinate",
                action="complete",
                task_id=claim["task_id"],
                lease=claim["lease"],
                set_id=found["results"]["set_id"],
            )

    asyncio.run(run())
