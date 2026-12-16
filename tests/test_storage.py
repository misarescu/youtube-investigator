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
    with pytest.raises(ValueError, match="Boolean 'OR'"):
        store.search("revenue OR forecast")
    with pytest.raises(ValueError, match="cannot be empty"):
        store.search("")
    with pytest.raises(ValueError, match="cannot be empty"):
        store.search("   ")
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


def test_search_modes_preserve_text_ranking_and_filters(app):
    cues = ["ASISTENT", "doi asistenți", "Asistenților", "asistență", "studiu"]
    rows = [Segment(start=i, end=i + 1, text=t) for i, t in enumerate(cues)]
    sid = app.ingest(V, "synthetic", segments=rows, language="ro").source_id
    app.ingest(V, "another", segments=rows[:1], language="en")
    search = app.store.search
    assert [r["text"] for r in search("asistenti")] == [cues[1]]
    assert not search("asistent studiu", source_id=sid)
    assert not search('"asistent" studiu*')
    with pytest.raises(ValueError, match="Boolean 'OR'"):
        search('"asistent" OR studiu*')
    for word in ("asistent", "ASISTENȚI", "asistenților"):
        results = search(word, language="ro", word_mode="romanian")
        assert {r["text"] for r in results} == set(cues[:3])
        assert all(app.store.lookup(r["evidence_id"]) == r for r in results)
    assert len(search("doi asistent", word_mode="romanian")) == 1
    assert len(search("asistent", source_id=sid, word_mode="prefix")) == 4
    options = {"match": "any", "word_mode": "romanian", "source_id": sid}
    results = search("asistent studiu", **options)
    assert len(results) == 4
    assert search("asistent studiu", limit=2, offset=1, **options) == results[1:3]
    assert search("asistent studiu", language="en", **options) == []
    assert app.store.transcript(sid, offset=5) == []
    assert app.sources.list_sources(source_id=sid, offset=1) == []
    for invalid in ({"word_mode": "*"}, {"match": "OR"}, {"source_id": "bad"}):
        with pytest.raises(ValueError):
            search("test", **invalid)


def test_chapters_versioned_separately_from_speech(app, tmp_path):
    chapters = [{"start": 0, "title": " Intro "}, {"start": 17.25, "title": "Overview"}]
    path = tmp_path / "source.json"
    path.write_text(json.dumps({"segments": ROWS, "chapters": chapters}))
    plain = app.store.ingest(V, ROWS, "demo")
    item = app.ingest(V, "demo", file=path.name)
    assert item.source_id != plain["source_id"]
    assert app.sources.inspect(plain["source_id"]).chapters == []
    assert [c.model_dump() for c in app.sources.inspect(item.source_id).chapters] == chapters
    assert app.store.search("overview") == []
    assert app.store.lookup(item.source_id + ":1")["text"] == ROWS[0]["text"]
    assert app.ingest(V, "demo", file=path.name).duplicate
    with pytest.raises(ValueError, match="Supply chapters"):
        app.ingest(V, "demo", file=path.name, chapters=chapters)
    chapters[1]["title"] = "Discussion"
    path.write_text(json.dumps({"segments": ROWS, "chapters": chapters}))
    assert not app.ingest(V, "demo", file=path.name).duplicate
    assert app.sources.inspect(item.source_id).chapters[1].title == "Overview"
    track = app.ingest(V, "fiction", track_id="demo-en", chapters=chapters)
    assert app.refresh_source(track.source_id).duplicate


def test_equal_start_cues_preserve_input_order(app):
    cues = [
        Segment(start=252.0, end=256.0, text="And what a time to be alive!"),
        Segment(start=252.0, end=253.5, text="[laughter]"),
        Segment(start=252.0, end=256.0, text="Another simultaneous note"),
        Segment(start=10.0, end=12.0, text="Earlier cue"),
    ]
    receipt = app.ingest(V, "order-test", segments=cues)
    assert receipt.duplicate_starts == 2
    transcript = app.store.transcript(receipt.source_id)
    assert [row["text"] for row in transcript] == [
        "Earlier cue",
        "And what a time to be alive!",
        "[laughter]",
        "Another simultaneous note",
    ]
    assert [row["evidence_id"] for row in transcript] == [
        f"{receipt.source_id}:{i}" for i in range(1, 5)
    ]
