import asyncio
import sys
from contextlib import closing

import pytest
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

from youtube_investigator.results import ResultRequest, research_results, size


def test_sets_budget_order_and_retention(app):
    store = app.store
    source = store.ingest(
        "abcdefghijk",
        [
            {"text": f"synthetic test {index}", "start": index, "end": index + 1}
            for index in range(120)
        ],
        "Synthetic fixture",
    )["source_id"]

    def fetch(**values):
        return research_results(store, ResultRequest(**values))

    compact = fetch(query="synthetic", save=True, limit=20)
    saved = compact["set_id"]
    assert compact["partial"] and compact["truncated"] and compact["total"] == 100
    assert compact["videos"] == ["abcdefghijk"]
    assert compact["columns"] == ["source_index", "ordinal", "start", "end", "text", "url"]
    assert compact["items"][0][5].startswith("https://youtu.be/abcdefghijk?t=")
    full = fetch(set_id=saved, format="full")
    assert full["items"] == store.search("synthetic")
    assert size(compact) < 0.3 * size(full)
    assert [compact["sources"][row[0]] + ":" + str(row[1]) for row in compact["items"]] == [
        item["evidence_id"] for item in full["items"]
    ]
    limited = fetch(set_id=saved, max_tokens=128)
    assert size(limited) <= 512 and 0 < limited["next_offset"] < 20
    ids = [row["evidence_id"] for row in full["items"]]
    subset = fetch(evidence_ids=ids, save=True)["set_id"]
    for operation, count, expected_partial in (
        ("union", 100, True),
        ("intersection", 20, False),
        ("exclude", 80, True),
    ):
        result = fetch(set_id=saved, other_id=subset, operation=operation, group_by="video_id")
        assert result["total"] == count
        assert result["groups"] == [("abcdefghijk", count)]
        assert result["partial"] is expected_partial
        assert (result["next_offset"] is not None) is expected_partial
        assert result["truncated"] is True
    # Last page of a set has partial=False when next_offset is None.
    last_page = fetch(set_id=saved, limit=20, offset=80)
    assert last_page["next_offset"] is None and last_page["partial"] is False
    # Empty query raises friendly ValueError.
    with pytest.raises(ValueError, match="cannot be empty"):
        fetch(query="")
    with closing(store.connect()) as db, db:
        db.execute("UPDATE result_sets SET expires=0 WHERE id=?", (subset,))
    with pytest.raises(ValueError, match="expired"):
        fetch(set_id=subset)
    app.sources.delete(source, True)
    with pytest.raises(ValueError, match="unavailable"):
        fetch(set_id=saved)


def test_essential_stdio(app):
    app.ingest("abcdefghijk", "Synthetic fixture", track_id="demo-en")

    async def run():
        params = StdioServerParameters(
            command=sys.executable,
            args=["server.py"],
            env={
                "EVIDENCE_DB": str(app.store.path),
                "YOUTUBE_PROVIDER": "fixture",
                "MCP_PROFILE": "essential",
            },
        )
        async with stdio_client(params) as (read, write), ClientSession(read, write) as session:
            await session.initialize()
            tools = {tool.name for tool in (await session.list_tools()).tools}
            assert "delete_source" not in tools and len(tools) <= 8
            result = await session.call_tool(
                "research_results", {"request": {"query": "revenue", "save": True}}
            )
            assert not result.isError, result.content
            assert result.structuredContent["items"][0][2] == 12
            assert result.structuredContent["items"][0][5] == "https://youtu.be/abcdefghijk?t=12"

    asyncio.run(run())


@pytest.mark.parametrize("mode", ["omit", "compact"])
def test_mcp_text_content_modes(app, mode):
    app.ingest("abcdefghijk", "Synthetic fixture", track_id="demo-en")

    async def run():
        params = StdioServerParameters(
            command=sys.executable,
            args=["server.py"],
            env={
                "EVIDENCE_DB": str(app.store.path),
                "YOUTUBE_PROVIDER": "fixture",
                "MCP_TEXT_CONTENT": mode,
            },
        )
        async with stdio_client(params) as (read, write), ClientSession(read, write) as session:
            await session.initialize()
            result = await session.call_tool("research_results", {"request": {"query": "revenue"}})
            assert not result.isError, result.content
            assert result.structuredContent["total"] == 1
            if mode == "omit":
                assert result.content == []
            else:
                assert len(result.content) == 1 and "\n" not in result.content[0].text
            empty = await session.call_tool("find_evidence", {"query": ""})
            assert empty.isError and "cannot be empty" in empty.content[0].text
            assert "string_too_short" not in empty.content[0].text

    asyncio.run(run())
