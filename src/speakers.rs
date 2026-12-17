use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::db::Store;
use crate::error::{Error, Result};
use crate::evidence::{validate_origin, validate_source_id};
use crate::search::validate_speaker;
use crate::sources::{ACTIVE, iso_micros, now_utc};

fn label_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^SPEAKER_[0-9]{2,4}$").unwrap())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Turn {
    pub start: f64,
    pub end: f64,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub embedding: Option<Vec<f64>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attribution {
    pub label: String,
    pub name: String,
    pub basis: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeakerRequest {
    pub source_id: String,
    pub model: String,
    pub model_revision: String,
    pub turns: Vec<Turn>,
    #[serde(default)]
    pub threshold: Option<f64>,
    #[serde(default)]
    pub attributions: Vec<Attribution>,
}

fn validate_desc(s: &str) -> Result<()> {
    let n = s.chars().count();
    if n == 0 || n > 256 || s.trim().is_empty() {
        return Err(Error::validation("Invalid description"));
    }
    Ok(())
}

fn cluster_turns(turns: &[Turn], threshold: f64) -> Vec<(String, Vec<String>)> {
    let mut exemplars: Vec<(String, Vec<f64>)> = Vec::new();
    let mut assignments = Vec::with_capacity(turns.len());
    for (index, turn) in turns.iter().enumerate() {
        let emb = turn.embedding.as_ref().unwrap();
        let scale = emb
            .iter()
            .map(|v| v.abs())
            .fold(0.0f64, f64::max);
        let scaled: Vec<f64> = emb.iter().map(|v| v / scale).collect();
        let norm = scaled.iter().map(|v| v * v).sum::<f64>().sqrt();
        let vector: Vec<f64> = scaled.into_iter().map(|v| v / norm).collect();
        let matches: Vec<String> = exemplars
            .iter()
            .filter(|(_, anchor)| {
                &vector == anchor
                    || vector
                        .iter()
                        .zip(anchor.iter())
                        .map(|(a, b)| a * b)
                        .sum::<f64>()
                        >= threshold
            })
            .map(|(label, _)| label.clone())
            .collect();
        if matches.len() == 1 {
            assignments.push((matches[0].clone(), Vec::new()));
        } else {
            let label = format!("SPEAKER_{index:02}");
            if matches.is_empty() {
                exemplars.push((label.clone(), vector));
            }
            assignments.push((label, matches));
        }
    }
    assignments
}

pub fn speaker_turns(store: &Store, req: SpeakerRequest) -> Result<Value> {
    validate_source_id(&req.source_id)?;
    validate_desc(&req.model)?;
    validate_desc(&req.model_revision)?;
    if req.turns.is_empty() || req.turns.len() > 100 {
        return Err(Error::validation("Expected 1–100 turns"));
    }
    if req.attributions.len() > 100 {
        return Err(Error::validation("At most 100 attributions"));
    }
    if let Some(th) = req.threshold {
        if !th.is_finite() || th <= 0.0 || th > 1.0 {
            return Err(Error::validation("threshold must be in (0, 1]"));
        }
    }

    let mut dims = HashSet::new();
    for t in &req.turns {
        if !t.start.is_finite()
            || !t.end.is_finite()
            || t.start < 0.0
            || t.start > 1e9
            || t.end <= 0.0
            || t.end > 1e9
        {
            return Err(Error::validation("Invalid turn timestamp"));
        }
        if t.end <= t.start {
            return Err(Error::validation("Turn end must exceed start in seconds"));
        }
        if t.label.is_some() == t.embedding.is_some() {
            return Err(Error::validation(
                "Supply exactly one anonymous label or embedding per turn",
            ));
        }
        if let Some(ref lbl) = t.label {
            if !label_re().is_match(lbl) {
                return Err(Error::validation("Invalid speaker label"));
            }
            dims.insert(0usize);
        }
        if let Some(ref emb) = t.embedding {
            if !(2..=512).contains(&emb.len()) || emb.iter().any(|v| !v.is_finite()) {
                return Err(Error::validation("Invalid speaker embedding"));
            }
            if !emb.iter().any(|&v| v != 0.0) {
                return Err(Error::validation("Zero speaker embedding"));
            }
            dims.insert(emb.len());
        }
    }
    if dims.len() != 1 {
        return Err(Error::validation(
            "Use all labels or all embeddings of the same dimension",
        ));
    }
    if req.threshold.is_some() && dims.contains(&0) {
        return Err(Error::validation(
            "Cosine threshold applies only to embeddings",
        ));
    }
    for w in req.turns.windows(2) {
        if w[0].start > w[1].start {
            return Err(Error::validation(
                "Supply turns in nondecreasing start order",
            ));
        }
    }
    for a in &req.attributions {
        if !label_re().is_match(&a.label) {
            return Err(Error::validation("Invalid attribution label"));
        }
        validate_desc(&a.name)?;
        validate_origin(&a.basis)?;
    }

    let max_end = req
        .turns
        .iter()
        .map(|t| t.end)
        .fold(f64::NEG_INFINITY, f64::max);
    let rows = store.context(&req.source_id, req.turns[0].start, max_end, 201, 0)?;
    if rows.len() > 200 {
        return Err(Error::validation(
            "Time window exceeds 200 citations. Narrow the request",
        ));
    }

    let (threshold, assignments) = if req.turns[0].embedding.is_some() {
        let th = req.threshold.unwrap_or(0.8);
        (Some(th), cluster_turns(&req.turns, th))
    } else {
        (
            None,
            req.turns
                .iter()
                .map(|t| (t.label.clone().unwrap(), Vec::new()))
                .collect(),
        )
    };
    let labels: HashSet<&str> = assignments.iter().map(|(l, _)| l.as_str()).collect();
    if req.attributions.iter().any(|a| !labels.contains(a.label.as_str())) {
        return Err(Error::validation(
            "Attribution references an unknown speaker label",
        ));
    }

    let mut by_citation: HashMap<String, HashSet<String>> = HashMap::new();
    let mut aligned_raw: Vec<(f64, f64, String, Vec<String>, Vec<(String, f64, f64)>)> = Vec::new();
    let mut count = 0usize;
    for (index, (turn, (label, candidates))) in req.turns.iter().zip(assignments.into_iter()).enumerate() {
        let mut overlaps = Vec::new();
        for row in &rows {
            let start = row.start.max(turn.start);
            let end = row.end.min(turn.end);
            if start >= end {
                continue;
            }
            count += 1;
            if count > 1000 {
                return Err(Error::validation(
                    "More than 1000 turn overlaps. Narrow the request",
                ));
            }
            by_citation
                .entry(row.evidence_id.clone())
                .or_default()
                .insert(label.clone());
            overlaps.push((row.evidence_id.clone(), start, end));
        }
        if overlaps.is_empty() {
            return Err(Error::validation(format!(
                "Turn {} has no overlapping evidence",
                index + 1
            )));
        }
        aligned_raw.push((turn.start, turn.end, label, candidates, overlaps));
    }

    let mut aligned = Vec::with_capacity(aligned_raw.len());
    for (start, end, label, candidates, overlaps) in aligned_raw {
        let mut any_multi = false;
        let ov_json: Vec<Value> = overlaps
            .into_iter()
            .map(|(cid, s, e)| {
                let multi = by_citation.get(&cid).map(HashSet::len).unwrap_or(0) > 1;
                if multi {
                    any_multi = true;
                }
                json!({
                    "evidence_id": cid,
                    "start": s,
                    "end": e,
                    "multiple_speakers": multi,
                })
            })
            .collect();
        let ambiguous = !candidates.is_empty() || any_multi;
        aligned.push(json!({
            "start": start,
            "end": end,
            "label": label,
            "candidate_labels": candidates,
            "overlaps": ov_json,
            "ambiguous": ambiguous,
        }));
    }

    let attributions: Vec<Value> = req
        .attributions
        .into_iter()
        .map(|a| {
            json!({
                "label": a.label,
                "name": a.name,
                "basis": a.basis,
                "method": "caller_supplied",
                "verification_status": "unverified",
            })
        })
        .collect();

    Ok(json!({
        "source_id": req.source_id,
        "video_id": rows[0].video_id,
        "extraction_method": rows[0].extraction_method,
        "verification_status": "unverified",
        "provenance": {
            "model": req.model,
            "model_revision": req.model_revision,
            "method": if threshold.is_some() { "local_cosine_exemplars_v1" } else { "supplied_labels_v1" },
            "threshold": threshold,
        },
        "turns": aligned,
        "attributions": attributions,
    }))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabelRequest {
    pub source_id: String,
    pub start: f64,
    pub end: f64,
    /// A name to attribute the interval to, or null to remove its labels.
    /// The key is required: a forgotten argument must never remove labels.
    #[serde(deserialize_with = "explicit_speaker")]
    pub speaker: Option<String>,
}

fn explicit_speaker<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::deserialize(deserializer)
}

/// Attribute every passage overlapping `[start, end)` to a speaker, or remove
/// those attributions. Labels are stored beside the source record: its text,
/// ingested speaker tags, hash and citation IDs never change.
pub fn label_speaker(store: &Store, req: LabelRequest, actor: &str) -> Result<Value> {
    let sid = validate_source_id(&req.source_id)?;
    let (start, end) = (req.start, req.end);
    if !start.is_finite() || !end.is_finite() || start < 0.0 || start >= end || end > 1e9 {
        return Err(Error::validation("Invalid time interval"));
    }
    let speaker = req.speaker.as_deref().map(validate_speaker).transpose()?;

    let mut db = store.connect()?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let stamp = iso_micros(now_utc());
    let active: bool = tx.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM sources s WHERE s.id=? AND {ACTIVE})"),
        rusqlite::params![&sid, &stamp],
        |r| r.get(0),
    )?;
    if !active {
        return Err(Error::source_unavailable("Source unavailable or expired"));
    }
    const OVERLAP: &str = "FROM passages p WHERE p.source_id=?1 AND p.end>?2 AND p.start<?3";
    let (passages, first, last): (i64, Option<i64>, Option<i64>) = tx.query_row(
        &format!("SELECT count(*),min(p.ordinal),max(p.ordinal) {OVERLAP}"),
        rusqlite::params![&sid, start, end],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let (Some(first), Some(last)) = (first, last) else {
        return Err(Error::validation("No passages overlap that interval"));
    };
    let replaced = match &speaker {
        Some(name) => {
            let replaced: i64 = tx.query_row(
                &format!(
                    "SELECT count(*) FROM speaker_labels WHERE source_id=?1 \
                     AND ordinal IN (SELECT p.ordinal {OVERLAP})"
                ),
                rusqlite::params![&sid, start, end],
                |r| r.get(0),
            )?;
            tx.execute(
                &format!(
                    "INSERT INTO speaker_labels(source_id,ordinal,speaker,actor,created) \
                     SELECT p.source_id,p.ordinal,?4,?5,?6 {OVERLAP} \
                     ON CONFLICT(source_id,ordinal) DO UPDATE SET \
                     speaker=excluded.speaker,actor=excluded.actor,created=excluded.created"
                ),
                rusqlite::params![&sid, start, end, name, actor, &stamp],
            )?;
            replaced
        }
        None => tx.execute(
            &format!(
                "DELETE FROM speaker_labels WHERE source_id=?1 \
                 AND ordinal IN (SELECT p.ordinal {OVERLAP})"
            ),
            rusqlite::params![&sid, start, end],
        )? as i64,
    };
    tx.commit()?;
    Ok(json!({
        "source_id": sid,
        "start": start,
        "end": end,
        "speaker": speaker,
        "passages": passages,
        "replaced": replaced,
        "first_evidence_id": format!("{sid}:{first}"),
        "last_evidence_id": format!("{sid}:{last}"),
        "verification_status": "unverified",
    }))
}
