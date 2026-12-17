import hashlib
import itertools
import json
import logging
import math
import os
import sqlite3
from collections.abc import Callable
from contextlib import AbstractContextManager, closing, suppress
from pathlib import Path
from typing import Any

from pydantic import TypeAdapter

from . import sources
from .config import Settings
from .evidence import (
    ID,
    Chapters,
    Provenance,
    Receipt,
    Segment,
    SourceId,
    video_id,
)
from .readers import readers
from .search import Alternatives, Match, WordMode, search_clause

log = logging.getLogger(__name__)
SOURCE_ID = TypeAdapter(SourceId)
EVIDENCE_ID_ERROR = "Invalid evidence_id: expected source_id:ordinal (64 hex characters, a colon, then the passage number)"


_SELECT = (
    """SELECT p.ordinal,p.start,p.end,p.text,p.speaker,p.confidence,p.source_id,
    coalesce(p.language,s.language) language,s.languages,s.video,s.origin,s.added,s.channel,
    s.title,s.published_at,s.extraction_method,s.track_id,s.model,s.model_revision,s.acquisition
    FROM passages p JOIN sources s ON s.id=p.source_id AND """
    + sources.ACTIVE
    + " "
)
_SOURCE_COLUMNS = {
    "channel": "TEXT",
    "published_at": "TEXT",
    "language": "TEXT",
    "extraction_method": "TEXT NOT NULL DEFAULT 'import'",
    "track_id": "TEXT",
    "model": "TEXT",
}


def migrate(db: sqlite3.Connection) -> None:
    db.execute("BEGIN IMMEDIATE")
    version = db.execute("PRAGMA user_version").fetchone()[0]
    tables = {
        row[0]
        for row in db.execute(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'"
        )
    }
    if version in range(1, 13):
        expected = {"sources", "passages", "transcript_fts"}
        if version >= 2:
            expected.update(
                {
                    "investigations",
                    "discovery_queries",
                    "discovery_matches",
                    "discovery_tokens",
                    "discovery_quota",
                }
            )
        if version >= 3:
            expected.update({"cache_epoch", "media_jobs"})
        if version >= 6:
            expected.update(
                {
                    "result_sets",
                    "provider_cache",
                    "provider_flights",
                    "provider_requests",
                    "job_subscribers",
                }
            )
        if version >= 7:
            expected.update({"tasks", "task_dependencies", "task_events", "runs"})
        if version >= 8:
            expected.update({"findings", "finding_refs", "reviews"})
        if version >= 9:
            expected.update({"monitors", "monitor_history", "changes", "feed_state"})
        if version >= 10:
            expected.update({"audit_log", "counters"})
        if not expected <= tables:
            raise RuntimeError("Not a YouTube Investigator database")
    elif version == 0:
        _create_index(db, tables)
    else:
        raise RuntimeError("Unsupported evidence database schema")
    if version < 2:
        _create_investigations(db)
    if version < 3:
        _create_lifecycle(db)
    if version < 4:
        db.execute("ALTER TABLE sources ADD COLUMN acquisition TEXT")
        db.execute("ALTER TABLE media_jobs ADD COLUMN input_kind TEXT NOT NULL DEFAULT 'local'")
        db.execute("PRAGMA user_version=4")
    if version < 5:
        db.execute("ALTER TABLE sources ADD COLUMN chapters TEXT NOT NULL DEFAULT '[]'")
        db.execute("PRAGMA user_version=5")
    if version < 6:
        from . import jobs, results
        from .providers import shared

        for statement in (*jobs.SCHEMA, *shared.SCHEMA, *results.SCHEMA):
            db.execute(statement)
        db.execute("PRAGMA user_version=6")
    if version < 7:
        from . import coordination, workflow

        for statement in (*coordination.SCHEMA, *workflow.SCHEMA):
            db.execute(statement)
        db.execute("PRAGMA user_version=7")
    if version < 8:
        from . import findings

        for statement in findings.SCHEMA:
            db.execute(statement)
        db.execute("PRAGMA user_version=8")
    if version < 9:
        from . import events, monitor

        for statement in (*monitor.SCHEMA, *events.SCHEMA):
            db.execute(statement)
        db.execute("PRAGMA user_version=9")
    if version < 10:
        from . import operations

        for statement in operations.SCHEMA:
            db.execute(statement)
        db.execute("PRAGMA user_version=10")
    if version < 11:
        db.execute("ALTER TABLE sources ADD COLUMN title TEXT")
        db.execute("ALTER TABLE sources ADD COLUMN enriched INTEGER NOT NULL DEFAULT 0")
        db.execute(
            """UPDATE sources SET enriched=1
            WHERE expires_at IS NOT NULL AND extraction_method<>'youtube_captions'"""
        )
        db.execute("PRAGMA user_version=11")
    if version < 12:
        db.execute("ALTER TABLE sources ADD COLUMN languages TEXT")
        db.execute("PRAGMA user_version=12")


