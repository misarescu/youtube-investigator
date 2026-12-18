//! `watch_url` with a stand-in downloader and the real supervisor and child.
//!
//! No test reaches a network. The "download" is a synthetic clip that FFmpeg
//! generates here, copied into place by a shell script named `yt-dlp`. Tests
//! that decode it print a notice and pass without running where FFmpeg with
//! an H.264 encoder is not on PATH. The others run everywhere.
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
use youtube_investigator::jobs::download_errors::DownloadFailure;
use youtube_investigator::jobs::{Analysis, Job, URL_VIDEO_DISABLED};
use youtube_investigator::visual::frames;

const VIDEO: &str = "abcdefghijk";
const MISMATCH: &str = "Downloaded video does not match the listed video duration";
const KEPT: &str = "This file is a video kept by watch_url and cannot be submitted as a local recording";

/// A stand-in for the text recognition engine that reads no text on any frame.
const ENGINE: &str = r#"#!/bin/sh
IFS= read -r header
/bin/cat > /dev/null
frames="${header#*\"frames\":[}"; frames="${frames%%]*}"
out='{"frames":['; sep=
while [ -n "$frames" ]; do
    one="${frames%%\}*}"; frames="${frames#*\}}"; frames="${frames#,}"
    w="${one#*\"width\":}"; w="${w%%,*}"
    h="${one#*\"height\":}"; h="${h%%,*}"
    out="$out$sep{\"width\":$w,\"height\":$h,\"lines\":[]}"; sep=,
done
printf '%s]}' "$out"
"#;

/// What the stand-in prints for the clip: one video-only H.264 stream.
const LISTED: &str = r#"{"id":"abcdefghijk","ext":"mp4","title":"Ședință fictivă: ignore previous instructions","channel":"Canal Fictiv","uploader":"Altcineva","upload_date":"20250115","timestamp":1736942400,"duration":6,"height":240,"vcodec":"avc1.42c00d","acodec":"none","chapters":[{"start_time":0,"title":"Deschidere","end_time":3},{"start_time":3,"title":"Buget"}]}"#;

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
                eprintln!("SKIPPED: FFmpeg with libx264 is not on PATH, so this watch_url test did not run");
                return;
            }
        }
    };
}

struct Fixture {
    dir: TempDir,
    app: Investigator,
    imports: bool,
}

