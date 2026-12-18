//! Samples a pinned video descriptor inside a worker attempt.
//!
//! FFmpeg reads the pinned descriptor twice. The first run lists packets
//! without opening a decoder. The second decodes one stretch of the recording
//! at a time, selects frames, scales them and sends them here over pipes. This
//! process never holds the video in memory.
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::ocr::{self, Reading};
use super::frames::{
    BadStream, Jpeg, JpegSplitter, Kept, MAX_SIDE, MIN_GAP_SECONDS, Probe,
    ProbeFault, ProbeReader, Reason, SCENE_THRESHOLD, SIGNATURE_BYTES, STRETCH_SECONDS, Selector,
    Stamp, StampReader, TICKS_PER_SECOND, picture_changed, plan_stretches,
};
use super::{IMAGE_CAP, INPUT_SQL, JobInput, Jobs, ledger, now_unix, url_video};
use crate::config::Settings;
use crate::error::{Error, Result};
use crate::evidence::{
    Acquisition, LOCAL_VIDEO_METHOD, Provenance, STREAM_OFFSET_MS, URL_VIDEO_METHOD, VIDEO_ALIGNMENT,
    VISUAL_METHOD,
};
use crate::imports::{file_identity, open_import};
use crate::ingestion::executable;
use crate::media::{Cache, Kind, Local, MediaKey, Storage, private_dir, register, stored_bytes};
use crate::sources;
use crate::visual::{self, VisualRun};

/// Containers and decoders FFmpeg may use on a video. Nothing else is opened.
const FORMATS: &str = "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm";
const DECODERS: &str = "h264,hevc,vp9,av1,libdav1d,libaom-av1";
/// FFmpeg's quantizer scale for the stored JPEGs, about quality 80.
const JPEG_QSCALE: u32 = 5;
/// All images of one stretch are held until the stretch is finished.
const MAX_STRETCH_BYTES: usize = 192 * 1024 * 1024;
/// A frame may be this far outside the span of the packets, for rounding.
const TIME_SLACK: f64 = 0.002;
/// How often a running decoder is checked against the lease and the deadline.
const ACTIVE_CHECK: Duration = Duration::from_secs(2);
/// Changes whenever a change to this file would select or encode frames differently.
const SAMPLER_REVISION: u32 = 1;
/// The engine loads its models once for every run, and then reads frame after frame.
const OCR_START: Duration = Duration::from_secs(120);
const OCR_FRAME: Duration = Duration::from_secs(30);
/// Everything the engine may write about the frames of one stretch.
const MAX_OCR_BYTES: usize = 32 * 1024 * 1024;

pub(super) const VISUAL_FAILED: &str =
    "Visual analysis failed. Check FFmpeg, the video file, MEDIA_ROOT, the cache and the limits";
const NO_FFMPEG: &str = "Install FFmpeg 6.1 or later on PATH for visual analysis";
const UNREADABLE: &str = "Cannot read the video. Expected a complete MP4, MOV, WebM or Matroska \
     file with a video stream";
const UNSUPPORTED: &str = "Unsupported video codec. Visual analysis reads H.264, HEVC, VP9 and AV1";
const TOO_LONG: &str = "Video is empty or longer than MAX_MEDIA_SECONDS";
const DECODE_FAILED: &str = "Cannot decode the video. The file may be damaged or cut short";
const TIMEOUT: &str = "Video decode timeout. Raise DECODE_TIMEOUT or FFMPEG_THREADS";
const BAD_TIME: &str = "The video has a frame outside its own duration or out of order";
const TOO_MUCH: &str = "The decoder output is not a bounded stream of JPEG frames";
const CHANGED: &str = "The video file changed while it was read";
/// A copy of a kept download would otherwise come back as a local recording
/// of any video, with a caller's origin and without its acquisition record.
pub(crate) const KEPT_DOWNLOAD: &str =
    "This file is a video kept by watch_url and cannot be submitted as a local recording";
const UNAVAILABLE: &str = "Video file unavailable. Check the file, IMPORT_ROOT and MAX_VIDEO_BYTES";
const INACTIVE: &str = "Job no longer active";
const NO_OCR: &str = "Install Python 3 and the pinned text recognition packages for visual \
     analysis. See docs/deployment.md";
const OCR_NOT_PINNED: &str = "The installed text recognition package or model is not the pinned \
     one. Reinstall the packages in locks/media.txt";
const OCR_FAILED: &str =
    "Text recognition failed. Check the Python packages, JOB_MEMORY_MB and OCR_THREADS";
const OCR_INVALID: &str = "Text recognition returned invalid output";
const OCR_TIMEOUT: &str = "Text recognition timeout. Raise OCR_THREADS or OCR_INTERVAL_SECONDS";
const TEXT_TOO_LARGE: &str = "On-screen text exceeds MAX_SEGMENTS or MAX_TRANSCRIPT_BYTES";

/// How long a child process may run, and what to say when it does not finish well.
struct Watch {
    until: Instant,
    timeout: &'static str,
    failed: &'static str,
    overflow: &'static str,
}

/// What a retry needs to continue after the last finished stretch.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Progress {
    /// Stretches finished so far.
    done: usize,
    selector: Selector,
    /// Frames the decoder has delivered.
    sampled: u64,
    /// Timestamp of the last delivered frame, in decoder ticks.
    last_pts: Option<i64>,
    /// Hash of the last delivered image, to drop an identical next one.
    last_sha256: Option<String>,
    /// Thumbnail of the last image that was offered for storing, in hex.
    last_signature: Option<String>,
    /// The on-screen text so far, with the passage still on screen.
    texts: ocr::Texts,
}

