//! Local transcription runs outside the server. Only a live lease can commit evidence.
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{JobInput, Jobs, LEASE_SECONDS, MODEL_FILES, now_unix};
use crate::config::Settings;
use crate::db::Store;
use crate::error::{Error, Result};
use crate::evidence::{Provenance, Segment};
use crate::imports::{file_identity, open_import};
use crate::ingestion::{authorize_archive, decode_ffmpeg_fd, executable, verify_archive_pcm};

const INTERRUPTED: &str = "Worker interrupted or resource limit reached";
const FAILED: &str =
    "Transcription failed. Check FFmpeg, Faster-Whisper, input, language, model and limits";
const MODEL_ERROR: &str = "Provision a complete local model directory in WHISPER_MODEL";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Transcript {
    language: String,
    segments: Vec<Segment>,
}

trait Transcriber {
    fn transcribe(&self, pcm: &[u8], language: Option<&str>) -> Result<Transcript>;
}

struct Whisper<'a>(&'a Settings);

impl Transcriber for Whisper<'_> {
    fn transcribe(&self, pcm: &[u8], language: Option<&str>) -> Result<Transcript> {
        let s = self.0;
        let threads = s.whisper_cpu_threads.to_string();
        let failed = || Error::runtime(FAILED);
        let mut child = Command::new(executable("python3")?)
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
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| failed())?;
        // Never put caller data in argv. The binding consumes the entire input
        // before writing, and failed or truncated output is never accepted.
        let options = json!({"language": language, "max_segments": s.max_segments});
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
            let lease = Uuid::new_v4().simple().to_string();
            let now = now_unix();
            let updated = db.execute(
                "UPDATE media_jobs SET state='running',lease=?,lease_until=?,deadline=?
                 WHERE id=(SELECT w.id FROM media_jobs w WHERE w.state='queued'
                    ORDER BY w.created - 60 * (SELECT max(priority) FROM job_subscribers
                    WHERE work_id=w.id AND cancelled=0),w.created,w.id LIMIT 1)",
                params![lease, now + LEASE_SECONDS, now + s.job_timeout as f64],
            )?;
            Ok((updated == 1).then_some(lease))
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
            db.execute("UPDATE media_jobs SET state='failed',error=?,lease=NULL WHERE lease=? AND state='running'",
                params![message,lease])?;
            Ok(())
        })
    }

    fn execute_job(&self, lease: &str, transcriber: &impl Transcriber) -> Result<()> {
        let s = &self.store.settings;
        let model = Path::new(&s.whisper_model);
        let revision = model_revision(model)?;
        let (job, key) = self.with_tx(|db| {
            let row = db.query_row(
                "SELECT video,input_kind,identity,language,file,origin,work_key FROM media_jobs WHERE lease=? AND state='running'",
                [lease], JobInput::from_row)?;
            db.execute("UPDATE media_jobs SET model_revision=? WHERE lease=?",params![revision,lease])?;
            Ok(row)
        })?;
        let check_config = || {
            if key.as_ref() != Some(&self.work_key(&job)?) {
                return Err(Error::runtime("Model or input configuration changed"));
            }
            Ok(())
        };
        check_config()?;
        let mut meta = Provenance::new(job.origin.as_deref().unwrap_or_default());
        let transcript = if job.input_kind == "owner_archive" {
            let authorize = || authorize_archive(s, &job.video, Some(&job.identity));
            let entry = authorize()?;
            let (pcm, recording) = verify_archive_pcm(s, &entry)?;
            authorize()?;
            let transcript = transcriber.transcribe(&pcm, job.language.as_deref())?;
            let duration = (recording.decoded_samples_16khz as f64 / 16000.0)
                .min(entry.video_duration_ms as f64 / 1000.0);
            if transcript.segments.iter().any(|row| row.end > duration) {
                return Err(Error::archive(
                    "Transcript extends beyond the recording timeline",
                ));
            }
            authorize()?;
            meta.acquisition = Some(recording);
            meta.origin = entry.origin;
            transcript
        } else {
            let media = open_import(
                s.import_root.as_deref(),
                job.file.as_deref().unwrap_or_default(),
                s.max_media_bytes,
            )?;
            let check_file = || {
                if file_identity(&media)? != job.identity {
                    return Err(Error::runtime("Input changed"));
                }
                Ok(())
            };
            check_file()?;
            let pcm = decode_ffmpeg_fd(media.try_clone().map_err(|_| Error::runtime(FAILED))?, s)?;
            check_file()?;
            let transcript = transcriber.transcribe(&pcm, job.language.as_deref())?;
            check_file()?;
            transcript
        };
        check_config()?;
        meta.model = model
            .file_name()
            .and_then(|v| v.to_str())
            .map(str::to_owned);
        meta.model_revision = Some(revision);
        meta.extraction_method = "faster-whisper".into();
        meta.language = Some(transcript.language.clone());
        self.store.save_with_hook(
            &job.video,
            transcript.segments,
            meta,
            &[],
            false,
            false,
            None,
            Some(|db: &Connection, source_id: &str| {
                let now = now_unix();
                let changed = db.execute(
                    "UPDATE media_jobs SET state='completed',lease=NULL,source_id=?,language=?,
                       file=NULL,identity=NULL,origin=NULL,work_key=NULL
                     WHERE lease=? AND state='running' AND lease_until>? AND deadline>?",
                    params![source_id, transcript.language, lease, now, now],
                )?;
                if changed == 0 {
                    return Err(Error::runtime("Job no longer active"));
                }
                Ok(())
            }),
        )?;
        Ok(())
    }
}

/// Dedicated process group. Dropping a running attempt also stops its decoder
/// or inference child, including when a supervisor database operation fails.
struct Attempt {
    lease: String,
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
        "JOB_MEMORY_MB",
        "MAX_MEDIA_BYTES",
        "MAX_MEDIA_SECONDS",
        "MAX_SEGMENTS",
        "MAX_TRANSCRIPT_BYTES",
        "DECODE_TIMEOUT",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    Ok(Attempt {
        lease: lease.to_owned(),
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
    if settings.import_root.is_none() && settings.audio_archive_root.is_none() {
        return Err(Error::validation(
            "The worker requires IMPORT_ROOT or AUDIO_ARCHIVE_ROOT",
        ));
    }
    let jobs = Jobs::new(Store::open(None, settings)?);
    let mut active = Vec::new();
    let mut started = 0;
    loop {
        while active.len() < jobs.store.settings.worker_concurrency && !(once && started > 0) {
            let Some(lease) = jobs.claim()? else {
                break;
            };
            match launch(&lease) {
                Ok(attempt) => active.push(attempt),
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
            active.swap_remove(i);
        }
        if once && active.is_empty() {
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
    // SAFETY: limits apply to this process and its descendants only.
    unsafe {
        libc::nice(s.worker_nice);
        #[cfg(target_os = "linux")]
        {
            let cap = (s.job_memory_mb * 1024 * 1024) as libc::rlim_t;
            let limit = libc::rlimit {
                rlim_cur: cap,
                rlim_max: cap,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 {
                return Err(bad());
            }
        }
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
    match jobs.execute_job(&lease, &Whisper(&jobs.store.settings)) {
        Ok(()) => Ok(()),
        Err(Error::Archive(message)) => jobs.fail(&lease, &message),
        Err(Error::Runtime(message)) if message == MODEL_ERROR => jobs.fail(&lease, MODEL_ERROR),
        Err(_) => jobs.fail(&lease, FAILED),
    }
}
