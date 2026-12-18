use std::collections::HashSet;

use rusqlite::params_from_iter;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::datetime::parse_rfc3339;
use crate::db::{Store, check_actor_limit};
use crate::error::{EVIDENCE_ID_ERROR, Error, Result};
use crate::evidence::{Citation, set_id_re, validate_limit, validate_offset};
use crate::sources;

/// A finding is hidden once any source it cites has expired, whether it cites
/// a passage or a frame of it. Binds the read time once.
pub const ACTIVE: &str = "NOT EXISTS (SELECT 1 FROM (SELECT r.source_id FROM finding_refs r \
    WHERE r.finding=f.id UNION ALL SELECT k.source_id FROM finding_frames k WHERE k.finding=f.id) c \
    JOIN sources s ON s.id=c.source_id WHERE s.expires_at IS NOT NULL AND s.expires_at<=?)";

const KINDS: &[&str] = &[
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
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub kind: String,
    pub statement: String,
    pub evidence_ids: Vec<String>,
    pub model: String,
    pub method: String,
    pub version: String,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub relation: Option<String>,
    #[serde(default)]
    pub object: Option<String>,
    #[serde(default)]
    pub speaker: Option<String>,
    #[serde(default)]
    pub recorded_at: Option<String>,
    #[serde(default)]
    pub event_at: Option<String>,
    #[serde(default)]
    pub qualification: Option<String>,
    #[serde(default)]
    pub speech: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub finding_id: String,
    pub axis: String,
    pub verdict: String,
    pub reason: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindingQuery {
    #[serde(default)]
    pub finding_id: Option<String>,
    #[serde(default)]
    pub evidence_id: Option<String>,
    #[serde(default)]
    pub entity: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default)]
    pub offset: i64,
    #[serde(default = "default_rev_limit")]
    pub reviews_limit: i64,
    #[serde(default)]
    pub reviews_offset: i64,
}

fn default_limit() -> i64 {
    20
}
fn default_rev_limit() -> i64 {
    5
}

fn validate_label(s: &str, max: usize) -> Result<()> {
    let n = s.chars().count();
    if n == 0 || n > max || s.trim().is_empty() {
        return Err(Error::validation("Invalid label"));
    }
    Ok(())
}

