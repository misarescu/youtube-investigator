import asyncio
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing

from youtube_investigator.operations import DiagnosticsRequest, diagnostics, measured
from youtube_investigator.results import ResultRequest, research_results
from youtube_investigator.workflow import RunRequest, investigate


def _metrics(app):
    values = diagnostics(app.store, DiagnosticsRequest())["metrics"]
    text = diagnostics(app.store, DiagnosticsRequest(format="prometheus"))["content"]
    assert text == "".join(
        f"youtube_investigator_{key} {value}\n" for key, value in sorted(values.items())
    )
    return values


def test_empty_metrics_and_fixed_names(app):
    with closing(app.store.connect()) as db, db:
        db.execute("INSERT INTO counters VALUES(?,1)", ("secret\ninjected 1",))
    values = _metrics(app)
    assert "secret" not in str(values)
    for key in (
        "cache_hits",
        "jobs_shared",
        "discovery_responses",
        "worker_utilization_ratio",
        "media_jobs_queued",
        "tasks_running",
        "youtube_search_reservations",
        "fixture_search_budget",
        "latency_mean_ms",
        "latency_max_ms",
        "calls_per_second",
        "failures",
        "estimated_response_tokens",
    ):
        assert values[key] == 0


def test_instrumented_discovery_and_cost_units(app):
    from youtube_investigator.results import size

    request = RunRequest(search={"query": "revenue"}, discovery=["revenue"])
    result = measured(app.store, "investigate", lambda: investigate(app, request))
    with closing(app.store.connect()) as db, db:
        db.execute(
            "INSERT INTO discovery_quota(provider,day,budget,spent) VALUES('youtube','x',8,3)"
        )
        db.executemany(
            """INSERT INTO media_jobs(id,video,state,created,lease_until,deadline)
            VALUES(?,'abcdefghijk',?,0,?,9999999999)""",
            [
                ("live", "running", 9999999999),
                ("expired", "running", 0),
                ("done", "completed", 0),
                ("pending", "queued", 0),
            ],
        )
    app.settings.worker_concurrency = 2
    values = _metrics(app)
    assert values["discovery_responses"] == values["incomplete_responses"] == 1
    assert values["discovered_videos"] == values["unindexed_videos"] == 1
    assert values["indexed_videos"] == values["failed_imports"] == values["unexamined_videos"] == 0
    assert values["youtube_search_reservations"] == 3 and values["fixture_search_spent"] == 1
    assert values["media_jobs_completed"] == values["media_jobs_queued"] == 1
    assert values["media_jobs_running"] == 2 and values["worker_slots_used"] == 1
    assert values["worker_utilization_ratio"] == 0.5
    assert values["dict_bytes"] == size(result)
    assert values["estimated_response_tokens"] == size(result) // 4
    assert "abcdefghijk" not in str(diagnostics(app.store, DiagnosticsRequest()))


def test_weighted_latency_and_rate(app):
    with closing(app.store.connect()) as db, db:
        db.executemany(
            "INSERT INTO audit_log(actor,operation,outcome,elapsed_ms) VALUES('private',?,?,?)",
            [
                ("events", "ok", 1),
                ("events", "ok", 2),
                ("coordinate", "error", 9),
                ("coordinate", "started", None),
            ],
        )
        db.execute("UPDATE audit_log SET created='2000-01-01' WHERE elapsed_ms=1")
    values = _metrics(app)
    assert values["latency_mean_ms"] == 4 and values["latency_max_ms"] == 9
    assert values["attempts"] == 4 and values["completed"] == 3 and values["failures"] == 1
    assert values["calls_per_second"] == 3 / 60


def test_atomic_limits_and_no_sensitive_data(app):
    app.settings.actor_requests_per_minute = 2
    app.ingest("abcdefghijk", "Synthetic fixture", track_id="demo-en")

    def request(index):
        try:
            return measured(
                app.store,
                "research_results",
                lambda: research_results(app.store, ResultRequest(query="revenue")),
            )
        except ValueError as exc:
            assert "limit" in str(exc)

    with ThreadPoolExecutor(4) as pool:
        assert sum(bool(value) for value in pool.map(request, range(8))) == 2
    with closing(app.store.connect()) as db:
        records = [dict(row) for row in db.execute("SELECT * FROM audit_log")]
    assert len(records) == 2 and "revenue" not in str(records).lower()
    metrics = diagnostics(app.store, DiagnosticsRequest())
    assert metrics["metrics"]["estimated_tokens_saved"] > 0
    assert metrics["operations"][0]["attempts"] == 2
    report = diagnostics(app.store, DiagnosticsRequest(format="prometheus"))
    assert "youtube_investigator_passages 2" in report["content"]


def test_audited_error(app):
    from youtube_investigator.mcp_server import create_server

    app.settings.audit_calls = True
    server = create_server(app)

    async def run():
        import pytest
        from mcp.server.fastmcp.exceptions import ToolError

        with pytest.raises(ToolError):
            await server.call_tool("get_evidence", {"evidence_id": "not a citation"})

    asyncio.run(run())
    assert diagnostics(app.store, DiagnosticsRequest())["metrics"]["failures"] == 1


def test_wire_response_still_validates_evidence(app, monkeypatch):
    import pytest
    from mcp.server.fastmcp.exceptions import ToolError

    from youtube_investigator.mcp_server import create_server

    server = create_server(app)
    monkeypatch.setattr(app.store, "search", lambda *args, **kwargs: [{"text": "no citation"}])
    with pytest.raises(ToolError):
        asyncio.run(server.call_tool("find_evidence", {"query": "test"}))
