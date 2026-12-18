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
    ASR_METHOD, Provenance, VISUAL_METHOD, set_id_re, validate_language, validate_limit,
    validate_offset, video_id,
};
use crate::imports::{file_identity, is_media_ext, model_file_stamp, open_import};
use crate::ingestion::authorize_archive;
use crate::media::{Cache, MEDIA_ROOT_REQUIRED};

// Only the Linux and macOS worker calls these. Their tests run everywhere.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub(crate) mod chunks;
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub mod download_errors;
pub mod frames;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod inputs;
pub mod ledger;
pub mod ocr;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod sampler;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod url_audio;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod url_video;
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

pub const URL_VIDEO_DISABLED: &str = "URL video acquisition is disabled. Only the operator can enable it, \
     by setting ALLOW_URL_VIDEO=1 after accepting responsibility for the platform's terms and for copyright. \
     ALLOW_URL_AUDIO does not enable it. Otherwise queue an authorized local video with submit_job";
/// The reason a queued download shows while another download is running.
pub const WAITING_FOR_DOWNLOAD: &str = "waiting_for_download";
/// The reason every queued job shows while no worker process watches the queue.
pub const WAITING_FOR_WORKER: &str = "waiting_for_worker";
/// How long a worker counts as running after its last heartbeat.
pub const WORKER_SECONDS: f64 = 30.0;
/// The name of the lock that lets one URL download run at a time on a workspace.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub(crate) const DOWNLOAD_LOCK: &str = "url_download";
/// The input kinds whose worker starts the downloader.
pub(crate) const URL_KINDS: [&str; 2] = ["url_audio", "url_video"];

/// Video containers a visual job reads. Audio-only files have no picture.
pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mov", "webm", "mkv"];
/// Stored images per video unless a caller asks for fewer.
pub const IMAGE_CAP: i64 = 600;
/// Working space promised per image while a visual job stages its frames.
pub const STAGE_BYTES_PER_IMAGE: u64 = 512 * 1024;
/// What a job extracts from its recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Analysis {
    Speech,
    Visual,
    Both,
}

