import hashlib
import json
import time
from contextlib import closing, contextmanager
from datetime import datetime
from pathlib import Path
from typing import cast
from uuid import uuid4

from pydantic import BaseModel, ConfigDict, Field, TypeAdapter, model_validator

from .config import Settings
from .evidence import (
    ID,
    Chapters,
    Language,
    Languages,
    Origin,
    Provenance,
    Receipt,
    Segment,
    video_id,
)
from .imports import MEDIA, open_import, read_import
from .investigations import Investigations
from .jobs import Jobs
from .parsers import Format, is_youtube_transcript, parse_document, parse_transcript
from .providers import CachedProvider, Provider, ProviderError, make_provider
from .providers.shared import attach
from .sources import Sources
from .storage import Store
from .transcription import Transcriber, Whisper


class BatchIngestItem(BaseModel):
    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True)
    video: str = Field(min_length=1, max_length=2048)
    file: str = Field(min_length=1, max_length=1024)
    origin: Origin | None = None
    language: Language | None = None
    languages: Languages | None = None
    channel: str | None = Field(None, min_length=1, max_length=256)
    title: str | None = Field(None, min_length=1, max_length=256)
    published_at: str | None = Field(None, max_length=64)
    duration: float | None = Field(None, gt=0, le=1e9)
    chapters: Chapters | None = None
    enrich: bool | None = None
    no_expiry: bool | None = None


