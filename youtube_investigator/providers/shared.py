"""SQLite coordination for the built-in providers. Never hold a lock over HTTP."""

import hashlib
import json
import math
import sqlite3
import time
from collections.abc import Callable, Iterator
from contextlib import closing, contextmanager
from datetime import timedelta
from typing import TYPE_CHECKING
from uuid import uuid4

from ..config import Settings
from ..operations import count
from . import Provider, ProviderError

if TYPE_CHECKING:
    from ..storage import Store


SCHEMA: tuple[str, ...] = (
    """CREATE TABLE provider_requests(
        id TEXT PRIMARY KEY, started REAL NOT NULL, rpm INTEGER NOT NULL)""",
    """CREATE TABLE provider_cache(
        digest BLOB PRIMARY KEY, created REAL NOT NULL, expires REAL NOT NULL,
        body BLOB NOT NULL CHECK(length(body)<=2097152))""",
    """CREATE TABLE provider_flights(
        digest BLOB PRIMARY KEY, owner TEXT UNIQUE NOT NULL, expires REAL NOT NULL)""",
    """CREATE TRIGGER invalidate_provider_cache AFTER UPDATE ON cache_epoch BEGIN
        DELETE FROM provider_cache;
        DELETE FROM provider_flights;
    END""",
)


def attach(provider: Provider, store: "Store") -> None:
    from .fixture import Fixture
    from .youtube import YouTube

    if isinstance(provider, YouTube):
        provider.shared = Shared(store, provider.settings, "youtube")
    elif isinstance(provider, Fixture):
        provider.shared = Shared(store, store.settings, "fixture")


