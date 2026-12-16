import re
import unicodedata
from collections.abc import Callable
from typing import Annotated, Any, Literal

from pydantic import Field, TypeAdapter

from .evidence import Language, video_id

Match = Literal["all", "any", "phrase"]
WordMode = Literal["exact", "prefix", "romanian", "substring"]
MatchOption = Annotated[
    Match,
    Field(
        description="How to match words in the primary query: 'all' (default, all words in any order), 'phrase' (adjacent phrase), or 'any' (any word standalone; with alternatives, primary and alternatives all match as phrases)."
    ),
]
WordModeOption = Annotated[
    WordMode,
    Field(
        description="Token matching mode: 'exact' (default), 'prefix', 'romanian' (noun inflections; accent-sensitive by default—set accent_insensitive=true for mixed diacritics), or 'substring' (unspaced scripts)."
    ),
]
AccentInsensitive = Annotated[
    bool,
    Field(
        description="Fold diacritics in romanian and substring modes (default false: accent-sensitive). Recommended true for Romanian transcripts/auto-captions where accents vary (e.g. primarie/primărie, dreapta/dreaptă)."
    ),
]
CaseSensitive = Annotated[
    bool,
    Field(
        description="Match exact letter case (default false). Recommended true for short all-caps acronyms like AI or IA to avoid matching lowercase words (e.g. French j'ai, Romanian ai)."
    ),
]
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
_CEDILLAS_CASE = str.maketrans("şţŞŢ", "șțȘȚ")
_POSSESSIVE = re.compile(r"(?<=[^\W_]{2})['\u2019][sS](?![^\W_])")


def _romanian_text(text: str) -> str:
    return unicodedata.normalize("NFC", text.lower()).translate(_CEDILLAS)


def _strip_accents(text: str, *, preserve_case: bool = False) -> str:
    base = text if preserve_case else text.casefold()
    decomposed = unicodedata.normalize("NFD", base)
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
    if match not in ("all", "any", "phrase"):
        raise ValueError("Expected match all, any or phrase")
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


def acronym_warnings(
    query: str, alternatives: Alternatives | None = None, *, case_sensitive: bool = False
) -> list[str]:
    if case_sensitive:
        return []
    acronyms = list(
        dict.fromkeys(
            token
            for text in [query, *(alternatives or [])]
            for token in _query_words(text)
            if 2 <= len(token) <= 3 and token.isalpha() and token.isupper()
        )
    )
    if not acronyms:
        return []
    joined = ", ".join(acronyms)
    return [
        (
            f"Short uppercase term(s) ({joined}) searched case-insensitively; "
            "set case_sensitive=true to avoid matching lowercase words (e.g. French j'ai, Romanian ai)."
        )
    ]


