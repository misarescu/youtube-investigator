import hashlib
import json
import time
from contextlib import closing, contextmanager
from datetime import datetime
from pathlib import Path
from typing import cast
from uuid import uuid4

from pydantic import TypeAdapter

from .config import Settings
from .evidence import Chapters, Language, Provenance, Receipt, Segment, video_id
from .imports import MEDIA, open_import, read_import
from .investigations import Investigations
from .jobs import Jobs
from .parsers import Format, parse_document, parse_transcript
from .providers import CachedProvider, Provider, ProviderError, make_provider
from .providers.shared import attach
from .sources import Sources
from .storage import Store
from .transcription import Transcriber, Whisper


@contextmanager
def _caption_import(store: Store, video: str, track: str, origin: str, enrich: bool):
    identity = ["caption-import", store.settings.youtube_provider, video, track, origin, enrich]
    digest = hashlib.sha256(json.dumps(identity).encode()).digest()
    owner = uuid4().hex
    with closing(store.connect()) as db, db:
        db.execute("BEGIN IMMEDIATE")
        now = time.time()
        db.execute("DELETE FROM provider_flights WHERE expires<=?", (now,))
        if not db.execute(
            "INSERT OR IGNORE INTO provider_flights VALUES(?,?,?)", (digest, owner, now + 300)
        ).rowcount:
            raise ProviderError(
                "Caption import in progress. Check indexed sources before retrying", 503, 5
            )

    def check_owner(connection, _source_id):
        if not connection.execute(
            "SELECT 1 FROM provider_flights WHERE owner=? AND expires>?", (owner, time.time())
        ).fetchone():
            raise ProviderError("Caption import expired or invalidated", 503)

    try:
        yield check_owner
    finally:
        with closing(store.connect()) as db, db:
            db.execute("DELETE FROM provider_flights WHERE owner=?", (owner,))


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
        self.jobs = Jobs(self.store)
        invalidate = None
        if isinstance(self.provider, CachedProvider):
            self.provider.cache_epoch = self.store.cache_epoch
            invalidate = self.provider.clear_cache
        attach(self.provider, self.store)
        self.sources = Sources(self.store, invalidate)
        self.investigations = Investigations(self.store, self.provider)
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
        chapters: Chapters | None = None,
        _refreshing: str | None = None,
    ) -> Receipt:
        v = video_id(video)
        if sum(x is not None for x in (file, track_id, segments)) != 1:
            raise ValueError("Supply exactly one of file, track_id or segments")
        if duration is not None and (not file or not file.lower().endswith(".txt")):
            raise ValueError("Duration applies only to .txt imports")
        if language:
            TypeAdapter(Language).validate_python(language)
        meta = Provenance(origin=origin, language=language)
        if track_id is not None:
            if language is not None:
                raise ValueError("Caption language comes from the selected track")
            with _caption_import(self.store, v, track_id, origin, enrich) as check_owner:
                if enrich:
                    self._enrich(v, meta)
                data, meta.language = self.provider.captions(v, track_id)
                if len(data) > self.settings.max_transcript_bytes:
                    raise ValueError("Caption track exceeds configured size limit")
                segments = parse_transcript(data, "vtt", max_segments=self.settings.max_segments)
                meta.extraction_method = (
                    "fixture" if self.settings.youtube_provider == "fixture" else "youtube_captions"
                )
                meta.track_id = track_id
                return self.store.save(
                    v,
                    segments,
                    meta,
                    chapters=chapters,
                    refreshing=_refreshing,
                    on_save=check_owner,
                )
        if enrich:
            self._enrich(v, meta)
        if file is not None:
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
                segments, headings = parse_document(
                    data,
                    cast(Format, fmt),
                    duration=duration,
                    max_segments=self.settings.max_segments,
                )
                if headings:
                    if chapters:
                        raise ValueError("Supply chapters in the file or as an argument, not both")
                    chapters = headings
                meta.extraction_method = "import" if fmt == "json" else fmt
            else:
                raise ValueError("Unsupported transcript or media extension")
        assert segments is not None
        return self.store.save(v, segments, meta, chapters=chapters, refreshing=_refreshing)

    def _enrich(self, video: str, meta: Provenance) -> None:
        snippet = self.provider.metadata(video, fresh=True)["snippet"]
        try:
            published = snippet["publishedAt"]
            datetime.fromisoformat(published)
            meta.channel = snippet["channelTitle"]
            meta.published_at = published
        except (KeyError, ValueError, TypeError):
            raise ProviderError("Invalid publication metadata") from None

    def refresh_source(self, source_id: str) -> Receipt:
        source = self.sources.inspect(source_id)
        if source.track_id:
            fixture = source.extraction_method == "fixture"
            if fixture != (self.settings.youtube_provider == "fixture"):
                raise ValueError("Use the original caption provider")
            return self.ingest(
                source.video_id,
                source.origin,
                track_id=source.track_id,
                enrich=source.channel is not None,
                chapters=source.chapters,
                _refreshing=source_id,
            )
        if source.channel is None:
            raise ValueError("Re-import the original local input to refresh this source")
        if self.settings.youtube_provider != "youtube":
            raise ValueError("Metadata refresh requires the YouTube provider")
        meta = Provenance.model_validate(source.model_dump(include=set(Provenance.model_fields)))
        self._enrich(source.video_id, meta)
        with closing(self.store.connect()) as db:
            rows = [
                Segment.model_validate(dict(row))
                for row in db.execute(
                    """SELECT start,end,text,speaker,confidence,language FROM passages
                WHERE source_id=? ORDER BY ordinal""",
                    (source_id,),
                )
            ]
        if len(rows) != source.segments:
            raise ValueError("Source unavailable during refresh")
        return self.store.save(
            source.video_id, rows, meta, chapters=source.chapters, refreshing=source_id
        )
