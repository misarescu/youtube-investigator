import sqlite3
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from threading import Event
from unittest.mock import Mock

import pytest

from youtube_investigator import worker
from youtube_investigator.evidence import Segment
from youtube_investigator.ingestion import Investigator

V = "abcdefghijk"
ROWS = [Segment(start=0, end=1, text="Bună ziua"), Segment(start=1, end=2, text="Bonjour")]


@pytest.fixture
def queue(app, tmp_path):
    (tmp_path / "test.wav").write_bytes(b"synthetic")
    return app.jobs


def submit(queue):
    return queue.submit(V, "test.wav", "synthetic origin", "ro").job_id


def transcriber():
    model = Mock()
    model.transcribe.return_value = (ROWS, "ro")
    return model


def test_queue_bounds_and_changed_input(queue, tmp_path):
    for file in ("../test.wav", "missing.mp4", "test.txt", "https://example.org/song.wav"):
        with pytest.raises(ValueError):
            queue.submit(V, file, "private")
    with pytest.raises(ValueError):
        queue.list_jobs(limit=101)
    key = submit(queue)
    (tmp_path / "test.wav").write_bytes(b"replaced")
    model = transcriber()
    with pytest.raises(ValueError, match="changed"):
        queue.execute(queue.claim(), model, "revision")
    model.transcribe.assert_not_called()
    assert queue.cancel(key).state == "cancelled"
    queue.settings.max_media_bytes = 2
    with pytest.raises(ValueError, match="size"):
        submit(queue)


def test_persistent_concurrency_detection_and_retry(queue):
    key = submit(queue)
    other = Investigator(queue.settings).jobs
    with ThreadPoolExecutor(max_workers=2) as pool:
        leases = list(pool.map(lambda q: q.claim(), [queue, other]))
    assert sum(bool(lease) for lease in leases) == 1
    old = next(lease for lease in leases if lease)
    assert other.status(key).state == "running"
    with closing(queue.store.connect()) as db, db:
        db.execute("UPDATE media_jobs SET lease_until=0")
    assert other.status(key).error == "Worker interrupted"
    assert other.retry(key).state == "queued"
    lease = queue.claim()
    other.execute(old, transcriber(), "old")
    assert queue.store.search("bonjour") == []
    queue.execute(lease, transcriber(), "revision")
    job = other.status(key)
    assert job.state == "completed" and job.language == "ro"
    assert job.source_id and job.model_revision == "revision"
    assert queue.store.lookup(job.source_id + ":1")["model_revision"] == "revision"
    assert queue.cancel(key) == job
    with pytest.raises(ValueError):
        queue.retry(key)
    second = submit(queue)
    queue.execute(queue.claim(), transcriber(), "revision")
    assert queue.status(second).source_id == job.source_id
    assert len(queue.store.search("bonjour")) == 1
    assert queue.list_jobs("completed", limit=1, offset=1) == [job]
    Investigator(queue.settings).sources.delete(job.source_id, True)
    assert queue.status(key).source_id is None


def test_concurrency_and_runtime_limits(queue):
    queue.settings.worker_concurrency = 2
    jobs = [queue.submit(V, "test.wav", f"origin {index}", "ro") for index in range(3)]
    assert queue.claim() and queue.claim() and not queue.claim()
    with closing(queue.store.connect()) as db, db:
        db.execute("UPDATE media_jobs SET deadline=0 WHERE id=?", (jobs[0].work_id,))
    assert queue.status(jobs[0].job_id).error == "Runtime limit exceeded"
    assert queue.claim()
    assert len(queue.list_jobs(state="running")) == 2


@pytest.mark.parametrize("stage", ["decode", "inference"])
def test_cancel_during_processing_never_commits(queue, stage):
    key = submit(queue)
    entered, release = Event(), Event()

    def transcribe(media, language):
        if stage == "decode":
            entered.set()
            assert release.wait(5)
        media.read()
        if stage == "inference":
            entered.set()
            assert release.wait(5)
        return ROWS, language

    model = Mock()
    model.transcribe.side_effect = transcribe
    with ThreadPoolExecutor(max_workers=1) as pool:
        result = pool.submit(queue.execute, queue.claim(), model, "revision")
        try:
            assert entered.wait(5)
            assert Investigator(queue.settings).jobs.cancel(key).state == "cancelled"
        finally:
            release.set()
        with pytest.raises(ValueError, match="no longer active"):
            result.result()
    assert not queue.store.search("bonjour")
    assert not Investigator(queue.settings).sources.list_sources()


