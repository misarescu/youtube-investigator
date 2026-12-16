"""In-memory evidence exports and mechanical citation checks."""

import csv
import hashlib
import html
import io
import json
import sqlite3
import unicodedata
import xml.etree.ElementTree as ET
from collections import Counter
from contextlib import closing
from typing import Annotated, Literal

from pydantic import BaseModel, ConfigDict, Field, StrictBool, model_validator

from . import sources
from .evidence import Limit, Offset, SourceId, source_url
from .results import Citation, SetId, load_set, size
from .storage import Store


class _Input(BaseModel):
    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True, allow_inf_nan=False)


class ExportRequest(_Input):
    confirm: StrictBool = Field(description="Confirm permission to export the selected evidence.")
    set_id: SetId | None = None
    evidence_ids: list[Citation] | None = Field(None, min_length=1, max_length=100)
    format: Literal["json", "jsonl", "csv", "markdown", "html", "graphml", "bundle"] = "json"
    limit: Limit = 100
    offset: Offset = 0
    max_bytes: int = Field(2097152, ge=512, le=2097152)

    @model_validator(mode="after")
    def selection(self):
        if not self.confirm:
            raise ValueError("Confirm permission to export with confirm=true")
        if (self.set_id is None) == (self.evidence_ids is None):
            raise ValueError("Supply exactly one of set_id or evidence_ids")
        return self


_Text = Annotated[str, Field(min_length=1, max_length=20000, pattern=r"\S")]
_Time = Annotated[float, Field(strict=True, ge=0, le=1e9)]


class ReportCitation(_Input):
    evidence_id: Citation
    source_id: SourceId | None = None
    quote: _Text | None = None
    start: _Time | None = None
    end: _Time | None = None
    timestamp_url: str | None = Field(None, max_length=2048)
    context_before: _Text | None = Field(None, description="Excerpt of preceding cue.")
    context_after: _Text | None = Field(None, description="Excerpt of following cue.")


class ReportClaim(_Input):
    text: _Text
    citations: list[ReportCitation] = Field(default_factory=list, max_length=10)


class AuditRequest(_Input):
    claims: list[ReportClaim] = Field(min_length=1, max_length=100)

    @model_validator(mode="after")
    def budget(self):
        if sum(len(claim.citations) for claim in self.claims) > 100:
            raise ValueError("Audit at most 100 citations per request")
        return self


def _json(value: object) -> str:
    return json.dumps(
        value, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False
    )


def _digest(content: str) -> str:
    return hashlib.sha256(content.encode()).hexdigest()


def _cell(value: object) -> str:
    if not isinstance(value, str):
        return "" if value is None else _json(value)
    for char in value:
        if char in "\t\r\n" or unicodedata.normalize("NFKC", char) in ("=", "+", "-", "@"):
            return "'" + value
        if not char.isspace() and not unicodedata.category(char).startswith("C"):
            break
    return value


def _csv(rows: list[dict]) -> str:
    stream = io.StringIO(newline="")
    writer = csv.writer(stream, quoting=csv.QUOTE_ALL)
    keys = sorted(rows[0])
    writer.writerow(keys)
    for row in rows:
        writer.writerow(_cell(row[key]) for key in keys)
    return stream.getvalue()


def _graph(rows: list[dict]) -> str:
    root = ET.Element("graphml", xmlns="http://graphml.graphdrawing.org/xmlns")
    ET.SubElement(
        root, "key", {"id": "record", "for": "node", "attr.name": "record", "attr.type": "string"}
    )
    graph = ET.SubElement(root, "graph", edgedefault="directed")
    for source in dict.fromkeys(row["source_id"] for row in rows):
        node = ET.SubElement(graph, "node", id="s" + source)
        ET.SubElement(node, "data", key="record").text = _json({"source_id": source})
    for index, row in enumerate(rows):
        key = f"p{index}"
        node = ET.SubElement(graph, "node", id=key)
        ET.SubElement(node, "data", key="record").text = json.dumps(row, sort_keys=True)
    for index, row in enumerate(rows):
        ET.SubElement(graph, "edge", source="s" + row["source_id"], target=f"p{index}")
    return ET.tostring(root, encoding="unicode")


def _report(rows: list[dict], web: bool) -> str:
    title = "Unverified evidence"
    if web:
        output = [
            '<!doctype html><html lang="en"><meta charset="utf-8">',
            "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; base-uri 'none'\">",
            f"<title>{title}</title><body><h1>{title}</h1>",
        ]
    else:
        output = [f"# {title}\n"]
    for row in rows:
        heading = f"{row['evidence_id']} ({row['start']}–{row['end']} s)"
        url = row["timestamp_url"]
        details = _json({key: value for key, value in row.items() if key != "text"})
        if web:
            output.append(
                f'<h2><a href="{html.escape(url)}">{heading}</a></h2>'
                f"<pre>{html.escape(row['text'])}</pre><pre>{html.escape(details)}</pre>"
            )
        else:
            literal = (row["text"] + "\n\n" + details).replace("\r\n", "\n").replace("\r", "\n")
            output.append(f"## [{heading}]({url})\n\n    " + literal.replace("\n", "\n    ") + "\n")
    if web:
        output.append("</body></html>")
    return "\n".join(output)


