//! Local transcription runs outside the server. Only a live lease can commit evidence.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::chunks::{
    OVERLAP, Piece, REPETITION, SAMPLE_RATE, confidence, covered_seconds, overlap_flags,
    plan_windows, repetition_flags, stitch,
};
use super::{
    DOWNLOAD_LOCK, INPUT_SQL, JobInput, Jobs, LEASE_SECONDS, MODEL_FILES, RESUME_SECONDS,
    WAITING_FOR_DOWNLOAD, WORKER_SECONDS, ledger, now_unix, sampler, url_audio,
};
use crate::config::{Settings, WhisperDevice};
use crate::db::Store;
use crate::error::{Error, Result};
use crate::evidence::{
    ASR_METHOD, Acquisition, Provenance, Segment, URL_AUDIO_ALIGNMENT, URL_AUDIO_METHOD,
    validate_language,
};
use crate::imports::{file_identity, open_import};
use crate::ingestion::{authorize_archive, decode_ffmpeg_fd, executable, verify_archive_pcm};
use crate::media::{CACHE_TOO_SMALL, Cache, Reservation, waiting_reason};

const SWEEP_EVERY: Duration = Duration::from_secs(600);
const BEAT_EVERY: Duration = Duration::from_secs(5);

/// Ends a worker's row when the process leaves its loop for any reason, so
/// the queue shows no worker at once and not after the heartbeat lapses. A
/// killed process cannot do this, and its row lapses on its own.
struct Presence<'a> {
    jobs: &'a Jobs,
    id: String,
}

impl Drop for Presence<'_> {
    fn drop(&mut self) {
        let _ = self.jobs.with_tx(|db| {
            db.execute(
                "UPDATE workers SET seen=?1,until=?1 WHERE id=?2",
                params![now_unix(), self.id],
            )?;
            Ok(())
        });
    }
}
const INTERRUPTED: &str = "Worker interrupted or resource limit reached";
const FAILED: &str =
    "Transcription failed. Check FFmpeg, Faster-Whisper, input, language, model and limits";
const MODEL_ERROR: &str = "Provision a complete local model directory in WHISPER_MODEL";
const NO_SPEECH: &str = "No speech detected in the audio";
const INACTIVE: &str = "Job no longer active";
/// Downloaded audio may differ from the listed duration by this much, or by one percent.
const DURATION_SLACK_SECONDS: f64 = 2.0;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Transcript {
    language: String,
    segments: Vec<Piece>,
    #[serde(default)]
    device: Option<String>,
}

trait Transcriber {
    fn transcribe(&self, pcm: &[u8], language: Option<&str>) -> Result<Transcript>;
}

struct Whisper<'a> {
    settings: &'a Settings,
    /// Set once the GPU failed, so later windows go straight to the CPU.
    gpu_failed: std::cell::Cell<bool>,
}

impl Transcriber for Whisper<'_> {
    fn transcribe(&self, pcm: &[u8], language: Option<&str>) -> Result<Transcript> {
        let gpu = self.settings.whisper_device == WhisperDevice::Cuda && !self.gpu_failed.get();
        if gpu {
            // The binding falls back by itself when CUDA raises an error. A missing
            // library can end the process instead, so the run is repeated here.
            if let Ok(transcript) = self.run(pcm, language, WhisperDevice::Cuda) {
                return Ok(transcript);
            }
            self.gpu_failed.set(true);
        }
        self.run(pcm, language, WhisperDevice::Cpu)
    }
}

impl Whisper<'_> {
    fn run(&self, pcm: &[u8], language: Option<&str>, device: WhisperDevice) -> Result<Transcript> {
        let s = self.settings;
        let threads = s.whisper_cpu_threads.to_string();
        let failed = || Error::runtime(FAILED);
        let mut command = Command::new(executable("python3")?);
        command
            .args(["-I", "-c", include_str!("whisper_binding.py")])
            .env_clear()
            .env("WHISPER_MODEL", &s.whisper_model)
            .env("HF_HUB_OFFLINE", "1")
            .env("OPENBLAS_NUM_THREADS", "1")
            .env("MKL_NUM_THREADS", "1")
            .env("OMP_NUM_THREADS", &threads)
            .env("CT2_NUM_THREADS", &threads)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if device == WhisperDevice::Cuda {
            // The CUDA libraries are found through these two only.
            for name in ["LD_LIBRARY_PATH", "CUDA_VISIBLE_DEVICES"] {
                if let Some(value) = std::env::var_os(name) {
                    command.env(name, value);
                }
            }
        }
        let mut child = command.spawn().map_err(|_| failed())?;
        // Never put caller data in argv. The binding consumes the entire input
        // before writing, and failed or truncated output is never accepted.
        let options = json!({
            "language": language,
            "max_segments": s.max_segments,
            "vad": s.whisper_vad,
            "device": device.as_str(),
        });
        let output = (|| -> io::Result<Vec<u8>> {
            let mut input = child.stdin.take().unwrap();
            writeln!(input, "{options}")?;
            input.write_all(pcm)?;
            drop(input);
            let mut output = Vec::new();
            child
                .stdout
                .take()
                .unwrap()
                .take(s.max_transcript_bytes as u64 + 1)
                .read_to_end(&mut output)?;
            Ok(output)
        })();
        let data = match output {
            Ok(data) if data.len() <= s.max_transcript_bytes => data,
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed());
            }
        };
        if !child.wait().map_err(|_| failed())?.success() {
            return Err(failed());
        }
        serde_json::from_slice(&data).map_err(|_| failed())
    }
}

