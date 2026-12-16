import json
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from unittest.mock import Mock

import pytest

from youtube_investigator import acquisition, jobs
from youtube_investigator.evidence import Segment
from youtube_investigator.ingestion import Investigator

VIDEO = "abcdefghijk"
MEDIA = "synthetic.wav"
ROWS = [Segment(start=0, end=1, text="synthetic passage")]


@pytest.fixture
def queue(app, tmp_path):
    (tmp_path / MEDIA).write_bytes(b"synthetic audio")
    app.settings.worker_concurrency = 2
    app.settings.whisper_model = str(tmp_path / "model")
    return app.jobs


def submit(queue, **kwargs):
    return queue.submit(VIDEO, MEDIA, "synthetic origin", **kwargs)


def test_concurrent_submissions_one_lease_and_shared_source(queue):
    other = Investigator(queue.settings).jobs
    with ThreadPoolExecutor(max_workers=4) as pool:
        subscribers = list(pool.map(submit, [queue, other] * 4))
    assert len({job.job_id for job in subscribers}) == 8
    assert len({job.work_id for job in subscribers}) == 1
    first = subscribers[0]
    assert first.job_id != first.work_id
    cancelled = other.cancel(first.job_id)
    assert cancelled.state == "cancelled"
    lease = queue.claim()
    late = other.submit(f"https://youtu.be/{VIDEO}", MEDIA, "synthetic origin")
    assert late.work_id == first.work_id and late.state == "running"
    assert not other.claim()
    model = Mock()
    model.transcribe.return_value = (ROWS, "ro")
    queue.execute(lease, model, "revision")
    model.transcribe.assert_called_once()
    completed = other.list_jobs("completed")
    assert len(completed) == 8
    source_id = completed[0].source_id
    assert source_id and all(job.source_id == source_id for job in completed)
    assert all(job.language == "ro" and job.model_revision == "revision" for job in completed)
    assert other.list_jobs("cancelled") == [cancelled]
    assert cancelled.language is None and cancelled.source_id is None
    assert submit(queue).work_id != first.work_id
    Investigator(queue.settings).sources.delete(source_id, True)
    assert all(job.source_id is None for job in other.list_jobs("completed"))


def test_only_last_cancel_stops_running_work(queue):
    first = submit(queue)
    lease = queue.claim()
    second = submit(queue)
    assert queue.cancel(first.job_id).state == "cancelled"
    assert queue.heartbeat(lease)
    assert queue.cancel(first.job_id).state == "cancelled"
    assert queue.cancel(second.job_id).state == "cancelled"
    assert not queue.heartbeat(lease)
    assert submit(queue).work_id != first.work_id
    queue.execute(lease, Mock(), "stale")
    assert not queue.store.search("synthetic")
    with closing(queue.store.connect()) as db:
        assert (
            tuple(
                db.execute(
                    "SELECT file,identity,origin,work_key FROM media_jobs WHERE id=?",
                    (first.work_id,),
                ).fetchone()
            )
            == (None,) * 4
        )


def test_retry_moves_only_one_handle_and_can_rejoin_running_work(queue):
    first, second, third = [submit(queue) for _ in range(3)]
    stale = queue.claim()
    queue.fail(stale, "interrupted")
    attempt = queue.retry(first.job_id)
    assert attempt.job_id == first.job_id and attempt.work_id != first.work_id
    assert queue.status(second.job_id).state == "failed"
    current = queue.claim()
    assert queue.retry(second.job_id).work_id == attempt.work_id
    assert not queue.claim()
    queue.fail(stale, "too late")
    assert queue.status(first.job_id).state == "running"
    queue.cancel(first.job_id)
    assert queue.heartbeat(current)
    queue.cancel(second.job_id)
    assert not queue.heartbeat(current)
    new = submit(queue)
    assert queue.retry(third.job_id).work_id == new.work_id
    with pytest.raises(ValueError, match="failed"):
        queue.retry(first.job_id)


