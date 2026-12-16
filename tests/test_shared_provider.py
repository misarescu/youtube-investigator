import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from datetime import UTC, datetime
from threading import Event

import httpx
import pytest

from youtube_investigator.config import Settings
from youtube_investigator.ingestion import Investigator
from youtube_investigator.providers import Discovery, ProviderError
from youtube_investigator.providers.shared import Shared
from youtube_investigator.providers.youtube import YouTube

VIDEO = "abcdefghijk"


def remote(handler, **options):
    settings = Settings(youtube_api_key="mock-key", youtube_oauth_token="mock-token", **options)
    return Investigator(settings, YouTube(settings, httpx.MockTransport(handler)))


def unexpected(_):
    pytest.fail("unexpected network dispatch")


def metadata(title):
    return httpx.Response(200, json={"items": [{"id": VIDEO, "snippet": {"title": title}}]})


def test_active_caption_import_has_one_owner(app, monkeypatch):
    follower = Investigator(app.settings)
    entered, finish = Event(), Event()
    original = app.provider.captions

    def blocked(video, track_id):
        entered.set()
        assert finish.wait(10)
        return original(video, track_id)

    monkeypatch.setattr(app.provider, "captions", blocked)
    with ThreadPoolExecutor(1) as pool:
        pending = pool.submit(app.ingest, VIDEO, "fixture", track_id="demo-en")
        try:
            assert entered.wait(5)
            with pytest.raises(ProviderError, match="in progress") as failure:
                follower.ingest(VIDEO, "fixture", track_id="demo-en")
            assert failure.value.retry_after == 5
        finally:
            finish.set()
        assert not pending.result().duplicate
    with closing(app.store.connect()) as db:
        assert not db.execute("SELECT * FROM provider_flights").fetchall()
        assert not db.execute("SELECT * FROM provider_cache").fetchall()
    assert follower.ingest(VIDEO, "fixture", track_id="demo-en").duplicate


def test_invalidated_caption_lease_rolls_back_import(app, monkeypatch):
    original = app.provider.captions

    def invalidated(video, track_id):
        with closing(app.store.connect()) as db, db:
            db.execute("UPDATE cache_epoch SET generation=generation+1")
        return original(video, track_id)

    monkeypatch.setattr(app.provider, "captions", invalidated)
    with pytest.raises(ProviderError, match="invalidated"):
        app.ingest(VIDEO, "fixture", track_id="demo-en")
    assert not app.store.search("revenue")


def test_real_process_reuses_public_response_and_rolling_window():
    remote(lambda _: metadata("shared"), youtube_requests_per_minute=1).provider.metadata(VIDEO)
    subprocess.run(
        [
            sys.executable,
            "-c",
            """
import httpx
from youtube_investigator.config import Settings
from youtube_investigator.ingestion import Investigator
from youtube_investigator.providers import ProviderError
from youtube_investigator.providers.youtube import YouTube

def fail(request):
    raise AssertionError("unexpected network dispatch")

s = Settings(youtube_api_key="mock-key")
provider = Investigator(s, YouTube(s, httpx.MockTransport(fail))).provider
assert provider.metadata("abcdefghijk")["snippet"]["title"] == "shared"
try:
    provider.comments("abcdefghijk")
except ProviderError as error:
    assert error.status == 429 and 0 < error.retry_after <= 60
else:
    raise AssertionError("missing rate limit")
""",
        ],
        check=True,
        timeout=20,
    )


def test_one_off_budget_with_saved_search_and_pacific_rollover(monkeypatch):
    now = datetime(2026, 3, 8, 7, 59, tzinfo=UTC).timestamp()
    monkeypatch.setattr(time, "time", lambda: now)
    app = remote(lambda _: httpx.Response(200, json={"items": []}), discovery_daily_budget=1)
    app.provider.search(Discovery(query="first"))
    service = remote(unexpected).investigations
    plan = service.start(["first", "next"])
    result = service.resume(plan.investigation_id)
    assert result.shared_spent == 1 and result.spent == 0
    assert service.resume(plan.investigation_id).state == "budget_exhausted"
    with pytest.raises(ProviderError, match="budget") as exc:
        remote(unexpected).provider.search(Discovery(query="next"))
    assert exc.value.retry_after == 60
    fixture = Investigator(Settings(youtube_provider="fixture", discovery_daily_budget=1))
    fixture.provider.search(Discovery(query="revenue"))
    with pytest.raises(ProviderError, match="budget"):
        fixture.provider.search(Discovery(query="another"))
    now += 60
    assert app.investigations.resume(plan.investigation_id).state == "complete"
    with pytest.raises(ProviderError, match="budget"):
        app.provider.search(Discovery(query="uncached"))


def test_one_off_concurrent_budget_reservation():
    def search(i):
        app = remote(lambda _: httpx.Response(200, json={"items": []}), discovery_daily_budget=2)
        try:
            app.provider.search(Discovery(query=str(i)))
        except ProviderError as exc:
            assert exc.status == 429 and "budget" in str(exc)
            return 0
        return 1

    with ThreadPoolExecutor(max_workers=6) as pool:
        assert sum(pool.map(search, range(6))) == 2