def _create_lifecycle(db: sqlite3.Connection) -> None:
    for name in ("model_revision", "refreshed_at", "refresh_after", "expires_at"):
        db.execute(f"ALTER TABLE sources ADD COLUMN {name} TEXT")
    # Old enriched imports have no provider marker. Apply the conservative API deadline.
    db.execute("""UPDATE sources SET refreshed_at=added,
        refresh_after=coalesce(strftime('%Y-%m-%dT%H:%M:%f000+00:00',added,'+25 days'),''),
        expires_at=coalesce(strftime('%Y-%m-%dT%H:%M:%f000+00:00',added,'+30 days'),'')
        WHERE extraction_method='youtube_captions' OR
        (channel IS NOT NULL AND extraction_method<>'fixture')""")
    db.execute("CREATE INDEX sources_expiry ON sources(expires_at)")
    db.execute("CREATE TABLE cache_epoch(generation INTEGER NOT NULL)")
    db.execute("INSERT INTO cache_epoch VALUES(0)")
    db.execute("""CREATE TRIGGER unindex_passage AFTER DELETE ON passages BEGIN
        INSERT INTO transcript_fts(transcript_fts,rowid,text) VALUES ('delete',old.id,old.text); END""")
    db.execute("""CREATE TABLE media_jobs(
        id TEXT PRIMARY KEY, video TEXT NOT NULL, file TEXT, identity TEXT, origin TEXT,
        language TEXT, model_revision TEXT, state TEXT NOT NULL, error TEXT,
        created REAL NOT NULL, lease TEXT, lease_until REAL, deadline REAL,
        source_id TEXT REFERENCES sources(id) ON DELETE SET NULL)""")
    db.execute("CREATE INDEX job_queue ON media_jobs(state,created)")
    db.execute("PRAGMA user_version=3")


def _create_index(db: sqlite3.Connection, tables: set[str]) -> None:
    if tables:
        # Never repurpose an unrelated database or drop a similarly named application table.
        columns = [row[1] for row in db.execute("PRAGMA table_info(sources)")]
        segments = [row[1] for row in db.execute("PRAGMA table_info(segments)")]
        if (
            columns != ["id", "video", "origin", "added"]
            or segments != ["source_id", "video", "start", "end", "text"]
            or "segments_data" not in tables
        ):
            raise RuntimeError("Unrecognized database. Use an empty file or a v0.1 index")
    db.execute(
        "CREATE TABLE IF NOT EXISTS sources (id TEXT PRIMARY KEY, video TEXT, origin TEXT, added TEXT)"
    )
    for name, kind in _SOURCE_COLUMNS.items():
        db.execute(f"ALTER TABLE sources ADD COLUMN {name} {kind}")
    db.execute("""CREATE TABLE passages (
      id INTEGER PRIMARY KEY, source_id TEXT NOT NULL REFERENCES sources(id),
      ordinal INTEGER NOT NULL, start REAL NOT NULL, end REAL NOT NULL, text TEXT NOT NULL,
      speaker TEXT, confidence REAL, language TEXT, UNIQUE(source_id,ordinal))""")
    db.execute("CREATE INDEX passages_time ON passages(source_id,start)")
    db.execute("CREATE INDEX sources_video ON sources(video)")
    db.execute(
        "CREATE VIRTUAL TABLE transcript_fts USING fts5(text,content='passages',content_rowid='id', tokenize='unicode61')"
    )
    db.execute("""CREATE TRIGGER index_passage AFTER INSERT ON passages BEGIN
        INSERT INTO transcript_fts(rowid,text) VALUES (new.id,new.text); END""")
    if tables:
        # v0.1 kept the only copy of each passage inside the FTS table.
        db.execute("""INSERT INTO passages(source_id,ordinal,start,end,text)
            SELECT source_id,row_number() OVER (PARTITION BY source_id ORDER BY start,end,rowid),
            start,end,text FROM segments""")
        db.execute("DROP TABLE segments")
    db.execute("PRAGMA user_version=1")


