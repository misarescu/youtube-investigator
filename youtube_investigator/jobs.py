"""SQLite job queue. A lease is a capability to commit one complete transcription."""

import os
import sqlite3
import time
from contextlib import closing, contextmanager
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
State = Literal["queued", "running", "completed", "failed", "cancelled"]
LEASE_SECONDS = 30
COLUMNS = """SELECT id job_id,video video_id,input_kind,language,model_revision,state,error,created,source_id
    FROM media_jobs"""


class Job(BaseModel):
    job_id: JobId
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
            COLUMNS + " WHERE id=?", (TypeAdapter(JobId).validate_python(job_id),)
        ).fetchone()
        if row is None:
            raise ValueError("Job unavailable")
        return Job.model_validate(dict(row))

    def submit(
        self, video: str, file: MediaFile, origin: Origin, language: Language | None = None
    ) -> Job:
        v = video_id(video)
        meta = Provenance(origin=origin, language=language)
        if Path(TypeAdapter(MediaFile).validate_python(file)).suffix.lower()[1:] not in MEDIA:
            raise ValueError("Expected a supported local media file")
        with open_import(self.settings.import_root, file, self.settings.max_media_bytes) as media:
            signature = identity(media)
        key = uuid4().hex
        with self.transaction() as db:
            db.execute(
                """INSERT INTO media_jobs(id,video,file,identity,origin,language,state,created)
                VALUES(?,?,?,?,?,?,'queued',?)""",
                (key, v, file, signature, meta.origin, meta.language, time.time()),
            )
            return self._get(db, key)

    def acquire_audio(
        self, video: str, confirm: bool = False, language: Language | None = None
    ) -> Job:
        if confirm is not True:
            raise ValueError("Confirm permission to acquire and transcribe this recording")
        language = TypeAdapter(Language | None).validate_python(language)
        entry = acquisition.authorize(self.settings, video)
        with acquisition.open_recording(self.settings, entry):
            pass  # Check availability now. Only the supervised worker reads media bytes.
        key = uuid4().hex
        with self.transaction() as db:
            db.execute(
                """INSERT INTO media_jobs(id,video,input_kind,identity,language,state,created)
                VALUES(?,?,'owner_archive',?,?,'queued',?)""",
                (key, entry.video_id, entry.fingerprint(), language, time.time()),
            )
            return self._get(db, key)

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
                    + " WHERE (? IS NULL OR state=?) ORDER BY created DESC,id LIMIT ? OFFSET ?",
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
            db.execute(
                """UPDATE media_jobs SET state='cancelled',lease=NULL,file=NULL,identity=NULL,origin=NULL
                       WHERE id=? AND state IN ('queued','running')""",
                (job_id,),
            )
            return self._get(db, job_id)

    def retry(self, job_id: JobId) -> Job:
        with self.transaction() as db:
            if self._get(db, job_id).state != "failed":
                raise ValueError("Only failed jobs can be retried")
            db.execute(
                """UPDATE media_jobs SET state='queued',error=NULL,model_revision=NULL
                       WHERE id=?""",
                (job_id,),
            )
            return self._get(db, job_id)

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
                WHERE id=(SELECT id FROM media_jobs WHERE state='queued' ORDER BY created,id LIMIT 1)""",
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
                language=?,file=NULL,identity=NULL,origin=NULL WHERE lease=? AND state='running'
                AND lease_until>? AND deadline>?""",
                (source_id, language, lease, now, now),
            )
            if not changed.rowcount:
                raise ValueError("Job no longer active")

        self.store.save(row["video"], segments, meta, on_save=finish)
