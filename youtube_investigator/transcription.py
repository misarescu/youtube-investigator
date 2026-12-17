import os
import shutil
import subprocess
import threading
import time
from pathlib import Path
from typing import BinaryIO, Protocol

from .config import Settings
from .evidence import Segment


class Transcriber(Protocol):
    def transcribe(self, media: BinaryIO, language: str | None) -> tuple[list[Segment], str]: ...


class WorkerTranscriber(Transcriber, Protocol):
    def transcribe_pcm(self, pcm: bytes, language: str | None) -> tuple[list[Segment], str]:
        """Transcribe already checked 16 kHz mono signed 16-bit little-endian samples."""
        ...


def _ffmpeg() -> str:
    # Resolve once to an absolute path, so a relative PATH entry cannot supply the decoder.
    found = shutil.which("ffmpeg")
    if not found or not os.path.isabs(found):
        raise ValueError("Install FFmpeg to import local media")
    return found


def decode(media: BinaryIO, settings: Settings) -> bytes:
    # A seekable descriptor supports MP4 with trailing metadata without accepting URLs or paths.
    command = [
        _ffmpeg(),
        "-nostdin",
        "-v",
        "error",
        "-xerror",
        "-protocol_whitelist",
        "fd",
        "-format_whitelist",
        "wav,mp3,flac,ogg,aac,mov,mp4,m4a,3gp,3g2,mj2,matroska,webm",
        "-threads",
        str(settings.ffmpeg_threads),
        "-i",
        "fd:",
        "-map",
        "0:a:0",
        "-vn",
        "-t",
        str(settings.max_media_seconds + 1),
        "-ac",
        "1",
        "-ar",
        "16000",
        "-f",
        "s16le",
        "pipe:1",
    ]
    limit = settings.max_media_seconds * 32000
    deadline = time.monotonic() + settings.decode_timeout
    try:
        # The decoder parses untrusted media. It gets no credential, lease or setting.
        process = subprocess.Popen(
            command,
            stdin=media,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env={"PATH": os.environ.get("PATH", os.defpath)},
        )
    except OSError:
        raise ValueError("Install FFmpeg to import local media") from None
    chunks: list[bytes] = []
    size = 0

    def drain() -> None:
        # `-t` follows packet timestamps, which a crafted file can freeze. Count the
        # bytes here and stop one past the cap.
        nonlocal size
        assert process.stdout is not None
        while size <= limit and (chunk := process.stdout.read1(min(1 << 20, limit + 1 - size))):
            chunks.append(chunk)
            size += len(chunk)

    reader = threading.Thread(target=drain, daemon=True)
    reader.start()
    reader.join(settings.decode_timeout)
    late = reader.is_alive()
    if late or size > limit:
        process.kill()
    reader.join()
    assert process.stdout is not None
    process.stdout.close()
    try:
        status = process.wait(timeout=max(0.0, deadline - time.monotonic()))
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()
        late = True
    if late:
        raise ValueError("Media decode timeout")
    if size > limit:
        raise ValueError("Audio empty or longer than MAX_MEDIA_SECONDS")
    if status:
        raise ValueError("Cannot decode authorized media. Check format and audio track")
    if not size:
        raise ValueError("Audio empty or longer than MAX_MEDIA_SECONDS")
    return b"".join(chunks)


class Whisper:
    def __init__(self, settings: Settings):
        self.settings = settings

    def transcribe(self, media: BinaryIO, language: str | None) -> tuple[list[Segment], str]:
        return self.transcribe_pcm(decode(media, self.settings), language)

    def transcribe_pcm(self, pcm: bytes, language: str | None) -> tuple[list[Segment], str]:
        try:
            import numpy as np
            from faster_whisper import WhisperModel
            from faster_whisper.utils import download_model
        except ImportError:
            raise ValueError("Install youtube-investigator[media] to transcribe files") from None
        audio = np.frombuffer(pcm, dtype="<i2").astype(np.float32) / 32768
        del pcm
        try:
            model_path = Path(self.settings.whisper_model)
            if not model_path.is_dir():
                model_path = Path(
                    download_model(self.settings.whisper_model, local_files_only=True)
                )
            # Faster-Whisper otherwise falls back to a remote tokenizer.
            if not (model_path / "tokenizer.json").is_file():
                raise ValueError("Missing local tokenizer")
            model = WhisperModel(
                str(model_path),
                device="cpu",
                compute_type="int8",
                local_files_only=True,
                cpu_threads=self.settings.whisper_cpu_threads,
            )
        except (OSError, RuntimeError, ValueError, TypeError, KeyError):
            raise ValueError(
                "Unable to load WHISPER_MODEL. Install a compatible local model first"
            ) from None
        rows = []
        try:
            segments, info = model.transcribe(audio, language=language)
            for s in segments:
                if len(rows) >= self.settings.max_segments:
                    raise ValueError("Too many segments")
                rows.append(Segment(start=s.start, end=s.end, text=s.text))
            detected = info.language
        except (OSError, RuntimeError, ValueError, TypeError, KeyError):
            raise ValueError(
                "Local transcription failed. Check language, model and segment limits"
            ) from None
        if not rows:
            raise ValueError("No speech detected")
        return rows, detected