def keywords(
    query: str,
    match: Match = "all",
    word_mode: WordMode = "exact",
    alternatives: Alternatives | None = None,
    *,
    accent_insensitive: bool = False,
    case_sensitive: bool = False,
) -> str:
    expression, _ = _fts(
        _groups(query, alternatives, match),
        match,
        word_mode,
        accent_insensitive=accent_insensitive,
        case_sensitive=case_sensitive,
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


def _has_prefix_phrase(words: list[str], terms: list[str]) -> bool:
    width = len(terms)
    if width == 0 or len(words) < width:
        return False
    if width == 1:
        return any(word.startswith(terms[0]) for word in words)
    return any(
        all(words[index + offset] == terms[offset] for offset in range(width - 1))
        and words[index + width - 1].startswith(terms[-1])
        for index in range(len(words) - width + 1)
    )


def _apply_case_pattern(template: str, form: str) -> str:
    if template.isupper():
        return form.upper()
    if template.istitle():
        return form[:1].upper() + form[1:]
    return form


def _phrase_expr(words: list[str], suffix: str) -> str:
    if len(words) == 1:
        return f'"{words[0]}"{suffix}'
    if suffix:
        return " + ".join(f'"{word}"' for word in words[:-1]) + f' + "{words[-1]}"*'
    return " + ".join(f'"{word}"' for word in words)


def _fts(
    groups: list[list[str]],
    match: Match,
    mode: WordMode,
    *,
    accent_insensitive: bool = False,
    case_sensitive: bool = False,
) -> tuple[str, Callable[[str], bool] | None]:
    # Treat the primary query as a phrase under match="phrase" or when alternatives are given
    # with match="any" so multi-word multilingual queries never split into stray single words.
    primary_phrase = match == "phrase" or (match == "any" and len(groups) > 1)
    operator = " AND " if match == "all" else " OR "
    matcher: Callable[[str], bool] | None = None
    if mode == "romanian":
        variants = [
            [_romanian_forms(word, accent_insensitive=accent_insensitive) for word in group]
            for group in groups
        ]
        expressions = []
        for idx, group in enumerate(variants):
            joiner = " AND " if (idx > 0 or primary_phrase) else operator
            expressions.append(
                joiner.join(
                    "(" + " OR ".join(f'"{form}"' for form in forms) + ")" for forms in group
                )
            )
        combine = all if match == "all" else any
        if case_sensitive:
            cased_variants = [
                [
                    tuple(_apply_case_pattern(raw, form) for form in forms)
                    for raw, forms in zip(raw_group, var_group, strict=True)
                ]
                for raw_group, var_group in zip(groups, variants, strict=True)
            ]

            def normalize(text: str) -> str:
                if accent_insensitive:
                    return _strip_accents(text, preserve_case=True)
                return unicodedata.normalize("NFC", text).translate(_CEDILLAS_CASE)

            check_variants = cased_variants
        else:
            normalize = _strip_accents if accent_insensitive else _romanian_text
            check_variants = variants

        def matcher(text: str) -> bool:
            words = _words(normalize(text))
            if primary_phrase:
                if _has_phrase(words, check_variants[0]):
                    return True
            else:
                word_set = set(words)
                if combine(not word_set.isdisjoint(forms) for forms in check_variants[0]):
                    return True
            return any(_has_phrase(words, alt) for alt in check_variants[1:])
    elif mode in ("exact", "prefix"):
        suffix = "*" if mode == "prefix" else ""
        if primary_phrase:
            primary = _phrase_expr(groups[0], suffix)
        else:
            primary = operator.join(f'"{word}"{suffix}' for word in groups[0])
        expressions = [primary, *(_phrase_expr(alt, suffix) for alt in groups[1:])]
        if case_sensitive:

            def norm_case(text: str) -> str:
                if accent_insensitive:
                    return _strip_accents(text, preserve_case=True)
                return unicodedata.normalize("NFC", text)

            norm_groups = [[norm_case(word) for word in group] for group in groups]
            combine = all if match == "all" else any
            is_prefix = mode == "prefix"

            def matcher(text: str) -> bool:
                words = _words(norm_case(text))
                if primary_phrase:
                    ok = (
                        _has_prefix_phrase(words, norm_groups[0])
                        if is_prefix
                        else _has_phrase(words, [(w,) for w in norm_groups[0]])
                    )
                    if ok:
                        return True
                elif is_prefix:
                    if combine(any(w.startswith(term) for w in words) for term in norm_groups[0]):
                        return True
                else:
                    word_set = set(words)
                    if combine(term in word_set for term in norm_groups[0]):
                        return True
                for alt in norm_groups[1:]:
                    if is_prefix:
                        if _has_prefix_phrase(words, alt):
                            return True
                    elif _has_phrase(words, [(w,) for w in alt]):
                        return True
                return False
    else:
        raise ValueError("Expected word_mode exact, prefix, romanian or substring")
    if len(expressions) == 1:
        return expressions[0], matcher
    return " OR ".join(f"({expression})" for expression in expressions), matcher


def _fold(text: str) -> str:
    return unicodedata.normalize("NFC", text.casefold())


def _substring_matcher(
    groups: list[list[str]],
    match: Match,
    *,
    accent_insensitive: bool = False,
    case_sensitive: bool = False,
) -> Callable[[str], bool]:
    primary_phrase = match == "phrase" or (match == "any" and len(groups) > 1)

    def normalize(text: str) -> str:
        if accent_insensitive:
            return _strip_accents(text, preserve_case=case_sensitive)
        return unicodedata.normalize("NFC", text) if case_sensitive else _fold(text)

    primary = [normalize(word) for word in groups[0]]
    combine = all if match == "all" else any
    primary_regex = (
        re.compile(r"[^\w]+".join(re.escape(word) for word in primary))
        if primary_phrase and len(primary) > 1
        else None
    )
    alt_single = [normalize(alt[0]) for alt in groups[1:] if len(alt) == 1]
    alt_phrases = [
        re.compile(r"[^\w]+".join(re.escape(normalize(word)) for word in alt))
        for alt in groups[1:]
        if len(alt) > 1
    ]

    def matches(text: str) -> bool:
        folded = normalize(text)
        if primary_regex is not None:
            if primary_regex.search(folded) is not None:
                return True
        elif combine(word in folded for word in primary):
            return True
        if any(word in folded for word in alt_single):
            return True
        return any(pattern.search(folded) is not None for pattern in alt_phrases)

    return matches


def language_condition(language: str) -> tuple[str, list[str]]:
    tag = TypeAdapter(Language).validate_python(language).lower()
    glob = tag + "-*"
    sql = (
        "((p.language IS NOT NULL AND (lower(p.language)=? OR lower(p.language) GLOB ?)) "
        "OR (p.language IS NULL AND ("
        "(s.language IS NOT NULL AND (lower(s.language)=? OR lower(s.language) GLOB ?)) "
        "OR (s.languages IS NOT NULL AND EXISTS ("
        "SELECT 1 FROM json_each(s.languages) WHERE lower(value)=? OR lower(value) GLOB ?)))))"
    )
    return sql, [tag, glob, tag, glob, tag, glob]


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
    case_sensitive: bool = False,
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
        lang_sql, lang_params = language_condition(language)
        conditions.append(lang_sql)
        params.extend(lang_params)

    groups = _groups(query, alternatives, match)
    if word_mode == "substring":
        matcher = _substring_matcher(
            groups,
            match,
            accent_insensitive=accent_insensitive,
            case_sensitive=case_sensitive,
        )
        join, order = "", "p.id"
    else:
        conditions.append("transcript_fts MATCH ?")
        expression, matcher = _fts(
            groups,
            match,
            word_mode,
            accent_insensitive=accent_insensitive,
            case_sensitive=case_sensitive,
        )
        params.append(expression)
        join = "JOIN transcript_fts ON transcript_fts.rowid=p.id "
        order = "bm25(transcript_fts),p.id"
    if matcher is not None:
        conditions.append("matches_query(p.text)")
    return join + "WHERE " + " AND ".join(conditions) + " ORDER BY " + order, params, matcher
