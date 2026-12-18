use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::db::Store;
use crate::error::{Error, Result};
use crate::evidence::{
    ASR_METHOD, Provenance, set_id_re, validate_language, validate_limit, validate_offset,
    video_id,
};
use crate::imports::{file_identity, is_media_ext, model_file_stamp, open_import};
use crate::ingestion::authorize_archive;

// Only the Linux and macOS worker calls these. Their tests run everywhere.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub(crate) mod chunks;
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub mod download_errors;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod url_audio;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod worker;

const MODEL_FILES: &[&str] = &[
    "model.bin",
    "tokenizer.json",
    "config.json",
    "vocabulary.txt",
    "vocabulary.json",
    "preprocessor_config.json",
];

pub const LEASE_SECONDS: f64 = 30.0;
pub const MAX_SUBSCRIBERS: i64 = 1000;
/// How long the finished windows and downloaded audio of a failed attempt wait for a retry.
pub const RESUME_SECONDS: f64 = 7.0 * 86_400.0;
/// Where the worker keeps audio it downloads, relative to `IMPORT_ROOT`.
pub const URL_AUDIO_DIR: &str = "url-audio";
pub const URL_AUDIO_DISABLED: &str = "URL audio acquisition is disabled. Only the operator can enable it, \
     by setting ALLOW_URL_AUDIO=1 after accepting responsibility for the platform's terms. \
     Otherwise import an authorized transcript or queue authorized local media with submit_job";

const COLUMNS_SQL: &str = "SELECT * FROM (\
    SELECT s.id job_id,s.work_id,s.created,s.priority,w.video video_id,w.input_kind,\
        CASE WHEN s.cancelled THEN s.requested_language ELSE w.language END language,\
        CASE WHEN NOT s.cancelled THEN w.model_revision END model_revision,\
        CASE WHEN s.cancelled THEN 'cancelled' ELSE w.state END state,\
        CASE WHEN NOT s.cancelled THEN w.error END error,\
        CASE WHEN NOT s.cancelled THEN w.source_id END source_id,\
        CASE WHEN NOT s.cancelled THEN w.audio_seconds END audio_seconds,\
        CASE WHEN NOT s.cancelled THEN w.done_seconds END done_seconds,\
        CASE WHEN NOT s.cancelled THEN w.resumed_seconds END resumed_seconds,\
        CASE WHEN NOT s.cancelled THEN w.started END started,\
        CASE WHEN NOT s.cancelled THEN w.updated END updated,\
        CASE WHEN NOT s.cancelled THEN w.flagged END flagged,\
        CASE WHEN NOT s.cancelled THEN w.device END device \
    FROM job_subscribers s JOIN media_jobs w ON w.id=s.work_id)";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub job_id: String,
    pub work_id: String,
    pub priority: i64,
    pub video_id: String,
    pub input_kind: String,
    pub language: Option<String>,
    pub model_revision: Option<String>,
    pub extraction_method: String,
    pub state: String,
    pub error: Option<String>,
    pub created: f64,
    pub source_id: Option<String>,
    /// Decoded audio length in seconds, known once the worker has the audio.
    #[serde(default)]
    pub audio_seconds: Option<f64>,
    /// Percent of the audio transcribed so far, counting windows restored from an earlier attempt.
    #[serde(default)]
    pub progress: Option<f64>,
    /// Seconds until a running job finishes at the speed measured so far.
    #[serde(default)]
    pub eta_seconds: Option<f64>,
    /// Processing seconds per second of audio in this attempt. Below 1 is faster than real time.
    #[serde(default)]
    pub real_time_factor: Option<f64>,
    /// Passages of the completed transcript that carry a quality flag.
    #[serde(default)]
    pub flagged_segments: Option<i64>,
    /// Where inference ran: `cpu` or `cuda`. Known once a window has finished.
    #[serde(default)]
    pub device: Option<String>,
    /// Which kind of URL download failure `error` reports, when it is one.
    #[serde(default)]
    pub error_class: Option<String>,
}

/// Progress, speed and remaining time from the values a worker records per window.
fn progress(
    state: &str,
    now: f64,
    audio: Option<f64>,
    done: Option<f64>,
    resumed: Option<f64>,
    started: Option<f64>,
    updated: Option<f64>,
) -> (Option<f64>, Option<f64>, Option<f64>) {
    let (Some(audio), Some(done)) = (audio.filter(|a| *a > 0.0), done) else {
        return (None, None, None);
    };
    let done = done.clamp(0.0, audio);
    let percent = (done / audio * 1000.0).round() / 10.0;
    let fresh = done - resumed.unwrap_or(0.0);
    let factor = match (started, updated) {
        (Some(from), Some(to)) if fresh > 0.0 && to > from => Some((to - from) / fresh),
        _ => None,
    };
    let eta = match (factor, updated) {
        (Some(factor), Some(updated)) if state == "running" => {
            Some(((audio - done) * factor - (now - updated)).max(0.0).round())
        }
        _ => None,
    };
    (
        Some(percent),
        eta,
        factor.map(|f| (f * 1000.0).round() / 1000.0),
    )
}

