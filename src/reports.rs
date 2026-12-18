use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::db::Store;
use crate::error::{EVIDENCE_ID_ERROR, Error, Result};
use crate::evidence::{
    Citation, Evidence, JsonStyle, format_decimal, format_json, set_id_re, source_url, validate_limit,
    validate_offset, validate_source_id,
};
use crate::timeline::{FRAME, FrameRecord, frame_record};
use crate::results::{json_size, load_set};
use crate::search::SPEECH;
use crate::sources;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportRequest {
    pub confirm: bool,
    #[serde(default)]
    pub set_id: Option<String>,
    #[serde(default)]
    pub evidence_ids: Option<Vec<String>>,
    #[serde(default = "default_format")]
    pub format: String,
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default)]
    pub offset: i64,
    #[serde(default = "default_max_bytes")]
    pub max_bytes: usize,
    #[serde(default)]
    pub include_provenance: bool,
    /// List the notes agents wrote on each cited frame. Left out by default:
    /// a note is an agent's reading, not part of the source record.
    #[serde(default)]
    pub include_notes: bool,
}

fn default_format() -> String {
    "json".to_string()
}
fn default_limit() -> i64 {
    100
}
fn default_max_bytes() -> usize {
    2_097_152
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportCitation {
    pub evidence_id: String,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub quote: Option<String>,
    #[serde(default)]
    pub start: Option<f64>,
    #[serde(default)]
    pub end: Option<f64>,
    #[serde(default)]
    pub timestamp_url: Option<String>,
    #[serde(default)]
    pub context_before: Option<String>,
    #[serde(default)]
    pub context_after: Option<String>,
    #[serde(default)]
    pub accent_insensitive: Option<bool>,
    /// The time of a cited frame, in seconds.
    #[serde(default)]
    pub time: Option<f64>,
    /// The SHA-256 of a cited frame's image.
    #[serde(default)]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportClaim {
    pub text: String,
    #[serde(default)]
    pub citations: Vec<ReportCitation>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditRequest {
    pub claims: Vec<ReportClaim>,
    #[serde(default)]
    pub accent_insensitive: bool,
}

fn canonical_value(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut sorted: BTreeMap<&String, Value> = BTreeMap::new();
            for (k, val) in map {
                sorted.insert(k, canonical_value(val));
            }
            let mut out = Map::new();
            for (k, val) in sorted {
                out.insert(k.clone(), val);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonical_value).collect()),
        other => other.clone(),
    }
}

/// Compact UTF-8 JSON with sorted keys.
fn compact_sorted_json(value: &Value) -> String {
    format_json(&canonical_value(value), JsonStyle { compact: true, ensure_ascii: false })
}

/// Sorted JSON with spaces and ASCII escapes.
fn ascii_sorted_json(value: &Value) -> String {
    format_json(&canonical_value(value), JsonStyle { compact: false, ensure_ascii: true })
}

/// Unicode general category C (control, format, surrogate, private use, unassigned).
fn is_other_category(ch: char) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let mut buf = [0u8; 4];
    RE.get_or_init(|| Regex::new(r"^\p{C}$").unwrap())
        .is_match(ch.encode_utf8(&mut buf))
}

fn sha256_hex(content: &str) -> String {
    hex::encode(Sha256::digest(content.as_bytes()))
}

fn safe_csv_cell(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => {
            for ch in s.chars() {
                let nfkc: String = ch.nfkc().collect();
                if matches!(ch, '\t' | '\r' | '\n')
                    || matches!(nfkc.as_str(), "=" | "+" | "-" | "@")
                {
                    return format!("'{s}");
                }
                if !ch.is_whitespace() && !is_other_category(ch) {
                    break;
                }
            }
            s.clone()
        }
        other => compact_sorted_json(other),
    }
}