def _render(rows: list[dict], meta: dict) -> str:
    kind = meta["format"]
    if kind == "json":
        return _json(rows)
    if kind == "csv":
        return _csv(rows)
    if kind == "graphml":
        return _graph(rows)
    if kind in {"markdown", "html"}:
        return _report(rows, kind == "html")
    lines = "".join(_json(row) + "\n" for row in rows)
    if kind == "jsonl":
        return lines
    files = {"evidence.jsonl": lines, "citations.json": _json(meta["citation_map"])}
    manifest = {
        "schema": 1,
        **{key: value for key, value in meta.items() if key != "citation_map"},
        "sha256": {name: _digest(content) for name, content in files.items()},
    }
    return _json({"manifest": manifest, "files": files})


def export_evidence(store: Store, request: ExportRequest) -> dict:
    """Return one complete page. Never truncate a citation to meet a byte limit."""
    if request.set_id:
        ids, partial = load_set(store, request.set_id)
    else:
        ids, partial = list(dict.fromkeys(request.evidence_ids or [])), False
    page = ids[request.offset : request.offset + request.limit]
    if not page:
        raise ValueError("No evidence to export at this offset")
    rows = store.resolve(page)
    end = request.offset + len(rows)
    meta = {
        "format": request.format,
        "count": len(rows),
        "offset": request.offset,
        "total": len(ids),
        "next_offset": end if end < len(ids) else None,
        "partial": partial,
        "verification_status": "unverified",
        "citation_map": {
            row["evidence_id"]: {
                "index": index,
                **{
                    field: row[field]
                    for field in (
                        "source_id",
                        "video_id",
                        "start",
                        "end",
                        "timestamp_url",
                        "extracted_at",
                    )
                },
                "text_sha256": _digest(row["text"]),
            }
            for index, row in enumerate(rows)
        },
    }
    content = _render(rows, meta)
    result = {**meta, "content": content, "sha256": _digest(content)}
    if size(result) > request.max_bytes:
        raise ValueError("Export exceeds max_bytes. Reduce limit or raise the byte budget")
    return result


def _audit_one(db: sqlite3.Connection, stamp: str, citation: ReportCitation) -> dict:
    source, ordinal = citation.evidence_id.split(":")
    number = int(ordinal)
    cues = {
        row["ordinal"]: row
        for row in db.execute(
            """SELECT p.ordinal,p.start,p.end,p.text,p.source_id,s.video
               FROM passages p JOIN sources s ON s.id=p.source_id
               WHERE p.source_id=? AND p.ordinal BETWEEN ? AND ? AND """
            + sources.ACTIVE,
            (source, number - 1, number + 1, stamp),
        )
    }
    result = {"evidence_id": citation.evidence_id}
    if number not in cues:
        return {**result, "status": "unavailable", "mismatches": []}
    row = dict(cues[number])
    row["timestamp_url"] = f"{source_url(row['video'])}&t={int(row['start'])}s"
    checks = {
        field: getattr(citation, field) == row[field]
        for field in ("source_id", "start", "end", "timestamp_url")
        if getattr(citation, field) is not None
    }
    if citation.quote is not None:
        checks["quote"] = citation.quote in row["text"]
    for field, neighbor in (("context_before", number - 1), ("context_after", number + 1)):
        excerpt = getattr(citation, field)
        if excerpt is not None:
            checks[field] = neighbor in cues and excerpt in cues[neighbor]["text"]
    mismatches = [field for field, matched in checks.items() if not matched]
    status = "quote_matched" if citation.quote is not None else "unverifiable"
    return {
        **result,
        "status": "mismatch" if mismatches else status,
        "checked": list(checks),
        "mismatches": mismatches,
    }


def audit_citations(store: Store, request: AuditRequest) -> dict:
    """Compare references to one active snapshot. Never infer support for claim text."""
    claims = []
    with closing(store.connect()) as db:
        db.execute("BEGIN")
        stamp = sources.read_snapshot(db, None)
        for index, claim in enumerate(request.claims):
            citations = [_audit_one(db, stamp, item) for item in claim.citations]
            statuses = {item["status"] for item in citations}
            status = next(
                (
                    s
                    for s in ("unavailable", "mismatch", "unverifiable", "quote_matched")
                    if s in statuses
                ),
                "uncited",
            )
            claims.append({"index": index, "status": status, "citations": citations})
    return {
        "claims": claims,
        "counts": dict(Counter(item["status"] for item in claims)),
        "verification_status": "unverified",
        "claim_support": "not_assessed",
    }
