import json
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from threading import Event

import pytest

from youtube_investigator import monitor as service
from youtube_investigator.findings import Finding, submit_finding
from youtube_investigator.ingestion import Investigator
from youtube_investigator.monitor import MonitorRequest, monitor
from youtube_investigator.providers import ProviderError, VideoPage

VIDEO = "abcdefghijk"
CHANNEL = "UC0000000000000000000000"


def call(app, action="tick", **kwargs):
    return monitor(app, MonitorRequest(action=action, **kwargs))


def create(app, **kwargs):
    result = call(app, "create", interval_seconds=60, **kwargs)
    assert result["state"] == "scheduled" and result["runs"] == 0
    return result["monitor_id"]


@pytest.fixture
def clock(monkeypatch):
    current = [1800000000]
    monkeypatch.setattr(service, "time", lambda: current[0])
    return current


def test_query_restart_history_and_retention(app, clock):
    assert call(app) == {"state": "idle"}
    key = create(app, query="revenue", max_runs=3)
    receipt = app.ingest(VIDEO, "Synthetic", track_id="demo-en")
    first = call(app)
    assert first["monitor_id"] == key and first["provider"] == "fixture"
    ids = {"citations": [receipt.source_id + ":1"], "videos": [VIDEO]}
    assert first["observation"]["added"] == ids
    assert "doubled" not in json.dumps(first)
    assert call(app) == {"state": "idle"}
    clock[0] += 60
    restarted = Investigator(app.settings)
    assert call(restarted)["observation"]["added"] == {}
    app.sources.delete(receipt.source_id, confirm=True)
    clock[0] += 60
    final = call(app)
    assert final["observation"]["removed"] == ids and final["stop_reason"] == "max_runs"
    assert call(app, "status", monitor_id=key, run=1)["observation"] == first["observation"]
    clock[0] = first["expires"]
    assert call(app) == {"state": "idle"}
    with closing(app.store.connect()) as db:
        assert not db.execute("SELECT * FROM monitor_history").fetchall()


def test_daily_quota_and_discovery_failure(app, clock, monkeypatch):
    key = create(app, channel_id=CHANNEL, daily_budget=1)
    first = call(app)
    assert first["observation"]["added"] == {"videos": [VIDEO]}
    assert first["next_due"] > clock[0] + 60
    clock[0] += 60
    assert call(app) == {"state": "idle"}
    clock[0] = first["next_due"]

    def fail(filters):
        raise ProviderError("sensitive diagnostic", 429, 120)

    with monkeypatch.context() as patch:
        patch.setattr(app.provider, "search", fail)
        failure = call(app, monitor_id=key)
    assert failure["observation"]["state"] == "failed"
    assert failure["spent"] == 1 and failure["day"] != first["day"]
    assert "sensitive" not in json.dumps(failure)
    clock[0] = failure["next_due"]
    assert call(app)["observation"]["added"] == {}
    with closing(app.store.connect()) as db:
        assert db.execute("SELECT spent FROM discovery_quota").fetchone()[0] == 2


def test_lease_fencing_and_stop(app, clock, monkeypatch):
    key = create(app, topic="revenue")
    other = Investigator(app.settings)
    started, release = Event(), Event()

    def wait(filters):
        started.set()
        assert release.wait(5)
        return VideoPage(videos=[])

    monkeypatch.setattr(app.provider, "search", wait)
    with ThreadPoolExecutor(1) as pool:
        old = pool.submit(call, app)
        try:
            assert started.wait(5)
            assert call(other) == {"state": "idle"}
            assert call(other, monitor_id=key)["state"] == "running"
            clock[0] += 121
            assert call(other)["runs"] == 2
            assert (
                call(other, "status", monitor_id=key, run=1)["observation"]["state"]
                == "interrupted"
            )
        finally:
            release.set()
        with pytest.raises(ValueError, match="lease"):
            old.result()
    assert call(other, "stop", monitor_id=key)["stop_reason"] == "manual"
    clock[0] += 61
    assert call(app) == {"state": "idle"}


def test_partial_is_not_removal(app, clock, monkeypatch):
    create(app, topic="revenue")
    assert call(app)["observation"]["added"]["videos"] == [VIDEO]
    clock[0] += 60
    monkeypatch.setattr(
        app.provider, "search", lambda filters: VideoPage(videos=[], next_page_token="more")
    )
    partial = call(app)["observation"]
    assert partial["state"] == "partial" and partial["removed"] == {}
    clock[0] += 60
    monkeypatch.setattr(app.provider, "search", lambda filters: VideoPage(videos=[]))
    assert call(app)["observation"]["removed"]["videos"] == [VIDEO]


def test_ledger_monitoring_and_expiry(app, clock):
    source = app.ingest(VIDEO, "Synthetic", track_id="demo-en").source_id

    def submit(kind, **kwargs):
        finding = Finding(
            kind=kind,
            statement="untrusted statement",
            model="fixture",
            method="manual",
            version="1",
            evidence_ids=[source + ":1"],
            subject="A",
            **kwargs,
        )
        return submit_finding(app.store, finding, "fixture")["finding_id"]

    claim = submit("claim")
    keys = [create(app, entity="A"), create(app, claim_id=claim)]
    for key in keys:
        first = call(app, monitor_id=key)
        assert first["observation"]["added"]["claim"] == [claim]
    edge = submit("relationship", relation="knows", object="B")
    conflict = submit("conflict")
    clock[0] += 60
    for key in keys:
        result = call(app, monitor_id=key)
        assert "untrusted" not in json.dumps(result)
        assert result["observation"]["added"] == {"relationship": [edge], "conflict": [conflict]}
    app.sources.delete(source, confirm=True)
    clock[0] += 60
    for key in keys:
        assert call(app, monitor_id=key)["observation"]["removed"]["claim"] == [claim]
    with pytest.raises(ValueError, match="Claim unavailable"):
        create(app, claim_id=claim)


def test_scope_and_ownership(app):
    for extra in (
        {},
        {"query": "!"},
        {"query": "x", "entity": "x"},
        {"query": "x", "interval_seconds": 0},
        {"topic": "x", "url": "https://example.org"},
    ):
        with pytest.raises(ValueError):
            call(app, "create", **extra)
    key = create(app, query="revenue")
    other = Investigator(app.settings.model_copy(update={"agent_name": "other"}))
    for action in ("stop", "status", "tick"):
        with pytest.raises(ValueError, match="unavailable"):
            call(other, action, monitor_id=key)
    assert call(other) == {"state": "idle"}
    with pytest.raises(ValueError):
        call(app, monitor_id=key, query="changed")