fn render_csv(rows: &[Value]) -> Result<String> {
    // Every record has the same keys, except that on-screen text adds its frame.
    let keys: Vec<String> = rows
        .iter()
        .filter_map(Value::as_object)
        .flat_map(|record| record.keys().cloned())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    // End every CSV record with CRLF.
    let mut wtr = csv::WriterBuilder::new()
        .quote_style(csv::QuoteStyle::Always)
        .terminator(csv::Terminator::CRLF)
        .from_writer(Vec::new());
    wtr.write_record(&keys)
        .map_err(|e| Error::runtime(e.to_string()))?;
    for row in rows {
        let rec: Vec<String> = keys
            .iter()
            .map(|k| safe_csv_cell(row.get(k).unwrap_or(&Value::Null)))
            .collect();
        wtr.write_record(&rec)
            .map_err(|e| Error::runtime(e.to_string()))?;
    }
    let bytes = wtr.into_inner().map_err(|e| Error::runtime(e.to_string()))?;
    String::from_utf8(bytes).map_err(|e| Error::runtime(e.to_string()))
}

/// Escape HTML text and both quote characters.
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

/// ElementTree text escaping: only `&`, `<` and `>`.
fn xml_text_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    out
}

/// One exported record: a passage, or a frame named by its time and hash.
struct Entry {
    source_id: String,
    heading: String,
    timestamp_url: String,
    /// What a report prints under the heading.
    text: String,
}

impl Entry {
    fn passage(row: &Evidence) -> Self {
        // Text read off the picture is never presented as something said.
        let kind = match row.modality.as_deref() {
            None | Some(SPEECH) => "",
            Some(_) => ", on-screen text",
        };
        Self {
            source_id: row.source_id.clone(),
            heading: format!(
                "{} ({}–{} s{kind})",
                row.evidence_id,
                format_decimal(row.start),
                format_decimal(row.end)
            ),
            timestamp_url: row.timestamp_url.clone(),
            text: row.text.clone(),
        }
    }

    fn frame(frame: &FrameRecord) -> Self {
        Self {
            source_id: frame.source_id.clone(),
            heading: format!("{} ({} s, frame)", frame.evidence_id, format_decimal(frame.time)),
            timestamp_url: frame.timestamp_url.clone(),
            text: format!("Frame {}x{}, sha256 {}", frame.width, frame.height, frame.sha256),
        }
    }
}

/// A frame as an export lists it: its citation, time and hash. Never the
/// image, and never where it is stored.
fn frame_value(frame: &FrameRecord) -> Value {
    json!({
        "evidence_id": frame.evidence_id,
        "modality": FRAME,
        "source_id": frame.source_id,
        "video_id": frame.video_id,
        "source_url": frame.source_url,
        "timestamp_url": frame.timestamp_url,
        "time": frame.time,
        "sha256": frame.sha256,
        "bytes": frame.bytes,
        "width": frame.width,
        "height": frame.height,
        "origin": frame.origin,
        "extraction_method": frame.extraction_method,
        "extracted_at": frame.extracted_at,
        "verification_status": "unverified",
    })
}

/// Source IDs are hex, so attributes need no escaping.
fn render_graphml(rows: &[Entry], row_vals: &[Value]) -> String {
    let mut out = String::from(
        "<graphml xmlns=\"http://graphml.graphdrawing.org/xmlns\">\
         <key id=\"record\" for=\"node\" attr.name=\"record\" attr.type=\"string\" />\
         <graph edgedefault=\"directed\">",
    );
    let mut seen = HashSet::new();
    for r in rows {
        if seen.insert(r.source_id.as_str()) {
            let rec = compact_sorted_json(&json!({"source_id": r.source_id}));
            out.push_str(&format!(
                "<node id=\"s{}\"><data key=\"record\">{}</data></node>",
                html_escape(&r.source_id),
                xml_text_escape(&rec)
            ));
        }
    }
    for (idx, rv) in row_vals.iter().enumerate() {
        // Sort passage record keys for reproducible exports.
        let rec = ascii_sorted_json(rv);
        out.push_str(&format!(
            "<node id=\"p{idx}\"><data key=\"record\">{}</data></node>",
            xml_text_escape(&rec)
        ));
    }
    for (idx, r) in rows.iter().enumerate() {
        out.push_str(&format!(
            "<edge source=\"s{}\" target=\"p{idx}\" />",
            html_escape(&r.source_id)
        ));
    }
    out.push_str("</graph></graphml>");
    out
}

