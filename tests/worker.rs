//! Exercise the real supervisor and child with deterministic offline stand-ins.
//! No media dependencies, interpreter, credentials or model downloads.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use youtube_investigator::config::{ProviderKind, Settings};
use youtube_investigator::ingestion::Investigator;

const VIDEO: &str = "abcdefghijk";
const SUCCESS: &str = r#"printf '%s' '{"language":"en","segments":[{"start":0,"end":1,"text":"Fictional revenue."}]}'"#;

struct Fixture {
    dir: TempDir,
    app: Investigator,
}

fn executable(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let model = root.join("model");
        fs::create_dir(&model).unwrap();
        for part in ["model.bin", "tokenizer.json"] {
            fs::write(model.join(part), b"synthetic").unwrap();
        }
        fs::write(root.join("demo.wav"), b"fictional").unwrap();
        fs::create_dir(root.join("catalog")).unwrap();
        executable(
            &root.join("ffmpeg"),
            r#"
            test -z "${JOB_LEASE-}${YOUTUBE_API_KEY-}${EVIDENCE_DB-}"
            test "$(/bin/cat)" = fictional
            /bin/dd if=/dev/zero bs=32000 count=1 2>/dev/null
        "#,
        );
        let app = Investigator::new(Settings {
            evidence_db: root.join("jobs.db"),
            import_root: Some(root.into()),
            audio_archive_root: Some(root.into()),
            whisper_model: model.to_str().unwrap().into(),
            youtube_provider: ProviderKind::Fixture,
            ..Settings::default()
        })
        .unwrap();
        let fixture = Self { dir, app };
        fixture.binding(SUCCESS);
        fixture
    }

    fn binding(&self, body: &str) {
        executable(
            &self.dir.path().join("python3"),
            &format!(
                r#"
            test "$1" = -I
            test "$2" = -c
            test "$#" -eq 3
            test -z "${{JOB_LEASE-}}${{YOUTUBE_API_KEY-}}${{IMPORT_ROOT-}}${{EVIDENCE_DB-}}"
            test "$HF_HUB_OFFLINE" = 1
            /bin/cat >/dev/null
            {body}
        "#
            ),
        );
    }

    fn catalog(&self, authorized: bool, hash: &str) {
        fs::write(
            self.dir.path().join("catalog/abcdefghijk.json"),
            json!({
                "video_id":VIDEO, "file":"demo.wav", "origin":"Fictional archive",
                "authorized":authorized,"alignment":"same_timeline","video_duration_ms":1000,
                "sha256":hash
            })
            .to_string(),
        )
        .unwrap();
    }

    fn worker(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_yt-investigator"));
        cmd.env_clear()
            .env("YOUTUBE_API_KEY", "synthetic-sentinel")
            .env("PATH", self.dir.path())
            .env("IMPORT_ROOT", self.dir.path())
            .env("AUDIO_ARCHIVE_ROOT", self.dir.path())
            .env("WHISPER_MODEL", &self.app.settings.whisper_model)
            .env("EVIDENCE_DB", &self.app.settings.evidence_db)
            .env("JOB_TIMEOUT", "10")
            .args(["worker", "--once"]);
        cmd
    }

    fn once(&self, started: usize) {
        let output = self.worker().output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!({"started":started})
        );
    }

    fn no_evidence(&self) {
        let db = self.app.store.connect().unwrap();
        for table in ["sources", "passages", "transcript_fts"] {
            let count: i64 = db
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0);
        }
    }
}

#[test]
fn shared_jobs_complete_once_and_cancel_independently() {
    let f = Fixture::new();
    let jobs = &f.app.jobs;
    let submit = |priority| {
        jobs.submit(VIDEO, "demo.wav", "Synthetic", Some("en"), priority)
            .unwrap()
    };
    let other = jobs
        .submit("bbbbbbbbbbb", "demo.wav", "Synthetic", None, 0)
        .unwrap();
    let a = submit(0);
    let b = submit(10);
    assert_eq!(a.work_id, b.work_id);
    jobs.cancel(&a.job_id).unwrap();
    f.once(1);
    assert_eq!(jobs.status(&a.job_id).unwrap().state, "cancelled");
    assert_eq!(jobs.status(&other.job_id).unwrap().state, "queued");
    let completed = jobs.status(&b.job_id).unwrap();
    assert_eq!(completed.state, "completed", "{completed:?}");
    let id = completed.source_id.unwrap();
    let row = f.app.store.lookup(&format!("{id}:1")).unwrap().unwrap();
    assert_eq!(row.text, "Fictional revenue.");
    assert_eq!(row.verification_status, "unverified");
    assert_eq!(row.model_revision.unwrap().len(), 64);
    jobs.cancel(&other.job_id).unwrap();
    f.once(0);
}

