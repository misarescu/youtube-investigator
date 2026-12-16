"""Explicit, single-tick monitoring. No background threads or outbound notifications."""

import json
import sqlite3
from contextlib import closing
from datetime import timedelta
from time import time
from typing import Literal
from uuid import uuid4

from pydantic import BaseModel, ConfigDict, Field, model_validator

from . import findings, sources
from .evidence import video_id
from .ingestion import Investigator
from .investigations import RETENTION_SECONDS, _pacific
from .providers import ChannelRef, Discovery, ProviderError
from .results import SetId
from .search import keywords

SCHEMA: tuple[str, ...] = (
    """CREATE TABLE monitors(
        id TEXT PRIMARY KEY, actor TEXT NOT NULL, provider TEXT NOT NULL, plan TEXT NOT NULL,
        due REAL NOT NULL, expires REAL NOT NULL, stopped TEXT, runs INTEGER NOT NULL DEFAULT 0,
        day TEXT, spent INTEGER NOT NULL DEFAULT 0, lease TEXT, until REAL NOT NULL DEFAULT 0,
        checkpoint TEXT NOT NULL DEFAULT '{}')""",
    "CREATE INDEX due_monitors ON monitors(actor,provider,stopped,due)",
    "CREATE INDEX monitor_expiry ON monitors(expires)",
    """CREATE TABLE monitor_history(
        monitor TEXT REFERENCES monitors(id) ON DELETE CASCADE, run INTEGER NOT NULL,
        started REAL NOT NULL, state TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '{}',
        PRIMARY KEY(monitor,run))""",
)


class MonitorRequest(BaseModel):
    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True, str_strip_whitespace=True)
    action: Literal["create", "status", "tick", "stop"]
    monitor_id: SetId | None = None
    run: int | None = Field(None, ge=1, le=1000)
    query: str | None = Field(None, min_length=1, max_length=1024)
    channel_id: ChannelRef | None = None
    topic: findings.Label | None = None
    entity: findings.Label | None = None
    claim_id: SetId | None = None
    interval_seconds: int = Field(3600, ge=60, le=604800)
    daily_budget: int = Field(10, ge=1, le=1000)
    max_runs: int = Field(24, ge=1, le=1000)

    @model_validator(mode="after")
    def check(self):
        if self.action == "create":
            scopes = (self.query, self.topic or self.channel_id, self.entity, self.claim_id)
            if self.monitor_id or self.run or sum(map(bool, scopes)) != 1:
                raise ValueError("Create with one query, topic/channel, entity or claim_id")
            if self.query:
                keywords(self.query)
        else:
            allowed = {"action", "monitor_id"}
            if self.action == "status":
                allowed.add("run")
            if self.model_fields_set - allowed:
                raise ValueError("Cannot change a saved monitor")
            if self.action != "tick" and not self.monitor_id:
                raise ValueError("Supply monitor_id")
        return self


def _ledger(db: sqlite3.Connection, plan: MonitorRequest) -> tuple[dict, bool]:
    stamp = sources.now().isoformat(timespec="microseconds")
    if plan.claim_id:
        scope = (
            """f.id IN (SELECT b.finding FROM finding_refs a JOIN finding_refs b
                   USING(source_id,ordinal) JOIN findings f ON f.id=a.finding
                   WHERE a.finding=? AND f.kind='claim' AND """
            + findings.ACTIVE
            + ")"
        )
        params = (plan.claim_id, stamp)
    else:
        scope = "(f.subject=? OR f.object=?)"
        params = (plan.entity, plan.entity)
    rows = db.execute(
        """SELECT f.kind,f.id,r.source_id,r.ordinal,s.video FROM findings f
           JOIN finding_refs r ON f.id=r.finding JOIN sources s ON r.source_id=s.id
           WHERE """
        + scope
        + " AND "
        + findings.ACTIVE
        + " ORDER BY f.created DESC,f.id,r.source_id,r.ordinal LIMIT 101",
        (*params, stamp),
    ).fetchall()
    snapshot = {}
    for kind, key, source, ordinal, video in rows[:100]:
        snapshot.setdefault(kind, set()).add(key)
        snapshot.setdefault("citations", set()).add(f"{source}:{ordinal}")
        snapshot.setdefault("videos", set()).add(video)
    return snapshot, len(rows) > 100


