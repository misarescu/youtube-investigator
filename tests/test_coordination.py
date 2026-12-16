from concurrent.futures import ThreadPoolExecutor
from contextlib import closing

import pytest
from pydantic import ValidationError

from youtube_investigator import coordination as queue
from youtube_investigator.results import ResultRequest, research_results
from youtube_investigator.storage import Store


def act(store, action, actor="owner", **fields):
    return queue.coordinate(store, queue.TaskRequest(action=action, **fields), actor)


def ticket(task):
    return {"task_id": task["task_id"], "lease": task["lease"]}


def test_concurrent_claim_and_identity(app, tmp_path):
    store = app.store
    title = "Synthetic data '); DROP TABLE tasks; --"
    key = act(store, "create", title=title)["task_id"]
    with ThreadPoolExecutor(max_workers=8) as pool:
        replies = list(pool.map(lambda i: act(store, "claim", f"worker-{i}"), range(8)))
    (claimed,) = [r for r in replies if r["state"] == "running"]
    assert replies.count({"state": "idle"}) == 7
    assert claimed["title"] == title and claimed["task_id"] == key
    assert "lease" not in act(store, "list")["items"][0]
    assert "lease" not in act(store, "status", task_id=key)
    with pytest.raises(ValueError, match="lease"):
        act(store, "complete", **ticket(claimed))
    with pytest.raises(ValueError, match="creator"):
        act(store, "cancel", claimed["worker"], task_id=key)
    other = Store(tmp_path / "other.sqlite3")
    assert act(other, "claim") == {"state": "idle"}
    with pytest.raises(ValueError, match="Unknown"):
        act(other, "status", task_id=key)
    act(store, "cancel", task_id=key)
    with pytest.raises(ValueError, match="lease"):
        act(store, "complete", claimed["worker"], **ticket(claimed))


def test_heartbeat_restart_fencing_and_exhaustion(app, monkeypatch):
    clock = 100
    monkeypatch.setattr(queue, "time", lambda: clock)
    store = app.store
    key = act(store, "create", title="Review", max_attempts=2)["task_id"]
    first = ticket(act(store, "claim"))
    clock += 100
    act(store, "heartbeat", **first)
    clock += 100
    act(store, "checkpoint", **first, checkpoint="page 3")
    reopened = Store(store.path)
    assert act(reopened, "claim")["state"] == "idle"
    clock += 20
    with pytest.raises(ValueError, match="lease"):
        act(reopened, "heartbeat", **first)
    second = act(reopened, "claim")
    assert second["attempts"] == 2 and second["checkpoint"] == "page 3"
    assert second["lease"] != first["lease"]
    with pytest.raises(ValueError, match="lease"):
        act(store, "complete", **first)
    clock += 120
    assert act(store, "claim")["state"] == "idle"
    assert act(store, "status", task_id=key)["state"] == "failed"
    events = act(store, "history", task_id=key, offset=2, limit=4)["items"]
    assert [r["event"] for r in events] == ["checkpoint", "lease_expired", "claim", "lease_expired"]
    clock += queue.RETENTION
    assert act(store, "list") == {"items": []}
    with closing(store.connect()) as db:
        assert db.execute("SELECT count(*) FROM task_events").fetchone()[0] == 0


@pytest.mark.parametrize("action", ["complete", "cancel", "fail", "timeout"])
def test_dependency_chain_and_deadline(app, monkeypatch, action):
    clock = 100
    monkeypatch.setattr(queue, "time", lambda: clock)
    store = app.store
    first = act(store, "create", title="A", timeout_seconds=30)["task_id"]
    second = act(store, "create", title="B", dependencies=[first], priority=9)["task_id"]
    third = act(store, "create", title="C", dependencies=[second])["task_id"]
    claimed = act(store, "claim")
    assert claimed["task_id"] == first and claimed["lease_until"] == 130
    assert act(store, "claim")["state"] == "idle"
    if action == "complete":
        act(store, action, **ticket(claimed))
        assert act(store, "claim")["task_id"] == second
        assert act(store, "claim")["state"] == "idle"
        return
    if action == "timeout":
        clock += 30
    elif action == "cancel":
        act(store, action, task_id=first)
    else:
        act(store, action, **ticket(claimed))
    for key in [second, third]:
        assert act(store, "status", task_id=key)["state"] == "failed"
    with pytest.raises(ValueError, match="dependency"):
        act(store, "create", title="D", dependencies=[third])


def test_priority_fairness_and_backpressure(app, monkeypatch):
    store = app.store
    clock = 100
    monkeypatch.setattr(queue, "time", lambda: clock)
    monkeypatch.setattr(queue, "MAX_PER_CREATOR", 2)
    monkeypatch.setattr(queue, "MAX_ACTIVE", 3)
    monkeypatch.setattr(queue, "MAX_PER_WORKER", 1)
    act(store, "create", title="ordinary")
    act(store, "create", title="urgent", priority=9)
    with pytest.raises(ValueError, match="capacity"):
        act(store, "create", title="overflow")
    clock += 600
    act(store, "create", "other", title="new", priority=9)
    with pytest.raises(ValueError, match="capacity"):
        act(store, "create", "other", title="overflow")
    assert act(store, "claim")["title"] == "urgent"
    with pytest.raises(ValueError, match="capacity"):
        act(store, "claim")
    assert act(store, "claim", "other")["title"] == "ordinary"
    assert act(store, "list", offset=1, limit=1)["items"][0]["title"] == "urgent"


def test_result_reference_and_retention(app):
    store = app.store
    source = store.ingest(
        "abcdefghijk", [{"text": "synthetic passage", "start": 0, "end": 1}], "Fixture"
    )["source_id"]
    saved = research_results(store, ResultRequest(query="synthetic", save=True))
    act(store, "create", title="Review")
    lease = ticket(act(store, "claim"))
    with pytest.raises(ValueError, match="expired"):
        act(store, "complete", **lease, set_id="0" * 32)
    result = act(store, "complete", **lease, set_id=saved["set_id"])
    assert "synthetic passage" not in str(result)
    request = ResultRequest(set_id=result["set_id"])
    assert research_results(store, request)["items"] == saved["items"]
    app.sources.delete(source, True)
    with pytest.raises(ValueError, match="unavailable"):
        research_results(store, request)


def test_input_limits_and_invalid_actions(app):
    for payload in [
        {"action": "list", "actor": "stranger"},
        {"action": "claim", "task_id": "a" * 32},
        {"action": "create", "title": "  "},
        {"action": "create", "title": "A", "dependencies": ["a" * 32] * 2},
        {"action": "create", "title": "A", "priority": 10},
        {"action": "checkpoint", "task_id": "a" * 32, "lease": "b" * 32},
        {"action": "complete", "task_id": "a" * 32},
        {"action": "list", "limit": 101},
    ]:
        with pytest.raises(ValidationError):
            queue.TaskRequest(**payload)
    with pytest.raises(ValueError, match="actor"):
        act(app.store, "claim", "")
    with pytest.raises(ValueError, match="dependency"):
        act(app.store, "create", title="A", dependencies=["a" * 32])
