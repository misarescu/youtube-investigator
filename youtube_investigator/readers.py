"""Bounded read-only SQLite connection pool shared across concurrent readers."""

import sqlite3
from collections import deque
from collections.abc import Iterator
from concurrent.futures import Future
from contextlib import contextmanager
from pathlib import Path
from threading import Lock
from time import monotonic
from weakref import WeakValueDictionary

READ_LIMIT = (
    "Query exceeded the read time limit; narrow it by source_id, video, language "
    "or a more specific query"
)
# Virtual machine steps between checks of a read's deadline.
_PROGRESS_OPS = 1000


class Readers:
    def __init__(self, path: Path, max_connections: int = 4):
        self.path = path
        self.lock = Lock()
        self.max_connections = max_connections
        self.slots = max_connections
        self.idle: deque[sqlite3.Connection] = deque()
        self.waiters: deque[Future[sqlite3.Connection | None]] = deque()
        self._pool_refs = 0

    def resize(self, max_connections: int) -> None:
        with self.lock:
            if max_connections > self.max_connections:
                self.slots += max_connections - self.max_connections
                self.max_connections = max_connections

    @contextmanager
    def pooled(self) -> Iterator[None]:
        """Keep idle read-only connections warm across requests and close them on exit."""
        with self.lock:
            self._pool_refs += 1
        try:
            yield
        finally:
            to_close: list[sqlite3.Connection] = []
            with self.lock:
                self._pool_refs = max(0, self._pool_refs - 1)
                if self._pool_refs == 0:
                    while self.idle:
                        to_close.append(self.idle.popleft())
            for db in to_close:
                db.close()

    def _acquire(self) -> sqlite3.Connection | None:
        with self.lock:
            if self.slots:
                self.slots -= 1
                return self.idle.popleft() if self.idle else None
            if len(self.waiters) >= 256:
                raise ValueError("Read queue full; retry later")
            future: Future[sqlite3.Connection | None] = Future()
            self.waiters.append(future)
        try:
            return future.result(timeout=15)
        except BaseException:
            if not future.cancel():
                self._release(future.result())
            raise

    def _release(self, db: sqlite3.Connection | None) -> None:
        with self.lock:
            while self.waiters:
                future = self.waiters.popleft()
                if future.set_running_or_notify_cancel():
                    future.set_result(db)
                    return
            self.slots += 1
            if db is not None and self._pool_refs > 0 and len(self.idle) < self.max_connections:
                self.idle.append(db)
                return
        if db is not None:
            db.close()

    @contextmanager
    def read(self, limit: float = 30) -> Iterator[sqlite3.Connection]:
        """Borrow a read connection whose statements stop once `limit` seconds have passed."""
        try:
            db = self._acquire()
        except TimeoutError:
            raise ValueError("Read queue timeout; retry later") from None
        try:
            if db is None:
                # Read-write so a reader can recover a hot journal; never creates the file.
                db = sqlite3.connect(
                    f"{self.path.as_uri()}?mode=rw", uri=True, timeout=15, check_same_thread=False
                )
                db.row_factory = sqlite3.Row
                db.execute("PRAGMA query_only=ON")
                db.execute("PRAGMA trusted_schema=OFF")
            stop = monotonic() + limit
            db.set_progress_handler(lambda: monotonic() >= stop, _PROGRESS_OPS)
            try:
                yield db
            except sqlite3.OperationalError as error:
                if error.sqlite_errorcode == sqlite3.SQLITE_INTERRUPT:
                    raise ValueError(READ_LIMIT) from None
                raise
            # Clear the deadline first so the rollback always completes.
            db.set_progress_handler(None, 0)
            db.rollback()
        except BaseException:
            if db is not None:
                db.close()
                db = None
            raise
        finally:
            self._release(db)


_registry: WeakValueDictionary[Path, Readers] = WeakValueDictionary()
_lock = Lock()


def readers(path: str | Path, *, size: int | None = None) -> Readers:
    key = Path(path).absolute()
    with _lock:
        if group := _registry.get(key):
            if size is not None:
                group.resize(size)
            return group
        group = Readers(key, max_connections=size if size is not None else 4)
        _registry[key] = group
        return group
