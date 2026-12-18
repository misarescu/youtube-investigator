//! Exercise submission, the real supervisor and child, and a loopback object
//! server. Only the decoder and speech model are deterministic stand-ins.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use youtube_investigator::config::{ProviderKind, RemoteRoot, Secret, Settings};
use youtube_investigator::ingestion::Investigator;
use youtube_investigator::jobs::{Analysis, Job};
use youtube_investigator::media::Cache;

const VIDEO: &str = "abcdefghijk";
const GIB: u64 = 1 << 30;
const BODY: &[u8] = b"fictional";

#[derive(Clone, Copy)]
enum Reply {
    Complete,
    Resume,
    Restart,
    Changed,
    Stall,
}

struct Rig {
    root: TempDir,
    app: Investigator,
    requests: Arc<Mutex<Vec<String>>>,
    endpoint: String,
}

fn executable(path: &Path, script: &str) {
    fs::write(path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

impl Rig {
    fn new(reply: Reply, size: u64) -> Self {
        Self::backend(reply, size, false)
    }

    fn backend(reply: Reply, size: u64, webdav: bool) -> Self {
        let root = TempDir::new().unwrap();
        let dir = root.path();
        let model = dir.join("model");
        fs::create_dir(&model).unwrap();
        for name in ["model.bin", "tokenizer.json"] {
            fs::write(model.join(name), b"synthetic").unwrap();
        }
        executable(
            &dir.join("ffmpeg"),
            r#"
            test -z "${IMPORT_ROOT-}${IMPORT_ROOT_SECRET_ACCESS_KEY-}${IMPORT_ROOT_PASSWORD-}${IMPORT_ROOT_USERNAME-}${JOB_LEASE-}"
            test "$(/bin/cat)" = fictional
            /bin/dd if=/dev/zero bs=32000 count=1 2>/dev/null
        "#,
        );
        executable(
            &dir.join("python3"),
            r#"
            test -z "${IMPORT_ROOT-}${IMPORT_ROOT_SECRET_ACCESS_KEY-}${IMPORT_ROOT_PASSWORD-}${IMPORT_ROOT_USERNAME-}${JOB_LEASE-}"
            /bin/cat >/dev/null
            printf '%s' '{"language":"en","segments":[{"start":0,"end":1,"text":"Synthetic."}]}'
        "#,
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::downgrade(&requests);
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            let mut first_get = true;
            while log.strong_count() > 0 {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(8)))
                    .unwrap();
                let request = BufReader::new(&stream)
                    .lines()
                    .map_while(Result::ok)
                    .take_while(|line| !line.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n")
                    .to_lowercase();
                let Some(log) = log.upgrade() else { break };
                log.lock().unwrap().push(request.clone());
                let head = request.starts_with("head ");
                let (status, length, extra, data) = if head {
                    ("200 OK", size, "", &[][..])
                } else if first_get && !matches!(reply, Reply::Complete) {
                    ("200 OK", size, "", &BODY[..4])
                } else {
                    match reply {
                        Reply::Resume | Reply::Stall => (
                            "206 Partial Content",
                            5,
                            "Content-Range: bytes 4-8/9\r\n",
                            &BODY[4..],
                        ),
                        Reply::Changed => ("412 Precondition Failed", 0, "", &[][..]),
                        _ => ("200 OK", size, "", BODY),
                    }
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nETag: \"v1\"\r\nContent-Length: {length}\r\n{extra}Connection: close\r\n\r\n"
                );
                let _ = stream.write_all(data);
                if !head && first_get {
                    first_get = false;
                    if matches!(reply, Reply::Stall) {
                        // Only the cancellation of the client can end this response.
                        let _ = stream.read(&mut [0u8; 1]);
                    } else if !matches!(reply, Reply::Complete) {
                        // Let the client consume the prefix before forcing EOF.
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        });
        let app = Investigator::new(Settings {
            evidence_db: dir.join("jobs.db"),
            remote_import: Some(RemoteRoot {
                endpoint: endpoint.clone(),
                prefix: "recordings".into(),
                bucket: (!webdav).then(|| "example".into()),
                region: "us-east-1".into(),
                path_style: true,
                username: Secret::new("synthetic"),
                password: Secret::new("fixture"),
            }),
            media_root: Some(dir.join("media")),
            media_cache_dir: Some(dir.join("cache")),
            media_cache_max_bytes: GIB,
            max_media_bytes: (2 * GIB) as usize,
            max_video_bytes: 2 * GIB,
            whisper_model: model.to_str().unwrap().to_owned(),
            youtube_provider: ProviderKind::Fixture,
            allow_url_audio: true,
            worker_concurrency: 2,
            ..Settings::default()
        })
        .unwrap();
        Self {
            root,
            app,
            requests,
            endpoint,
        }
    }

    fn db(&self) -> Connection {
        self.app.store.connect().unwrap()
    }

    fn submit(&self, name: &str) -> Job {
        self.app
            .jobs
            .submit(VIDEO, name, "Synthetic", Some("en"), 0)
            .unwrap()
    }

    fn worker(&self) -> Command {
        let settings = &self.app.settings;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_yt-investigator"));
        cmd.env_clear()
            .env("PATH", self.root.path())
            .env("EVIDENCE_DB", &settings.evidence_db)
            .env("WHISPER_MODEL", &settings.whisper_model)
            .env("IMPORT_ROOT", "s3://example/recordings")
            .env("IMPORT_ROOT_S3_ENDPOINT", &self.endpoint)
            .env("IMPORT_ROOT_ACCESS_KEY_ID", "synthetic")
            .env("IMPORT_ROOT_SECRET_ACCESS_KEY", "fixture")
            .env("IMPORT_ROOT_ALLOW_HTTP", "1")
            .env("MEDIA_ROOT", settings.media_root.as_ref().unwrap())
            .env("MEDIA_CACHE_DIR", settings.cache_dir())
            .env("MEDIA_CACHE_MAX_BYTES", GIB.to_string())
            .env("MAX_MEDIA_BYTES", (2 * GIB).to_string())
            .env("MAX_VIDEO_BYTES", (2 * GIB).to_string())
            .env("WORKER_CONCURRENCY", "2")
            .env("TRANSFER_TIMEOUT", "60")
            .env("JOB_TIMEOUT", "2")
            .args(["worker", "--once"]);
        if settings.remote_import.as_ref().unwrap().bucket.is_none() {
            cmd.env(
                "IMPORT_ROOT",
                format!("webdav+{}/recordings", self.endpoint),
            )
            .env("IMPORT_ROOT_USERNAME", "synthetic")
            .env("IMPORT_ROOT_PASSWORD", "fixture");
        }
        cmd
    }

    fn run(&self, started: usize) {
        let out = self.worker().output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout).unwrap(),
            json!({"started":started})
        );
    }

    fn status(&self, job: &Job) -> Job {
        self.app.jobs.status(&job.job_id).unwrap()
    }

    fn released(&self) {
        assert!(
            !self
                .db()
                .prepare("SELECT 1 FROM cache_reservations")
                .unwrap()
                .exists([])
                .unwrap()
        );
    }
}

#[test]
fn one_head_for_both_and_no_request_for_invalid_keys_or_url_audio() {
    let r = Rig::new(Reply::Complete, 9);
    for name in [
        "url-audio/x.mp4",
        "../x.mp4",
        "a//b.mp4",
        "/x.mp4",
        "a\\b.mp4",
        "a/./b.mp4",
    ] {
        assert!(
            r.app
                .jobs
                .submit(VIDEO, name, "Synthetic", None, 0)
                .is_err()
        );
    }
    assert!(
        r.app
            .jobs
            .transcribe_url(VIDEO, None, 0, false)
            .unwrap_err()
            .to_string()
            .contains("local IMPORT_ROOT")
    );
    let job = r
        .app
        .jobs
        .submit_analysis(VIDEO, "a/b.mp4", "Synthetic", None, 0, Analysis::Both, None)
        .unwrap();
    assert!(job.visual_job.is_some());
    let json = serde_json::to_value(job).unwrap();
    assert_eq!(json.get("transfer"), Some(&Value::Null));
    // No worker is running yet.
    assert_eq!(json.get("waiting"), Some(&json!("waiting_for_worker")));
    let requests = r.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("head /example/recordings/a/b.mp4 "));
}