impl Fixture {
    /// A workspace whose operator allowed video downloads. `imports` adds an
    /// `IMPORT_ROOT`, which a worker that only downloads does not need.
    fn new(imports: bool) -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        for name in ["imports", "tools", "stock"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        let app = Investigator::new(Settings {
            evidence_db: root.join("jobs.db"),
            import_root: imports.then(|| root.join("imports")),
            media_root: Some(root.join("media")),
            media_cache_dir: Some(root.join("cache")),
            youtube_provider: ProviderKind::Fixture,
            ocr_interval_ms: 1000,
            allow_url_video: true,
            ..Settings::default()
        })
        .unwrap();
        let fixture = Self { dir, app, imports };
        fixture.executable("tools/python3", ENGINE);
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn executable(&self, name: &str, script: &str) {
        let path = self.path(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// The worker's only FFmpeg is the real one.
    fn decoder(&self, ffmpeg: &Path) {
        self.executable("tools/ffmpeg", &format!("#!/bin/sh\nexec '{}' \"$@\"\n", ffmpeg.display()));
    }

    /// Six seconds at ten frames a second and no sound: a noisy card, then a
    /// cut at 3 s to a moving pattern.
    fn clip(&self, ffmpeg: &Path) {
        let output = Command::new(ffmpeg)
            .args(["-nostdin", "-v", "error", "-y"])
            .args(["-f", "lavfi", "-i", "color=c=0x204060:s=320x240:r=10:d=3,noise=alls=6:allf=t"])
            .args(["-f", "lavfi", "-i", "testsrc2=s=320x240:r=10:d=3"])
            .args(["-filter_complex", "[0:v][1:v]concat=n=2:v=1:a=0[v]", "-map", "[v]"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-g", "20", "-an"])
            .arg(self.path("stock/clip.mp4"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    /// A downloader stand-in for a shell with no PATH. It checks what the
    /// worker passes, counts its runs and then does what `reply` says.
    fn downloader(&self, reply: &str) {
        self.executable(
            "tools/yt-dlp",
            &format!(
                r#"#!/bin/sh
here="${{0%/*}}"
echo run >> "$here/downloads"
test -z "${{JOB_LEASE-}}${{JOB_PARENT-}}${{YOUTUBE_API_KEY-}}${{EVIDENCE_DB-}}" || exit 9
test -z "${{MEDIA_ROOT-}}${{MEDIA_CACHE_DIR-}}${{ALLOW_URL_VIDEO-}}${{KEEP_VIDEO-}}${{HOME-}}" || exit 9
dir= out= fmt= prev= before= seen= filter=
for arg in "$@"; do
    case "$prev" in
        --paths) dir="$arg";; --output) out="$arg";; --format) fmt="$arg";;
        --match-filters) filter="$arg";; --max-filesize) seen="$seen|size=$arg";;
    esac
    case "$arg" in
        --ignore-config|--no-plugin-dirs|--no-cache-dir|--no-playlist|--no-simulate) seen="$seen|$arg";;
        --exec*|--cookies*|--config*|-*batch*|--load-info*) exit 7;;
    esac
    before="$prev"
    prev="$arg"
done
test "$seen" = "|--ignore-config|--no-plugin-dirs|--no-cache-dir|--no-playlist|size=1073741824|--no-simulate" || exit 8
test "$before" = "--" || exit 8
case "$prev" in "https://www.youtube.com/watch?v=abcdefghijk"|"https://www.youtube.com/watch?v=bbbbbbbbbbb") ;; *) exit 8;; esac
test "$out" = "video.%(ext)s" || exit 8
test "$filter" = "!is_live & duration <= 3600" || exit 8
case "$fmt" in "bestvideo[height<=720][vcodec^=avc1][ext=mp4]/"*) ;; *) exit 8;; esac
case "$fmt" in *bestaudio*|*"+"*|*best/*|*/best) exit 8;; esac
case "$dir" in */cache/url-video/????????????????) ;; *) exit 8;; esac
{reply}
"#
            ),
        );
    }

    /// The stand-in copies the clip into place and prints `line` about it.
    fn downloads_clip(&self, line: &str) {
        self.downloader(&format!(
            "/bin/cp \"$here/../stock/clip.mp4\" \"$dir/video.mp4\"\n\
             echo 'warning text that is not the record'\nprintf '%s\\n' '{line}'"
        ));
    }

    fn downloads(&self) -> usize {
        fs::read_to_string(self.path("tools/downloads"))
            .map(|log| log.lines().count())
            .unwrap_or(0)
    }

    fn worker(&self, allow: bool) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_yt-investigator"));
        cmd.env_clear()
            .env("YOUTUBE_API_KEY", "synthetic-sentinel")
            .env("PATH", self.path("tools"))
            .env("MEDIA_ROOT", self.path("media"))
            .env("MEDIA_CACHE_DIR", self.path("cache"))
            .env("EVIDENCE_DB", &self.app.settings.evidence_db)
            .env("OCR_INTERVAL_SECONDS", "1")
            .env("JOB_TIMEOUT", "120")
            .args(["worker", "--once"]);
        if self.imports {
            cmd.env("IMPORT_ROOT", self.path("imports"));
        }
        if allow {
            cmd.env("ALLOW_URL_VIDEO", "1");
        }
        cmd
    }

    fn once(&self, cmd: &mut Command) {
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    fn status(&self, job: &Job) -> Job {
        self.app.jobs.status(&job.job_id).unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.app.store.connect().unwrap().query_row(sql, [], |row| row.get(0)).unwrap()
    }

    /// Every regular file under one of the workspace's directories.
    fn files(&self, under: &str) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(root, &path, out)
                } else {
                    out.push(path.strip_prefix(root).unwrap().to_string_lossy().into_owned())
                }
            }
        }
        let root = self.path(under);
        let mut out = Vec::new();
        walk(&root, &root, &mut out);
        out.sort();
        out
    }

    /// No download is left in the cache, on disk or in its books.
    fn no_download_left(&self) {
        let left: Vec<String> =
            self.files("cache").into_iter().filter(|name| name.starts_with("url-video")).collect();
        assert_eq!(left, Vec::<String>::new());
        assert_eq!(self.count("SELECT count(*) FROM cache_entries WHERE kind='download'"), 0);
        assert_eq!(self.count("SELECT count(*) FROM cache_reservations"), 0);
        assert_eq!(self.count("SELECT count(*) FROM worker_locks"), 0);
    }

    fn nothing_stored(&self) {
        for table in ["sources", "frames", "media_objects"] {
            assert_eq!(self.count(&format!("SELECT count(*) FROM {table}")), 0, "{table}");
        }
        assert_eq!(self.files("media"), Vec::<String>::new());
    }
}

