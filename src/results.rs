use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::db::{Store, check_actor_limit};
use crate::error::{Error, Result};
use crate::evidence::{
    Evidence, citation_re, name_modalities, set_id_re, validate_language, validate_source_id,
    video_id,
};
use crate::operations::record_savings;
use crate::search::{
    MatchMode, Modality, SPEECH, SearchAlternative, SearchOptions, Version, WordMode,
    acronym_warnings, speaker_candidates, untagged_text_warning,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResultFormat {
    #[default]
    Compact,
    Standard,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortOrder {
    #[default]
    Rank,
    Time,
    Publication,
    Channel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupBy {
    Channel,
    VideoId,
    Language,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SetOp {
    Union,
    Intersection,
    Exclude,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultRequest {
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub alternatives: Option<Vec<SearchAlternative>>,
    #[serde(default)]
    pub word_mode: WordMode,
    #[serde(default, rename = "match")]
    pub match_mode: MatchMode,
    #[serde(default)]
    pub accent_insensitive: bool,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default)]
    pub fuzzy: bool,
    #[serde(default)]
    pub evidence_ids: Option<Vec<String>>,
    #[serde(default)]
    pub set_id: Option<String>,
    #[serde(default)]
    pub operation: Option<SetOp>,
    #[serde(default)]
    pub other_id: Option<String>,
    #[serde(default)]
    pub video: Option<String>,
    #[serde(default)]
    pub videos: Option<Vec<String>>,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub source_ids: Option<Vec<String>>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub speakers: Option<Vec<String>>,
    /// With `query`: read `asr`, `youtube` or `best` transcripts. Omitted reads all.
    #[serde(default)]
    pub version: Option<Version>,
    /// With `query`: what to search, speech when omitted. With `set_id` or
    /// `evidence_ids`: keep the items of this modality, every item when omitted.
    #[serde(default)]
    pub modality: Option<Modality>,
    #[serde(default)]
    pub sort: SortOrder,
    #[serde(default)]
    pub group_by: Option<GroupBy>,
    #[serde(default)]
    pub format: ResultFormat,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub save: bool,
    #[serde(default = "default_max_bytes")]
    pub max_bytes: usize,
    #[serde(default)]
    pub max_tokens: Option<usize>,
}

fn default_limit() -> usize {
    20
}
fn default_max_bytes() -> usize {
    262_144
}

impl ResultRequest {
    pub fn validate(&mut self) -> Result<()> {
        let inputs = usize::from(self.query.is_some())
            + usize::from(self.set_id.is_some())
            + usize::from(self.evidence_ids.is_some());
        if inputs != 1 {
            return Err(Error::validation("Supply query, set_id or evidence_ids"));
        }
        if self.operation.is_some() != self.other_id.is_some() {
            return Err(Error::validation("Supply operation and other_id together"));
        }
        if self.query.is_none()
            && (self.alternatives.is_some()
                || self.word_mode != WordMode::Exact
                || self.match_mode != MatchMode::All
                || self.accent_insensitive
                || self.case_sensitive
                || self.fuzzy
                || self.version.is_some())
        {
            return Err(Error::validation("Search controls require query"));
        }
        if let Some(q) = &self.query {
            if q.chars().count() > 1024 {
                return Err(Error::validation("Query exceeds 1024 characters"));
            }
        }
        if let Some(ids) = &self.evidence_ids {
            if ids.is_empty() || ids.len() > 100 {
                return Err(Error::validation("Expected 1–100 evidence_ids"));
            }
            for cid in ids {
                if !citation_re().is_match(cid) {
                    return Err(Error::validation("Invalid citation format"));
                }
            }
        }
        if let Some(sid) = &self.set_id {
            if !set_id_re().is_match(sid) {
                return Err(Error::invalid_hex_id("set_id"));
            }
        }
        if let Some(oid) = &self.other_id {
            if !set_id_re().is_match(oid) {
                return Err(Error::invalid_hex_id("other_id"));
            }
        }
        if let Some(v) = &self.video {
            self.video = Some(video_id(v)?);
        }
        if let Some(vs) = &mut self.videos {
            if vs.is_empty() || vs.len() > 100 {
                return Err(Error::validation("Expected 1–100 videos"));
            }
            for item in vs.iter_mut() {
                *item = video_id(item)?;
            }
        }
        if let Some(sid) = &self.source_id {
            validate_source_id(sid)?;
        }
        if let Some(sids) = &self.source_ids {
            if sids.is_empty() || sids.len() > 100 {
                return Err(Error::validation("Expected 1–100 source_ids"));
            }
            for sid in sids {
                validate_source_id(sid)?;
            }
        }
        if let Some(ch) = &self.channel {
            if ch.chars().count() > 256 {
                return Err(Error::validation("Channel exceeds 256 characters"));
            }
        }
        if let Some(lang) = &self.language {
            validate_language(lang)?;
        }
        if let Some(names) = &self.speakers {
            speaker_candidates(names)?;
        }
        if !(1..=100).contains(&self.limit) {
            return Err(Error::validation("Limit must be between 1 and 100"));
        }
        if self.offset > 10_000_000 {
            return Err(Error::validation("Offset exceeds 10000000"));
        }
        if !(512..=2_097_152).contains(&self.max_bytes) {
            return Err(Error::validation("max_bytes must be between 512 and 2097152"));
        }
        if let Some(mt) = self.max_tokens {
            if !(128..=524_288).contains(&mt) {
                return Err(Error::validation("max_tokens must be between 128 and 524288"));
            }
        }
        Ok(())
    }
}

pub fn json_size(value: &Value) -> usize {
    serde_json::to_vec(value).map(|b| b.len()).unwrap_or(0)
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub(crate) fn check_set_capacity(db: &Connection, store: &Store, now: f64) -> Result<()> {
    db.execute("DELETE FROM result_sets WHERE expires<=?", [now])?;
    check_actor_limit(
        db,
        "SELECT 1 FROM result_sets WHERE actor=?",
        &store.settings.agent_name,
        "MAX_RESULT_SETS_PER_ACTOR",
        store.settings.max_result_sets_per_actor,
    )?;
    let count: i64 = db.query_row("SELECT count(*) FROM result_sets", [], |r| r.get(0))?;
    if count >= 10_000 {
        return Err(Error::validation("Workspace result set limit reached (10000)"));
    }
    Ok(())
}

/// A workflow may need multiple provider calls before it can save. Hold the
/// checked slot until its lease ends, using an ID no client can supply.
pub(crate) fn reserve_set(
    db: &Connection,
    store: &Store,
    lease: &str,
    now: f64,
    until: f64,
) -> Result<()> {
    check_set_capacity(db, store, now)?;
    db.execute(
        "INSERT INTO result_sets(id,expires,citations,partial,actor) VALUES('pending:'||?,?,'[]',0,?)",
        rusqlite::params![lease, until, &store.settings.agent_name],
    )?;
    Ok(())
}

pub fn save_set(store: &Store, ids: &[String], partial: bool) -> Result<String> {
    save_set_with_lease(store, ids, partial, None)
}

fn save_set_with_lease(
    store: &Store,
    ids: &[String],
    partial: bool,
    lease: Option<&str>,
) -> Result<String> {
    if ids.len() > 1000 {
        return Err(Error::validation(
            "Result set exceeds 1000 citations; narrow the filters",
        ));
    }
    let key = Uuid::new_v4().simple().to_string();
    let ids_json = serde_json::to_string(ids).map_err(|e| Error::runtime(e.to_string()))?;
    let mut db = store.connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = now_unix();
    let actor = &store.settings.agent_name;
    if let Some(lease) = lease {
        let changed = tx.execute(
            "UPDATE result_sets SET id=?,expires=?,citations=?,partial=? \
             WHERE id='pending:'||?5 AND actor=?6 AND expires>?7 \
             AND EXISTS (SELECT 1 FROM runs WHERE lease=?5 AND until>?7 AND actor=?6)",
            rusqlite::params![&key, now + 86_400.0, ids_json, partial, lease, actor, now],
        )?;
        if changed != 1 {
            return Err(Error::validation("Run cancelled or lease expired"));
        }
    } else {
        check_set_capacity(&tx, store, now)?;
        tx.execute(
            "INSERT INTO result_sets(id,expires,citations,partial,actor) VALUES(?,?,?,?,?)",
            rusqlite::params![&key, now + 86_400.0, ids_json, partial, actor],
        )?;
    }
    tx.commit()?;
    Ok(key)
}

pub fn load_set(store: &Store, key: &str) -> Result<(Vec<String>, bool)> {
    let db = store.connect()?;
    let now = now_unix();
    let row: Option<(String, i64)> = db
        .query_row(
            "SELECT citations,partial FROM result_sets WHERE id=? AND expires>?",
            rusqlite::params![key, now],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let Some((raw, partial)) = row else {
        return Err(Error::validation("Result set unavailable or expired"));
    };
    let ids: Vec<String> = serde_json::from_str(&raw).map_err(|e| Error::runtime(e.to_string()))?;
    Ok((ids, partial != 0))
}

pub fn render(rows: &[Evidence], mode: ResultFormat) -> Map<String, Value> {
    let mut map = Map::new();
    match mode {
        ResultFormat::Full => {
            map.insert(
                "items".into(),
                serde_json::to_value(rows).unwrap_or(Value::Array(Vec::new())),
            );
        }
        ResultFormat::Standard => {
            let items: Vec<Value> = rows
                .iter()
                .map(|r| {
                    let mut item = json!({
                        "evidence_id": r.evidence_id,
                        "video_id": r.video_id,
                        "text": r.text,
                        "start": r.start,
                        "end": r.end,
                        "timestamp_url": r.timestamp_url,
                        "speaker": r.speaker,
                        "language": r.language,
                        "origin": r.origin,
                        "extraction_method": r.extraction_method,
                    });
                    if let Some(label) = &r.speaker_label {
                        item["speaker_label"] = Value::String(label.clone());
                    }
                    if !r.quality_flags.is_empty() {
                        item["quality_flags"] = json!(r.quality_flags);
                    }
                    if let Some(modality) = &r.modality {
                        item["modality"] = json!(modality);
                    }
                    if let Some(frame) = &r.frame {
                        item["frame"] = json!(frame);
                    }
                    item
                })
                .collect();
            map.insert("items".into(), Value::Array(items));
        }
        ResultFormat::Compact => {
            let mut src_index: HashMap<&str, usize> = HashMap::new();
            let mut sources: Vec<Value> = Vec::new();
            let mut videos: Vec<Value> = Vec::new();
            let mut items: Vec<Value> = Vec::with_capacity(rows.len());
            for row in rows {
                let idx = if let Some(&existing) = src_index.get(row.source_id.as_str()) {
                    existing
                } else {
                    let next = sources.len();
                    src_index.insert(&row.source_id, next);
                    sources.push(Value::String(row.source_id.clone()));
                    videos.push(Value::String(row.video_id.clone()));
                    next
                };
                let ordinal: i64 = row
                    .evidence_id
                    .split_once(':')
                    .and_then(|(_, o)| o.parse().ok())
                    .unwrap_or(0);
                let short_url = format!("https://youtu.be/{}?t={}", row.video_id, row.start.floor() as i64);
                items.push(json!([idx, ordinal, row.start, row.end, row.text, short_url]));
            }
            map.insert("sources".into(), Value::Array(sources));
            map.insert("videos".into(), Value::Array(videos));
            map.insert(
                "columns".into(),
                json!(["source_index", "ordinal", "start", "end", "text", "url"]),
            );
            map.insert("items".into(), Value::Array(items));
            // Rows keep their six columns. Labels travel beside them, one per
            // item, and only when the page has any.
            if rows.iter().any(|r| r.speaker_label.is_some()) {
                map.insert(
                    "speaker_labels".into(),
                    rows.iter().map(|r| json!(r.speaker_label)).collect(),
                );
            }
            // The same shape for quality flags: an empty list where a passage has none.
            if rows.iter().any(|r| !r.quality_flags.is_empty()) {
                map.insert(
                    "quality_flags".into(),
                    rows.iter().map(|r| json!(r.quality_flags)).collect(),
                );
            }
            // And for the modality: named for every item once the page holds
            // anything other than speech, with the frame of each on-screen text.
            if rows
                .iter()
                .any(|r| r.modality.as_deref().is_some_and(|m| m != SPEECH))
            {
                map.insert(
                    "modality".into(),
                    rows.iter()
                        .map(|r| json!(r.modality.as_deref().unwrap_or(SPEECH)))
                        .collect(),
                );
                map.insert("frames".into(), rows.iter().map(|r| json!(r.frame)).collect());
            }
        }
    }
    map
}

fn page_slice(
    candidates: &[Evidence],
    window_len: usize,
    total: usize,
    request: &ResultRequest,
    truncated: bool,
    key: Option<&str>,
    groups: Option<Vec<Value>>,
    is_query_search: bool,
) -> Result<Map<String, Value>> {
    let budget = request
        .max_tokens
        .map(|t| request.max_bytes.min(4 * t))
        .unwrap_or(request.max_bytes);
    let mut meta = Map::new();
    meta.insert(
        "format".into(),
        Value::String(
            match request.format {
                ResultFormat::Compact => "compact",
                ResultFormat::Standard => "standard",
                ResultFormat::Full => "full",
            }
            .to_string(),
        ),
    );
    meta.insert("total".into(), json!(total));
    meta.insert("truncated".into(), Value::Bool(truncated));
    meta.insert(
        "verification_status".into(),
        Value::String("unverified".into()),
    );
    if let Some(k) = key {
        meta.insert("set_id".into(), Value::String(k.to_string()));
    }
    if let Some(g) = groups {
        meta.insert("groups".into(), Value::Array(g));
    }

    let start = request.offset;
    let build = |count: usize| -> Map<String, Value> {
        let end = start + count;
        let next_offset = if end < window_len { Some(end) } else { None };
        let mut obj = meta.clone();
        obj.insert(
            "partial".into(),
            Value::Bool(next_offset.is_some() || (is_query_search && truncated)),
        );
        obj.insert(
            "next_offset".into(),
            next_offset.map(|v| json!(v)).unwrap_or(Value::Null),
        );
        for (k, v) in render(&candidates[..count], request.format) {
            obj.insert(k, v);
        }
        obj
    };

    let full_page = build(candidates.len());
    let full_val = Value::Object(full_page.clone());
    let best = if json_size(&full_val) <= budget {
        Some(full_page)
    } else if candidates.is_empty() {
        None
    } else {
        let mut low: usize = 0;
        let mut high: usize = candidates.len() - 1;
        let mut found = None;
        while low <= high {
            let mid = (low + high) / 2;
            let cand = build(mid);
            if json_size(&Value::Object(cand.clone())) <= budget {
                found = Some(cand);
                low = mid + 1;
            } else if mid == 0 {
                break;
            } else {
                high = mid - 1;
            }
        }
        found
    };
    let best = best.ok_or_else(|| {
        Error::validation("Increase response budget to fit metadata and one complete passage")
    })?;
    let item_count = best
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    if !candidates.is_empty() && item_count == 0 {
        return Err(Error::validation(
            "Increase response budget to fit metadata and one complete passage",
        ));
    }
    if request.format != ResultFormat::Full {
        let full_sz = json_size(&Value::Object(render(&candidates[..item_count], ResultFormat::Full)));
        let cur_sz = json_size(&Value::Object(render(&candidates[..item_count], request.format)));
        record_savings(full_sz as i64 - cur_sz as i64);
    }
    Ok(best)
}

fn matches_language(row: &Evidence, language: &str) -> bool {
    let prefix = format!("{}-", language.to_ascii_lowercase());
    if let Some(primary) = &row.language {
        if format!("{}-", primary.to_ascii_lowercase()).starts_with(&prefix) {
            return true;
        }
    }
    if let Some(langs) = &row.languages {
        return langs
            .iter()
            .any(|tag| format!("{}-", tag.to_ascii_lowercase()).starts_with(&prefix));
    }
    false
}

pub fn research_results(
    store: &Store,
    request: ResultRequest,
    videos: Option<&[String]>,
    reuse_set_id: Option<&str>,
) -> Result<Value> {
    research_results_with_lease(store, request, videos, reuse_set_id, None)
}

pub(crate) fn research_results_with_lease(
    store: &Store,
    mut request: ResultRequest,
    videos: Option<&[String]>,
    reuse_set_id: Option<&str>,
    lease: Option<&str>,
) -> Result<Value> {
    request.validate()?;
    let effective_videos: Option<Vec<String>> = match (videos, request.videos.as_ref()) {
        (Some(scope), Some(req_v)) => {
            let allow: HashSet<&str> = req_v.iter().map(String::as_str).collect();
            Some(
                scope
                    .iter()
                    .filter(|v| allow.contains(v.as_str()))
                    .cloned()
                    .collect(),
            )
        }
        (Some(scope), None) => Some(scope.to_vec()),
        (None, Some(req_v)) => Some(req_v.clone()),
        (None, None) => None,
    };
    let mut truncated = false;
    let mut warnings = Vec::new();
    let is_query_only = request.query.is_some() && request.other_id.is_none();

    // Fast path: query-only, rank sort, no group_by, not saving -> avoid materializing 101 full rows!
    if is_query_only
        && request.sort == SortOrder::Rank
        && request.group_by.is_none()
        && !request.save
    {
        let q = request.query.as_deref().unwrap();
        if q.trim().is_empty() {
            return Err(Error::validation(
                "Search query cannot be empty. Provide at least one word to search.",
            ));
        }
        let opts = SearchOptions {
            video: request.video.as_deref(),
            channel: request.channel.as_deref(),
            language: request.language.as_deref(),
            source_id: request.source_id.as_deref(),
            source_ids: request.source_ids.as_deref(),
            match_mode: request.match_mode,
            word_mode: request.word_mode,
            alternatives: request.alternatives.as_deref(),
            videos: effective_videos.as_deref(),
            accent_insensitive: request.accent_insensitive,
            case_sensitive: request.case_sensitive,
            fuzzy: request.fuzzy,
            speakers: request.speakers.as_deref(),
            version: request.version,
            modality: request.modality.unwrap_or_default(),
        };
        let (page_rows, window_len, total, trunc) =
            store.search_window_fast(q, &opts, request.limit, request.offset)?;
        warnings = acronym_warnings(q, request.alternatives.as_deref(), request.case_sensitive);
        warnings.extend(untagged_text_warning(opts.language, opts.modality));
        let mut out = page_slice(
            &page_rows,
            window_len,
            total,
            &request,
            trunc,
            None,
            None,
            true,
        )?;
        if !warnings.is_empty() {
            out.insert("warnings".into(), json!(warnings));
        }
        return Ok(Value::Object(out));
    }

    let mut query_total: Option<usize> = None;
    let mut rows: Vec<Evidence> = if let Some(q) = &request.query {
        if q.trim().is_empty() {
            return Err(Error::validation(
                "Search query cannot be empty. Provide at least one word to search.",
            ));
        }
        let opts = SearchOptions {
            video: request.video.as_deref(),
            channel: request.channel.as_deref(),
            language: request.language.as_deref(),
            source_id: request.source_id.as_deref(),
            source_ids: request.source_ids.as_deref(),
            match_mode: request.match_mode,
            word_mode: request.word_mode,
            alternatives: request.alternatives.as_deref(),
            videos: effective_videos.as_deref(),
            accent_insensitive: request.accent_insensitive,
            case_sensitive: request.case_sensitive,
            fuzzy: request.fuzzy,
            speakers: request.speakers.as_deref(),
            version: request.version,
            modality: request.modality.unwrap_or_default(),
        };
        let (hits, total_hits, trunc) =
            store.search_window_with_total(q, &opts, request.other_id.is_none())?;
        truncated = trunc;
        warnings = acronym_warnings(q, request.alternatives.as_deref(), request.case_sensitive);
        warnings.extend(untagged_text_warning(opts.language, opts.modality));
        if request.other_id.is_none() {
            query_total = Some(total_hits);
            hits
        } else {
            let ids: Vec<String> = hits.into_iter().map(|r| r.evidence_id).collect();
            let merged = apply_set_op(store, ids, &request, &mut truncated)?;
            store.resolve(&merged)?
        }
    } else if let Some(sid) = &request.set_id {
        let (ids, t) = load_set(store, sid)?;
        truncated = t;
        let merged = apply_set_op(store, ids, &request, &mut truncated)?;
        store.resolve(&merged)?
    } else {
        let mut seen = HashSet::new();
        let mut ids = Vec::new();
        for id in request.evidence_ids.as_ref().unwrap() {
            if seen.insert(id.clone()) {
                ids.push(id.clone());
            }
        }
        let merged = apply_set_op(store, ids, &request, &mut truncated)?;
        store.resolve(&merged)?
    };

    if !is_query_only {
        if let Some(v) = &request.video {
            rows.retain(|r| &r.video == v);
        }
        if let Some(vs) = &effective_videos {
            let set: HashSet<&str> = vs.iter().map(String::as_str).collect();
            rows.retain(|r| set.contains(r.video.as_str()));
        }
        if let Some(sid) = &request.source_id {
            rows.retain(|r| &r.source_id == sid);
        }
        if let Some(sids) = &request.source_ids {
            let set: HashSet<&str> = sids.iter().map(String::as_str).collect();
            rows.retain(|r| set.contains(r.source_id.as_str()));
        }
        if let Some(ch) = &request.channel {
            rows.retain(|r| r.channel.as_deref() == Some(ch.as_str()));
        }
        if let Some(lang) = &request.language {
            rows.retain(|r| matches_language(r, lang));
        }
        if let Some(names) = &request.speakers {
            let names = speaker_candidates(names)?;
            rows.retain(|r| {
                let effective = r.speaker_label.as_ref().or(r.speaker.as_ref());
                effective.is_some_and(|name| names.contains(name))
            });
        }
        // The caller named these citations, so on-screen text among them is
        // kept unless a modality narrows them.
        if let Some(modality) = request.modality {
            rows.retain(|r| modality.holds(r.modality.as_deref()));
        }
    }
    if request.modality == Some(Modality::Speech) {
        // Asked for speech and nothing else: the items are what they always were.
        rows.iter_mut().for_each(|r| r.modality = None);
    } else {
        name_modalities(&mut rows, request.modality.is_some());
    }

    match request.sort {
        SortOrder::Rank => {}
        SortOrder::Time => {
            rows.sort_by(|a, b| {
                let oa: i64 = a
                    .evidence_id
                    .split_once(':')
                    .and_then(|(_, o)| o.parse().ok())
                    .unwrap_or(0);
                let ob: i64 = b
                    .evidence_id
                    .split_once(':')
                    .and_then(|(_, o)| o.parse().ok())
                    .unwrap_or(0);
                a.video_id
                    .cmp(&b.video_id)
                    .then_with(|| a.start.total_cmp(&b.start))
                    .then_with(|| oa.cmp(&ob))
            });
        }
        SortOrder::Publication => {
            rows.sort_by(|a, b| {
                let pa = a.published_at.as_deref().unwrap_or("");
                let pb = b.published_at.as_deref().unwrap_or("");
                pb.cmp(pa)
            });
        }
        SortOrder::Channel => {
            rows.sort_by(|a, b| {
                let ca = a.channel.as_deref().unwrap_or("");
                let cb = b.channel.as_deref().unwrap_or("");
                ca.cmp(cb)
            });
        }
    }

    let groups = request.group_by.map(|gb| {
        let mut counts: Vec<(Option<String>, usize)> = Vec::new();
        let mut idx_map: HashMap<Option<String>, usize> = HashMap::new();
        for row in &rows {
            let key = match gb {
                GroupBy::Channel => row.channel.clone(),
                GroupBy::VideoId => Some(row.video_id.clone()),
                GroupBy::Language => row.language.clone(),
            };
            if let Some(&pos) = idx_map.get(&key) {
                counts[pos].1 += 1;
            } else {
                idx_map.insert(key.clone(), counts.len());
                counts.push((key, 1));
            }
        }
        counts.into_iter().map(|(k, c)| json!([k, c])).collect()
    });

    let window_len = rows.len();
    let total = query_total.unwrap_or(window_len);
    let start = request.offset.min(window_len);
    let end = (start + request.limit).min(window_len);
    let placeholder = if request.save {
        Some("00000000000000000000000000000000")
    } else {
        None
    };
    let mut out = page_slice(
        &rows[start..end],
        window_len,
        total,
        &request,
        truncated,
        placeholder,
        groups,
        is_query_only,
    )?;

    if request.save {
        let final_ids: Vec<String> = rows.iter().map(|r| r.evidence_id.clone()).collect();
        let mut reused = None;
        if let Some(prev) = reuse_set_id {
            if let Ok((existing_ids, existing_trunc)) = load_set(store, prev) {
                if existing_ids == final_ids && existing_trunc == truncated {
                    reused = Some(prev.to_string());
                }
            }
        }
        let sid = match reused {
            Some(r) => r,
            None => save_set_with_lease(store, &final_ids, truncated, lease)?,
        };
        out.insert("set_id".into(), Value::String(sid));
    }
    if !warnings.is_empty() {
        out.insert("warnings".into(), json!(warnings));
    }
    Ok(Value::Object(out))
}

fn apply_set_op(
    store: &Store,
    ids: Vec<String>,
    request: &ResultRequest,
    truncated: &mut bool,
) -> Result<Vec<String>> {
    let Some(other_id) = &request.other_id else {
        return Ok(ids);
    };
    let (other, incomplete) = load_set(store, other_id)?;
    *truncated = *truncated || incomplete;
    let membership: HashSet<String> = other.iter().cloned().collect();
    match request.operation.unwrap() {
        SetOp::Union => {
            let mut seen = HashSet::new();
            let mut merged = Vec::new();
            for item in ids.into_iter().chain(other) {
                if seen.insert(item.clone()) {
                    merged.push(item);
                }
            }
            Ok(merged)
        }
        SetOp::Intersection => Ok(ids
            .into_iter()
            .filter(|k| membership.contains(k))
            .collect()),
        SetOp::Exclude => Ok(ids
            .into_iter()
            .filter(|k| !membership.contains(k))
            .collect()),
    }
}