def test_completion_failure_rolls_back_evidence(queue):
    key = submit(queue)
    lease = queue.claim()
    with closing(queue.store.connect()) as db, db:
        db.execute("""CREATE TRIGGER broken BEFORE UPDATE OF source_id ON media_jobs
                    BEGIN SELECT RAISE(ABORT,'rollback'); END""")
    with pytest.raises(sqlite3.IntegrityError):
        queue.execute(lease, transcriber(), "revision")
    assert queue.status(key).source_id is None
    assert queue.store.search("bonjour") == []


def test_worker_failure_is_sanitized_and_queued_cancel_is_final(queue, monkeypatch):
    cancelled = submit(queue)
    assert queue.cancel(cancelled).state == "cancelled"
    assert not queue.claim()
    key = submit(queue)
    process = Mock()
    process.poll.return_value = 1
    monkeypatch.setattr(worker, "launch", lambda *_: process)
    assert worker.supervise(queue, once=True) == {"started": 1}
    job = queue.status(key)
    assert job.state == "failed" and job.error == "Worker interrupted or resource limit reached"
    assert "test.wav" not in job.model_dump_json()
    assert "synthetic origin" not in job.model_dump_json()


def test_supervisor_terminates_cancelled_child(queue, monkeypatch):
    key = submit(queue)
    process = Mock()
    process.poll.return_value = None

    def launch(*args):
        queue.cancel(key)
        return process

    monkeypatch.setattr(worker, "launch", launch)
    stop = Mock()
    monkeypatch.setattr(worker, "stop", stop)
    worker.supervise(queue, once=True)
    stop.assert_called_once_with(process)
    assert queue.status(key).state == "cancelled"


def test_real_child_missing_model_fails_offline(queue, tmp_path, monkeypatch):
    # A local directory with no weights guarantees a deterministic launch failure.
    queue.settings.whisper_model = str(tmp_path)
    monkeypatch.setattr(worker, "over_memory", lambda *_: False)
    key = submit(queue)
    worker.supervise(queue, once=True)
    job = queue.status(key)
    assert job.state == "failed"
    assert job.error == "Install the media extra and provision a complete local model"
    assert not queue.store.search("synthetic")


def test_revision_changes_with_tokenizer(tmp_path):
    (tmp_path / "model.bin").write_bytes(b"fixture")
    tokenizer = tmp_path / "tokenizer.json"
    tokenizer.write_bytes(b"first")
    revision = worker.model_revision(tmp_path)
    tokenizer.write_bytes(b"second")
    assert revision != worker.model_revision(tmp_path)


def test_inference_exception_rolls_back_and_does_not_log(queue, monkeypatch, tmp_path, caplog):
    key = submit(queue)
    lease = queue.claim()
    model = transcriber()
    model.transcribe.side_effect = ValueError("private source text")
    monkeypatch.setattr(worker, "Whisper", lambda _: model)
    monkeypatch.setattr(worker, "model_revision", lambda _: "fixture")
    queue.settings.whisper_model = str(tmp_path)
    worker.run_job(queue, lease)
    job = queue.status(key)
    assert job.state == "failed" and job.error.startswith("Transcription failed")
    assert "private" not in job.model_dump_json() + caplog.text
    assert not queue.store.search("bonjour")


def test_worker_launch_passes_cpu_thread_and_nice_limits(queue, monkeypatch):
    captured = {}

    def fake_popen(cmd, **kwargs):
        captured["cmd"] = cmd
        captured["env"] = kwargs["env"]
        return Mock()

    monkeypatch.setattr(worker.subprocess, "Popen", fake_popen)
    queue.settings.whisper_cpu_threads = 3
    queue.settings.ffmpeg_threads = 2
    queue.settings.worker_nice = 15
    queue.settings.job_cpu_seconds = 600
    worker.launch(queue, "lease-123")
    env = captured["env"]
    assert env["WHISPER_CPU_THREADS"] == "3"
    assert env["FFMPEG_THREADS"] == "2"
    assert env["WORKER_NICE"] == "15"
    assert env["JOB_CPU_SECONDS"] == "600"
    assert env["OMP_NUM_THREADS"] == "3"
    assert env["CT2_NUM_THREADS"] == "3"
    assert env["OPENBLAS_NUM_THREADS"] == "1"