def _create_investigations(db: sqlite3.Connection) -> None:
    db.execute("""CREATE TABLE investigations (
        id TEXT PRIMARY KEY, provider TEXT NOT NULL, created INTEGER NOT NULL,
        budget INTEGER NOT NULL, day TEXT NOT NULL, spent INTEGER NOT NULL DEFAULT 0,
        state TEXT NOT NULL DEFAULT 'ready', lease TEXT, lease_until INTEGER)""")
    db.execute("CREATE INDEX investigations_created ON investigations(created)")
    db.execute("""CREATE TABLE discovery_queries (
        investigation TEXT NOT NULL REFERENCES investigations(id) ON DELETE CASCADE,
        position INTEGER NOT NULL, filters TEXT NOT NULL, token TEXT,
        pages INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(investigation,position))""")
    db.execute("""CREATE TABLE discovery_tokens (
        investigation TEXT NOT NULL, position INTEGER NOT NULL, digest BLOB NOT NULL,
        PRIMARY KEY(investigation,position,digest),
        FOREIGN KEY(investigation,position) REFERENCES discovery_queries ON DELETE CASCADE)""")
    db.execute("""CREATE TABLE discovery_matches (
        investigation TEXT NOT NULL, video TEXT NOT NULL, position INTEGER NOT NULL,
        PRIMARY KEY(investigation,video,position),
        FOREIGN KEY(investigation,position) REFERENCES discovery_queries ON DELETE CASCADE)""")
    db.execute("""CREATE TABLE discovery_quota (
        provider TEXT PRIMARY KEY, day TEXT NOT NULL, budget INTEGER NOT NULL,
        spent INTEGER NOT NULL DEFAULT 0, retry_at INTEGER NOT NULL DEFAULT 0)""")
    db.execute("PRAGMA user_version=2")


def version_id(
    video: str, provenance: Provenance, rows: list[Segment], chapters: Chapters | None = None
) -> str:
    # Preserve the v0.1 digest for an unannotated, caller-supplied transcript.
    payload: list[Any] = [video, provenance.origin, [(s.start, s.end, s.text) for s in rows]]
    extras = provenance.model_dump(exclude_defaults=True, exclude={"origin"}, exclude_none=True)
    if extras or any(s.speaker is not None or s.language or s.confidence is not None for s in rows):
        payload.extend([extras, [(s.speaker, s.language, s.confidence) for s in rows]])
    if chapters:
        payload.append({"chapters": [(c.start, c.title) for c in chapters]})
    return hashlib.sha256(json.dumps(payload, ensure_ascii=False).encode()).hexdigest()


def _create_private(path: str | Path) -> None:
    """Create a missing database file readable by its owner alone.

    SQLite gives the journal and WAL files the same mode. An existing file keeps the mode it has.
    """
    # Any failure is reported by the connection that follows.
    with suppress(OSError):
        os.close(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600))


