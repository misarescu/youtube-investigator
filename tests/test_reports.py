import asyncio
import csv
import hashlib
import io
import json
import sys
import xml.etree.ElementTree as ET
from contextlib import closing

import pytest
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from pydantic import ValidationError

from youtube_investigator.reports import (
    AuditRequest,
    ExportRequest,
    audit_citations,
    export_evidence,
)
from youtube_investigator.results import save_set


@pytest.fixture
def rows(app):
    source = app.store.ingest(
        "abcdefghijk",
        [
            {"text": "Before", "start": 0, "end": 1},
            {
                "text": '  =1+2,"Țară"\r\n```\r</pre><script>alert()</script>\n![x](https://example.org)',
                "speaker": "\u200b＠command",
                "start": 1.25,
                "end": 3,
            },
            {"text": "After", "start": 1.25, "end": 4},
        ],
        "\t+Synthetic fixture",
    )["source_id"]
    return app.store.transcript(source)


def digest(value):
    return hashlib.sha256(value.encode()).hexdigest()


def test_reports_stdio(app):
    app.ingest("abcdefghijk", "Synthetic fixture", track_id="demo-en")
    key = app.store.search("revenue")[0]["evidence_id"]

    async def run():
        params = StdioServerParameters(
            command=sys.executable,
            args=["server.py"],
            env={"EVIDENCE_DB": str(app.store.path), "YOUTUBE_PROVIDER": "fixture"},
        )
        async with stdio_client(params) as streams, ClientSession(*streams) as session:
            await session.initialize()
            request = {"evidence_ids": [key]}
            denied = await session.call_tool("export_evidence", {"request": request})
            assert denied.isError
            request["confirm"] = True
            export = await session.call_tool("export_evidence", {"request": request})
            assert not export.isError
            assert (
                json.loads(export.structuredContent["content"])[0]["extraction_method"] == "fixture"
            )
            claim = {"text": "Synthetic", "citations": [{"evidence_id": key, "quote": "fictional"}]}
            audit = await session.call_tool("audit_citations", {"request": {"claims": [claim]}})
            assert not audit.isError
            assert audit.structuredContent["counts"] == {"quote_matched": 1}

    asyncio.run(run())


def test_bundle_and_machine_exports(app, rows):
    ids = [row["evidence_id"] for row in rows]
    saved = save_set(app.store, ids, partial=True)

    def export(kind, **kwargs):
        request = ExportRequest(confirm=True, set_id=saved, format=kind, **kwargs)
        result = export_evidence(app.store, request)
        assert result == export_evidence(app.store, request)
        assert result["sha256"] == digest(result["content"])
        assert result["partial"] and result["verification_status"] == "unverified"
        return result

    assert json.loads(export("json")["content"]) == rows
    lines = export("jsonl")["content"]
    assert [json.loads(line) for line in lines.splitlines()] == rows
    result = export("bundle")
    bundle = json.loads(result["content"])
    assert bundle["files"]["evidence.jsonl"] == lines
    assert bundle["manifest"]["sha256"] == {
        name: digest(content) for name, content in bundle["files"].items()
    }
    citations = json.loads(bundle["files"]["citations.json"])
    assert citations == result["citation_map"]
    assert citations[ids[1]]["text_sha256"] == digest(rows[1]["text"])
    assert citations[ids[1]]["timestamp_url"].endswith("&t=1s")
    assert citations[ids[1]]["extracted_at"] == rows[1]["extracted_at"]
    assert export("json", limit=1)["next_offset"] == 1
    last = export("json", offset=1)
    assert json.loads(last["content"]) == rows[1:] and last["next_offset"] is None
    with pytest.raises(ValueError, match="max_bytes"):
        export("bundle", max_bytes=512)
    with pytest.raises(ValueError, match="offset"):
        export("json", offset=3)
    with closing(app.store.connect()) as db, db:
        db.execute("UPDATE result_sets SET expires=0 WHERE id=?", (saved,))
    with pytest.raises(ValueError, match="expired"):
        export("json")


def test_safe_renderers(app, rows):
    item = rows[1]

    def content(kind):
        request = ExportRequest(confirm=True, evidence_ids=[item["evidence_id"]], format=kind)
        return export_evidence(app.store, request)["content"]

    web = content("html")
    assert "default-src 'none'" in web and "<script>" not in web and "&lt;script&gt;" in web
    assert 'href="https://www.youtube.com/watch?v=abcdefghijk&amp;t=1s"' in web
    markdown = content("markdown")
    assert "\n    </pre>" in markdown and "\n    ![x]" in markdown and "\n    ```" in markdown
    (record,) = csv.DictReader(io.StringIO(content("csv"), newline=""))
    for field in ("speaker", "text", "origin"):
        assert record[field] == "'" + item[field]
    graph = ET.fromstring(content("graphml"))
    nodes = graph.findall(".//{*}node")
    assert len(nodes) == 2 and len(graph.findall(".//{*}edge")) == 1
    assert json.loads(nodes[1].find("{*}data").text) == item


def test_permission_selection_and_retention(app, rows):
    ids = [row["evidence_id"] for row in rows]
    for confirm in (False, 1, "true", None):
        with pytest.raises(ValidationError):
            ExportRequest(confirm=confirm, evidence_ids=ids)
    for fields in (
        {},
        {"set_id": "0" * 32, "evidence_ids": ids},
        {"evidence_ids": ids, "path": "target"},
        {"evidence_ids": ids * 34},
    ):
        with pytest.raises(ValidationError):
            ExportRequest(confirm=True, **fields)
    with closing(app.store.connect()) as db, db:
        db.execute(
            "UPDATE sources SET expires_at=? WHERE id=?", ("2000-01-01", rows[0]["source_id"])
        )
    with pytest.raises(ValueError, match="unavailable"):
        export_evidence(app.store, ExportRequest(confirm=True, evidence_ids=ids))
    audit = audit_citations(
        app.store,
        AuditRequest(
            claims=[
                {"text": "Synthetic", "citations": [{"evidence_id": ids[0], "quote": "Before"}]}
            ]
        ),
    )
    assert audit["counts"] == {"unavailable": 1}
    assert "Before" not in str(audit)


def test_citation_checks_are_independent_of_claim_support(app, rows):
    item = rows[1]
    ref = {"evidence_id": item["evidence_id"]}
    exact = {
        **ref,
        "quote": "Țară",
        "start": 1.25,
        "end": 3,
        "source_id": item["source_id"],
        "timestamp_url": item["timestamp_url"],
        "context_before": "Before",
        "context_after": "After",
    }
    wrong = {
        **ref,
        "quote": "țară",
        "start": 1,
        "end": 4,
        "source_id": "0" * 64,
        "timestamp_url": "https://example.org",
        "context_before": "After",
        "context_after": "Before",
    }
    report = AuditRequest(
        claims=[
            {"text": "Unrelated assertion", "citations": citations}
            for citations in (
                [],
                [ref],
                [exact],
                [exact, wrong],
                [{"evidence_id": "0" * 64 + ":1"}],
            )
        ]
    )
    result = audit_citations(app.store, report)
    assert (
        result["verification_status"] == "unverified" and result["claim_support"] == "not_assessed"
    )
    assert result["counts"] == dict.fromkeys(
        ["uncited", "unverifiable", "quote_matched", "mismatch", "unavailable"], 1
    )
    assert set(result["claims"][3]["citations"][1]["mismatches"]) == set(wrong) - {"evidence_id"}
    with pytest.raises(ValidationError):
        AuditRequest(claims=[{"text": "Synthetic", "citations": [ref] * 10}] * 11)