class Shared:
    def __init__(self, store: "Store", settings: Settings, name: str):
        self.store = store
        self.settings = settings
        self.name = name

    @contextmanager
    def _transaction(self) -> Iterator[sqlite3.Connection]:
        with closing(self.store.connect()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            yield db

    def clear(self) -> None:
        with self._transaction() as db:
            db.execute("DELETE FROM provider_cache")
            db.execute("DELETE FROM provider_flights")

    def _one_off(self, db: sqlite3.Connection, now: float) -> ProviderError | None:
        from ..investigations import SEARCH_COST, _pacific

        local = _pacific(int(now))
        day = local.date().isoformat()
        db.execute(
            """INSERT INTO discovery_quota(provider,day,budget) VALUES (?,?,?)
            ON CONFLICT(provider) DO UPDATE SET day=excluded.day,
            spent=CASE WHEN day=excluded.day THEN spent ELSE 0 END,
            budget=CASE WHEN day=excluded.day THEN min(budget,excluded.budget)
                        ELSE excluded.budget END""",
            (self.name, day, self.settings.discovery_daily_budget),
        )
        spent, budget = db.execute(
            "SELECT spent,budget FROM discovery_quota WHERE provider=?", (self.name,)
        ).fetchone()
        if spent + SEARCH_COST > budget:
            midnight = (local + timedelta(days=1)).replace(hour=0, minute=0, second=0)
            return ProviderError(
                "Daily search budget exhausted. Retry after midnight Pacific time",
                429,
                math.ceil(midnight.timestamp() - now),
            )
        db.execute(
            "UPDATE discovery_quota SET spent=spent+? WHERE provider=?",
            (SEARCH_COST, self.name),
        )
        return None

    def fixture_search(self) -> None:
        with self._transaction() as db:
            error = self._one_off(db, time.time())
        if error:
            raise error

    def _rate(self, db: sqlite3.Connection, now: float) -> None:
        cooldown = db.execute(
            "SELECT retry_at FROM discovery_quota WHERE provider=?", (self.name,)
        ).fetchone()
        wait = math.ceil(cooldown[0] - now) if cooldown else 0
        db.execute("DELETE FROM provider_requests WHERE started<=?", (now - 60,))
        starts = db.execute("SELECT started,rpm FROM provider_requests ORDER BY started").fetchall()
        limit = min([self.settings.youtube_requests_per_minute, *(row[1] for row in starts)])
        if len(starts) >= limit:
            wait = max(wait, math.ceil(starts[-limit][0] + 60 - now))
        if wait > 0:
            raise ProviderError(f"Rate limited. Retry in {wait}s", 429, wait)

    def _cached(self, db: sqlite3.Connection, digest: bytes, now: float) -> bytes | None:
        hit = db.execute(
            """SELECT body FROM provider_cache WHERE digest=? AND expires>? AND created>?""",
            (digest, now, now - self.settings.youtube_cache_seconds),
        ).fetchone()
        return hit[0] if hit else None

    def _wait(self, digest: bytes, owner: str) -> bytes:
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            time.sleep(0.05)
            with closing(self.store.connect()) as db:
                now = time.time()
                if db.execute(
                    "SELECT 1 FROM provider_flights WHERE owner=? AND expires>?", (owner, now)
                ).fetchone():
                    continue
                hit = self._cached(db, digest, now)
                if hit is not None:
                    return hit
                break
        raise ProviderError("Concurrent YouTube request unavailable. Retry later", 503)

    def request(
        self,
        resource: str,
        params: dict,
        download: Callable[[], bytes],
        *,
        oauth: bool,
        fresh: bool,
        reserve: Callable[[], None] | None,
    ) -> bytes:
        digest = None
        if not oauth:
            digest = hashlib.sha256(
                json.dumps([resource, params], sort_keys=True).encode()
            ).digest()
        owner = uuid4().hex
        ttl = self.settings.youtube_cache_seconds
        other = None
        error = None
        with self._transaction() as db:
            now = time.time()
            db.execute("DELETE FROM provider_cache WHERE expires<=?", (now,))
            db.execute("DELETE FROM provider_flights WHERE expires<=?", (now,))
            if digest:
                if ttl and not fresh:
                    hit = self._cached(db, digest, now)
                    if hit is not None:
                        count(db, "cache_hits")
                        if resource == "search":
                            count(db, "search_cache_hits")
                        return hit
                other = db.execute(
                    "SELECT owner FROM provider_flights WHERE digest=?", (digest,)
                ).fetchone()
            if other:
                count(db, "joined_requests")
            else:
                self._rate(db, now)
                if resource == "search" and reserve is None:
                    error = self._one_off(db, now)
                if not error:
                    db.execute(
                        "INSERT INTO provider_requests VALUES (?,?,?)",
                        (owner, now, self.settings.youtube_requests_per_minute),
                    )
                    if digest:
                        db.execute("DELETE FROM provider_cache WHERE digest=?", (digest,))
                        db.execute(
                            "INSERT INTO provider_flights VALUES (?,?,?)",
                            (digest, owner, now + 120),
                        )
        if other and digest:
            if not ttl:
                raise ProviderError("Identical YouTube request in progress. Retry later", 503)
            return self._wait(digest, other[0])
        if error:
            raise error

        sent = False
        data = None
        cooldown = None
        try:
            if reserve:
                reserve()
            sent = True
            data = download()
            return data
        except ProviderError as exc:
            if sent and exc.retry_after:
                cooldown = math.ceil(time.time() + exc.retry_after)
            raise
        finally:
            with self._transaction() as db:
                if not sent:
                    db.execute("DELETE FROM provider_requests WHERE id=?", (owner,))
                if cooldown:
                    db.execute(
                        """INSERT INTO discovery_quota(provider,day,budget,retry_at) VALUES (?,'',?,?)
                           ON CONFLICT(provider) DO UPDATE SET retry_at=max(retry_at,excluded.retry_at)""",
                        (self.name, self.settings.discovery_daily_budget, cooldown),
                    )
                now = time.time()
                owned = db.execute(
                    "DELETE FROM provider_flights WHERE owner=? AND expires>?", (owner, now)
                ).rowcount
                if owned and ttl and data is not None:
                    db.execute(
                        "INSERT INTO provider_cache VALUES (?,?,?,?)",
                        (digest, now, now + ttl, data),
                    )
                    db.execute(
                        """DELETE FROM provider_cache WHERE rowid IN
                        (SELECT rowid FROM provider_cache ORDER BY created DESC,rowid DESC
                         LIMIT -1 OFFSET 64)"""
                    )
