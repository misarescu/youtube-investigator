import hashlib
import json
import sqlite3
from contextlib import closing
from unittest.mock import Mock

import pytest

from youtube_investigator import acquisition, worker
from youtube_investigator.evidence import Provenance, Segment
from youtube_investigator.ingestion import Investigator
from youtube_investigator.storage import (
    Store,
    _create_index,
    _create_investigations,
    _create_lifecycle,
    version_id,
)

V = "abcdefghijk"
ROWS = [Segment(start=1.1, end=2, text="synthetic passage")]


def update(root, **changes):
    path = root / "catalog" / f"{V}.json"
    path.write_text(json.dumps({**json.loads(path.read_text()), **changes}))


@pytest.fixture
def archive(app, owner_archive, monkeypatch):
    app.settings.import_root = None
    app.settings.audio_archive_root = owner_archive
    app.settings.whisper_model = str(owner_archive)
    model = Mock()
    model.transcribe_pcm.return_value = (ROWS, "en")
    monkeypatch.setattr(worker, "Whisper", lambda _: model)
    monkeypatch.setattr(worker, "model_revision", lambda _: "synthetic")
    monkeypatch.setattr(acquisition, "decode", lambda *_: bytes(64000))
    return app, model


def test_catalog_required_and_errors_redacted(app, owner_archive):
    with pytest.raises(ValueError, match="Confirm"):
        app.jobs.acquire_audio(V)
    with pytest.raises(ValueError, match="AUDIO_ARCHIVE_ROOT"):
        app.jobs.acquire_audio(V, True)
    app.settings.audio_archive_root = owner_archive
    with pytest.raises(ValueError, match="catalog"):
        app.jobs.acquire_audio("ZXCVBNMasdf", True)
    with pytest.raises(ValueError, match="YouTube"):
        app.jobs.acquire_audio("https://example.org/song.wav", True)
    (owner_archive / "catalog" / f"{V}.json").write_bytes(b"private malformed data")
    with pytest.raises(ValueError, match="Invalid archive") as error:
        app.jobs.acquire_audio(V, True)
    assert "private" not in str(error.value)
    assert not app.jobs.list_jobs()


@pytest.mark.parametrize(
    ("changes", "message"),
    [
        ({"authorized": False}, "denied"),
        ({"authorized": "true"}, "Invalid"),
        ({"video_id": "ABCDEFGHIJK"}, "mismatch"),
        ({"alignment": "unknown"}, "alignment uncertain"),
        ({"video_duration_ms": 3600001}, "MAX_MEDIA_SECONDS"),
        ({"file": "../original.wav"}, "unavailable"),
        ({"file": "alias.wav"}, "unavailable"),
        ({"file": "missing.wav"}, "unavailable"),
        ({"file": "https://example.org/private.wav"}, "unavailable"),
        ({"sha256": "wrong"}, "Invalid"),
    ],
)
def test_reject_before_queue(archive, owner_archive, changes, message):
    app, _ = archive
    (owner_archive / "alias.wav").symlink_to(owner_archive / "original.wav")
    update(owner_archive, **changes)
    with pytest.raises(ValueError, match=message):
        app.jobs.acquire_audio(V, True)
    assert not app.jobs.list_jobs()


def test_size_and_catalog_limits(archive, owner_archive):
    app, _ = archive
    app.settings.max_media_bytes = 1
    with pytest.raises(ValueError, match="MAX_MEDIA_BYTES"):
        app.jobs.acquire_audio(V, True)
    (owner_archive / "catalog" / f"{V}.json").write_bytes(b" " * 16385)
    with pytest.raises(ValueError, match="catalog"):
        app.jobs.acquire_audio(V, True)