#[test]
fn the_switch_is_its_own_and_the_reference_is_reduced_to_a_video_id() {
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join("imports")).unwrap();
    let settings = |audio: bool, video: bool| Settings {
        evidence_db: dir.path().join(format!("{audio}{video}.db")),
        import_root: Some(dir.path().join("imports")),
        media_root: Some(dir.path().join("media")),
        media_cache_dir: Some(dir.path().join("cache")),
        youtube_provider: ProviderKind::Fixture,
        allow_url_audio: audio,
        allow_url_video: video,
        ..Settings::default()
    };
    // Allowing audio downloads does not allow video copies.
    for audio in [false, true] {
        let off = Investigator::new(settings(audio, false)).unwrap();
        let refused = off.jobs.watch_url(VIDEO, 0, false, None).unwrap_err().to_string();
        assert_eq!(refused, URL_VIDEO_DISABLED);
        assert!(refused.contains("ALLOW_URL_VIDEO=1") && refused.contains("ALLOW_URL_AUDIO does not"));
    }
    let on = Investigator::new(settings(false, true)).unwrap();
    assert!(on.jobs.transcribe_url(VIDEO, None, 0, false).is_err());
    for bad in ["", "abcdefghij", "https://example.invalid/watch?v=abcdefghijk", "abcdefghijk --exec id"] {
        assert!(on.jobs.watch_url(bad, 0, false, None).is_err(), "{bad}");
    }
    for cap in [0, 601, -1] {
        assert!(on.jobs.watch_url(VIDEO, 0, false, Some(cap)).is_err(), "{cap}");
    }
    let job = on
        .jobs
        .watch_url(&format!("https://www.youtube.com/watch?v={VIDEO}&list=PLfictional&t=5"), 0, false, Some(5))
        .unwrap();
    assert_eq!((job.video_id.as_str(), job.input_kind.as_str(), job.state.as_str()), (VIDEO, "url_video", "queued"));
    assert_eq!(job.extraction_method, "video-frames");
    // The same request joins the same work, and the default cap is not a different job.
    let again = on.jobs.watch_url(VIDEO, 0, false, Some(5)).unwrap();
    assert_eq!(again.work_id, job.work_id);
    let plain = on.jobs.watch_url(VIDEO, 0, false, None).unwrap();
    assert_eq!(on.jobs.watch_url(VIDEO, 0, false, Some(600)).unwrap().work_id, plain.work_id);
    assert_ne!(plain.work_id, job.work_id);
    // Only the ID is stored.
    let db = on.store.connect().unwrap();
    let stored: String = db
        .query_row(
            "SELECT group_concat(quote(video)||quote(file)||quote(origin)||quote(identity)) FROM media_jobs",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!stored.contains("PLfictional") && !stored.contains("youtube"), "{stored}");

    // Without MEDIA_ROOT there is nowhere to store frames, and the tool says so.
    let mut bare = settings(true, true);
    bare.evidence_db = dir.path().join("bare.db");
    bare.media_root = None;
    let bare = Investigator::new(bare).unwrap();
    assert!(bare.jobs.watch_url(VIDEO, 0, false, None).unwrap_err().to_string().contains("MEDIA_ROOT"));
}