class BatchIngestRequest(BaseModel):
    """Ingest multiple authorized local transcript or media files confined to IMPORT_ROOT."""

    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True)
    items: list[BatchIngestItem] | None = Field(None, min_length=1, max_length=100)
    files: list[str] | None = Field(
        None,
        min_length=1,
        max_length=100,
        description="Relative paths under IMPORT_ROOT whose filename stem is the 11-character YouTube video ID.",
    )
    origin: Origin | None = None
    language: Language | None = None
    languages: Languages | None = None
    channel: str | None = Field(None, min_length=1, max_length=256)
    published_at: str | None = Field(None, max_length=64)
    enrich: bool = False
    no_expiry: bool = False
    stop_on_error: bool = False

    @model_validator(mode="after")
    def check_batch(self):
        if (self.items is None) == (self.files is None):
            raise ValueError("Supply exactly one of items or files")
        if self.files is not None:
            if not self.origin:
                raise ValueError("Supply origin when importing files")
            for name in self.files:
                if not ID.fullmatch(Path(name).stem):
                    raise ValueError(
                        "Each filename stem in files must be an 11-character YouTube video ID"
                    )
        else:
            for item in self.items or []:
                if not (item.origin or self.origin):
                    raise ValueError("Supply origin on each item or at the batch level")
        return self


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
        languages: Languages | None = None,
        duration: float | None = None,
        enrich: bool = False,
        no_expiry: bool = False,
        chapters: Chapters | None = None,
        channel: str | None = None,
        title: str | None = None,
        published_at: str | None = None,
        _refreshing: str | None = None,
    ) -> Receipt:
        v = video_id(video)
        if sum(x is not None for x in (file, track_id, segments)) != 1:
            raise ValueError("Supply exactly one of file, track_id or segments")
        if duration is not None and (not file or not file.lower().endswith(".txt")):
            raise ValueError("Duration applies only to .txt imports")
        if no_expiry and track_id is not None:
            raise ValueError("no_expiry applies only to local imports, not live YouTube captions")
        if enrich and any(value is not None for value in (channel, title, published_at)):
            raise ValueError("Supply channel/title/published_at or enrich=true, not both")
        if published_at is not None:
            try:
                datetime.fromisoformat(published_at)
            except ValueError:
                raise ValueError("published_at must be an ISO-8601 date or timestamp") from None
        if language:
            TypeAdapter(Language).validate_python(language)
        if languages is not None:
            validated_langs = TypeAdapter(Languages).validate_python(languages)
            merged = [language, *validated_langs] if language else validated_langs
            languages = list(dict.fromkeys(merged))
            if language is None:
                language = languages[0]
        meta = Provenance(
            origin=origin,
            language=language,
            languages=languages,
            channel=channel,
            title=title,
            published_at=published_at,
        )
        if track_id is not None:
            if language is not None or languages is not None:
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
                    enriched=enrich,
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
                if fmt == "txt" and is_youtube_transcript(data.decode("utf-8-sig")):
                    meta.extraction_method = "youtube_transcript"
                else:
                    meta.extraction_method = "import" if fmt == "json" else fmt
            else:
                raise ValueError("Unsupported transcript or media extension")
        assert segments is not None
        return self.store.save(
            v,
            segments,
            meta,
            chapters=chapters,
            enriched=enrich,
            no_expiry=no_expiry,
            refreshing=_refreshing,
        )

    def ingest_batch(self, request: BatchIngestRequest) -> dict:
        entries: list[BatchIngestItem]
        if request.files is not None:
            entries = [BatchIngestItem(video=Path(name).stem, file=name) for name in request.files]
        else:
            entries = list(request.items or [])
        results = []
        imported = 0
        duplicates = 0
        failed = 0
        for item in entries:
            item_enrich = request.enrich if item.enrich is None else item.enrich
            item_no_expiry = request.no_expiry if item.no_expiry is None else item.no_expiry
            item_channel = None if item_enrich else (item.channel or request.channel)
            item_published = None if item_enrich else (item.published_at or request.published_at)
            item_title = None if item_enrich else item.title
            try:
                vid = video_id(item.video)
                receipt = self.ingest(
                    vid,
                    item.origin or request.origin or "",
                    file=item.file,
                    language=item.language or request.language,
                    languages=item.languages or request.languages,
                    duration=item.duration,
                    chapters=item.chapters,
                    enrich=item_enrich,
                    no_expiry=item_no_expiry,
                    channel=item_channel,
                    title=item_title,
                    published_at=item_published,
                )
            except (ValueError, ProviderError) as exc:
                failed += 1
                results.append(
                    {
                        "file": item.file,
                        "video": item.video,
                        "status": "error",
                        "error": str(exc),
                    }
                )
                if request.stop_on_error:
                    break
            else:
                if receipt.duplicate:
                    duplicates += 1
                    status = "duplicate"
                else:
                    imported += 1
                    status = "imported"
                results.append(
                    {
                        "file": item.file,
                        "video_id": vid,
                        "status": status,
                        "receipt": receipt.model_dump(),
                    }
                )
        return {
            "total": len(entries),
            "imported": imported,
            "duplicates": duplicates,
            "failed": failed,
            "results": results,
        }

    def _enrich(self, video: str, meta: Provenance) -> None:
        snippet = self.provider.metadata(video, fresh=True)["snippet"]
        try:
            published = snippet["publishedAt"]
            datetime.fromisoformat(published)
            meta.channel = snippet["channelTitle"]
            meta.published_at = published
            raw_title = snippet.get("title")
            if isinstance(raw_title, str) and raw_title.strip():
                meta.title = raw_title[:256]
        except (KeyError, ValueError, TypeError):
            raise ProviderError("Invalid publication metadata") from None

    def refresh_source(self, source_id: str) -> Receipt:
        source = self.sources.inspect(source_id)
        enriched = self.sources.is_enriched(source_id)
        if source.track_id:
            fixture = source.extraction_method == "fixture"
            if fixture != (self.settings.youtube_provider == "fixture"):
                raise ValueError("Use the original caption provider")
            return self.ingest(
                source.video_id,
                source.origin,
                track_id=source.track_id,
                enrich=enriched or (fixture and source.channel is not None),
                chapters=source.chapters,
                _refreshing=source_id,
            )
        if not enriched:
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
            source.video_id,
            rows,
            meta,
            chapters=source.chapters,
            enriched=True,
            no_expiry=source.expires_at is None,
            refreshing=source_id,
        )
