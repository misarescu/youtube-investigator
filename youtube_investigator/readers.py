"""Short-lived, exclusive read connections shared only between overlapping callers."""

import sqlite3
from collections import deque
from collections.abc import Iterator
from concurrent.futures import Future
from contextlib import contextmanager
from pathlib import Path
from threading import Lock
from weakref import WeakValueDictionary


class Readers:
    def __init__(self, path: Path):
        self.path = path
        self.lock = Lock()
        self.slots = 2
        self.waiters: deque[Future[sqlite3.Connection | None]] = deque()

    def _acquire(self) -> sqlite3.Connection | None:
        with self.lock:
            if self.slots:
                self.slots -= 1
                return None
            if len(self.waiters) >= 256:
                raise ValueError("Read queue full; retry later")
            future = Future()
            self.waiters.append(future)
        try:
            return future.result(timeout=15)
        except BaseException:
            if not future.cancel():
                self._release(future.result())
            raise

    def _release(self, db: sqlite3.Connection | None):
        with self.lock:
            while self.waiters:
                future = self.waiters.popleft()
                if future.set_running_or_notify_cancel():
                    future.set_result(db)
                    return
            self.slots += 1
        if db is not None:
            db.close()

    @contextmanager
    def read(self) -> Iterator[sqlite3.Connection]:
        try:
            db = self._acquire()
        except TimeoutError:
            raise ValueError("Read queue timeout; retry later") from None
        try:
            if db is None:
                db = sqlite3.connect(self.path, timeout=15, check_same_thread=False)
                db.row_factory = sqlite3.Row
                db.execute("PRAGMA query_only=ON")
            yield db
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


def readers(path: str | Path) -> Readers:
    key = Path(path).absolute()
    with _lock:
        if group := _registry.get(key):
            return group
        group = Readers(key)
        _registry[key] = group
        return group