fn model_revision(root: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    for &name in MODEL_FILES {
        let path = root.join(name);
        if !matches!(name, "model.bin" | "tokenizer.json") && !path.exists() {
            continue;
        }
        if !path.is_file() {
            return Err(Error::runtime(MODEL_ERROR));
        }
        let mut file = File::open(path).map_err(|_| Error::runtime(MODEL_ERROR))?;
        let mut part = Sha256::new();
        io::copy(&mut file, &mut part).map_err(|_| Error::runtime(MODEL_ERROR))?;
        digest.update(name.as_bytes());
        digest.update(part.finalize());
    }
    Ok(hex::encode(digest.finalize()))
}

/// Linux caps the address space of the attempt and everything it starts. Darwin
/// ignores this limit, so its supervisor counts resident pages instead.
pub(super) fn limit_memory(_s: &Settings) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        // CUDA maps far more address space than it uses, so a GPU run has no cap here.
        if _s.whisper_device == WhisperDevice::Cuda {
            return Ok(());
        }
        let cap = (_s.job_memory_mb * 1024 * 1024) as libc::rlim_t;
        let limit = libc::rlimit {
            rlim_cur: cap,
            rlim_max: cap,
        };
        // SAFETY: the limit applies to this process and its descendants only.
        if unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) } != 0 {
            return Err(Error::runtime(INTERRUPTED));
        }
    }
    Ok(())
}

/// What must still hold when a window finishes and when the transcript is saved.
enum Guard {
    Archive,
    File { media: File, identity: String },
}

impl Guard {
    fn check(&self, s: &Settings, job: &JobInput) -> Result<()> {
        match self {
            Self::Archive => authorize_archive(s, &job.video, Some(&job.identity)).map(drop),
            Self::File { media, identity } => {
                if file_identity(media)? != *identity {
                    return Err(Error::runtime("Input changed"));
                }
                Ok(())
            }
        }
    }
}

/// The finished windows of one attempt, as kept for a retry.
struct Finished {
    language: String,
    pieces: Vec<Piece>,
}

impl Jobs {
    fn claim(&self) -> Result<Option<String>> {
        self.with_tx(|db| {
            let s = &self.store.settings;
            let running: i64 = db.query_row(
                "SELECT count(*) FROM media_jobs WHERE state='running'",
                [],
                |r| r.get(0),
            )?;
            if running >= s.worker_concurrency as i64 {
                return Ok(None);
            }
            let now = now_unix();
            // In claim order. A job that cannot have its working space yet
            // is passed over, so it never holds up the jobs behind it.
            struct Queued {
                id: String,
                visual: bool,
                key: String,
                image_cap: Option<i64>,
                kind: String,
                input_bytes: Option<u64>,
                cached: bool,
            }
            let queued: Vec<Queued> = {
                let mut query = db.prepare(
                    "SELECT w.id,w.analysis='visual',w.work_key,w.image_cap,w.input_kind,w.transfer_total,
                        EXISTS(SELECT 1 FROM cache_entries c WHERE c.name='inputs/'||w.input_hash
                            AND c.bytes=w.transfer_total AND c.kind='input')
                     FROM media_jobs w WHERE w.state='queued' AND w.work_key IS NOT NULL
                     ORDER BY w.created - 60 * (SELECT max(priority) FROM job_subscribers
                        WHERE work_id=w.id AND cancelled=0),w.created,w.id LIMIT 64",
                )?;
                query
                    .query_map([], |r| {
                        Ok(Queued {
                            id: r.get(0)?,
                            visual: r.get(1)?,
                            key: r.get(2)?,
                            image_cap: r.get(3)?,
                            kind: r.get(4)?,
                            input_bytes: r.get::<_, Option<i64>>(5)?.map(|v| v as u64),
                            cached: r.get(6)?,
                        })
                    })?
                    .collect::<rusqlite::Result<_>>()?
            };
            let cache = Cache::new(s);
            // One URL download runs at a time on a workspace, whatever the
            // concurrency. A queued one is passed over while another holds the lock.
            let downloading = Self::download_owner(db, now)?.is_some();
            for Queued { id, visual, key, image_cap, kind, input_bytes, cached } in queued {
                let download = super::URL_KINDS.contains(&kind.as_str());
                if download && downloading {
                    db.execute(
                        "UPDATE media_jobs SET waiting=?1 WHERE id=?2 AND waiting IS NOT ?1",
                        params![WAITING_FOR_DOWNLOAD, id],
                    )?;
                    continue;
                }
                let stage = if visual { self.cache_need(image_cap) } else { 0 };
                let file = if kind == "url_video" {
                    self.video_need(s.max_video_bytes)
                } else {
                    input_bytes.unwrap_or_default()
                };
                // A verified cache entry is already charged, pinned by input_hash.
                // It need not fit twice, even if another job is reading it.
                if stage + file > 0 {
                    let reservation = if stage + file > s.media_cache_max_bytes {
                        Reservation::TooLarge
                    } else if cached && stage == 0 {
                        Reservation::Reserved
                    } else {
                        cache.reserve(db, &key, if cached { stage } else { stage + file }, now)?
                    };
                    match reservation {
                        Reservation::Reserved => {}
                        Reservation::Waiting => {
                            db.execute(
                                "UPDATE media_jobs SET waiting=?1 WHERE id=?2 AND waiting IS NOT ?1",
                                params![waiting_reason(db)?, id],
                            )?;
                            continue;
                        }
                        Reservation::TooLarge => {
                            let message = match (input_bytes, visual) {
                                (Some(_), true) => "Input and staging exceed MEDIA_CACHE_MAX_BYTES. Check MAX_VIDEO_BYTES",
                                (Some(_), false) => "Input exceeds MEDIA_CACHE_MAX_BYTES. Check MAX_MEDIA_BYTES",
                                _ => CACHE_TOO_SMALL,
                            };
                            db.execute(
                                "UPDATE media_jobs SET state='failed',error=?,waiting=NULL,finished=? WHERE id=?",
                                params![message, now, id],
                            )?;
                            continue;
                        }
                    }
                }
                let lease = Uuid::new_v4().simple().to_string();
                let timeout = if input_bytes.is_some() { s.transfer_timeout } else { s.job_timeout };
                let updated = db.execute(
                    "UPDATE media_jobs SET state='running',lease=?,lease_until=?,deadline=?,
                        audio_seconds=NULL,done_seconds=NULL,resumed_seconds=NULL,started=NULL,
                        updated=NULL,flagged=NULL,device=NULL,waiting=NULL,claimed=?,transfer_done=?
                     WHERE id=? AND state='queued'",
                    params![
                        lease, now + LEASE_SECONDS, now + timeout as f64, now,
                        input_bytes.map(|size| if cached { size as i64 } else { 0 }), id,
                    ],
                )?;
                if updated == 1 && download {
                    // Taken with the claim, so no second download is claimed
                    // before this one has had the chance to start.
                    db.execute(
                        "INSERT OR REPLACE INTO worker_locks(name,owner,until) VALUES(?,?,?)",
                        params![DOWNLOAD_LOCK, lease, now + s.job_timeout as f64],
                    )?;
                }
                return Ok((updated == 1).then_some(lease));
            }
            Ok(None)
        })
    }

