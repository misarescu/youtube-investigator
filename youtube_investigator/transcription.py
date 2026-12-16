import subprocess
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


def decode(media: BinaryIO, settings: Settings) -> bytes:
    # A seekable descriptor supports MP4 with trailing metadata without accepting URLs or paths.
    command = [
        "ffmpeg",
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
    try:
        audio = subprocess.run(
            command,
            stdin=media,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=settings.decode_timeout,
            check=True,
        ).stdout
    except FileNotFoundError:
        raise ValueError("Install FFmpeg to import local media") from None
    except subprocess.TimeoutExpired:
        raise ValueError("Media decode timeout") from None
    except subprocess.CalledProcessError:
        raise ValueError("Cannot decode authorized media. Check format and audio track") from None
    if not audio or len(audio) > settings.max_media_seconds * 32000:
        raise ValueError("Audio empty or longer than MAX_MEDIA_SECONDS")
    return audio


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
