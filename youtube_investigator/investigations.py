"""Resumable, one-page-at-a-time discovery. No network I/O inside a transaction."""

import hashlib
import math
import sqlite3
import time
from collections.abc import Iterator
from contextlib import closing, contextmanager
from datetime import datetime, timedelta
from typing import Annotated, Literal
from uuid import uuid4
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

from pydantic import AwareDatetime, BaseModel, Field, TypeAdapter

from .evidence import Limit, Offset, video_id
from .providers import ChannelRef, Discovery, PageSize, Provider, ProviderError, VideoPage
from .storage import Store

InvestigationId = Annotated[str, Field(pattern=r"^[a-f0-9]{32}$")]
Budget = Annotated[int, Field(ge=1, le=1_000_000)]
Queries = Annotated[
    list[Annotated[str, Field(min_length=1, max_length=256)]], Field(min_length=1, max_length=20)
]
# https://developers.google.com/youtube/v3/determine_quota_cost
SEARCH_COST = 1
LEASE_SECONDS = 120
RETENTION_SECONDS = 30 * 86400
PENDING = """SELECT * FROM discovery_queries WHERE investigation=?
             AND (pages=0 OR token IS NOT NULL) ORDER BY pages,position LIMIT 1"""


class QueryProgress(BaseModel):
    filters: Discovery
    pages: int
    complete: bool


class Match(BaseModel):
    video_id: str
    queries: list[str]


class Investigation(BaseModel):
    investigation_id: InvestigationId
    provider: Literal["fixture", "youtube"]
    state: Literal[
        "ready",
        "running",
        "complete",
        "budget_exhausted",
        "cooldown",
        "invalid_page_token",
        "provider_error",
        "access_denied",
    ]
    message: str
    retry_after: int | None = None
    day: str
    daily_budget: int
    spent: int
    shared_daily_budget: int
    shared_spent: int
    queries: list[QueryProgress]
    total_videos: int
    videos: list[Match]


_MESSAGES = {
    "ready": "Resume to fetch one page.",
    "running": "Page in progress. Check status again or resume after the lease expires.",
    "complete": "All queries complete.",
    "budget_exhausted": "Daily search budget exhausted. Resume after midnight Pacific time.",
    "cooldown": "Provider rate or quota limit. Wait at least retry_after seconds before resuming.",
    "invalid_page_token": "Rejected or repeated page token. Start a new investigation.",
    "provider_error": "Search failed. Check credentials, filters and connectivity before resuming.",
    "access_denied": "Check API key and permissions before resuming.",
}


class _Paused(Exception):
    """Stop before dispatch without consuming a request."""


def _pacific(now: int) -> datetime:
    try:
        return datetime.fromtimestamp(now, ZoneInfo("America/Los_Angeles"))
    except ZoneInfoNotFoundError:
        raise RuntimeError("Discovery budgets require system IANA time zone data") from None


