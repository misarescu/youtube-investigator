"""Source inventory and retention. Never return expired provenance or transcript text."""

import json
import sqlite3
from collections.abc import Callable
from contextlib import closing
from datetime import UTC, datetime, timedelta
from typing import TYPE_CHECKING, Annotated, Literal

from pydantic import AwareDatetime, BaseModel, Field, TypeAdapter, field_validator

from .evidence import Chapters, Language, Languages, Limit, Offset, Provenance, SourceId, video_id
from .search import language_condition

if TYPE_CHECKING:
    from .storage import Store

Method = Annotated[str, Field(min_length=1, max_length=64)]
ACTIVE = "(s.expires_at IS NULL OR s.expires_at>?)"


class SourceUnavailable(ValueError):
    pass


def read_snapshot(db: sqlite3.Connection, source_id: str | None) -> str:
    """Check availability within the same snapshot as the filtered read."""
    stamp = now().isoformat(timespec="microseconds")
    if source_id is None:
        return stamp
    db.execute("BEGIN")
    if not db.execute(
        "SELECT 1 FROM sources s WHERE s.id=? AND " + ACTIVE,
        (TypeAdapter(SourceId).validate_python(source_id), stamp),
    ).fetchone():
        raise SourceUnavailable("Source unavailable or expired")
    return stamp


def now() -> datetime:
    return datetime.now(UTC)


def deadlines(
    meta: Provenance, stamp: datetime, *, enriched: bool = False, no_expiry: bool = False
) -> tuple[str | None, ...]:
    if meta.extraction_method == "youtube_captions":
        return tuple(
            (stamp + timedelta(days=n)).isoformat(timespec="microseconds") for n in (0, 25, 30)
        )
    if enriched and not no_expiry and meta.extraction_method != "fixture":
        return tuple(
            (stamp + timedelta(days=n)).isoformat(timespec="microseconds") for n in (0, 25, 30)
        )
    return None, None, None


class Source(Provenance):
    source_id: SourceId
    video_id: str
    added: str
    segments: int
    chapters: Chapters
    refreshed_at: str | None
    refresh_after: str | None
    expires_at: str | None

    @field_validator("chapters", mode="before")
    @classmethod
    def parse_chapters(cls, value):
        return TypeAdapter(Chapters).validate_json(value) if isinstance(value, str) else value


class SourceSummary(BaseModel):
    """The slim list_sources view: identity, display labels, language tags and size only."""

    source_id: SourceId
    video_id: str
    title: str | None
    channel: str | None
    language: Language | None
    languages: Languages | None
    segments: int

    @classmethod
    def of(cls, source: Source) -> "SourceSummary":
        return cls.model_validate(source.model_dump(include=set(cls.model_fields)))


SourceView = Annotated[
    Literal["full", "summary"],
    Field(
        description="'full' (default) returns provenance, chapters and deadlines. 'summary' returns only source_id, video_id, title, channel, language, languages and segments."
    ),
]


class Removal(BaseModel):
    dry_run: bool
    source_ids: list[SourceId]


class LanguageCount(BaseModel):
    language: Language | None
    segments: int


