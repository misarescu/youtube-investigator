"""Append-only interpretations, sourced graph edges and independent review history."""

import json
from contextlib import closing
from typing import Annotated, Literal
from uuid import uuid4

from pydantic import AwareDatetime, BaseModel, ConfigDict, Field, model_validator

from . import sources
from .evidence import Limit, Offset
from .results import Citation, SetId
from .storage import Store

SCHEMA = (
    """CREATE TABLE findings(
        id TEXT PRIMARY KEY, actor TEXT NOT NULL, created TEXT NOT NULL,
        kind TEXT NOT NULL, subject TEXT, object TEXT, payload TEXT NOT NULL)""",
    "CREATE INDEX by_subject ON findings(subject)",
    "CREATE INDEX by_object ON findings(object)",
    """CREATE TABLE finding_refs(
        finding TEXT REFERENCES findings(id) ON DELETE CASCADE,
        source_id TEXT NOT NULL REFERENCES sources(id),ordinal INTEGER NOT NULL,
        PRIMARY KEY(finding,source_id,ordinal))""",
    "CREATE INDEX findings_by_source ON finding_refs(source_id,ordinal)",
    """CREATE TRIGGER remove_derived BEFORE DELETE ON sources BEGIN
        DELETE FROM findings WHERE id IN (SELECT finding FROM finding_refs WHERE source_id=old.id);
        END""",
    """CREATE TABLE reviews(
        seq INTEGER PRIMARY KEY, finding TEXT NOT NULL REFERENCES findings(id) ON DELETE CASCADE,
        actor TEXT NOT NULL, created TEXT NOT NULL, axis TEXT NOT NULL, verdict TEXT NOT NULL, reason TEXT NOT NULL)""",
    "CREATE INDEX review_history ON reviews(finding,seq)",
)
ACTIVE = """NOT EXISTS (SELECT 1 FROM finding_refs r JOIN sources s ON s.id=r.source_id
    WHERE r.finding=f.id AND s.expires_at IS NOT NULL AND s.expires_at<=?)"""
Label = Annotated[str, Field(min_length=1, max_length=256, pattern=r"\S")]
Kind = Literal[
    "claim",
    "hypothesis",
    "annotation",
    "relationship",
    "entity",
    "event",
    "speaker",
    "translation",
    "conflict",
    "duplicate",
]


class Finding(BaseModel):
    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True)
    kind: Kind
    statement: str = Field(min_length=1, max_length=4096, pattern=r"\S")
    evidence_ids: list[Citation] = Field(min_length=1, max_length=20)
    model: Label
    method: Label
    version: Label
    subject: Label | None = None
    relation: Label | None = None
    object: Label | None = None
    speaker: Label | None = None
    recorded_at: AwareDatetime | None = None
    event_at: AwareDatetime | None = None
    qualification: Label | None = None
    speech: Literal["direct", "reported", "opinion", "prediction"] | None = None

    @model_validator(mode="after")
    def check_edge(self):
        if len(set(self.evidence_ids)) != len(self.evidence_ids):
            raise ValueError("Duplicate evidence reference")
        if (self.kind == "relationship" or self.relation or self.object) and not (
            self.subject and self.relation and self.object
        ):
            raise ValueError(
                "Edges need subject, relation and object; use explicit entity identifiers"
            )
        return self


class Review(BaseModel):
    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True)
    finding_id: SetId
    axis: Literal["authenticity", "quotation", "attribution", "corroboration", "context"]
    verdict: Literal["supported", "disputed", "uncertain", "withdrawn"]
    reason: str = Field(min_length=1, max_length=1024, pattern=r"\S")


class FindingQuery(BaseModel):
    model_config = ConfigDict(extra="forbid")
    finding_id: SetId | None = None
    evidence_id: Citation | None = None
    entity: Label | None = None
    kind: Kind | None = None
    limit: Limit = 20
    offset: Offset = 0
    reviews_limit: int = Field(5, ge=1, le=20)
    reviews_offset: Offset = 0


def submit_finding(store: Store, request: Finding, actor: str) -> dict:
    key = uuid4().hex
    with closing(store.connect()) as db, db:
        db.execute("BEGIN IMMEDIATE")
        stamp = sources.now().isoformat(timespec="microseconds")
        db.execute(
            "INSERT INTO findings VALUES(?,?,?,?,?,?,?)",
            (
                key,
                actor,
                stamp,
                request.kind,
                request.subject,
                request.object,
                request.model_dump_json(),
            ),
        )
        for citation in request.evidence_ids:
            source, ordinal = citation.split(":")
            if not db.execute(
                """INSERT INTO finding_refs
                SELECT ?,p.source_id,p.ordinal FROM passages p JOIN sources s ON p.source_id=s.id
                WHERE p.source_id=? AND p.ordinal=? AND """
                + sources.ACTIVE,
                (key, source, int(ordinal), stamp),
            ).rowcount:
                raise ValueError("Citation unavailable or expired")
    return {
        "finding_id": key,
        "actor": actor,
        "created": stamp,
        "verification_status": "unverified",
    }


def review_finding(store: Store, request: Review, actor: str) -> dict:
    with closing(store.connect()) as db, db:
        db.execute("BEGIN IMMEDIATE")
        stamp = sources.now().isoformat(timespec="microseconds")
        row = db.execute(
            "SELECT actor FROM findings f WHERE f.id=? AND " + ACTIVE, (request.finding_id, stamp)
        ).fetchone()
        if not row:
            raise ValueError("Finding unavailable")
        if row["actor"] == actor:
            raise ValueError("An independent reviewer is required")
        audit = db.execute(
            """INSERT INTO reviews(finding,actor,created,axis,verdict,reason)
            VALUES(?,?,?,?,?,?)""",
            (request.finding_id, actor, stamp, request.axis, request.verdict, request.reason),
        )
        return {
            "finding_id": request.finding_id,
            "review": audit.lastrowid,
            "actor": actor,
            "created": stamp,
            "verification_status": "unverified",
        }


def findings(store: Store, request: FindingQuery) -> dict:
    clauses = [ACTIVE]
    params = [sources.now().isoformat(timespec="microseconds")]
    if request.finding_id:
        clauses.append("f.id=?")
        params.append(request.finding_id)
    if request.kind:
        clauses.append("f.kind=?")
        params.append(request.kind)
    if request.entity:
        clauses.append("(f.subject=? OR f.object=?)")
        params.extend([request.entity, request.entity])
    if request.evidence_id:
        source, ordinal = request.evidence_id.split(":")
        clauses.append(
            "EXISTS (SELECT 1 FROM finding_refs r WHERE r.finding=f.id AND r.source_id=? AND r.ordinal=?)"
        )
        params.extend([source, int(ordinal)])
    items = []
    with closing(store.connect()) as db:
        db.execute("BEGIN")
        for key, actor, created, payload in db.execute(
            "SELECT id,actor,created,payload FROM findings f WHERE "
            + " AND ".join(clauses)
            + " ORDER BY created DESC,id LIMIT ? OFFSET ?",
            (*params, request.limit, request.offset),
        ):
            reviews = db.execute(
                """SELECT seq,actor,created,axis,verdict,reason FROM reviews
                WHERE finding=? ORDER BY seq DESC LIMIT ? OFFSET ?""",
                (key, request.reviews_limit, request.reviews_offset),
            ).fetchall()
            items.append(
                {
                    "finding_id": key,
                    "actor": actor,
                    "created": created,
                    "finding": json.loads(payload),
                    "reviews": [dict(row) for row in reviews],
                }
            )
    return {"items": items, "verification_status": "unverified"}