#[test]
fn invalid_segments_fail_atomically_and_retry_uses_the_same_handle() {
    let f = Fixture::new();
    let jobs = &f.app.jobs;
    f.binding(r#"printf '%s' '{"language":"en","segments":[{"start":0,"end":1,"text":"valid"},{"start":2,"end":1,"text":"private invalid"}]}'"#);
    let id = jobs
        .submit(VIDEO, "demo.wav", "Synthetic", None, 0)
        .unwrap()
        .job_id;
    f.once(1);
    let failed = jobs.status(&id).unwrap();
    assert_eq!(failed.state, "failed");
    assert!(!failed.error.unwrap().contains("private"));
    f.no_evidence();
    f.binding(SUCCESS);
    assert_eq!(jobs.retry(&id).unwrap().job_id, id);
    f.once(1);
    assert_eq!(jobs.status(&id).unwrap().state, "completed");
}

#[test]
fn archive_requires_current_permission_digest_and_timeline() {
    let f = Fixture::new();
    let jobs = &f.app.jobs;
    let hash = hex::encode(Sha256::digest(b"fictional"));
    f.catalog(true, &hash);
    assert!(jobs.acquire_audio(VIDEO, false, None, 0).is_err());
    let submit = || jobs.acquire_audio(VIDEO, true, None, 0).unwrap().job_id;
    let id = submit();
    f.catalog(false, &hash);
    f.once(1);
    assert!(jobs.status(&id).unwrap().error.unwrap().contains("denied"));
    f.catalog(true, &"0".repeat(64));
    let mismatched = submit();
    f.once(1);
    assert!(
        jobs.status(&mismatched)
            .unwrap()
            .error
            .unwrap()
            .contains("SHA-256")
    );
    f.catalog(true, &hash);
    f.binding(&SUCCESS.replace("\"end\":1", "\"end\":2"));
    let long = submit();
    f.once(1);
    assert!(
        jobs.status(&long)
            .unwrap()
            .error
            .unwrap()
            .contains("timeline")
    );
    f.no_evidence();
    f.binding(SUCCESS);
    let ok = submit();
    f.once(1);
    let source = jobs.status(&ok).unwrap().source_id.unwrap();
    let row = f.app.store.lookup(&format!("{source}:1")).unwrap().unwrap();
    assert_eq!(row.acquisition.unwrap().sha256, hash);
}

#[test]
fn running_cancellation_revokes_the_lease_and_stops_inference() {
    let f = Fixture::new();
    let jobs = &f.app.jobs;
    f.binding(
        r#": > "$WHISPER_MODEL/started"
        exec /bin/sleep 30"#,
    );
    let id = jobs
        .submit(VIDEO, "demo.wav", "Synthetic", None, 0)
        .unwrap()
        .job_id;
    let mut child = f.worker().spawn().unwrap();
    let start = Instant::now();
    while !f.dir.path().join("model/started").exists() {
        assert!(start.elapsed() < Duration::from_secs(8));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(jobs.cancel(&id).unwrap().state, "cancelled");
    assert!(child.wait().unwrap().success());
    assert!(start.elapsed() < Duration::from_secs(10));
    f.no_evidence();
}

#[test]
fn stale_and_timed_out_jobs_never_publish_evidence() {
    let f = Fixture::new();
    let jobs = &f.app.jobs;
    let id = jobs
        .submit(VIDEO, "demo.wav", "Synthetic", None, 0)
        .unwrap()
        .job_id;
    let db = f.app.store.connect().unwrap();
    db.execute(
        "UPDATE media_jobs SET state='running',lease='stale',lease_until=0,deadline=9999999999",
        [],
    )
    .unwrap();
    let interrupted = jobs.status(&id).unwrap();
    assert_eq!(interrupted.state, "failed");
    assert_eq!(interrupted.error.as_deref(), Some("Worker interrupted"));
    jobs.retry(&id).unwrap();
    f.binding("exec /bin/sleep 30");
    let result = f.worker().env("JOB_TIMEOUT", "1").output().unwrap();
    assert!(result.status.success());
    let timed_out = jobs.status(&id).unwrap();
    assert_eq!(timed_out.state, "failed");
    assert_eq!(timed_out.error.as_deref(), Some("Runtime limit exceeded"));
    f.no_evidence();
}