impl Progress {
    fn new(cap: usize) -> Self {
        Self {
            done: 0,
            selector: Selector::new(cap),
            sampled: 0,
            last_pts: None,
            last_sha256: None,
            last_signature: None,
            texts: ocr::Texts::default(),
        }
    }
}

/// Everything one stretch sent back.
struct Stretch {
    images: Vec<Jpeg>,
    signatures: Vec<u8>,
    stamps: Vec<Stamp>,
    status: ExitStatus,
}

/// Where the frames of one attempt wait until the source is saved.
struct Stage {
    name: String,
    dir: PathBuf,
}

impl Stage {
    fn path(&self, sha256: &str) -> PathBuf {
        self.dir.join(format!("{sha256}.jpg"))
    }

    fn holds(&self, kept: &Kept) -> bool {
        fs::symlink_metadata(self.path(&kept.sha256))
            .is_ok_and(|meta| meta.is_file() && meta.len() == kept.bytes)
    }

    fn write(&self, sha256: &str, bytes: &[u8]) -> io::Result<()> {
        let path = self.path(sha256);
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file() && meta.len() == bytes.len() as u64) {
            return Ok(());
        }
        let _ = fs::remove_file(&path);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        file.write_all(bytes)
    }

    fn open(&self, sha256: &str) -> io::Result<File> {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.path(sha256))
    }

    /// Start over with an empty directory that only this user can enter.
    fn reset(&self) -> io::Result<()> {
        match fs::symlink_metadata(&self.dir) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(&self.dir)?,
            Ok(_) => fs::remove_file(&self.dir)?,
            Err(_) => {}
        }
        if let Some(parent) = self.dir.parent() {
            private_dir(parent)?;
        }
        fs::DirBuilder::new().mode(0o700).create(&self.dir)
    }
}

fn ffmpeg(settings: &Settings) -> Result<Command> {
    let mut command = Command::new(executable("ffmpeg").map_err(|_| Error::archive(NO_FFMPEG))?);
    command
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-protocol_whitelist",
            "fd",
            "-format_whitelist",
            FORMATS,
            // Restricts decoders while the file is probed as well as when the picture is decoded.
            "-codec_whitelist",
            DECODERS,
            "-threads",
            &settings.ffmpeg_threads.to_string(),
            "-filter_complex_threads",
            &settings.ffmpeg_threads.to_string(),
            "-copyts",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // The decoder parses untrusted media. It gets no credential, lease or setting.
        .env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    Ok(command)
}

/// Lines FFmpeg prints about streams it is not allowed to decode. They say
/// nothing about the picture.
fn allowlist_noise(line: &str) -> bool {
    let line = line.trim();
    line.is_empty() || line.contains("not on whitelist") || line.starts_with("Last message repeated")
}

/// Read a stream to its end and keep at most `limit` bytes, so a talkative
/// child never blocks on a full pipe.
fn read_capped(mut from: impl Read, limit: usize) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    while let Ok(count @ 1..) = from.read(&mut buffer) {
        let room = limit.saturating_sub(kept.len()).min(count);
        kept.extend_from_slice(&buffer[..room]);
    }
    kept
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

impl Jobs {
    /// True while this attempt may go on: the lease is live and the deadline has not passed.
    fn still_active(&self, lease: &str) -> Result<bool> {
        self.with_tx(|db| {
            let now = now_unix();
            Ok(db
                .query_row(
                    "SELECT 1 FROM media_jobs WHERE lease=? AND state='running' AND lease_until>? AND deadline>?",
                    params![lease, now, now],
                    |_| Ok(()),
                )
                .optional()?
                .is_some())
        })
    }

    /// The limits of one decoder run.
    fn decoding(&self) -> Watch {
        Watch {
            until: Instant::now() + Duration::from_secs(self.store.settings.decode_timeout),
            timeout: TIMEOUT,
            failed: DECODE_FAILED,
            overflow: TOO_MUCH,
        }
    }