def _observe(app: Investigator, plan: MonitorRequest) -> tuple[dict, bool]:
    if plan.entity or plan.claim_id:
        with closing(app.store.connect()) as db:
            return _ledger(db, plan)
    if plan.query:
        rows = app.store.search_window(
            plan.query, video=None, channel=None, language=None, source_id=None
        )
        return {
            "citations": {item["evidence_id"] for item in rows[:100]},
            "videos": {item["video_id"] for item in rows[:100]},
        }, len(rows) > 100
    resolved_channel = app.provider.resolve_channel(plan.channel_id) if plan.channel_id else None
    page = app.provider.search(Discovery(query=plan.topic, channel_id=resolved_channel, limit=50))
    return {"videos": {video_id(v.video_id) for v in page.videos}}, bool(page.next_page_token)


def _delta(new: dict, old: dict) -> dict:
    return {k: sorted(diff) for k, ids in new.items() if (diff := set(ids) - set(old.get(k, [])))}


def _status(db: sqlite3.Connection, key: str, run: int | None = None) -> dict:
    row = db.execute("SELECT * FROM monitors WHERE id=?", (key,)).fetchone()
    plan = MonitorRequest.model_validate_json(row["plan"])
    result = {
        "monitor_id": key,
        "provider": row["provider"],
        "state": "stopped" if row["stopped"] else "running" if row["lease"] else "scheduled",
        "stop_reason": row["stopped"],
        "next_due": None if row["stopped"] else row["due"],
        "expires": row["expires"],
        "runs": row["runs"],
        "max_runs": plan.max_runs,
        "interval_seconds": plan.interval_seconds,
        "day": row["day"],
        "spent": row["spent"],
        "daily_budget": plan.daily_budget,
        "verification_status": "unverified",
    }
    if run or row["runs"]:
        entry = db.execute(
            "SELECT * FROM monitor_history WHERE monitor=? AND run=?", (key, run or row["runs"])
        ).fetchone()
        if not entry:
            raise ValueError("Monitor run unavailable")
        result["observation"] = {
            "run": entry["run"],
            "started": entry["started"],
            "state": entry["state"],
            **json.loads(entry["detail"]),
        }
    return result