def test_concurrent_saved_and_one_off_share_one_dispatch(monkeypatch):
    entered, waiting = Event(), Event()
    wait = Shared._wait

    def observe(*args):
        waiting.set()
        return wait(*args)

    def handler(_):
        entered.set()
        assert waiting.wait(5)
        return httpx.Response(200, json={"items": []})

    monkeypatch.setattr(Shared, "_wait", observe)
    app = remote(handler, youtube_requests_per_minute=1)
    service = remote(unexpected).investigations
    plan = service.start(["shared"])
    with ThreadPoolExecutor(max_workers=1) as pool:
        future = pool.submit(app.provider.search, Discovery(query="shared"))
        assert entered.wait(5)
        done = service.resume(plan.investigation_id)
        assert done.state == "complete" and done.spent == 0 and done.shared_spent == 1
        assert not future.result().videos


def test_oauth_never_cached_and_cooldown_shared(monkeypatch):
    now = 1800000000
    monkeypatch.setattr(time, "time", lambda: now)
    calls = []

    def handler(request):
        calls.append(request)
        if len(calls) == 3:
            return httpx.Response(429, headers={"Retry-After": "45"})
        track = {"id": "private-track", "snippet": {"videoId": VIDEO, "language": "en"}}
        return httpx.Response(200, json={"items": [track]})

    app = remote(handler)
    app.provider.tracks(VIDEO)
    remote(handler).provider.tracks(VIDEO)
    with pytest.raises(ProviderError, match="quota"):
        app.provider.tracks(VIDEO)
    assert len(calls) == 3
    now += 10
    with pytest.raises(ProviderError) as exc:
        remote(unexpected).provider.metadata(VIDEO)
    assert exc.value.status == 429 and exc.value.retry_after == 35
    assert app.investigations.start(["pending"]).state == "cooldown"
    now += 35
    remote(lambda _: metadata("public")).provider.metadata(VIDEO)
    content = app.store.path.read_bytes()
    for secret in (b"private-track", b"mock-key", b"mock-token"):
        assert secret not in content


def test_bounded_ttl_fresh_disable_and_invalid_response(monkeypatch):
    now = 1800000000
    monkeypatch.setattr(time, "time", lambda: now)
    titles = iter(["initial", "refresh", "expired", "disabled", "again"])
    app = remote(lambda _: metadata(next(titles)), youtube_cache_seconds=5)
    assert app.provider.metadata(VIDEO)["snippet"]["title"] == "initial"
    assert app.provider.metadata(VIDEO, fresh=True)["snippet"]["title"] == "refresh"
    assert remote(unexpected).provider.metadata(VIDEO)["snippet"]["title"] == "refresh"
    now += 5
    assert app.provider.metadata(VIDEO)["snippet"]["title"] == "expired"
    off = remote(lambda _: metadata(next(titles)), youtube_cache_seconds=0)
    assert off.provider.metadata(VIDEO)["snippet"]["title"] == "disabled"
    assert app.provider.metadata(VIDEO)["snippet"]["title"] == "again"
    for response in (metadata("mock-key"), httpx.Response(200, json={"items": [{}]})):
        with pytest.raises(ProviderError):
            remote(lambda _, value=response: value).provider.metadata(VIDEO, fresh=True)
    pages = remote(
        lambda _: httpx.Response(200, json={"items": []}), youtube_requests_per_minute=100
    )
    now += 60
    for i in range(65):
        pages.provider.search(Discovery(query=f"private-query-{i}"))
    with closing(app.store.connect()) as db:
        assert db.execute("SELECT count(*) FROM provider_cache").fetchone()[0] == 64
    assert b"private-query-" not in app.store.path.read_bytes()


def test_late_response_cannot_repopulate_after_source_delete():
    other = remote(lambda _: metadata("new"))
    sid = other.store.ingest(VIDEO, [{"text": "test", "start": 0, "end": 1}], "mock")["source_id"]

    def handler(_):
        other.sources.delete(sid, True)
        other.provider.metadata(VIDEO)
        return metadata("old")

    assert remote(handler).provider.metadata(VIDEO)["snippet"]["title"] == "old"
    assert remote(unexpected).provider.metadata(VIDEO)["snippet"]["title"] == "new"


def test_expired_flight_does_not_replace_new_owner(monkeypatch):
    now = 1800000000
    monkeypatch.setattr(time, "time", lambda: now)

    def handler(_):
        nonlocal now
        with pytest.raises(ProviderError, match="in progress"):
            remote(unexpected, youtube_cache_seconds=0).provider.metadata(VIDEO)
        now += 120
        remote(lambda _: metadata("replacement")).provider.metadata(VIDEO)
        return metadata("stale")

    remote(handler).provider.metadata(VIDEO)
    assert remote(unexpected).provider.metadata(VIDEO)["snippet"]["title"] == "replacement"
