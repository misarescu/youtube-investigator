"""Cooperative research tasks within one operator-selected SQLite workspace."""

import sqlite3
from contextlib import closing
from time import time
from typing import Literal, Self
from uuid import uuid4

from pydantic import BaseModel, ConfigDict, Field, model_validator

from .evidence import Limit, Offset
from .results import SetId
from .storage import Store

SCHEMA: tuple[str, ...] = (
    """CREATE TABLE tasks(
        task_id TEXT PRIMARY KEY, title TEXT NOT NULL, creator TEXT NOT NULL,
        created REAL NOT NULL, deadline REAL NOT NULL, priority INTEGER NOT NULL,
        state TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, max_attempts INTEGER NOT NULL,
        worker TEXT, lease TEXT, lease_until REAL, checkpoint TEXT, set_id TEXT, finished REAL)""",
    "CREATE INDEX task_queue ON tasks(state, creator)",
    "CREATE INDEX task_retention ON tasks(finished)",
    """CREATE TABLE task_dependencies(
        task_id TEXT REFERENCES tasks(task_id) ON DELETE CASCADE,
        prerequisite TEXT NOT NULL, PRIMARY KEY(task_id, prerequisite))""",
    "CREATE INDEX task_children ON task_dependencies(prerequisite)",
    """CREATE TABLE task_events(
        id INTEGER PRIMARY KEY, task_id TEXT REFERENCES tasks(task_id) ON DELETE CASCADE,
        at REAL NOT NULL, actor TEXT, event TEXT NOT NULL)""",
    "CREATE INDEX task_history ON task_events(task_id, id)",
)

MAX_ACTIVE = 1000
MAX_PER_CREATOR = 100
MAX_RUNNING = 64
MAX_PER_WORKER = 4
MAX_RETAINED = 10000
MAX_CHECKPOINTS = 64
LEASE_SECONDS = 120
RETENTION = 30 * 86400


class TaskRequest(BaseModel):
    """Create with title, claim the next ready task, or update with task_id and lease."""

    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True, strict=True)
    action: Literal[
        "create",
        "claim",
        "heartbeat",
        "checkpoint",
        "complete",
        "fail",
        "cancel",
        "status",
        "list",
        "history",
    ]
    task_id: SetId | None = None
    title: str | None = Field(None, pattern=r"\S", max_length=256)
    priority: int = Field(0, ge=0, le=9)
    dependencies: list[SetId] = Field(default_factory=list, max_length=16)
    timeout_seconds: int = Field(86400, ge=1, le=604800)
    max_attempts: int = Field(3, ge=1, le=10)
    lease: SetId | None = Field(None, repr=False)
    checkpoint: str | None = Field(None, pattern=r"\S", max_length=512)
    set_id: SetId | None = None
    limit: Limit = 20
    offset: Offset = 0

    @model_validator(mode="after")
    def validate_action(self) -> Self:
        required = set()
        optional = set()
        if self.action == "create":
            required.add("title")
            optional.update(("priority", "dependencies", "timeout_seconds", "max_attempts"))
            if len(set(self.dependencies)) != len(self.dependencies):
                raise ValueError("Duplicate dependency")
        elif self.action not in ("claim", "list"):
            required.add("task_id")
        if self.action in ("heartbeat", "checkpoint", "complete", "fail"):
            required.add("lease")
        if self.action == "checkpoint":
            required.add("checkpoint")
        if self.action in ("complete", "checkpoint"):
            optional.add("set_id")
        if self.action in ("history", "list"):
            optional.update(("limit", "offset"))
        for field in sorted(required):
            if getattr(self, field) is None:
                raise ValueError(f"{self.action} requires {field}")
        if self.model_fields_set - required - optional - {"action"}:
            raise ValueError(f"Unexpected fields for {self.action}")
        return self


def _event(db: sqlite3.Connection, key: str, now: float, actor: str | None, event: str):
    db.execute(
        "INSERT INTO task_events(task_id,at,actor,event) VALUES(?,?,?,?)",
        (key, now, actor, event),
    )