class Sources:
    def __init__(self, store: "Store", invalidate: Callable[[], None] | None = None):
        self.store = store
        self.invalidate = invalidate

    def indexed_videos(self, videos: list[str], language: Language | None = None) -> list[str]:
        if not videos:
            return []
        if len(videos) > 100:
            raise ValueError("Too many videos")
        ids = [video_id(value) for value in videos]
        marks = ",".join("?" for _ in ids)
        language_filter = ""
        tags = []
        if language is not None:
            lang_sql, tags = language_condition(language)
            language_filter = (
                f" AND EXISTS (SELECT 1 FROM passages p WHERE p.source_id=s.id AND {lang_sql})"
            )
        with closing(self.store.connect()) as db:
            active = {
                row[0]
                for row in db.execute(
                    f"SELECT DISTINCT s.video FROM sources s WHERE s.video IN ({marks}) AND "
                    + ACTIVE
                    + language_filter,
                    (*ids, read_snapshot(db, None), *tags),
                )
            }
        return [value for value in ids if value in active]

    def list_languages(
        self,
        video: str | None = None,
        source_id: SourceId | None = None,
        limit: Limit = 20,
        offset: Offset = 0,
    ) -> list[LanguageCount]:
        conditions = [ACTIVE]
        params = []
        if video is not None:
            conditions.append("s.video=?")
            params.append(video_id(video))
        if source_id is not None:
            conditions.append("s.id=?")
            params.append(source_id)
        where = " AND ".join(conditions)
        sql = (
            f"WITH tags AS ("
            f"SELECT lower(p.language) AS tag FROM passages p JOIN sources s ON s.id=p.source_id "
            f"WHERE {where} AND p.language IS NOT NULL "
            f"UNION ALL "
            f"SELECT lower(j.value) AS tag FROM passages p JOIN sources s ON s.id=p.source_id, "
            f"json_each(s.languages) j WHERE {where} AND p.language IS NULL AND s.languages IS NOT NULL "
            f"UNION ALL "
            f"SELECT lower(s.language) AS tag FROM passages p JOIN sources s ON s.id=p.source_id "
            f"WHERE {where} AND p.language IS NULL AND s.languages IS NULL"
            f") SELECT tag, count(*) AS total FROM tags GROUP BY tag ORDER BY total DESC,tag LIMIT ? OFFSET ?"
        )
        # Counts every passage in scope, so it runs under the read time limit.
        with self.store.read() as db:
            stamp = read_snapshot(db, source_id)
            branch_params = [stamp, *params]
            return [
                LanguageCount(language=row["tag"], segments=row["total"])
                for row in db.execute(
                    sql,
                    [
                        *branch_params,
                        *branch_params,
                        *branch_params,
                        TypeAdapter(Limit).validate_python(limit),
                        TypeAdapter(Offset).validate_python(offset),
                    ],
                )
            ]

    def list_sources(
        self,
        video: str | None = None,
        source_id: SourceId | None = None,
        extraction_method: Method | None = None,
        added_after: AwareDatetime | None = None,
        added_before: AwareDatetime | None = None,
        limit: Limit = 20,
        offset: Offset = 0,
    ) -> list[Source]:
        conditions = [ACTIVE]
        params = []
        for clause, value in (
            ("s.video=?", video_id(video) if video is not None else None),
            ("s.id=?", source_id),
            (
                "s.extraction_method=?",
                TypeAdapter(Method).validate_python(extraction_method)
                if extraction_method is not None
                else None,
            ),
        ):
            if value is not None:
                conditions.append(clause)
                params.append(value)
        dates = TypeAdapter(AwareDatetime | None)
        start, end = dates.validate_python(added_after), dates.validate_python(added_before)
        if start and end and start >= end:
            raise ValueError("added_after must precede added_before")
        for clause, date in (
            ("julianday(s.added)>=julianday(?)", start),
            ("julianday(s.added)<julianday(?)", end),
        ):
            if date:
                conditions.append(clause)
                params.append(date.astimezone(UTC).isoformat())
        sql = (
            """SELECT s.id source_id,s.video video_id,s.added,s.origin,s.language,s.languages,
            s.channel,s.title,s.published_at,s.extraction_method,s.track_id,s.model,
            s.model_revision,s.refreshed_at,s.refresh_after,s.expires_at,s.acquisition,s.chapters,
            (SELECT count(*) FROM passages p WHERE p.source_id=s.id) segments
            FROM sources s WHERE """
            + " AND ".join(conditions)
            + " ORDER BY s.added DESC,s.id LIMIT ? OFFSET ?"
        )
        with closing(self.store.connect()) as db:
            stamp = read_snapshot(db, source_id)
            return [
                Source.model_validate(dict(row))
                for row in db.execute(
                    sql,
                    [
                        stamp,
                        *params,
                        TypeAdapter(Limit).validate_python(limit),
                        TypeAdapter(Offset).validate_python(offset),
                    ],
                )
            ]

    def inspect(self, source_id: SourceId) -> Source:
        found = self.list_sources(source_id=source_id)
        if not found:
            raise SourceUnavailable("Source unavailable or expired")
        return found[0]

    def set_languages(self, source_id: SourceId, languages: Languages) -> Source:
        """Set or update multi-language tags on an active source without changing its ID or citations."""
        sid = TypeAdapter(SourceId).validate_python(source_id)
        validated = TypeAdapter(Languages).validate_python(languages)
        deduped = list(dict.fromkeys(tag for tag in validated))
        seen = set()
        normalized = []
        for tag in deduped:
            key = tag.lower()
            if key not in seen:
                seen.add(key)
                normalized.append(tag)
        with closing(self.store.connect()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            stamp = now().isoformat(timespec="microseconds")
            if not db.execute(
                "SELECT 1 FROM sources s WHERE s.id=? AND " + ACTIVE, (sid, stamp)
            ).fetchone():
                raise SourceUnavailable("Source unavailable or expired")
            db.execute("UPDATE sources SET languages=? WHERE id=?", (json.dumps(normalized), sid))
        return self.inspect(sid)

    def is_enriched(self, source_id: SourceId) -> bool:
        with closing(self.store.connect()) as db:
            stamp = read_snapshot(db, source_id)
            row = db.execute(
                "SELECT s.enriched FROM sources s WHERE s.id=? AND " + ACTIVE,
                (source_id, stamp),
            ).fetchone()
            if row is None:
                raise SourceUnavailable("Source unavailable or expired")
            return bool(row[0])

    def delete(self, source_id: SourceId, confirm: bool = False) -> Removal:
        if confirm is not True:
            raise ValueError("Confirm permanent deletion of this exact source ID")
        return self._remove(TypeAdapter(SourceId).validate_python(source_id), False, 1)

    def expire(self, dry_run: bool = True, limit: Limit = 100) -> Removal:
        return self._remove(None, dry_run is not False, TypeAdapter(Limit).validate_python(limit))

    def _remove(self, source_id: str | None, dry_run: bool, limit: int) -> Removal:
        with closing(self.store.connect()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            if source_id:
                rows = db.execute("SELECT id FROM sources WHERE id=?", (source_id,))
            else:
                rows = db.execute(
                    "SELECT id FROM sources WHERE expires_at<=? ORDER BY expires_at,id LIMIT ?",
                    (now().isoformat(timespec="microseconds"), limit),
                )
            ids = [row[0] for row in rows]
            if source_id and not ids:
                raise ValueError("Source unavailable")
            if ids and not dry_run:
                keys = [(sid,) for sid in ids]
                db.executemany("DELETE FROM passages WHERE source_id=?", keys)
                db.executemany("DELETE FROM sources WHERE id=?", keys)
                db.execute("INSERT INTO transcript_fts(transcript_fts) VALUES('optimize')")
                db.execute("UPDATE cache_epoch SET generation=generation+1")
        if ids and not dry_run and self.invalidate:
            self.invalidate()
        return Removal(dry_run=dry_run, source_ids=ids)
