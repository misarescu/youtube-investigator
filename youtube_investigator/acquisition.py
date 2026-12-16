"""Resolve a video against a read-only archive maintained by its rights holder."""

import hashlib
import os
from collections.abc import Iterator
from contextlib import ExitStack, contextmanager
from pathlib import Path
from typing import BinaryIO, Literal

from pydantic import BaseModel, ConfigDict, Field, ValidationError

from .config import Settings
from .evidence import Acquisition, Origin, video_id
from .imports import MEDIA, open_import, read_import
from .transcription import decode


class ArchiveError(ValueError):
    """Fixed diagnostics safe to expose in job status."""


class Recording(BaseModel):
    model_config = ConfigDict(strict=True, extra="forbid", frozen=True, hide_input_in_errors=True)
    video_id: str
    file: str = Field(min_length=1, max_length=1024)
    origin: Origin
    sha256: str = Field(pattern=r"^[0-9a-f]{64}$")
    authorized: bool
    alignment: Literal["same_timeline", "unknown"] = "unknown"
    video_duration_ms: int = Field(gt=0)

    def fingerprint(self) -> str:
        # Bind retries to the approved entry without saving archive paths in the queue.
        return hashlib.sha256(self.model_dump_json().encode()).hexdigest()


def authorize(settings: Settings, video: str, expected: str | None = None) -> Recording:
    root = settings.audio_archive_root
    if root is None:
        raise ArchiveError("Audio unavailable. Configure AUDIO_ARCHIVE_ROOT")
    v = video_id(video)
    try:
        data = read_import(root, f"catalog/{v}.json", 16_384)
    except (ValueError, OSError):
        raise ArchiveError("Audio unavailable. Check catalog entry and permissions") from None
    try:
        entry = Recording.model_validate_json(data)
    except ValidationError:
        raise ArchiveError("Audio unavailable. Invalid archive catalog entry") from None
    if entry.video_id != v:
        raise ArchiveError("Archive video ID mismatch")
    if not entry.authorized:
        raise ArchiveError("Audio access denied by the archive owner")
    if entry.alignment != "same_timeline":
        raise ArchiveError("Audio alignment uncertain. Require the complete zero-offset recording")
    if entry.video_duration_ms > settings.max_media_seconds * 1000:
        raise ArchiveError("Recording exceeds MAX_MEDIA_SECONDS")
    if Path(entry.file).suffix.lower()[1:] not in MEDIA:
        raise ArchiveError("Unsupported archive media type")
    if expected is not None and entry.fingerprint() != expected:
        raise ArchiveError("Archive entry changed. Submit a new acquisition")
    return entry


@contextmanager
def open_recording(settings: Settings, entry: Recording) -> Iterator[BinaryIO]:
    with ExitStack() as stack:
        try:
            media = stack.enter_context(
                open_import(settings.audio_archive_root, entry.file, settings.max_media_bytes)
            )
        except (ValueError, OSError):
            raise ArchiveError(
                "Audio unavailable. Check archive file, permissions and MAX_MEDIA_BYTES"
            ) from None
        yield media


def acquire(settings: Settings, entry: Recording) -> tuple[bytes, Acquisition]:
    with open_recording(settings, entry) as media:
        before = os.fstat(media.fileno())
        digest = hashlib.sha256()
        remaining = settings.max_media_bytes
        while chunk := media.read(min(remaining + 1, 1024 * 1024)):
            remaining -= len(chunk)
            if remaining < 0:
                raise ArchiveError("Recording exceeds MAX_MEDIA_BYTES")
            digest.update(chunk)
        if digest.hexdigest() != entry.sha256:
            raise ArchiveError("Recording SHA-256 mismatch")
        media.seek(0)
        try:
            pcm = decode(media, settings)
        except ValueError:
            raise ArchiveError(
                "Archive decode failed. Check FFmpeg, audio track, duration and timeout"
            ) from None
        after = os.fstat(media.fileno())
        if before.st_ctime_ns != after.st_ctime_ns or before.st_size != after.st_size:
            raise ArchiveError("Recording changed during acquisition")
    samples = len(pcm) // 2
    # Allow up to 50 ms of codec padding. Duration alone cannot establish alignment.
    if abs(samples - entry.video_duration_ms * 16) > 800:
        raise ArchiveError("Decoded audio duration does not match the video timeline")
    return pcm, Acquisition(
        sha256=entry.sha256,
        video_duration_ms=entry.video_duration_ms,
        decoded_samples_16khz=samples,
    )
