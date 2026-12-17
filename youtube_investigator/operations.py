"""Workspace diagnostics. Never store tool arguments, results, errors or credentials."""

import sqlite3
import time
from collections.abc import Callable
from contextlib import closing
from contextvars import ContextVar
from typing import Literal

from pydantic import BaseModel, ConfigDict

from .storage import Store

SCHEMA = (
    """CREATE TABLE audit_log(
        seq INTEGER PRIMARY KEY AUTOINCREMENT, created TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
        actor TEXT NOT NULL, operation TEXT NOT NULL, outcome TEXT NOT NULL,
        elapsed_ms REAL, response_bytes INTEGER, saved_bytes INTEGER)""",
    "CREATE INDEX actor_window ON audit_log(actor,created)",
    "CREATE INDEX audit_time ON audit_log(created)",
    "CREATE TABLE counters(name TEXT PRIMARY KEY, value INTEGER NOT NULL)",
    """CREATE TRIGGER shared_job_count AFTER INSERT ON job_subscribers
       WHEN (SELECT count(*) FROM job_subscribers WHERE work_id=new.work_id AND cancelled=0)>1
       BEGIN INSERT INTO counters VALUES('jobs_shared',1)
       ON CONFLICT(name) DO UPDATE SET value=value+1; END""",
)

savings: ContextVar[int | None] = ContextVar("savings", default=None)

_COUNTERS = (
    "jobs_shared",
    "cache_hits",
    "search_cache_hits",
    "joined_requests",
    "discovery_responses",
    "discovered_videos",
    "indexed_videos",
    "unindexed_videos",
    "untranslated_videos",
    "budget_limited_responses",
    "failed_imports",
    "unexamined_videos",
    "incomplete_responses",
)


def count(db: sqlite3.Connection, name: str, amount: int = 1):
    db.execute(
        "INSERT INTO counters VALUES(?,?) ON CONFLICT(name) DO UPDATE SET value=value+excluded.value",
        (name, amount),
    )


def _coverage(result: dict) -> dict[str, int]:
    """Count observations, including repeated snapshots on resume, without persisting IDs."""
    if "discovered" not in result:
        return {}
    coverage = result.get("coverage", {})
    return {
        "discovery_responses": 1,
        "discovered_videos": result["discovered"],
        "indexed_videos": coverage.get("indexed", 0),
        "unindexed_videos": len(coverage.get("unindexed", ())),
        "untranslated_videos": len(coverage.get("untranslated", ())),
        "budget_limited_responses": int(result.get("budget_limited", False)),
        "failed_imports": len(coverage.get("failed", ())),
        "unexamined_videos": coverage.get("not_examined", 0),
        "incomplete_responses": int(result.get("incomplete", False)),
    }


def refused(store: Store) -> None:
    """Record a call to a tool the caller may not use, within the same request window.

    The requested name is never stored.
    """
    actor = store.settings.agent_name
    limit = store.settings.actor_requests_per_minute
    with closing(store.connect()) as db, db:
        db.execute("BEGIN IMMEDIATE")
        if (
            limit
            and db.execute(
                "SELECT count(*) FROM audit_log WHERE actor=? AND created>datetime('now','-60 seconds')",
                (actor,),
            ).fetchone()[0]
            >= limit
        ):
            return
        db.execute(
            "INSERT INTO audit_log(actor,operation,outcome,elapsed_ms) VALUES(?,'refused','error',0)",
            (actor,),
        )


def measured(store: Store, operation: str, call: Callable):
    actor = store.settings.agent_name
    limit = store.settings.actor_requests_per_minute
    with closing(store.connect()) as db, db:
        db.execute("BEGIN IMMEDIATE")
        if (
            limit
            and db.execute(
                "SELECT count(*) FROM audit_log WHERE actor=? AND created>datetime('now','-60 seconds')",
                (actor,),
            ).fetchone()[0]
            >= limit
        ):
            raise ValueError("Actor request limit reached; retry after 60 seconds")
        seq = db.execute(
            "INSERT INTO audit_log(actor,operation,outcome) VALUES(?,?,'started')",
            (actor, operation),
        ).lastrowid
    started = time.perf_counter()
    token = savings.set(0)
    outcome = "error"
    measured_bytes = None
    observations = {}
    try:
        result = call()
        if isinstance(result, dict):
            from .results import size

            measured_bytes = size(result)
            if operation == "investigate":
                observations = _coverage(result)
        outcome = "ok"
        return result
    finally:
        elapsed = (time.perf_counter() - started) * 1000
        saved = savings.get()
        savings.reset(token)
        try:
            with closing(store.connect()) as db, db:
                updated = db.execute(
                    "UPDATE audit_log SET outcome=?, elapsed_ms=?,response_bytes=?,saved_bytes=? WHERE seq=?",
                    (outcome, elapsed, measured_bytes, saved, seq),
                )
                if updated.rowcount:
                    for name, amount in observations.items():
                        if amount:
                            count(db, name, amount)
        except sqlite3.Error:
            pass