def _stop(db: sqlite3.Connection, key: str, now: float, state: str):
    db.execute(
        """UPDATE tasks SET state=?, finished=?, worker=NULL, lease=NULL, lease_until=NULL
        WHERE task_id=?""",
        (state, None if state == "queued" else now, key),
    )


def _block_descendants(db: sqlite3.Connection, now: float):
    blocked = db.execute(
        """WITH RECURSIVE blocked(id) AS (
            SELECT d.task_id FROM task_dependencies d
            JOIN tasks t ON t.task_id=d.task_id
            JOIN tasks p ON p.task_id=d.prerequisite
            WHERE t.state='queued' AND p.state IN ('failed','cancelled')
            UNION
            SELECT d.task_id FROM task_dependencies d JOIN blocked b ON d.prerequisite=b.id
        ) SELECT id FROM blocked"""
    ).fetchall()
    for (key,) in blocked:
        _stop(db, key, now, "failed")
        _event(db, key, now, None, "dependency_failed")


def _recover(db: sqlite3.Connection, now: float):
    expired = db.execute(
        """SELECT * FROM tasks WHERE state IN ('queued','running')
        AND (deadline<=? OR lease_until<=?)""",
        (now, now),
    ).fetchall()
    for row in expired:
        deadline = row["deadline"] <= now
        exhausted = row["attempts"] >= row["max_attempts"]
        _stop(db, row["task_id"], now, "failed" if deadline or exhausted else "queued")
        _event(db, row["task_id"], now, None, "timeout" if deadline else "lease_expired")
    if expired:
        _block_descendants(db, now)
    db.execute(
        """DELETE FROM tasks WHERE finished<=? AND NOT EXISTS (
            SELECT 1 FROM task_dependencies d JOIN tasks t ON t.task_id=d.task_id
            WHERE d.prerequisite=tasks.task_id AND t.finished IS NULL)""",
        (now - RETENTION,),
    )


def _create(db: sqlite3.Connection, req: TaskRequest, actor: str, now: float) -> str:
    total, active, mine = db.execute(
        """SELECT count(*), count(CASE WHEN finished IS NULL THEN 1 END),
        count(CASE WHEN finished IS NULL AND creator=? THEN 1 END) FROM tasks""",
        (actor,),
    ).fetchone()
    if total >= MAX_RETAINED or active >= MAX_ACTIVE or mine >= MAX_PER_CREATOR:
        raise ValueError("Task capacity reached for workspace or creator")
    for dep in req.dependencies:
        if not db.execute(
            "SELECT 1 FROM tasks WHERE task_id=? AND state IN ('queued','running','complete')",
            (dep,),
        ).fetchone():
            raise ValueError("Unknown or unsuccessful dependency")
    key = uuid4().hex
    db.execute(
        """INSERT INTO tasks(task_id,title,creator,created,deadline,priority,state,max_attempts)
        VALUES(?,?,?,?,?,?,'queued',?)""",
        (key, req.title, actor, now, now + req.timeout_seconds, req.priority, req.max_attempts),
    )
    db.executemany(
        "INSERT INTO task_dependencies VALUES(?,?)", [(key, dep) for dep in req.dependencies]
    )
    return key


def _claim(db: sqlite3.Connection, actor: str, now: float) -> str | None:
    running, mine = db.execute(
        "SELECT count(*),coalesce(sum(worker=?),0) FROM tasks WHERE state='running'", (actor,)
    ).fetchone()
    if running >= MAX_RUNNING or mine >= MAX_PER_WORKER:
        raise ValueError("Concurrent task capacity reached for workspace or worker")
    row = db.execute(
        """SELECT task_id FROM tasks t WHERE state='queued' AND NOT EXISTS (
            SELECT 1 FROM task_dependencies d LEFT JOIN tasks p ON p.task_id=d.prerequisite
            WHERE d.task_id=t.task_id AND p.state IS NOT 'complete')
        ORDER BY created - priority * 60, t.rowid LIMIT 1"""
    ).fetchone()
    if row is None:
        return None
    db.execute(
        """UPDATE tasks SET state='running', worker=?, lease=?, attempts=attempts+1,
        lease_until=min(deadline, ?) WHERE task_id=?""",
        (actor, uuid4().hex, now + LEASE_SECONDS, row[0]),
    )
    return row[0]