    /// The start of a claimed job's work key, as it appears in download names.
    fn lease_key(&self, lease: &str) -> Option<String> {
        self.with_tx(|db| {
            Ok(db
                .query_row(
                    "SELECT substr(work_key,1,16) FROM media_jobs \
                     WHERE lease=? AND input_kind IN ('url_audio','url_video')",
                    [lease],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten())
        })
        .ok()
        .flatten()
    }

    /// The lease that holds the download lock now. A lock lasts only while its
    /// owner is a running attempt with a live lease, so one that died or was
    /// cancelled frees it without any cleanup.
    fn download_owner(db: &Connection, now: f64) -> Result<Option<String>> {
        db.execute(
            "DELETE FROM worker_locks WHERE name=?1 AND (until<=?2 OR owner NOT IN
                (SELECT lease FROM media_jobs WHERE state='running' AND lease IS NOT NULL AND lease_until>?2))",
            params![DOWNLOAD_LOCK, now],
        )?;
        Ok(db
            .query_row("SELECT owner FROM worker_locks WHERE name=?", [DOWNLOAD_LOCK], |row| row.get(0))
            .optional()?)
    }

    /// Wait for the download lock and take it. The lock is a row in the
    /// workspace, so it holds across every worker process that shares it.
    pub(super) fn take_download_lock(&self, lease: &str) -> Result<()> {
        loop {
            let owner = self.with_tx(|db| {
                let now = now_unix();
                if Self::download_owner(db, now)?.is_none() {
                    db.execute(
                        "INSERT OR IGNORE INTO worker_locks(name,owner,until)
                         SELECT ?1,lease,deadline FROM media_jobs WHERE lease=?2 AND state='running'",
                        params![DOWNLOAD_LOCK, lease],
                    )?;
                }
                let running: bool = db
                    .prepare("SELECT 1 FROM media_jobs WHERE lease=? AND state='running'")?
                    .exists([lease])?;
                if !running {
                    return Err(Error::runtime(INACTIVE));
                }
                Self::download_owner(db, now)
            })?;
            if owner.as_deref() == Some(lease) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(500));
        }
    }

    pub(super) fn release_download_lock(&self, lease: &str) {
        let _ = self.with_tx(|db| {
            db.execute(
                "DELETE FROM worker_locks WHERE name=? AND owner=?",
                params![DOWNLOAD_LOCK, lease],
            )?;
            Ok(())
        });
    }

    /// Run one URL download: alone on the workspace, and counted against the
    /// operator's daily caps from the moment the downloader starts.
    pub(super) fn metered<T>(
        &self,
        lease: &str,
        run: impl FnOnce(&mut dyn url_audio::Meter) -> Result<T>,
    ) -> Result<T> {
        self.take_download_lock(lease)?;
        let mut meter = DownloadMeter { jobs: self, lease, day: None, counted: 0 };
        let result = run(&mut meter);
        self.release_download_lock(lease);
        if let (Err(Error::Archive(message)), Some(day), 0) = (&result, &meter.day, meter.counted) {
            if message == ledger::DAILY_BYTES_REACHED {
                // Refused on the listed size, before any media was fetched.
                let _ = self.with_tx(|db| ledger::release(db, day));
            }
        }
        result
    }

    /// Remove cache files no job will resume from, and stored files whose last
    /// reference is gone.
    fn sweep_media(&self) -> Result<()> {
        let s = &self.store.settings;
        if !s.has_media_root() && s.remote_import.is_none() {
            return Ok(());
        }
        super::inputs::sweep(self)?;
        self.with_tx(|db| {
            let cache = Cache::new(s);
            cache.sweep(db, now_unix() - RESUME_SECONDS)?;
            if s.has_media_root() {
                crate::media::purge_deleted(db, &crate::media::Local::new(s), &cache, 10_000)?;
            }
            Ok(())
        })
    }

    /// Record that this worker process is watching the queue. Rows of workers
    /// that stopped long ago are removed, so the table stays small.
    fn beat(&self, worker: &str) -> Result<()> {
        self.with_tx(|db| {
            let now = now_unix();
            db.execute(
                "INSERT INTO workers(id,started,seen,until) VALUES(?1,?2,?2,?3)
                 ON CONFLICT(id) DO UPDATE SET seen=excluded.seen,until=excluded.until",
                params![worker, now, now + WORKER_SECONDS],
            )?;
            db.execute(
                "DELETE FROM workers WHERE id<>? AND until<=?",
                params![worker, now - RESUME_SECONDS],
            )?;
            Ok(())
        })
    }

    fn heartbeat(&self, lease: &str) -> Result<bool> {
        self.with_tx(|db| {
            Ok(db.execute(
                "UPDATE media_jobs SET lease_until=? WHERE lease=? AND state='running'",
                params![now_unix() + LEASE_SECONDS, lease],
            )? == 1)
        })
    }

    fn fail(&self, lease: &str, message: &str) -> Result<()> {
        self.with_tx(|db| {
            db.execute(
                "UPDATE media_jobs SET state='failed',error=?,lease=NULL,finished=? WHERE lease=? AND state='running'",
                params![message, now_unix(), lease],
            )?;
            Ok(())
        })
    }

    /// Hash and decode the downloaded audio of a `transcribe_url` job. A file
    /// that cannot be used is removed, so the retry downloads it again.
    fn url_pcm(
        &self,
        job: &JobInput,
        stem: &str,
        found: &url_audio::UrlMedia,
        meta: &mut Provenance,
    ) -> Result<(Vec<u8>, Guard)> {
        let s = &self.store.settings;
        let unusable = || {
            url_audio::discard(s, stem, found);
            Error::archive("Downloaded audio is unreadable or larger than MAX_MEDIA_BYTES")
        };
        let mut media = open_import(s.import_root.as_deref(), &found.file, s.max_media_bytes)
            .map_err(|_| unusable())?;
        let identity = file_identity(&media)?;
        let mut digest = Sha256::new();
        io::copy(&mut media, &mut digest).map_err(|_| unusable())?;
        media.seek(SeekFrom::Start(0)).map_err(|_| unusable())?;
        let input = media.try_clone().map_err(|_| unusable())?;
        // A missing decoder is the operator's to fix and says nothing about the file.
        let decoder = executable("ffmpeg").is_ok();
        let pcm = decode_ffmpeg_fd(input, s).map_err(|_| {
            if decoder {
                url_audio::discard(s, stem, found);
            }
            Error::archive("Cannot decode the downloaded audio. Check FFmpeg, duration and timeout")
        })?;
        let guard = Guard::File { media, identity };
        guard.check(s, job)?;
        let samples = pcm.len() / 2;
        let seconds = samples as f64 / SAMPLE_RATE as f64;
        let listed = found.duration.unwrap_or(seconds);
        if (seconds - listed).abs() > DURATION_SLACK_SECONDS.max(listed / 100.0) {
            // A partial file would pass for the whole video.
            url_audio::discard(s, stem, found);
            return Err(Error::archive(
                "Downloaded audio does not match the listed video duration",
            ));
        }
        meta.origin = url_audio::ORIGIN.into();
        meta.channel = found.channel.clone();
        meta.title = found.title.clone();
        meta.published_at = found.published_at.clone();
        meta.acquisition = Some(Acquisition {
            method: URL_AUDIO_METHOD.into(),
            sha256: hex::encode(digest.finalize()),
            alignment: URL_AUDIO_ALIGNMENT.into(),
            video_duration_ms: (listed * 1000.0).round() as i64,
            decoded_samples_16khz: samples as i64,
            stream_offset_ms: None,
        });
        Ok((pcm, guard))
    }

    fn execute_job(&self, lease: &str, transcriber: &impl Transcriber) -> Result<()> {
        let began = Instant::now();
        let s = &self.store.settings;
        let visual: bool = self.with_tx(|db| {
            Ok(db.query_row(
                "SELECT analysis='visual' FROM media_jobs WHERE lease=? AND state='running'",
                [lease],
                |row| row.get(0),
            )?)
        })?;
        if visual {
            // The speech model plays no part in a visual run. Every failure
            // is reported in words about the picture.
            return self.execute_visual(lease).map_err(|error| match error {
                Error::Archive(_) => error,
                _ => Error::archive(sampler::VISUAL_FAILED),
            });
        }
        let model = Path::new(&s.whisper_model);
        let revision = model_revision(model)?;
        let (job, key) = self.with_tx(|db| {
            let row = db.query_row(
                &format!("{INPUT_SQL} WHERE lease=? AND state='running'"),
                [lease],
                JobInput::from_row,
            )?;
            db.execute(
                "UPDATE media_jobs SET model_revision=? WHERE lease=?",
                params![revision, lease],
            )?;
            Ok(row)
        })?;
        let key = key.ok_or_else(|| Error::runtime(INACTIVE))?;
        let check_config = || {
            if key != self.work_key(&job)? {
                return Err(Error::runtime("Model or input configuration changed"));
            }
            Ok(())
        };
        check_config()?;
        let mut meta = Provenance::new(job.origin.as_deref().unwrap_or_default());
        let mut download = None;
        // An archive transcript may not pass the end of the attested timeline.
        let mut timeline = None;
        let stem = url_audio::stem(&job.video, &key);
        let (pcm, guard) = match job.input_kind.as_str() {
            "url_audio" => {
                // Only the downloader and its script runtime run before the memory
                // cap, which they cannot start under. The job deadline still bounds
                // them. The download is decoded under the cap like any other file.
                let found = self.metered(lease, |meter| url_audio::fetch(s, &job.video, &stem, meter))?;
                limit_memory(s)?;
                let (pcm, guard) = self.url_pcm(&job, &stem, &found, &mut meta)?;
                download = Some(found);
                (pcm, guard)
            }
            "owner_archive" => {
                limit_memory(s)?;
                let entry = authorize_archive(s, &job.video, Some(&job.identity))?;
                let (pcm, recording) = verify_archive_pcm(s, &entry)?;
                Guard::Archive.check(s, &job)?;
                timeline = Some(
                    (recording.decoded_samples_16khz as f64 / SAMPLE_RATE as f64)
                        .min(entry.video_duration_ms as f64 / 1000.0),
                );
                meta.acquisition = Some(recording);
                meta.origin = entry.origin;
                (pcm, Guard::Archive)
            }
            _ => {
                limit_memory(s)?;
                let remote = job.remote()?;
                let media = match &remote {
                    Some(identity) => self.fetch_input(lease, &job, &key, identity)?.0,
                    None => open_import(
                        s.import_root.as_deref(),
                        job.file.as_deref().unwrap_or_default(),
                        s.max_media_bytes,
                    )?,
                };
                let identity = file_identity(&media)?;
                if remote.is_none() && identity != job.identity {
                    return Err(Error::runtime("Input changed"));
                }
                let input = media.try_clone().map_err(|_| Error::runtime(FAILED))?;
                let pcm = decode_ffmpeg_fd(input, s)?;
                let guard = Guard::File { media, identity };
                guard.check(s, &job)?;
                (pcm, guard)
            }
        };

        // Long audio is recognized one window at a time. Each finished window is
        // stored, so an attempt that dies resumes after the last one on retry.
        let total = pcm.len() / 2;
        let seconds = total as f64 / SAMPLE_RATE as f64;
        let windows = plan_windows(total, s.chunk_seconds, s.chunk_overlap_seconds);
        let plan = hex::encode(Sha256::digest(
            json!([
                hex::encode(Sha256::digest(&pcm)),
                s.chunk_seconds,
                s.chunk_overlap_seconds,
                s.whisper_vad,
                job.language,
                revision,
            ])
            .to_string(),
        ));
        let mut done: BTreeMap<usize, Finished> = self.with_tx(|db| {
            // Windows cut from other audio, or under other settings, cannot be joined.
            db.execute(
                "DELETE FROM job_chunks WHERE work_key=? AND plan<>?",
                params![key, plan],
            )?;
            let mut done = BTreeMap::new();
            let mut query =
                db.prepare("SELECT idx,language,segments FROM job_chunks WHERE work_key=?")?;
            let mut rows = query.query([&key])?;
            while let Some(row) = rows.next()? {
                let index = row.get::<_, i64>(0)? as usize;
                let language: String = row.get(1)?;
                let pieces = serde_json::from_str(&row.get::<_, String>(2)?);
                if let (true, Ok(pieces)) = (index < windows.len(), pieces) {
                    done.insert(index, Finished { language, pieces });
                }
            }
            let resumed = covered_seconds(&windows, |index| done.contains_key(&index));
            let now = now_unix();
            let changed = db.execute(
                "UPDATE media_jobs SET audio_seconds=?,done_seconds=?,resumed_seconds=?,started=?,updated=?
                 WHERE lease=? AND state='running'",
                params![seconds, resumed, resumed, now, now, lease],
            )?;
            if changed == 0 {
                return Err(Error::runtime(INACTIVE));
            }
            Ok(done)
        })?;
        // The first window with speech settles the language for the rest.
        let mut language = job.language.clone().or_else(|| {
            done.values()
                .find(|chunk| !chunk.pieces.is_empty())
                .map(|chunk| chunk.language.clone())
        });
        let mut count: usize = done.values().map(|chunk| chunk.pieces.len()).sum();
        let mut device = None;
        for (index, window) in windows.iter().enumerate() {
            if done.contains_key(&index) {
                continue;
            }
            let transcript =
                transcriber.transcribe(&pcm[window.start * 2..window.end * 2], language.as_deref())?;
            guard.check(s, &job)?;
            let spoken = validate_language(&transcript.language)?;
            let mut pieces = Vec::with_capacity(transcript.segments.len());
            for mut piece in transcript.segments {
                // Reuse the evidence rules, so a window that could not be saved is not kept.
                let row = Segment {
                    start: piece.start + window.start_seconds(),
                    end: piece.end + window.start_seconds(),
                    text: piece.text,
                    speaker: None,
                    confidence: None,
                    language: None,
                };
                row.validate()?;
                // Checked before the window is kept, so a retry never resumes from it.
                if timeline.is_some_and(|limit| row.end > limit) {
                    return Err(Error::archive(
                        "Transcript extends beyond the recording timeline",
                    ));
                }
                // The model can place a timestamp in the padding after the audio it
                // was given. An end out there is cut back to the audio, and a
                // segment that starts out there has no audio behind it at all.
                let limit = window.end_seconds();
                if row.start >= limit {
                    continue;
                }
                (piece.start, piece.end, piece.text) = (row.start, row.end.min(limit), row.text);
                piece.avg_logprob = piece.avg_logprob.filter(|v| v.is_finite());
                piece.compression_ratio = piece.compression_ratio.filter(|v| v.is_finite());
                pieces.push(piece);
            }
            count += pieces.len();
            if count > s.max_segments {
                return Err(Error::runtime(FAILED));
            }
            if language.is_none() && !pieces.is_empty() {
                language = Some(spoken.clone());
            }
            if let Some(used) = transcript.device.filter(|d| matches!(d.as_str(), "cpu" | "cuda")) {
                device = Some(used);
            }
            let stored = serde_json::to_string(&pieces).map_err(|_| Error::runtime(FAILED))?;
            done.insert(index, Finished { language: spoken, pieces });
            let covered = covered_seconds(&windows, |index| done.contains_key(&index));
            self.with_tx(|db| {
                let now = now_unix();
                let changed = db.execute(
                    "UPDATE media_jobs SET done_seconds=?,updated=?,device=?
                     WHERE lease=? AND state='running' AND lease_until>? AND deadline>?",
                    params![covered, now, device, lease, now, now],
                )?;
                if changed == 0 {
                    return Err(Error::runtime(INACTIVE));
                }
                db.execute(
                    "INSERT OR REPLACE INTO job_chunks(work_key,idx,plan,language,segments,created)
                     VALUES(?,?,?,?,?,?)",
                    params![key, index as i64, plan, done[&index].language, stored, now],
                )?;
                Ok(())
            })?;
        }
        drop(pcm);

        let chunks = (0..windows.len())
            .map(|index| done.remove(&index).map(|chunk| chunk.pieces))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| Error::runtime(FAILED))?;
        let pieces = stitch(&windows, chunks);
        let Some(language) = language.filter(|_| !pieces.is_empty()) else {
            // Nothing to resume from: another attempt has to listen again.
            self.with_tx(|db| {
                db.execute("DELETE FROM job_chunks WHERE work_key=?", [&key])?;
                Ok(())
            })?;
            return Err(Error::archive(NO_SPEECH));
        };
        // The transcript is sorted, so a position in it is the passage's ordinal.
        let mut flags: Vec<(i64, &str)> = Vec::new();
        for (kind, marks) in [
            (REPETITION, repetition_flags(&pieces)),
            (OVERLAP, overlap_flags(&pieces)),
        ] {
            let marked = marks.iter().enumerate().filter(|(_, mark)| **mark);
            flags.extend(marked.map(|(index, _)| (index as i64 + 1, kind)));
        }
        let mut flagged: Vec<i64> = flags.iter().map(|(ordinal, _)| *ordinal).collect();
        flagged.sort_unstable();
        flagged.dedup();
        let flagged = flagged.len() as i64;
        let segments = pieces
            .into_iter()
            .map(|piece| Segment {
                start: piece.start,
                end: piece.end,
                text: piece.text,
                speaker: None,
                confidence: confidence(piece.avg_logprob),
                language: None,
            })
            .collect();
        guard.check(s, &job)?;
        check_config()?;
        meta.model = model
            .file_name()
            .and_then(|v| v.to_str())
            .map(str::to_owned);
        meta.model_revision = Some(revision);
        meta.extraction_method = ASR_METHOD.into();
        meta.language = Some(language.clone());
        let chapters = download
            .as_ref()
            .map(|found| found.chapters.clone())
            .unwrap_or_default();
        self.store.save_with_hook(
            &job.video,
            segments,
            meta,
            &chapters,
            // Platform metadata came with the download, so the record expires
            // like other enriched sources unless the caller asked otherwise.
            download.is_some(),
            job.no_expiry,
            None,
            Some(|db: &Connection, source_id: &str| {
                let mut flag = db.prepare(
                    "INSERT OR IGNORE INTO passage_flags(source_id,ordinal,flag) VALUES(?,?,?)",
                )?;
                for (ordinal, kind) in &flags {
                    flag.execute(params![source_id, ordinal, kind])?;
                }
                drop(flag);
                db.execute("DELETE FROM job_chunks WHERE work_key=?", [&key])?;
                let now = now_unix();
                let changed = db.execute(
                    "UPDATE media_jobs SET state='completed',lease=NULL,source_id=?,language=?,
                       file=NULL,identity=NULL,origin=NULL,work_key=NULL,
                       done_seconds=audio_seconds,updated=?,finished=unixepoch('subsec'),flagged=?,cpu_seconds=?,wall_seconds=?
                     WHERE lease=? AND state='running' AND lease_until>? AND deadline>?",
                    params![
                        source_id,
                        language,
                        now,
                        flagged,
                        sampler::cpu_seconds(),
                        began.elapsed().as_secs_f64(),
                        lease,
                        now,
                        now
                    ],
                )?;
                if changed == 0 {
                    return Err(Error::runtime(INACTIVE));
                }
                Ok(())
            }),
        )?;
        if let Some(found) = download {
            url_audio::finish(s, &job.video, &stem, &found);
        }
        Ok(())
    }
}

