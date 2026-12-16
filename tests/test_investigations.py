import sqlite3
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from datetime import UTC, datetime
from email.utils import formatdate
from threading import Event

import httpx
import pytest

from youtube_investigator.config import Settings
from youtube_investigator.ingestion import Investigator
from youtube_investigator.providers.youtube import YouTube
from youtube_investigator.storage import Store, _create_index

V = "abcdefghijk"
CHANNEL = "UC" + "0" * 22


def remote(handler, **kwargs):
    settings = Settings(youtube_api_key="test-key", **kwargs)
    return Investigator(settings, YouTube(settings, httpx.MockTransport(handler))).investigations


def page(*videos, token=None):
    return httpx.Response(
        200,
        json={
            "items": [
                {
                    "id": {"videoId": v},
                    "snippet": {
                        "title": "Synthetic",
                        "channelTitle": "Fixture",
                        "publishedAt": "2025-01-03T00:00:00Z",
                    },
                }
                for v in videos
            ],
            "nextPageToken": token,
        },
    )


@pytest.fixture(autouse=True)
def clock(monkeypatch):
    # Freeze Pacific time just before the March DST transition.
    now = [datetime(2026, 3, 8, 7, 59, tzinfo=UTC).timestamp()]
    monkeypatch.setattr(time, "time", lambda: now[0])
    return now


def test_v02_migration_preserves_search_and_citations(tmp_path):
    path = tmp_path / "v02.sqlite3"
    sid = "a" * 64
    with closing(sqlite3.connect(path)) as db, db:
        _create_index(db, set())
        db.execute(
            "INSERT INTO sources(id,video,origin,added) VALUES (?,?,?,?)",
            (sid, V, "synthetic", "2026-03-01"),
        )
        db.execute(
            """INSERT INTO passages(source_id,ordinal,start,end,text)
                    VALUES (?,1,0,1,'example')""",
            (sid,),
        )
        assert db.execute("PRAGMA user_version").fetchone()[0] == 1
        db.execute("CREATE TABLE discovery_matches (id TEXT)")
    with pytest.raises(sqlite3.OperationalError):
        Store(path)
    with closing(sqlite3.connect(path)) as db, db:
        assert db.execute("PRAGMA user_version").fetchone()[0] == 1
        assert not db.execute("SELECT 1 FROM sqlite_master WHERE name='investigations'").fetchone()
        db.execute("DROP TABLE discovery_matches")
    store = Store(path)
    assert store.lookup(sid + ":1") == store.search("example")[0]


def test_restart_interleaves_queries_and_keeps_all_matches():
    calls = []

    def handler(request):
        p = request.url.params
        assert p["channelId"] == CHANNEL and p["maxResults"] == "3"
        assert p["publishedAfter"] == "2025-01-01T00:00:00Z"
        calls.append((p["q"], p.get("pageToken")))
        if "pageToken" in p:
            return page("ABCDEFGHIJK", V)
        return page(V, "https://youtu.be/" + V, token=p["q"] + "2")

    start = remote(handler).start(
        ["first", "second"], channel_id=CHANNEL, published_after="2025-01-01T00:00:00Z", page_size=3
    )
    key = start.investigation_id
    assert start.state == "ready" and not calls
    for _ in range(4):
        remote(handler).resume(key)
    result = remote(handler).resume(key)
    assert result.state == "complete" and result.spent == 4
    assert calls == [("first", None), ("second", None), ("first", "first2"), ("second", "second2")]
    assert result.total_videos == 2 and all(q.pages == 2 and q.complete for q in result.queries)
    assert [m.video_id for m in result.videos] == ["ABCDEFGHIJK", V]
    assert all(m.queries == ["first", "second"] for m in result.videos)
    assert remote(handler).status(key, limit=1, offset=1).videos == result.videos[1:]


def test_cache_no_charge_and_daily_reset(clock):
    calls = []

    def handler(request):
        calls.append(request)
        return page(V)

    service = remote(handler, discovery_daily_budget=1)
    first = service.start(["test", "another"], daily_budget=1).investigation_id
    assert service.resume(first).spent == 1
    paused = service.resume(first)
    assert paused.state == "budget_exhausted" and paused.retry_after == 60
    cached = service.resume(service.start(["test"]).investigation_id)
    assert cached.state == "complete" and cached.spent == 0 and cached.shared_spent == 1
    assert len(calls) == 1
    clock[0] += 60
    done = remote(handler).resume(first)
    assert done.state == "complete" and done.spent == done.shared_spent == 1
    assert len(calls) == 2


def test_individual_limit_and_fixture_isolation(app):
    service = app.investigations
    key = service.start(["revenue", "hearing"], daily_budget=1).investigation_id
    service.resume(key)
    assert service.resume(key).state == "budget_exhausted"
    other = service.resume(service.start(["hearing"]).investigation_id)
    assert other.state == "complete" and other.shared_spent == 2
    with pytest.raises(ValueError, match="provider"):
        remote(lambda _: page(V)).resume(key)


def test_atomic_shared_budget_across_connections():
    calls = []

    def handler(request):
        calls.append(request)
        return page(V)

    first = remote(handler, discovery_daily_budget=2)
    keys = [first.start([str(i)]).investigation_id for i in range(8)]
    with ThreadPoolExecutor(max_workers=8) as pool:
        results = list(pool.map(lambda key: remote(handler).resume(key), keys))
    assert len(calls) == 2
    assert sum(r.state == "complete" for r in results) == 2
    assert sum(r.state == "budget_exhausted" for r in results) == 6
    assert first.status(keys[0]).shared_spent == 2