def test_queue_bounds_apply_to_submission_and_retry(queue, monkeypatch):
    queue.settings.max_queued_jobs = 1
    failed = submit(queue)
    queue.fail(queue.claim(), "failed")
    active = submit(queue, language="ro")
    with pytest.raises(ValueError, match="queue full"):
        queue.retry(failed.job_id)
    with pytest.raises(ValueError, match="queue full"):
        submit(queue)
    assert queue.status(failed.job_id).state == "failed"
    monkeypatch.setattr(jobs, "MAX_SUBSCRIBERS", 2)
    assert submit(queue, language="ro").work_id == active.work_id
    with pytest.raises(ValueError, match="subscriber limit"):
        submit(queue, language="ro")
    queue.claim()
    assert queue.retry(failed.job_id).state == "queued"


def test_local_identity_and_changed_model_on_execution_and_retry(queue, tmp_path):
    first = submit(queue)
    distinct = [
        first,
        submit(queue, language="ro"),
        queue.submit(VIDEO, MEDIA, "other origin"),
        queue.submit("ABCDEFGHIJK", MEDIA, "synthetic origin"),
    ]
    (tmp_path / MEDIA).write_bytes(b"new recording")
    distinct.append(submit(queue))
    model = tmp_path / "model"
    model.mkdir()
    (model / "model.bin").write_bytes(b"new weights")
    distinct.append(submit(queue))
    queue.settings.whisper_model = "other"
    distinct.append(submit(queue))
    assert len({job.work_id for job in distinct}) == len(distinct)
    lease = queue.claim()
    with pytest.raises(ValueError, match="configuration changed"):
        queue.execute(lease, Mock(), "wrong")
    queue.fail(lease, "failed")
    with pytest.raises(ValueError, match="configuration changed"):
        queue.retry(first.job_id)
    assert queue.status(first.job_id).state == "failed"


def test_archive_rechecks_every_subscriber_and_shares_inference(queue, owner_archive, monkeypatch):
    queue.settings.audio_archive_root = owner_archive
    first = queue.acquire_audio(VIDEO, True)
    with pytest.raises(ValueError, match="Confirm"):
        queue.acquire_audio(VIDEO)
    assert queue.acquire_audio(VIDEO, True, "ro").work_id != first.work_id
    lease = queue.claim()
    second = queue.acquire_audio(f"https://youtu.be/{VIDEO}", True)
    assert second.work_id == first.work_id and second.state == "running"
    path = owner_archive / "catalog" / f"{VIDEO}.json"
    original = json.loads(path.read_text())
    path.write_text(json.dumps(dict(original, authorized=False)))
    with pytest.raises(ValueError, match="denied"):
        queue.acquire_audio(VIDEO, True)
    path.write_text(json.dumps(dict(original, origin="changed")))
    assert queue.acquire_audio(VIDEO, True).work_id != first.work_id
    path.write_text(json.dumps(original))
    monkeypatch.setattr(acquisition, "decode", lambda *_: bytes(64000))
    model = Mock()
    model.transcribe_pcm.return_value = (ROWS, "en")
    queue.cancel(first.job_id)
    queue.execute(lease, model, "revision")
    model.transcribe_pcm.assert_called_once()
    result = queue.status(second.job_id)
    assert result.source_id and queue.status(first.job_id).source_id is None
    assert (
        queue.store.lookup(result.source_id + ":1")["acquisition"]["sha256"] == original["sha256"]
    )


def test_priority_is_bounded_and_cancel_removes_boost(queue):
    with pytest.raises(ValueError):
        submit(queue, priority=11)
    first = submit(queue)
    second = submit(queue, language="ro")
    boost = submit(queue, language="ro", priority=10)
    assert boost.work_id == second.work_id
    queue.cancel(boost.job_id)
    third = submit(queue, language="en", priority=1)
    queue.claim()
    assert queue.status(third.job_id).state == "running"
    with closing(queue.store.connect()) as db, db:
        db.execute("UPDATE media_jobs SET created=created-601 WHERE id=?", (first.work_id,))
    submit(queue, language="ro", priority=10)
    queue.claim()
    assert queue.status(first.job_id).state == "running"
    assert queue.status(second.job_id).state == "queued"