/// Counts one job's download in the workspace's daily ledger.
struct DownloadMeter<'a> {
    jobs: &'a Jobs,
    lease: &'a str,
    /// The day the download is counted on, once the downloader was allowed to start.
    day: Option<String>,
    counted: u64,
}

impl url_audio::Meter for DownloadMeter<'_> {
    fn begin(&mut self) -> Result<u64> {
        let settings = &self.jobs.store.settings;
        let (day, budget) = self
            .jobs
            .with_tx(|db| ledger::begin(db, settings, self.lease, now_unix() as i64))?;
        self.day = Some(day);
        Ok(budget)
    }

    fn arrived(&mut self, total: u64) {
        let fresh = total.saturating_sub(self.counted);
        let recorded = self
            .jobs
            .with_tx(|db| ledger::arrived(db, self.lease, fresh, now_unix() as i64));
        if fresh > 0 && recorded.is_ok() {
            self.counted = total;
        }
    }
}

/// Dedicated process group. Dropping a running attempt also stops its decoder
/// or inference child, including when a supervisor database operation fails.
struct Attempt {
    lease: String,
    /// Names the downloads of this attempt, for cleanup once it ends.
    key: Option<String>,
    child: Child,
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            // SAFETY: this is the group created for this unreaped child only.
            unsafe {
                libc::killpg(self.child.id() as i32, libc::SIGKILL);
            }
            let _ = self.child.wait();
        }
    }
}

