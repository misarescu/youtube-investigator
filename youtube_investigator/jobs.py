"""SQLite job queue. A lease is a capability to commit one complete transcription."""

import hashlib
import json
import os
import sqlite3
import time
from contextlib import closing, contextmanager
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Annotated, BinaryIO, Literal
from uuid import uuid4

from pydantic import BaseModel, Field, TypeAdapter

from . import acquisition
from .evidence import Language, Limit, Offset, Origin, Provenance, SourceId, video_id
from .imports import MEDIA, open_import
from .storage import Store
from .transcription import WorkerTranscriber

JobId = Annotated[str, Field(pattern=r"^[a-f0-9]{32}$")]
MediaFile = Annotated[str, Field(min_length=1, max_length=1024)]
Priority = Annotated[int, Field(ge=0, le=10, strict=True)]
State = Literal["queued", "running", "completed", "failed", "cancelled"]
LEASE_SECONDS = 30
MAX_SUBSCRIBERS = 1000

SCHEMA: tuple[str, ...] = (
    "ALTER TABLE media_jobs ADD COLUMN work_key TEXT",
    """CREATE UNIQUE INDEX active_work ON media_jobs(work_key)
        WHERE state IN ('queued','running')""",
    """CREATE TABLE job_subscribers(
        id TEXT PRIMARY KEY, work_id TEXT NOT NULL REFERENCES media_jobs(id),
        created REAL NOT NULL, priority INTEGER NOT NULL CHECK(priority BETWEEN 0 AND 10),
        cancelled INTEGER NOT NULL DEFAULT 0, requested_language TEXT)""",
    """INSERT INTO job_subscribers(id,work_id,created,priority,requested_language)
       SELECT id,id,created,0,language FROM media_jobs""",
    "CREATE INDEX subscribers_work ON job_subscribers(work_id,cancelled,priority)",
    "CREATE INDEX subscribers_created ON job_subscribers(created DESC,id)",
)
COLUMNS = """SELECT * FROM (
    SELECT s.id job_id,s.work_id,s.created,s.priority,w.video video_id,w.input_kind,
        CASE WHEN s.cancelled THEN s.requested_language ELSE w.language END language,
        CASE WHEN NOT s.cancelled THEN w.model_revision END model_revision,
        CASE WHEN s.cancelled THEN 'cancelled' ELSE w.state END state,
        CASE WHEN NOT s.cancelled THEN w.error END error,
        CASE WHEN NOT s.cancelled THEN w.source_id END source_id
    FROM job_subscribers s JOIN media_jobs w ON w.id=s.work_id)"""


class Job(BaseModel):
    job_id: JobId
    work_id: JobId
    priority: Priority
    video_id: str
    input_kind: Literal["local", "owner_archive"]
    language: Language | None
    model_revision: str | None
    extraction_method: Literal["faster-whisper"] = "faster-whisper"
    state: State
    error: str | None
    created: float
    source_id: SourceId | None


def identity(media: BinaryIO) -> str:
    st = os.fstat(media.fileno())
    return f"{st.st_dev}:{st.st_ino}:{st.st_size}:{st.st_mtime_ns}:{st.st_ctime_ns}"


@dataclass(frozen=True)
class _Input:
    video: str
    input_kind: str
    identity: str
    language: str | None
    file: str | None = None
    origin: str | None = None

    @classmethod
    def from_row(cls, row: sqlite3.Row) -> "_Input":
        return cls(**{name: row[name] for name in cls.__annotations__})