impl Analysis {
    pub fn parse(raw: Option<&str>) -> Result<Self> {
        match raw {
            None | Some("speech") => Ok(Self::Speech),
            Some("visual") => Ok(Self::Visual),
            Some("both") => Ok(Self::Both),
            Some(_) => Err(Error::validation("analysis must be speech, visual or both")),
        }
    }
}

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
        CASE WHEN NOT s.cancelled THEN w.device END device,\
        w.analysis,\
        CASE WHEN s.cancelled OR w.state<>'queued' THEN NULL \
            WHEN NOT EXISTS (SELECT 1 FROM workers k WHERE k.until>unixepoch('subsec')) THEN 'waiting_for_worker' \
            ELSE w.waiting END waiting,\
        CASE WHEN NOT s.cancelled THEN w.frames_sampled END frames_sampled,\
        CASE WHEN NOT s.cancelled THEN w.images_stored END images_stored,\
        CASE WHEN NOT s.cancelled THEN w.cap_reached END cap_reached,\
        CASE WHEN NOT s.cancelled AND w.analysis='visual' AND w.state='completed' THEN \
            (SELECT COUNT(*) FROM passages p WHERE p.source_id=w.source_id) END text_passages,\
        CASE WHEN NOT s.cancelled THEN w.downloaded_bytes END downloaded_bytes,\
        CASE WHEN NOT s.cancelled AND w.state='completed' THEN w.cpu_seconds END cpu_seconds,\
        CASE WHEN NOT s.cancelled AND w.state='completed' THEN w.wall_seconds END wall_seconds,\
        CASE WHEN NOT s.cancelled AND w.state='completed' THEN w.stored_bytes END stored_bytes,\
        CASE WHEN NOT s.cancelled THEN w.transfer_done END transfer_done,\
        CASE WHEN NOT s.cancelled THEN w.transfer_total END transfer_total,\
        CASE WHEN NOT s.cancelled THEN w.claimed END claimed,\
        CASE WHEN NOT s.cancelled THEN w.finished END finished \
    FROM job_subscribers s JOIN media_jobs w ON w.id=s.work_id)";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transfer {
    pub phase: String,
    pub bytes_done: i64,
    pub bytes_total: i64,
}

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
    /// `created` as an ISO 8601 time in UTC.
    #[serde(default)]
    pub created_at: Option<String>,
    /// When a worker claimed the latest attempt. Null while queued.
    #[serde(default)]
    pub started_at: Option<String>,
    /// When the job completed or failed. Null until then.
    #[serde(default)]
    pub finished_at: Option<String>,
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
    /// `visual` on a job that samples the picture. Left out on speech jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysis: Option<String>,
    /// Why a queued job has not started, when the worker knows a reason.
    #[serde(default)]
    pub waiting: Option<String>,
    /// Progress of a remote input transfer, once the worker has claimed the job.
    #[serde(default)]
    pub transfer: Option<Transfer>,
    /// The second job of a submission with `analysis="both"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_job: Option<Box<Job>>,
    /// Length of the picture in seconds, on a visual job that has read its file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_seconds: Option<f64>,
    /// Frames the decoder has selected so far, on a visual job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames_sampled: Option<i64>,
    /// Images kept so far, on a visual job. Never more than the cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images_stored: Option<i64>,
    /// True once a visual job had more changed images than its cap allows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap_reached: Option<bool>,
    /// On-screen text passages in the source of a completed visual job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_passages: Option<i64>,
    /// Bytes a URL job's download has transferred so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downloaded_bytes: Option<i64>,
    /// Processor seconds the completed attempt and its helpers used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_seconds: Option<f64>,
    /// Seconds the completed attempt took from start to finish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_seconds: Option<f64>,
    /// Bytes the completed job's source refers to under `MEDIA_ROOT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored_bytes: Option<i64>,
    /// On the result of queueing a visual job: what it is likely to take.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate: Option<ledger::Estimate>,
    /// On the result of queueing a URL job: what is left of today's allowance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downloads_today: Option<ledger::DownloadsLeft>,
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

/// Distinct from the colon-separated identity of a local file. The storage
/// address and credentials never participate in a job's identity.
#[derive(Serialize, Deserialize)]
struct RemoteIdentity {
    bytes: u64,
    etag: String,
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
    /// Left out of the work key for speech, so earlier keys stay the same.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    visual: bool,
    /// A caller's lower limit on stored images. Part of a visual job's work key.
    #[serde(skip_serializing_if = "Option::is_none")]
    image_cap: Option<i64>,
}

const INPUT_SQL: &str = "SELECT video,input_kind,identity,language,file,origin,work_key,no_expiry,\
     analysis='visual',image_cap FROM media_jobs";

impl JobInput {
    fn remote(&self) -> Result<Option<RemoteIdentity>> {
        if self.input_kind == "local" && self.identity.starts_with('{') {
            return serde_json::from_str(&self.identity)
                .map(Some)
                .map_err(|_| Error::archive("Invalid remote input identity"));
        }
        Ok(None)
    }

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
                visual: r.get(8)?,
                image_cap: r.get(9)?,
            },
            r.get(6)?,
        ))
    }
}

