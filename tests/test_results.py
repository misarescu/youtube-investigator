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
    assert compact["partial"] and compact["total"] == 100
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
    for operation, count in (("union", 100), ("intersection", 20), ("exclude", 80)):
        result = fetch(set_id=saved, other_id=subset, operation=operation, group_by="video_id")
        assert result["total"] == count
        assert result["groups"] == [("abcdefghijk", count)]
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

    asyncio.run(run())