def test_archive_retry_duplicate_and_source_lifecycle(archive, owner_archive):
    app, model = archive
    jobs = app.jobs
    job = jobs.acquire_audio(f"https://youtu.be/{V}", True, "en")
    assert job.input_kind == "owner_archive" and job.state == "queued"
    assert "original.wav" not in job.model_dump_json()
    media = owner_archive / "original.wav"
    original = media.read_bytes()
    media.write_bytes(b"different recording")
    worker.run_job(jobs, jobs.claim())
    assert jobs.status(job.job_id).error == "Recording SHA-256 mismatch"
    model.transcribe_pcm.assert_not_called()
    assert not app.sources.list_sources()
    media.write_bytes(original)
    jobs.retry(job.job_id)
    worker.run_job(jobs, jobs.claim())
    model.transcribe_pcm.assert_called_once_with(bytes(64000), "en")
    sid = jobs.status(job.job_id).source_id
    source = Investigator(app.settings).sources.inspect(sid)
    assert source.acquisition.sha256 == hashlib.sha256(original).hexdigest()
    assert source.acquisition.decoded_samples_16khz == 32000
    assert source.origin == "Synthetic owner archive"
    assert source.acquisition.method == "owner_archive" and not source.expires_at
    (hit,) = app.store.search("synthetic")
    assert hit == app.store.lookup(sid + ":1")
    assert hit["timestamp_url"].endswith("&t=1s") and hit["verification_status"] == "unverified"
    assert hit["acquisition"] == source.acquisition.model_dump()
    again = jobs.acquire_audio(V, True)
    worker.run_job(jobs, jobs.claim())
    assert jobs.status(again.job_id).source_id == sid
    assert app.store.search("synthetic") == [hit]
    media.write_bytes(b"second cut")
    update(owner_archive, sha256=hashlib.sha256(media.read_bytes()).hexdigest())
    another = jobs.acquire_audio(V, True)
    worker.run_job(jobs, jobs.claim())
    assert jobs.status(another.job_id).source_id != sid
    app.sources.delete(sid, True)
    assert jobs.status(job.job_id).source_id is None and not app.store.lookup(sid + ":1")
    assert len(app.store.search("synthetic")) == 1


@pytest.mark.parametrize(
    ("changes", "message"),
    [({"origin": "private update"}, "changed"), ({"authorized": False}, "denied")],
)
def test_recheck_authorization_on_worker_and_retry(archive, owner_archive, changes, message):
    app, model = archive
    job = app.jobs.acquire_audio(V, True)
    update(owner_archive, **changes)
    for attempt in range(2):
        if attempt:
            app.jobs.retry(job.job_id)
        worker.run_job(app.jobs, app.jobs.claim())
        failed = app.jobs.status(job.job_id)
        assert failed.state == "failed" and message in failed.error
        assert "private" not in failed.model_dump_json()
    model.transcribe_pcm.assert_not_called()
    assert not app.store.search("synthetic")


def test_timeline_checks_before_indexing(archive, owner_archive):
    app, model = archive
    update(owner_archive, video_duration_ms=2100)
    first = app.jobs.acquire_audio(V, True)
    worker.run_job(app.jobs, app.jobs.claim())
    assert "duration" in app.jobs.status(first.job_id).error
    model.transcribe_pcm.assert_not_called()
    update(owner_archive, video_duration_ms=2000)
    model.transcribe_pcm.return_value = (ROWS + [Segment(start=2, end=3, text="later")], "en")
    second = app.jobs.acquire_audio(V, True)
    worker.run_job(app.jobs, app.jobs.claim())
    assert "beyond" in app.jobs.status(second.job_id).error
    assert not app.store.search("synthetic")


@pytest.mark.parametrize("event", ["cancel", "revoke", "change", "decode_error"])
def test_abort_during_acquisition(archive, owner_archive, monkeypatch, event):
    app, model = archive
    job = app.jobs.acquire_audio(V, True)
    opened = []

    def decode(media, settings):
        opened.append(media)
        if event == "revoke":
            update(owner_archive, authorized=False)
        elif event == "cancel":
            app.jobs.cancel(job.job_id)
        elif event == "change":
            (owner_archive / "original.wav").write_bytes(b"changed")
        else:
            raise ValueError("private filename")
        return bytes(64000)

    monkeypatch.setattr(acquisition, "decode", decode)
    worker.run_job(app.jobs, app.jobs.claim())
    status = app.jobs.status(job.job_id)
    assert status.state == ("cancelled" if event == "cancel" else "failed")
    assert "private" not in status.model_dump_json()
    assert opened[0].closed and not app.sources.list_sources()
    model.transcribe_pcm.assert_not_called()


