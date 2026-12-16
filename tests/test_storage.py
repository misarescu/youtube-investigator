import hashlib
import json
import sqlite3
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing

import pytest

from youtube_investigator.evidence import Segment
from youtube_investigator.storage import Store

V = "abcdefghijk"
ROWS = [
    {"start": 12.99, "end": 18, "text": "Revenue doubled"},
    {"start": 18, "end": 24, "text": "The forecast remains uncertain."},
]


def test_upgrade_v01_in_place(tmp_path):
    path = tmp_path / "old.sqlite3"
    payload = [
        V,
        "original",
        [(12.99, 18.0, "Revenue doubled"), (18.0, 24.0, "The forecast remains uncertain.")],
    ]
    sid = hashlib.sha256(json.dumps(payload, ensure_ascii=False).encode()).hexdigest()
    with closing(sqlite3.connect(path)) as db, db:
        db.execute(
            "CREATE TABLE sources (id TEXT PRIMARY KEY, video TEXT, origin TEXT, added TEXT)"
        )
        db.execute(
            "CREATE VIRTUAL TABLE segments USING fts5(source_id UNINDEXED, video UNINDEXED, start UNINDEXED, end UNINDEXED, text)"
        )
        db.execute("INSERT INTO sources VALUES (?,?,?,?)", (sid, V, "original", "2025-01-01"))
        db.executemany(
            "INSERT INTO segments VALUES (?,?,?,?,?)", [(sid, V, *r) for r in payload[2]]
        )
    store = Store(path)
    assert store.ingest(V, ROWS, "original") == {"source_id": sid, "duplicate": True, "segments": 2}
    assert Store(path).search("revenue")[0]["added"] == "2025-01-01"
    assert len(store.transcript(sid)) == 2


def test_idempotent_concurrent_writes_and_versioning(app):
    store = app.store
    with ThreadPoolExecutor(max_workers=4) as pool:
        results = list(pool.map(lambda _: store.ingest(V, ROWS, "demo"), range(6)))
    assert sum(not r["duplicate"] for r in results) == 1
    assert store.ingest(V, ROWS[::-1], "demo")["duplicate"]
    assert not store.ingest(V, ROWS, "another origin")["duplicate"]
    assert not store.ingest(V, [{**ROWS[0], "speaker": "Jo"}], "demo")["duplicate"]
    assert len(store.search("revenue")) == 3


def test_search_context_page_filters_and_lookup(app):
    receipt = app.ingest(
        V, "fictional", segments=[Segment(**row) for row in ROWS], enrich=True, language="en"
    )
    store = Store(app.settings.evidence_db)
    store.ingest("ABCDEFGHIJK", [{"start": 0, "end": 1, "text": "Revenue fell in Zürich"}], "demo")
    hit = store.search("REVENUE doubled", channel="Synthetic Research Channel", language="en")[0]
    assert hit["timestamp_url"] == f"https://www.youtube.com/watch?v={V}&t=12s"
    assert hit["verification_status"] == "unverified"
    assert hit["published_at"] == "2025-01-15T12:00:00Z"
    assert store.lookup(hit["evidence_id"]) == hit
    assert store.context(receipt.source_id, 12, 18) == [hit]
    assert store.context(receipt.source_id, 18, 19) == store.transcript(receipt.source_id, 1, 1)
    assert len(store.search("revenue")) == 2
    assert store.search("revenue", limit=1, offset=1) == store.search("revenue")[1:]
    assert store.search("zurich")[0]["video_id"] == "ABCDEFGHIJK"
    assert store.search("revenue", channel="' OR 1=1 --") == []
    assert store.search("revenue forecast") == []
    assert store.search("revenue OR forecast") == []
    with pytest.raises(ValueError):
        store.search("x " * 31)
    with pytest.raises(ValueError):
        store.context(receipt.source_id, 0, float("inf"))


def test_rollback_on_partial_insert(app):
    with closing(app.store.connect()) as db, db:
        db.execute("""CREATE TRIGGER broken BEFORE INSERT ON passages WHEN new.ordinal=2
                    BEGIN SELECT RAISE(ABORT,'write failure'); END""")
    with pytest.raises(sqlite3.IntegrityError):
        app.store.ingest(V, ROWS, "demo")
    assert app.store.search("revenue") == []
    with closing(app.store.connect()) as db:
        assert db.execute("SELECT count(*) FROM sources").fetchone()[0] == 0


def test_unrelated_database_is_left_untouched(tmp_path):
    path = tmp_path / "other.sqlite3"
    with closing(sqlite3.connect(path)) as db, db:
        db.execute("CREATE TABLE segments (text TEXT)")
        db.execute("INSERT INTO segments VALUES ('keep me')")
    with pytest.raises(RuntimeError, match="Unrecognized"):
        Store(path)
    with closing(sqlite3.connect(path)) as db:
        assert db.execute("SELECT * FROM segments").fetchall() == [("keep me",)]
        assert db.execute("PRAGMA user_version").fetchone() == (0,)
