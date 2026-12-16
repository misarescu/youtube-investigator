import asyncio
import json
import os
import subprocess
import sys
from datetime import datetime, timedelta
from pathlib import Path

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

ROOT = Path(__file__).resolve().parents[1]


def test_export_is_deterministic_and_isolated(tmp_path):
    command = [sys.executable, str(ROOT / "scripts/contracts.py")]
    first = subprocess.check_output(command, cwd=tmp_path)
    operator_db = tmp_path / "operator.sqlite3"
    second = subprocess.check_output(
        command,
        cwd=tmp_path,
        env=dict(
            os.environ,
            MCP_PROFILE="essential",
            MAX_SEGMENTS="1",
            EVIDENCE_DB=str(operator_db),
            YOUTUBE_PROVIDER="youtube",
        ),
    )
    assert first == second
    assert not operator_db.exists()
    contract = json.loads(first)
    assert contract["profile"] == "complete"
    assert {"Evidence", "Segment", "Provenance", "Source", "Receipt", "Chapter"} <= set(
        contract["models"]
    )
    assert (
        contract["models"]["Evidence"]["properties"]["verification_status"]["const"] == "unverified"
    )


def test_stdio_contract(tmp_path):
    golden = json.loads((ROOT / "contracts/v3.json").read_text(encoding="utf-8"))
    contract = json.loads(
        subprocess.check_output([sys.executable, str(ROOT / "scripts/contracts.py")])
    )
    assert golden["contract_version"] == contract["contract_version"] == 3
    assert golden["provider"] == "fixture"
    params = StdioServerParameters(
        command=sys.executable,
        args=[str(ROOT / "server.py")],
        env={
            "YOUTUBE_PROVIDER": "fixture",
            "EVIDENCE_DB": str(tmp_path / "replay.sqlite3"),
            "MCP_PROFILE": "complete",
        },
    )

    async def replay():
        async with stdio_client(params) as (read, write), ClientSession(read, write) as session:
            await session.initialize()
            advertised = (await session.list_tools()).tools
            assert contract["tools"] == {
                tool.name: {"inputSchema": tool.inputSchema, "outputSchema": tool.outputSchema}
                for tool in advertised
            }
            stamps = {}
            for case in golden["calls"]:
                reply = await session.call_tool(case["name"], case["arguments"])
                assert reply.isError is case["isError"], reply.content
                actual = reply.structuredContent
                expected = case["structuredContent"]
                if case["name"] == "get_source":
                    stamp = actual["added"]
                    assert datetime.fromisoformat(stamp).utcoffset() == timedelta(0)
                    stamps[actual["source_id"]] = (stamp, expected["added"])
                if actual is not None:
                    for row in actual.get("result", [actual]):
                        for field in ("added", "extracted_at"):
                            if field in row:
                                stamp, recorded = stamps[row["source_id"]]
                                assert row[field] == stamp
                                row[field] = recorded
                assert actual == expected, case["name"]

    asyncio.run(replay())
