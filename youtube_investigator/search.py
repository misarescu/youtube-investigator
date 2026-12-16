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


_NOUN_ENDINGS = (
    ("ărie", "ăria", "ăriei", "ării", "ăriile", "ăriilor"),
    ("itate", "itatea", "ității", "ități", "itățile", "ităților"),
)
_CEDILLAS = str.maketrans("şţ", "șț")


def _romanian_text(text: str) -> str:
    return unicodedata.normalize("NFC", text.lower()).translate(_CEDILLAS)


def _romanian_forms(word: str) -> tuple[str, ...]:
    word = _romanian_text(word)
    if not word.isalpha():
        return (word,)
    # Recognize longer endings first. In particular, -ării is not the plural of -ar.
    for family in _NOUN_ENDINGS:
        for ending in family:
            if word.endswith(ending) and len(word) >= len(ending) + 2:
                return tuple(word.removesuffix(ending) + form for form in family)

    endings = ("ilor", "ului", "ul", "ii", "i")
    suffix = next((s for s in endings if word.endswith(s)), "")
    stem = word.removesuffix(suffix)
    if len(stem) < 4 or stem[-1] in "aeiouăâî":
        return (word,)
    # Allow t/ț and s/ș alternation in plurals (asistent, asistenți), including
    # captions typed without the comma below. Other stem accents stay significant.
    if suffix in ("i", "ii", "ilor") and stem[-1] in "țș":
        stem = stem[:-1] + {"ț": "t", "ș": "s"}[stem[-1]]
    forms = [stem + suffix for suffix in ("", *endings)]
    if stem[-1] in "ts":
        plural = stem[:-1] + {"t": "ț", "s": "ș"}[stem[-1]]
        forms.extend(plural + suffix for suffix in ("i", "ii", "ilor"))
    return tuple(forms)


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
    if not all(groups):
        raise ValueError("Each search query needs at least one word")
    if sum(map(len, groups)) > 30:
        raise ValueError("Search requires 1–30 words in total")
    return groups


def keywords(
    query: str,
    match: Match = "all",
    word_mode: WordMode = "exact",
    alternatives: Alternatives | None = None,
) -> str:
    expression, _ = _fts(_groups(query, alternatives, match), match, word_mode)
    return expression


def _fts(
    groups: list[list[str]], match: Match, mode: WordMode
) -> tuple[str, Callable[[str], bool] | None]:
    operator = " AND " if match == "all" else " OR "
    matcher = None
    if mode == "romanian":
        variants = [[_romanian_forms(word) for word in group] for group in groups]
        expressions = [
            operator.join("(" + " OR ".join(f'"{form}"' for form in forms) + ")" for forms in group)
            for group in variants
        ]
        # unicode61 can rank primarii and primării as identical candidates.
        # Apply the same query groups to the original words before pagination.
        combine = all if match == "all" else any

        def matcher(text: str) -> bool:
            words = set(_words(_romanian_text(text)))
            return any(
                combine(not words.isdisjoint(forms) for forms in group) for group in variants
            )
    elif mode in ("exact", "prefix"):
        suffix = "*" if mode == "prefix" else ""
        expressions = [operator.join(f'"{word}"{suffix}' for word in group) for group in groups]
    else:
        raise ValueError("Expected word_mode exact, prefix, romanian or substring")
    if len(expressions) == 1:
        return expressions[0], matcher
    return " OR ".join(f"({expression})" for expression in expressions), matcher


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
    videos: list[str] | None = None,
) -> tuple[str, list[Any], Callable[[str], bool] | None]:
    conditions = []
    params: list[Any] = []
    if videos is not None:
        if len(videos) > 100:
            raise ValueError("Too many videos")
        marks = ",".join("?" for _ in videos)
        conditions.append(f"s.video IN ({marks})" if videos else "0")
        params.extend(video_id(value) for value in videos)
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

    groups = _groups(query, alternatives, match)
    if word_mode == "substring":
        matcher = _substring_matcher(groups, match)
        join, order = "", "p.id"
    else:
        conditions.append("transcript_fts MATCH ?")
        expression, matcher = _fts(groups, match, word_mode)
        params.append(expression)
        join = "JOIN transcript_fts ON transcript_fts.rowid=p.id "
        order = "bm25(transcript_fts),p.id"
    if matcher is not None:
        conditions.append("matches_query(p.text)")
    return join + "WHERE " + " AND ".join(conditions) + " ORDER BY " + order, params, matcher