class DiagnosticsRequest(BaseModel):
    model_config = ConfigDict(extra="forbid")
    format: Literal["json", "prometheus"] = "json"


def diagnostics(store: Store, request: DiagnosticsRequest) -> dict:
    with closing(store.connect()) as db:
        db.execute("BEGIN")
        values = dict.fromkeys(_COUNTERS, 0)
        for name, value in db.execute("SELECT name,value FROM counters"):
            if name in values:
                values[name] = int(value)
        values["storage_bytes"] = (
            db.execute("PRAGMA page_size").fetchone()[0]
            * db.execute("PRAGMA page_count").fetchone()[0]
        )
        for table in (
            "sources",
            "passages",
            "findings",
            "provider_cache",
            "result_sets",
            "monitors",
        ):
            values[table] = db.execute(f"SELECT count(*) FROM {table}").fetchone()[0]
        for table in ("media_jobs", "tasks"):
            for state in ("queued", "running", "failed"):
                values[f"{table}_{state}"] = db.execute(
                    f"SELECT count(*) FROM {table} WHERE state=?", (state,)
                ).fetchone()[0]
        values["worker_capacity"] = store.settings.worker_concurrency
        values["worker_slots_used"] = db.execute(
            """SELECT count(*) FROM media_jobs WHERE state='running'
            AND lease_until>? AND deadline>?""",
            (now := time.time(), now),
        ).fetchone()[0]
        values["worker_utilization_ratio"] = values["worker_slots_used"] / values["worker_capacity"]
        values["media_jobs_completed"] = db.execute(
            "SELECT count(*) FROM media_jobs WHERE state='completed'"
        ).fetchone()[0]
        values["calls_last_minute"] = db.execute(
            "SELECT count(*) FROM audit_log WHERE created>datetime('now','-60 seconds')"
        ).fetchone()[0]
        values["calls_per_second"] = values["calls_last_minute"] / 60
        for provider in ("youtube", "fixture"):
            values[f"{provider}_search_spent"] = values[f"{provider}_search_budget"] = 0
        for provider, spent, budget in db.execute(
            "SELECT provider,spent,budget FROM discovery_quota"
        ):
            if provider in ("youtube", "fixture"):
                values[f"{provider}_search_spent"] = spent
                values[f"{provider}_search_budget"] = budget
        values["youtube_search_reservations"] = values["youtube_search_spent"]
        calls = [
            dict(row)
            for row in db.execute("""SELECT operation,count(*) attempts,
            sum(outcome='error') failures, count(elapsed_ms) completed,
            coalesce(sum(elapsed_ms),0) elapsed_ms, coalesce(round(avg(elapsed_ms),3),0) mean_ms,
            coalesce(round(max(elapsed_ms),3),0) max_ms,coalesce(sum(response_bytes),0) dict_bytes,
            coalesce(sum(saved_bytes),0) saved_bytes
            FROM audit_log GROUP BY operation ORDER BY operation""")
        ]
        for key in ("attempts", "completed", "failures", "dict_bytes", "saved_bytes"):
            values[key] = sum(row[key] for row in calls)
        elapsed = sum(row["elapsed_ms"] for row in calls)
        values["latency_mean_ms"] = round(elapsed / max(1, values["completed"]), 3)
        values["latency_max_ms"] = max((row["max_ms"] for row in calls), default=0)
        values["estimated_response_tokens"] = values["dict_bytes"] // 4
        values["estimated_tokens_saved"] = values["saved_bytes"] // 4
    if request.format == "prometheus":
        return {
            "content": "".join(
                f"youtube_investigator_{key} {value}\n" for key, value in sorted(values.items())
            )
        }
    return {
        "metrics": values,
        "operations": calls,
        "measurement": (
            "Retained audited calls. Rate uses starts over 60 seconds. Latency includes completed "
            "successes and errors. Dictionary response bytes and net savings vs full items use "
            "compact UTF-8 JSON, estimated at four bytes per token. Discovery counts accumulate "
            "audited investigate responses including resumes. Gaps count reported coverage only. "
            "YouTube reservations use the last stored Pacific day. Local usage counts retained "
            "completed media jobs and live worker slots, without pricing or CPU-time estimates."
        ),
    }
