import sqlite3
import tempfile
from contextlib import closing

import pytest

from youtube_investigator.coordination import TaskRequest, coordinate
from youtube_investigator.events import EventRequest, events
from youtube_investigator.maintenance import MaintenanceRequest, maintenance
from youtube_investigator.monitor import MonitorRequest, monitor

APPLY = MaintenanceRequest(dry_run=False, confirm=True, limit=1)


@pytest.mark.parametrize(
    "fields",
    [
        {"dry_run": False},
        {"dry_run": False, "confirm": 1},
        {"limit": 0},
        {"limit": 101},
        {"backup_path": "live.sqlite3"},
    ],
)
def test_strict_request(fields):
    with pytest.raises(ValueError):
        MaintenanceRequest(**fields)


def test_backup_and_bounded_retention(app, tmp_path_factory, monkeypatch):
    private = tmp_path_factory.mktemp("private")
    monkeypatch.setattr(tempfile, "tempdir", str(private))
    for origin in ("synthetic A", "synthetic B"):
        app.ingest("abcdefghijk", origin, track_id="demo-en")
    with closing(app.store.connect()) as db, db:
        db.execute("UPDATE sources SET expires_at='2001-01-01'")
        db.execute("UPDATE changes SET created='2001-01-01'")
        db.execute("INSERT INTO changes(kind,resource) VALUES('current','test')")
        db.execute("INSERT INTO result_sets VALUES('a',0,'[]',0),('b',0,'[]',0)")
        db.execute("INSERT INTO provider_cache VALUES(x'00',0,0,x'01')")
        db.execute("INSERT INTO provider_flights VALUES(x'00','test',0)")
        db.execute(
            "INSERT INTO audit_log(actor,operation,outcome,created) VALUES "
            "('test','test','ok','2001-01-01'),('test','test','ok',CURRENT_TIMESTAMP)"
        )
    preview = maintenance(app, MaintenanceRequest(limit=1))
    assert preview["dry_run"] and preview["backup"]["fts"] == "ok"
    assert not list(private.iterdir())
    assert events(app.store, EventRequest())["floor"] == 0
    for key in (
        "sources",
        "changes",
        "result_sets",
        "provider_cache",
        "provider_flights",
        "audit_log",
    ):
        assert preview["counts"][key] == 1
    assert maintenance(app, APPLY)["counts"] == preview["counts"]
    assert events(app.store, EventRequest())["floor"] == 1
    assert maintenance(app, APPLY)["counts"]["sources"] == 1
    assert not any(maintenance(app, APPLY)["counts"].values())
    with pytest.raises(ValueError, match="Cursor expired"):
        events(app.store, EventRequest(after=1))
    assert events(app.store, EventRequest())["items"][0]["kind"] == "current"
    with closing(app.store.connect()) as db:
        assert db.execute("SELECT count(*) FROM audit_log").fetchone()[0] == 1


def test_feed_rollback(app):
    with closing(app.store.connect()) as db, db:
        db.execute("INSERT INTO changes(created,kind,resource) VALUES('2001-01-01','test','test')")
        db.execute("""CREATE TRIGGER reject_floor BEFORE UPDATE ON feed_state
            BEGIN SELECT RAISE(ABORT,'floor blocked'); END""")
    with pytest.raises(sqlite3.IntegrityError, match="floor blocked"):
        maintenance(app, APPLY)
    feed = events(app.store, EventRequest())
    assert feed["floor"] == 0 and len(feed["items"]) == 1


def test_lease_fencing_and_expiry(app, tmp_path):
    app.investigations.start(["synthetic"])
    monitor(app, MonitorRequest(action="create", query="synthetic"))
    (tmp_path / "test.wav").write_bytes(b"synthetic")
    app.jobs.submit("abcdefghijk", "test.wav", "synthetic")
    app.jobs.claim()
    coordinate(app.store, TaskRequest(action="create", title="synthetic"), "local")
    coordinate(app.store, TaskRequest(action="claim"), "local")
    assert not any(maintenance(app, APPLY)["counts"].values())
    with closing(app.store.connect()) as db, db:
        db.execute("UPDATE tasks SET lease_until=0")
        db.execute("UPDATE media_jobs SET lease_until=0")
        db.execute("UPDATE investigations SET lease='expired',lease_until=0")
        db.execute(
            "INSERT INTO runs(id,actor,plan,lease) SELECT id,'local','{}','expired' FROM investigations"
        )
        db.execute("UPDATE monitors SET lease='expired',runs=1")
        db.execute(
            "INSERT INTO monitor_history(monitor,run,started,state) SELECT id,1,0,'running' FROM monitors"
        )
    assert sum(maintenance(app, MaintenanceRequest())["counts"].values()) == 5
    assert sum(maintenance(app, APPLY)["counts"].values()) == 5
    with closing(app.store.connect()) as db, db:
        assert db.execute("SELECT state FROM tasks").fetchone()[0] == "queued"
        assert db.execute("SELECT error FROM media_jobs").fetchone()[0] == "Worker interrupted"
        assert db.execute("SELECT state FROM monitor_history").fetchone()[0] == "interrupted"
        db.execute("UPDATE monitors SET expires=0")
        db.execute("UPDATE investigations SET created=0")
    counts = maintenance(app, APPLY)["counts"]
    assert counts["monitors"] == counts["investigations"] == 1
    with closing(app.store.connect()) as db:
        assert not db.execute("SELECT 1 FROM runs").fetchone()
        assert not db.execute("SELECT 1 FROM monitor_history").fetchone()


@pytest.mark.parametrize(
    ("damage", "error"),
    [
        ("UPDATE passages SET text='altered'", "FTS"),
        ("DELETE FROM passages", "Orphan source"),
        ("DELETE FROM sources", "Foreign key"),
    ],
)
def test_damage_stops_cleanup(app, damage, error):
    app.ingest("abcdefghijk", "synthetic", track_id="demo-en")
    with closing(app.store.connect()) as db, db:
        db.execute("PRAGMA foreign_keys=OFF")
        db.execute(damage)
        db.execute("INSERT INTO result_sets VALUES('a',0,'[]',0)")
    with pytest.raises(ValueError, match=error):
        maintenance(app, APPLY)
    with closing(app.store.connect()) as db:
        assert db.execute("SELECT count(*) FROM result_sets").fetchone()[0] == 1
