//! The operator's caps on URL downloads and stored media, and what is reported
//! about them. No test reaches a network: the downloader is a shell script.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;
use youtube_investigator::config::{ProviderKind, Settings};
use youtube_investigator::ingestion::Investigator;
use youtube_investigator::jobs::ledger::{
    DAILY_BYTES_REACHED, DAILY_DOWNLOADS_REACHED, DOWNLOADS_OFF, MEDIA_ROOT_FULL,
};
use youtube_investigator::jobs::{Analysis, Job};
use youtube_investigator::mcp::call_tool;
use youtube_investigator::media::{Kind, MediaKey, register};

const VIDEO: &str = "abcdefghijk";
const GIB: u64 = 1 << 30;

struct Fixture {
    dir: TempDir,
    app: Investigator,
}

impl Fixture {
    /// A workspace whose operator allowed both kinds of URL download.
    fn new(downloads: u64, bytes: u64) -> Self {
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
            allow_url_audio: true,
            allow_url_video: true,
            url_media_daily_downloads: downloads,
            url_media_daily_bytes: bytes,
            ..Settings::default()
        })
        .unwrap();
        Self { dir, app }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn count(&self, sql: &str) -> i64 {
        self.app.store.connect().unwrap().query_row(sql, [], |row| row.get(0)).unwrap()
    }

    /// Today's counters as stored: downloads and bytes.
    fn ledger(&self) -> (i64, i64) {
        self.app
            .store
            .connect()
            .unwrap()
            .query_row(
                "SELECT coalesce(sum(downloads),0),coalesce(sum(bytes),0) FROM download_ledger",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    fn status(&self, job: &Job) -> Job {
        self.app.jobs.status(&job.job_id).unwrap()
    }

    fn tool(&self, name: &str, args: Value) -> Value {
        call_tool(&self.app, None, name, args.as_object().unwrap())
    }

    fn metrics(&self) -> Value {
        self.tool("diagnostics", json!({"request": {}}))["structuredContent"]["metrics"].clone()
    }

    /// Count `bytes` under `MEDIA_ROOT` without writing a file: usage is read
    /// from the reference rows.
    fn stored(&self, bytes: u64) {
        let db = self.app.store.connect().unwrap();
        let key = MediaKey::content(Kind::Frame, &"ab".repeat(32)).unwrap();
        register(&db, &key, Kind::Frame, bytes, "2026-01-01T00:00:00.000000Z").unwrap();
    }
}

#[test]
fn a_day_of_downloads_is_capped_for_audio_and_video_together() {
    let f = Fixture::new(3, GIB);
    let jobs = &f.app.jobs;
    let audio = jobs.transcribe_url(VIDEO, Some("ro"), 0, false).unwrap();
    let left = audio.downloads_today.clone().unwrap();
    assert_eq!((left.downloads_left, left.bytes_left), (2, GIB));
    assert!(left.resets_at > audio.created as i64 && left.day.len() == 10);
    // A local job reports no allowance, and takes none.
    fs::write(f.path("imports/talk.wav"), b"RIFF").unwrap();
    let local = jobs.submit("ccccccccccc", "talk.wav", "Synthetic", None, 0).unwrap();
    assert!(local.downloads_today.is_none() && local.estimate.is_none());
    assert_eq!(f.ledger().0, 1);

    let video = jobs.watch_url(VIDEO, 0, false, None).unwrap();
    assert_eq!(video.downloads_today.clone().unwrap().downloads_left, 1);
    // Joining work that is already queued is the same download.
    let joined = jobs.watch_url(VIDEO, 5, false, None).unwrap();
    assert_eq!(joined.work_id, video.work_id);
    assert_eq!(joined.downloads_today.unwrap().downloads_left, 1);
    assert_eq!(jobs.watch_url("bbbbbbbbbbb", 0, false, None).unwrap().downloads_today.unwrap().downloads_left, 0);

    // The cap is reached. A refused call queues and reserves nothing.
    let queued = f.count("SELECT count(*) FROM media_jobs");
    for refused in [
        jobs.watch_url("ddddddddddd", 0, false, None).unwrap_err(),
        jobs.transcribe_url("ddddddddddd", None, 0, false).unwrap_err(),
    ] {
        assert_eq!(refused.to_string(), DAILY_DOWNLOADS_REACHED);
    }
    let reply = f.tool("watch_url", json!({"url": "ddddddddddd"}));
    assert_eq!((&reply["isError"], &reply["content"][0]["text"]), (&json!(true), &json!(DAILY_DOWNLOADS_REACHED)));
    assert_eq!(f.count("SELECT count(*) FROM media_jobs"), queued);
    assert_eq!(f.ledger(), (3, 0));
    assert!(DAILY_DOWNLOADS_REACHED.contains("URL_MEDIA_DAILY_DOWNLOADS"));
    assert!(DAILY_DOWNLOADS_REACHED.contains("never a reason to obtain the media another way"));
    // Joining queued work still needs no download.
    assert!(jobs.watch_url(VIDEO, 0, false, None).is_ok());

    let metrics = f.metrics();
    assert_eq!((&metrics["url_downloads_today"], &metrics["url_downloads_daily_limit"]), (&json!(3), &json!(3)));
    assert_eq!(metrics["url_download_bytes_daily_limit"], json!(GIB));
    assert_eq!((&metrics["media_root_bytes"], &metrics["media_root_max_bytes"]), (&json!(0), &json!(10 * GIB)));

    // A job cancelled before its download began gives its count back, once.
    assert_eq!(jobs.cancel(&audio.job_id).unwrap().state, "cancelled");
    assert_eq!(f.ledger().0, 2);
    assert_eq!(jobs.cancel(&audio.job_id).unwrap().state, "cancelled");
    assert_eq!(f.ledger().0, 2);
    // One of two subscribers leaving cancels nothing.
    jobs.cancel(&joined.job_id).unwrap();
    assert_eq!(f.ledger().0, 2);
    assert_eq!(jobs.transcribe_url("ddddddddddd", None, 0, false).unwrap().downloads_today.unwrap().downloads_left, 0);
}

#[test]
fn used_up_volume_and_a_cap_of_zero_refuse_at_submission() {
    let f = Fixture::new(5, 1000);
    let jobs = &f.app.jobs;
    let first = jobs.watch_url(VIDEO, 0, false, None).unwrap();
    assert_eq!(first.downloads_today.unwrap().bytes_left, 1000);
    f.app.store.connect().unwrap().execute("UPDATE download_ledger SET bytes=1000", []).unwrap();
    for refused in [
        jobs.watch_url("bbbbbbbbbbb", 0, false, None).unwrap_err(),
        jobs.transcribe_url("bbbbbbbbbbb", None, 0, false).unwrap_err(),
    ] {
        assert_eq!(refused.to_string(), DAILY_BYTES_REACHED);
    }
    assert_eq!(f.ledger(), (1, 1000));
    assert_eq!(f.metrics()["url_download_bytes_today"], json!(1000));
    assert!(DAILY_BYTES_REACHED.contains("URL_MEDIA_DAILY_BYTES"));

    // Zero turns URL downloads off while both switches stay on.
    for (downloads, bytes) in [(0, GIB), (5, 0)] {
        let off = Fixture::new(downloads, bytes);
        assert!(off.app.settings.allow_url_audio && off.app.settings.allow_url_video);
        for refused in [
            off.app.jobs.watch_url(VIDEO, 0, false, None).unwrap_err(),
            off.app.jobs.transcribe_url(VIDEO, None, 0, false).unwrap_err(),
        ] {
            assert_eq!(refused.to_string(), DOWNLOADS_OFF);
        }
        assert_eq!(off.count("SELECT count(*) FROM media_jobs"), 0);
        assert_eq!(off.ledger(), (0, 0));
    }
}

#[test]
fn the_settings_accept_only_their_ranges() {
    let dir = TempDir::new().unwrap();
    let run = |name: &str, value: &str| {
        Command::new(env!("CARGO_BIN_EXE_yt-investigator"))
            .env_clear()
            .env("EVIDENCE_DB", dir.path().join("range.db"))
            .env("YOUTUBE_PROVIDER", "fixture")
            .env(name, value)
            .args(["diagnostics", "{}"])
            .output()
            .unwrap()
    };
    for (name, bad) in [
        ("URL_MEDIA_DAILY_DOWNLOADS", "1001"),
        ("URL_MEDIA_DAILY_DOWNLOADS", "-1"),
        ("URL_MEDIA_DAILY_BYTES", "1099511627777"),
        ("URL_MEDIA_DAILY_BYTES", "many"),
        ("MEDIA_ROOT_MAX_BYTES", "1073741823"),
        ("MEDIA_ROOT_MAX_BYTES", "0"),
        ("MEDIA_ROOT_MAX_BYTES", "1099511627777"),
    ] {
        let refused = run(name, bad);
        assert!(!refused.status.success(), "{name}={bad}");
        assert!(String::from_utf8_lossy(&refused.stderr).contains(name), "{name}={bad}");
    }
    for (name, good, metric) in [
        ("URL_MEDIA_DAILY_DOWNLOADS", "0", "url_downloads_daily_limit"),
        ("URL_MEDIA_DAILY_DOWNLOADS", "1000", "url_downloads_daily_limit"),
        ("URL_MEDIA_DAILY_BYTES", "0", "url_download_bytes_daily_limit"),
        ("URL_MEDIA_DAILY_BYTES", "1099511627776", "url_download_bytes_daily_limit"),
        ("MEDIA_ROOT_MAX_BYTES", "1073741824", "media_root_max_bytes"),
        ("MEDIA_ROOT_MAX_BYTES", "1099511627776", "media_root_max_bytes"),
    ] {
        let accepted = run(name, good);
        assert!(accepted.status.success(), "{name}={good}: {}", String::from_utf8_lossy(&accepted.stderr));
        let shown: Value = serde_json::from_slice(&accepted.stdout).unwrap();
        assert_eq!(shown["metrics"][metric], json!(good.parse::<u64>().unwrap()), "{name}");
    }
    let defaults = Settings::default();
    assert_eq!(
        (defaults.url_media_daily_downloads, defaults.url_media_daily_bytes, defaults.media_root_max_bytes),
        (20, 5 * GIB, 10 * GIB)
    );
}

#[test]
fn two_processes_cannot_both_take_the_last_download_of_the_day() {
    let f = Fixture::new(1, GIB);
    let ids = ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc", "ddddddddddd", "eeeeeeeeeee", "fffffffffff"];
    let running: Vec<_> = ids
        .iter()
        .map(|id| {
            Command::new(env!("CARGO_BIN_EXE_yt-investigator"))
                .env_clear()
                .env("EVIDENCE_DB", &f.app.settings.evidence_db)
                .env("MEDIA_ROOT", f.path("media"))
                .env("MEDIA_CACHE_DIR", f.path("cache"))
                .env("YOUTUBE_PROVIDER", "fixture")
                .env("ALLOW_URL_VIDEO", "1")
                .env("URL_MEDIA_DAILY_DOWNLOADS", "1")
                .args(["watch-url", id])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut accepted = 0;
    for process in running {
        let output = process.wait_with_output().unwrap();
        if output.status.success() {
            accepted += 1;
            let job: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(job["downloads_today"]["downloads_left"], json!(0));
        } else {
            let said = String::from_utf8_lossy(&output.stderr);
            assert!(said.contains("URL_MEDIA_DAILY_DOWNLOADS"), "{said}");
        }
    }
    assert_eq!(accepted, 1);
    assert_eq!(f.ledger().0, 1);
    assert_eq!(f.count("SELECT count(*) FROM media_jobs"), 1);
}

#[test]
fn stored_media_at_its_cap_refuses_new_visual_jobs_and_deletes_nothing() {
    let f = Fixture::new(5, GIB);
    let jobs = &f.app.jobs;
    fs::write(f.path("imports/talk.mp4"), b"synthetic").unwrap();
    let visual = |video: &str| jobs.submit_analysis(video, "talk.mp4", "Synthetic", None, 0, Analysis::Visual, None);
    // Under the cap by one byte a job is still accepted.
    f.stored(10 * GIB - 1);
    let accepted = visual(VIDEO).unwrap();
    assert_eq!(f.metrics()["media_root_bytes"], json!(10 * GIB - 1));
    f.app.store.connect().unwrap().execute("UPDATE media_objects SET bytes=bytes+1", []).unwrap();
    for refused in [
        visual("bbbbbbbbbbb").unwrap_err(),
        jobs.watch_url("bbbbbbbbbbb", 0, false, None).unwrap_err(),
        jobs.submit_analysis("bbbbbbbbbbb", "talk.mp4", "Synthetic", None, 0, Analysis::Both, None).unwrap_err(),
    ] {
        assert_eq!(refused.to_string(), MEDIA_ROOT_FULL);
    }
    assert!(MEDIA_ROOT_FULL.contains("MEDIA_ROOT_MAX_BYTES") && MEDIA_ROOT_FULL.contains("Nothing stored is deleted"));
    // The refused video job took no download, and speech is not affected.
    assert_eq!(f.ledger(), (0, 0));
    assert_eq!(f.count("SELECT count(*) FROM media_jobs"), 1);
    assert_eq!(f.count("SELECT count(*) FROM media_objects"), 1);
    assert!(jobs.submit("bbbbbbbbbbb", "talk.mp4", "Synthetic", None, 0).is_ok());
    // A failed visual job cannot be queued again while the cap is reached.
    let db = f.app.store.connect().unwrap();
    db.execute("UPDATE media_jobs SET state='failed',error='x' WHERE id=?", [&accepted.work_id]).unwrap();
    assert_eq!(jobs.retry(&accepted.job_id).unwrap_err().to_string(), MEDIA_ROOT_FULL);
}

#[test]
fn a_submission_estimates_only_from_what_the_workspace_already_knows() {
    let f = Fixture::new(20, GIB);
    let jobs = &f.app.jobs;
    // Nothing is known about this video, and nothing is asked of the platform.
    let unknown = jobs.watch_url(VIDEO, 0, false, None).unwrap().estimate.unwrap();
    assert_eq!((unknown.frames, unknown.seconds), (None, None));
    assert_eq!(f.count("SELECT count(*) FROM provider_cache"), 0);
    // An earlier source of the video recorded its length: two minutes.
    let db = f.app.store.connect().unwrap();
    db.execute(
        "INSERT INTO sources(id,video,origin,added,extraction_method,acquisition) VALUES(?,?,?,?,?,?)",
        rusqlite::params![
            "c".repeat(64),
            VIDEO,
            "Synthetic",
            "2026-01-01T00:00:00.000000Z",
            "faster-whisper",
            r#"{"method":"url_audio","sha256":"00","alignment":"platform_audio_stream","video_duration_ms":120000}"#
        ],
    )
    .unwrap();
    // Sampling every two seconds, with no finished visual job to measure speed from.
    let sized = jobs.watch_url(VIDEO, 0, false, Some(10)).unwrap().estimate.unwrap();
    assert_eq!((sized.frames, sized.seconds), (Some(60), None));
    // Two finished visual jobs took 45 seconds for 90 seconds of video.
    for (id, wall, length) in [("1", 15.0, 60.0), ("2", 30.0, 30.0)] {
        db.execute(
            "INSERT INTO media_jobs(id,video,state,created,analysis,wall_seconds,audio_seconds,updated)
             VALUES(?,?,'completed',1,'visual',?,?,2)",
            rusqlite::params![id.repeat(32), VIDEO, wall, length],
        )
        .unwrap();
    }
    let timed = jobs.watch_url(VIDEO, 0, false, Some(20)).unwrap().estimate.unwrap();
    assert_eq!((timed.frames, timed.seconds), (Some(60), Some(60.0)));
    // A local visual job gets the same estimate, and a speech job none.
    fs::write(f.path("imports/talk.mp4"), b"synthetic").unwrap();
    let both = jobs.submit_analysis(VIDEO, "talk.mp4", "Synthetic", None, 0, Analysis::Both, None).unwrap();
    assert!(both.estimate.is_none());
    assert_eq!(both.visual_job.unwrap().estimate.unwrap().seconds, Some(60.0));
    // A video nothing is stored about stays unknown, whatever the speed.
    let other = jobs.watch_url("bbbbbbbbbbb", 0, false, None).unwrap().estimate.unwrap();
    assert_eq!((other.frames, other.seconds), (None, None));
    // The estimate belongs to the submission. A status read does not repeat it.
    let read = f.tool("job_status", json!({"job_id": both.job_id}));
    assert!(read["structuredContent"].get("estimate").is_none());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod worker {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use youtube_investigator::jobs::URL_VIDEO_DISABLED;
    use youtube_investigator::jobs::download_errors::DownloadFailure;

    impl Fixture {
        /// A downloader stand-in for a shell with no PATH. It notes the size
        /// limit it was given and then does what `reply` says.
        fn downloader(&self, reply: &str) {
            let path = self.path("tools/yt-dlp");
            fs::write(
                &path,
                format!(
                    "#!/bin/sh\nhere=\"${{0%/*}}\"\ndir= prev=\nfor arg in \"$@\"; do\n\
                     case \"$prev\" in --paths) dir=\"$arg\";; --max-filesize) echo \"$arg\" >> \"$here/sizes\";; esac\n\
                     prev=\"$arg\"\ndone\n{reply}\n"
                ),
            )
            .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }

        fn sizes(&self) -> Vec<String> {
            fs::read_to_string(self.path("tools/sizes"))
                .map(|log| log.lines().map(str::to_owned).collect())
                .unwrap_or_default()
        }

        fn work(&self, allow: bool) {
            let s = &self.app.settings;
            let mut worker = Command::new(env!("CARGO_BIN_EXE_yt-investigator"));
            worker
                .env_clear()
                .env("PATH", self.path("tools"))
                .env("EVIDENCE_DB", &s.evidence_db)
                .env("IMPORT_ROOT", self.path("imports"))
                .env("MEDIA_ROOT", self.path("media"))
                .env("MEDIA_CACHE_DIR", self.path("cache"))
                .env("YOUTUBE_PROVIDER", "fixture")
                .env("URL_MEDIA_DAILY_DOWNLOADS", s.url_media_daily_downloads.to_string())
                .env("URL_MEDIA_DAILY_BYTES", s.url_media_daily_bytes.to_string())
                .env("JOB_TIMEOUT", "60")
                .args(["worker", "--once"]);
            if allow {
                worker.env("ALLOW_URL_VIDEO", "1");
            }
            let output = worker.output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        }
    }

    #[test]
    fn a_stream_larger_than_what_is_left_of_the_day_is_refused_and_its_count_released() {
        let f = Fixture::new(5, 5_000_000);
        // The downloader lists six megabytes and, given the limit, fetches nothing.
        f.downloader(r#"printf '%s\n' '{"selected":{"id":"abcdefghijk","filesize":6000000}}'"#);
        let job = f.app.jobs.watch_url(VIDEO, 0, false, None).unwrap();
        assert_eq!(f.ledger(), (1, 0));
        f.work(true);
        let failed = f.status(&job);
        assert_eq!((failed.state.as_str(), failed.error.as_deref()), ("failed", Some(DAILY_BYTES_REACHED)));
        assert_eq!(failed.error_class, None);
        // The limit it was given was what is left of the day, not the job's own.
        assert_eq!(f.sizes(), ["5000000"]);
        assert_eq!(f.ledger(), (0, 0));
        assert_eq!(failed.downloaded_bytes, Some(0));
        // The same stream against the job's own limit keeps the downloader's class.
        let roomy = Fixture::new(5, 8 * GIB);
        roomy.downloader(r#"printf '%s\n' '{"selected":{"id":"abcdefghijk","filesize":2000000000}}'"#);
        let job = roomy.app.jobs.watch_url(VIDEO, 0, false, None).unwrap();
        roomy.work(true);
        let failed = roomy.status(&job);
        assert_eq!(failed.error.as_deref(), Some(DownloadFailure::OverLimit.message()));
        assert_eq!(roomy.sizes(), ["1073741824"]);
        // The downloader ran, so this one counts.
        assert_eq!(roomy.ledger(), (1, 0));
    }

    #[test]
    fn a_download_that_fails_partway_still_counts_with_the_bytes_that_arrived() {
        let f = Fixture::new(5, GIB);
        f.downloader(
            "/bin/dd if=/dev/zero of=\"$dir/video.mp4.part\" bs=1000 count=3 2>/dev/null\n\
             echo 'ERROR: unable to download video data: HTTP Error 403: Forbidden' >&2\nexit 1",
        );
        let job = f.app.jobs.watch_url(VIDEO, 0, false, None).unwrap();
        f.work(true);
        let failed = f.status(&job);
        assert_eq!(failed.error.as_deref(), Some(DownloadFailure::Refused.message()));
        assert_eq!(failed.downloaded_bytes, Some(3000));
        assert_eq!(f.ledger(), (1, 3000));
        let metrics = f.metrics();
        assert_eq!((&metrics["url_downloads_today"], &metrics["url_download_bytes_today"]), (&json!(1), &json!(3000)));
        // A retry is a new download and is counted again.
        let again = f.app.jobs.retry(&job.job_id).unwrap();
        assert_eq!(again.state, "queued");
        assert_eq!(f.ledger(), (2, 3000));
        f.work(true);
        assert_eq!(f.ledger(), (2, 6000));
        assert_eq!(f.status(&job).downloaded_bytes, Some(3000));
        let left = f.app.jobs.watch_url("bbbbbbbbbbb", 0, false, None).unwrap().downloads_today.unwrap();
        assert_eq!((left.downloads_left, left.bytes_left), (2, GIB - 6000));
    }

    #[test]
    fn a_download_that_passes_what_is_left_of_the_day_is_stopped() {
        let f = Fixture::new(5, 4096);
        // No size is listed, so only the bytes on disk show how large it is.
        f.downloader(
            "/bin/dd if=/dev/zero of=\"$dir/video.mp4.part\" bs=1024 count=8 2>/dev/null\nexec /bin/sleep 30",
        );
        let job = f.app.jobs.watch_url(VIDEO, 0, false, None).unwrap();
        let started = std::time::Instant::now();
        f.work(true);
        assert!(started.elapsed() < std::time::Duration::from_secs(20), "the download was not stopped");
        let failed = f.status(&job);
        assert_eq!((failed.state.as_str(), failed.error.as_deref()), ("failed", Some(DAILY_BYTES_REACHED)));
        // Its traffic went through the connection, so it counts.
        assert_eq!(f.ledger(), (1, 8192));
        assert_eq!(failed.downloaded_bytes, Some(8192));
        assert_eq!(f.count("SELECT count(*) FROM cache_entries"), 0);
        // The day's volume is used up for every later call.
        assert_eq!(f.app.jobs.watch_url("bbbbbbbbbbb", 0, false, None).unwrap_err().to_string(), DAILY_BYTES_REACHED);
        assert_eq!(f.app.jobs.retry(&job.job_id).unwrap_err().to_string(), DAILY_BYTES_REACHED);
    }

    #[test]
    fn a_job_that_ends_before_its_download_begins_gives_its_count_back() {
        let f = Fixture::new(5, 1000);
        f.downloader("echo run >> \"$here/runs\"; exit 1");
        // A worker whose operator has not enabled video downloads refuses the job.
        let job = f.app.jobs.watch_url(VIDEO, 0, false, None).unwrap();
        assert_eq!(f.ledger(), (1, 0));
        f.work(false);
        assert_eq!(f.status(&job).error.as_deref(), Some(URL_VIDEO_DISABLED));
        assert_eq!(f.ledger(), (0, 0));
        // Volume that ran out while the job waited: the downloader never starts.
        f.app.jobs.retry(&job.job_id).unwrap();
        let db = f.app.store.connect().unwrap();
        db.execute("UPDATE download_ledger SET bytes=1000", []).unwrap();
        f.work(true);
        assert_eq!(f.status(&job).error.as_deref(), Some(DAILY_BYTES_REACHED));
        assert_eq!(f.ledger(), (0, 1000));
        assert!(!f.path("tools/runs").exists());
        assert!(f.sizes().is_empty());
    }
}
