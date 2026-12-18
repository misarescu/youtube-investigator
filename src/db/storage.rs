use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, Row, params_from_iter};

use crate::config::Settings;
use crate::db::migrate::migrate;
use crate::db::readers::{PoolGuard, ReadConn, Readers, readers};
use crate::error::{EVIDENCE_ID_ERROR, Error, Result};
use crate::evidence::{
    ASR_METHOD, Acquisition, Chapter, Evidence, Provenance, Receipt, Segment, id_re, name_modalities,
    validate_chapters, validate_source_id, version_id, video_id,
};
use crate::search::{
    Matcher, Modality, OCR, SPEECH, SearchOptions, Version, search_clause, search_clause_parts,
    source_condition,
};
use crate::sources::{self, ACTIVE};

/// One passage row with its source. It binds the read time first.
pub(crate) const SELECT_SQL: &str = "SELECT p.ordinal,p.start,p.end,p.text,p.speaker,p.confidence,p.source_id,\
    coalesce(p.language,s.language) language,s.languages,s.video,s.origin,s.added,s.channel,\
    s.title,s.published_at,s.extraction_method,s.track_id,s.model,s.model_revision,s.acquisition,\
    (SELECT l.speaker FROM speaker_labels l WHERE l.source_id=p.source_id AND l.ordinal=p.ordinal),\
    (SELECT group_concat(f.flag) FROM passage_flags f WHERE f.source_id=p.source_id AND f.ordinal=p.ordinal),\
    s.modality,\
    CASE WHEN s.modality<>'speech' THEN (SELECT k.frame FROM passage_frames k \
    WHERE k.source_id=p.source_id AND k.ordinal=p.ordinal) END \
    FROM passages p JOIN sources s ON s.id=p.source_id AND (s.expires_at IS NULL OR s.expires_at>?) ";

/// Create a missing database file readable by its owner alone. SQLite gives the
/// journal and WAL files the same mode. An existing file keeps the mode it has.
fn create_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Any failure is reported by the open that follows.
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path);
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[derive(Clone)]
pub struct Store {
    pub settings: Settings,
    pub path: PathBuf,
    pool: Arc<Readers>,
}

impl Store {
    pub fn open(path: Option<PathBuf>, settings: Settings) -> Result<Self> {
        let db_path = path.unwrap_or_else(|| settings.evidence_db.clone());
        let pool = readers(&db_path, Some(settings.reader_pool_size));
        let store = Self {
            settings,
            path: db_path,
            pool,
        };
        crate::media::prepare(&store.settings)?;
        let conn = store.connect()?;
        migrate(&conn)?;
        Ok(store)
    }

    /// Open without re-running `migrate()` (used when sharing an already-migrated workspace).
    pub fn attach(path: PathBuf, settings: Settings) -> Self {
        let pool = readers(&path, Some(settings.reader_pool_size));
        Self {
            settings,
            path,
            pool,
        }
    }

    pub fn pooled(&self) -> PoolGuard {
        self.pool.pooled()
    }

    pub fn reader_pool(&self) -> &Arc<Readers> {
        &self.pool
    }

    /// Borrow a pooled read connection bounded by `READ_TIMEOUT`.
    pub fn read(&self) -> Result<ReadConn> {
        self.pool
            .read(Duration::from_secs(self.settings.read_timeout))
    }