class Jobs:
    def __init__(self, store: Store):
        self.store = store
        self.settings = store.settings

    @contextmanager
    def transaction(self):
        with closing(self.store.connect()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            now = time.time()
            db.execute(
                """UPDATE media_jobs SET state='failed',lease=NULL,
                error=CASE WHEN deadline<=? THEN 'Runtime limit exceeded' ELSE 'Worker interrupted' END
                WHERE state='running' AND (lease_until<=? OR deadline<=?)""",
                (now, now, now),
            )
            yield db

    @staticmethod
    def _get(db: sqlite3.Connection, job_id: str) -> Job:
        row = db.execute(
            COLUMNS + " WHERE job_id=?", (TypeAdapter(JobId).validate_python(job_id),)
        ).fetchone()
        if row is None:
            raise ValueError("Job unavailable")
        return Job.model_validate(dict(row))

    def _work_key(self, request: _Input) -> str:
        root = (
            self.settings.audio_archive_root
            if request.input_kind == "owner_archive"
            else self.settings.import_root
        )
        model = Path(self.settings.whisper_model)
        parts = {}
        for name in (
            "model.bin",
            "tokenizer.json",
            "config.json",
            "vocabulary.txt",
            "vocabulary.json",
            "preprocessor_config.json",
        ):
            try:
                st = (model / name).stat()
            except OSError:
                continue
            parts[name] = (st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns)
        fields = (asdict(request), str(root), self.settings.whisper_model, parts)
        return hashlib.sha256(json.dumps(fields, sort_keys=True).encode()).hexdigest()

    def _enqueue(
        self,
        db: sqlite3.Connection,
        request: _Input,
        priority: Priority,
        retry: Job | None = None,
        previous_key: str | None = None,
    ) -> Job:
        priority = TypeAdapter(Priority).validate_python(priority)
        key = self._work_key(request)
        if previous_key is not None and key != previous_key:
            raise ValueError("Model or input configuration changed. Submit a new job")
        active = db.execute(
            "SELECT id FROM media_jobs WHERE work_key=? AND state IN ('queued','running')",
            (key,),
        ).fetchone()
        now = time.time()
        if active:
            work_id = active[0]
            count = db.execute(
                "SELECT count(*) FROM job_subscribers WHERE work_id=? AND cancelled=0",
                (work_id,),
            ).fetchone()[0]
            if count >= MAX_SUBSCRIBERS:
                raise ValueError("Job subscriber limit reached")
        else:
            count = db.execute("SELECT count(*) FROM media_jobs WHERE state='queued'").fetchone()[0]
            if count >= self.settings.max_queued_jobs:
                raise ValueError("Job queue full. Retry later")
            work_id = uuid4().hex
            db.execute(
                """INSERT INTO media_jobs(
                    id,video,input_kind,identity,language,file,origin,state,created,work_key)
                VALUES(:id,:video,:input_kind,:identity,:language,:file,:origin,'queued',:now,:key)""",
                dict(asdict(request), id=work_id, now=now, key=key),
            )
        if retry:
            job_id = retry.job_id
            db.execute("UPDATE job_subscribers SET work_id=? WHERE id=?", (work_id, job_id))
            self._release(db, retry.work_id)
        else:
            job_id = uuid4().hex
            db.execute(
                """INSERT INTO job_subscribers(id,work_id,created,priority,requested_language)
                VALUES(?,?,?,?,?)""",
                (job_id, work_id, now, priority, request.language),
            )
        return self._get(db, job_id)

    @staticmethod
    def _release(db: sqlite3.Connection, work_id: str) -> None:
        db.execute(
            """UPDATE media_jobs SET state='cancelled',lease=NULL,file=NULL,identity=NULL,
                origin=NULL,work_key=NULL,error=NULL
            WHERE id=? AND NOT EXISTS (
               SELECT 1 FROM job_subscribers WHERE work_id=? AND cancelled=0)""",
            (work_id, work_id),
        )
        db.execute(
            """DELETE FROM media_jobs WHERE id=? AND NOT EXISTS (
               SELECT 1 FROM job_subscribers WHERE work_id=?)""",
            (work_id, work_id),
        )

    def submit(
        self,
        video: str,
        file: MediaFile,
        origin: Origin,
        language: Language | None = None,
        priority: Priority = 0,
    ) -> Job:
        v = video_id(video)
        meta = Provenance(origin=origin, language=language)
        if Path(TypeAdapter(MediaFile).validate_python(file)).suffix.lower()[1:] not in MEDIA:
            raise ValueError("Expected a supported local media file")
        with open_import(self.settings.import_root, file, self.settings.max_media_bytes) as media:
            signature = identity(media)
        with self.transaction() as db:
            return self._enqueue(
                db, _Input(v, "local", signature, meta.language, file, meta.origin), priority
            )

    def acquire_audio(
        self,
        video: str,
        confirm: bool = False,
        language: Language | None = None,
        priority: Priority = 0,
    ) -> Job:
        if confirm is not True:
            raise ValueError("Confirm permission to acquire and transcribe this recording")
        language = TypeAdapter(Language | None).validate_python(language)
        entry = acquisition.authorize(self.settings, video)
        with acquisition.open_recording(self.settings, entry):
            pass  # Check availability now. Only the supervised worker reads media bytes.
        with self.transaction() as db:
            return self._enqueue(
                db, _Input(entry.video_id, "owner_archive", entry.fingerprint(), language), priority
            )

    def status(self, job_id: JobId) -> Job:
        with self.transaction() as db:
            return self._get(db, job_id)

    def list_jobs(
        self, state: State | None = None, limit: Limit = 20, offset: Offset = 0
    ) -> list[Job]:
        with self.transaction() as db:
            state = TypeAdapter(State | None).validate_python(state)
            return [
                Job.model_validate(dict(row))
                for row in db.execute(
                    COLUMNS
                    + " WHERE (? IS NULL OR state=?) ORDER BY created DESC,job_id LIMIT ? OFFSET ?",
                    (
                        state,
                        state,
                        TypeAdapter(Limit).validate_python(limit),
                        TypeAdapter(Offset).validate_python(offset),
                    ),
                )
            ]

    def cancel(self, job_id: JobId) -> Job:
        with self.transaction() as db:
            job = self._get(db, job_id)
            if job.state in ("queued", "running"):
                db.execute("UPDATE job_subscribers SET cancelled=1 WHERE id=?", (job_id,))
                self._release(db, job.work_id)
            return self._get(db, job_id)

    def retry(self, job_id: JobId) -> Job:
        with self.transaction() as db:
            job = self._get(db, job_id)
            if job.state != "failed":
                raise ValueError("Only failed jobs can be retried")
            row = db.execute("SELECT * FROM media_jobs WHERE id=?", (job.work_id,)).fetchone()
            return self._enqueue(db, _Input.from_row(row), job.priority, job, row["work_key"])

    def claim(self) -> str | None:
        with self.transaction() as db:
            running = db.execute(
                "SELECT count(*) FROM media_jobs WHERE state='running'"
            ).fetchone()[0]
            if running >= self.settings.worker_concurrency:
                return None
            lease = uuid4().hex
            now = time.time()
            updated = db.execute(
                """UPDATE media_jobs SET state='running',lease=?,lease_until=?,deadline=?
                WHERE id=(SELECT w.id FROM media_jobs w WHERE w.state='queued'
                    ORDER BY w.created - 60 * (SELECT max(priority) FROM job_subscribers
                        WHERE work_id=w.id AND cancelled=0),w.created,w.id LIMIT 1)""",
                (lease, now + LEASE_SECONDS, now + self.settings.job_timeout),
            )
            return lease if updated.rowcount else None

    def heartbeat(self, lease: str) -> bool:
        with self.transaction() as db:
            return bool(
                db.execute(
                    """UPDATE media_jobs SET lease_until=?
                WHERE state='running' AND lease=?""",
                    (time.time() + LEASE_SECONDS, lease),
                ).rowcount
            )

    def fail(self, lease: str, message: str) -> None:
        with self.transaction() as db:
            db.execute(
                """UPDATE media_jobs SET state='failed', error=?,lease=NULL
                       WHERE lease=? AND state='running'""",
                (message, lease),
            )

    def execute(self, lease: str, transcriber: WorkerTranscriber, revision: str) -> None:
        with self.transaction() as db:
            row = db.execute(
                "SELECT * FROM media_jobs WHERE lease=? AND state='running'", (lease,)
            ).fetchone()
            if not row:
                return
            if row["work_key"] and row["work_key"] != self._work_key(_Input.from_row(row)):
                raise ValueError("Model or input configuration changed")
            db.execute("UPDATE media_jobs SET model_revision=? WHERE lease=?", (revision, lease))
        recording = None
        origin = row["origin"]
        if row["input_kind"] == "owner_archive":
            entry = acquisition.authorize(self.settings, row["video"], row["identity"])
            pcm, recording = acquisition.acquire(self.settings, entry)
            if not self.heartbeat(lease):
                return
            acquisition.authorize(self.settings, row["video"], row["identity"])
            origin = entry.origin
            segments, language = transcriber.transcribe_pcm(pcm, row["language"])
            del pcm
            duration = min(recording.decoded_samples_16khz / 16000, entry.video_duration_ms / 1000)
            if any(s.end > duration for s in segments):
                raise acquisition.ArchiveError("Transcript extends beyond the recording timeline")
            acquisition.authorize(self.settings, row["video"], row["identity"])
        else:
            with open_import(
                self.settings.import_root, row["file"], self.settings.max_media_bytes
            ) as media:
                if identity(media) != row["identity"]:
                    raise ValueError("Input changed")
                segments, language = transcriber.transcribe(media, row["language"])
                if identity(media) != row["identity"]:
                    raise ValueError("Input changed")
        meta = Provenance(
            origin=origin,
            acquisition=recording,
            language=language,
            extraction_method="faster-whisper",
            model=Path(self.settings.whisper_model).name,
            model_revision=revision,
        )

        def finish(db: sqlite3.Connection, source_id: str) -> None:
            now = time.time()
            changed = db.execute(
                """UPDATE media_jobs SET state='completed',lease=NULL,source_id=?,
                language=?,file=NULL,identity=NULL,origin=NULL,work_key=NULL
                WHERE lease=? AND state='running'
                AND lease_until>? AND deadline>?""",
                (source_id, language, lease, now, now),
            )
            if not changed.rowcount:
                raise ValueError("Job no longer active")

        self.store.save(row["video"], segments, meta, on_save=finish)
