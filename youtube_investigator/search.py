import re
import unicodedata
from collections.abc import Callable
from typing import Annotated, Any, Literal

from pydantic import Field, TypeAdapter

from .evidence import Language, video_id

Match = Literal["all", "any"]
WordMode = Literal["exact", "prefix", "romanian", "substring"]
Alternatives = Annotated[
    list[Annotated[str, Field(max_length=1024)]],
    Field(
        max_length=29,
        description="Other complete queries or phrases, e.g. translations or spelling variants. Multi-word alternatives always match as phrases. Share 30 words and 1024 characters across all queries.",
    ),
]


_NOUN_ENDINGS = (
    ("ărie", "ăria", "ăriei", "ării", "ăriile", "ăriilor"),
    ("itate", "itatea", "ității", "ități", "itățile", "ităților"),
)
_FOLDED_NOUN_ENDINGS = (
    ("arie", "aria", "ariei", "arii", "ariile", "ariilor"),
    ("itate", "itatea", "itatii", "itati", "itatile", "itatilor"),
)
_CEDILLAS = str.maketrans("şţ", "șț")
_POSSESSIVE = re.compile(r"(?<=[^\W_]{2})['\u2019][sS](?![^\W_])")


def _romanian_text(text: str) -> str:
    return unicodedata.normalize("NFC", text.lower()).translate(_CEDILLAS)


def _strip_accents(text: str) -> str:
    decomposed = unicodedata.normalize("NFD", text.casefold())
    return unicodedata.normalize(
        "NFC", "".join(char for char in decomposed if unicodedata.category(char) != "Mn")
    )


def _romanian_forms(word: str, *, accent_insensitive: bool = False) -> tuple[str, ...]:
    word = _strip_accents(word) if accent_insensitive else _romanian_text(word)
    if not word.isalpha():
        return (word,)
    endings_table = _FOLDED_NOUN_ENDINGS if accent_insensitive else _NOUN_ENDINGS
    # Recognize longer endings first. In particular, -ării is not the plural of -ar.
    for family in endings_table:
        for ending in family:
            if word.endswith(ending) and len(word) >= len(ending) + 2:
                return tuple(word.removesuffix(ending) + form for form in family)

    endings = ("ilor", "ului", "ul", "ii", "i")
    suffix = next((s for s in endings if word.endswith(s)), "")
    stem = word.removesuffix(suffix)
    vowels = "aeiou" if accent_insensitive else "aeiouăâî"
    if len(stem) < 4 or stem[-1] in vowels:
        return (word,)
    if accent_insensitive:
        return tuple(stem + s for s in ("", *endings))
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


def _query_words(query: str) -> list[str]:
    # Strip English possessives (e.g. "Anthropic's" -> "Anthropic") so they never emit a lone "s".
    return _words(_POSSESSIVE.sub("", query))


def _check_boolean_or(raw_queries: list[str]) -> None:
    for item in raw_queries:
        tokens = _words(item)
        if len(tokens) > 1 and "OR" in tokens:
            raise ValueError(
                "Boolean 'OR' is not supported in queries. "
                "Use match='any' or pass separate terms in alternatives."
            )


def _groups(query: str, alternatives: Alternatives | None, match: Match) -> list[list[str]]:
    if match not in ("all", "any"):
        raise ValueError("Expected match all or any")
    if not isinstance(query, str) or not query.strip():
        raise ValueError("Search query cannot be empty. Provide at least one word to search.")
    queries = [query]
    if alternatives is not None:
        validated = TypeAdapter(Alternatives).validate_python(alternatives)
        for item in validated:
            if not item.strip():
                raise ValueError("Each search alternative must contain at least one word.")
        queries.extend(validated)
    if sum(map(len, queries)) > 1024:
        raise ValueError("Search queries exceed 1024 characters in total")
    _check_boolean_or(queries)
    groups = [_query_words(q) for q in queries]
    if not groups[0]:
        raise ValueError("Search query must contain at least one letter or digit.")
    if not all(groups):
        raise ValueError("Each search alternative must contain at least one word.")
    if sum(map(len, groups)) > 30:
        raise ValueError("Search requires 1–30 words in total")
    return groups