def test_in_flight_page_does_not_lock_store_or_dispatch_twice():
    entered, finish = Event(), Event()

    def handler(request):
        entered.set()
        assert finish.wait(5)
        return page(V)

    service = remote(handler)
    key = service.start(["test"]).investigation_id
    with ThreadPoolExecutor(max_workers=1) as pool:
        future = pool.submit(service.resume, key)
        try:
            assert entered.wait(5)
            result = remote(lambda _: pytest.fail("duplicate dispatch")).resume(key)
            assert result.state == "running" and result.shared_spent == 1
        finally:
            finish.set()
        assert future.result().state == "complete"


def test_failed_cursor_write_rolls_back_page_and_recovers_lease(clock):
    clock[0] += 60  # Keep both attempts on the same Pacific quota day.
    service = remote(lambda _: page(V), youtube_cache_seconds=0)
    key = service.start(["test"]).investigation_id
    with closing(service.store.connect()) as db, db:
        db.execute("""CREATE TRIGGER broken BEFORE UPDATE OF pages ON discovery_queries
            BEGIN SELECT RAISE(ABORT,'write failure'); END""")
    with pytest.raises(sqlite3.IntegrityError):
        service.resume(key)
    result = service.status(key)
    assert not result.videos and result.queries[0].pages == 0 and result.spent == 1
    with closing(service.store.connect()) as db, db:
        db.execute("DROP TRIGGER broken")
    clock[0] += result.retry_after
    done = remote(lambda _: page(V)).resume(key)
    assert done.state == "complete" and done.spent == 2 and done.total_videos == 1


@pytest.mark.parametrize("code", [403, 429, 503])
def test_retry_after_persists_across_processes(clock, code):
    def handler(request):
        return httpx.Response(
            code,
            content=b"quotaExceeded",
            headers={
                "Retry-After": "30" if code == 403 else formatdate(clock[0] + 30, usegmt=True)
            },
        )

    service = remote(handler)
    key = service.start(["test"]).investigation_id
    limited = service.resume(key)
    assert limited.state == "cooldown" and limited.retry_after == 30
    new = remote(lambda _: page(V))
    assert new.resume(new.start(["another"]).investigation_id).state == "cooldown"
    clock[0] += 29
    assert new.resume(key).retry_after == 1
    clock[0] += 1
    done = new.resume(key)
    assert done.state == "complete" and done.shared_spent == 2


@pytest.mark.parametrize("repeated", [True, False])
def test_invalid_token_is_terminal(repeated):
    def handler(request):
        if "pageToken" in request.url.params:
            return page("ABCDEFGHIJK", token="next") if repeated else httpx.Response(400)
        return page(V, token="next")

    service = remote(handler)
    key = service.start(["one"]).investigation_id
    service.resume(key)
    assert service.resume(key).state == "invalid_page_token"
    result = remote(lambda _: pytest.fail("unexpected retry")).resume(key)
    assert result.spent == 2 and result.queries[0].pages == 1 and result.total_videos == 1


def test_unavailable_credentials_and_expiry(clock):
    service = Investigator().investigations
    key = service.start(["test"]).investigation_id
    result = service.resume(key)
    assert result.state == "provider_error" and result.spent == 0
    clock[0] += 30 * 86400
    with pytest.raises(ValueError, match="expiry"):
        service.status(key)


@pytest.mark.parametrize("queries", [[], [" "], ["a", " a "], ["a"] * 21, ["a" * 257]])
def test_bounded_queries(app, queries):
    with pytest.raises(ValueError):
        app.investigations.start(queries)


def test_paging_cycle_does_not_consume_quota_forever():
    tokens = iter(["a", "b", "a"])
    service = remote(lambda _: page(V, token=next(tokens)))
    key = service.start(["cycle"]).investigation_id
    for _ in range(2):
        assert service.resume(key).state == "ready"
    result = service.resume(key)
    assert result.state == "invalid_page_token"
    assert result.queries[0].pages == 2 and result.spent == 3


def test_stale_worker_cannot_overwrite_newer_progress(clock):
    def delayed(request):
        clock[0] += 121
        newer = remote(lambda _: page("ABCDEFGHIJK")).resume(key)
        assert newer.state == "complete"
        return page(V, token="old")

    service = remote(delayed)
    key = service.start(["synthetic"]).investigation_id
    done = service.resume(key)
    assert done.state == "complete" and done.queries[0].pages == 1
    assert [v.video_id for v in done.videos] == ["ABCDEFGHIJK"]


def test_expiry_removes_only_discovery_records(clock):
    service = remote(lambda _: page(V, token="next"))
    key = service.start(["example"]).investigation_id
    service.resume(key)
    service.store.ingest(V, [{"start": 0, "end": 1, "text": "example"}], "synthetic")
    clock[0] += 30 * 86400
    service.start(["new"])
    with closing(service.store.connect()) as db:
        for table in ("discovery_queries", "discovery_matches", "discovery_tokens"):
            assert not db.execute(f"SELECT 1 FROM {table} WHERE investigation=?", (key,)).fetchone()
    assert service.store.search("example")
