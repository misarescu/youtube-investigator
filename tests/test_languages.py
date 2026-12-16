import pytest

from youtube_investigator.evidence import Segment
from youtube_investigator.sources import SourceUnavailable

VIDEO = "abcdefghijk"


def index(app, lines, language=None):
    rows = [
        Segment(start=i, end=i + 1, text=text, language=tag) for i, (tag, text) in enumerate(lines)
    ]
    return app.ingest(VIDEO, "synthetic", segments=rows, language=language).source_id


@pytest.mark.parametrize(
    ("tag", "text", "query"),
    [
        ("zh-Hans", "公共预算增加", "预算"),
        ("zh-Hant-TW", "公共預算增加", "預算"),
        ("ja", "政府の予算案", "予算"),
        ("th", "งบประมาณรายปี", "งบประมาณ"),
        ("ko", "정부의예산안", "예산"),
        ("km", "សៀវភៅខ្មែរ", "ខ្មែរ"),
        ("my", "မြန်မာဘာသာ", "မြန်မာ"),
        ("de", "Hauptstraße", "STRASSE"),
        ("fr", "L'e\u0301cole", "ÉCOLE"),
        ("vi", "ngân sách", "NGÂN SÁCH"),
        ("fa", "کتاب\u200cها", "کتاب\u200cها"),
    ],
)
def test_substring_search_preserves_source(app, tag, text, query):
    sid = index(app, [(tag, text)])
    (hit,) = app.store.search(query, word_mode="substring", language=tag.split("-")[0].upper())
    assert (hit["text"], hit["language"], hit["source_id"]) == (text, tag, sid)
    assert hit == app.store.lookup(hit["evidence_id"])


@pytest.mark.parametrize(
    ("tag", "text"),
    [
        ("hi", "वार्षिक बजट"),
        ("bn", "বাংলা ভাষা"),
        ("ta", "தமிழ்"),
        ("te", "తెలుగు"),
        ("ar", "مِيزَانِيَّة"),
        ("he", "מִבְחָן"),
        ("ur", "کتاب"),
        ("am", "መጽሐፍ"),
        ("uk", "бюджет"),
        ("el", "χρήματα"),
        ("hy", "բյուջե"),
        ("ka", "ბიუჯეტი"),
        ("sw", "bajeti"),
        ("tr", "bütçe"),
        ("hu", "költségvetés"),
        ("es", "presupuesto"),
    ],
)
def test_whole_words_in_multiple_scripts(app, tag, text):
    index(app, [(tag, text)])
    (hit,) = app.store.search(text)
    assert hit["text"] == text and hit["language"] == tag


def test_vowel_signs_do_not_turn_one_word_into_unrelated_options(app):
    index(app, [("hi", "वार्षिक"), ("hi", "क")])
    (hit,) = app.store.search("वार्षिक", match="any")
    assert hit["text"] == "वार्षिक"


def test_romanian_noun_forms_preserve_spelling_and_citations(app):
    families = [
        ["primar", "primarul", "primarului", "primari", "primarii", "primarilor"],
        ["primărie", "PRIMĂRIA", "primăriei", "primării", "primăriile", "prima\u0306riilor"],
        [
            "dizabilitate",
            "dizabilitatea",
            "dizabilităţii",
            "dizabilități",
            "dizabilitățile",
            "dizabilităților",
        ],
        ["asistent", "asistenți", "asistenti", "asistenţii", "asistenților"],
    ]
    sid = index(app, [("ro", word) for family in families for word in family])
    for family in families:
        for word in family:
            hits = app.store.search(word, word_mode="romanian", source_id=sid)
            assert {hit["text"] for hit in hits} == set(family)
            assert len(hits) == len(family)
        assert all(app.store.lookup(hit["evidence_id"]) == hit for hit in hits)
    # Keep the existing FTS case and accent folding in the default mode.
    assert {hit["text"] for hit in app.store.search("primarii")} == {"primarii", "primării"}


