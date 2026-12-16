"""Local supervisor and isolated POSIX transcription child. No model downloads."""

import hashlib
import os
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

from .acquisition import ArchiveError
from .config import Settings
from .jobs import Jobs
from .storage import Store
from .transcription import Whisper


def model_revision(path: Path) -> str:
    digest = hashlib.sha256()
    for name in (
        "model.bin",
        "tokenizer.json",
        "config.json",
        "vocabulary.txt",
        "vocabulary.json",
        "preprocessor_config.json",
    ):
        part = path / name
        if name not in ("model.bin", "tokenizer.json") and not part.exists():
            continue
        with part.open("rb") as stream:
            digest.update(name.encode())
            digest.update(hashlib.file_digest(stream, "sha256").digest())
    return digest.hexdigest()


def child() -> None:
    settings = Settings()
    lease = os.environ["JOB_LEASE"]
    jobs = Jobs(Store(settings=settings))
    if settings.worker_nice > 0 and hasattr(os, "nice"):
        try:
            os.nice(settings.worker_nice)
        except OSError:
            pass
    if sys.platform in ("linux", "darwin"):
        import resource

        if sys.platform == "linux":
            cap = settings.job_memory_mb * 1024**2
            resource.setrlimit(resource.RLIMIT_AS, (cap, cap))
        if settings.job_cpu_seconds > 0:
            _, hard = resource.getrlimit(resource.RLIMIT_CPU)
            cap = settings.job_cpu_seconds
            if hard != resource.RLIM_INFINITY:
                cap = min(cap, hard)
            resource.setrlimit(resource.RLIMIT_CPU, (cap, hard))
    # A lost supervisor must not leave the decoder or model running.
    parent = int(os.environ["JOB_PARENT"])

    def watch_parent():
        while os.getppid() == parent:
            time.sleep(1)
        if os.getpgrp() == os.getpid():
            os.killpg(os.getpid(), signal.SIGKILL)

    threading.Thread(target=watch_parent, daemon=True).start()
    run_job(jobs, lease)


def run_job(jobs: Jobs, lease: str) -> None:
    settings = jobs.settings
    try:
        model = Path(settings.whisper_model)
        if not model.is_dir():
            from faster_whisper.utils import download_model

            model = Path(download_model(settings.whisper_model, local_files_only=True))
        revision = model_revision(model)
    except (OSError, ValueError, RuntimeError, ImportError):
        jobs.fail(lease, "Install the media extra and provision a complete local model")
        return
    try:
        local = settings.model_copy(update={"whisper_model": str(model)})
        jobs.execute(lease, Whisper(local), revision)
    except ArchiveError as exc:
        jobs.fail(lease, str(exc))
    except (ValueError, RuntimeError, OSError, ImportError, MemoryError):
        jobs.fail(lease, "Transcription failed. Check input, language, model and limits")


def launch(jobs: Jobs, lease: str) -> subprocess.Popen:
    settings = jobs.settings
    env = {
        k: os.environ[k]
        for k in ("PATH", "HOME", "HF_HOME", "HF_HUB_CACHE", "TMPDIR")
        if k in os.environ
    }
    for key in (
        "import_root",
        "audio_archive_root",
        "whisper_model",
        "whisper_cpu_threads",
        "ffmpeg_threads",
        "worker_nice",
        "job_cpu_seconds",
        "max_media_bytes",
        "max_media_seconds",
        "max_segments",
        "max_transcript_bytes",
        "decode_timeout",
        "job_memory_mb",
        "job_timeout",
    ):
        value = getattr(settings, key)
        if value is not None:
            env[key.upper()] = str(value)
    threads = str(settings.whisper_cpu_threads)
    env.update(
        EVIDENCE_DB=str(jobs.store.path),
        JOB_LEASE=lease,
        JOB_PARENT=str(os.getpid()),
        HF_HUB_OFFLINE="1",
        OPENBLAS_NUM_THREADS="1",
        MKL_NUM_THREADS="1",
        OMP_NUM_THREADS=threads,
        CT2_NUM_THREADS=threads,
    )
    return subprocess.Popen(
        [sys.executable, "-I", "-m", "youtube_investigator.worker"],
        start_new_session=True,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def over_memory(pid: int, megabytes: int) -> bool:
    # Darwin does not enforce RLIMIT_AS. Sample the resident size of the whole group.
    if sys.platform != "darwin":
        return False
    try:
        rows = subprocess.check_output(
            ["/bin/ps", "-axo", "pgid=,rss="], text=True, timeout=5, stderr=subprocess.DEVNULL
        )
    except (OSError, subprocess.SubprocessError):
        raise RuntimeError("Unable to monitor worker memory") from None
    return (
        sum(int(rss) for pgid, rss in (r.split() for r in rows.splitlines()) if int(pgid) == pid)
        > megabytes * 1024
    )


def stop(process: subprocess.Popen) -> None:
    try:
        # A committed job has already relinquished its lease and may be exiting normally.
        process.wait(timeout=0.35)
        return
    except subprocess.TimeoutExpired:
        pass
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    except PermissionError:
        process.kill()
    process.wait()


def supervise(jobs: Jobs, once: bool = False) -> dict:
    if sys.platform not in ("darwin", "linux") or not (
        jobs.settings.import_root or jobs.settings.audio_archive_root
    ):
        raise ValueError("The worker requires Linux or macOS and IMPORT_ROOT or AUDIO_ARCHIVE_ROOT")
    active: dict[str, subprocess.Popen] = {}
    started = 0
    try:
        while True:
            while len(active) < jobs.settings.worker_concurrency and not (once and started):
                lease = jobs.claim()
                if not lease:
                    break
                try:
                    active[lease] = launch(jobs, lease)
                except OSError:
                    jobs.fail(lease, "Unable to launch worker")
                    raise RuntimeError("Unable to launch worker") from None
                started += 1
            for lease, process in list(active.items()):
                if process.poll() is not None:
                    jobs.fail(lease, "Worker interrupted or resource limit reached")
                elif not jobs.heartbeat(lease):
                    stop(process)
                elif over_memory(process.pid, jobs.settings.job_memory_mb):
                    jobs.fail(lease, "Memory limit exceeded")
                    stop(process)
                else:
                    continue
                del active[lease]
            if once and not active:
                return {"started": started}
            time.sleep(0.25 if active else 1)
    finally:
        for lease, process in active.items():
            try:
                jobs.fail(lease, "Worker interrupted")
            finally:
                stop(process)


if __name__ == "__main__":
    child()