#[derive(Debug, Clone, Serialize)]
struct JobInput {
    video: String,
    input_kind: String,
    identity: String,
    language: Option<String>,
    file: Option<String>,
    origin: Option<String>,
    /// Left out of the work key when false, so earlier keys stay the same.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    no_expiry: bool,
}

const INPUT_SQL: &str = "SELECT video,input_kind,identity,language,file,origin,work_key,no_expiry \
     FROM media_jobs";

impl JobInput {
    fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(Self, Option<String>)> {
        Ok((
            Self {
                video: r.get(0)?,
                input_kind: r.get(1)?,
                identity: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                language: r.get(3)?,
                file: r.get(4)?,
                origin: r.get(5)?,
                no_expiry: r.get(7)?,
            },
            r.get(6)?,
        ))
    }
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub struct Jobs {
    store: Store,
}

impl Jobs {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    fn with_tx<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T>,
    {
        let db = self.store.connect()?;
        db.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> Result<T> {
            let now = now_unix();
            db.execute(
                "UPDATE media_jobs SET state='failed',lease=NULL,\
                 error=CASE WHEN deadline<=? THEN 'Runtime limit exceeded' ELSE 'Worker interrupted' END \
                 WHERE state='running' AND (lease_until<=? OR deadline<=?)",
                rusqlite::params![now, now, now],
            )?;
            db.execute(
                "DELETE FROM job_chunks WHERE created<=?",
                [now - RESUME_SECONDS],
            )?;
            f(&db)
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

    fn row_to_job(r: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
        let state: String = r.get(8)?;
        let error: Option<String> = r.get(9)?;
        let audio_seconds: Option<f64> = r.get(11)?;
        let (progress, eta_seconds, real_time_factor) = progress(
            &state,
            now_unix(),
            audio_seconds,
            r.get(12)?,
            r.get(13)?,
            r.get(14)?,
            r.get(15)?,
        );
        Ok(Job {
            job_id: r.get(0)?,
            work_id: r.get(1)?,
            created: r.get(2)?,
            priority: r.get(3)?,
            video_id: r.get(4)?,
            input_kind: r.get(5)?,
            language: r.get(6)?,
            model_revision: r.get(7)?,
            extraction_method: ASR_METHOD.into(),
            state,
            error_class: error
                .as_deref()
                .and_then(download_errors::DownloadFailure::from_message)
                .map(|class| class.class().to_owned()),
            error,
            source_id: r.get(10)?,
            audio_seconds,
            progress,
            eta_seconds,
            real_time_factor,
            flagged_segments: r.get(16)?,
            device: r.get(17)?,
        })
    }

    fn get_job(db: &Connection, job_id: &str) -> Result<Job> {
        if !set_id_re().is_match(job_id) {
            return Err(Error::invalid_hex_id("job_id"));
        }
        let sql = format!("{COLUMNS_SQL} WHERE job_id=?");
        db.query_row(&sql, [job_id], Self::row_to_job)
            .map_err(|_| Error::validation("Job unavailable"))
    }

    fn work_key(&self, req: &JobInput) -> Result<String> {
        let root = if req.input_kind == "owner_archive" {
            self.store
                .settings
                .audio_archive_root
                .as_ref()
                .map(|p| p.display().to_string())
        } else {
            self.store
                .settings
                .import_root
                .as_ref()
                .map(|p| p.display().to_string())
        };
        let model = Path::new(&self.store.settings.whisper_model);
        let mut parts = BTreeMap::new();
        for &name in MODEL_FILES {
            match model_file_stamp(&model.join(name)) {
                Ok(stamp) => {
                    parts.insert(name, stamp);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err(Error::runtime("Cannot identify WHISPER_MODEL file")),
            }
        }
        let payload = serde_json::json!([
            req,
            root.unwrap_or_else(|| "None".into()),
            self.store.settings.whisper_model,
            parts,
        ]);
        Ok(hex::encode(Sha256::digest(
            serde_json::to_vec(&payload).unwrap(),
        )))
    }

    fn release_work(db: &Connection, work_id: &str) -> Result<()> {
        // Finished windows leave with the last subscriber, unless a retry of the
        // same work is already waiting to resume from them.
        db.execute(
            "DELETE FROM job_chunks WHERE work_key=(SELECT work_key FROM media_jobs WHERE id=?1 \
                AND NOT EXISTS (SELECT 1 FROM job_subscribers WHERE work_id=?1 AND cancelled=0)) \
             AND NOT EXISTS (SELECT 1 FROM media_jobs a WHERE a.work_key=job_chunks.work_key \
                AND a.id<>?1 AND a.state IN ('queued','running'))",
            [work_id],
        )?;
        db.execute(
            "UPDATE media_jobs SET state='cancelled',lease=NULL,file=NULL,identity=NULL,\
             origin=NULL,work_key=NULL,error=NULL \
             WHERE id=? AND NOT EXISTS (SELECT 1 FROM job_subscribers WHERE work_id=? AND cancelled=0)",
            rusqlite::params![work_id, work_id],
        )?;
        db.execute(
            "DELETE FROM media_jobs WHERE id=? AND NOT EXISTS (SELECT 1 FROM job_subscribers WHERE work_id=?)",
            rusqlite::params![work_id, work_id],
        )?;
        Ok(())
    }

    fn enqueue(
        &self,
        db: &Connection,
        req: &JobInput,
        priority: i64,
        retry: Option<&Job>,
        previous_key: Option<&str>,
    ) -> Result<Job> {
        if !(0..=10).contains(&priority) {
            return Err(Error::validation("Priority must be between 0 and 10"));
        }
        let key = self.work_key(req)?;
        if let Some(prev) = previous_key {
            if prev != key {
                return Err(Error::validation(
                    "Model or input configuration changed. Submit a new job",
                ));
            }
        }
        let active: Option<String> = db
            .query_row(
                "SELECT id FROM media_jobs WHERE work_key=? AND state IN ('queued','running')",
                [&key],
                |r| r.get(0),
            )
            .ok();
        let now = now_unix();
        let work_id = if let Some(wid) = active {
            let count: i64 = db.query_row(
                "SELECT count(*) FROM job_subscribers WHERE work_id=? AND cancelled=0",
                [&wid],
                |r| r.get(0),
            )?;
            if count >= MAX_SUBSCRIBERS {
                return Err(Error::validation("Job subscriber limit reached"));
            }
            wid
        } else {
            let queued: i64 = db.query_row(
                "SELECT count(*) FROM media_jobs WHERE state='queued'",
                [],
                |r| r.get(0),
            )?;
            if queued >= self.store.settings.max_queued_jobs as i64 {
                return Err(Error::validation("Job queue full. Retry later"));
            }
            let wid = Uuid::new_v4().simple().to_string();
            db.execute(
                "INSERT INTO media_jobs(id,video,input_kind,identity,language,file,origin,state,created,work_key,no_expiry) \
                 VALUES(?,?,?,?,?,?,?,'queued',?,?,?)",
                rusqlite::params![
                    &wid,
                    &req.video,
                    &req.input_kind,
                    &req.identity,
                    &req.language,
                    &req.file,
                    &req.origin,
                    now,
                    &key,
                    req.no_expiry,
                ],
            )?;
            wid
        };

        let job_id = if let Some(rjob) = retry {
            db.execute(
                "UPDATE job_subscribers SET work_id=? WHERE id=?",
                rusqlite::params![&work_id, &rjob.job_id],
            )?;
            Self::release_work(db, &rjob.work_id)?;
            rjob.job_id.clone()
        } else {
            let jid = Uuid::new_v4().simple().to_string();
            db.execute(
                "INSERT INTO job_subscribers(id,work_id,created,priority,requested_language) \
                 VALUES(?,?,?,?,?)",
                rusqlite::params![&jid, &work_id, now, priority, &req.language],
            )?;
            jid
        };
        Self::get_job(db, &job_id)
    }

    pub fn submit(
        &self,
        video: &str,
        file: &str,
        origin: &str,
        language: Option<&str>,
        priority: i64,
    ) -> Result<Job> {
        let v = video_id(video)?;
        let mut meta = Provenance::new(origin);
        meta.language = language.map(ToString::to_string);
        meta.validate_and_normalize()?;
        if file.is_empty() || file.chars().count() > 1024 {
            return Err(Error::validation("Invalid media file path"));
        }
        let ext = Path::new(file)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if !is_media_ext(ext) {
            return Err(Error::validation("Expected a supported local media file"));
        }
        // A kept download would otherwise come back as a local recording of any
        // video, with a caller's origin and without its acquisition record.
        let first = file.split(['/', '\\']).find(|part| !part.is_empty() && *part != ".");
        if first.is_some_and(|part| part.eq_ignore_ascii_case(URL_AUDIO_DIR)) {
            return Err(Error::validation(
                "Files under url-audio belong to transcribe_url and cannot be submitted",
            ));
        }
        let media = open_import(
            self.store.settings.import_root.as_deref(),
            file,
            self.store.settings.max_media_bytes,
        )?;
        let sig = file_identity(&media)?;
        let input = JobInput {
            video: v,
            input_kind: "local".into(),
            identity: sig,
            language: meta.language,
            file: Some(file.to_string()),
            origin: Some(meta.origin),
            no_expiry: false,
        };
        self.with_tx(|db| self.enqueue(db, &input, priority, None, None))
    }

    pub fn acquire_audio(
        &self,
        video: &str,
        confirm: bool,
        language: Option<&str>,
        priority: i64,
    ) -> Result<Job> {
        if !confirm {
            return Err(Error::validation(
                "Confirm permission to acquire and transcribe this recording",
            ));
        }
        let lang = language.map(validate_language).transpose()?;
        let entry = authorize_archive(&self.store.settings, video, None)?;
        let _media = open_import(
            self.store.settings.audio_archive_root.as_deref(),
            &entry.file,
            self.store.settings.max_media_bytes,
        )
        .map_err(|_| {
            Error::archive("Audio unavailable. Check archive file, permissions and MAX_MEDIA_BYTES")
        })?;
        let input = JobInput {
            video: entry.video_id.clone(),
            input_kind: "owner_archive".into(),
            identity: entry.fingerprint(),
            language: lang,
            file: None,
            origin: None,
            no_expiry: false,
        };
        self.with_tx(|db| self.enqueue(db, &input, priority, None, None))
    }

    /// Queue a download of one video's audio. The worker fetches it with yt-dlp,
    /// and only where the operator set `ALLOW_URL_AUDIO`.
    pub fn transcribe_url(
        &self,
        url: &str,
        language: Option<&str>,
        priority: i64,
        no_expiry: bool,
    ) -> Result<Job> {
        let s = &self.store.settings;
        if !s.allow_url_audio {
            return Err(Error::validation(URL_AUDIO_DISABLED));
        }
        if s.import_root.is_none() {
            return Err(Error::validation(
                "URL audio needs IMPORT_ROOT. The worker stores downloads in its url-audio directory",
            ));
        }
        // Only the validated ID is kept. The worker builds the address it fetches.
        let video = video_id(url)?;
        let language = language.map(validate_language).transpose()?;
        let input = JobInput {
            video,
            input_kind: "url_audio".into(),
            identity: String::new(),
            language,
            file: None,
            origin: None,
            no_expiry,
        };
        self.with_tx(|db| self.enqueue(db, &input, priority, None, None))
    }

    pub fn status(&self, job_id: &str) -> Result<Job> {
        self.with_tx(|db| Self::get_job(db, job_id))
    }

    pub fn list_jobs(&self, state: Option<&str>, limit: i64, offset: i64) -> Result<Vec<Job>> {
        if let Some(st) = state {
            if !matches!(
                st,
                "queued" | "running" | "completed" | "failed" | "cancelled"
            ) {
                return Err(Error::validation("Invalid job state"));
            }
        }
        let limit = validate_limit(limit)? as i64;
        let offset = validate_offset(offset)? as i64;
        self.with_tx(|db| {
            let sql = format!(
                "{COLUMNS_SQL} WHERE (? IS NULL OR state=?) ORDER BY created DESC,job_id LIMIT ? OFFSET ?"
            );
            let mut stmt = db.prepare(&sql)?;
            let rows = stmt
                .query_map(rusqlite::params![state, state, limit, offset], Self::row_to_job)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    pub fn cancel(&self, job_id: &str) -> Result<Job> {
        self.with_tx(|db| {
            let job = Self::get_job(db, job_id)?;
            if matches!(job.state.as_str(), "queued" | "running") {
                db.execute(
                    "UPDATE job_subscribers SET cancelled=1 WHERE id=?",
                    [job_id],
                )?;
                Self::release_work(db, &job.work_id)?;
            }
            Self::get_job(db, job_id)
        })
    }

    pub fn retry(&self, job_id: &str) -> Result<Job> {
        self.with_tx(|db| {
            let job = Self::get_job(db, job_id)?;
            if job.state != "failed" {
                return Err(Error::validation("Only failed jobs can be retried"));
            }
            let (input, prev_key): (JobInput, Option<String>) = db.query_row(
                &format!("{INPUT_SQL} WHERE id=?"),
                [&job.work_id],
                JobInput::from_row,
            )?;
            if input.input_kind == "url_audio" && !self.store.settings.allow_url_audio {
                return Err(Error::validation(URL_AUDIO_DISABLED));
            }
            self.enqueue(db, &input, job.priority, Some(&job), prev_key.as_deref())
        })
    }
}
