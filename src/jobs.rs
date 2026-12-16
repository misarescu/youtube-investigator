use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::db::Store;
use crate::error::{Error, Result};
use crate::evidence::{
    Provenance, set_id_re, validate_language, validate_limit, validate_offset, video_id,
};
use crate::imports::{file_identity, is_media_ext, open_import};
use crate::ingestion::authorize_archive;

pub const LEASE_SECONDS: f64 = 30.0;
pub const MAX_SUBSCRIBERS: i64 = 1000;

const COLUMNS_SQL: &str = "SELECT * FROM (\
    SELECT s.id job_id,s.work_id,s.created,s.priority,w.video video_id,w.input_kind,\
        CASE WHEN s.cancelled THEN s.requested_language ELSE w.language END language,\
        CASE WHEN NOT s.cancelled THEN w.model_revision END model_revision,\
        CASE WHEN s.cancelled THEN 'cancelled' ELSE w.state END state,\
        CASE WHEN NOT s.cancelled THEN w.error END error,\
        CASE WHEN NOT s.cancelled THEN w.source_id END source_id \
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
}

#[derive(Debug, Clone, Serialize)]
struct JobInput {
    video: String,
    input_kind: String,
    identity: String,
    language: Option<String>,
    file: Option<String>,
    origin: Option<String>,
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
        Ok(Job {
            job_id: r.get(0)?,
            work_id: r.get(1)?,
            created: r.get(2)?,
            priority: r.get(3)?,
            video_id: r.get(4)?,
            input_kind: r.get(5)?,
            language: r.get(6)?,
            model_revision: r.get(7)?,
            extraction_method: "faster-whisper".into(),
            state: r.get(8)?,
            error: r.get(9)?,
            source_id: r.get(10)?,
        })
    }

    fn get_job(db: &Connection, job_id: &str) -> Result<Job> {
        if !set_id_re().is_match(job_id) {
            return Err(Error::validation("Invalid job_id"));
        }
        let sql = format!("{COLUMNS_SQL} WHERE job_id=?");
        db.query_row(&sql, [job_id], Self::row_to_job)
            .map_err(|_| Error::validation("Job unavailable"))
    }

    fn work_key(&self, req: &JobInput) -> String {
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
        let mut parts: BTreeMap<&str, (u64, u64, u64, i128, i128)> = BTreeMap::new();
        for name in [
            "model.bin",
            "tokenizer.json",
            "config.json",
            "vocabulary.txt",
            "vocabulary.json",
            "preprocessor_config.json",
        ] {
            if let Ok(st) = std::fs::metadata(model.join(name)) {
                parts.insert(
                    name,
                    (
                        st.dev(),
                        st.ino(),
                        st.size(),
                        st.mtime() as i128 * 1_000_000_000 + st.mtime_nsec() as i128,
                        st.ctime() as i128 * 1_000_000_000 + st.ctime_nsec() as i128,
                    ),
                );
            }
        }
        let payload = serde_json::json!([
            req,
            root.unwrap_or_else(|| "None".into()),
            self.store.settings.whisper_model,
            parts,
        ]);
        hex::encode(Sha256::digest(serde_json::to_vec(&payload).unwrap()))
    }

    fn release_work(db: &Connection, work_id: &str) -> Result<()> {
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
        let key = self.work_key(req);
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
                "INSERT INTO media_jobs(id,video,input_kind,identity,language,file,origin,state,created,work_key) \
                 VALUES(?,?,?,?,?,?,?,'queued',?,?)",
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
            Error::archive(
                "Audio unavailable. Check archive file, permissions and MAX_MEDIA_BYTES",
            )
        })?;
        let input = JobInput {
            video: entry.video_id.clone(),
            input_kind: "owner_archive".into(),
            identity: entry.fingerprint(),
            language: lang,
            file: None,
            origin: None,
        };
        self.with_tx(|db| self.enqueue(db, &input, priority, None, None))
    }

    pub fn status(&self, job_id: &str) -> Result<Job> {
        self.with_tx(|db| Self::get_job(db, job_id))
    }

    pub fn list_jobs(&self, state: Option<&str>, limit: i64, offset: i64) -> Result<Vec<Job>> {
        if let Some(st) = state {
            if !matches!(st, "queued" | "running" | "completed" | "failed" | "cancelled") {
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
                db.execute("UPDATE job_subscribers SET cancelled=1 WHERE id=?", [job_id])?;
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
                "SELECT video,input_kind,identity,language,file,origin,work_key FROM media_jobs WHERE id=?",
                [&job.work_id],
                |r| {
                    Ok((
                        JobInput {
                            video: r.get(0)?,
                            input_kind: r.get(1)?,
                            identity: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                            language: r.get(3)?,
                            file: r.get(4)?,
                            origin: r.get(5)?,
                        },
                        r.get(6)?,
                    ))
                },
            )?;
            self.enqueue(db, &input, job.priority, Some(&job), prev_key.as_deref())
        })
    }
}