def keywords(
    query: str,
    match: Match = "all",
    word_mode: WordMode = "exact",
    alternatives: Alternatives | None = None,
    *,
    accent_insensitive: bool = False,
) -> str:
    expression, _ = _fts(
        _groups(query, alternatives, match),
        match,
        word_mode,
        accent_insensitive=accent_insensitive,
    )
    return expression


def _has_phrase(words: list[str], phrase_forms: list[tuple[str, ...]]) -> bool:
    width = len(phrase_forms)
    if width == 0 or len(words) < width:
        return False
    if width == 1:
        return not set(words).isdisjoint(phrase_forms[0])
    sets = [set(forms) for forms in phrase_forms]
    return any(
        all(words[index + offset] in sets[offset] for offset in range(width))
        for index in range(len(words) - width + 1)
    )


def _fts(
    groups: list[list[str]],
    match: Match,
    mode: WordMode,
    *,
    accent_insensitive: bool = False,
) -> tuple[str, Callable[[str], bool] | None]:
    operator = " AND " if match == "all" else " OR "
    matcher = None
    if mode == "romanian":
        variants = [
            [_romanian_forms(word, accent_insensitive=accent_insensitive) for word in group]
            for group in groups
        ]
        # Primary query obeys match ("all"/"any"); multi-word alternatives always require all terms
        # in FTS5 and contiguous phrase order in the post-filter matcher.
        expressions = []
        for idx, group in enumerate(variants):
            joiner = operator if idx == 0 else " AND "
            expressions.append(
                joiner.join(
                    "(" + " OR ".join(f'"{form}"' for form in forms) + ")" for forms in group
                )
            )
        combine = all if match == "all" else any
        normalize = _strip_accents if accent_insensitive else _romanian_text

        def matcher(text: str) -> bool:
            words = _words(normalize(text))
            word_set = set(words)
            if combine(not word_set.isdisjoint(forms) for forms in variants[0]):
                return True
            return any(_has_phrase(words, alt) for alt in variants[1:])
    elif mode in ("exact", "prefix"):
        suffix = "*" if mode == "prefix" else ""
        primary = operator.join(f'"{word}"{suffix}' for word in groups[0])
        expressions = [primary]
        for alt in groups[1:]:
            if len(alt) == 1:
                expressions.append(f'"{alt[0]}"{suffix}')
            elif suffix:
                # Phrase match up to final prefix token so multi-word alternatives never split.
                expressions.append(
                    " + ".join(f'"{word}"' for word in alt[:-1]) + f' + "{alt[-1]}"*'
                )
            else:
                expressions.append(" + ".join(f'"{word}"' for word in alt))
    else:
        raise ValueError("Expected word_mode exact, prefix, romanian or substring")
    if len(expressions) == 1:
        return expressions[0], matcher
    return " OR ".join(f"({expression})" for expression in expressions), matcher


def _fold(text: str) -> str:
    return unicodedata.normalize("NFC", text.casefold())


def _substring_matcher(
    groups: list[list[str]], match: Match, *, accent_insensitive: bool = False
) -> Callable[[str], bool]:
    normalize = _strip_accents if accent_insensitive else _fold
    primary = [normalize(word) for word in groups[0]]
    combine = all if match == "all" else any
    alt_single = [normalize(alt[0]) for alt in groups[1:] if len(alt) == 1]
    alt_phrases = [
        re.compile(r"[^\w]+".join(re.escape(normalize(word)) for word in alt))
        for alt in groups[1:]
        if len(alt) > 1
    ]

    def matches(text: str) -> bool:
        folded = normalize(text)
        if combine(word in folded for word in primary):
            return True
        if any(word in folded for word in alt_single):
            return True
        return any(pattern.search(folded) is not None for pattern in alt_phrases)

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
    accent_insensitive: bool = False,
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
        matcher = _substring_matcher(groups, match, accent_insensitive=accent_insensitive)
        join, order = "", "p.id"
    else:
        conditions.append("transcript_fts MATCH ?")
        expression, matcher = _fts(groups, match, word_mode, accent_insensitive=accent_insensitive)
        params.append(expression)
        join = "JOIN transcript_fts ON transcript_fts.rowid=p.id "
        order = "bm25(transcript_fts),p.id"
    if matcher is not None:
        conditions.append("matches_query(p.text)")
    return join + "WHERE " + " AND ".join(conditions) + " ORDER BY " + order, params, matcher
