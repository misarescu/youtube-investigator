"""Operator-only checks and bounded retention for a local workspace."""

import sqlite3
import tempfile
from contextlib import closing
from pathlib import Path
from time import time
from typing import Self

from pydantic import BaseModel, ConfigDict, model_validator

from . import coordination
from .evidence import Limit
from .ingestion import Investigator
from .investigations import RETENTION_SECONDS


class MaintenanceRequest(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True, hide_input_in_errors=True, frozen=True)
    dry_run: bool = True
    confirm: bool = False
    limit: Limit = 100

    @model_validator(mode="after")
    def check_confirmation(self) -> Self:
        if not self.dry_run and not self.confirm:
            raise ValueError("Cleanup requires dry_run=false and confirm=true")
        return self


def _verify_backup(app: Investigator) -> dict:
    root = Path(tempfile.gettempdir()).resolve()
    for path in (app.settings.import_root, app.settings.audio_archive_root):
        if path and root.is_relative_to(path.resolve()):
            raise ValueError("Choose a private TMPDIR outside import and archive roots")
    try:
        with tempfile.TemporaryDirectory(dir=root) as folder:
            target = Path(folder) / "snapshot.sqlite3"
            with closing(app.store.connect()) as live, closing(sqlite3.connect(target)) as copy:
                live.backup(copy)
            with closing(sqlite3.connect(target)) as db:
                if db.execute("PRAGMA integrity_check").fetchall() != [("ok",)]:
                    raise ValueError("SQLite integrity check failed")
                if db.execute("PRAGMA foreign_key_check").fetchone():
                    raise ValueError("Foreign key check failed")
                for label, query in (
                    (
                        "source",
                        """SELECT 1 FROM sources s WHERE NOT EXISTS
                        (SELECT 1 FROM passages p WHERE p.source_id=s.id)""",
                    ),
                    (
                        "finding",
                        """SELECT 1 FROM findings f WHERE NOT EXISTS
                        (SELECT 1 FROM finding_refs r WHERE r.finding=f.id)""",
                    ),
                    (
                        "citation",
                        """SELECT 1 FROM finding_refs r WHERE NOT EXISTS
                        (SELECT 1 FROM passages p WHERE p.source_id=r.source_id
                        AND p.ordinal=r.ordinal)""",
                    ),
                    (
                        "job",
                        """SELECT 1 FROM media_jobs j WHERE NOT EXISTS
                        (SELECT 1 FROM job_subscribers s WHERE s.work_id=j.id)""",
                    ),
                ):
                    if db.execute(query).fetchone():
                        raise ValueError(f"Orphan {label} detected")
                try:
                    db.execute(
                        "INSERT INTO transcript_fts(transcript_fts,rank) VALUES('integrity-check',1)"
                    )
                except sqlite3.DatabaseError:
                    raise ValueError("FTS integrity check failed") from None
                return {
                    "schema": db.execute("PRAGMA user_version").fetchone()[0],
                    "sqlite": "ok",
                    "foreign_keys": "ok",
                    "orphans": "ok",
                    "fts": "ok",
                }
    except (OSError, sqlite3.Error):
        raise ValueError("SQLite backup verification failed") from None


def _batch(db: sqlite3.Connection, request: MaintenanceRequest) -> dict[str, int]:
    now = time()
    counts = {}

    def select(table: str, where: str, *args: float) -> list[tuple[int]]:
        rows = db.execute(
            f"SELECT rowid FROM {table} WHERE {where} ORDER BY rowid LIMIT ?",
            (*args, request.limit),
        )
        return [(row[0],) for row in rows]

    def remove(table: str, where: str, *args: float) -> None:
        keys = select(table, where, *args)
        counts[table] = len(keys)
        if keys and not request.dry_run:
            db.executemany(f"DELETE FROM {table} WHERE rowid=?", keys)

    for table in ("result_sets", "provider_cache", "provider_flights"):
        remove(table, "expires<=?", now)
    remove("monitors", "expires<=? AND until<=?", now, now)
    cutoff = now - RETENTION_SECONDS
    remove(
        "investigations",
        """created<=? AND coalesce(lease_until,0)<=?
           AND NOT EXISTS (SELECT 1 FROM runs WHERE id=investigations.id AND until>?)""",
        cutoff,
        now,
        now,
    )
    old = "created < datetime(?, 'unixepoch')"
    prefix = []
    for seq, stale in db.execute(
        f"SELECT seq,{old} FROM changes ORDER BY seq LIMIT ?", (cutoff, request.limit)
    ):
        if not stale:
            break
        prefix.append(seq)
    counts["changes"] = len(prefix)
    if prefix and not request.dry_run:
        db.execute("DELETE FROM changes WHERE seq<=?", (prefix[-1],))
        db.execute("UPDATE feed_state SET floor=max(floor,?)", (prefix[-1],))
    if db.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='audit_log'").fetchone():
        remove("audit_log", old, cutoff)

    for table, where, args, update in (
        (
            "investigations",
            "lease IS NOT NULL AND lease_until<=? AND created>?",
            (now, cutoff),
            "lease=NULL,lease_until=NULL",
        ),
        (
            "runs",
            """lease IS NOT NULL AND until<=? AND EXISTS
         (SELECT 1 FROM investigations i WHERE i.id=runs.id AND i.created>?)""",
            (now, cutoff),
            "lease=NULL,until=0",
        ),
        (
            "monitors",
            "lease IS NOT NULL AND until<=? AND expires>?",
            (now, now),
            "lease=NULL,until=0",
        ),
        (
            "media_jobs",
            "state='running' AND (lease_until<=? OR deadline<=?)",
            (now, now),
            """state='failed',lease=NULL,error=CASE WHEN deadline<=? THEN 'Runtime limit exceeded'
            ELSE 'Worker interrupted' END""",
        ),
    ):
        keys = select(table, where, *args)
        counts[table + "_leases"] = len(keys)
        if request.dry_run:
            continue
        if table == "monitors":
            db.executemany(
                """UPDATE monitor_history SET state='interrupted' WHERE (monitor,run)=
                (SELECT id,runs FROM monitors WHERE rowid=?)""",
                keys,
            )
        params = [(now, key) for (key,) in keys] if table == "media_jobs" else keys
        db.executemany(f"UPDATE {table} SET {update} WHERE rowid=?", params)

    tasks = db.execute(
        """SELECT task_id,deadline,attempts,max_attempts FROM tasks
           WHERE state IN ('queued','running') AND (deadline<=? OR lease_until<=?)
           ORDER BY rowid LIMIT ?""",
        (now, now, request.limit),
    ).fetchall()
    counts["task_leases"] = len(tasks)
    if tasks and not request.dry_run:
        for key, deadline, attempts, maximum in tasks:
            failed = deadline <= now or attempts >= maximum
            coordination._stop(db, key, now, "failed" if failed else "queued")
            coordination._event(
                db, key, now, None, "timeout" if deadline <= now else "lease_expired"
            )
        coordination._block_descendants(db, now)
    return counts


def maintenance(app: Investigator, request: MaintenanceRequest) -> dict:
    checks = _verify_backup(app)
    with closing(app.store.connect()) as db, db:
        db.execute("BEGIN" if request.dry_run else "BEGIN IMMEDIATE")
        counts = _batch(db, request)
    expired = app.sources.expire(dry_run=request.dry_run, limit=request.limit)
    counts["sources"] = len(expired.source_ids)
    return {"dry_run": request.dry_run, "limit": request.limit, "backup": checks, "counts": counts}