/// Unix seconds as an ISO 8601 time in UTC with microseconds.
fn iso(unix: f64) -> Option<String> {
    jiff::Timestamp::from_microsecond((unix * 1e6).round() as i64)
        .ok()
        .map(crate::sources::iso_micros)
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
                "UPDATE media_jobs SET state='failed',lease=NULL,finished=?1,\
                 error=CASE WHEN deadline<=?1 AND transfer_done<transfer_total THEN 'Storage unreachable' \
                    WHEN deadline<=?1 THEN 'Runtime limit exceeded' ELSE 'Worker interrupted' END \
                 WHERE state='running' AND (lease_until<=?1 OR deadline<=?1)",
                [now],
            )?;
            db.execute(
                "DELETE FROM job_chunks WHERE created<=?",
                [now - RESUME_SECONDS],
            )?;
            // Cache space promised to an attempt goes back when the attempt ends,
            // including when its lease lapsed just above.
            Cache::release_ended(&db)?;
            // A download that was counted and never started is given back the
            // same way, before and after whatever this call changes.
            ledger::release_ended(&db)?;
            let value = f(&db)?;
            Cache::release_ended(&db)?;
            ledger::release_ended(&db)?;
            Ok(value)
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
        let visual = r.get::<_, String>(18)? == "visual";
        // One column holds the length of whatever the job reads.
        let seconds: Option<f64> = r.get(11)?;
        let (progress, eta_seconds, real_time_factor) = progress(
            &state,
            now_unix(),
            seconds,
            r.get(12)?,
            r.get(13)?,
            r.get(14)?,
            r.get(15)?,
        );
        Ok(Job {
            job_id: r.get(0)?,
            work_id: r.get(1)?,
            created: r.get(2)?,
            created_at: iso(r.get(2)?),
            started_at: r.get::<_, Option<f64>>(30)?.and_then(iso),
            finished_at: r.get::<_, Option<f64>>(31)?.and_then(iso),
            priority: r.get(3)?,
            video_id: r.get(4)?,
            input_kind: r.get(5)?,
            language: r.get(6)?,
            model_revision: r.get(7)?,
            extraction_method: if visual { VISUAL_METHOD } else { ASR_METHOD }.into(),
            state: state.clone(),
            error_class: error
                .as_deref()
                .and_then(download_errors::DownloadFailure::from_message)
                .map(|class| class.class().to_owned()),
            error,
            source_id: r.get(10)?,
            audio_seconds: seconds.filter(|_| !visual),
            video_seconds: seconds.filter(|_| visual),
            frames_sampled: r.get(20)?,
            images_stored: r.get(21)?,
            cap_reached: r.get(22)?,
            text_passages: r.get(23)?,
            progress,
            eta_seconds,
            real_time_factor,
            flagged_segments: r.get(16)?,
            device: r.get(17)?,
            analysis: visual.then(|| "visual".to_owned()),
            waiting: r.get(19)?,
            transfer: r.get::<_, Option<i64>>(28)?.zip(r.get(29)?)
                .map(|(bytes_done, bytes_total)| Transfer {
                    phase: "download".into(),
                    bytes_done,
                    bytes_total,
                }),
            visual_job: None,
            downloaded_bytes: r.get(24)?,
            cpu_seconds: r.get(25)?,
            wall_seconds: r.get(26)?,
            stored_bytes: r.get(27)?,
            estimate: None,
            downloads_today: None,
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

    fn estimate(&self, db: &Connection, video: &str) -> Result<ledger::Estimate> {
        let added = crate::sources::iso_micros(crate::sources::now_utc());
        ledger::estimate(db, &self.store.settings, video, &added)
    }

    /// Space for staging and, for remote media, a second copy awaiting upload.
    pub(crate) fn cache_need(&self, image_cap: Option<i64>) -> u64 {
        let stage = image_cap.unwrap_or(IMAGE_CAP).clamp(1, IMAGE_CAP) as u64 * STAGE_BYTES_PER_IMAGE;
        if self.store.settings.remote_media.is_some() {
            stage * 2
        } else {
            stage
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn video_need(&self, bytes: u64) -> u64 {
        let s = &self.store.settings;
        if s.keep_video && s.remote_media.is_some() {
            bytes * 2
        } else {
            bytes
        }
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
        if req.visual {
            // A visual run does not depend on the speech model. It does depend
            // on how often the picture is sampled and on what reads its text.
            let payload = serde_json::json!([
                req,
                root.unwrap_or_else(|| "None".into()),
                "visual",
                self.store.settings.ocr_interval_ms,
                ocr::model_revision(),
                self.store.settings.ocr_min_confidence,
                self.store.settings.ocr_drop_stray_glyphs,
            ]);
            return Ok(hex::encode(Sha256::digest(
                serde_json::to_vec(&payload).unwrap(),
            )));
        }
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
             origin=NULL,work_key=NULL,error=NULL,input_hash=NULL,transfer_done=NULL,transfer_total=NULL \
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
            // New work that will download takes one of today's downloads. Joining
            // work that is already queued takes nothing: it is one download.
            let download_day = URL_KINDS
                .contains(&req.input_kind.as_str())
                .then(|| ledger::reserve(db, &self.store.settings, now as i64))
                .transpose()?;
            let wid = Uuid::new_v4().simple().to_string();
            db.execute(
                "INSERT INTO media_jobs(id,video,input_kind,identity,language,file,origin,state,created,work_key,no_expiry,analysis,image_cap,download_day) \
                 VALUES(?,?,?,?,?,?,?,'queued',?,?,?,?,?,?)",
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
                    if req.visual { "visual" } else { "speech" },
                    req.image_cap,
                    download_day,
                ],
            )?;
            if let Some(remote) = req.remote()? {
                db.execute(
                    "UPDATE media_jobs SET transfer_total=?1,input_hash=(
                         SELECT sha256 FROM import_hashes WHERE key=?2 AND etag=?3 AND bytes=?1
                     ) WHERE id=?4",
                    rusqlite::params![remote.bytes as i64, req.file, remote.etag, wid],
                )?;
            }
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

    /// Queue an authorized recording for speech recognition.
    pub fn submit(
        &self,
        video: &str,
        file: &str,
        origin: &str,
        language: Option<&str>,
        priority: i64,
    ) -> Result<Job> {
        self.submit_analysis(video, file, origin, language, priority, Analysis::Speech, None)
    }

    /// Queue an authorized recording for speech recognition, for visual sampling, or
    /// for both as two jobs that run and retry on their own.
    pub fn submit_analysis(
        &self,
        video: &str,
        file: &str,
        origin: &str,
        language: Option<&str>,
        priority: i64,
        analysis: Analysis,
        max_images: Option<i64>,
    ) -> Result<Job> {
        let s = &self.store.settings;
        if max_images.is_some_and(|cap| analysis == Analysis::Speech || !(1..=IMAGE_CAP).contains(&cap)) {
            return Err(Error::validation(format!(
                "max_images applies to visual analysis and must be between 1 and {IMAGE_CAP}"
            )));
        }
        // The default is not stored, so asking for it is the same job as not asking.
        let max_images = max_images.filter(|cap| *cap != IMAGE_CAP);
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
        if analysis != Analysis::Speech {
            if meta.language.is_some() && analysis == Analysis::Visual {
                return Err(Error::validation(
                    "language applies to speech. Leave it out for analysis=visual",
                ));
            }
            if !s.has_media_root() {
                return Err(Error::validation(MEDIA_ROOT_REQUIRED));
            }
            if !VIDEO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()) {
                return Err(Error::validation(
                    "Visual analysis expects a local video file: mp4, mov, webm or mkv",
                ));
            }
        }
        // A kept download would otherwise come back as a local recording of any
        // video, with a caller's origin and without its acquisition record.
        let first = file.split(['/', '\\']).find(|part| !part.is_empty() && *part != ".");
        if first.is_some_and(|part| part.eq_ignore_ascii_case(URL_AUDIO_DIR)) {
            return Err(Error::validation(
                "Files under url-audio belong to transcribe_url and cannot be submitted",
            ));
        }
        if !(0..=10).contains(&priority) {
            return Err(Error::validation("Priority must be between 0 and 10"));
        }
        // Check a combined submission once, before taking the database lock.
        let limit = match analysis {
            Analysis::Speech => s.max_media_bytes as u64,
            Analysis::Visual => s.max_video_bytes,
            Analysis::Both => s.max_video_bytes.min(s.max_media_bytes as u64),
        };
        let identity = if let Some(root) = &s.remote_import {
            crate::config::validate_remote_key(file)?;
            let (bytes, etag) = crate::storage::head(root, file)?;
            if bytes == 0 || bytes > limit {
                return Err(Error::validation("Expected a nonempty media file within configured size limits"));
            }
            serde_json::to_string(&RemoteIdentity { bytes, etag })
                .map_err(|_| Error::runtime("Cannot identify remote input"))?
        } else {
            let limit = usize::try_from(limit).unwrap_or(usize::MAX);
            file_identity(&open_import(s.import_root.as_deref(), file, limit)?)?
        };
        let input = |visual: bool| JobInput {
            video: v.clone(),
            input_kind: "local".into(),
            identity: identity.clone(),
            language: if visual { None } else { meta.language.clone() },
            file: Some(file.to_string()),
            origin: Some(meta.origin.clone()),
            no_expiry: false,
            visual,
            image_cap: max_images.filter(|_| visual),
        };
        // Both inputs are checked before either job is queued.
        let speech = (analysis != Analysis::Visual).then(|| input(false));
        let visual = (analysis != Analysis::Speech).then(|| input(true));
        self.with_tx(|db| {
            let visual = visual
                .as_ref()
                .map(|input| {
                    ledger::check_media_root(db, s, 0)?;
                    let mut job = self.enqueue(db, input, priority, None, None)?;
                    job.estimate = Some(self.estimate(db, &job.video_id)?);
                    Ok::<_, Error>(job)
                })
                .transpose()?;
            match (&speech, visual) {
                (Some(input), visual) => {
                    let mut job = self.enqueue(db, input, priority, None, None)?;
                    job.visual_job = visual.map(Box::new);
                    Ok(job)
                }
                (None, Some(job)) => Ok(job),
                (None, None) => Err(Error::runtime("No analysis selected")),
            }
        })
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
            visual: false,
            image_cap: None,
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
        if s.remote_import.is_some() {
            return Err(Error::validation("URL audio requires a local IMPORT_ROOT"));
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
            visual: false,
            image_cap: None,
        };
        self.with_tx(|db| {
            let mut job = self.enqueue(db, &input, priority, None, None)?;
            job.downloads_today = Some(ledger::left(db, s, now_unix() as i64)?);
            Ok(job)
        })
    }

    /// Queue a download of one video stream for visual sampling. The worker
    /// fetches it with yt-dlp, and only where the operator set `ALLOW_URL_VIDEO`.
    pub fn watch_url(
        &self,
        url: &str,
        priority: i64,
        no_expiry: bool,
        max_images: Option<i64>,
    ) -> Result<Job> {
        let s = &self.store.settings;
        if !s.allow_url_video {
            return Err(Error::validation(URL_VIDEO_DISABLED));
        }
        if !s.has_media_root() {
            return Err(Error::validation(MEDIA_ROOT_REQUIRED));
        }
        if max_images.is_some_and(|cap| !(1..=IMAGE_CAP).contains(&cap)) {
            return Err(Error::validation(format!("max_images must be between 1 and {IMAGE_CAP}")));
        }
        // Only the validated ID is kept. The worker builds the address it fetches.
        let video = video_id(url)?;
        let input = JobInput {
            video,
            input_kind: "url_video".into(),
            identity: String::new(),
            language: None,
            file: None,
            origin: None,
            no_expiry,
            visual: true,
            // The default is not stored, so asking for it is the same job as not asking.
            image_cap: max_images.filter(|cap| *cap != IMAGE_CAP),
        };
        self.with_tx(|db| {
            // A job that would have nowhere to put its frames takes no download.
            ledger::check_media_root(db, s, 0)?;
            let mut job = self.enqueue(db, &input, priority, None, None)?;
            job.estimate = Some(self.estimate(db, &job.video_id)?);
            job.downloads_today = Some(ledger::left(db, s, now_unix() as i64)?);
            Ok(job)
        })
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
            if input.input_kind == "url_video" && !self.store.settings.allow_url_video {
                return Err(Error::validation(URL_VIDEO_DISABLED));
            }
            if input.input_kind == "url_audio" && self.store.settings.remote_import.is_some() {
                return Err(Error::validation("URL audio requires a local IMPORT_ROOT"));
            }
            if input.visual && !self.store.settings.has_media_root() {
                return Err(Error::validation(MEDIA_ROOT_REQUIRED));
            }
            if input.visual {
                ledger::check_media_root(db, &self.store.settings, 0)?;
            }
            self.enqueue(db, &input, job.priority, Some(&job), prev_key.as_deref())
        })
    }
}