    pub fn connect(&self) -> Result<Connection> {
        create_private(&self.path);
        let conn = Connection::open(&self.path)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON; PRAGMA trusted_schema=OFF;",
        )?;
        Ok(conn)
    }

    pub fn enable_wal(&self) -> Result<()> {
        let conn = self.connect()?;
        let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(Error::runtime("Unable to enable remote workspace WAL"));
        }
        Ok(())
    }

    pub fn cache_epoch(&self) -> Result<i64> {
        let conn = self.connect()?;
        Ok(conn.query_row("SELECT generation FROM cache_epoch", [], |r| r.get(0))?)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_with_hook<F>(
        &self,
        video: &str,
        rows: Vec<Segment>,
        mut provenance: Provenance,
        chapters: &[Chapter],
        enriched: bool,
        no_expiry: bool,
        refreshing: Option<&str>,
        on_save: Option<F>,
    ) -> Result<Receipt>
    where
        F: FnOnce(&Connection, &str) -> Result<()>,
    {
        let v = video_id(video)?;
        provenance.validate_and_normalize()?;
        if no_expiry && provenance.extraction_method == "youtube_captions" {
            return Err(Error::validation(
                "no_expiry applies only to local imports, not live YouTube captions",
            ));
        }
        if rows.is_empty() || rows.len() > self.settings.max_segments {
            return Err(Error::validation(format!(
                "Expected 1–{} segments",
                self.settings.max_segments
            )));
        }
        for s in &rows {
            s.validate()?;
        }
        validate_chapters(chapters)?;
        let chapter_json =
            serde_json::to_string(chapters).map_err(|e| Error::runtime(e.to_string()))?;
        let mut total_bytes: usize = 0;
        for s in &rows {
            let sz = serde_json::to_string(s)
                .map_err(|e| Error::runtime(e.to_string()))?
                .len();
            total_bytes += sz;
            if total_bytes > self.settings.max_transcript_bytes {
                return Err(Error::validation(
                    "Transcript exceeds configured byte limit",
                ));
            }
        }
        if !chapters.is_empty() && total_bytes + chapter_json.len() > self.settings.max_transcript_bytes
        {
            return Err(Error::validation(
                "Transcript exceeds configured byte limit",
            ));
        }

        // Stable sort by start time only so equal-start cues preserve input order.
        let mut sorted = rows;
        sorted.sort_by(|a, b| a.start.total_cmp(&b.start));

        let sid = version_id(&v, &provenance, &sorted, chapters);
        let languages_json = match &provenance.languages {
            Some(langs) if !langs.is_empty() => {
                Some(serde_json::to_string(langs).map_err(|e| Error::runtime(e.to_string()))?)
            }
            _ => None,
        };
        let acq_json = match &provenance.acquisition {
            Some(acq) => {
                Some(serde_json::to_string(acq).map_err(|e| Error::runtime(e.to_string()))?)
            }
            None => None,
        };

        let db = self.connect()?;
        db.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> Result<Receipt> {
            let stamp = sources::now_utc();
            let stamp_iso = sources::iso_micros(stamp);
            let (refreshed_at, mut refresh_after, mut expires_at) =
                sources::deadlines(&provenance, stamp, enriched, no_expiry);
            if let Some(ref_id) = refreshing {
                let sql = format!("SELECT 1 FROM sources s WHERE s.id=? AND {ACTIVE}");
                let ok: Option<i64> = db
                    .query_row(&sql, rusqlite::params![ref_id, &stamp_iso], |r| r.get(0))
                    .ok();
                if ok.is_none() {
                    return Err(Error::validation(
                        "Source unavailable or expired during refresh",
                    ));
                }
            }
            let inserted = db.execute(
                "INSERT INTO sources(id,video,origin,added,channel,published_at,language,\
                 extraction_method,track_id,model,model_revision,refreshed_at,refresh_after,expires_at,\
                 acquisition,chapters,title,enriched,languages) \
                 VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO NOTHING",
                rusqlite::params![
                    &sid,
                    &v,
                    &provenance.origin,
                    &stamp_iso,
                    &provenance.channel,
                    &provenance.published_at,
                    &provenance.language,
                    &provenance.extraction_method,
                    &provenance.track_id,
                    &provenance.model,
                    &provenance.model_revision,
                    &refreshed_at,
                    &refresh_after,
                    &expires_at,
                    &acq_json,
                    &chapter_json,
                    &provenance.title,
                    i64::from(enriched),
                    &languages_json,
                ],
            )?;
            let duplicate = inserted == 0;
            if !duplicate {
                let mut stmt = db.prepare_cached(
                    "INSERT INTO passages(source_id,ordinal,start,end,text,speaker,confidence,language) \
                     VALUES (?,?,?,?,?,?,?,?)",
                )?;
                for (idx, s) in sorted.iter().enumerate() {
                    stmt.execute(rusqlite::params![
                        &sid,
                        (idx + 1) as i64,
                        s.start,
                        s.end,
                        &s.text,
                        &s.speaker,
                        s.confidence,
                        &s.language,
                    ])?;
                }
            } else if expires_at.is_some() {
                // A fresh caption download or metadata lookup can renew the
                // same version without changing its original extraction time.
                db.execute(
                    "UPDATE sources SET refreshed_at=?,refresh_after=?,expires_at=?,\
                     enriched=max(enriched,?) WHERE id=?",
                    rusqlite::params![&refreshed_at, &refresh_after, &expires_at, enriched, &sid],
                )?;
            } else {
                // A local duplicate (even with no_expiry) cannot erase an
                // existing provider deadline or resurrect expired evidence.
                (refresh_after, expires_at) = db.query_row(
                    "SELECT refresh_after,expires_at FROM sources WHERE id=?",
                    [&sid],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                if expires_at.as_ref().is_some_and(|end| end <= &stamp_iso) {
                    return Err(Error::source_unavailable("Duplicate source has expired"));
                }
            }
            if let Some(hook) = on_save {
                hook(&db, &sid)?;
            }
            let duplicate_starts = sorted
                .windows(2)
                .filter(|w| w[0].start == w[1].start)
                .count();
            Ok(Receipt {
                source_id: sid,
                segments: sorted.len(),
                duplicate,
                duplicate_starts,
                channel: provenance.channel,
                title: provenance.title,
                published_at: provenance.published_at,
                refresh_after,
                expires_at,
                warnings: Vec::new(),
            })
        })();
        match res {
            Ok(receipt) => {
                db.execute_batch("COMMIT")?;
                Ok(receipt)
            }
            Err(e) => {
                let _ = db.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    pub fn save(
        &self,
        video: &str,
        rows: Vec<Segment>,
        provenance: Provenance,
        chapters: &[Chapter],
        enriched: bool,
        no_expiry: bool,
    ) -> Result<Receipt> {
        self.save_with_hook(
            video,
            rows,
            provenance,
            chapters,
            enriched,
            no_expiry,
            None,
            None::<fn(&Connection, &str) -> Result<()>>,
        )
    }

    pub fn row_to_evidence(row: &Row<'_>) -> rusqlite::Result<Evidence> {
        let ordinal: i64 = row.get(0)?;
        let start: f64 = row.get(1)?;
        let end: f64 = row.get(2)?;
        let text: String = row.get(3)?;
        let speaker: Option<String> = row.get(4)?;
        let confidence: Option<f64> = row.get(5)?;
        let source_id: String = row.get(6)?;
        let language: Option<String> = row.get(7)?;
        let raw_langs: Option<String> = row.get(8)?;
        let raw_video: String = row.get(9)?;
        let origin: String = row.get(10)?;
        let added: String = row.get(11)?;
        let channel: Option<String> = row.get(12)?;
        let title: Option<String> = row.get(13)?;
        let published_at: Option<String> = row.get(14)?;
        let extraction_method: String = row.get(15)?;
        let track_id: Option<String> = row.get(16)?;
        let model: Option<String> = row.get(17)?;
        let model_revision: Option<String> = row.get(18)?;
        let raw_acq: Option<String> = row.get(19)?;
        let speaker_label: Option<String> = row.get(20)?;
        // Flag names are fixed identifiers without commas, in primary key order.
        let quality_flags: Vec<String> = row
            .get::<_, Option<String>>(21)?
            .map(|raw| raw.split(',').map(str::to_owned).collect())
            .unwrap_or_default();
        // A passage of a visual source is text read off the picture.
        let modality = (row.get::<_, String>(22)? != SPEECH).then(|| OCR.to_string());
        let frame = row
            .get::<_, Option<i64>>(23)?
            .map(|ordinal| crate::visual::frame_citation(&source_id, ordinal));

        let video = if id_re().is_match(&raw_video) {
            raw_video
        } else {
            video_id(&raw_video).unwrap_or(raw_video)
        };
        let url = format!("https://www.youtube.com/watch?v={video}");
        let timestamp_url = format!("{url}&t={}s", start.floor() as i64);
        let languages: Option<Vec<String>> = raw_langs
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());
        let acquisition: Option<Acquisition> = raw_acq
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());
        Ok(Evidence {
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
            start,
            end,
            text,
            speaker,
            speaker_label,
            quality_flags,
            confidence,
            evidence_id: format!("{source_id}:{ordinal}"),
            source_id,
            video: video.clone(),
            video_id: video,
            source_url: url,
            timestamp_url,
            added: added.clone(),
            extracted_at: added,
            verification_status: "unverified".to_string(),
            related_entities: Vec::new(),
            related_claims: Vec::new(),
            modality,
            frame,
        })
    }

    /// `modality` is checked against any named source and decides whether
    /// the items name theirs. The clause carries the condition that selects.
    #[allow(clippy::too_many_arguments)]
    fn read_rows(
        &self,
        clause: &str,
        params: &[rusqlite::types::Value],
        limit: usize,
        offset: usize,
        source_id: Option<&str>,
        source_ids: Option<&[String]>,
        matcher: Option<Matcher>,
        modality: Modality,
    ) -> Result<Vec<Evidence>> {
        if !(1..=500).contains(&limit) || offset > 10_000_000 {
            return Err(Error::validation("Invalid page size or offset"));
        }
        let conn = self.read()?;
        let res = (|| -> Result<Vec<Evidence>> {
            let stamp = sources::read_snapshot_sources(&conn, source_id, source_ids, modality)?;
            let has_matcher = matcher.is_some();
            if let Some(m) = matcher {
                let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
                conn.create_scalar_function("matches_query", 1, flags, move |ctx| {
                    let s = ctx.get_raw(0).as_str()?;
                    Ok(m(s))
                })?;
            }
            let sql = format!("{SELECT_SQL}{clause} LIMIT ? OFFSET ?");
            let mut all_params: Vec<rusqlite::types::Value> =
                Vec::with_capacity(params.len() + 3);
            all_params.push(rusqlite::types::Value::Text(stamp));
            all_params.extend_from_slice(params);
            all_params.push(rusqlite::types::Value::Integer(limit as i64));
            all_params.push(rusqlite::types::Value::Integer(offset as i64));
            let rows_res: std::result::Result<Vec<Evidence>, rusqlite::Error> = {
                let mut stmt = conn.prepare_cached(&sql)?;
                let mapped = stmt.query_map(params_from_iter(all_params.iter()), Self::row_to_evidence)?;
                mapped.collect()
            };
            if has_matcher {
                let _ = conn.remove_function("matches_query", 1);
            }
            let mut rows = rows_res?;
            name_modalities(&mut rows, modality.beyond_speech());
            Ok(rows)
        })();
        if res.is_err() {
            let _ = conn.remove_function("matches_query", 1);
        }
        res
    }

    pub fn search(
        &self,
        query: &str,
        opts: &SearchOptions<'_>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Evidence>> {
        if limit > 100 {
            return Err(Error::validation("Search limit exceeds 100"));
        }
        let (clause, params, matcher) = search_clause(query, opts)?;
        let vals: Vec<rusqlite::types::Value> = params
            .into_iter()
            .map(rusqlite::types::Value::Text)
            .collect();
        self.read_rows(
            &clause,
            &vals,
            limit,
            offset,
            opts.source_id,
            opts.source_ids,
            matcher,
            opts.modality,
        )
    }

    /// Read one page and count every row the same filter matches, in one snapshot.
    #[allow(clippy::too_many_arguments)]
    fn read_page(
        &self,
        join: &str,
        where_sql: &str,
        order_sql: &str,
        params: &[rusqlite::types::Value],
        limit: usize,
        offset: usize,
        source_id: Option<&str>,
        source_ids: Option<&[String]>,
        matcher: Option<Matcher>,
        modality: Modality,
    ) -> Result<(Vec<Evidence>, usize)> {
        if !(1..=100).contains(&limit) || offset > 10_000_000 {
            return Err(Error::validation("Invalid page size or offset"));
        }
        let conn = self.read()?;
        let res = (|| -> Result<(Vec<Evidence>, usize)> {
            if conn.is_autocommit() {
                conn.execute_batch("BEGIN")?;
            }
            let stamp = sources::read_snapshot_sources(&conn, source_id, source_ids, modality)?;
            let has_matcher = matcher.is_some();
            if let Some(m) = matcher {
                let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
                conn.create_scalar_function("matches_query", 1, flags, move |ctx| {
                    let s = ctx.get_raw(0).as_str()?;
                    Ok(m(s))
                })?;
            }
            let mut filter: Vec<rusqlite::types::Value> = Vec::with_capacity(params.len() + 3);
            filter.push(rusqlite::types::Value::Text(stamp));
            filter.extend_from_slice(params);
            let mut paged = filter.clone();
            paged.push(rusqlite::types::Value::Integer(limit as i64));
            paged.push(rusqlite::types::Value::Integer(offset as i64));
            let sql =
                format!("{SELECT_SQL}{join}WHERE {where_sql} ORDER BY {order_sql} LIMIT ? OFFSET ?");
            let mut rows: Vec<Evidence> = {
                let mut stmt = conn.prepare_cached(&sql)?;
                let mapped = stmt.query_map(params_from_iter(paged.iter()), Self::row_to_evidence)?;
                mapped.collect::<std::result::Result<Vec<_>, _>>()?
            };
            name_modalities(&mut rows, modality.beyond_speech());
            // A short first page already holds every match.
            let total = if offset == 0 && rows.len() < limit {
                rows.len()
            } else {
                let count_sql = format!(
                    "SELECT count(*) FROM passages p JOIN sources s ON s.id=p.source_id \
                     AND (s.expires_at IS NULL OR s.expires_at>?) {join}WHERE {where_sql}"
                );
                let count: i64 =
                    conn.query_row(&count_sql, params_from_iter(filter.iter()), |r| r.get(0))?;
                count.max(0) as usize
            };
            if has_matcher {
                let _ = conn.remove_function("matches_query", 1);
            }
            Ok((rows, total))
        })();
        if res.is_err() {
            let _ = conn.remove_function("matches_query", 1);
        }
        res
    }

    /// Search one page and report how many passages match in total.
    pub fn search_page(
        &self,
        query: &str,
        opts: &SearchOptions<'_>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<Evidence>, usize)> {
        let parts = search_clause_parts(query, opts)?;
        let vals: Vec<rusqlite::types::Value> = parts
            .params
            .into_iter()
            .map(rusqlite::types::Value::Text)
            .collect();
        self.read_page(
            parts.join,
            &parts.where_sql,
            parts.order_sql,
            &vals,
            limit,
            offset,
            opts.source_id,
            opts.source_ids,
            parts.matcher,
            opts.modality,
        )
    }

    pub fn search_window(&self, query: &str, opts: &SearchOptions<'_>) -> Result<Vec<Evidence>> {
        let (clause, params, matcher) = search_clause(query, opts)?;
        let vals: Vec<rusqlite::types::Value> = params
            .into_iter()
            .map(rusqlite::types::Value::Text)
            .collect();
        self.read_rows(
            &clause,
            &vals,
            101,
            0,
            opts.source_id,
            opts.source_ids,
            matcher,
            opts.modality,
        )
    }

    /// Fetch up to 100 matching rows alongside the true total count in one read snapshot.
    pub fn search_window_with_total(
        &self,
        query: &str,
        opts: &SearchOptions<'_>,
        count_total: bool,
    ) -> Result<(Vec<Evidence>, usize, bool)> {
        let parts = search_clause_parts(query, opts)?;
        let vals: Vec<rusqlite::types::Value> = parts
            .params
            .into_iter()
            .map(rusqlite::types::Value::Text)
            .collect();
        let conn = self.read()?;
        let res = (|| -> Result<(Vec<Evidence>, usize, bool)> {
            if conn.is_autocommit() {
                conn.execute_batch("BEGIN")?;
            }
            let stamp = sources::read_snapshot_sources(
                &conn,
                opts.source_id,
                opts.source_ids,
                opts.modality,
            )?;
            let has_matcher = parts.matcher.is_some();
            if let Some(m) = parts.matcher {
                let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
                conn.create_scalar_function("matches_query", 1, flags, move |ctx| {
                    let s = ctx.get_raw(0).as_str()?;
                    Ok(m(s))
                })?;
            }
            let clause = format!(
                "{}WHERE {} ORDER BY {}",
                parts.join, parts.where_sql, parts.order_sql
            );
            let sql = format!("{SELECT_SQL}{clause} LIMIT 101 OFFSET 0");
            let mut all_params: Vec<rusqlite::types::Value> =
                Vec::with_capacity(vals.len() + 1);
            all_params.push(rusqlite::types::Value::Text(stamp.clone()));
            all_params.extend_from_slice(&vals);
            let mut rows: Vec<Evidence> = {
                let mut stmt = conn.prepare_cached(&sql)?;
                let mapped =
                    stmt.query_map(params_from_iter(all_params.iter()), Self::row_to_evidence)?;
                mapped.collect::<std::result::Result<Vec<_>, _>>()?
            };
            let truncated = rows.len() > 100;
            rows.truncate(100);
            name_modalities(&mut rows, opts.modality.beyond_speech());
            let total = if truncated && count_total {
                let count_sql = format!(
                    "SELECT count(*) FROM passages p JOIN sources s ON s.id=p.source_id \
                     AND (s.expires_at IS NULL OR s.expires_at>?) {}WHERE {}",
                    parts.join, parts.where_sql
                );
                let cnt: i64 =
                    conn.query_row(&count_sql, params_from_iter(all_params.iter()), |r| r.get(0))?;
                cnt.max(rows.len() as i64) as usize
            } else {
                rows.len()
            };
            if has_matcher {
                let _ = conn.remove_function("matches_query", 1);
            }
            Ok((rows, total, truncated))
        })();
        if res.is_err() {
            let _ = conn.remove_function("matches_query", 1);
        }
        res
    }

    /// Count hits and return a single page without materializing all 100 full rows.
    /// Returns `(page_rows, window_len, true_total, truncated)`.
    pub fn search_window_fast(
        &self,
        query: &str,
        opts: &SearchOptions<'_>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<Evidence>, usize, usize, bool)> {
        let parts = search_clause_parts(query, opts)?;
        let vals: Vec<rusqlite::types::Value> = parts
            .params
            .into_iter()
            .map(rusqlite::types::Value::Text)
            .collect();
        let conn = self.read()?;
        let res = (|| -> Result<(Vec<Evidence>, usize, usize, bool)> {
            if conn.is_autocommit() {
                conn.execute_batch("BEGIN")?;
            }
            let stamp = sources::read_snapshot_sources(
                &conn,
                opts.source_id,
                opts.source_ids,
                opts.modality,
            )?;
            let has_matcher = parts.matcher.is_some();
            if let Some(m) = parts.matcher {
                let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
                conn.create_scalar_function("matches_query", 1, flags, move |ctx| {
                    let s = ctx.get_raw(0).as_str()?;
                    Ok(m(s))
                })?;
            }
            // Fetch up to 101 matching passage IDs (tiny integer scan)
            let id_sql = format!(
                "SELECT p.id FROM passages p JOIN sources s ON s.id=p.source_id \
                 AND (s.expires_at IS NULL OR s.expires_at>?) {}WHERE {} ORDER BY {} LIMIT 101",
                parts.join, parts.where_sql, parts.order_sql
            );
            let mut id_params: Vec<rusqlite::types::Value> = Vec::with_capacity(vals.len() + 1);
            id_params.push(rusqlite::types::Value::Text(stamp.clone()));
            id_params.extend_from_slice(&vals);
            let ids: Vec<i64> = {
                let mut stmt = conn.prepare_cached(&id_sql)?;
                let mapped = stmt.query_map(params_from_iter(id_params.iter()), |r| r.get(0))?;
                mapped.collect::<std::result::Result<Vec<_>, _>>()?
            };
            let truncated = ids.len() > 100;
            let window_len = ids.len().min(100);
            let true_total = if truncated {
                let count_sql = format!(
                    "SELECT count(*) FROM passages p JOIN sources s ON s.id=p.source_id \
                     AND (s.expires_at IS NULL OR s.expires_at>?) {}WHERE {}",
                    parts.join, parts.where_sql
                );
                let cnt: i64 =
                    conn.query_row(&count_sql, params_from_iter(id_params.iter()), |r| r.get(0))?;
                cnt.max(window_len as i64) as usize
            } else {
                window_len
            };
            if has_matcher {
                let _ = conn.remove_function("matches_query", 1);
            }
            let slice_end = (offset + limit).min(window_len);
            if offset >= window_len || offset >= slice_end {
                return Ok((Vec::new(), window_len, true_total, truncated));
            }
            let page_ids = &ids[offset..slice_end];
            let mut rows = Vec::with_capacity(page_ids.len());
            let row_sql = format!("{SELECT_SQL}WHERE p.id=?");
            let mut stmt = conn.prepare_cached(&row_sql)?;
            for &pid in page_ids {
                if let Ok(ev) = stmt.query_row(rusqlite::params![&stamp, pid], Self::row_to_evidence)
                {
                    rows.push(ev);
                }
            }
            name_modalities(&mut rows, opts.modality.beyond_speech());
            Ok((rows, window_len, true_total, truncated))
        })();
        if res.is_err() {
            let _ = conn.remove_function("matches_query", 1);
        }
        res
    }

    /// The passages of one source that overlap an interval. The source must
    /// hold the modality asked for.
    pub fn context(
        &self,
        source_id: &str,
        start: f64,
        end: f64,
        limit: usize,
        offset: usize,
        modality: Modality,
    ) -> Result<Vec<Evidence>> {
        if !start.is_finite() || !end.is_finite() || start < 0.0 || start >= end {
            return Err(Error::validation("Invalid time interval"));
        }
        let sid = validate_source_id(source_id)?;
        let params = vec![
            rusqlite::types::Value::Text(sid.clone()),
            rusqlite::types::Value::Real(start),
            rusqlite::types::Value::Real(end),
        ];
        self.read_rows(
            &format!(
                "WHERE s.id=? AND p.end>? AND p.start<? AND {} ORDER BY p.start,p.ordinal",
                modality.sources()
            ),
            &params,
            limit,
            offset,
            Some(&sid),
            None,
            None,
            modality,
        )
    }

    /// A page of `context` with the number of passages overlapping the interval.
    pub fn context_page(
        &self,
        source_id: &str,
        start: f64,
        end: f64,
        limit: usize,
        offset: usize,
        modality: Modality,
    ) -> Result<(Vec<Evidence>, usize)> {
        if !start.is_finite() || !end.is_finite() || start < 0.0 || start >= end {
            return Err(Error::validation("Invalid time interval"));
        }
        let sid = validate_source_id(source_id)?;
        let params = vec![
            rusqlite::types::Value::Text(sid.clone()),
            rusqlite::types::Value::Real(start),
            rusqlite::types::Value::Real(end),
        ];
        self.read_page(
            "",
            &format!("s.id=? AND p.end>? AND p.start<? AND {}", modality.sources()),
            "p.start,p.ordinal",
            &params,
            limit,
            offset,
            Some(&sid),
            None,
            None,
            modality,
        )
    }

    /// A page of `transcript` with the number of passages in the source. A
    /// transcript is speech: a visual source is refused.
    pub fn transcript_page(
        &self,
        source_id: &str,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<Evidence>, usize)> {
        let sid = validate_source_id(source_id)?;
        let params = vec![rusqlite::types::Value::Text(sid.clone())];
        self.read_page(
            "",
            &format!("s.id=? AND {}", Modality::Speech.sources()),
            "p.ordinal",
            &params,
            limit,
            offset,
            Some(&sid),
            None,
            None,
            Modality::Speech,
        )
    }

    /// The source a transcript read by video uses: the newest of the chosen
    /// version. `Best` takes the newest speech-recognition run, else the newest
    /// speech source. A visual source is never chosen.
    pub fn version_source(&self, video: &str, version: Version) -> Result<String> {
        let video = video_id(video)?;
        // `Best` is settled by the ordering below, so it needs no condition of its own.
        let narrowed = (version != Version::Best).then_some(version);
        let (only, _) = source_condition(Modality::Speech, narrowed);
        let sql = format!(
            "SELECT s.id FROM sources s WHERE s.video=? AND {ACTIVE} AND {only} \
             ORDER BY s.extraction_method='{ASR_METHOD}' DESC,s.added DESC,s.id LIMIT 1"
        );
        let stamp = sources::iso_micros(sources::now_utc());
        let conn = self.read()?;
        let mut query = conn.prepare_cached(&sql)?;
        let mut rows = query.query(rusqlite::params![video, stamp])?;
        match rows.next()? {
            Some(row) => Ok(row.get(0)?),
            None => Err(Error::source_unavailable(match version {
                Version::Asr => "No speech-recognition transcript is stored for this video",
                Version::Youtube => "No caption or imported transcript is stored for this video",
                Version::Best => "No transcript is stored for this video",
            })),
        }
    }

    pub fn transcript(
        &self,
        source_id: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Evidence>> {
        let sid = validate_source_id(source_id)?;
        let params = vec![rusqlite::types::Value::Text(sid.clone())];
        self.read_rows(
            &format!("WHERE s.id=? AND {} ORDER BY p.ordinal", Modality::Speech.sources()),
            &params,
            limit,
            offset,
            Some(&sid),
            None,
            None,
            Modality::Speech,
        )
    }

    /// One passage by citation, of any modality. On-screen text names its
    /// modality and its frame.
    pub fn lookup(&self, evidence_id: &str) -> Result<Option<Evidence>> {
        let (sid, ordinal_str) = evidence_id
            .split_once(':')
            .ok_or_else(|| Error::validation(EVIDENCE_ID_ERROR))?;
        if ordinal_str.is_empty()
            || ordinal_str.len() > 9
            || !ordinal_str.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(Error::validation(EVIDENCE_ID_ERROR));
        }
        let sid = validate_source_id(sid)?;
        let ord: i64 = ordinal_str
            .parse()
            .map_err(|_| Error::validation(EVIDENCE_ID_ERROR))?;
        let params = vec![
            rusqlite::types::Value::Text(sid),
            rusqlite::types::Value::Integer(ord),
        ];
        let mut rows = self.read_rows(
            "WHERE s.id=? AND p.ordinal=?",
            &params,
            1,
            0,
            None,
            None,
            None,
            Modality::Any,
        )?;
        // The caller named a citation and no modality: speech stays as it was.
        if let Some(row) = rows.first_mut() {
            if row.modality.as_deref() == Some(SPEECH) {
                row.modality = None;
            }
        }
        Ok(rows.pop())
    }

    /// Passages by citation, of any modality. Once one of them is on-screen
    /// text, every item names its modality.
    pub fn resolve(&self, evidence_ids: &[String]) -> Result<Vec<Evidence>> {
        if evidence_ids.len() > 1000 {
            return Err(Error::validation("At most 1000 citations per batch"));
        }
        let conn = self.read()?;
        conn.execute_batch("BEGIN")?;
        let stamp = sources::read_snapshot(&conn, None)?;
        let sql = format!("{SELECT_SQL}WHERE s.id=? AND p.ordinal=?");
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut out = Vec::with_capacity(evidence_ids.len());
        for eid in evidence_ids {
            let (source, ordinal_str) = eid
                .split_once(':')
                .ok_or_else(|| Error::validation(EVIDENCE_ID_ERROR))?;
            if ordinal_str.is_empty()
                || ordinal_str.len() > 9
                || !ordinal_str.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(Error::validation(EVIDENCE_ID_ERROR));
            }
            let ord: i64 = ordinal_str
                .parse()
                .map_err(|_| Error::validation(EVIDENCE_ID_ERROR))?;
            let ev = stmt
                .query_row(rusqlite::params![&stamp, source, ord], Self::row_to_evidence)
                .map_err(|_| Error::source_unavailable("Citation unavailable or expired"))?;
            if ev.evidence_id != *eid {
                return Err(Error::validation("Noncanonical citation"));
            }
            out.push(ev);
        }
        name_modalities(&mut out, false);
        Ok(out)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}
