import sqlite3
from concurrent.futures import Future, ThreadPoolExecutor
from contextlib import closing
from threading import Event

import pytest

from youtube_investigator.readers import readers
from youtube_investigator.storage import Store


def test_reader_handoff_releases_snapshot_and_isolates_files(app, tmp_path, monkeypatch):
    store = app.store
    other = Store(tmp_path / "other.sqlite3")
    group = readers(store.path)
    assert group.max_connections == 4
    receipt = app.ingest("abcdefghijk", "Synthetic", track_id="demo-en")
    source = receipt.source_id
    ready = Event()

    class Waiting(Future):
        def result(self, timeout=None):
            ready.set()
            return super().result(timeout=timeout)

    with ThreadPoolExecutor(1) as pool, group.read(), group.read(), group.read():
        with group.read() as db:
            db.execute("BEGIN")
            assert db.execute("SELECT COUNT(*) FROM sources").fetchone()[0] == 1
            assert not other.search("revenue")
            with pytest.raises(sqlite3.OperationalError, match="readonly"):
                db.execute("DELETE FROM sources")
            monkeypatch.setattr("youtube_investigator.readers.Future", Waiting)

            def follow():
                with group.read() as reused:
                    assert reused is db and not reused.in_transaction
                    return reused.execute("SELECT COUNT(*) FROM sources").fetchone()[0]

            waiting = pool.submit(follow)
            assert ready.wait(2)
        assert waiting.result(timeout=3) == 1
    assert group.slots == 4
    # Pooled mode reuses idle read connections and closes them on exit.
    with group.pooled():
        with group.read() as first:
            first_id = id(first)
        assert len(group.idle) == 1
        with group.read() as second:
            assert id(second) == first_id
    assert len(group.idle) == 0
    with closing(store.connect()) as db, db:
        db.execute("UPDATE sources SET expires_at=''")
    with pytest.raises(ValueError, match="expired"):
        store.search("revenue", source_id=source)
    assert not store.lookup(source + ":1") and group.slots == 4


def test_multiple_query_modes_remain_isolated(app):
    app.ingest("abcdefghijk", "Synthetic", track_id="demo-en")

    def query(index):
        if index % 2:
            return app.store.search("ven", word_mode="substring")
        return app.store.search("fictional", word_mode="exact")

    expected = [query(index) for index in range(2)]
    with ThreadPoolExecutor(16) as pool:
        assert list(pool.map(query, range(100))) == expected * 50