fn render_report(
    rows: &[Entry],
    row_vals: &[Value],
    web: bool,
    include_provenance: bool,
) -> String {
    let title = "Unverified evidence";
    let mut output: Vec<String> = if web {
        vec![
            "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">".into(),
            "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; base-uri 'none'\">".into(),
            format!("<title>{title}</title><body><h1>{title}</h1>"),
        ]
    } else {
        vec![format!("# {title}\n")]
    };
    for (row, rv) in rows.iter().zip(row_vals.iter()) {
        let heading = &row.heading;
        let url = &row.timestamp_url;
        if web {
            let mut details_map = rv.as_object().cloned().unwrap_or_default();
            details_map.remove("text");
            let details = compact_sorted_json(&Value::Object(details_map));
            output.push(format!(
                "<h2><a href=\"{}\">{heading}</a></h2><pre>{}</pre><pre>{}</pre>",
                html_escape(url),
                html_escape(&row.text),
                html_escape(&details)
            ));
        } else {
            let body = if include_provenance {
                let mut details_map = rv.as_object().cloned().unwrap_or_default();
                details_map.remove("text");
                let details = compact_sorted_json(&Value::Object(details_map));
                format!("{}\n\n{details}", row.text)
            } else {
                row.text.clone()
            };
            let literal = body.replace("\r\n", "\n").replace('\r', "\n");
            output.push(format!(
                "## [{heading}]({url})\n\n    {}\n",
                literal.replace('\n', "\n    ")
            ));
        }
    }
    if web {
        output.push("</body></html>".into());
    }
    output.join("\n")
}