def test_romanian_word_checks_precede_pagination_and_keep_groups_separate(app):
    sid = index(
        app,
        [
            ("ro", line)
            for line in [
                "primării",
                "primar",
                "primarii",
                "primării buget",
                "primarul buget",
                "primăria dizabilități",
                "primarul dizabilități",
            ]
        ],
    )

    def search(query, **options):
        return app.store.search(query, word_mode="romanian", source_id=sid, **options)

    hits = search("primar")
    assert {hit["start"] for hit in hits} == {1, 2, 4, 6}
    for offset, hit in enumerate(hits):
        assert search("primar", limit=1, offset=offset) == [hit]
    grouped = search("primar buget", alternatives=["primărie dizabilitate"])
    assert {hit["start"] for hit in grouped} == {4, 5}
    assert {hit["start"] for hit in search("primar dizabilitate", match="any")} == {1, 2, 4, 5, 6}


@pytest.mark.parametrize("mode", ["exact", "prefix", "substring"])
def test_query_groups_do_not_mix_words_across_translations(app, mode):
    sid = index(
        app,
        [
            (None, "Public budget"),
            ("es-MX", "presupuesto público"),
            ("es", "presupuesto"),
            (None, "Public público"),
            ("en", "Public budget presupuesto público"),
        ],
        language="en",
    )
    options = {"alternatives": ["presupuesto público"], "word_mode": mode, "source_id": sid}

    def search(**kwargs):
        return app.store.search("public budget", **options, **kwargs)

    hits = search()
    assert {hit["start"] for hit in hits} == {0, 1, 4}
    assert len(hits) == 3
    assert search(limit=1, offset=1) == hits[1:2]
    # With alternatives + match="any", primary and alternatives are both matched as phrases.
    assert {hit["start"] for hit in search(match="any")} == {0, 1, 4}
    assert {hit["start"] for hit in search(match="phrase")} == {0, 1, 4}
    assert search(language="es") == search(language="ES-mx")
    assert search(language="es")[0]["language"] == "es-MX"
    assert not search(language="es-ES")
    assert not search(video="ABCDEFGHIJK")
    assert not search(channel="' OR 1=1 --")


def test_language_inventory_uses_segment_overrides_and_ignores_deleted_sources(app):
    sid = index(app, [(None, "um"), ("PT-br", "dois"), ("pt-PT", "três")], language="pt-BR")
    index(app, [(None, "unknown")])
    assert [r.model_dump() for r in app.sources.list_languages(source_id=sid)] == [
        {"language": "pt-br", "segments": 2},
        {"language": "pt-pt", "segments": 1},
    ]
    assert app.sources.list_languages(limit=1, offset=1)[0].language is None
    assert app.sources.list_languages(video="ABCDEFGHIJK") == []
    app.sources.delete(sid, True)
    assert [r.language for r in app.sources.list_languages()] == [None]
    with pytest.raises(SourceUnavailable):
        app.sources.list_languages(source_id=sid)


@pytest.mark.parametrize("mode", ["exact", "substring"])
def test_search_bounds_cover_all_alternatives(app, mode):
    index(app, [("ja", "予算")])
    for alternatives in (["!"], [""], ["字" * 1024], ["字"] * 30, ["字 " * 30]):
        with pytest.raises(ValueError):
            app.store.search("予算", alternatives=alternatives, word_mode=mode)
    with pytest.raises(ValueError):
        app.store.search("予算", word_mode=mode, language="*")
    assert len(app.store.search("予算", alternatives=["字"] * 29, word_mode=mode)) == 1


def test_alternatives_phrase_matching_possessives_and_cross_language(app):
    sid = index(
        app,
        [
            ("en", "DeepMind released a paper"),
            ("en", "Deep Mind released a paper"),
            ("en", "Never mind that Deep Seek model"),
            ("en", "Anthropic's Claude is helpful"),
            ("en", "It's a sunny morning"),
            ("en", "OpenAI and Open AI models"),
            ("ro", "Tu ai dreptate despre buget"),
            ("en", "Yes or no answer"),
        ],
    )
    hits = app.store.search("DeepMind", alternatives=["Deep Mind"], match="any", source_id=sid)
    assert {hit["start"] for hit in hits} == {0, 1}
    for mode in ("exact", "prefix", "substring", "romanian"):
        pos = app.store.search(
            "Claude",
            alternatives=["Anthropic", "Anthropic's"],
            match="any",
            word_mode=mode,
            source_id=sid,
        )
        assert {hit["start"] for hit in pos} == {3}
        oai = app.store.search(
            "OpenAI",
            alternatives=["Open AI"],
            match="any",
            word_mode=mode,
            source_id=sid,
        )
        assert {hit["start"] for hit in oai} == {5}
    # Lowercase "or" remains searchable as a regular word; uppercase "OR" gives a hint.
    assert {hit["start"] for hit in app.store.search("yes or no", source_id=sid)} == {7}
    with pytest.raises(ValueError, match="match='any'"):
        app.store.search("DeepMind OR Nvidia", source_id=sid)


