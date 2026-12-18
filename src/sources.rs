use std::collections::HashSet;

use jiff::{SignedDuration, Timestamp, fmt::temporal::DateTimePrinter, tz::Offset};
use rusqlite::{Connection, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::datetime::parse_rfc3339;
use crate::db::Store;
use crate::error::{Error, Result};
use crate::evidence::{
    Acquisition, Chapter, Provenance, validate_language, validate_languages, validate_limit,
    validate_offset, validate_source_id, video_id,
};
use crate::search::{Modality, SPEECH, Version, language_condition, source_condition};

pub const ACTIVE: &str = "(s.expires_at IS NULL OR s.expires_at>?)";

pub fn now_utc() -> Timestamp {
    Timestamp::now()
}

pub fn iso_micros(dt: Timestamp) -> String {
    // Stored deadlines compare as text, so retain six digits and the numeric UTC offset.
    DateTimePrinter::new()
        .precision(Some(6))
        .timestamp_with_offset_to_string(&dt, Offset::UTC)
}

/// The time a read uses to tell active sources from expired ones. A named
/// source must be active. Its modality is not checked: use this for source
/// management and for reads by citation, which serve every modality.
pub fn read_snapshot(db: &Connection, source_id: Option<&str>) -> Result<String> {
    read_snapshot_sources(db, source_id, None, Modality::Any)
}

/// As `read_snapshot`, for a read that returns passages of one modality. A
/// named source that holds the other kind is refused with a fixed error, so a
/// caller never mistakes an empty page for a video with nothing in it.
pub fn read_snapshot_sources(
    db: &Connection,
    source_id: Option<&str>,
    source_ids: Option<&[String]>,
    modality: Modality,
) -> Result<String> {
    let stamp = iso_micros(now_utc());
    let mut ids: Vec<String> = Vec::new();
    if let Some(sid) = source_id {
        ids.push(validate_source_id(sid)?);
    }
    if let Some(sids) = source_ids {
        for sid in sids {
            let valid = validate_source_id(sid)?;
            if !ids.contains(&valid) {
                ids.push(valid);
            }
        }
    }
    if ids.is_empty() {
        return Ok(stamp);
    }
    if db.is_autocommit() {
        db.execute_batch("BEGIN")?;
    }
    let sql = format!("SELECT s.modality FROM sources s WHERE s.id=? AND {ACTIVE}");
    let mut stmt = db.prepare(&sql)?;
    for sid in ids {
        let found: Option<String> = stmt
            .query_row(rusqlite::params![sid, &stamp], |r| r.get(0))
            .ok();
        let Some(found) = found else {
            return Err(Error::source_unavailable("Source unavailable or expired"));
        };
        if !modality.accepts(&found) {
            return Err(modality.refusal());
        }
    }
    Ok(stamp)
}

pub fn deadlines(
    meta: &Provenance,
    stamp: Timestamp,
    enriched: bool,
    no_expiry: bool,
) -> (Option<String>, Option<String>, Option<String>) {
    if meta.extraction_method == "youtube_captions"
        || (enriched && !no_expiry && meta.extraction_method != "fixture")
    {
        return (
            Some(iso_micros(stamp)),
            Some(iso_micros(stamp + SignedDuration::from_hours(25 * 24))),
            Some(iso_micros(stamp + SignedDuration::from_hours(30 * 24))),
        );
    }
    (None, None, None)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Source {
    pub origin: String,
    pub channel: Option<String>,
    pub title: Option<String>,
    pub published_at: Option<String>,
    pub language: Option<String>,
    pub languages: Option<Vec<String>>,
    pub extraction_method: String,
    pub track_id: Option<String>,
    pub model: Option<String>,
    pub model_revision: Option<String>,
    pub acquisition: Option<Acquisition>,
    pub source_id: String,
    pub video_id: String,
    pub added: String,
    pub segments: i64,
    pub chapters: Vec<Chapter>,
    pub refreshed_at: Option<String>,
    pub refresh_after: Option<String>,
    pub expires_at: Option<String>,
    #[serde(skip)]
    pub last_end: Option<f64>,
    /// Manual speaker labels on this version, in order of first appearance.
    /// Filled by `inspect` and omitted while the version has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speaker_labels: Vec<SpeakerLabelCount>,
    /// `speech` or `visual`. Named on every source of a page that holds a
    /// visual source and left out otherwise, so a page of transcripts
    /// serializes exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modality: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpeakerLabelCount {
    pub speaker: String,
    pub passages: i64,
}

impl Source {
    /// The slim `view="summary"` row.
    pub fn summary(&self) -> Value {
        let mut row = json!({
            "source_id": self.source_id,
            "video_id": self.video_id,
            "title": self.title,
            "channel": self.channel,
            "language": self.language,
            "languages": self.languages,
            "segments": self.segments,
            "added_at": self.added,
            "last_end": self.last_end,
        });
        if let Some(modality) = &self.modality {
            row["extraction_method"] = json!(self.extraction_method);
            row["modality"] = json!(modality);
        }
        row
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Removal {
    pub dry_run: bool,
    pub source_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanguageCount {
    pub language: Option<String>,
    pub segments: i64,
}

pub struct Sources {
    store: Store,
}

impl Sources {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// The videos among these that have an active source of the modality.
    pub fn indexed_videos(
        &self,
        videos: &[String],
        language: Option<&str>,
        modality: Modality,
    ) -> Result<Vec<String>> {
        if videos.is_empty() {
            return Ok(Vec::new());
        }
        if videos.len() > 100 {
            return Err(Error::validation("Too many videos"));
        }
        let ids: Vec<String> = videos
            .iter()
            .map(|v| video_id(v))
            .collect::<Result<Vec<_>>>()?;
        let marks = vec!["?"; ids.len()].join(",");
        let mut lang_filter = String::new();
        let mut lang_params = Vec::new();
        if let Some(lang) = language {
            let (lsql, lparams) = language_condition(lang)?;
            lang_filter = format!(
                " AND EXISTS (SELECT 1 FROM passages p WHERE p.source_id=s.id AND {lsql})"
            );
            lang_params = lparams;
        }
        let db = self.store.connect()?;
        let stamp = read_snapshot(&db, None)?;
        let sql = format!(
            "SELECT DISTINCT s.video FROM sources s WHERE s.video IN ({marks}) AND {ACTIVE} AND {}{lang_filter}",
            modality.sources()
        );
        let mut params: Vec<String> = Vec::with_capacity(ids.len() + 1 + lang_params.len());
        params.extend(ids.iter().cloned());
        params.push(stamp);
        params.extend(lang_params);
        let mut stmt = db.prepare(&sql)?;
        let active: HashSet<String> = stmt
            .query_map(params_from_iter(params.iter()), |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(ids.into_iter().filter(|v| active.contains(v)).collect())
    }

    pub fn list_languages(
        &self,
        video: Option<&str>,
        source_id: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<LanguageCount>> {
        let limit = validate_limit(limit)? as i64;
        let offset = validate_offset(offset)? as i64;
        // Languages describe speech. On-screen text has none and is never counted.
        let mut conditions = vec![ACTIVE.to_string(), Modality::Speech.sources().to_string()];
        let mut params: Vec<String> = Vec::new();
        if let Some(v) = video {
            conditions.push("s.video=?".into());
            params.push(video_id(v)?);
        }
        if let Some(sid) = source_id {
            conditions.push("s.id=?".into());
            params.push(validate_source_id(sid)?);
        }
        let where_clause = conditions.join(" AND ");
        let sql = format!(
            "WITH tags AS (\
                SELECT lower(p.language) AS tag FROM passages p JOIN sources s ON s.id=p.source_id \
                WHERE {where_clause} AND p.language IS NOT NULL \
                UNION ALL \
                SELECT lower(j.value) AS tag FROM passages p JOIN sources s ON s.id=p.source_id, \
                json_each(s.languages) j WHERE {where_clause} AND p.language IS NULL AND s.languages IS NOT NULL \
                UNION ALL \
                SELECT lower(s.language) AS tag FROM passages p JOIN sources s ON s.id=p.source_id \
                WHERE {where_clause} AND p.language IS NULL AND s.languages IS NULL\
            ) SELECT tag, count(*) AS total FROM tags GROUP BY tag ORDER BY total DESC,tag LIMIT ? OFFSET ?"
        );
        // Counts every passage in scope, so it runs under the read time limit.
        let db = self.store.read()?;
        let stamp = read_snapshot_sources(&db, source_id, None, Modality::Speech)?;
        let mut all_params: Vec<rusqlite::types::Value> = Vec::new();
        for _ in 0..3 {
            all_params.push(rusqlite::types::Value::Text(stamp.clone()));
            for p in &params {
                all_params.push(rusqlite::types::Value::Text(p.clone()));
            }
        }
        all_params.push(rusqlite::types::Value::Integer(limit));
        all_params.push(rusqlite::types::Value::Integer(offset));
        let mut stmt = db.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(all_params.iter()), |r| {
                Ok(LanguageCount {
                    language: r.get(0)?,
                    segments: r.get(1)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_sources(
        &self,
        video: Option<&str>,
        source_id: Option<&str>,
        extraction_method: Option<&str>,
        added_after: Option<&str>,
        added_before: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Source>> {
        let (rows, _) = self.list_sources_page(
            video,
            source_id,
            extraction_method,
            None,
            added_after,
            added_before,
            limit,
            offset,
        )?;
        Ok(rows)
    }

    #[allow(clippy::too_many_arguments)]
    /// Sources of every modality. A `version` is a kind of transcript, so that
    /// filter lists speech sources only.
    pub fn list_sources_page(
        &self,
        video: Option<&str>,
        source_id: Option<&str>,
        extraction_method: Option<&str>,
        version: Option<Version>,
        added_after: Option<&str>,
        added_before: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Source>, i64)> {
        let limit = validate_limit(limit)? as i64;
        let offset = validate_offset(offset)? as i64;
        let mut conditions = vec![ACTIVE.to_string()];
        let mut params: Vec<String> = Vec::new();
        if let Some(v) = video {
            conditions.push("s.video=?".into());
            params.push(video_id(v)?);
        }
        if let Some(sid) = source_id {
            conditions.push("s.id=?".into());
            params.push(validate_source_id(sid)?);
        }
        if let Some(m) = extraction_method {
            if m.is_empty() || m.chars().count() > 64 {
                return Err(Error::validation("Invalid extraction_method"));
            }
            conditions.push("s.extraction_method=?".into());
            params.push(m.to_string());
        }
        if version.is_some() {
            let (speech, stamped) = source_condition(Modality::Speech, version);
            conditions.push(speech);
            if stamped {
                params.push(iso_micros(now_utc()));
            }
        }
        let start_dt = match added_after {
            Some(s) => Some(
                parse_rfc3339(s)
                    .ok_or_else(|| Error::validation("added_after must be an aware RFC3339 datetime"))?,
            ),
            None => None,
        };
        let end_dt = match added_before {
            Some(s) => Some(
                parse_rfc3339(s)
                    .ok_or_else(|| Error::validation("added_before must be an aware RFC3339 datetime"))?,
            ),
            None => None,
        };
        if let (Some(a), Some(b)) = (start_dt, end_dt) {
            if a >= b {
                return Err(Error::validation("added_after must precede added_before"));
            }
        }
        if let Some(a) = start_dt {
            conditions.push("julianday(s.added)>=julianday(?)".into());
            params.push(a.format_utc("+00:00"));
        }
        if let Some(b) = end_dt {
            conditions.push("julianday(s.added)<julianday(?)".into());
            params.push(b.format_utc("+00:00"));
        }
        let where_clause = conditions.join(" AND ");
        let count_sql = format!("SELECT count(*) FROM sources s WHERE {where_clause}");
        let sql = format!(
            "SELECT s.id,s.video,s.added,s.origin,s.language,s.languages,\
             s.channel,s.title,s.published_at,s.extraction_method,s.track_id,s.model,\
             s.model_revision,s.refreshed_at,s.refresh_after,s.expires_at,s.acquisition,s.chapters,\
             (SELECT count(*) FROM passages p WHERE p.source_id=s.id) segments,\
             (SELECT max(p.end) FROM passages p WHERE p.source_id=s.id) last_end,s.modality \
             FROM sources s WHERE {where_clause} ORDER BY s.added DESC,s.id LIMIT ? OFFSET ?"
        );
        let db = self.store.connect()?;
        if db.is_autocommit() {
            db.execute_batch("BEGIN")?;
        }
        let stamp = read_snapshot(&db, source_id)?;
        let mut count_params: Vec<rusqlite::types::Value> = Vec::with_capacity(params.len() + 1);
        count_params.push(rusqlite::types::Value::Text(stamp.clone()));
        for p in &params {
            count_params.push(rusqlite::types::Value::Text(p.clone()));
        }
        let total: i64 = db.query_row(&count_sql, params_from_iter(count_params.iter()), |r| r.get(0))?;

        let mut all_params = count_params;
        all_params.push(rusqlite::types::Value::Integer(limit));
        all_params.push(rusqlite::types::Value::Integer(offset));
        let mut out = Vec::new();
        {
            let mut stmt = db.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(all_params.iter()), |r| {
                let raw_langs: Option<String> = r.get(5)?;
                let raw_acq: Option<String> = r.get(16)?;
                let raw_ch: String = r.get(17)?;
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    raw_langs,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, Option<String>>(12)?,
                    r.get::<_, Option<String>>(13)?,
                    r.get::<_, Option<String>>(14)?,
                    r.get::<_, Option<String>>(15)?,
                    raw_acq,
                    raw_ch,
                    r.get::<_, i64>(18)?,
                    r.get::<_, Option<f64>>(19)?,
                    r.get::<_, String>(20)?,
                ))
            })?;
            for row in rows {
                let (
                    source_id,
                    video_id,
                    added,
                    origin,
                    language,
                    raw_langs,
                    channel,
                    title,
                    published_at,
                    extraction_method,
                    track_id,
                    model,
                    model_revision,
                    refreshed_at,
                    refresh_after,
                    expires_at,
                    raw_acq,
                    raw_ch,
                    segments,
                    last_end,
                    modality,
                ) = row?;
                let languages: Option<Vec<String>> = match raw_langs {
                    Some(s) => Some(serde_json::from_str(&s).unwrap_or_default()),
                    None => None,
                };
                let acquisition: Option<Acquisition> = match raw_acq {
                    Some(s) => serde_json::from_str(&s).ok(),
                    None => None,
                };
                let chapters: Vec<Chapter> = serde_json::from_str(&raw_ch).unwrap_or_default();
                out.push(Source {
                    origin,
                    channel,
                    title,
                    published_at,
                    language,
                    languages,
                    extraction_method,
                    track_id,
                    model,
                    model_revision,
                    acquisition,
                    source_id,
                    video_id,
                    added,
                    segments,
                    chapters,
                    refreshed_at,
                    refresh_after,
                    expires_at,
                    last_end,
                    speaker_labels: Vec::new(),
                    modality: (modality != SPEECH).then_some(modality),
                });
            }
        }
        let _ = db.execute_batch("ROLLBACK");
        // Once a visual source is on the page, every source names its modality.
        if out.iter().any(|source| source.modality.is_some()) {
            for source in &mut out {
                source.modality.get_or_insert_with(|| SPEECH.to_string());
            }
        }
        Ok((out, total))
    }

    pub fn inspect(&self, source_id: &str) -> Result<Source> {
        let mut found = self.list_sources(None, Some(source_id), None, None, None, 20, 0)?;
        if found.is_empty() {
            return Err(Error::source_unavailable("Source unavailable or expired"));
        }
        let mut source = found.remove(0);
        let db = self.store.connect()?;
        let mut stmt = db.prepare(
            "SELECT speaker,count(*) FROM speaker_labels WHERE source_id=? \
             GROUP BY speaker ORDER BY min(ordinal)",
        )?;
        source.speaker_labels = stmt
            .query_map([&source.source_id], |r| {
                Ok(SpeakerLabelCount {
                    speaker: r.get(0)?,
                    passages: r.get(1)?,
                })
            })?
            .collect::<std::result::Result<_, _>>()?;
        Ok(source)
    }

    pub fn set_languages(&self, source_id: &str, languages: &[String]) -> Result<Source> {
        let sid = validate_source_id(source_id)?;
        let normalized = validate_languages(languages)?;
        let json_langs = serde_json::to_string(&normalized)
            .map_err(|e| Error::runtime(e.to_string()))?;
        let db = self.store.connect()?;
        db.execute_batch("BEGIN IMMEDIATE")?;
        let stamp = iso_micros(now_utc());
        let sql = format!("SELECT s.modality FROM sources s WHERE s.id=? AND {ACTIVE}");
        let found: Option<String> = db
            .query_row(&sql, rusqlite::params![&sid, &stamp], |r| r.get(0))
            .ok();
        let Some(found) = found else {
            let _ = db.execute_batch("ROLLBACK");
            return Err(Error::source_unavailable("Source unavailable or expired"));
        };
        // Languages describe speech. On-screen text has none to set.
        if !Modality::Speech.accepts(&found) {
            let _ = db.execute_batch("ROLLBACK");
            return Err(Modality::Speech.refusal());
        }
        db.execute(
            "UPDATE sources SET languages=? WHERE id=?",
            rusqlite::params![json_langs, &sid],
        )?;
        db.execute_batch("COMMIT")?;
        self.inspect(&sid)
    }

    pub fn is_enriched(&self, source_id: &str) -> Result<bool> {
        let sid = validate_source_id(source_id)?;
        let db = self.store.connect()?;
        let stamp = read_snapshot(&db, Some(&sid))?;
        let sql = format!("SELECT s.enriched FROM sources s WHERE s.id=? AND {ACTIVE}");
        let val: Option<i64> = db
            .query_row(&sql, rusqlite::params![&sid, &stamp], |r| r.get(0))
            .ok();
        match val {
            Some(v) => Ok(v != 0),
            None => Err(Error::source_unavailable("Source unavailable or expired")),
        }
    }

    pub fn delete(&self, source_id: &str, confirm: bool) -> Result<Removal> {
        if !confirm {
            return Err(Error::validation(
                "Confirm permanent deletion of this exact source ID",
            ));
        }
        let sid = validate_source_id(source_id)?;
        self.remove(Some(&sid), false, 1)
    }

    pub fn expire(&self, dry_run: bool, limit: i64) -> Result<Removal> {
        let limit = validate_limit(limit)?;
        self.remove(None, dry_run, limit)
    }

    fn remove(&self, source_id: Option<&str>, dry_run: bool, limit: usize) -> Result<Removal> {
        let db = self.store.connect()?;
        db.execute_batch("BEGIN IMMEDIATE")?;
        let ids: Vec<String> = if let Some(sid) = source_id {
            let mut stmt = db.prepare("SELECT id FROM sources WHERE id=?")?;
            let out: Vec<String> = stmt
                .query_map([sid], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            out
        } else {
            let stamp = iso_micros(now_utc());
            let mut stmt = db.prepare(
                "SELECT id FROM sources WHERE expires_at<=? ORDER BY expires_at,id LIMIT ?",
            )?;
            let out: Vec<String> = stmt
                .query_map(rusqlite::params![stamp, limit as i64], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            out
        };
        if source_id.is_some() && ids.is_empty() {
            let _ = db.execute_batch("ROLLBACK");
            return Err(Error::validation("Source unavailable"));
        }
        if !ids.is_empty() && !dry_run {
            for sid in &ids {
                // Explicit so a connection without foreign keys leaves nothing behind.
                db.execute("DELETE FROM speaker_labels WHERE source_id=?", [sid])?;
                db.execute("DELETE FROM passage_flags WHERE source_id=?", [sid])?;
                db.execute("DELETE FROM passage_frames WHERE source_id=?", [sid])?;
                db.execute("DELETE FROM frame_notes WHERE source_id=?", [sid])?;
                db.execute("DELETE FROM passages WHERE source_id=?", [sid])?;
                // Each frame queues its image for deletion once nothing else refers to it.
                db.execute("DELETE FROM frames WHERE source_id=?", [sid])?;
                db.execute("DELETE FROM source_media WHERE source_id=?", [sid])?;
            }
            for sid in &ids {
                db.execute("DELETE FROM sources WHERE id=?", [sid])?;
            }
            db.execute("INSERT INTO transcript_fts(transcript_fts) VALUES('optimize')", [])?;
            db.execute("UPDATE cache_epoch SET generation=generation+1", [])?;
        }
        db.execute_batch("COMMIT")?;
        drop(db);
        // The rows are gone either way. A file that cannot be removed now stays
        // queued, and the worker's sweep tries again.
        let _ = crate::media::purge(&self.store);
        Ok(Removal {
            dry_run,
            source_ids: ids,
        })
    }

    pub fn validate_lang_opt(lang: Option<&str>) -> Result<Option<String>> {
        lang.map(validate_language).transpose()
    }
}
