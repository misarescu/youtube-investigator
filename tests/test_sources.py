import sqlite3
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from datetime import UTC, datetime, timedelta

import httpx
import pytest
from fastapi.testclient import TestClient

from youtube_investigator import sources
from youtube_investigator.api import create_app
from youtube_investigator.config import Settings
from youtube_investigator.evidence import Segment
from youtube_investigator.ingestion import Investigator
from youtube_investigator.providers import ProviderError
from youtube_investigator.providers.youtube import YouTube
from youtube_investigator.storage import Store, _create_index, _create_investigations

V = "abcdefghijk"
CUE = Segment(start=1, end=2, text="archival example")


@pytest.fixture
def clock(monkeypatch):
    stamp = [datetime(2026, 1, 1, tzinfo=UTC)]
    monkeypatch.setattr(sources, "now", lambda: stamp[0])
    return stamp


@pytest.fixture
def live(clock):
    data = {"text": "sample", "channel": "synthetic", "denied": False, "lookups": 0}

    def handler(request):
        if data["denied"]:
            return httpx.Response(403)
        if request.url.path.endswith("/captions"):
            return httpx.Response(
                200, json={"items": [{"id": "en", "snippet": {"videoId": V, "language": "en"}}]}
            )
        if request.url.path.endswith("/videos"):
            data["lookups"] += 1
            return httpx.Response(
                200,
                json={
                    "items": [
                        {
                            "id": V,
                            "snippet": {
                                "channelTitle": data["channel"],
                                "publishedAt": "2025-01-01T00:00:00Z",
                            },
                        }
                    ]
                },
            )
        return httpx.Response(
            200, content=("WEBVTT\n\n00:01.000 --> 00:02.000\n" + data["text"]).encode()
        )

    settings = Settings(youtube_api_key="test-key", youtube_oauth_token="test-token")
    return Investigator(settings, YouTube(settings, httpx.MockTransport(handler))), data


def test_deadlines_refresh_and_version_history(live, clock):
    app, data = live
    receipt = app.ingest(V, "synthetic", track_id="en", enrich=True)
    sid = receipt.source_id
    original = app.sources.inspect(sid)
    assert receipt.refresh_after == original.refresh_after
    assert receipt.expires_at == original.expires_at
    assert original.refresh_after == (clock[0] + timedelta(days=25)).isoformat(
        timespec="microseconds"
    )
    clock[0] += timedelta(days=24)
    refresh = app.refresh_source(sid)
    assert refresh.duplicate
    renewed = app.sources.inspect(sid)
    assert refresh.refresh_after == renewed.refresh_after
    assert refresh.expires_at == renewed.expires_at
    assert renewed.added == original.added and renewed.expires_at != original.expires_at
    data["text"] = "changed"
    clock[0] += timedelta(days=1)
    new = app.refresh_source(sid)
    assert not new.duplicate and app.store.lookup(sid + ":1")["text"] == "sample"
    assert app.store.lookup(new.source_id + ":1")["text"] == "changed"
    assert app.sources.inspect(sid).expires_at == renewed.expires_at
    assert len(app.sources.list_sources(video=V, extraction_method="youtube_captions")) == 2
    assert app.sources.list_sources(limit=1, offset=1) == [renewed]
    assert app.sources.list_sources(added_before="2026-01-26T00:00:00Z") == [renewed]
    assert (
        app.sources.list_sources(added_after="2026-01-26T00:00:00Z")[0].source_id == new.source_id
    )
    data["denied"] = True
    with pytest.raises(ProviderError):
        app.refresh_source(new.source_id)
    clock[0] += timedelta(days=29)
    assert app.sources.expire().source_ids == [sid]
    assert app.store.search("sample") == []
    assert app.sources.expire(dry_run=False).source_ids == [sid]
    assert app.store.search("changed")
    assert app.sources.expire().source_ids == []


