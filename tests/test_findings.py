from contextlib import closing

import pytest

from youtube_investigator.findings import (
    Finding,
    FindingQuery,
    Review,
    findings,
    review_finding,
    submit_finding,
)


def test_independent_reviews_and_expiry(app):
    store = app.store
    ids = [
        app.ingest("abcdefghijk", origin, track_id="demo-en").source_id + ":1"
        for origin in ("synthetic 1", "synthetic 2")
    ]
    data = {
        "kind": "relationship",
        "statement": "not verified",
        "model": "offline",
        "method": "manual",
        "version": "1",
        "subject": "a",
        "relation": "mentions",
        "object": "b",
    }
    with pytest.raises(ValueError, match="unavailable"):
        submit_finding(store, Finding(**data, evidence_ids=[ids[0], ids[1] + "9"]), "writer")
    assert not findings(store, FindingQuery())["items"]
    key = submit_finding(store, Finding(**data, evidence_ids=ids), "writer")["finding_id"]
    review = Review(finding_id=key, axis="context", verdict="supported", reason="synthetic test")
    with pytest.raises(ValueError, match="independent"):
        review_finding(store, review, "writer")
    review_finding(store, review, "reviewer")
    review_finding(store, review.model_copy(update={"verdict": "withdrawn"}), "reviewer")
    records = findings(store, FindingQuery(evidence_id=ids[1], entity="b"))["items"]
    assert [row["verdict"] for row in records[0]["reviews"]] == ["withdrawn", "supported"]
    assert store.lookup(ids[0])["verification_status"] == "unverified"
    with closing(store.connect()) as db, db:
        db.execute("UPDATE sources SET expires_at='' WHERE id=?", (ids[0][:64],))
    assert not findings(store, FindingQuery(entity="a"))["items"]
    with pytest.raises(ValueError, match="unavailable"):
        review_finding(store, review, "reviewer")
    app.sources.expire(False)
    with closing(store.connect()) as db:
        for name in ("reviews", "findings", "finding_refs"):
            assert db.execute(f"SELECT count(*) FROM {name}").fetchone()[0] == 0
