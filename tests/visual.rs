//! Sample real video with the real supervisor, child and FFmpeg.
//!
//! Every recording is synthetic and generated here by FFmpeg itself: colour
//! cards, noise and a test pattern. Without FFmpeg and its H.264 encoder on
//! PATH each test prints a notice and passes without running.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use youtube_investigator::config::{ProviderKind, Settings};
use youtube_investigator::ingestion::Investigator;
use youtube_investigator::jobs::{Analysis, Job};
use youtube_investigator::visual::{FrameRow, frames};

const VIDEO: &str = "abcdefghijk";
const UNREADABLE: &str =
    "Cannot read the video. Expected a complete MP4, MOV, WebM or Matroska file with a video stream";
const DECODE_FAILED: &str = "Cannot decode the video. The file may be damaged or cut short";

/// The real FFmpeg, if it is installed with an H.264 encoder.
fn ffmpeg() -> Option<PathBuf> {
    let path = std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("ffmpeg"))
        .find(|path| path.is_file())?;
    let encoders = Command::new(&path).args(["-hide_banner", "-encoders"]).output().ok()?;
    String::from_utf8_lossy(&encoders.stdout)
        .contains("libx264")
        .then_some(path)
}

macro_rules! need_ffmpeg {
    () => {
        match ffmpeg() {
            Some(path) => path,
            None => {
                eprintln!(
                    "SKIPPED: FFmpeg with libx264 is not on PATH, so this visual sampling test did not run"
                );
                return;
            }
        }
    };
}

struct Fixture {
    dir: TempDir,
    ffmpeg: PathBuf,
    app: Investigator,
}