pub fn submit_finding(store: &Store, req: Finding, actor: &str) -> Result<Value> {
    if !KINDS.contains(&req.kind.as_str()) {
        return Err(Error::validation("Invalid finding kind"));
    }
    validate_label(&req.statement, 4096)?;
    validate_label(&req.model, 256)?;
    validate_label(&req.method, 256)?;
    validate_label(&req.version, 256)?;
    if req.evidence_ids.is_empty() || req.evidence_ids.len() > 20 {
        return Err(Error::validation("Expected 1–20 evidence_ids"));
    }
    let mut seen = HashSet::new();
    for cid in &req.evidence_ids {
        // A passage or a frame, each in its canonical form.
        if Citation::parse(cid).is_none() {
            return Err(Error::validation(EVIDENCE_ID_ERROR));
        }
        if !seen.insert(cid.as_str()) {
            return Err(Error::validation("Duplicate evidence reference"));
        }
    }
    for opt in [&req.subject, &req.relation, &req.object, &req.speaker, &req.qualification] {
        if let Some(s) = opt {
            validate_label(s, 256)?;
        }
    }
    if let Some(ref sp) = req.speech {
        if !matches!(sp.as_str(), "direct" | "reported" | "opinion" | "prediction") {
            return Err(Error::validation("Invalid speech kind"));
        }
    }
    for dt_opt in [&req.recorded_at, &req.event_at] {
        if let Some(dt) = dt_opt {
            parse_rfc3339(dt)
                .ok_or_else(|| Error::validation("Expected RFC3339 datetime with timezone"))?;
        }
    }
    if (req.kind == "relationship" || req.relation.is_some() || req.object.is_some())
        && !(req.subject.is_some() && req.relation.is_some() && req.object.is_some())
    {
        return Err(Error::validation(
            "Edges need subject, relation and object; use explicit entity identifiers",
        ));
    }

    let key = Uuid::new_v4().simple().to_string();
    let payload = serde_json::to_string(&req).map_err(|e| Error::runtime(e.to_string()))?;
    let db = store.connect()?;
    db.execute_batch("BEGIN IMMEDIATE")?;
    let res = (|| -> Result<Value> {
        check_actor_limit(
            &db,
            "SELECT 1 FROM findings WHERE actor=?",
            actor,
            "MAX_FINDINGS_PER_ACTOR",
            store.settings.max_findings_per_actor,
        )?;
        let stamp = sources::iso_micros(sources::now_utc());
        db.execute(
            "INSERT INTO findings VALUES(?,?,?,?,?,?,?)",
            rusqlite::params![
                &key,
                actor,
                &stamp,
                &req.kind,
                &req.subject,
                &req.object,
                &payload
            ],
        )?;
        let citations = {
            let lookup_sql = format!(
                "SELECT p.start,p.text FROM passages p JOIN sources s ON p.source_id=s.id \
                 WHERE p.source_id=? AND p.ordinal=? AND {}",
                sources::ACTIVE
            );
            let mut lookup_stmt = db.prepare(&lookup_sql)?;
            let mut ref_stmt = db.prepare("INSERT INTO finding_refs VALUES(?,?,?)")?;
            let frame_sql = format!(
                "SELECT f.time,m.sha256 FROM frames f JOIN sources s ON s.id=f.source_id \
                 JOIN media_objects m ON m.id=f.media_id WHERE f.source_id=? AND f.ordinal=? AND {}",
                sources::ACTIVE
            );
            let mut frame_stmt = db.prepare(&frame_sql)?;
            let mut frame_ref = db.prepare("INSERT INTO finding_frames VALUES(?,?,?)")?;
            let mut citations = Vec::with_capacity(req.evidence_ids.len());
            for cid in &req.evidence_ids {
                let (src, ord) = match Citation::parse(cid) {
                    Some(Citation::Passage(src, ord)) => (src, ord),
                    Some(Citation::Frame(src, frame)) => {
                        // A frame is echoed by its time and hash, never by a path.
                        let found: Option<(f64, String)> = frame_stmt
                            .query_row(rusqlite::params![src, frame, &stamp], |r| {
                                Ok((r.get(0)?, r.get(1)?))
                            })
                            .ok();
                        let Some((time, sha256)) = found else {
                            return Err(Error::validation("Citation unavailable or expired"));
                        };
                        frame_ref.execute(rusqlite::params![&key, src, frame])?;
                        citations.push(json!({
                            "evidence_id": cid,
                            "modality": "frame",
                            "time": time,
                            "sha256": sha256,
                        }));
                        continue;
                    }
                    None => return Err(Error::validation(EVIDENCE_ID_ERROR)),
                };
                let found: Option<(f64, String)> = lookup_stmt
                    .query_row(rusqlite::params![src, ord, &stamp], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .ok();
                let Some((start, text)) = found else {
                    return Err(Error::validation("Citation unavailable or expired"));
                };
                ref_stmt.execute(rusqlite::params![&key, src, ord])?;
                citations.push(json!({
                    "evidence_id": cid,
                    "start": start,
                    "text": text,
                }));
            }
            citations
        };
        Ok(json!({
            "finding_id": key,
            "actor": actor,
            "created": stamp,
            "citations": citations,
            "verification_status": "unverified",
        }))
    })();
    match res {
        Ok(v) => {
            db.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(e) => {
            let _ = db.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

pub fn review_finding(store: &Store, req: Review, actor: &str) -> Result<Value> {
    if !set_id_re().is_match(&req.finding_id) {
        return Err(Error::invalid_hex_id("finding_id"));
    }
    if !matches!(
        req.axis.as_str(),
        "authenticity" | "quotation" | "attribution" | "corroboration" | "context"
    ) {
        return Err(Error::validation("Invalid review axis"));
    }
    if !matches!(
        req.verdict.as_str(),
        "supported" | "disputed" | "uncertain" | "withdrawn"
    ) {
        return Err(Error::validation("Invalid review verdict"));
    }
    validate_label(&req.reason, 1024)?;

    let db = store.connect()?;
    db.execute_batch("BEGIN IMMEDIATE")?;
    let res = (|| -> Result<Value> {
        let stamp = sources::iso_micros(sources::now_utc());
        let sql = format!("SELECT actor FROM findings f WHERE f.id=? AND {ACTIVE}");
        let orig_actor: Option<String> = db
            .query_row(&sql, rusqlite::params![&req.finding_id, &stamp], |r| r.get(0))
            .ok();
        let Some(orig) = orig_actor else {
            return Err(Error::validation("Finding unavailable"));
        };
        if orig == actor && req.verdict != "withdrawn" {
            return Err(Error::validation(
                "An independent reviewer is required; authors may only withdraw their own finding with verdict='withdrawn'",
            ));
        }
        check_actor_limit(
            &db,
            "SELECT 1 FROM reviews WHERE actor=?",
            actor,
            "MAX_REVIEWS_PER_ACTOR",
            store.settings.max_reviews_per_actor,
        )?;
        db.execute(
            "INSERT INTO reviews(finding,actor,created,axis,verdict,reason) VALUES(?,?,?,?,?,?)",
            rusqlite::params![
                &req.finding_id,
                actor,
                &stamp,
                &req.axis,
                &req.verdict,
                &req.reason
            ],
        )?;
        let seq = db.last_insert_rowid();
        Ok(json!({
            "finding_id": req.finding_id,
            "review": seq,
            "actor": actor,
            "created": stamp,
            "verification_status": "unverified",
        }))
    })();
    match res {
        Ok(v) => {
            db.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(e) => {
            let _ = db.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

pub fn findings(store: &Store, req: FindingQuery) -> Result<Value> {
    let limit = validate_limit(req.limit)? as i64;
    let offset = validate_offset(req.offset)? as i64;
    if !(1..=20).contains(&req.reviews_limit) {
        return Err(Error::validation("reviews_limit must be between 1 and 20"));
    }
    let rev_offset = validate_offset(req.reviews_offset)? as i64;

    let mut clauses = vec![ACTIVE.to_string()];
    let mut params: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text(
        sources::iso_micros(sources::now_utc()),
    )];
    if let Some(ref fid) = req.finding_id {
        if !set_id_re().is_match(fid) {
            return Err(Error::invalid_hex_id("finding_id"));
        }
        clauses.push("f.id=?".into());
        params.push(rusqlite::types::Value::Text(fid.clone()));
    }
    if let Some(ref kind) = req.kind {
        if !KINDS.contains(&kind.as_str()) {
            return Err(Error::validation("Invalid finding kind"));
        }
        clauses.push("f.kind=?".into());
        params.push(rusqlite::types::Value::Text(kind.clone()));
    }
    if let Some(ref ent) = req.entity {
        validate_label(ent, 256)?;
        clauses.push("(f.subject=? OR f.object=?)".into());
        params.push(rusqlite::types::Value::Text(ent.clone()));
        params.push(rusqlite::types::Value::Text(ent.clone()));
    }
    if let Some(ref eid) = req.evidence_id {
        let (table, column, src, ord) = match Citation::parse(eid) {
            Some(Citation::Passage(src, ord)) => ("finding_refs", "ordinal", src, ord),
            Some(Citation::Frame(src, frame)) => ("finding_frames", "frame", src, frame),
            None => return Err(Error::validation("Invalid evidence_id")),
        };
        clauses.push(format!(
            "EXISTS (SELECT 1 FROM {table} r WHERE r.finding=f.id AND r.source_id=? AND r.{column}=?)"
        ));
        params.push(rusqlite::types::Value::Text(src.to_string()));
        params.push(rusqlite::types::Value::Integer(ord));
    }
    params.push(rusqlite::types::Value::Integer(limit));
    params.push(rusqlite::types::Value::Integer(offset));

    let db = store.connect()?;
    db.execute_batch("BEGIN")?;
    let sql = format!(
        "SELECT id,actor,created,payload FROM findings f WHERE {} ORDER BY created DESC,id LIMIT ? OFFSET ?",
        clauses.join(" AND ")
    );
    let mut stmt = db.prepare(&sql)?;
    let found: Vec<(String, String, String, String)> = stmt
        .query_map(params_from_iter(params.iter()), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    drop(stmt);

    let mut rev_stmt = db.prepare(
        "SELECT seq,actor,created,axis,verdict,reason FROM reviews WHERE finding=? ORDER BY seq DESC LIMIT ? OFFSET ?",
    )?;
    let mut items = Vec::with_capacity(found.len());
    for (key, actor, created, payload) in found {
        let reviews: Vec<Value> = rev_stmt
            .query_map(rusqlite::params![&key, req.reviews_limit, rev_offset], |r| {
                Ok(json!({
                    "seq": r.get::<_, i64>(0)?,
                    "actor": r.get::<_, String>(1)?,
                    "created": r.get::<_, String>(2)?,
                    "axis": r.get::<_, String>(3)?,
                    "verdict": r.get::<_, String>(4)?,
                    "reason": r.get::<_, String>(5)?,
                }))
            })?
            .collect::<std::result::Result<_, _>>()?;
        let finding_val: Value =
            serde_json::from_str(&payload).map_err(|e| Error::runtime(e.to_string()))?;
        items.push(json!({
            "finding_id": key,
            "actor": actor,
            "created": created,
            "finding": finding_val,
            "reviews": reviews,
        }));
    }
    Ok(json!({"items": items, "verification_status": "unverified"}))
}
