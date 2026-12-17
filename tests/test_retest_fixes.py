"""Regression tests for the v1.0 retest findings (shared contract with the Rust runtime)."""

import asyncio
import importlib.util
import json
from pathlib import Path

import pytest
from mcp.shared.memory import create_connected_server_and_client_session

from youtube_investigator.cli import COMMAND_HELP, parser
from youtube_investigator.config import Settings
from youtube_investigator.evidence import Segment
from youtube_investigator.mcp_server import create_server
from youtube_investigator.parsers import parse_document

ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "tests" / "fixtures" / "raw_panel"
ROMANIAN = [
    Segment(start=0.0, end=3.0, text="Bugetul primăriei și asistenți"),
    Segment(start=3.0, end=6.0, text="Primarii discută despre AI"),
    Segment(start=6.0, end=9.0, text="J'ai un avis sur ai et primarie"),
]


def _fixture_script():
    spec = importlib.util.spec_from_file_location(
        "raw_panel", ROOT / "scripts/raw_panel_fixtures.py"
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@pytest.mark.parametrize("source", sorted(FIXTURES.glob("*.txt")), ids=lambda p: p.stem)
def test_raw_panel_fixtures_match_goldens(source):
    expected = source.with_suffix(".expected.json").read_text(encoding="utf-8")
    assert _fixture_script().render(source) == expected


def test_singular_spoken_label_keeps_leading_s():
    rows, _ = parse_document(b"0:011 secondsoup is hot\n0:05 next\n", "txt")
    assert [r.text for r in rows] == ["soup is hot", "next"]
    raw = "Transcript\n2:59\nsoucieux de\n3:013 minutes, 1 secondson image. la suite\n3:10 fin\n"
    rows, _ = parse_document(raw.encode(), "txt")
    assert [(r.start, r.end, r.text) for r in rows] == [
        (179.0, 181.0, "soucieux de"),
        (181.0, 190.0, "son image. la suite"),
        (190.0, 191.0, "fin"),
    ]


def test_romanian_search_stays_accent_sensitive_by_default(app):
    app.ingest("abcdefghijk", "Synthetic Romanian", segments=ROMANIAN)
    default = app.store.search("primărie", word_mode="romanian")
    folded = app.store.search("primărie", word_mode="romanian", accent_insensitive=True)
    assert [r["start"] for r in default] == [0.0]
    assert sorted(r["start"] for r in folded) == [0.0, 3.0, 6.0]


def test_invalid_evidence_id_error_names_the_field_and_format(app):
    for bad in ("nope", "abc:", "abc:x1"):
        with pytest.raises(
            ValueError, match=r"Invalid evidence_id: expected source_id:ordinal \(64 hex"
        ):
            app.store.lookup(bad)
    with pytest.raises(ValueError, match="Invalid evidence_id"):
        app.store.resolve(["nope"])


def _session_calls(app, calls, **settings):
    for key, value in settings.items():
        setattr(app.store.settings, key, value)

    async def run():
        async with create_connected_server_and_client_session(create_server(app)) as session:
            return [await session.call_tool(name, args) for name, args in calls]

    return asyncio.run(run())


def test_list_sources_summary_view_and_start_investigation_wrapper(app):
    app.ingest("abcdefghijk", "Synthetic fixture", track_id="demo-en")
    full, slim, top, wrapped = _session_calls(
        app,
        [
            ("list_sources", {}),
            ("list_sources", {"view": "summary"}),
            ("start_investigation", {"queries": ["revenue"]}),
            ("start_investigation", {"request": {"queries": ["revenue"]}}),
        ],
    )
    (row,) = slim.structuredContent["result"]
    assert list(row) == [
        "source_id",
        "video_id",
        "title",
        "channel",
        "language",
        "languages",
        "segments",
    ]
    source = full.structuredContent["result"][0]
    assert row == {key: source[key] for key in row}
    assert len(json.dumps(row)) < len(json.dumps(source))
    assert not top.isError and not wrapped.isError
    assert wrapped.structuredContent["queries"] == top.structuredContent["queries"]


def test_text_content_compact_default_and_pretty_v013_layout(app):
    assert Settings().mcp_text_content == "compact"
    app.ingest("abcdefghijk", "Synthetic Romanian", segments=ROMANIAN)
    compact, empty = _session_calls(
        app,
        [
            (
                "find_evidence",
                {"query": "primărie", "word_mode": "romanian", "accent_insensitive": True},
            ),
            ("find_evidence", {"query": "zzzzzz"}),
        ],
    )
    assert len(compact.content) == 1 and "\n" not in compact.content[0].text
    assert json.loads(compact.content[0].text) == compact.structuredContent
    assert json.loads(empty.content[0].text) == {"result": []}
    pretty, pretty_empty = _session_calls(
        app,
        [
            (
                "find_evidence",
                {"query": "primărie", "word_mode": "romanian", "accent_insensitive": True},
            ),
            ("find_evidence", {"query": "zzzzzz"}),
        ],
        mcp_text_content="pretty",
    )
    rows = pretty.structuredContent["result"]
    assert len(pretty.content) == len(rows) == 3
    assert [json.loads(block.text) for block in pretty.content] == rows
    assert pretty_empty.content == []


def test_every_cli_subcommand_has_a_description():
    commands = next(a for a in parser()._actions if a.dest == "command")
    assert set(commands.choices) <= set(COMMAND_HELP)
    for name, sub in commands.choices.items():
        assert sub.description == COMMAND_HELP[name]
    assert all(action.help for action in commands._choices_actions)