def test_romanian_and_substring_accent_insensitive_flag(app):
    sid = index(
        app,
        [
            ("ro", "primărie"),
            ("ro", "primăria"),
            ("ro", "primării"),
            ("ro", "primarie"),
            ("ro", "dizabilitate"),
            ("ro", "dizabilități"),
            ("ro", "primar"),
            ("ro", "primarii"),
        ],
    )
    # Default accent-sensitive romanian keeps strict distinction.
    assert {
        hit["text"] for hit in app.store.search("primarie", word_mode="romanian", source_id=sid)
    } == {"primarie"}
    assert {
        hit["text"]
        for hit in app.store.search(
            "primarie", word_mode="romanian", accent_insensitive=True, source_id=sid
        )
    } == {"primărie", "primăria", "primării", "primarie", "primarii"}
    assert {
        hit["text"]
        for hit in app.store.search(
            "dizabilitati", word_mode="romanian", accent_insensitive=True, source_id=sid
        )
    } == {"dizabilitate", "dizabilități"}
    assert {
        hit["text"]
        for hit in app.store.search(
            "dizabilitati", word_mode="substring", accent_insensitive=True, source_id=sid
        )
    } == {"dizabilități"}


def test_multilingual_phrase_case_sensitive_acronyms_and_multi_language_sources(app):
    from youtube_investigator.results import ResultRequest, research_results

    sid = index(
        app,
        [
            ("en", "The far right gained seats in the European Parliament"),
            ("en", "Turn right after the European museum"),
            ("fr", "L'extrême droite progresse au Parlement européen"),
            ("ro", "Extrema dreaptă și AI în politică"),
            ("fr", "Mais j'ai vu cette vidéo"),
            ("ro", "Ai zice că aici iar avem airtime"),
            ("en", "Modern AI models and AIs evolve quickly"),
        ],
    )
    # Primary multi-word query + alternatives under match="any" and match="phrase" stay phrases.
    for match in ("any", "phrase"):
        hits = app.store.search(
            "far right",
            alternatives=["extrême droite", "extrema dreaptă"],
            match=match,
            source_id=sid,
        )
        assert {h["start"] for h in hits} == {0, 2, 3}
    ep = app.store.search("European Parliament", match="phrase", source_id=sid)
    assert {h["start"] for h in ep} == {0}

    # Case-sensitive search keeps short acronym "AI" from matching French "j'ai" or Romanian "Ai".
    ai_insensitive = research_results(app.store, ResultRequest(query="AI", source_id=sid))
    assert ai_insensitive["total"] == 4
    assert "warnings" in ai_insensitive and "case_sensitive=true" in ai_insensitive["warnings"][0]
    ai_sensitive = research_results(
        app.store, ResultRequest(query="AI", source_id=sid, case_sensitive=True)
    )
    assert ai_sensitive["total"] == 2 and "warnings" not in ai_sensitive
    assert {row[2] for row in ai_sensitive["items"]} == {3.0, 6.0}
    ai_prefix = app.store.search("AI", word_mode="prefix", case_sensitive=True, source_id=sid)
    assert {h["start"] for h in ai_prefix} == {3.0, 6.0}

    # Multi-language source matches every declared language tag.
    bilingual = app.ingest(
        VIDEO,
        "ARTE mixed",
        segments=[Segment(start=0, end=2, text="Discours sur le parlement")],
        languages=["fr", "pl"],
    )
    assert len(app.store.search("parlement", language="fr", source_id=bilingual.source_id)) == 1
    assert len(app.store.search("parlement", language="pl", source_id=bilingual.source_id)) == 1
    assert len(app.store.search("parlement", language="ro", source_id=bilingual.source_id)) == 0
    assert {
        item.language for item in app.sources.list_languages(source_id=bilingual.source_id)
    } == {
        "fr",
        "pl",
    }
    assert app.sources.indexed_videos([VIDEO], language="pl") == [VIDEO]
