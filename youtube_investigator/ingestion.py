import os
import stat
from collections.abc import Iterator
from contextlib import contextmanager
from datetime import datetime
from pathlib import Path
from typing import BinaryIO, cast

from pydantic import TypeAdapter

from .config import Settings
from .evidence import Language, Provenance, Receipt, Segment, video_id
from .parsers import Format, parse_transcript
from .providers import Provider, ProviderError, make_provider
from .storage import Store
from .transcription import Transcriber, Whisper

MEDIA = {"wav", "mp3", "flac", "ogg", "aac", "mp4", "m4a", "mov", "webm", "mkv"}


@contextmanager
def open_import(root: Path | None, name: str, limit: int) -> Iterator[BinaryIO]:
    if root is None:
        raise ValueError("File imports disabled. Configure a dedicated IMPORT_ROOT")
    path = Path(name)
    if (
        not path.parts
        or path.anchor
        or ".." in path.parts
        or "\x00" in name
        or "\\" in name
        or ":" in name
    ):
        raise ValueError("Provide a relative path inside IMPORT_ROOT")
    try:
        # Open each component relative to a pinned directory, refusing symlinks and FIFOs.
        if os.open not in os.supports_dir_fd or not hasattr(os, "O_NOFOLLOW"):
            raise ValueError("File imports require POSIX directory descriptors")
        fd = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
        try:
            for i, part in enumerate(path.parts):
                flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
                if i < len(path.parts) - 1:
                    flags |= os.O_DIRECTORY
                child = os.open(part, flags, dir_fd=fd)
                os.close(fd)
                fd = child
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or info.st_size > limit:
                raise ValueError("Expected a regular file within configured size limits")
            stream = os.fdopen(fd, "rb")
            fd = -1
        finally:
            if fd >= 0:
                os.close(fd)
    except OSError:
        raise ValueError(
            "Cannot open import. Check relative path, permissions and symlinks"
        ) from None
    with stream:
        yield stream


def read_import(root: Path | None, name: str, limit: int) -> bytes:
    with open_import(root, name, limit) as stream:
        data = stream.read(limit + 1)
    if len(data) > limit:
        raise ValueError("Import exceeds configured size limit")
    return data


class Investigator:
    def __init__(
        self,
        settings: Settings | None = None,
        provider: Provider | None = None,
        transcriber: Transcriber | None = None,
    ):
        self.settings = settings or Settings()
        self.provider = provider or make_provider(self.settings)
        self.store = Store(settings=self.settings)
        self.transcriber = transcriber or Whisper(self.settings)

    def ingest(
        self,
        video: str,
        origin: str,
        *,
        file: str | None = None,
        track_id: str | None = None,
        segments: list[Segment] | None = None,
        language: str | None = None,
        duration: float | None = None,
        enrich: bool = False,
    ) -> Receipt:
        v = video_id(video)
        if sum(x is not None for x in (file, track_id, segments)) != 1:
            raise ValueError("Supply exactly one of file, track_id or segments")
        if duration is not None and (not file or not file.lower().endswith(".txt")):
            raise ValueError("Duration applies only to .txt imports")
        if language:
            TypeAdapter(Language).validate_python(language)
        meta = Provenance(origin=origin, language=language)
        if enrich:
            snippet = self.provider.metadata(v)["snippet"]
            try:
                published = snippet["publishedAt"]
                datetime.fromisoformat(published)
                meta = Provenance(
                    origin=origin,
                    language=language,
                    channel=snippet["channelTitle"],
                    published_at=published,
                )
            except (KeyError, ValueError, TypeError):
                raise ProviderError("Invalid publication metadata") from None
        if track_id is not None:
            if language is not None:
                raise ValueError("Caption language comes from the selected track")
            data, meta.language = self.provider.captions(v, track_id)
            if len(data) > self.settings.max_transcript_bytes:
                raise ValueError("Caption track exceeds configured size limit")
            segments = parse_transcript(data, "vtt", max_segments=self.settings.max_segments)
            meta.extraction_method = (
                "fixture" if self.settings.youtube_provider == "fixture" else "youtube_captions"
            )
            meta.track_id = track_id
        elif file is not None:
            fmt = Path(file).suffix.lower()[1:]
            if fmt in MEDIA:
                with open_import(
                    self.settings.import_root, file, self.settings.max_media_bytes
                ) as media:
                    segments, meta.language = self.transcriber.transcribe(media, language)
                meta.extraction_method = "faster-whisper"
                meta.model = Path(self.settings.whisper_model).name
            elif fmt in {"json", "vtt", "srt", "txt"}:
                data = read_import(
                    self.settings.import_root, file, self.settings.max_transcript_bytes
                )
                segments = parse_transcript(
                    data,
                    cast(Format, fmt),
                    duration=duration,
                    max_segments=self.settings.max_segments,
                )
                meta.extraction_method = "import" if fmt == "json" else fmt
            else:
                raise ValueError("Unsupported transcript or media extension")
        assert segments is not None
        return self.store.save(v, segments, meta)