fn launch(lease: &str) -> io::Result<Attempt> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("worker-child")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_clear()
        .env("JOB_LEASE", lease)
        .env("JOB_PARENT", std::process::id().to_string());
    for name in [
        "PATH",
        "EVIDENCE_DB",
        "IMPORT_ROOT",
        "AUDIO_ARCHIVE_ROOT",
        "WHISPER_MODEL",
        "WHISPER_CPU_THREADS",
        "FFMPEG_THREADS",
        "WORKER_NICE",
        "JOB_CPU_SECONDS",
        "JOB_TIMEOUT",
        "JOB_MEMORY_MB",
        "MAX_MEDIA_BYTES",
        "MAX_MEDIA_SECONDS",
        "MAX_SEGMENTS",
        "MAX_TRANSCRIPT_BYTES",
        "DECODE_TIMEOUT",
        "WHISPER_VAD",
        "WHISPER_DEVICE",
        "CHUNK_SECONDS",
        "CHUNK_OVERLAP_SECONDS",
        "ALLOW_URL_AUDIO",
        "KEEP_AUDIO",
        "ALLOW_URL_VIDEO",
        "KEEP_VIDEO",
        "MEDIA_ROOT",
        "MEDIA_CACHE_DIR",
        "MEDIA_CACHE_MAX_BYTES",
        "MAX_VIDEO_BYTES",
        "URL_MEDIA_DAILY_DOWNLOADS",
        "URL_MEDIA_DAILY_BYTES",
        "MEDIA_ROOT_MAX_BYTES",
        "OCR_INTERVAL_SECONDS",
        "OCR_MIN_CONFIDENCE",
        "OCR_DROP_STRAY_GLYPHS",
        "OCR_THREADS",
        // Read by the attempt and passed to the downloader's command line alone.
        "URL_MEDIA_PROXY",
        // Read only when WHISPER_DEVICE=cuda, and passed to the binding alone.
        "LD_LIBRARY_PATH",
        "CUDA_VISIBLE_DEVICES",
    ].into_iter().chain(crate::config::STORAGE_ENV.iter().copied()) {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    Ok(Attempt {
        lease: lease.to_owned(),
        key: None,
        child: command.spawn()?,
    })
}