impl Fixture {
    fn new(ffmpeg: &Path) -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        for name in ["imports", "tools"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        let app = Investigator::new(Settings {
            evidence_db: root.join("jobs.db"),
            import_root: Some(root.join("imports")),
            media_root: Some(root.join("media")),
            media_cache_dir: Some(root.join("cache")),
            youtube_provider: ProviderKind::Fixture,
            ocr_interval_ms: 1000,
            ..Settings::default()
        })
        .unwrap();
        let fixture = Self { dir, ffmpeg: ffmpeg.to_owned(), app };
        fixture.tool("");
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// The worker's only FFmpeg: the real one, after `before` has run.
    /// `$LOG` names a file the stand-in may write to. The stand-in's PATH holds
    /// nothing else, so it uses shell builtins and absolute paths only.
    fn tool(&self, before: &str) {
        let path = self.path("tools/ffmpeg");
        fs::write(
            &path,
            format!(
                "#!/bin/sh\nLOG='{}'\n{before}\nexec '{}' \"$@\"\n",
                self.path("tool.log").display(),
                self.ffmpeg.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// Run FFmpeg to make a synthetic recording under the import root.
    fn generate(&self, name: &str, args: &[&str]) {
        let output = Command::new(&self.ffmpeg)
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .arg(self.path("imports").join(name))
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    /// Sixteen seconds at ten frames a second with sound:
    /// a noisy still card, a cut at 4 s to a plain card, a caption bar that
    /// appears on it at 10 s with no cut, and a cut at 12 s to a moving pattern.
    fn recording(&self, name: &str, size: &str) {
        let card = format!("color=c=0x204060:s={size}:r=10:d=4,noise=alls=6:allf=t");
        let slide = format!(
            "color=c=0xc0c0c0:s={size}:r=10:d=8,\
             drawbox=x=iw/8:y=ih*3/4:w=iw*3/4:h=ih/10:color=black:t=fill:enable='gte(t,6)'"
        );
        let pattern = format!("testsrc2=s={size}:r=10:d=4");
        self.generate(
            name,
            &[
                "-f", "lavfi", "-i", &card, "-f", "lavfi", "-i", &slide, "-f", "lavfi", "-i", &pattern,
                "-f", "lavfi", "-i", "sine=f=440:d=16",
                "-filter_complex", "[0:v][1:v][2:v]concat=n=3:v=1:a=0[v]",
                "-map", "[v]", "-map", "3:a", "-c:v", "libx264", "-preset", "ultrafast",
                "-pix_fmt", "yuv420p", "-g", "20", "-c:a", "aac", "-shortest",
            ],
        );
    }

    fn worker(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_yt-investigator"));
        cmd.env_clear()
            .env("YOUTUBE_API_KEY", "synthetic-sentinel")
            .env("PATH", self.path("tools"))
            .env("IMPORT_ROOT", self.path("imports"))
            .env("MEDIA_ROOT", self.path("media"))
            .env("MEDIA_CACHE_DIR", self.path("cache"))
            .env("EVIDENCE_DB", &self.app.settings.evidence_db)
            .env("OCR_INTERVAL_SECONDS", "1")
            .env("JOB_TIMEOUT", "120")
            .args(["worker", "--once"]);
        cmd
    }

    fn once(&self) {
        let output = self.worker().output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    fn submit(&self, file: &str, max_images: Option<i64>) -> Job {
        self.app
            .jobs
            .submit_analysis(VIDEO, file, "Synthetic", None, 0, Analysis::Visual, max_images)
            .unwrap()
    }

    /// Queue a visual job, run the worker once and return the job as it ended.
    fn run(&self, file: &str, max_images: Option<i64>) -> Job {
        let job = self.submit(file, max_images);
        self.once();
        self.app.jobs.status(&job.job_id).unwrap()
    }

    fn frames(&self, source_id: &str) -> Vec<FrameRow> {
        frames(&self.app.store.connect().unwrap(), source_id).unwrap()
    }

    fn count(&self, table: &str) -> i64 {
        self.app
            .store
            .connect()
            .unwrap()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0))
            .unwrap()
    }

    /// Every regular file under `MEDIA_ROOT`.
    fn stored_files(&self) -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() { walk(&path, out) } else { out.push(path) }
            }
        }
        let mut out = Vec::new();
        walk(&self.path("media"), &mut out);
        out
    }

    /// A job that failed leaves no source, no frame and no file.
    fn nothing_stored(&self) {
        for table in ["sources", "frames", "media_objects"] {
            assert_eq!(self.count(table), 0, "{table}");
        }
        assert!(self.stored_files().is_empty());
    }
}

fn sha256(path: &Path) -> String {
    hex::encode(Sha256::digest(fs::read(path).unwrap()))
}

/// Width and height from a JPEG's frame header.
fn jpeg_size(bytes: &[u8]) -> (u32, u32) {
    assert_eq!(bytes[..2], [0xFF, 0xD8]);
    assert_eq!(bytes[bytes.len() - 2..], [0xFF, 0xD9]);
    let mut at = 2;
    loop {
        let marker = bytes[at + 1];
        let length = usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
        if matches!(marker, 0xC0..=0xC2) {
            let side = |at: usize| u32::from(u16::from_be_bytes([bytes[at], bytes[at + 1]]));
            return (side(at + 7), side(at + 5));
        }
        at += 2 + length;
    }
}

fn reasons(rows: &[FrameRow]) -> Vec<(&str, f64)> {
    rows.iter().map(|row| (row.reason.as_str(), row.time)).collect()
}

#[test]
fn cuts_a_still_slide_and_text_with_no_cut_become_cited_frames_by_reference() {
    let tool = need_ffmpeg!();
    let f = Fixture::new(&tool);
    f.recording("talk.mp4", "1920x1080");
    let job = f.run("talk.mp4", None);
    assert_eq!(job.state, "completed", "{:?}", job.error);
    let source_id = job.source_id.clone().unwrap();
    let rows = f.frames(&source_id);

    // The first frame, both cuts at their exact presentation times, and the
    // caption bar that arrived without a cut. Nothing from the still stretches.
    let found = reasons(&rows);
    assert_eq!(found[0], ("first", 0.0));
    assert!(found.contains(&("cut", 4.0)) && found.contains(&("cut", 12.0)), "{found:?}");
    assert!(found.contains(&("picture", 10.0)), "{found:?}");
    let quiet = |from: f64, to: f64| !found.iter().any(|(_, time)| *time > from && *time < to);
    assert!(quiet(0.0, 4.0) && quiet(4.0, 10.0) && quiet(10.0, 12.0), "{found:?}");
    // The moving pattern keeps changing, and never as a cut.
    assert!(found.iter().filter(|(reason, time)| *reason == "picture" && *time > 12.0).count() >= 2);
    assert!(found.iter().all(|(reason, time)| *reason != "cut" || [4.0, 12.0].contains(time)));
    assert!(rows.windows(2).all(|pair| pair[0].time < pair[1].time));
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row.ordinal, index as i64 + 1);
        assert_eq!(row.evidence_id, format!("{source_id}:f{}", index + 1));
    }

    // Each image is a private JPEG named by its own hash, scaled to 1280 on the long side.
    let media = fs::canonicalize(f.path("media")).unwrap();
    assert_eq!(fs::metadata(&media).unwrap().permissions().mode() & 0o777, 0o700);
    let mut sizes = Vec::new();
    for row in &rows {
        let path = media.join(&row.key);
        assert_eq!(row.key, format!("frames/{}/{}.jpg", &row.sha256[..2], row.sha256));
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let bytes = fs::read(&path).unwrap();
        assert_eq!(hex::encode(Sha256::digest(&bytes)), row.sha256);
        assert_eq!(bytes.len() as i64, row.bytes);
        assert_eq!(jpeg_size(&bytes), (1280, 720));
        assert_eq!((row.width, row.height), (1280, 720));
        sizes.push(bytes.len());
    }
    assert_eq!(f.stored_files().len(), rows.len());
    eprintln!(
        "measured: {} stored 1280x720 JPEGs, {} to {} bytes, mean {}",
        sizes.len(),
        sizes.iter().min().unwrap(),
        sizes.iter().max().unwrap(),
        sizes.iter().sum::<usize>() / sizes.len()
    );

    // The job reports what it did, in fields a speech job does not have.
    let shown = serde_json::to_value(&job).unwrap();
    assert_eq!(shown["analysis"], "visual");
    assert_eq!(shown["extraction_method"], "video-frames");
    assert_eq!(shown["images_stored"], rows.len());
    assert!(shown["frames_sampled"].as_i64().unwrap() >= 16);
    assert_eq!(shown["cap_reached"], false);
    assert_eq!(shown["video_seconds"], 16.0);
    assert_eq!(shown["progress"], 100.0);
    assert_eq!(shown["audio_seconds"], Value::Null);
    assert!(shown["notice"].as_str().unwrap().contains("without reading on-screen text"));

    // The source is a version of its own, with the file's hash and the sampling record.
    let db = f.app.store.connect().unwrap();
    let (modality, method, acquisition, sampling, passages): (String, String, String, String, i64) = db
        .query_row(
            "SELECT modality,extraction_method,acquisition,sampling,
                (SELECT count(*) FROM passages WHERE source_id=s.id) FROM sources s WHERE id=?",
            [&source_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!((modality.as_str(), method.as_str(), passages), ("visual", "video-frames", 0));
    let acquisition: Value = serde_json::from_str(&acquisition).unwrap();
    assert_eq!(
        acquisition,
        serde_json::json!({
            "method": "local_video",
            "sha256": sha256(&f.path("imports/talk.mp4")),
            "alignment": "video_stream",
            "video_duration_ms": 16000,
        })
    );
    let sampling: Value = serde_json::from_str(&sampling).unwrap();
    assert_eq!(sampling["interval_seconds"], 1.0);
    assert_eq!(sampling["image_cap"], 600);
    assert_eq!(sampling["codec"], "h264");
    assert_eq!(sampling["cap_reached"], false);
    assert_eq!(sampling["frames_sampled"], shown["frames_sampled"]);
    // Existing source tools still read the database.
    let inspected = f.app.sources.inspect(&source_id).unwrap();
    assert_eq!(inspected.extraction_method, "video-frames");
    assert_eq!(inspected.acquisition.unwrap().method, "local_video");

    // Nothing is left in the working cache or the resume table.
    for table in ["cache_entries", "cache_reservations", "job_chunks"] {
        assert_eq!(f.count(table), 0, "{table}");
    }
    assert!(!f.path("cache/stage").exists() || fs::read_dir(f.path("cache/stage")).unwrap().count() == 0);

    // The same file sampled the same way is the same source, and adds no file.
    let again = f.run("talk.mp4", None);
    assert_eq!(again.state, "completed", "{:?}", again.error);
    assert_eq!(again.source_id.as_deref(), Some(source_id.as_str()));
    assert_eq!((f.count("sources"), f.count("frames")), (1, rows.len() as i64));
    assert_eq!(f.stored_files().len(), rows.len());
}

#[test]
fn past_the_cap_shot_changes_are_kept_and_the_job_says_the_cap_was_reached() {
    let tool = need_ffmpeg!();
    let f = Fixture::new(&tool);
    f.recording("talk.mp4", "640x360");
    // A caller may lower the cap and never raise it, and only for the picture.
    let jobs = &f.app.jobs;
    for (analysis, cap) in [(Analysis::Visual, 0), (Analysis::Visual, 601), (Analysis::Speech, 5)] {
        let refused = jobs.submit_analysis(VIDEO, "talk.mp4", "Synthetic", None, 0, analysis, Some(cap));
        assert!(refused.unwrap_err().to_string().contains("max_images"));
    }
    // Asking for the default is the same work as not asking.
    assert_eq!(f.submit("talk.mp4", Some(600)).work_id, f.submit("talk.mp4", None).work_id);
    let whole = f.run("talk.mp4", None);
    assert_eq!(whole.state, "completed", "{:?}", whole.error);
    assert!(f.frames(whole.source_id.as_deref().unwrap()).len() > 3);

    let capped = f.run("talk.mp4", Some(3));
    assert_eq!(capped.state, "completed", "{:?}", capped.error);
    assert_ne!(capped.work_id, whole.work_id);
    assert_eq!((capped.images_stored, capped.cap_reached), (Some(3), Some(true)));
    assert_eq!(capped.frames_sampled, whole.frames_sampled);
    let source_id = capped.source_id.clone().unwrap();
    assert_ne!(Some(&source_id), whole.source_id.as_ref());
    // The first frame and the two cuts outrank every other change.
    assert_eq!(
        reasons(&f.frames(&source_id)),
        [("first", 0.0), ("cut", 4.0), ("cut", 12.0)]
    );
    let sampling: String = f
        .app
        .store
        .connect()
        .unwrap()
        .query_row("SELECT sampling FROM sources WHERE id=?", [&source_id], |r| r.get(0))
        .unwrap();
    let sampling: Value = serde_json::from_str(&sampling).unwrap();
    assert_eq!((&sampling["image_cap"], &sampling["cap_reached"]), (&Value::from(3), &Value::from(true)));
}

#[test]
fn another_codec_and_a_file_cut_short_fail_with_fixed_messages_and_store_nothing() {
    let tool = need_ffmpeg!();
    let f = Fixture::new(&tool);
    f.generate("old.mp4", &["-f", "lavfi", "-i", "testsrc=s=320x240:r=10:d=3", "-c:v", "mpeg4"]);
    let job = f.run("old.mp4", None);
    assert_eq!(job.state, "failed");
    assert_eq!(
        job.error.as_deref(),
        Some("Unsupported video codec. Visual analysis reads H.264, HEVC, VP9 and AV1")
    );
    f.nothing_stored();

    // Cut short three ways: an MP4 without its index, an MP4 whose index
    // promises more than the file holds, and a Matroska file that just stops.
    f.recording("whole.mp4", "320x180");
    let whole = f.path("imports/whole.mp4");
    let cut = |from: &Path, to: &str, part: f64| {
        let bytes = fs::read(from).unwrap();
        fs::write(f.path("imports").join(to), &bytes[..(bytes.len() as f64 * part) as usize]).unwrap();
    };
    cut(&whole, "no-index.mp4", 0.6);
    let copy = |name: &str, extra: &[&str]| {
        let mut args = vec!["-i", whole.to_str().unwrap(), "-c", "copy"];
        args.extend(extra);
        f.generate(name, &args);
    };
    copy("indexed.mp4", &["-movflags", "+faststart"]);
    cut(&f.path("imports/indexed.mp4"), "short-index.mp4", 0.6);
    copy("whole.mkv", &[]);
    cut(&f.path("imports/whole.mkv"), "short.mkv", 0.6);
    for name in ["no-index.mp4", "short-index.mp4", "short.mkv"] {
        let job = f.run(name, None);
        assert_eq!(job.state, "failed", "{name}");
        let error = job.error.clone().unwrap();
        assert!([UNREADABLE, DECODE_FAILED].contains(&error.as_str()), "{name}: {error}");
        // Not even the frames before the break are kept.
        f.nothing_stored();
    }
    // The complete files are fine, so the failures above are about the missing part.
    for name in ["indexed.mp4", "whole.mkv"] {
        let job = f.run(name, None);
        assert_eq!(job.state, "completed", "{name}: {:?}", job.error);
    }
}

#[test]
fn cancelling_a_running_visual_job_stops_the_decoder_and_stores_nothing() {
    let tool = need_ffmpeg!();
    let f = Fixture::new(&tool);
    f.recording("talk.mp4", "320x180");
    // The decoding run waits, so the job is certainly still in it when it is cancelled.
    f.tool(r#"case "$*" in *image2pipe*) echo "$$" > "$LOG"; /bin/sleep 60;; esac"#);
    let job = f.submit("talk.mp4", None);
    let started = Instant::now();
    let mut worker = f.worker().stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let decoder: i32 = loop {
        assert!(started.elapsed() < Duration::from_secs(30), "decoder never started");
        if let Ok(pid) = fs::read_to_string(f.path("tool.log")).unwrap_or_default().trim().parse() {
            break pid;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let running = f.app.jobs.status(&job.job_id).unwrap();
    assert_eq!((running.state.as_str(), running.video_seconds), ("running", Some(16.0)));
    assert_eq!(f.app.jobs.cancel(&job.job_id).unwrap().state, "cancelled");
    assert!(worker.wait().unwrap().success());
    assert!(started.elapsed() < Duration::from_secs(30));
    // The whole process group went with the attempt.
    let gone = Instant::now();
    // SAFETY: signal 0 only asks whether the process exists.
    while unsafe { libc::kill(decoder, 0) } == 0 {
        assert!(gone.elapsed() < Duration::from_secs(5), "the decoder outlived its job");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(f.app.jobs.status(&job.job_id).unwrap().state, "cancelled");
    f.nothing_stored();
    assert_eq!(f.count("cache_reservations"), 0);
}

#[test]
fn a_retry_continues_after_the_last_finished_stretch_and_ends_with_the_same_source() {
    let tool = need_ffmpeg!();
    // Two minutes and ten seconds are two stretches. A pattern that never
    // stops moving gives every sample something to store.
    let long = |f: &Fixture| {
        f.generate(
            "long.mp4",
            &[
                "-f", "lavfi", "-i", "testsrc2=s=160x90:r=5:d=130", "-c:v", "libx264", "-preset",
                "ultrafast", "-pix_fmt", "yuv420p", "-g", "25", "-bitexact", "-an",
            ],
        );
    };
    let whole = Fixture::new(&tool);
    long(&whole);
    let expected = whole.run("long.mp4", None);
    assert_eq!(expected.state, "completed", "{:?}", expected.error);
    assert_eq!(expected.cap_reached, Some(false));

    let f = Fixture::new(&tool);
    fs::copy(whole.path("imports/long.mp4"), f.path("imports/long.mp4")).unwrap();
    // The attempt dies as it starts the second stretch.
    f.tool(
        r#"case "$*" in *image2pipe*)
            all="$*"; rest="${all#*-ss }"; echo "${rest%% *}" >> "$LOG"
            case "$*" in *"-ss 60.000"*) [ -e "$LOG.once" ] || { : > "$LOG.once"; kill -9 "$PPID"; exit 1; };; esac
        esac"#,
    );
    let job = f.run("long.mp4", None);
    assert_eq!(job.state, "failed");
    assert_eq!(job.error.as_deref(), Some("Worker interrupted or resource limit reached"));
    assert_eq!(job.progress, Some(46.2));
    f.nothing_stored();
    assert_eq!(f.count("job_chunks"), 1);
    let staged = fs::read_dir(f.path("cache/stage")).unwrap().count();
    assert_eq!(staged, 1);

    let retried = f.app.jobs.retry(&job.job_id).unwrap();
    assert_eq!(retried.state, "queued");
    f.once();
    let done = f.app.jobs.status(&job.job_id).unwrap();
    assert_eq!(done.state, "completed", "{:?}", done.error);
    // The first stretch was decoded once and the second twice.
    assert_eq!(fs::read_to_string(f.path("tool.log")).unwrap(), "0.000\n60.000\n60.000\n");
    // Frame for frame what an uninterrupted run stores.
    assert_eq!(done.source_id, expected.source_id);
    assert_eq!((done.frames_sampled, done.images_stored), (expected.frames_sampled, expected.images_stored));
    let source_id = done.source_id.unwrap();
    assert_eq!(f.frames(&source_id), whole.frames(&source_id));
    assert_eq!(f.stored_files().len() as i64, f.count("media_objects"));
    for table in ["cache_entries", "job_chunks"] {
        assert_eq!(f.count(table), 0, "{table}");
    }
}

#[test]
fn a_picture_that_starts_later_than_the_sound_is_timed_from_the_sound() {
    let tool = need_ffmpeg!();
    let f = Fixture::new(&tool);
    f.recording("talk.mp4", "320x180");
    let talk = f.path("imports/talk.mp4");
    let talk = talk.to_str().unwrap();
    // The same streams, with the picture half a second late.
    f.generate(
        "late.mkv",
        &["-itsoffset", "0.5", "-i", talk, "-i", talk, "-map", "0:v", "-map", "1:a", "-c", "copy"],
    );
    let together = f.run("talk.mp4", None);
    let late = f.run("late.mkv", None);
    assert_eq!(late.state, "completed", "{:?}", late.error);
    let acquisition = |job: &Job| -> Value {
        let text: String = f
            .app
            .store
            .connect()
            .unwrap()
            .query_row("SELECT acquisition FROM sources WHERE id=?", [job.source_id.as_ref().unwrap()], |r| r.get(0))
            .unwrap();
        serde_json::from_str(&text).unwrap()
    };
    // Sound and picture that start together carry no offset.
    assert!(acquisition(&together).get("stream_offset_ms").is_none());
    assert_eq!(acquisition(&late)["stream_offset_ms"], 500);
    let on_time = f.frames(together.source_id.as_deref().unwrap());
    let shifted = f.frames(late.source_id.as_deref().unwrap());
    assert_eq!(on_time.len(), shifted.len());
    // Every frame is half a second further from the first sound, and is the same image.
    for (a, b) in on_time.iter().zip(&shifted) {
        assert!((b.time - a.time - 0.5).abs() < 0.002, "{} {}", a.time, b.time);
        assert_eq!((&a.sha256, &a.reason), (&b.sha256, &b.reason));
    }
}