pub fn export_evidence(store: &Store, req: ExportRequest) -> Result<Value> {
    if !req.confirm {
        return Err(Error::validation(
            "Confirm permission to export with confirm=true",
        ));
    }
    if req.set_id.is_some() == req.evidence_ids.is_some() {
        return Err(Error::validation(
            "Supply exactly one of set_id or evidence_ids",
        ));
    }
    if !matches!(
        req.format.as_str(),
        "json" | "jsonl" | "csv" | "markdown" | "html" | "graphml" | "bundle"
    ) {
        return Err(Error::validation(
            "Unsupported export format: expected one of json, jsonl, csv, markdown, html, graphml, bundle",
        ));
    }
    let limit = validate_limit(req.limit)?;
    let offset = validate_offset(req.offset)?;
    if !(512..=2_097_152).contains(&req.max_bytes) {
        return Err(Error::validation("max_bytes must be between 512 and 2097152"));
    }

    let (ids, partial) = if let Some(ref sid) = req.set_id {
        if !set_id_re().is_match(sid) {
            return Err(Error::invalid_hex_id("set_id"));
        }
        load_set(store, sid)?
    } else {
        let raw = req.evidence_ids.unwrap_or_default();
        if raw.is_empty() || raw.len() > 100 {
            return Err(Error::validation("Expected 1–100 evidence_ids"));
        }
        let mut seen = HashSet::new();
        let mut dedup = Vec::new();
        for cid in raw {
            // A passage or a frame. A saved set holds passages only.
            if Citation::parse(&cid).is_none() {
                return Err(Error::validation(EVIDENCE_ID_ERROR));
            }
            if seen.insert(cid.clone()) {
                dedup.push(cid);
            }
        }
        (dedup, false)
    };

    let start = offset.min(ids.len());
    let end = (start + limit).min(ids.len());
    let page = &ids[start..end];
    if page.is_empty() {
        return Err(Error::validation("No evidence to export at this offset"));
    }
    let passages: Vec<String> = page
        .iter()
        .filter(|cid| matches!(Citation::parse(cid), Some(Citation::Passage(..))))
        .cloned()
        .collect();
    let mut resolved = if passages.is_empty() { Vec::new() } else { store.resolve(&passages)? };
    // A report reproduces the source record. Manual speaker labels and the
    // worker's quality flags are kept beside that record and stay out of it.
    for row in &mut resolved {
        row.speaker_label = None;
        row.quality_flags.clear();
    }
    // Frames cited on this page, directly or by the on-screen text read off
    // them, by citation, time and hash.
    let mut cited_frames: Vec<Value> = Vec::new();
    let with_notes = req.include_notes;
    let mut listed: HashSet<String> = HashSet::new();
    let mut rows: Vec<Entry> = Vec::with_capacity(page.len());
    let mut row_vals: Vec<Value> = Vec::with_capacity(page.len());
    let mut cmap = Map::new();
    {
        let db = store.read()?;
        db.execute_batch("BEGIN")?;
        let stamp = sources::read_snapshot(&db, None)?;
        let mut next_passage = resolved.iter();
        for (index, cid) in page.iter().enumerate() {
            let mut list = |frame: &FrameRecord| {
                if listed.insert(frame.evidence_id.clone()) {
                    let mut entry = json!({
                        "evidence_id": frame.evidence_id,
                        "time": frame.time,
                        "sha256": frame.sha256,
                    });
                    if with_notes {
                        entry["agent_notes"] = frame
                            .notes
                            .iter()
                            .map(|note| {
                                json!({
                                    "note_id": note.note_id,
                                    "actor": note.actor,
                                    "created": note.created,
                                    "note": note.note,
                                    "origin": "agent-authored",
                                    "verification_status": "unverified",
                                })
                            })
                            .collect();
                    }
                    cited_frames.push(entry);
                }
            };
            match Citation::parse(cid) {
                Some(Citation::Frame(source_id, ordinal)) => {
                    let frame = frame_record(&db, &stamp, source_id, ordinal)?
                        .ok_or_else(|| Error::source_unavailable("Citation unavailable or expired"))?;
                    list(&frame);
                    cmap.insert(
                        frame.evidence_id.clone(),
                        json!({
                            "index": index,
                            "source_id": frame.source_id,
                            "video_id": frame.video_id,
                            "time": frame.time,
                            "timestamp_url": frame.timestamp_url,
                            "extracted_at": frame.extracted_at,
                            "sha256": frame.sha256,
                            "modality": FRAME,
                        }),
                    );
                    rows.push(Entry::frame(&frame));
                    row_vals.push(frame_value(&frame));
                }
                _ => {
                    let Some(row) = next_passage.next() else {
                        return Err(Error::runtime("Internal error"));
                    };
                    let mut entry = json!({
                        "index": index,
                        "source_id": row.source_id,
                        "video_id": row.video_id,
                        "start": row.start,
                        "end": row.end,
                        "timestamp_url": row.timestamp_url,
                        "extracted_at": row.extracted_at,
                        "text_sha256": sha256_hex(&row.text),
                    });
                    if let Some(modality) = &row.modality {
                        entry["modality"] = json!(modality);
                    }
                    if let Some(cited) = &row.frame {
                        entry["frame"] = json!(cited);
                        if let Some(Citation::Frame(source_id, ordinal)) = Citation::parse(cited) {
                            if let Some(frame) = frame_record(&db, &stamp, source_id, ordinal)? {
                                list(&frame);
                            }
                        }
                    }
                    cmap.insert(row.evidence_id.clone(), entry);
                    rows.push(Entry::passage(row));
                    row_vals.push(serde_json::to_value(row).unwrap());
                }
            }
        }
    }
    let end_idx = offset + rows.len();
    let next_offset = if end_idx < ids.len() {
        Some(end_idx)
    } else {
        None
    };

    let content = match req.format.as_str() {
        "json" => compact_sorted_json(&Value::Array(row_vals.clone())),
        "csv" => render_csv(&row_vals)?,
        "graphml" => render_graphml(&rows, &row_vals),
        "markdown" => render_report(&rows, &row_vals, false, req.include_provenance),
        "html" => render_report(&rows, &row_vals, true, true),
        "jsonl" => row_vals
            .iter()
            .map(|r| format!("{}\n", compact_sorted_json(r)))
            .collect::<String>(),
        "bundle" => {
            let lines: String = row_vals
                .iter()
                .map(|r| format!("{}\n", compact_sorted_json(r)))
                .collect();
            let cits_json = compact_sorted_json(&Value::Object(cmap.clone()));
            let frames_json = compact_sorted_json(&Value::Array(cited_frames.clone()));
            let mut manifest = json!({
                "schema": 1,
                "format": req.format,
                "count": rows.len(),
                "offset": offset,
                "total": ids.len(),
                "next_offset": next_offset,
                "partial": partial,
                "verification_status": "unverified",
                "sha256": {
                    "evidence.jsonl": sha256_hex(&lines),
                    "citations.json": sha256_hex(&cits_json),
                },
            });
            let mut files = json!({
                "evidence.jsonl": lines,
                "citations.json": cits_json,
            });
            // Listed only when the page cites a frame, so other bundles keep their bytes.
            if !cited_frames.is_empty() {
                manifest["sha256"]["frames.json"] = json!(sha256_hex(&frames_json));
                files["frames.json"] = json!(frames_json);
            }
            compact_sorted_json(&json!({"manifest": manifest, "files": files}))
        }
        _ => unreachable!(),
    };

    let mut result = json!({
        "format": req.format,
        "count": rows.len(),
        "offset": offset,
        "total": ids.len(),
        "next_offset": next_offset,
        "partial": partial,
        "verification_status": "unverified",
        "citation_map": cmap,
        "content": content,
        "sha256": sha256_hex(&content),
    });
    if !cited_frames.is_empty() {
        result["frames"] = Value::Array(cited_frames);
    }
    if json_size(&result) > req.max_bytes {
        return Err(Error::validation(
            "Export exceeds max_bytes. Reduce limit or raise the byte budget",
        ));
    }
    Ok(result)
}