def test_manual_and_enriched_imports_and_cache(live):
    app, data = live
    local = app.ingest(V, "manual", segments=[CUE])
    assert local.refresh_after is None and local.expires_at is None
    assert app.sources.inspect(local.source_id).expires_at is None
    with pytest.raises(ValueError, match="Re-import"):
        app.refresh_source(local.source_id)
    enriched = app.ingest(V, "manual", segments=[CUE], enrich=True)
    assert app.refresh_source(enriched.source_id).duplicate
    data["channel"] = "new"
    updated = app.refresh_source(enriched.source_id)
    assert updated.source_id != enriched.source_id
    assert app.store.lookup(updated.source_id + ":1")["channel"] == "new"
    assert app.provider.metadata(V)["snippet"]["channelTitle"] == "new"
    assert data["lookups"] == 3
    Investigator().sources.delete(updated.source_id, True)
    data["channel"] = "after"
    assert app.provider.metadata(V)["snippet"]["channelTitle"] == "after"
    assert data["lookups"] == 4
    app.sources.delete(enriched.source_id, True)
    assert not app.provider.cache


def test_local_metadata_without_enrich_has_no_expiry_and_groups_by_channel(live):
    from youtube_investigator.results import ResultRequest, research_results

    app, _ = live
    receipt = app.ingest(
        V,
        "local copy",
        segments=[CUE],
        channel="Two Minute Papers",
        title="Synthetic Local Paper",
        published_at="2025-05-01T00:00:00Z",
    )
    assert receipt.channel == "Two Minute Papers"
    assert receipt.title == "Synthetic Local Paper"
    assert receipt.published_at == "2025-05-01T00:00:00Z"
    assert receipt.refresh_after is None and receipt.expires_at is None
    source = app.sources.inspect(receipt.source_id)
    assert source.channel == "Two Minute Papers" and source.title == "Synthetic Local Paper"
    assert source.expires_at is None
    hits = app.store.search("archival", channel="Two Minute Papers")
    assert len(hits) == 1 and hits[0]["title"] == "Synthetic Local Paper"
    grouped = research_results(app.store, ResultRequest(query="archival", group_by="channel"))
    assert grouped["groups"] == [("Two Minute Papers", 1)]
    with pytest.raises(ValueError, match="Re-import"):
        app.refresh_source(receipt.source_id)
    with pytest.raises(ValueError, match="not both"):
        app.ingest(V, "local copy", segments=[CUE], channel="Two Minute Papers", enrich=True)
    # Local enrich with explicit no_expiry=True fetches metadata without 30-day expiry,
    # while keeping enriched=1 so provenance and refresh_source stay accurate.
    no_exp = app.ingest(V, "local enrich opt-out", segments=[CUE], enrich=True, no_expiry=True)
    assert no_exp.channel == "synthetic"
    assert no_exp.refresh_after is None and no_exp.expires_at is None
    assert app.sources.inspect(no_exp.source_id).expires_at is None
    assert app.sources.is_enriched(no_exp.source_id) is True
    refreshed = app.refresh_source(no_exp.source_id)
    assert refreshed.duplicate and refreshed.expires_at is None
    # Live YouTube captions cannot opt out of API expiry.
    with pytest.raises(ValueError, match="no_expiry"):
        app.ingest(V, "live captions", track_id="en", no_expiry=True)
    # Updating multi-language tags on an existing source preserves source_id and citations.
    mixed = app.ingest(V, "pre-v012 mixed", segments=[CUE], language="fr-pl")
    assert not app.store.search("archival", language="pl", source_id=mixed.source_id)
    updated_src = app.sources.set_languages(mixed.source_id, ["fr", "pl", "FR"])
    assert updated_src.source_id == mixed.source_id
    assert updated_src.languages == ["fr", "pl"]
    assert len(app.store.search("archival", language="pl", source_id=mixed.source_id)) == 1
    assert len(app.store.search("archival", language="fr", source_id=mixed.source_id)) == 1
    assert app.store.lookup(mixed.source_id + ":1")["text"] == CUE.text
    with pytest.raises(sources.SourceUnavailable):
        app.sources.set_languages("a" * 64, ["en"])