#[cfg(target_os = "macos")]
fn group_memory_kib(pid: u32) -> Result<u64> {
    // Darwin does not enforce RLIMIT_AS. Count resident pages across the group.
    let bad = || Error::runtime("Unable to monitor worker memory");
    let output = Command::new("/bin/ps")
        .args(["-axo", "pgid=,rss="])
        .env_clear()
        .output()
        .map_err(|_| bad())?;
    if !output.status.success() {
        return Err(bad());
    }
    let mut total = 0;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.split_whitespace();
        if fields.next().and_then(|v| v.parse::<u32>().ok()) == Some(pid) {
            total += fields
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .ok_or_else(bad)?;
        }
    }
    Ok(total)
}

pub(crate) fn supervise(settings: Settings, once: bool) -> Result<usize> {
    // A worker that only downloads video for `watch_url` reads neither root.
    let watches = settings.allow_url_video && settings.has_media_root();
    if !settings.has_import_root() && settings.audio_archive_root.is_none() && !watches && settings.remote_media.is_none() {
        return Err(Error::validation(
            "The worker requires IMPORT_ROOT or AUDIO_ARCHIVE_ROOT, or MEDIA_ROOT with ALLOW_URL_VIDEO=1",
        ));
    }
    let jobs = Jobs::new(Store::open(None, settings)?);
    if !once && jobs.store.settings.remote_media.is_some() {
        // Network waits must never delay lease heartbeats or cancellation.
        let store = jobs.store.clone();
        thread::Builder::new().name("media-delivery".into()).spawn(move || loop {
            let _ = crate::storage::outputs::drain(&store);
            thread::sleep(Duration::from_secs(2));
        }).map_err(|_| Error::runtime("Cannot start media delivery"))?;
    }
    // Declared before the attempts, so they are stopped before the row ends.
    let presence = Presence { jobs: &jobs, id: Uuid::new_v4().simple().to_string() };
    jobs.beat(&presence.id)?;
    let mut beaten = Instant::now();
    let mut active = Vec::new();
    let mut started = 0;
    // Downloads of jobs that will not resume are removed at start, after each
    // attempt and every few minutes. A failed sweep never stops the worker.
    let mut swept = Instant::now();
    let _ = url_audio::sweep(&jobs, None);
    let _ = jobs.sweep_media();
    loop {
        if swept.elapsed() >= SWEEP_EVERY {
            swept = Instant::now();
            let _ = url_audio::sweep(&jobs, None);
            let _ = jobs.sweep_media();
        }
        if beaten.elapsed() >= BEAT_EVERY {
            beaten = Instant::now();
            jobs.beat(&presence.id)?;
        }
        while active.len() < jobs.store.settings.worker_concurrency && !(once && started > 0) {
            let Some(lease) = jobs.claim()? else {
                break;
            };
            let key = jobs.lease_key(&lease);
            match launch(&lease) {
                Ok(mut attempt) => {
                    attempt.key = key;
                    active.push(attempt);
                }
                Err(_) => {
                    jobs.fail(&lease, "Unable to launch worker")?;
                    return Err(Error::runtime("Unable to launch worker"));
                }
            }
            started += 1;
        }
        for i in (0..active.len()).rev() {
            let attempt = &mut active[i];
            if attempt
                .child
                .try_wait()
                .map_err(|_| Error::runtime(INTERRUPTED))?
                .is_some()
            {
                // A normal exit has already released its lease.
                jobs.fail(&attempt.lease, INTERRUPTED)?;
            } else if jobs.heartbeat(&attempt.lease)? {
                #[cfg(target_os = "macos")]
                match group_memory_kib(attempt.child.id()) {
                    Ok(kib) if kib > jobs.store.settings.job_memory_mb * 1024 => {
                        jobs.fail(&attempt.lease, "Memory limit exceeded")?;
                        active.swap_remove(i);
                    }
                    Err(error) => {
                        jobs.fail(&attempt.lease, "Unable to monitor worker memory")?;
                        return Err(error);
                    }
                    _ => {}
                }
                continue;
            }
            let mut ended = active.swap_remove(i);
            let key = ended.key.take();
            // Stop the whole group first, so a cancelled download writes nothing more.
            drop(ended);
            let _ = url_audio::sweep(&jobs, key.as_deref());
            if let Some(key) = &key {
                let _ = jobs.sweep_video(key);
            }
        }
        if once && active.is_empty() {
            crate::storage::outputs::drain(&jobs.store)?;
            return Ok(started);
        }
        thread::sleep(Duration::from_millis(if active.is_empty() {
            1000
        } else {
            250
        }));
    }
}