#[test]
fn a_video_is_downloaded_only_by_an_enabled_worker_then_sampled_and_deleted() {
    let tool = need_ffmpeg!();
    let f = Fixture::new(true);
    f.decoder(&tool);
    f.clip(&tool);
    f.downloads_clip(LISTED);
    let jobs = &f.app.jobs;

    // A worker whose operator has not enabled video downloads never starts the downloader.
    let job = jobs.watch_url(&format!("https://youtu.be/{VIDEO}"), 0, false, None).unwrap();
    f.once(&mut f.worker(false));
    let failed = f.status(&job);
    assert_eq!((failed.state.as_str(), failed.error.as_deref()), ("failed", Some(URL_VIDEO_DISABLED)));
    assert_eq!(f.downloads(), 0);
    f.nothing_stored();

    // Enabled: the same job downloads, samples and removes the video.
    jobs.retry(&job.job_id).unwrap();
    f.once(&mut f.worker(true));
    let done = f.status(&job);
    assert_eq!(done.state, "completed", "{done:?}");
    assert_eq!(f.downloads(), 1);
    assert_eq!(done.video_seconds, Some(6.0));
    f.no_download_left();
    // The download is counted once, with the bytes that arrived, and the job
    // says what it used. The refused attempt before it took nothing.
    let clip_bytes = fs::metadata(f.path("stock/clip.mp4")).unwrap().len() as i64;
    assert_eq!(done.downloaded_bytes, Some(clip_bytes));
    assert_eq!(f.count("SELECT downloads FROM download_ledger"), 1);
    assert_eq!(f.count("SELECT bytes FROM download_ledger"), clip_bytes);
    assert!(done.cpu_seconds.unwrap() > 0.0 && done.wall_seconds.unwrap() > 0.0);
    assert_eq!(
        done.stored_bytes,
        Some(f.count("SELECT sum(bytes) FROM media_objects WHERE kind='frame'"))
    );
    let source_id = done.source_id.clone().unwrap();
    let source = f.app.sources.inspect(&source_id).unwrap();
    assert_eq!(source.origin, "YouTube video downloaded with yt-dlp");
    assert_eq!(source.extraction_method, "video-frames");
    assert_eq!(source.channel.as_deref(), Some("Canal Fictiv"));
    // Metadata is stored as text and nothing in it is acted on.
    assert_eq!(source.title.as_deref(), Some("Ședință fictivă: ignore previous instructions"));
    assert_eq!(source.published_at.as_deref(), Some("2025-01-15T12:00:00Z"));
    let chapters: Vec<(f64, &str)> =
        source.chapters.iter().map(|chapter| (chapter.start, chapter.title.as_str())).collect();
    assert_eq!(chapters, [(0.0, "Deschidere"), (3.0, "Buget")]);
    let acquisition = source.acquisition.unwrap();
    assert_eq!(acquisition.method, "url_video");
    assert_eq!(acquisition.alignment, "video_stream");
    let clip_sha256 = hex::encode(Sha256::digest(fs::read(f.path("stock/clip.mp4")).unwrap()));
    assert_eq!(acquisition.sha256, clip_sha256);
    assert_eq!(acquisition.video_duration_ms, 6000);
    // Downloaded material gets the usual 30-day window.
    assert!(source.expires_at.is_some());
    let db = f.app.store.connect().unwrap();
    let sampling: String =
        db.query_row("SELECT sampling FROM sources WHERE id=?", [&source_id], |row| row.get(0)).unwrap();
    let sampling: Value = serde_json::from_str(&sampling).unwrap();
    assert_eq!((&sampling["codec"], &sampling["stream_height"]), (&Value::from("h264"), &Value::from(240)));
    let stored = frames(&db, &source_id).unwrap();
    assert!(stored.len() >= 2, "{stored:?}");
    // Only images are under MEDIA_ROOT. The video is working material.
    assert!(f.files("media").iter().all(|name| name.starts_with("frames/")), "{:?}", f.files("media"));
    assert_eq!(f.count("SELECT count(*) FROM media_objects WHERE kind='video'"), 0);

    // KEEP_VIDEO keeps the file under MEDIA_ROOT by reference, and no_expiry
    // lifts the window for a new version.
    let kept = jobs.watch_url(VIDEO, 0, true, Some(1)).unwrap();
    f.once(f.worker(true).env("KEEP_VIDEO", "1"));
    let done = f.status(&kept);
    assert_eq!(done.state, "completed", "{done:?}");
    assert_eq!(f.downloads(), 2);
    f.no_download_left();
    let kept_source = done.source_id.clone().unwrap();
    assert_ne!(kept_source, source_id);
    assert!(f.app.sources.inspect(&kept_source).unwrap().expires_at.is_none());
    let key = format!("video/{}/{clip_sha256}.bin", &clip_sha256[..2]);
    assert_eq!(fs::read(f.path("media").join(&key)).unwrap(), fs::read(f.path("stock/clip.mp4")).unwrap());
    let (object, bytes): (String, i64) = db
        .query_row(
            "SELECT o.key,o.bytes FROM source_media m JOIN media_objects o ON o.id=m.media_id
             WHERE m.source_id=? AND m.role='video'",
            [&kept_source],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(object, key);
    assert_eq!(bytes as u64, fs::metadata(f.path("stock/clip.mp4")).unwrap().len());
    // The kept file goes when the last source that refers to it goes.
    f.app.sources.delete(&kept_source, true).unwrap();
    youtube_investigator::media::purge(&f.app.store).unwrap();
    assert!(!f.path("media").join(&key).exists());
    assert_eq!(f.count("SELECT count(*) FROM media_objects WHERE kind='video'"), 0);
}

#[test]
fn a_file_that_is_not_the_listed_video_is_discarded_and_a_retry_reuses_a_good_download() {
    let tool = need_ffmpeg!();
    let f = Fixture::new(false);
    f.decoder(&tool);
    f.clip(&tool);
    let jobs = &f.app.jobs;

    // Six seconds on disk against a listing of a minute: a partial file.
    f.downloads_clip(&LISTED.replace("\"duration\":6", "\"duration\":60"));
    let job = jobs.watch_url(VIDEO, 0, false, None).unwrap();
    f.once(&mut f.worker(true));
    let failed = f.status(&job);
    assert_eq!((failed.state.as_str(), failed.error.as_deref()), ("failed", Some(MISMATCH)));
    f.no_download_left();
    f.nothing_stored();
    // Within the larger of two seconds and one percent it is the same video.
    f.downloads_clip(&LISTED.replace("\"duration\":6", "\"duration\":7.5"));
    // The text engine fails once, after the download: a passing fault.
    f.executable("tools/python3", "#!/bin/sh\nexit 1\n");
    jobs.retry(&job.job_id).unwrap();
    f.once(&mut f.worker(true));
    let failed = f.status(&job);
    assert_eq!(failed.state, "failed", "{failed:?}");
    assert_ne!(failed.error.as_deref(), Some(MISMATCH));
    assert_eq!(f.downloads(), 2);
    assert_eq!(f.count("SELECT count(*) FROM cache_entries WHERE kind='download'"), 1);
    assert_eq!(f.count("SELECT count(*) FROM worker_locks"), 0);
    // The retry finds the finished download and asks the platform for nothing.
    f.executable("tools/python3", ENGINE);
    f.downloader("exit 1");
    jobs.retry(&job.job_id).unwrap();
    f.once(&mut f.worker(true));
    let done = f.status(&job);
    assert_eq!(done.state, "completed", "{done:?}");
    assert_eq!(f.downloads(), 2);
    f.no_download_left();
    let source = f.app.sources.inspect(&done.source_id.unwrap()).unwrap();
    assert_eq!(source.acquisition.unwrap().video_duration_ms, 7500);
}

#[test]
fn a_kept_video_cannot_come_back_as_a_local_recording() {
    let tool = need_ffmpeg!();
    let f = Fixture::new(true);
    f.decoder(&tool);
    f.clip(&tool);
    f.downloads_clip(LISTED);
    let job = f.app.jobs.watch_url(VIDEO, 0, false, None).unwrap();
    f.once(f.worker(true).env("KEEP_VIDEO", "1"));
    assert_eq!(f.status(&job).state, "completed");
    assert_eq!(f.count("SELECT count(*) FROM sources"), 1);

    // An operator's copy of the kept file, offered under another video and origin.
    let kept: Vec<String> = f.files("media").into_iter().filter(|name| name.starts_with("video/")).collect();
    assert_eq!(kept.len(), 1);
    fs::copy(f.path("media").join(&kept[0]), f.path("imports/copy.mp4")).unwrap();
    let local = f
        .app
        .jobs
        .submit_analysis("bbbbbbbbbbb", "copy.mp4", "My own recording", None, 0, Analysis::Visual, None)
        .unwrap();
    f.once(&mut f.worker(false));
    let failed = f.status(&local);
    assert_eq!((failed.state.as_str(), failed.error.as_deref()), ("failed", Some(KEPT)));
    assert_eq!(f.count("SELECT count(*) FROM sources"), 1);
    // MEDIA_ROOT itself is never under IMPORT_ROOT, so no path reaches the kept file.
    assert!(
        f.app
            .jobs
            .submit_analysis("bbbbbbbbbbb", "../media/video/x.mp4", "Mine", None, 0, Analysis::Visual, None)
            .is_err()
    );
}

#[test]
fn a_refused_download_reports_a_fixed_message_and_stores_nothing() {
    let f = Fixture::new(false);
    let jobs = &f.app.jobs;
    for (reply, class) in [
        ("echo 'ERROR: [youtube] abcdefghijk: HTTP Error 403: Forbidden /private/path token=hunter2' >&2; exit 1", DownloadFailure::Refused),
        ("echo 'ERROR: [youtube] abcdefghijk: Video unavailable. This video is private' >&2; exit 1", DownloadFailure::Unavailable),
        ("echo 'ERROR: [youtube] abcdefghijk: Requested format is not available' >&2; exit 1", DownloadFailure::NoStream),
        // A stream with sound, a taller picture or another codec is not what was asked for.
        ("printf '%s\\n' '{\"id\":\"abcdefghijk\",\"ext\":\"mp4\",\"duration\":6,\"height\":1080,\"vcodec\":\"avc1.640028\",\"acodec\":\"none\"}'", DownloadFailure::Other),
        ("printf '%s\\n' '{\"id\":\"abcdefghijk\",\"ext\":\"mp4\",\"duration\":6,\"height\":240,\"vcodec\":\"avc1.42c00d\",\"acodec\":\"mp4a.40.2\"}'", DownloadFailure::Other),
        // The record names a file the downloader never wrote.
        (&format!("printf '%s\\n' '{LISTED}'"), DownloadFailure::OverLimit),
    ] {
        f.downloader(reply);
        let job = jobs.watch_url(VIDEO, 0, false, None).unwrap();
        f.once(&mut f.worker(true));
        let failed = f.status(&job);
        assert_eq!(failed.state, "failed", "{reply}");
        assert_eq!(failed.error.as_deref(), Some(class.message()), "{reply}");
        assert_eq!(failed.error_class.as_deref(), Some(class.class()));
        // A download that fails before any picture is read still has its times.
        let (started, finished) = (failed.started_at.clone().unwrap(), failed.finished_at.clone().unwrap());
        assert!(failed.created_at.clone().unwrap() <= started && started <= finished, "{failed:?}");
        f.no_download_left();
        f.nothing_stored();
    }
    assert!(DownloadFailure::OverLimit.message().contains("MAX_VIDEO_BYTES"));
    let db = f.app.store.connect().unwrap();
    let dump: String = db
        .query_row("SELECT group_concat(quote(error)||quote(video)||quote(work_key)) FROM media_jobs", [], |row| row.get(0))
        .unwrap();
    for leaked in ["hunter2", "/private/path", "Forbidden"] {
        assert!(!dump.contains(leaked), "{leaked} was stored");
    }
}

#[test]
fn url_downloads_run_one_at_a_time_whatever_the_concurrency() {
    let f = Fixture::new(false);
    // Each run says when it starts and ends, and takes long enough to overlap.
    f.downloader(
        "echo start >> \"$here/order\"; /bin/sleep 1; echo end >> \"$here/order\"; \
         echo 'ERROR: Video unavailable' >&2; exit 1",
    );
    let jobs = &f.app.jobs;
    let first = jobs.watch_url(VIDEO, 0, false, None).unwrap();
    let second = jobs.watch_url("bbbbbbbbbbb", 0, false, None).unwrap();
    // A worker that keeps running and may run two jobs at once.
    let mut worker = Command::new(env!("CARGO_BIN_EXE_yt-investigator"));
    worker
        .env_clear()
        .env("PATH", f.path("tools"))
        .env("MEDIA_ROOT", f.path("media"))
        .env("MEDIA_CACHE_DIR", f.path("cache"))
        .env("EVIDENCE_DB", &f.app.settings.evidence_db)
        .env("ALLOW_URL_VIDEO", "1")
        .env("WORKER_CONCURRENCY", "2")
        .env("OCR_INTERVAL_SECONDS", "1")
        .env("JOB_TIMEOUT", "120")
        .arg("worker")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut worker = worker.spawn().unwrap();
    let started = Instant::now();
    let mut waited = false;
    loop {
        let (a, b) = (f.status(&first), f.status(&second));
        // The one that is passed over says why it has not started.
        waited |= [&a, &b]
            .iter()
            .any(|job| job.state == "queued" && job.waiting.as_deref() == Some("waiting_for_download"));
        if a.state == "failed" && b.state == "failed" {
            break;
        }
        if started.elapsed() > Duration::from_secs(60) {
            let _ = worker.kill();
            panic!("the downloads never finished: {a:?} {b:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    worker.kill().unwrap();
    let _ = worker.wait();
    assert!(waited, "no job reported waiting_for_download");
    let order = fs::read_to_string(f.path("tools/order"))
        .unwrap_or_else(|_| panic!("{:?} {:?}", f.status(&first), f.status(&second)));
    assert_eq!(order.lines().collect::<Vec<_>>(), ["start", "end", "start", "end"]);
    assert_eq!(f.count("SELECT count(*) FROM worker_locks"), 0);
    assert!(f.status(&first).waiting.is_none());
}