def test_backup_restore_excludes_expired_before_cleanup(live, clock, tmp_path):
    app, _ = live
    sid = app.ingest(V, "synthetic", track_id="en").source_id
    backup = tmp_path / "restored.db"
    with closing(app.store.connect()) as db, closing(sqlite3.connect(backup)) as copy:
        db.backup(copy)
    clock[0] += timedelta(days=30)
    restored = Investigator(Settings(evidence_db=backup))
    assert not restored.sources.list_sources()
    assert not restored.sources.list_languages()
    assert not restored.store.search("amp", word_mode="substring")
    assert not restored.store.lookup(sid + ":1")
    with pytest.raises(sources.SourceUnavailable):
        restored.store.context(sid, 0, 3)
    with pytest.raises(sources.SourceUnavailable):
        restored.store.transcript(sid)
    with pytest.raises(sources.SourceUnavailable):
        restored.store.search("sample", source_id=sid)
    assert not restored.store.search("sample")
    with TestClient(create_app(restored), base_url="http://127.0.0.1") as client:
        assert client.get("/evidence/" + sid + ":1").status_code == 404
    assert restored.sources.expire().dry_run
    assert restored.sources.expire(False).source_ids == [sid]


@pytest.mark.parametrize("version", [1, 2])
def test_upgrade_existing_caption_uses_original_time(version, tmp_path, clock):
    path = tmp_path / "legacy.db"
    sid = "a" * 64
    with closing(sqlite3.connect(path)) as db, db:
        _create_index(db, set())
        if version == 2:
            _create_investigations(db)
        db.execute(
            """INSERT INTO sources(id,video,origin,added,extraction_method)
            VALUES(?,?,?,?,?)""",
            (sid, V, "synthetic", "2025-12-03T00:00:00+00:00", "youtube_captions"),
        )
        db.execute(
            "INSERT INTO passages(source_id,ordinal,start,end,text) VALUES(?,1,1,2,'example')",
            (sid,),
        )
    store = Store(path)
    assert store.lookup(sid + ":1")["text"] == "example"
    clock[0] += timedelta(days=1)
    assert not Store(path).search("example")


def test_scoped_removal_rollback_and_fts_integrity(app):
    sid = app.ingest(V, "synthetic", track_id="demo-en").source_id
    with pytest.raises(ValueError, match="Confirm"):
        app.sources.delete(sid)
    with closing(app.store.connect()) as db, db:
        db.execute("""CREATE TRIGGER broken BEFORE DELETE ON sources
                   BEGIN SELECT RAISE(ABORT,'rollback'); END""")
    with pytest.raises(sqlite3.IntegrityError):
        app.sources.delete(sid, True)
    assert app.store.search("revenue") and app.store.lookup(sid + ":1")
    with closing(app.store.connect()) as db, db:
        db.execute("DROP TRIGGER broken")
    with ThreadPoolExecutor(max_workers=4) as pool:
        reads = [pool.submit(app.store.transcript, sid) for _ in range(10)]
        app.sources.delete(sid, True)
        for read in reads:
            if read.exception() is None:
                assert len(read.result()) == 2
            else:
                assert isinstance(read.exception(), sources.SourceUnavailable)
    assert app.store.lookup(sid + ":1") is None
    assert not app.store.search("revenue")
    with pytest.raises(sources.SourceUnavailable):
        app.store.context(sid, 0, 100)
    app.ingest(V, "new", segments=[CUE])
    assert not app.store.search("revenue")
    with closing(app.store.connect()) as db, db:
        db.execute("INSERT INTO transcript_fts(transcript_fts,rank) VALUES('integrity-check',1)")
        db.execute("CREATE VIRTUAL TABLE temp.vocab USING fts5vocab(main,transcript_fts,row)")
        assert not db.execute("SELECT * FROM vocab WHERE term='revenue'").fetchall()