#[test]
fn dropped_body_resumes_or_restarts_and_same_bytes_reuse_the_source() {
    for (reply, webdav) in [
        (Reply::Resume, false),
        (Reply::Restart, false),
        (Reply::Resume, true),
        (Reply::Restart, true),
    ] {
        let r = Rig::backend(reply, 9, webdav);
        let job = r.submit("speech.wav");
        r.run(1);
        let done = r.status(&job);
        assert_eq!(done.state, "completed", "{done:?}");
        assert_eq!(
            serde_json::to_value(done.transfer).unwrap(),
            json!({"phase":"download","bytes_done":9,"bytes_total":9})
        );
        let hash = hex::encode(Sha256::digest(BODY));
        let cache = r.app.settings.cache_dir();
        assert_eq!(fs::read(cache.join("inputs").join(&hash)).unwrap(), BODY);
        assert_eq!(
            fs::metadata(&cache).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(Cache::used(&r.db()).unwrap(), 9);
        r.released();
        {
            let requests = r.requests.lock().unwrap();
            assert_eq!(requests.len(), 3);
            if webdav {
                assert!(
                    requests
                        .iter()
                        .all(|request| request.contains("authorization: basic ")
                            && request.contains(" /recordings/speech.wav "))
                );
            }
            assert!(requests[1].contains("if-match: \"v1\""));
            assert!(requests[2].contains("if-match: \"v1\""));
            assert!(requests[2].contains("range: bytes=4-"));
        }
        let again = r.submit("speech.wav");
        r.run(1);
        assert_eq!(r.status(&again).source_id, done.source_id);
        assert_eq!(
            r.requests.lock().unwrap().len(),
            4,
            "cached copy needs only submission HEAD"
        );
        let imports = r.root.path().join("imports");
        fs::create_dir(&imports).unwrap();
        fs::write(imports.join("speech.wav"), BODY).unwrap();
        let app = Investigator::new(Settings {
            import_root: Some(imports.clone()),
            remote_import: None,
            ..r.app.settings.clone()
        })
        .unwrap();
        let local = app
            .jobs
            .submit(VIDEO, "speech.wav", "Synthetic", Some("en"), 0)
            .unwrap();
        assert!(
            r.worker()
                .env("IMPORT_ROOT", imports)
                .output()
                .unwrap()
                .status
                .success()
        );
        assert_eq!(
            app.jobs.status(&local.job_id).unwrap().source_id,
            done.source_id
        );
    }
}

#[test]
fn separate_keys_share_one_cache_entry_and_both_analyses_pin_it() {
    let r = Rig::new(Reply::Complete, 9);
    let job = r
        .app
        .jobs
        .submit_analysis(
            VIDEO,
            "a.mp4",
            "Synthetic",
            Some("en"),
            0,
            Analysis::Both,
            None,
        )
        .unwrap();
    let visual = job.visual_job.as_ref().unwrap();
    let hash = hex::encode(Sha256::digest(BODY));
    // The stand-in decoder emits PCM only. The visual probe fails after
    // fetching the input, which the speech half still needs.
    r.run(1);
    assert_eq!(r.status(visual).state, "failed");
    assert_eq!(r.status(visual).transfer.unwrap().bytes_done, 9);
    let db = r.db();
    let pinned: String = db
        .query_row(
            "SELECT input_hash FROM media_jobs WHERE id=? AND state='queued'",
            [&job.work_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pinned, hash);
    r.run(1);
    assert_eq!(r.status(&job).state, "completed");
    assert_eq!(r.requests.lock().unwrap().len(), 2);

    // A different name with the same tag still needs its own first GET
    // and hash check. Publishing identical bytes keeps the existing inode.
    let path = r.app.settings.cache_dir().join("inputs").join(hash);
    let original = fs::File::open(&path).unwrap();
    let identity = youtube_investigator::imports::file_identity(&original).unwrap();
    let another = r.submit("b.mp4");
    r.run(1);
    assert_eq!(r.status(&another).source_id, r.status(&job).source_id);
    assert_eq!(r.requests.lock().unwrap().len(), 4);
    assert_eq!(Cache::used(&db).unwrap(), 9);
    let shared = fs::File::open(&path).unwrap();
    assert_eq!(
        youtube_investigator::imports::file_identity(&shared).unwrap(),
        identity
    );
    r.released();
}

#[test]
fn precondition_failure_or_wrong_digest_removes_the_download() {
    for reply in [Reply::Changed, Reply::Complete] {
        let r = Rig::new(reply, 9);
        if matches!(reply, Reply::Complete) {
            r.db()
                .execute(
                    "INSERT INTO import_hashes VALUES('speech.wav','\"v1\"',9,?)",
                    ["0".repeat(64)],
                )
                .unwrap();
        }
        let job = r.submit("speech.wav");
        r.run(1);
        let failed = r.status(&job);
        assert_eq!(failed.error.as_deref(), Some("input changed"), "{failed:?}");
        assert_eq!(Cache::used(&r.db()).unwrap(), 0);
        assert_eq!(
            fs::read_dir(r.app.settings.cache_dir().join("inputs"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(r.app.jobs.retry(&job.job_id).unwrap().state, "queued");
        r.released();
    }
}

#[test]
fn oversized_inputs_fail_before_download_and_limits_are_checked_at_submission() {
    let r = Rig::new(Reply::Complete, GIB + 1);
    let job = r.submit("big.wav");
    r.run(0);
    let failed = r.status(&job);
    let message = failed.error.unwrap();
    assert!(message.contains("MEDIA_CACHE_MAX_BYTES") && message.contains("MAX_MEDIA_BYTES"));
    assert_eq!(r.requests.lock().unwrap().len(), 1);
    r.released();
    let r = Rig::new(Reply::Complete, 2 * GIB + 1);
    assert!(
        r.app
            .jobs
            .submit(VIDEO, "big.wav", "Synthetic", None, 0)
            .is_err()
    );
    assert!(
        r.app
            .jobs
            .submit_analysis(
                VIDEO,
                "big.mp4",
                "Synthetic",
                None,
                0,
                Analysis::Visual,
                None
            )
            .is_err()
    );
    assert!(r.app.jobs.list_jobs(None, 10, 0).unwrap().is_empty());
}

fn wait_for_prefix(r: &Rig, job: &Job, total: i64) {
    let start = Instant::now();
    loop {
        if let Some(t) = r.status(job).transfer
            && t.bytes_done == 4
        {
            assert_eq!(t.bytes_total, total);
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(6));
        thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn retry_after_a_stalled_transfer_uses_the_previous_workers_partial_file() {
    let r = Rig::new(Reply::Stall, 9);
    let job = r.submit("speech.wav");
    let mut worker = r.worker().stdout(Stdio::null()).spawn().unwrap();
    wait_for_prefix(&r, &job, 9);
    // Expire the transfer clock while the HTTP response is still open.
    // The test need not wait for the real sixty-second deadline.
    r.db()
        .execute(
            "UPDATE media_jobs SET deadline=0 WHERE id=?",
            [&job.work_id],
        )
        .unwrap();
    assert_eq!(r.status(&job).error.as_deref(), Some("Storage unreachable"));
    assert!(worker.wait().unwrap().success());
    r.released();
    let name: String = r
        .db()
        .query_row(
            "SELECT name FROM cache_entries WHERE kind='partial'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let part = r.app.settings.cache_dir().join(name);
    assert_eq!(fs::read(&part).unwrap(), &BODY[..4]);
    fs::File::open(&part)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    r.run(0);
    assert!(part.exists(), "a recent failure protects an old partial");
    r.app.jobs.retry(&job.job_id).unwrap();
    r.run(1);
    let done = r.status(&job);
    assert_eq!(done.state, "completed", "{done:?}");
    assert!(!part.exists());
    let requests = r.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].contains("range: bytes=4-8"));
    assert!(requests[2].contains("if-match: \"v1\""));
}

#[test]
fn cached_inputs_are_pinned_and_reverified_before_decoding() {
    let r = Rig::new(Reply::Complete, 9);
    let initial = r.submit("speech.wav");
    r.run(1);
    assert_eq!(r.status(&initial).state, "completed");
    let queued = r.submit("speech.wav");
    let mut db = r.db();
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let cache = Cache::new(&r.app.settings);
    assert!(!cache.admit(&tx, "full.bin", "test", GIB, 1.0).unwrap());
    tx.commit().unwrap();
    let path = cache
        .dir()
        .join("inputs")
        .join(hex::encode(Sha256::digest(BODY)));
    fs::write(&path, b"tampering").unwrap();
    r.run(1);
    assert_eq!(r.status(&queued).error.as_deref(), Some("input changed"));
    assert!(!path.exists());
    assert_eq!(Cache::used(&db).unwrap(), 0);
    assert_eq!(r.requests.lock().unwrap().len(), 3);
    r.app.jobs.retry(&queued.job_id).unwrap();
    r.run(1);
    assert_eq!(r.status(&queued).source_id, r.status(&initial).source_id);
}

#[test]
fn competing_workers_cannot_evict_a_pinned_transfer_and_cancellation_stops_a_stall() {
    let r = Rig::new(Reply::Stall, GIB);
    let first = r.submit("a.wav");
    let second = r.submit("b.wav");
    let mut worker = r.worker().stdout(Stdio::null()).spawn().unwrap();
    wait_for_prefix(&r, &first, GIB as i64);
    assert_eq!(Cache::used(&r.db()).unwrap(), GIB);
    r.run(0);
    assert_eq!(
        r.status(&second).waiting.as_deref(),
        Some("waiting_for_cache")
    );
    assert_eq!(r.requests.lock().unwrap().len(), 3);
    let listed = r.app.jobs.list_jobs(Some("running"), 10, 0).unwrap();
    assert_eq!(listed[0].transfer.as_ref().unwrap().bytes_done, 4);
    let cancel = Instant::now();
    r.app.jobs.cancel(&first.job_id).unwrap();
    r.released();
    assert!(worker.wait().unwrap().success());
    assert!(cancel.elapsed() < Duration::from_secs(4));
    assert_eq!(r.status(&first).state, "cancelled");
}

#[test]
fn sweep_removes_only_stale_unclaimed_parts_and_never_follows_a_link() {
    let r = Rig::new(Reply::Complete, 9);
    let dir = r.app.settings.cache_dir().join("inputs");
    fs::create_dir(&dir).unwrap();
    let stale = dir.join(format!("{}.part", "a".repeat(64)));
    let other = dir.join("unrelated.part");
    let link = dir.join(format!("{}.part", "b".repeat(64)));
    let fresh = dir.join(format!("{}.part", "c".repeat(64)));
    for path in [&stale, &other] {
        let file = fs::File::create(path).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
    }
    symlink(&other, &link).unwrap();
    fs::write(&fresh, BODY).unwrap();
    r.run(0);
    assert!(!stale.exists());
    assert!(other.exists() && link.is_symlink() && fresh.exists());
}