@pytest.mark.parametrize("event", ["cancel", "revoke", "interrupt"])
def test_lost_permission_or_lease_discards_results(archive, owner_archive, event):
    app, model = archive
    job = app.jobs.acquire_audio(V, True)
    lease = app.jobs.claim()
    files = set(owner_archive.rglob("*"))

    def during_inference(*args):
        if event == "revoke":
            update(owner_archive, authorized=False)
        elif event == "cancel":
            app.jobs.cancel(job.job_id)
        else:
            with closing(app.store.connect()) as db, db:
                db.execute("UPDATE media_jobs SET lease_until=0")
            assert app.jobs.status(job.job_id).error == "Worker interrupted"
        return ROWS, "en"

    model.transcribe_pcm.side_effect = during_inference
    worker.run_job(app.jobs, lease)
    status = app.jobs.status(job.job_id)
    assert status.state == ("cancelled" if event == "cancel" else "failed")
    assert not status.source_id and not app.sources.list_sources()
    assert set(owner_archive.rglob("*")) == files
    if event == "revoke":
        assert "denied" in status.error


@pytest.mark.parametrize("broken", [False, True])
@pytest.mark.parametrize("version", [3, 4, 5])
def test_upgrade_preserves_citations_and_jobs(tmp_path, broken, version):
    path = tmp_path / "previous.db"
    sid = version_id(V, Provenance(origin="fixture"), ROWS)
    with closing(sqlite3.connect(path)) as db, db:
        _create_index(db, set())
        _create_investigations(db)
        _create_lifecycle(db)
        db.execute(
            "INSERT INTO sources(id,video,origin,added) VALUES(?,?,?,?)",
            (sid, V, "fixture", "2026-01-01"),
        )
        db.execute(
            "INSERT INTO passages(source_id,ordinal,start,end,text) VALUES(?,1,1.1,2,?)",
            (sid, ROWS[0].text),
        )
        db.execute(
            "INSERT INTO media_jobs(id,video,state,created) VALUES(?,?,'queued',0)",
            ("a" * 32, V),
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
    if broken:
        with pytest.raises(sqlite3.OperationalError):
            Store(path)
        with closing(sqlite3.connect(path)) as db:
            assert db.execute("PRAGMA user_version").fetchone()[0] == version
            columns = {r[1] for r in db.execute("PRAGMA table_info(sources)")}
            assert ("acquisition" in columns) == (version >= 4)
            assert not db.execute(
                "SELECT 1 FROM sqlite_master WHERE name='job_subscribers'"
            ).fetchone()
            assert db.execute("SELECT id FROM sources").fetchone()[0] == sid
        return
    store = Store(path)
    assert store.ingest(V, [ROWS[0].model_dump()], "fixture")["duplicate"]
    assert store.search("synthetic") == [store.lookup(sid + ":1")]
    assert store.lookup(sid + ":1")["acquisition"] is None
    with closing(store.connect()) as db:
        assert db.execute("PRAGMA user_version").fetchone()[0] == 12
        assert db.execute("SELECT chapters FROM sources").fetchone()[0] == "[]"
        assert db.execute("SELECT title,enriched,languages FROM sources").fetchone()[:] == (
            None,
            0,
            None,
        )
        assert tuple(db.execute("SELECT input_kind,state FROM media_jobs").fetchone()) == (
            "local",
            "queued",
        )


def test_upgrade_v10_and_v11_to_v12_preserves_citations_and_enriched_flag(tmp_path):
    path = tmp_path / "v10.db"
    store = Store(path)
    sid_plain = store.ingest(V, [ROWS[0].model_dump()], "fixture")["source_id"]
    sid_enriched = store.save(
        V,
        ROWS,
        Provenance(origin="enriched-demo", channel="Two Minute Papers"),
        enriched=True,
    ).source_id
    # Simulate a schema 10 database before title/enriched/languages columns existed.
    with closing(sqlite3.connect(path)) as db, db:
        db.execute("PRAGMA foreign_keys=OFF")
        db.execute("ALTER TABLE sources DROP COLUMN languages")
        db.execute("ALTER TABLE sources DROP COLUMN title")
        db.execute("ALTER TABLE sources DROP COLUMN enriched")
        db.execute("PRAGMA user_version=10")
    upgraded = Store(path)
    assert upgraded.lookup(sid_plain + ":1")["text"] == ROWS[0].text
    assert upgraded.lookup(sid_enriched + ":1")["channel"] == "Two Minute Papers"
    assert upgraded.lookup(sid_plain + ":1")["languages"] is None
    with closing(upgraded.connect()) as db:
        assert db.execute("PRAGMA user_version").fetchone()[0] == 12
        flags = dict(db.execute("SELECT id,enriched FROM sources").fetchall())
        assert flags == {sid_plain: 0, sid_enriched: 1}
