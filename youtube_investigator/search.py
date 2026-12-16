import unicodedata
from collections.abc import Callable
from typing import Annotated, Any, Literal

from pydantic import Field, TypeAdapter

from .evidence import Language, video_id

Match = Literal["all", "any"]
WordMode = Literal["exact", "prefix", "romanian", "substring"]
Alternatives = Annotated[
    list[Annotated[str, Field(min_length=1, max_length=1024)]],
    Field(
        max_length=29,
        description="Other complete queries, e.g. translations or inflections. Share 30 words and 1024 characters across all queries.",
    ),
]


def _term(word: str, mode: WordMode) -> str:
    if mode == "exact":
        return f'"{word}"'
    if mode == "prefix":
        return f'"{word}"*'
    if mode != "romanian":
        raise ValueError("Expected word_mode exact, prefix or romanian")
    # Expand a small family of Romanian noun endings. unicode61 folds ț/t and ș/s.
    # Keep short stems, numbers and unrelated longer prefixes out of the expansion.
    endings = ("ilor", "ului", "ul", "ii", "i")
    lower = word.lower()
    if not lower.isalpha():
        return f'"{word}"'
    stem = next((lower.removesuffix(s) for s in endings if lower.endswith(s)), lower)
    if len(stem) < 4 or stem[-1] in "aeiouăâî":
        return f'"{word}"'
    return "(" + " OR ".join(f'"{stem}{suffix}"' for suffix in ("", *endings)) + ")"


def _words(query: str) -> list[str]:
    # Keep combining marks with the letters they modify, including vowel signs in Indic scripts.
    words = []
    start = None
    for i, char in enumerate(query):
        if char.isalnum():
            if start is None:
                start = i
        elif start is not None and not (
            unicodedata.category(char).startswith("M") or char in "\u200c\u200d"
        ):
            words.append(query[start:i])
            start = None
    if start is not None:
        words.append(query[start:])
    if not words:
        raise ValueError("Each search query needs at least one word")
    return words


def _groups(query: str, alternatives: Alternatives | None, match: Match) -> list[list[str]]:
    if match not in ("all", "any"):
        raise ValueError("Expected match all or any")
    queries = [query]
    if alternatives is not None:
        queries.extend(TypeAdapter(Alternatives).validate_python(alternatives))
    if sum(map(len, queries)) > 1024:
        raise ValueError("Search queries exceed 1024 characters in total")
    groups = [_words(q) for q in queries]
    if sum(map(len, groups)) > 30:
        raise ValueError("Search requires 1–30 words in total")
    return groups


def keywords(
    query: str,
    match: Match = "all",
    word_mode: WordMode = "exact",
    alternatives: Alternatives | None = None,
) -> str:
    operator = " AND " if match == "all" else " OR "
    groups = _groups(query, alternatives, match)
    expressions = [operator.join(_term(word, word_mode) for word in group) for group in groups]
    if len(expressions) == 1:
        return expressions[0]
    return " OR ".join(f"({expression})" for expression in expressions)


def _fold(text: str) -> str:
    return unicodedata.normalize("NFC", text.casefold())


def _substring_matcher(groups: list[list[str]], match: Match) -> Callable[[str], bool]:
    needles = [[_fold(word) for word in group] for group in groups]
    combine = all if match == "all" else any

    def matches(text: str) -> bool:
        folded = _fold(text)
        return any(combine(word in folded for word in group) for group in needles)

    return matches


def search_clause(
    query: str,
    video: str | None,
    channel: str | None,
    language: str | None,
    source_id: str | None,
    match: Match = "all",
    word_mode: WordMode = "exact",
    alternatives: Alternatives | None = None,
) -> tuple[str, list[Any], Callable[[str], bool] | None]:
    conditions = []
    params: list[Any] = []
    for field, value in (
        ("s.video", video_id(video) if video is not None else None),
        ("s.channel", channel),
        ("s.id", source_id),
    ):
        if value is not None:
            conditions.append(f"{field}=?")
            params.append(value)
    if language is not None:
        tag = TypeAdapter(Language).validate_python(language).lower()
        field = "lower(coalesce(p.language,s.language))"
        conditions.append(f"({field}=? OR {field} GLOB ?)")
        params.extend([tag, tag + "-*"])

    matcher = None
    if word_mode == "substring":
        matcher = _substring_matcher(_groups(query, alternatives, match), match)
        conditions.append("matches_substrings(p.text)")
        join, order = "", "p.id"
    else:
        conditions.append("transcript_fts MATCH ?")
        params.append(keywords(query, match, word_mode, alternatives))
        join = "JOIN transcript_fts ON transcript_fts.rowid=p.id "
        order = "bm25(transcript_fts),p.id"
    return join + "WHERE " + " AND ".join(conditions) + " ORDER BY " + order, params, matcher