class Store:
    def __init__(self, path: str | Path | None = None, *, settings: Settings | None = None):
        self.settings = settings or Settings()
        self.path = path or self.settings.evidence_db
        with closing(self.connect()) as db, db:
            migrate(db)

    def read(self) -> AbstractContextManager[sqlite3.Connection]:
        """Borrow a pooled read connection bounded by `READ_TIMEOUT`."""
        return readers(self.path, size=self.settings.reader_pool_size).read(
            self.settings.read_timeout
        )

    def connect(self) -> sqlite3.Connection:
        _create_private(self.path)
        db = sqlite3.connect(self.path, timeout=15)
        db.row_factory = sqlite3.Row
        db.execute("PRAGMA foreign_keys=ON")
        db.execute("PRAGMA secure_delete=ON")
        db.execute("PRAGMA trusted_schema=OFF")
        return db

    def cache_epoch(self) -> int:
        with closing(self.connect()) as db:
            return db.execute("SELECT generation FROM cache_epoch").fetchone()[0]

    def ingest(self, video: str, segments: list[dict], origin: str) -> dict:
        return self.save(
            video, [Segment.model_validate(s) for s in segments], Provenance(origin=origin)
        ).model_dump(exclude_defaults=True)

    def save(
        self,
        video: str,
        rows: list[Segment],
        provenance: Provenance,
        *,
        chapters: Chapters | None = None,
        enriched: bool = False,
        no_expiry: bool = False,
        refreshing: str | None = None,
        on_save: Callable[[sqlite3.Connection, str], None] | None = None,
    ) -> Receipt:
        v = video_id(video)
        if no_expiry and provenance.extraction_method == "youtube_captions":
            raise ValueError("no_expiry applies only to local imports, not live YouTube captions")
        if not 1 <= len(rows) <= self.settings.max_segments:
            raise ValueError(f"Expected 1–{self.settings.max_segments} segments")
        adapter = TypeAdapter(Chapters)
        chapters = adapter.validate_python([] if chapters is None else chapters)
        chapter_json = adapter.dump_json(chapters)
        if (
            sum(len(s.model_dump_json().encode()) for s in rows)
            + (len(chapter_json) if chapters else 0)
            > self.settings.max_transcript_bytes
        ):
            raise ValueError("Transcript exceeds configured byte limit")
        # Stable sort by start time only so equal-start cues preserve input order.
        rows = sorted(rows, key=lambda s: s.start)
        sid = version_id(v, provenance, rows, chapters)
        languages_json = json.dumps(provenance.languages) if provenance.languages else None
        with closing(self.connect()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            stamp = sources.now()
            deadlines = sources.deadlines(provenance, stamp, enriched=enriched, no_expiry=no_expiry)
            if (
                refreshing
                and not db.execute(
                    "SELECT 1 FROM sources s WHERE s.id=? AND " + sources.ACTIVE,
                    (refreshing, stamp.isoformat(timespec="microseconds")),
                ).fetchone()
            ):
                raise ValueError("Source unavailable or expired during refresh")
            cur = db.execute(
                """INSERT INTO sources(id,video,origin,added,channel,published_at,language,
                extraction_method,track_id,model,model_revision,refreshed_at,refresh_after,expires_at,
                acquisition,chapters,title,enriched,languages) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
                ON CONFLICT(id) DO NOTHING""",
                (
                    sid,
                    v,
                    provenance.origin,
                    stamp.isoformat(),
                    *(getattr(provenance, k) for k in _SOURCE_COLUMNS),
                    provenance.model_revision,
                    *deadlines,
                    provenance.acquisition.model_dump_json() if provenance.acquisition else None,
                    chapter_json.decode(),
                    provenance.title,
                    int(enriched),
                    languages_json,
                ),
            )
            duplicate = cur.rowcount == 0
            if not duplicate:
                db.executemany(
                    """INSERT INTO passages(source_id,ordinal,start,end,text,speaker,confidence,language)
                    VALUES (?,?,?,?,?,?,?,?)""",
                    (
                        (sid, i, s.start, s.end, s.text, s.speaker, s.confidence, s.language)
                        for i, s in enumerate(rows, 1)
                    ),
                )
            else:
                db.execute(
                    "UPDATE sources SET refreshed_at=?,refresh_after=?,expires_at=? WHERE id=?",
                    (*deadlines, sid),
                )
            if on_save:
                on_save(db, sid)
        log.info("source=%s segments=%d duplicate=%s", sid, len(rows), duplicate)
        return Receipt(
            source_id=sid,
            segments=len(rows),
            duplicate=duplicate,
            duplicate_starts=sum(a.start == b.start for a, b in itertools.pairwise(rows)),
            channel=provenance.channel,
            title=provenance.title,
            published_at=provenance.published_at,
            refresh_after=deadlines[1],
            expires_at=deadlines[2],
        )

    @staticmethod
    def evidence(row: sqlite3.Row) -> dict:
        video = row["video"]
        if not ID.fullmatch(video):
            video = video_id(video)
        start = float(row["start"])
        added = row["added"]
        source_id = row["source_id"]
        url = f"https://www.youtube.com/watch?v={video}"
        raw_langs = row["languages"]
        raw_acq = row["acquisition"]
        return {
            "origin": row["origin"],
            "channel": row["channel"],
            "title": row["title"],
            "published_at": row["published_at"],
            "language": row["language"],
            "languages": json.loads(raw_langs) if raw_langs else None,
            "extraction_method": row["extraction_method"],
            "track_id": row["track_id"],
            "model": row["model"],
            "model_revision": row["model_revision"],
            "acquisition": json.loads(raw_acq) if raw_acq else None,
            "start": start,
            "end": float(row["end"]),
            "text": row["text"],
            "speaker": row["speaker"],
            "confidence": row["confidence"],
            "evidence_id": f"{source_id}:{row['ordinal']}",
            "source_id": source_id,
            "video": video,
            "video_id": video,
            "source_url": url,
            "timestamp_url": f"{url}&t={int(start)}s",
            "added": added,
            "extracted_at": added,
            "verification_status": "unverified",
            "related_entities": [],
            "related_claims": [],
        }

    def _read(
        self,
        clause: str,
        params: list[Any],
        limit: int,
        offset: int,
        source_id: str | None = None,
        matcher: Callable[[str], bool] | None = None,
    ) -> list[dict]:
        if not 1 <= limit <= 500 or not 0 <= offset <= 10_000_000:
            raise ValueError("Invalid page size or offset")
        with self.read() as db:
            stamp = sources.read_snapshot(db, source_id)
            if matcher is not None:
                # Normalize each candidate once, before SQL pagination. No changes to the index.
                db.create_function("matches_query", 1, matcher, deterministic=True)
            rows = [
                self.evidence(row)
                for row in db.execute(
                    _SELECT + clause + " LIMIT ? OFFSET ?",
                    [stamp, *params, limit, offset],
                )
            ]
            if matcher is not None:
                db.create_function("matches_query", 1, None)
            return rows

    def search(
        self,
        query: str,
        video: str | None = None,
        limit: int = 20,
        offset: int = 0,
        channel: str | None = None,
        language: str | None = None,
        source_id: str | None = None,
        *,
        match: Match = "all",
        word_mode: WordMode = "exact",
        alternatives: Alternatives | None = None,
        accent_insensitive: bool = False,
        case_sensitive: bool = False,
    ) -> list[dict]:
        if limit > 100:
            raise ValueError("Search limit exceeds 100")
        clause, params, matcher = search_clause(
            query,
            video,
            channel,
            language,
            source_id,
            match,
            word_mode,
            alternatives,
            accent_insensitive=accent_insensitive,
            case_sensitive=case_sensitive,
        )
        return self._read(clause, params, limit, offset, source_id, matcher)

    def search_window(
        self, query: str, *, videos: list[str] | None = None, **filters
    ) -> list[dict]:
        clause, params, matcher = search_clause(query, videos=videos, **filters)
        return self._read(clause, params, 101, 0, filters.get("source_id"), matcher)

    def context(
        self, source_id: str, start: float, end: float, limit: int = 100, offset: int = 0
    ) -> list[dict]:
        if not (math.isfinite(start) and math.isfinite(end) and 0 <= start < end):
            raise ValueError("Invalid time interval")
        return self._read(
            "WHERE s.id=? AND p.end>? AND p.start<? ORDER BY p.start,p.ordinal",
            [source_id, start, end],
            limit,
            offset,
            source_id,
        )

    def transcript(self, source_id: str, limit: int = 100, offset: int = 0) -> list[dict]:
        return self._read(
            "WHERE s.id=? ORDER BY p.ordinal",
            [source_id],
            limit,
            offset,
            source_id,
        )

    def lookup(self, evidence_id: str) -> dict | None:
        sid, _, ordinal = evidence_id.partition(":")
        if not ordinal.isascii() or not ordinal.isdecimal() or len(ordinal) > 9:
            raise ValueError(EVIDENCE_ID_ERROR)
        rows = self._read(
            "WHERE s.id=? AND p.ordinal=?",
            [SOURCE_ID.validate_python(sid), int(ordinal)],
            1,
            0,
        )
        return rows[0] if rows else None

    def resolve(self, evidence_ids: list[str]) -> list[dict]:
        if len(evidence_ids) > 1000:
            raise ValueError("At most 1000 citations per batch")
        rows = []
        with closing(self.connect()) as db:
            db.execute("BEGIN")
            stamp = sources.read_snapshot(db, None)
            for evidence_id in evidence_ids:
                source, _, ordinal = evidence_id.partition(":")
                if not ordinal.isascii() or not ordinal.isdecimal() or len(ordinal) > 9:
                    raise ValueError(EVIDENCE_ID_ERROR)
                row = db.execute(
                    _SELECT + "WHERE s.id=? AND p.ordinal=?", (stamp, source, int(ordinal))
                ).fetchone()
                if row is None:
                    raise sources.SourceUnavailable("Citation unavailable or expired")
                evidence = self.evidence(row)
                if evidence["evidence_id"] != evidence_id:
                    raise ValueError("Noncanonical citation")
                rows.append(evidence)
        return rows
