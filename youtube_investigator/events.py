"""Transactional change feed with resumable cursors and opt-in operator delivery."""

import time
from contextlib import closing

import httpx
from pydantic import BaseModel, ConfigDict, Field

from .evidence import Limit
from .storage import Store

SCHEMA = (
    """CREATE TABLE changes(
        seq INTEGER PRIMARY KEY AUTOINCREMENT, created TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
        kind TEXT NOT NULL, resource TEXT NOT NULL)""",
    "CREATE INDEX changes_created ON changes(created)",
    "CREATE TABLE feed_state(floor INTEGER NOT NULL)",
    "INSERT INTO feed_state VALUES(0)",
    *(
        f"""CREATE TRIGGER feed_{label} AFTER {operation} ON {table} BEGIN
        INSERT INTO changes(kind,resource) VALUES('{label}',{resource}); END"""
        for label, operation, table, resource in (
            ("source_added", "INSERT", "sources", "new.id"),
            ("source_removed", "DELETE", "sources", "old.id"),
            ("source_refreshed", "UPDATE OF refreshed_at", "sources", "new.id"),
            ("finding_added", "INSERT", "findings", "new.id"),
            ("finding_removed", "DELETE", "findings", "old.id"),
            ("review_added", "INSERT", "reviews", "new.finding"),
            ("task_changed", "INSERT", "task_events", "new.task_id"),
            ("monitor_changed", "UPDATE OF state", "monitor_history", "new.monitor"),
            ("job_changed", "UPDATE OF state", "media_jobs", "new.id"),
        )
    ),
)


class EventRequest(BaseModel):
    model_config = ConfigDict(extra="forbid")
    after: int = Field(0, ge=0, le=2**63 - 1)
    limit: Limit = 50
    wait_seconds: int = Field(0, ge=0, le=20)


def events(store: Store, request: EventRequest) -> dict:
    deadline = time.monotonic() + request.wait_seconds
    while True:
        with closing(store.connect()) as db:
            db.execute("BEGIN")
            floor = db.execute("SELECT floor FROM feed_state").fetchone()[0]
            if request.after and request.after < floor:
                raise ValueError("Cursor expired; rebuild the workspace snapshot")
            rows = db.execute(
                "SELECT * FROM changes WHERE seq>? ORDER BY seq LIMIT ?",
                (request.after, request.limit),
            ).fetchall()
        remaining = deadline - time.monotonic()
        if rows or remaining <= 0:
            return {
                "items": [dict(row) for row in rows],
                "floor": floor,
                "cursor": rows[-1]["seq"] if rows else max(request.after, floor),
            }
        time.sleep(min(remaining, 0.5))


def notify(
    store: Store, request: EventRequest, transport: httpx.BaseTransport | None = None
) -> dict:
    endpoint = store.settings.notification_url
    token = store.settings.notification_token
    if not endpoint or not token or not token.get_secret_value():
        raise ValueError("Configure NOTIFICATION_URL and NOTIFICATION_TOKEN")
    batch = events(store, request)
    if batch["items"]:
        try:
            headers = {"Authorization": "Bearer " + token.get_secret_value()}
            with (
                httpx.Client(
                    timeout=10, trust_env=False, follow_redirects=False, transport=transport
                ) as client,
                client.stream("POST", str(endpoint), json=batch, headers=headers) as reply,
            ):
                if not reply.is_success:
                    raise ValueError("Notification rejected; keep previous cursor")
        except (httpx.HTTPError, UnicodeError):
            raise ValueError("Notification failed; keep previous cursor") from None
    return {"cursor": batch["cursor"], "count": len(batch["items"])}