    /// Wait for a child whose pipes are being served by `readers`. It is
    /// stopped at the time `watch` gives, when a reader gives up, and when the
    /// job is cancelled or loses its lease or deadline.
    fn attend(
        &self,
        lease: &str,
        child: &mut Child,
        readers: &[&dyn Fn() -> bool],
        abort: &AtomicBool,
        watch: Watch,
    ) -> Result<ExitStatus> {
        let mut checked = Instant::now();
        loop {
            if abort.load(Ordering::Relaxed) {
                stop(child);
                return Err(Error::archive(watch.overflow));
            }
            if readers.iter().all(|finished| finished()) {
                match child.try_wait() {
                    Ok(Some(status)) => return Ok(status),
                    Ok(None) => {}
                    Err(_) => {
                        stop(child);
                        return Err(Error::archive(watch.failed));
                    }
                }
            }
            if Instant::now() >= watch.until {
                stop(child);
                return Err(Error::archive(watch.timeout));
            }
            if checked.elapsed() >= ACTIVE_CHECK {
                checked = Instant::now();
                if !self.still_active(lease).unwrap_or(false) {
                    stop(child);
                    return Err(Error::runtime(INACTIVE));
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// List the packets of the first video and audio stream. No decoder runs.
    fn probe(&self, lease: &str, media: &mut File) -> Result<Probe> {
        let unreadable = |_| Error::archive(UNREADABLE);
        media.seek(SeekFrom::Start(0)).map_err(unreadable)?;
        let mut command = ffmpeg(&self.store.settings)?;
        command
            .args([
                "-i", "fd:", "-map", "0:V:0", "-map", "0:a:0?", "-c", "copy", "-sn", "-dn", "-f",
                "framecrc", "pipe:1",
            ])
            .stdin(Stdio::from(media.try_clone().map_err(unreadable)?));
        let mut child = command.spawn().map_err(|_| Error::archive(NO_FFMPEG))?;
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            stop(&mut child);
            return Err(Error::archive(UNREADABLE));
        };
        let flag = AtomicBool::new(false);
        let abort = &flag;
        let (status, listing, errors) = thread::scope(|scope| {
            let listing = scope.spawn(move || {
                let mut reader = ProbeReader::default();
                let mut lines = BufReader::new(stdout.take(1 << 30));
                let mut line = Vec::new();
                loop {
                    line.clear();
                    match (&mut lines).take(4096).read_until(b'\n', &mut line) {
                        Ok(0) => break,
                        // A line longer than any packet line is not a listing.
                        Ok(4096) if !line.ends_with(b"\n") => {
                            abort.store(true, Ordering::Relaxed);
                            break;
                        }
                        Ok(_) => reader.line(&String::from_utf8_lossy(&line)),
                        Err(_) => break,
                    }
                }
                reader.finish()
            });
            let errors = scope.spawn(move || read_capped(stderr, 64 * 1024));
            let status = self.attend(
                lease,
                &mut child,
                &[&|| listing.is_finished(), &|| errors.is_finished()],
                abort,
                self.decoding(),
            );
            (status, listing.join(), errors.join())
        });
        let status = status.map_err(|error| match error {
            Error::Archive(message) if message == TOO_MUCH => Error::archive(UNREADABLE),
            other => other,
        })?;
        let errors = String::from_utf8_lossy(&errors.unwrap_or_default()).into_owned();
        // Anything FFmpeg reports about the container means the listing may stop
        // short of the real end, so the file is refused and not sampled in part.
        if !status.success() || !errors.lines().all(allowlist_noise) {
            // A listing that got as far as naming another codec is the clearer answer.
            if let Ok(Err(ProbeFault::Codec)) = listing {
                return Err(Error::archive(UNSUPPORTED));
            }
            return Err(Error::archive(UNREADABLE));
        }
        match listing {
            Ok(Ok(found)) => Ok(found),
            Ok(Err(ProbeFault::Codec)) => Err(Error::archive(UNSUPPORTED)),
            _ => Err(Error::archive(UNREADABLE)),
        }
    }

    /// Decode one stretch and collect the frames FFmpeg selects in it.
    fn sample_stretch(
        &self,
        lease: &str,
        media: &mut File,
        start: f64,
        length: Option<f64>,
        max_frames: usize,
    ) -> Result<Stretch> {
        let failed = |_| Error::archive(DECODE_FAILED);
        let s = &self.store.settings;
        media.seek(SeekFrom::Start(0)).map_err(failed)?;
        // The thumbnails travel on a pipe of their own, beside the images on
        // stdout and the timestamps on stderr.
        let mut ends = [0 as libc::c_int; 2];
        // SAFETY: `ends` receives two new descriptors, each owned at once below.
        if unsafe { libc::pipe(ends.as_mut_ptr()) } != 0 {
            return Err(Error::archive(DECODE_FAILED));
        }
        // SAFETY: both descriptors were just created and belong to nothing else.
        let (reading, writing) = unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
        for end in [&reading, &writing] {
            // SAFETY: sets a flag on a descriptor this function owns.
            if unsafe { libc::fcntl(end.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
                return Err(Error::archive(DECODE_FAILED));
            }
        }
        let target = writing.as_raw_fd();
        let interval = s.ocr_interval_ms as f64 / 1000.0;
        let graph = format!(
            "[0:V:0]settb=1/{TICKS_PER_SECOND},\
             select='isnan(prev_selected_t)+gte(t-prev_selected_t,{interval:.3})\
             +gt(scene,{SCENE_THRESHOLD})*gte(t-prev_selected_t,{MIN_GAP_SECONDS})',\
             metadata=mode=print:file='pipe\\:2',split[image][thumb];\
             [image]scale='min({MAX_SIDE},iw)':'min({MAX_SIDE},ih)':\
             force_original_aspect_ratio=decrease:force_divisible_by=2,format=yuv420p[out];\
             [thumb]scale=16:16:flags=area,format=gray[sig]"
        );
        let mut command = ffmpeg(s)?;
        command.args(["-ss", &format!("{start:.3}")]);
        if let Some(length) = length {
            command.args(["-t", &format!("{length:.3}")]);
        }
        command
            .args(["-i", "fd:", "-an", "-sn", "-dn", "-filter_complex", &graph])
            .args(["-map", "[out]", "-fps_mode", "passthrough", "-c:v", "mjpeg"])
            .args(["-q:v", &JPEG_QSCALE.to_string(), "-f", "image2pipe", "pipe:1"])
            .args(["-map", "[sig]", "-fps_mode", "passthrough", "-f", "rawvideo"])
            .arg(format!("pipe:{target}"))
            .stdin(Stdio::from(media.try_clone().map_err(failed)?));
        // SAFETY: only `fcntl`, which is async-signal-safe, runs between fork
        // and exec. It lets the child keep the writing end of the pipe.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(target, libc::F_SETFD, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().map_err(|_| Error::archive(NO_FFMPEG))?;
        // The child holds its own copy. This one would keep the pipe open forever.
        drop(writing);
        drop(command);
        let (Some(mut stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            stop(&mut child);
            return Err(Error::archive(DECODE_FAILED));
        };
        let flag = AtomicBool::new(false);
        let abort = &flag;
        let (status, images, signatures, stamps) = thread::scope(|scope| {
            let images = scope.spawn(move || {
                let mut splitter = JpegSplitter::default();
                let mut images: Vec<Jpeg> = Vec::new();
                let mut total = 0;
                let mut buffer = vec![0u8; 64 * 1024];
                let outcome = loop {
                    match stdout.read(&mut buffer) {
                        Ok(0) => break splitter.finish(),
                        Ok(count) => match splitter.push(&buffer[..count]) {
                            Ok(found) => {
                                total += found.iter().map(|image| image.bytes.len()).sum::<usize>();
                                images.extend(found);
                                if images.len() > max_frames || total > MAX_STRETCH_BYTES {
                                    break Err(BadStream);
                                }
                            }
                            Err(bad) => break Err(bad),
                        },
                        Err(_) => break Err(BadStream),
                    }
                };
                if outcome.is_err() {
                    abort.store(true, Ordering::Relaxed);
                }
                outcome.map(|()| images)
            });
            let signatures = scope.spawn(move || {
                let limit = max_frames * SIGNATURE_BYTES;
                let found = read_capped(File::from(reading), limit + 1);
                if found.len() > limit {
                    abort.store(true, Ordering::Relaxed);
                }
                found
            });
            let stamps = scope.spawn(move || {
                let text = read_capped(stderr, 1024 * 1024);
                let mut reader = StampReader::default();
                for line in String::from_utf8_lossy(&text).lines() {
                    reader.line(line);
                }
                reader.finish()
            });
            let status = self.attend(
                lease,
                &mut child,
                &[&|| images.is_finished(), &|| signatures.is_finished(), &|| stamps.is_finished()],
                abort,
                self.decoding(),
            );
            (status, images.join(), signatures.join(), stamps.join())
        });
        let status = status?;
        let (Ok(Ok(images)), Ok(signatures), Ok(stamps)) = (images, signatures, stamps) else {
            return Err(Error::archive(TOO_MUCH));
        };
        Ok(Stretch { images, signatures, stamps, status })
    }

    /// Read the text on each image with the pinned engine, in one run of the
    /// binding. The answer has one list of checked lines for every image.
    fn read_text(&self, lease: &str, images: &[&Jpeg]) -> Result<Vec<Vec<ocr::Line>>> {
        if images.is_empty() {
            return Ok(Vec::new());
        }
        let s = &self.store.settings;
        let threads = s.ocr_threads.to_string();
        let mut command = Command::new(executable("python3").map_err(|_| Error::archive(NO_OCR))?);
        command
            .args(["-I", "-c", include_str!("ocr_binding.py")])
            // Frames are untrusted. The engine gets no credential, lease, path or setting.
            .env_clear()
            .env("OMP_NUM_THREADS", &threads)
            .env("OPENBLAS_NUM_THREADS", "1")
            .env("MKL_NUM_THREADS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().map_err(|_| Error::archive(NO_OCR))?;
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            stop(&mut child);
            return Err(Error::archive(OCR_FAILED));
        };
        let sent: Vec<_> = images
            .iter()
            .map(|image| json!({"bytes": image.bytes.len(), "width": image.width, "height": image.height}))
            .collect();
        let options = json!({
            "frames": sent,
            "threads": s.ocr_threads,
            "version": ocr::ENGINE_VERSION,
            "models": ocr::MODELS,
        });
        let flag = AtomicBool::new(false);
        let abort = &flag;
        let (status, output) = thread::scope(|scope| {
            // The binding reads all of its input before it writes anything.
            let sending = scope.spawn(move || {
                let sent = writeln!(stdin, "{options}")
                    .and_then(|()| images.iter().try_for_each(|image| stdin.write_all(&image.bytes)));
                drop(stdin);
                sent.is_ok()
            });
            let receiving = scope.spawn(move || {
                let found = read_capped(stdout, MAX_OCR_BYTES + 1);
                if found.len() > MAX_OCR_BYTES {
                    abort.store(true, Ordering::Relaxed);
                }
                found
            });
            let status = self.attend(
                lease,
                &mut child,
                &[&|| sending.is_finished(), &|| receiving.is_finished()],
                abort,
                Watch {
                    until: Instant::now() + OCR_START + OCR_FRAME * images.len() as u32,
                    timeout: OCR_TIMEOUT,
                    failed: OCR_FAILED,
                    overflow: OCR_INVALID,
                },
            );
            let _ = sending.join();
            (status, receiving.join())
        });
        let status = status?;
        match status.code() {
            Some(0) => {}
            Some(3) => return Err(Error::archive(NO_OCR)),
            Some(4) => return Err(Error::archive(OCR_NOT_PINNED)),
            _ => return Err(Error::archive(OCR_FAILED)),
        }
        let output = output.map_err(|_| Error::archive(OCR_FAILED))?;
        let frames: Vec<(u32, u32)> = images.iter().map(|image| (image.width, image.height)).collect();
        ocr::parse(&output, &frames).map_err(|_| Error::archive(OCR_INVALID))
    }

    /// Sample a queued visual job and store what it found.
    pub(super) fn execute_visual(&self, lease: &str) -> Result<()> {
        let started = Instant::now();
        let s = &self.store.settings;
        let revision = ocr::model_revision();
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
        let image_cap = job.image_cap;
        let key = key.ok_or_else(|| Error::runtime(INACTIVE))?;
        let check_config = || {
            if key != self.work_key(&job)? {
                return Err(Error::archive(
                    "Sampling settings or input configuration changed. Submit a new job",
                ));
            }
            Ok(())
        };
        check_config()?;
        // Only the downloader and its script runtime run before the memory cap,
        // which they cannot start under. The job deadline still bounds them.
        // The download is decoded under the cap like any other file.
        let download = match job.input_kind.as_str() {
            "url_video" => Some(self.fetch_video(lease, &job.video, &key)?),
            _ => None,
        };
        super::worker::limit_memory(s)?;
        let limit = usize::try_from(s.max_video_bytes).unwrap_or(usize::MAX);
        let (mut media, verified_hash) = if let Some(found) = &download {
            let file = url_video::open(s, &key, found).inspect_err(|_| self.discard_video(&key))?;
            (file, None)
        } else if let Some(remote) = job.remote()? {
            let (file, hash) = self.fetch_input(lease, &job, &key, &remote)?;
            (file, Some(hash))
        } else {
            let file = open_import(
                s.import_root.as_deref(),
                job.file.as_deref().unwrap_or_default(),
                limit,
            )
            .map_err(|_| Error::archive(UNAVAILABLE))?;
            (file, None)
        };
        let identity = file_identity(&media)?;
        if download.is_none() && verified_hash.is_none() && identity != job.identity {
            return Err(Error::archive(CHANGED));
        }
        let unchanged = |media: &File| -> Result<()> {
            if file_identity(media)? != identity {
                return Err(Error::archive(CHANGED));
            }
            Ok(())
        };
        let file_sha256 = if let Some(hash) = verified_hash {
            hash
        } else {
            let mut digest = Sha256::new();
            io::copy(&mut media, &mut digest).map_err(|_| Error::archive(UNREADABLE))?;
            hex::encode(digest.finalize())
        };
        let file_bytes = media.metadata().map_err(|_| Error::archive(UNREADABLE))?.len();
        if download.is_none() {
            let kept: bool = self.with_tx(|db| {
                Ok(db
                    .prepare("SELECT 1 FROM media_objects WHERE root='media' AND kind='video' AND sha256=?")?
                    .exists([&file_sha256])?)
            })?;
            if kept {
                return Err(Error::archive(KEPT_DOWNLOAD));
            }
        }

        let found = match (self.probe(lease, &mut media), &download) {
            (Ok(found), _) => found,
            (Err(error), Some(_)) => {
                // Nothing a retry could decode either. The next attempt downloads again.
                if matches!(&error, Error::Archive(message) if message == UNREADABLE) {
                    self.discard_video(&key);
                }
                return Err(error);
            }
            (Err(error), None) => return Err(error),
        };
        unchanged(&media)?;
        let duration = found.video_end - found.video_start;
        if let Some(listed) = &download {
            // A file that is not the whole listed video, in the codec that was
            // named, is not evidence of that video.
            let slack = (listed.duration * 0.01).max(2.0);
            if (duration - listed.duration).abs() > slack || found.codec != listed.codec {
                self.discard_video(&key);
                return Err(Error::archive(url_video::MISMATCH));
            }
            // The file has its real size now. The rest of what was held for it is free.
            self.with_tx(|db| {
                Cache::shrink(db, &key, self.cache_need(image_cap) + self.video_need(file_bytes))
            })?;
        }
        if !(duration > 0.0 && duration <= s.max_media_seconds as f64) {
            if download.is_some() {
                self.discard_video(&key);
            }
            return Err(Error::archive(TOO_LONG));
        }
        // Speech from the same file counts from its first audio sample. When
        // the picture starts noticeably earlier or later than that, frames are
        // timed from the sound, so both sources share one zero.
        let audio_zero = found.audio_start.map(|start| if start < 0.0 { 0.0 } else { start });
        let offset_ms = audio_zero
            .map(|zero| ((found.video_start - zero) * 1000.0).round() as i64)
            .filter(|offset| offset.abs() > STREAM_OFFSET_MS);
        let zero = match (offset_ms, audio_zero) {
            (Some(_), Some(zero)) => zero,
            _ => found.video_start,
        };

        let cap = image_cap.unwrap_or(IMAGE_CAP).clamp(1, IMAGE_CAP) as usize;
        let interval = s.ocr_interval_ms as f64 / 1000.0;
        let stretches = plan_stretches(duration);
        // What decides which frames are kept. A retry continues only under the same plan.
        let plan = hex::encode(Sha256::digest(
            json!([
                "visual",
                SAMPLER_REVISION,
                file_sha256,
                s.ocr_interval_ms,
                cap,
                SCENE_THRESHOLD,
                MIN_GAP_SECONDS,
                STRETCH_SECONDS,
                MAX_SIDE,
                JPEG_QSCALE,
                revision,
                s.ocr_min_confidence,
                s.ocr_drop_stray_glyphs,
            ])
            .to_string(),
        ));
        let cache = Cache::new(s);
        let stage_name = format!("stage/{}", &key[..16]);
        let stage = Stage {
            dir: cache.path(&stage_name)?,
            name: stage_name,
        };
        let reserved = cap as u64 * super::STAGE_BYTES_PER_IMAGE;
        let mut progress = self.with_tx(|db| {
            db.execute(
                "DELETE FROM job_chunks WHERE work_key=? AND plan<>?",
                params![key, plan],
            )?;
            let saved: Option<String> = db
                .query_row(
                    "SELECT segments FROM job_chunks WHERE work_key=? AND idx=0",
                    [&key],
                    |row| row.get(0),
                )
                .optional()?;
            let progress = saved
                .and_then(|text| serde_json::from_str::<Progress>(&text).ok())
                .filter(|progress| {
                    progress.done <= stretches.len()
                        && progress.selector.cap() == cap
                        && progress.selector.kept.iter().all(|kept| stage.holds(kept))
                });
            // The directory is in the books before anything is written to it.
            cache.record(db, &stage.name, "stage", reserved, Some(&key), now_unix())?;
            Ok(progress)
        })?;
        if progress.is_none() {
            stage.reset().map_err(|_| Error::archive(VISUAL_FAILED))?;
        }
        let resumed = progress.as_ref().map_or(0.0, |progress| {
            (progress.done as f64 * STRETCH_SECONDS).min(duration)
        });
        let mut progress = progress.take().unwrap_or_else(|| Progress::new(cap));
        self.with_tx(|db| {
            let now = now_unix();
            let changed = db.execute(
                "UPDATE media_jobs SET audio_seconds=?,done_seconds=?,resumed_seconds=?,started=?,updated=?,
                    frames_sampled=?,images_stored=?,cap_reached=?
                 WHERE lease=? AND state='running'",
                params![
                    duration,
                    resumed,
                    resumed,
                    now,
                    now,
                    progress.sampled as i64,
                    progress.selector.kept.len() as i64,
                    progress.selector.cap_reached,
                    lease
                ],
            )?;
            if changed == 0 {
                return Err(Error::runtime(INACTIVE));
            }
            Ok(())
        })?;

        let ticks = TICKS_PER_SECOND as f64;
        for (index, (start, length)) in stretches.iter().enumerate().skip(progress.done) {
            let span = length.unwrap_or(duration - start + 2.0 * STRETCH_SECONDS);
            let max_frames = (span / MIN_GAP_SECONDS).ceil() as usize + 2;
            let stretch = self.sample_stretch(lease, &mut media, *start, *length, max_frames)?;
            unchanged(&media)?;
            if stretch.images.is_empty() {
                // Nothing left to decode here. Whether that is the real end is checked below.
                break;
            }
            if !stretch.status.success()
                || stretch.stamps.len() != stretch.images.len()
                || stretch.signatures.len() != stretch.images.len() * SIGNATURE_BYTES
            {
                return Err(Error::archive(DECODE_FAILED));
            }
            // Files of images that leave the selection go only once the new
            // state is saved, so a retry never resumes from a state without its files.
            let mut dropped: BTreeSet<String> = BTreeSet::new();
            let mut selected = Vec::new();
            let mut stored = BTreeSet::new();
            let previous: u64 = progress.selector.kept.iter()
                .filter(|kept| stored.insert(kept.sha256.clone())).map(|kept| kept.bytes).sum();
            // First the times, and identical neighbours out before anything reads them.
            let mut samples: Vec<(Jpeg, String, f64, usize, f64)> = Vec::new();
            for (position, (image, stamp)) in stretch.images.into_iter().zip(&stretch.stamps).enumerate() {
                let pts = stamp.pts.ok_or_else(|| Error::archive(BAD_TIME))?;
                let seconds = pts as f64 / ticks;
                let inside = seconds >= found.video_start - TIME_SLACK && seconds <= found.video_end + TIME_SLACK;
                if !inside || progress.last_pts.is_some_and(|last| pts <= last) {
                    return Err(Error::archive(BAD_TIME));
                }
                progress.last_pts = Some(pts);
                progress.sampled += 1;
                let sha256 = hex::encode(Sha256::digest(&image.bytes));
                if progress.last_sha256.as_deref() == Some(&sha256) {
                    // Pixel for pixel the frame before it, so its text is the same too.
                    continue;
                }
                progress.last_sha256 = Some(sha256.clone());
                samples.push((image, sha256, seconds, position, stamp.scene_score));
            }
            let pictures: Vec<&Jpeg> = samples.iter().map(|sample| &sample.0).collect();
            let pages = self.read_text(lease, &pictures)?;
            for ((image, sha256, seconds, position, scene_score), lines) in samples.into_iter().zip(pages) {
                // A picture that starts before the sound has no earlier time to go to.
                let time = (seconds - zero).max(0.0);
                let reading: Option<Reading> = ocr::read(lines, s.ocr_min_confidence, s.ocr_drop_stray_glyphs);
                let new_text = progress
                    .texts
                    .sample(time, &sha256, reading, s.max_segments, s.max_transcript_bytes)
                    .map_err(|_| Error::archive(TEXT_TOO_LARGE))?;
                let signature = &stretch.signatures[position * SIGNATURE_BYTES..][..SIGNATURE_BYTES];
                let before = progress.last_signature.as_deref().and_then(|text| hex::decode(text).ok());
                let reason = if progress.selector.untouched() {
                    Reason::First
                } else if scene_score > SCENE_THRESHOLD {
                    Reason::Cut
                } else if before.is_none_or(|before| picture_changed(&before, signature)) {
                    Reason::Picture
                } else if new_text {
                    Reason::Text
                } else {
                    continue;
                };
                progress.last_signature = Some(hex::encode(signature));
                let take = progress.selector.takes(reason);
                let kept = Kept {
                    time,
                    sha256,
                    bytes: image.bytes.len() as u64,
                    width: image.width,
                    height: image.height,
                    reason,
                };
                if take {
                    selected.push((kept.sha256.clone(), image.bytes));
                }
                dropped.extend(progress.selector.offer(kept).into_iter().map(|kept| kept.sha256));
            }
            progress.done = index + 1;
            let snapshot = serde_json::to_string(&progress).map_err(|_| Error::archive(VISUAL_FAILED))?;
            let covered = (progress.done as f64 * STRETCH_SECONDS).min(duration);
            let mut needed = BTreeSet::new();
            let staged: u64 = progress.selector.kept.iter()
                .filter(|kept| needed.insert(kept.sha256.as_str())).map(|kept| kept.bytes).sum();
            selected.retain(|(hash, _)| needed.contains(hash.as_str()) && stored.insert(hash.clone()));
            let peak = previous + selected.iter().map(|(_, data)| data.len() as u64).sum::<u64>();
            self.with_tx(|db| {
                if !db.prepare("SELECT 1 FROM media_jobs WHERE state='running' AND lease=?")?.exists([lease])? {
                    return Err(Error::runtime(INACTIVE));
                }
                cache.record(db, &stage.name, "stage", peak, Some(&key), now_unix())?;
                cache.check_space(db)
            })?;
            for (hash, data) in selected {
                stage.write(&hash, &data).map_err(|_| Error::archive(VISUAL_FAILED))?;
            }
            self.with_tx(|db| {
                let now = now_unix();
                let changed = db.execute(
                    "UPDATE media_jobs SET done_seconds=?,updated=?,frames_sampled=?,images_stored=?,cap_reached=?
                     WHERE lease=? AND state='running' AND lease_until>? AND deadline>?",
                    params![
                        covered,
                        now,
                        progress.sampled as i64,
                        progress.selector.kept.len() as i64,
                        progress.selector.cap_reached,
                        lease,
                        now,
                        now
                    ],
                )?;
                if changed == 0 {
                    return Err(Error::runtime(INACTIVE));
                }
                db.execute(
                    "INSERT OR REPLACE INTO job_chunks(work_key,idx,plan,language,segments,created)
                     VALUES(?,0,?,'',?,?)",
                    params![key, plan, snapshot, now],
                )?;
                cache.record(db, &stage.name, "stage", staged.max(1), Some(&key), now)?;
                Ok(())
            })?;
            for sha256 in dropped.iter().filter(|sha256| !needed.contains(sha256.as_str())) {
                let _ = fs::remove_file(stage.path(sha256));
            }
        }

        // Decoding that stops well before the last listed frame means the file
        // was cut short or is damaged. A partial result would pass for the whole video.
        let reached = progress.last_pts.map_or(f64::NEG_INFINITY, |pts| pts as f64 / ticks);
        let frames = progress.selector.kept.clone();
        if frames.is_empty() || reached < found.video_last - (interval + 1.0) {
            // The finished stretches stay, so a retry after a passing fault continues from them.
            return Err(Error::archive(DECODE_FAILED));
        }
        unchanged(&media)?;
        check_config()?;
        let passages = progress
            .texts
            .clone()
            .finish((found.video_end - zero).max(0.0), s.max_segments, s.max_transcript_bytes)
            .map_err(|_| Error::archive(TEXT_TOO_LARGE))?;

        let mut meta = Provenance::new(match &download {
            Some(_) => url_video::ORIGIN,
            None => job.origin.as_deref().unwrap_or_default(),
        });
        meta.extraction_method = VISUAL_METHOD.into();
        meta.model = Some(ocr::MODEL.into());
        meta.model_revision = Some(revision);
        if let Some(listed) = &download {
            // What the downloader printed about the video. Untrusted text, kept as data.
            meta.channel = listed.channel.clone();
            meta.title = listed.title.clone();
            meta.published_at = listed.published_at.clone();
        }
        // A download is measured against the duration the platform lists.
        let listed_seconds = download.as_ref().map_or(duration, |listed| listed.duration);
        meta.acquisition = Some(Acquisition {
            method: if download.is_some() { URL_VIDEO_METHOD } else { LOCAL_VIDEO_METHOD }.into(),
            sha256: file_sha256.clone(),
            alignment: VIDEO_ALIGNMENT.into(),
            video_duration_ms: ((listed_seconds * 1000.0).round() as i64).max(1),
            decoded_samples_16khz: 0,
            stream_offset_ms: offset_ms,
        });
        let mut sampling = json!({
            "sampler": SAMPLER_REVISION,
            "interval_seconds": interval,
            "scene_threshold": SCENE_THRESHOLD,
            "min_gap_seconds": MIN_GAP_SECONDS,
            "max_side": MAX_SIDE,
            "jpeg_qscale": JPEG_QSCALE,
            "image_cap": cap,
            "cap_reached": progress.selector.cap_reached,
            "frames_sampled": progress.sampled,
            "codec": found.codec,
            "ocr": {
                "engine": ocr::ENGINE,
                "version": ocr::ENGINE_VERSION,
                "binding": ocr::BINDING_REVISION,
                "models": ocr::MODELS,
                "min_confidence": s.ocr_min_confidence,
                "drop_stray_glyphs": s.ocr_drop_stray_glyphs,
            },
        });
        if let (Some(listed), Some(record)) = (&download, sampling.as_object_mut()) {
            record.insert("stream_height".into(), json!(listed.height));
        }
        // Nothing is written under MEDIA_ROOT that would take it past its cap,
        // and nothing stored is removed to make room. What is already stored
        // there under the same content hash adds nothing.
        let keeps_video = download.is_some() && s.keep_video;
        let adding = self.with_tx(|db| {
            let mut known = db.prepare("SELECT 1 FROM media_objects WHERE root='media' AND key=?")?;
            let mut adding = 0u64;
            let mut seen = BTreeSet::new();
            for frame in frames.iter().filter(|frame| seen.insert(frame.sha256.as_str())) {
                let image = MediaKey::content(Kind::Frame, &frame.sha256)?;
                if s.remote_media.is_some() {
                    cache.stage_output(db, &image, frame.bytes, &key, now_unix())?;
                }
                if !known.exists([image.as_str()])? {
                    adding += frame.bytes;
                }
            }
            if keeps_video && s.remote_media.is_some() {
                let video = MediaKey::content(Kind::Video, &file_sha256)?;
                cache.stage_output(db, &video, file_bytes, &key, now_unix())?;
            }
            if s.remote_media.is_some() {
                cache.check_space(db)?;
            }
            if keeps_video && !known.exists([MediaKey::content(Kind::Video, &file_sha256)?.as_str()])? {
                adding += file_bytes;
            }
            if adding > 0 && ledger::media_root_full(db, s, adding)? {
                return Err(Error::archive(ledger::MEDIA_ROOT_FULL));
            }
            Ok(adding)
        })?;
        // With KEEP_VIDEO the file goes under MEDIA_ROOT before the source that
        // refers to it is stored, as the images do.
        let storage = Local::new(s);
        let mut kept: Option<(MediaKey, bool)> = None;
        if keeps_video {
            let video_key = MediaKey::content(Kind::Video, &file_sha256)?;
            let wrote = storage.check(&video_key)? != Some(file_bytes);
            if wrote {
                media.seek(SeekFrom::Start(0)).map_err(|_| Error::archive(VISUAL_FAILED))?;
                storage.write(&video_key, &mut media, file_bytes)?;
            }
            kept = Some((video_key, wrote));
        }
        let chapters = download.as_ref().map(|listed| listed.chapters.clone()).unwrap_or_default();
        let sampled = progress.sampled as i64;
        let cap_reached = progress.selector.cap_reached;
        let saved = visual::save(
            &self.store,
            VisualRun {
                video: &job.video,
                provenance: meta,
                sampling,
                frames: &frames,
                passages: &passages,
                chapters: &chapters,
                // A download is a copy of someone else's upload and expires
                // like other enriched sources, unless the caller said otherwise.
                enriched: download.is_some(),
                no_expiry: job.no_expiry,
            },
            |sha256| stage.open(sha256),
            |db, stored| {
                let mut video_bytes = 0;
                if let Some((video_key, _)) = &kept {
                    // The lock is held now, so no sweep can remove the file under this check.
                    if storage.check(video_key)? != Some(file_bytes) {
                        return Err(Error::archive(VISUAL_FAILED));
                    }
                    let created = sources::iso_micros(sources::now_utc());
                    let media_id = register(db, video_key, Kind::Video, file_bytes, &created)?;
                    db.execute(
                        "INSERT OR IGNORE INTO source_media(source_id,media_id,role) VALUES(?,?,'video')",
                        params![stored.source_id, media_id],
                    )?;
                    video_bytes = file_bytes;
                }
                // Checked again under the lock, where no other job can be storing.
                if adding > 0 && stored_bytes(db)? > s.media_root_max_bytes {
                    return Err(Error::archive(ledger::MEDIA_ROOT_FULL));
                }
                db.execute("DELETE FROM job_chunks WHERE work_key=?", [&key])?;
                let now = now_unix();
                let changed = db.execute(
                    "UPDATE media_jobs SET state='completed',lease=NULL,source_id=?,
                       file=NULL,identity=NULL,origin=NULL,work_key=NULL,
                       done_seconds=audio_seconds,updated=?,finished=unixepoch('subsec'),frames_sampled=?,images_stored=?,
                       cap_reached=?,cpu_seconds=?,wall_seconds=?,stored_bytes=?
                     WHERE lease=? AND state='running' AND lease_until>? AND deadline>?",
                    params![
                        stored.source_id,
                        now,
                        sampled,
                        stored.frames as i64,
                        cap_reached,
                        cpu_seconds(),
                        started.elapsed().as_secs_f64(),
                        (stored.bytes + video_bytes) as i64,
                        lease,
                        now,
                        now
                    ],
                )?;
                if changed == 0 {
                    return Err(Error::runtime(INACTIVE));
                }
                Ok(())
            },
        );
        if let (Err(_), Some((video_key, true))) = (&saved, &kept) {
            // Written by this attempt and referenced by nothing.
            let _ = self.with_tx(|db| {
                let referenced = db
                    .prepare("SELECT 1 FROM media_objects WHERE root='media' AND key=?")?
                    .exists([video_key.as_str()])?;
                if !referenced {
                    let _ = storage.delete(video_key);
                }
                Ok(())
            });
        }
        if let Err(Error::Archive(message)) = &saved {
            if message == visual::STAGED_CHANGED {
                // The staged images cannot be trusted. The next attempt samples again.
                let _ = self.with_tx(|db| {
                    db.execute("DELETE FROM job_chunks WHERE work_key=?", [&key])?;
                    cache.forget(db, &stage.name)
                });
            }
        }
        saved?;
        // The images are under MEDIA_ROOT now. A failure here leaves the folder to the sweep.
        let _ = self.with_tx(|db| cache.forget(db, &stage.name));
        if download.is_some() {
            // Working material. A kept copy is under MEDIA_ROOT by now.
            self.discard_video(&key);
        }
        Ok(())
    }
}

/// Processor seconds this attempt and the decoders it has finished have used.
pub(super) fn cpu_seconds() -> f64 {
    let mut total = 0.0;
    for who in [libc::RUSAGE_SELF, libc::RUSAGE_CHILDREN] {
        // SAFETY: `usage` is written by a successful call only.
        unsafe {
            let mut usage: libc::rusage = std::mem::zeroed();
            if libc::getrusage(who, &mut usage) == 0 {
                for time in [usage.ru_utime, usage.ru_stime] {
                    total += time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
                }
            }
        }
    }
    total
}