class Investigations:
    def __init__(self, store: Store, provider: Provider):
        self.store = store
        self.provider = provider
        self.name = store.settings.youtube_provider

    @contextmanager
    def _transaction(self) -> Iterator[tuple[sqlite3.Connection, int, str]]:
        with closing(self.store.connect()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            now = int(time.time())
            day = _pacific(now).date().isoformat()
            db.execute("DELETE FROM investigations WHERE created<=?", (now - RETENTION_SECONDS,))
            # A second process can tighten today's shared cap but cannot reset or raise it.
            db.execute(
                """INSERT INTO discovery_quota(provider,day,budget) VALUES (?,?,?)
                ON CONFLICT(provider) DO UPDATE SET day=excluded.day,
                spent=CASE WHEN day=excluded.day THEN spent ELSE 0 END,
                budget=CASE WHEN day=excluded.day THEN min(budget,excluded.budget)
                            ELSE excluded.budget END""",
                (self.name, day, self.store.settings.discovery_daily_budget),
            )
            yield db, now, day

    def _get(self, db: sqlite3.Connection, key: str, day: str) -> sqlite3.Row:
        db.execute(
            """UPDATE investigations SET spent=0,day=?,
            state=CASE WHEN state='budget_exhausted' THEN 'ready' ELSE state END
            WHERE id=? AND day<>?""",
            (day, key, day),
        )
        row = db.execute(
            """SELECT i.*, q.budget shared_budget, q.spent shared_spent, q.retry_at
            FROM investigations i JOIN discovery_quota q ON i.provider=q.provider
            WHERE i.id=? AND i.provider=?""",
            (key, self.name),
        ).fetchone()
        if row is None:
            raise ValueError("Investigation unavailable. Check ID, provider and 30-day expiry")
        return row

    def start(
        self,
        queries: Queries,
        daily_budget: Budget = 10,
        page_size: PageSize = 10,
        channel_id: ChannelRef | None = None,
        published_after: AwareDatetime | None = None,
        published_before: AwareDatetime | None = None,
    ) -> Investigation:
        resolved_channel = self.provider.resolve_channel(channel_id) if channel_id else None
        filters = [
            Discovery(
                query=q,
                channel_id=resolved_channel,
                limit=page_size,
                published_after=published_after,
                published_before=published_before,
            )
            for q in TypeAdapter(Queries).validate_python(queries)
        ]
        if len({f.query for f in filters}) != len(filters):
            raise ValueError("Provide distinct queries")
        budget = TypeAdapter(Budget).validate_python(daily_budget)
        key = uuid4().hex
        with self._transaction() as (db, now, day):
            db.execute(
                """INSERT INTO investigations(id,provider,created,budget,day)
                        VALUES (?,?,?,?,?)""",
                (key, self.name, now, budget, day),
            )
            db.executemany(
                """INSERT INTO discovery_queries(investigation,position,filters)
                           VALUES (?,?,?)""",
                [(key, i, f.model_dump_json()) for i, f in enumerate(filters)],
            )
        return self.status(key)

    def status(
        self, investigation_id: InvestigationId, limit: Limit = 20, offset: Offset = 0
    ) -> Investigation:
        key = TypeAdapter(InvestigationId).validate_python(investigation_id)
        limit = TypeAdapter(Limit).validate_python(limit)
        offset = TypeAdapter(Offset).validate_python(offset)
        with self._transaction() as (db, now, day):
            row = self._get(db, key, day)
            progress = []
            for item in db.execute(
                """SELECT * FROM discovery_queries WHERE investigation=?
                                     ORDER BY position""",
                (key,),
            ):
                filters = Discovery.model_validate_json(item["filters"])
                filters.page_token = item["token"]
                progress.append(
                    QueryProgress(
                        filters=filters,
                        pages=item["pages"],
                        complete=item["pages"] > 0 and item["token"] is None,
                    )
                )
            total = db.execute(
                "SELECT count(DISTINCT video) FROM discovery_matches WHERE investigation=?", (key,)
            ).fetchone()[0]
            matches = []
            for video, positions in db.execute(
                """SELECT video,group_concat(position)
                FROM discovery_matches WHERE investigation=? GROUP BY video
                ORDER BY video LIMIT ? OFFSET ?""",
                (key, limit, offset),
            ):
                matches.append(
                    Match(
                        video_id=video,
                        queries=[
                            progress[i].filters.query
                            for i in sorted(map(int, positions.split(",")))
                        ],
                    )
                )
        state = row["state"]
        retry = None
        if state not in ("complete", "invalid_page_token"):
            if (row["lease_until"] or 0) > now:
                state, retry = "running", row["lease_until"] - now
            elif row["retry_at"] > now:
                state, retry = "cooldown", row["retry_at"] - now
            elif state == "budget_exhausted":
                local = _pacific(now)
                midnight = (local + timedelta(days=1)).replace(hour=0, minute=0, second=0)
                retry = int(midnight.timestamp()) - now
        return Investigation(
            investigation_id=key,
            provider=self.name,
            state=state,
            message=_MESSAGES[state],
            retry_after=retry,
            day=day,
            daily_budget=row["budget"],
            spent=row["spent"],
            shared_daily_budget=row["shared_budget"],
            shared_spent=row["shared_spent"],
            queries=progress,
            total_videos=total,
            videos=matches,
        )

    def _reserve(self, key: str, lease: str) -> None:
        with self._transaction() as (db, now, day):
            row = self._get(db, key, day)
            if row["lease"] != lease or row["lease_until"] <= now or row["retry_at"] > now:
                raise _Paused("ready")
            if (
                row["spent"] + SEARCH_COST > row["budget"]
                or row["shared_spent"] + SEARCH_COST > row["shared_budget"]
            ):
                raise _Paused("budget_exhausted")
            db.execute(
                "UPDATE discovery_quota SET spent=spent+? WHERE provider=?",
                (SEARCH_COST, self.name),
            )
            db.execute("UPDATE investigations SET spent=spent+? WHERE id=?", (SEARCH_COST, key))

    def resume(self, investigation_id: InvestigationId) -> Investigation:
        key = TypeAdapter(InvestigationId).validate_python(investigation_id)
        lease = uuid4().hex
        with self._transaction() as (db, now, day):
            row = self._get(db, key, day)
            item = db.execute(PENDING, (key,)).fetchone()
            if (
                not item
                or row["state"] == "invalid_page_token"
                or (row["lease_until"] or 0) > now
                or row["retry_at"] > now
            ):
                item = None
            else:
                db.execute(
                    "UPDATE investigations SET lease=?,lease_until=? WHERE id=?",
                    (lease, now + LEASE_SECONDS, key),
                )
        if item:
            self._fetch(key, lease, item)
        return self.status(key)

    def _fetch(self, key: str, lease: str, item: sqlite3.Row) -> None:
        filters = Discovery.model_validate_json(item["filters"])
        filters.page_token = item["token"]
        page = None
        state = "ready"
        retry = 0
        try:
            page = self.provider.search(filters, reserve=lambda: self._reserve(key, lease))
        except _Paused as exc:
            state = str(exc)
        except ProviderError as exc:
            if exc.retry_after or exc.status == 429:
                retry = exc.retry_after or 60
            elif exc.status == 400 and filters.page_token:
                state = "invalid_page_token"
            elif exc.status in (401, 403):
                state = "access_denied"
            else:
                state = "provider_error"
        with self._transaction() as (db, _now, day):
            if retry:
                db.execute(
                    "UPDATE discovery_quota SET retry_at=max(retry_at,?) WHERE provider=?",
                    (math.ceil(time.time()) + retry, self.name),
                )
            if self._get(db, key, day)["lease"] != lease:
                return  # A newer attempt owns this cursor.
            if page and page.next_page_token:
                # Catch cycles even across restarts and cached responses.
                digest = hashlib.sha256(page.next_page_token.encode()).digest()
                inserted = db.execute(
                    """INSERT INTO discovery_tokens(investigation,position,digest)
                    VALUES (?,?,?) ON CONFLICT DO NOTHING""",
                    (key, item["position"], digest),
                )
                if not inserted.rowcount:
                    page, state = None, "invalid_page_token"
            if page is not None:
                self._commit_page(db, key, item["position"], page)
                if db.execute(PENDING, (key,)).fetchone() is None:
                    state = "complete"
            db.execute(
                "UPDATE investigations SET state=?,lease=NULL,lease_until=NULL WHERE id=?",
                (state, key),
            )

    @staticmethod
    def _commit_page(db: sqlite3.Connection, key: str, position: int, page: VideoPage) -> None:
        db.executemany(
            """INSERT INTO discovery_matches(investigation,video,position)
                       VALUES (?,?,?) ON CONFLICT DO NOTHING""",
            [(key, video_id(v.video_id), position) for v in page.videos],
        )
        db.execute(
            """UPDATE discovery_queries SET token=?,pages=pages+1
                   WHERE investigation=? AND position=?""",
            (page.next_page_token, key, position),
        )