def _update(db: sqlite3.Connection, req: TaskRequest, actor: str, now: float, row: sqlite3.Row):
    key = row["task_id"]
    if req.action == "cancel":
        if row["creator"] != actor or row["finished"] is not None:
            raise ValueError("Only the creator can cancel active tasks")
        _stop(db, key, now, "cancelled")
        _block_descendants(db, now)
        return
    if row["state"] != "running" or row["worker"] != actor or row["lease"] != req.lease:
        raise ValueError("Missing or stale worker lease")
    if req.action == "heartbeat":
        db.execute(
            "UPDATE tasks SET lease_until=min(deadline,?) WHERE task_id=?",
            (now + LEASE_SECONDS, key),
        )
        return
    if req.set_id:
        if not db.execute(
            "SELECT 1 FROM result_sets WHERE id=? AND expires>?", (req.set_id, now)
        ).fetchone():
            raise ValueError("Result set unavailable or expired")
        db.execute("UPDATE tasks SET set_id=? WHERE task_id=?", (req.set_id, key))
    if req.action == "checkpoint":
        count = db.execute(
            "SELECT count(*) FROM task_events WHERE task_id=? AND event='checkpoint'", (key,)
        ).fetchone()[0]
        if count >= MAX_CHECKPOINTS:
            raise ValueError("Checkpoint limit reached")
        db.execute("UPDATE tasks SET checkpoint=? WHERE task_id=?", (req.checkpoint, key))
    elif req.action == "fail":
        _stop(db, key, now, "failed")
        _block_descendants(db, now)
    else:
        _stop(db, key, now, "complete")


def _public(db: sqlite3.Connection, row: sqlite3.Row, claimed: bool = False) -> dict:
    task = dict(row)
    if not claimed:
        del task["lease"]
    task["dependencies"] = [
        r[0]
        for r in db.execute(
            "SELECT prerequisite FROM task_dependencies WHERE task_id=? ORDER BY rowid",
            (row["task_id"],),
        )
    ]
    return task


def coordinate(store: Store, request: TaskRequest, actor: str) -> dict:
    """Apply one action atomically. The transport supplies the authenticated identity."""
    if not isinstance(actor, str) or not actor.strip() or len(actor) > 128:
        raise ValueError("A configured actor is required")
    with closing(store.connect()) as db, db:
        db.execute("BEGIN IMMEDIATE")
        now = time()
        _recover(db, now)
        action = request.action
        page = (request.limit, request.offset)
        if action == "list":
            rows = db.execute(
                "SELECT * FROM tasks ORDER BY rowid DESC LIMIT ? OFFSET ?", page
            ).fetchall()
            return {"items": [_public(db, row) for row in rows]}
        if action == "create":
            key = _create(db, request, actor, now)
        elif action == "claim":
            key = _claim(db, actor, now)
            if key is None:
                return {"state": "idle"}
        else:
            key = request.task_id
            row = db.execute("SELECT * FROM tasks WHERE task_id=?", (key,)).fetchone()
            if row is None:
                raise ValueError("Unknown task")
            if action == "status":
                return _public(db, row)
            if action == "history":
                events = db.execute(
                    """SELECT at, actor, event FROM task_events WHERE task_id=?
                    ORDER BY id LIMIT ? OFFSET ?""",
                    (key, *page),
                )
                return {"items": [dict(item) for item in events]}
            _update(db, request, actor, now, row)
        if action != "heartbeat":
            _event(db, key, now, actor, action)
        row = db.execute("SELECT * FROM tasks WHERE task_id=?", (key,)).fetchone()
        return _public(db, row, action == "claim")