fn quote_matches(haystack: &str, needle: &str, accent_insensitive: bool) -> bool {
    if accent_insensitive {
        crate::search::strip_accents(haystack, true)
            .contains(&crate::search::strip_accents(needle, true))
    } else {
        haystack.contains(needle)
    }
}

fn validate_text(s: &str) -> Result<()> {
    let n = s.chars().count();
    if n == 0 || n > 20_000 || s.trim().is_empty() {
        return Err(Error::validation("Invalid non-empty text field"));
    }
    Ok(())
}

pub const FRAME_FIELDS: &str =
    "A frame citation is checked by time, sha256, source_id and timestamp_url. It has no quote, start, end or context";
pub const PASSAGE_FIELDS: &str = "time and sha256 apply to a frame citation, source_id:fN";

pub fn audit_citations(store: &Store, req: AuditRequest) -> Result<Value> {
    if req.claims.is_empty() || req.claims.len() > 100 {
        return Err(Error::validation("Expected 1–100 claims"));
    }
    let total_cits: usize = req.claims.iter().map(|c| c.citations.len()).sum();
    if total_cits > 100 {
        return Err(Error::validation("Audit at most 100 citations per request"));
    }
    for claim in &req.claims {
        validate_text(&claim.text)?;
        if claim.citations.len() > 10 {
            return Err(Error::validation("At most 10 citations per claim"));
        }
        for cit in &claim.citations {
            let frame = match Citation::parse(&cit.evidence_id) {
                Some(Citation::Frame(..)) => true,
                Some(Citation::Passage(..)) => false,
                None => return Err(Error::validation(EVIDENCE_ID_ERROR)),
            };
            let of_passage = cit.quote.is_some()
                || cit.start.is_some()
                || cit.end.is_some()
                || cit.context_before.is_some()
                || cit.context_after.is_some();
            if frame && of_passage {
                return Err(Error::validation(FRAME_FIELDS));
            }
            if !frame && (cit.time.is_some() || cit.sha256.is_some()) {
                return Err(Error::validation(PASSAGE_FIELDS));
            }
            if cit.time.is_some_and(|time| !time.is_finite() || !(0.0..=1e9).contains(&time)) {
                return Err(Error::validation("Invalid time"));
            }
            if cit.sha256.as_deref().is_some_and(|hash| !crate::evidence::source_id_re().is_match(hash)) {
                return Err(Error::validation("Invalid sha256: expected 64 lowercase hex characters"));
            }
            if let Some(ref sid) = cit.source_id {
                validate_source_id(sid)?;
            }
            if let Some(ref q) = cit.quote {
                validate_text(q)?;
            }
            if let Some(ref cb) = cit.context_before {
                validate_text(cb)?;
            }
            if let Some(ref ca) = cit.context_after {
                validate_text(ca)?;
            }
            if let Some(st) = cit.start {
                if !st.is_finite() || !(0.0..=1e9).contains(&st) {
                    return Err(Error::validation("Invalid start"));
                }
            }
            if let Some(en) = cit.end {
                if !en.is_finite() || !(0.0..=1e9).contains(&en) {
                    return Err(Error::validation("Invalid end"));
                }
            }
        }
    }

    let db = store.connect()?;
    db.execute_batch("BEGIN")?;
    let stamp = sources::read_snapshot(&db, None)?;
    let sql = format!(
        "SELECT p.ordinal,p.start,p.end,p.text,p.source_id,s.video \
         FROM passages p JOIN sources s ON s.id=p.source_id \
         WHERE p.source_id=? AND p.ordinal BETWEEN ? AND ? AND {}",
        sources::ACTIVE
    );
    let mut stmt = db.prepare(&sql)?;
    let frame_sql = format!(
        "SELECT f.time,m.sha256,s.video FROM frames f JOIN sources s ON s.id=f.source_id \
         JOIN media_objects m ON m.id=f.media_id WHERE f.source_id=? AND f.ordinal=? AND {}",
        sources::ACTIVE
    );
    let mut frame_stmt = db.prepare(&frame_sql)?;

    let mut out_claims = Vec::with_capacity(req.claims.len());
    // Retain first-seen order using serde_json’s preserve_order feature.
    let mut counts: Map<String, Value> = Map::new();

    for (index, claim) in req.claims.iter().enumerate() {
        let mut cit_results = Vec::with_capacity(claim.citations.len());
        let mut statuses: HashSet<&'static str> = HashSet::new();
        for cit in &claim.citations {
            if let Some(Citation::Frame(src, frame)) = Citation::parse(&cit.evidence_id) {
                // A frame is checked against what is stored: that it exists in
                // an unexpired source, when it was shown and what its image hashes to.
                let found: Option<(f64, String, String)> = frame_stmt
                    .query_row(rusqlite::params![src, frame, &stamp], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                    .ok();
                let Some((time, sha256, video)) = found else {
                    statuses.insert("unavailable");
                    cit_results.push(json!({
                        "evidence_id": cit.evidence_id,
                        "status": "unavailable",
                        "mismatches": [],
                    }));
                    continue;
                };
                let ts_url = format!("{}&t={}s", source_url(&video)?, time.floor() as i64);
                let mut checked: Vec<&'static str> = Vec::new();
                let mut mismatches: Vec<Value> = Vec::new();
                let mut check = |field: &'static str, expected: Value, supplied: Option<Value>| {
                    if let Some(supplied) = supplied {
                        checked.push(field);
                        if supplied != expected {
                            mismatches.push(json!({
                                "field": field,
                                "expected": expected,
                                "supplied": supplied,
                            }));
                        }
                    }
                };
                check("source_id", json!(src), cit.source_id.as_ref().map(|v| json!(v)));
                check("time", json!(time), cit.time.map(|v| json!(v)));
                check("sha256", json!(sha256), cit.sha256.as_ref().map(|v| json!(v)));
                check("timestamp_url", json!(ts_url), cit.timestamp_url.as_ref().map(|v| json!(v)));
                let status = if !mismatches.is_empty() {
                    "mismatch"
                } else if cit.sha256.is_some() {
                    "frame_matched"
                } else {
                    "unverifiable"
                };
                statuses.insert(status);
                cit_results.push(json!({
                    "evidence_id": cit.evidence_id,
                    "status": status,
                    "checked": checked,
                    "mismatches": mismatches,
                }));
                continue;
            }
            let (src, ord_s) = cit.evidence_id.split_once(':').unwrap();
            let number: i64 = ord_s.parse().unwrap_or(0);
            let mut cues: HashMap<i64, (f64, f64, String, String, String)> = HashMap::new();
            let rows = stmt.query_map(
                rusqlite::params![src, number - 1, number + 1, &stamp],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, f64>(1)?,
                        r.get::<_, f64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                },
            )?;
            for row in rows {
                let (ord, st, en, txt, sid, vid) = row?;
                cues.insert(ord, (st, en, txt, sid, vid));
            }
            let Some((st, en, txt, sid, vid)) = cues.get(&number) else {
                statuses.insert("unavailable");
                cit_results.push(json!({
                    "evidence_id": cit.evidence_id,
                    "status": "unavailable",
                    "mismatches": [],
                }));
                continue;
            };
            let ts_url = format!("{}&t={}s", source_url(vid)?, st.floor() as i64);
            let mut checked: Vec<&'static str> = Vec::new();
            let mut mismatches: Vec<Value> = Vec::new();
            let fold = cit.accent_insensitive.unwrap_or(req.accent_insensitive);

            if let Some(ref c_sid) = cit.source_id {
                checked.push("source_id");
                if c_sid != sid {
                    mismatches.push(json!({
                        "field": "source_id",
                        "expected": sid,
                        "supplied": c_sid,
                    }));
                }
            }
            if let Some(c_st) = cit.start {
                checked.push("start");
                if c_st != *st {
                    mismatches.push(json!({
                        "field": "start",
                        "expected": st,
                        "supplied": c_st,
                    }));
                }
            }
            if let Some(c_en) = cit.end {
                checked.push("end");
                if c_en != *en {
                    mismatches.push(json!({
                        "field": "end",
                        "expected": en,
                        "supplied": c_en,
                    }));
                }
            }
            if let Some(ref c_url) = cit.timestamp_url {
                checked.push("timestamp_url");
                if c_url != &ts_url {
                    mismatches.push(json!({
                        "field": "timestamp_url",
                        "expected": ts_url,
                        "supplied": c_url,
                    }));
                }
            }
            if let Some(ref q) = cit.quote {
                checked.push("quote");
                if !quote_matches(txt, q.as_str(), fold) {
                    mismatches.push(json!({
                        "field": "quote",
                        "expected": txt,
                        "supplied": q,
                    }));
                }
            }
            if let Some(ref cb) = cit.context_before {
                checked.push("context_before");
                let prev = cues.get(&(number - 1)).map(|n| n.2.as_str());
                let ok = prev.is_some_and(|p| quote_matches(p, cb.as_str(), fold));
                if !ok {
                    mismatches.push(json!({
                        "field": "context_before",
                        "expected": prev,
                        "supplied": cb,
                    }));
                }
            }
            if let Some(ref ca) = cit.context_after {
                checked.push("context_after");
                let next = cues.get(&(number + 1)).map(|n| n.2.as_str());
                let ok = next.is_some_and(|n| quote_matches(n, ca.as_str(), fold));
                if !ok {
                    mismatches.push(json!({
                        "field": "context_after",
                        "expected": next,
                        "supplied": ca,
                    }));
                }
            }
            let status = if !mismatches.is_empty() {
                "mismatch"
            } else if cit.quote.is_some() {
                "quote_matched"
            } else {
                "unverifiable"
            };
            statuses.insert(status);
            let mut entry = json!({
                "evidence_id": cit.evidence_id,
                "status": status,
                "checked": checked,
                "mismatches": mismatches,
            });
            if status == "mismatch" {
                entry["text"] = Value::String(txt.clone());
            }
            cit_results.push(entry);
        }
        let claim_status = ["unavailable", "mismatch", "unverifiable", "quote_matched", "frame_matched"]
            .into_iter()
            .find(|s| statuses.contains(s))
            .unwrap_or("uncited");
        let seen = counts.get(claim_status).and_then(Value::as_u64).unwrap_or(0);
        counts.insert(claim_status.to_string(), json!(seen + 1));
        out_claims.push(json!({
            "index": index,
            "status": claim_status,
            "citations": cit_results,
        }));
    }
    Ok(json!({
        "claims": out_claims,
        "counts": counts,
        "verification_status": "unverified",
        "claim_support": "not_assessed",
    }))
}