def monitor(app: Investigator, request: MonitorRequest) -> dict:
    owner = (app.settings.agent_name, app.settings.youtube_provider)
    key = request.monitor_id
    if request.action == "create" and request.channel_id and request.channel_id.startswith("@"):
        resolved = app.provider.resolve_channel(request.channel_id)
        request = request.model_copy(update={"channel_id": resolved})
    with closing(app.store.connect()) as db, db:
        db.execute("BEGIN IMMEDIATE")
        now = time()
        db.execute("DELETE FROM monitors WHERE expires<=?", (now,))
        if request.action == "create":
            if (
                request.claim_id
                and not db.execute(
                    "SELECT 1 FROM findings f WHERE f.id=? AND f.kind='claim' AND "
                    + findings.ACTIVE,
                    (request.claim_id, sources.now().isoformat(timespec="microseconds")),
                ).fetchone()
            ):
                raise ValueError("Claim unavailable")
            if db.execute("SELECT count(*) FROM monitors").fetchone()[0] >= 1000:
                raise ValueError("Monitor capacity reached")
            key = uuid4().hex
            db.execute(
                "INSERT INTO monitors(id,actor,provider,plan,due,expires) VALUES(?,?,?,?,?,?)",
                (key, *owner, request.model_dump_json(), now, now + RETENTION_SECONDS),
            )
            return _status(db, key)
        if not key:
            due = db.execute(
                """SELECT id FROM monitors WHERE actor=? AND provider=? AND stopped IS NULL
                   AND ((lease IS NULL AND due<=?) OR (lease IS NOT NULL AND until<=?))
                   ORDER BY due,id LIMIT 1""",
                (*owner, now, now),
            ).fetchone()
            if not due:
                return {"state": "idle"}
            key = due["id"]
        row = db.execute(
            "SELECT * FROM monitors WHERE id=? AND actor=? AND provider=?", (key, *owner)
        ).fetchone()
        if not row:
            raise ValueError("Monitor unavailable or expired")
        plan = MonitorRequest.model_validate_json(row["plan"])
        stop = request.action == "stop"
        if row["lease"] and (stop or row["until"] <= now):
            db.execute(
                "UPDATE monitor_history SET state=? WHERE monitor=? AND run=?",
                ("cancelled" if stop else "interrupted", key, row["runs"]),
            )
            db.execute("UPDATE monitors SET lease=NULL,until=0 WHERE id=?", (key,))
        elif row["lease"]:
            return _status(db, key, request.run)
        if stop or row["runs"] >= plan.max_runs:
            db.execute(
                "UPDATE monitors SET stopped=coalesce(stopped,?) WHERE id=?",
                ("manual" if stop else "max_runs", key),
            )
        if (
            stop
            or row["stopped"]
            or row["runs"] >= plan.max_runs
            or request.action == "status"
            or row["due"] > now
        ):
            return _status(db, key, request.run)

        local = _pacific(int(now))
        day = local.date().isoformat()
        midnight = (local + timedelta(days=1)).replace(hour=0, minute=0, second=0).timestamp()
        spent = (row["spent"] if row["day"] == day else 0) + 1
        due = max(now + plan.interval_seconds, midnight if spent >= plan.daily_budget else 0)
        lease = uuid4().hex
        run = row["runs"] + 1
        db.execute(
            "UPDATE monitors SET lease=?,until=?,day=?,spent=?,runs=?,due=? WHERE id=?",
            (lease, now + 120, day, spent, run, due, key),
        )
        db.execute(
            "INSERT INTO monitor_history(monitor,run,started,state) VALUES(?,?,?,'running')",
            (key, run, now),
        )

    checkpoint = row["checkpoint"]
    retry = 0
    try:
        snapshot, partial = _observe(app, plan)
        saved = json.loads(checkpoint)
        previous = saved.get("complete", {})
        seen = {key: set(ids) for key, ids in previous.items()}
        for key_name, ids in saved.get("partial", {}).items():
            seen.setdefault(key_name, set()).update(ids)
        state = "partial" if partial else "complete"
        detail = {"added": _delta(snapshot, seen), "removed": {}}
        if not partial:
            detail["removed"] = _delta(seen, snapshot)
            saved.clear()
        saved[state] = {k: sorted(ids) for k, ids in snapshot.items()}
        checkpoint = json.dumps(saved)
    except ProviderError as error:
        retry = error.retry_after or 0
        state = "failed"
        detail = {
            "error": "quota_or_rate_limit" if error.status == 429 else "provider_error",
            "retry_after": retry,
        }
    except ValueError:
        state = "failed"
        detail = {"error": "invalid_observation"}

    with closing(app.store.connect()) as db, db:
        db.execute("BEGIN IMMEDIATE")
        finished = time()
        if not db.execute(
            """UPDATE monitors SET lease=NULL,until=0,checkpoint=?,due=max(due,?),stopped=?
               WHERE id=? AND lease=? AND until>? AND expires>?""",
            (
                checkpoint,
                finished + retry,
                "max_runs" if run >= plan.max_runs else None,
                key,
                lease,
                finished,
                finished,
            ),
        ).rowcount:
            raise ValueError("Monitor stopped or lease expired")
        db.execute(
            "UPDATE monitor_history SET state=?,detail=? WHERE monitor=? AND run=?",
            (state, json.dumps(detail), key, run),
        )
        return _status(db, key)
