import re
from typing import Any

from .evidence import video_id


def keywords(query: str) -> str:
    if len(query) > 1024:
        raise ValueError("Search query exceeds 1024 characters")
    words = re.findall(r"[^\W_]+", query)
    if not 1 <= len(words) <= 30:
        raise ValueError("Search requires 1–30 words")
    return " AND ".join(f'"{w}"' for w in words)


def search_clause(
    query: str, video: str | None, channel: str | None, language: str | None, source_id: str | None
) -> tuple[str, list[Any]]:
    sql = "JOIN transcript_fts ON transcript_fts.rowid=p.id WHERE transcript_fts MATCH ?"
    params: list[Any] = [keywords(query)]
    # Only static column expressions enter SQL.
    for field, value in (
        ("s.video", video_id(video) if video is not None else None),
        ("s.channel", channel),
        ("coalesce(p.language,s.language)", language),
        ("s.id", source_id),
    ):
        if value is not None:
            sql += f" AND {field}=?"
            params.append(value)
    return sql + " ORDER BY bm25(transcript_fts),p.id", params