pub(crate) fn run_child() -> Result<()> {
    let bad = || Error::runtime(INTERRUPTED);
    let parent: libc::pid_t = std::env::var("JOB_PARENT")
        .ok()
        .and_then(|id| id.parse().ok())
        .ok_or_else(bad)?;
    let lease = std::env::var("JOB_LEASE").map_err(|_| bad())?;
    // SAFETY: require the isolated worker group before arming the orphan guard.
    if unsafe { libc::getppid() != parent || libc::getpgrp() != libc::getpid() } {
        return Err(bad());
    }
    let s = Settings::from_env()?;
    // SAFETY: limits apply to this process and its descendants only. The
    // memory cap follows in `execute_job`, once any download has finished.
    unsafe {
        libc::nice(s.worker_nice);
        if s.job_cpu_seconds != 0 {
            let cap = s.job_cpu_seconds as libc::rlim_t;
            let limit = libc::rlimit {
                rlim_cur: cap,
                rlim_max: cap,
            };
            if libc::setrlimit(libc::RLIMIT_CPU, &limit) != 0 {
                return Err(bad());
            }
        }
    }
    thread::spawn(move || {
        // SAFETY: a reparented worker must stop its own process group.
        unsafe {
            while libc::getppid() == parent {
                thread::sleep(Duration::from_millis(250));
            }
            libc::killpg(libc::getpid(), libc::SIGKILL);
        }
    });
    let jobs = Jobs::new(Store::open(None, s)?);
    let whisper = Whisper {
        settings: &jobs.store.settings,
        gpu_failed: std::cell::Cell::new(false),
    };
    match jobs.execute_job(&lease, &whisper) {
        Ok(()) => Ok(()),
        Err(Error::Archive(message)) => jobs.fail(&lease, &message),
        Err(Error::Runtime(message)) if message == MODEL_ERROR => jobs.fail(&lease, MODEL_ERROR),
        Err(_) => jobs.fail(&lease, FAILED),
    }
}
