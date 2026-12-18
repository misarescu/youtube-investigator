//! Exercise the real worker's delivery queue against a loopback S3 endpoint.
//! Each request waits for the test to reply, so a crash or deletion can be
//! placed between specific operations without racing the worker.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use image::RgbImage;
use image::codecs::jpeg::JpegEncoder;
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::sync::oneshot;
use youtube_investigator::config::{ProviderKind, RemoteRoot, Secret, Settings};
use youtube_investigator::db::Store;
use youtube_investigator::evidence::{Acquisition, Provenance, VISUAL_METHOD};
use youtube_investigator::jobs::frames::{Kept, Reason};
use youtube_investigator::jobs::{Analysis, IMAGE_CAP, Jobs, STAGE_BYTES_PER_IMAGE};
use youtube_investigator::media::{self, Cache, Kind, Local, MediaKey, Reservation, Storage};
use youtube_investigator::operations::{DiagnosticsRequest, diagnostics};
use youtube_investigator::sources::{self, Sources};
use youtube_investigator::timeline::{FrameRequest, get_frame};
use youtube_investigator::visual::{self, VisualRun};

const VIDEO: &str = "abcdefghijk";
const PART: usize = 16 << 20;
const CAP: u64 = 1 << 30;
const TIMEOUT: Duration = Duration::from_secs(15);

struct Request {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
    reply: oneshot::Sender<Response>,
}

impl Request {
    // Verify the signature over the bytes received, independently of the
    // client's signer. These fixtures have only short HMAC keys and already
    // sorted, percent-encoded query pairs.
    fn check_signature(&self) {
        fn hmac(key: &[u8], message: &str) -> Vec<u8> {
            let mut inner = [0x36; 64];
            let mut outer = [0x5c; 64];
            for (i, byte) in key.iter().enumerate() {
                inner[i] ^= byte;
                outer[i] ^= byte;
            }
            let hash = Sha256::new()
                .chain_update(inner)
                .chain_update(message)
                .finalize();
            Sha256::new()
                .chain_update(outer)
                .chain_update(hash)
                .finalize()
                .to_vec()
        }

        let host = self.headers["host"].to_str().unwrap();
        let date = self.headers["x-amz-date"].to_str().unwrap();
        let hash = hex::encode(Sha256::digest(&self.body));
        assert_eq!(self.headers["x-amz-content-sha256"], hash);
        let query = match self.uri.query() {
            Some("uploads") => "uploads=",
            other => other.unwrap_or_default(),
        };
        let signed = "host;x-amz-content-sha256;x-amz-date";
        let canonical = format!(
            "{}\n{}\n{query}\nhost:{host}\nx-amz-content-sha256:{hash}\nx-amz-date:{date}\n\n{signed}\n{hash}",
            self.method,
            self.uri.path()
        );
        let scope = format!("{}/us-east-1/s3/aws4_request", &date[..8]);
        let key = scope
            .split('/')
            .fold(b"AWS4fixture".to_vec(), |k, s| hmac(&k, s));
        let digest = hex::encode(Sha256::digest(canonical));
        let message = format!("AWS4-HMAC-SHA256\n{date}\n{scope}\n{digest}");
        let signature = hex::encode(hmac(&key, &message));
        let auth = format!(
            "AWS4-HMAC-SHA256 Credential=synthetic/{scope}, SignedHeaders={signed}, Signature={signature}"
        );
        assert_eq!(self.headers["authorization"], auth);
    }

    fn respond(self, response: impl IntoResponse) {
        self.reply.send(response.into_response()).unwrap();
    }

    fn metadata(self, bytes: u64) {
        self.respond([
            ("content-length", bytes.to_string()),
            ("etag", "\"fixture\"".into()),
        ]);
    }
}

// Reap the subprocess even if an assertion fails with a request outstanding.
struct Worker(Child);

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Worker {
    fn finish(mut self) {
        let start = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert!(status.success(), "worker exited with {status}");
                let result: Value = serde_json::from_reader(self.0.stdout.take().unwrap()).unwrap();
                assert_eq!(result, json!({"started":0}));
                return;
            }
            assert!(start.elapsed() < TIMEOUT, "worker did not drain");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

struct Rig {
    store: Store,
    key: MediaKey,
    image: Vec<u8>,
    requests: mpsc::Receiver<Request>,
    _server: tokio::runtime::Runtime,
    dir: TempDir,
}

impl Rig {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let server = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let listener = server
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (send, requests) = mpsc::channel();
        let router = axum::Router::new()
            .fallback(
                move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
                    let (reply, receive) = oneshot::channel();
                    send.send(Request {
                        method,
                        uri,
                        headers,
                        body,
                        reply,
                    })
                    .unwrap();
                    async move {
                        receive
                            .await
                            .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
                    }
                },
            )
            .layer(DefaultBodyLimit::max(PART));
        server.spawn(async move { axum::serve(listener, router).await.unwrap() });

        let root = RemoteRoot {
            endpoint,
            prefix: "library".into(),
            bucket: Some("example".into()),
            region: "us-east-1".into(),
            path_style: true,
            username: Secret::new("synthetic"),
            password: Secret::new("fixture"),
        };
        let store = Store::open(
            None,
            Settings {
                evidence_db: dir.path().join("evidence.db"),
                youtube_provider: ProviderKind::Fixture,
                media_cache_dir: Some(dir.path().join("cache")),
                media_cache_max_bytes: CAP,
                remote_import: Some(RemoteRoot {
                    prefix: "inputs".into(),
                    ..root.clone()
                }),
                remote_media: Some(root),
                ..Settings::default()
            },
        )
        .unwrap();
        let mut image = Vec::new();
        JpegEncoder::new(&mut image)
            .encode_image(&RgbImage::new(32, 24))
            .unwrap();
        fs::write(dir.path().join("stage"), &image).unwrap();
        let key = MediaKey::content(Kind::Frame, &hex::encode(Sha256::digest(&image))).unwrap();
        Self {
            store,
            key,
            image,
            requests,
            _server: server,
            dir,
        }
    }

    fn db(&self) -> Connection {
        self.store.connect().unwrap()
    }

    fn worker(&self) -> Worker {
        let s = &self.store.settings;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_yt-investigator"));
        cmd.env_clear()
            .env("EVIDENCE_DB", &s.evidence_db)
            .env("YOUTUBE_PROVIDER", "fixture")
            .env("MEDIA_CACHE_DIR", s.cache_dir())
            .env("MEDIA_CACHE_MAX_BYTES", CAP.to_string())
            .env("TRANSFER_TIMEOUT", "60")
            .env("MEDIA_ROOT", "s3://example/library")
            .env("IMPORT_ROOT", "s3://example/inputs");
        for name in ["MEDIA_ROOT", "IMPORT_ROOT"] {
            cmd.env(
                format!("{name}_S3_ENDPOINT"),
                &s.remote_media.as_ref().unwrap().endpoint,
            )
            .env(format!("{name}_ALLOW_HTTP"), "1")
            .env(format!("{name}_ACCESS_KEY_ID"), "synthetic")
            .env(format!("{name}_SECRET_ACCESS_KEY"), "fixture");
        }
        Worker(
            cmd.args(["worker", "--once"])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }

    fn save(&self, video: &str, recording: Option<(&MediaKey, u64)>) -> String {
        let mut provenance = Provenance::new("Synthetic");
        provenance.extraction_method = VISUAL_METHOD.into();
        provenance.acquisition = Some(Acquisition {
            method: "local_video".into(),
            sha256: "a".repeat(64),
            alignment: "video_stream".into(),
            video_duration_ms: 10_000,
            decoded_samples_16khz: 0,
            stream_offset_ms: None,
        });
        let frame = Kept {
            time: 0.0,
            sha256: self.key.sha256().into(),
            bytes: self.image.len() as u64,
            width: 32,
            height: 24,
            reason: Reason::First,
        };
        visual::save(
            &self.store,
            VisualRun {
                video,
                provenance,
                sampling: json!({}),
                frames: &[frame],
                passages: &[],
                chapters: &[],
                enriched: true,
                no_expiry: false,
            },
            |_| fs::File::open(self.dir.path().join("stage")),
            |db, saved| {
                if let Some((key, size)) = recording {
                    let created = sources::iso_micros(sources::now_utc());
                    let id = media::register(db, key, Kind::Video, size, &created)?;
                    db.execute(
                        "INSERT INTO source_media(source_id,media_id,role) VALUES(?,?,'video')",
                        rusqlite::params![saved.source_id, id],
                    )?;
                }
                Ok(())
            },
        )
        .unwrap()
        .source_id
    }

    fn request(&self, method: Method, target: &str) -> Request {
        let req = self
            .requests
            .recv_timeout(TIMEOUT)
            .unwrap_or_else(|_| panic!("missing {method} {target}"));
        assert_eq!(req.method, method);
        assert_eq!(req.uri.path_and_query().unwrap().as_str(), target);
        req.check_signature();
        req
    }

    fn frame(&self, method: Method) -> Request {
        let req = self.request(method, &format!("/example/library/{}", self.key.as_str()));
        if req.method == Method::PUT {
            assert_eq!(req.body.as_ref(), self.image);
        }
        req
    }

    fn upload(&self) {
        let worker = self.worker();
        self.frame(Method::PUT).respond(StatusCode::OK);
        self.frame(Method::HEAD).metadata(self.image.len() as u64);
        worker.finish();
        self.state(&self.key, "remote", "uploaded");
    }

    fn state(&self, key: &MediaKey, state: &str, kind: &str) {
        let values: (String, String) = self
            .db()
            .query_row(
                "SELECT m.state,c.kind FROM media_objects m JOIN cache_entries c
                 ON c.name='objects/'||m.key WHERE m.key=?",
                [key.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((values.0.as_str(), values.1.as_str()), (state, kind));
    }

    fn backlog(&self, uploads: u64, deletions: u64) {
        let report = diagnostics(
            &self.store,
            DiagnosticsRequest {
                format: "json".into(),
            },
        )
        .unwrap();
        let storage = &report["storage"];
        assert_eq!(storage["pending_uploads"], uploads);
        assert_eq!(storage["pending_deletions"], deletions);
        assert_eq!(storage["oldest_upload_seconds"].is_u64(), uploads > 0);
        assert_eq!(storage["oldest_deletion_seconds"].is_u64(), deletions > 0);
        let printed = report.to_string();
        assert!(!printed.contains(self.key.as_str()) && !printed.contains("127.0.0.1"));
    }

    fn read(&self, id: &str) -> Result<Vec<u8>, String> {
        let request = FrameRequest {
            evidence_id: visual::frame_citation(id, 1),
            crop: None,
            inline: true,
        };
        get_frame(&self.store, &request, false)
            .map(|a| a.image.unwrap())
            .map_err(|e| e.to_string())
    }

    fn advance_cooldown(&self) {
        // Advance the persisted retry clock instead of sleeping ten minutes.
        let changed = self
            .db()
            .execute(
                "UPDATE media_transfers SET retry_at=0
             WHERE owner IS NULL AND until=0 AND retry_at-unixepoch() BETWEEN 585 AND 601",
                [],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }
}

#[test]
fn committed_frame_survives_restart_and_waits_for_matching_metadata() {
    let r = Rig::new();
    let id = r.save(VIDEO, None);
    r.backlog(1, 0);
    r.state(&r.key, "pending", "pending");
    assert_eq!(r.read(&id).unwrap(), r.image);

    // The writer is gone before delivery. A fresh worker needs only the DB and cache.
    let worker = r.worker();
    r.frame(Method::PUT).respond(StatusCode::OK);
    r.frame(Method::HEAD).metadata(1);
    let retry = r.frame(Method::PUT);
    r.state(&r.key, "pending", "pending");
    assert_eq!(r.read(&id).unwrap(), r.image);
    retry.respond(StatusCode::OK);
    let head = r.frame(Method::HEAD);
    r.state(&r.key, "pending", "pending");
    head.metadata(r.image.len() as u64);
    worker.finish();
    r.backlog(0, 0);
    r.state(&r.key, "remote", "uploaded");
}

#[test]
fn only_the_last_reference_schedules_a_delete() {
    let r = Rig::new();
    let a = r.save(VIDEO, None);
    let b = r.save("lmnopqrstuv", None);
    assert_ne!(a, b);
    r.backlog(1, 0);
    r.upload();
    let sources = Sources::new(r.store.clone());
    sources.delete(&a, true).unwrap();
    r.backlog(0, 0);
    r.worker().finish();
    assert_eq!(r.read(&a).unwrap_err(), "Evidence not found");
    assert_eq!(r.read(&b).unwrap(), r.image);

    sources.delete(&b, true).unwrap();
    r.backlog(0, 1);
    assert_eq!(r.read(&b).unwrap_err(), "Evidence not found");
    let worker = r.worker();
    r.frame(Method::DELETE).respond(StatusCode::NO_CONTENT);
    worker.finish();
    r.backlog(0, 0);
    assert_eq!(Cache::used(&r.db()).unwrap(), 0);
    assert_eq!(Local::new(&r.store.settings).check(&r.key).unwrap(), None);
}

#[test]
fn deletion_during_put_cannot_race_or_be_undone_by_delivery() {
    let r = Rig::new();
    let id = r.save(VIDEO, None);
    let worker = r.worker();
    let put = r.frame(Method::PUT);
    Sources::new(r.store.clone()).delete(&id, true).unwrap();
    r.backlog(0, 1);
    assert_eq!(r.read(&id).unwrap_err(), "Evidence not found");
    // A competing worker cannot delete ahead of the outstanding PUT.
    r.worker().finish();
    put.respond(StatusCode::OK);
    r.frame(Method::HEAD).metadata(r.image.len() as u64);
    r.frame(Method::DELETE).respond(StatusCode::FORBIDDEN);
    worker.finish();
    r.backlog(0, 1);
    r.worker().finish();
    r.advance_cooldown();
    let worker = r.worker();
    r.frame(Method::DELETE).respond(StatusCode::NO_CONTENT);
    worker.finish();
    r.backlog(0, 0);
    assert_eq!(Cache::used(&r.db()).unwrap(), 0);
    assert_eq!(r.read(&id).unwrap_err(), "Evidence not found");
}

#[test]
fn worker_expires_unuploaded_frames_and_explicit_expiry_removes_uploaded_ones() {
    for uploaded in [false, true] {
        let r = Rig::new();
        let id = r.save(VIDEO, None);
        if uploaded {
            r.upload();
        }
        let db = r.db();
        let days: i64 = db
            .query_row(
                "SELECT (unixepoch(expires_at)-unixepoch(added))/86400 FROM sources",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(days, 30);
        db.execute(
            "UPDATE sources SET expires_at='2000-01-01T00:00:00.000000+00:00'",
            [],
        )
        .unwrap();
        assert_eq!(r.read(&id).unwrap_err(), "Evidence not found");
        if uploaded {
            let removed = Sources::new(r.store.clone()).expire(false, 100).unwrap();
            assert_eq!(removed.source_ids, [id]);
            r.backlog(0, 1);
        }
        let worker = r.worker();
        let delete = r.frame(Method::DELETE);
        assert!(
            !db.prepare("SELECT 1 FROM sources UNION ALL SELECT 1 FROM media_objects")
                .unwrap()
                .exists([])
                .unwrap()
        );
        delete.respond(if uploaded {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::NOT_FOUND
        });
        worker.finish();
        r.backlog(0, 0);
        assert_eq!(Cache::used(&db).unwrap(), 0);
    }
}

#[test]
fn repeated_outage_keeps_the_only_copy_pinned_and_reports_waiting_for_upload() {
    let r = Rig::new();
    let id = r.save(VIDEO, None);

    // The input plus the visual worker's reservation would fit exactly in an
    // empty cache. Only a HEAD is needed to submit it, no real recording.
    let jobs = Jobs::new(r.store.clone());
    let job = std::thread::scope(|scope| {
        let submitted = scope.spawn(|| {
            jobs.submit_analysis(
                VIDEO,
                "next.mp4",
                "Synthetic",
                None,
                0,
                Analysis::Visual,
                None,
            )
        });
        r.request(Method::HEAD, "/example/inputs/next.mp4")
            .metadata(CAP - 2 * IMAGE_CAP as u64 * STAGE_BYTES_PER_IMAGE);
        submitted.join().unwrap().unwrap()
    });
    let db = r.db();
    for _ in 0..2 {
        let worker = r.worker();
        r.frame(Method::PUT)
            .respond(StatusCode::SERVICE_UNAVAILABLE);
        // The retry reaches a full backend. 507 ends this attempt immediately.
        r.frame(Method::PUT)
            .respond(StatusCode::INSUFFICIENT_STORAGE);
        worker.finish();
        r.backlog(1, 0);
        r.state(&r.key, "pending", "pending");
        // The worker that left this reason has stopped, which comes first.
        let waiting = jobs.status(&job.job_id).unwrap();
        assert_eq!(waiting.state, "queued");
        assert_eq!(waiting.waiting.as_deref(), Some("waiting_for_worker"));
        // While any worker watches the queue, the job shows why it still waits.
        db.execute_batch("INSERT INTO workers(id,started,seen,until) VALUES('w',0,0,unixepoch()+3600)").unwrap();
        assert_eq!(jobs.status(&job.job_id).unwrap().waiting.as_deref(), Some("waiting_for_upload"));
        db.execute_batch("DELETE FROM workers WHERE id='w'").unwrap();
        assert_eq!(Cache::used(&db).unwrap(), r.image.len() as u64);
        assert_eq!(r.read(&id).unwrap(), r.image);
        // An immediate pass must make no requests, even from a new process.
        r.worker().finish();
        r.advance_cooldown();
    }
    r.upload();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let result = Cache::new(&r.store.settings)
        .reserve(&db, "next", CAP, 0.0)
        .unwrap();
    assert_eq!(result, Reservation::Reserved);
    db.execute_batch("COMMIT").unwrap();
    assert_eq!(Local::new(&r.store.settings).check(&r.key).unwrap(), None);
}

#[test]
fn a_new_worker_resumes_the_same_multipart_session_after_a_crash() {
    let r = Rig::new();
    r.save(VIDEO, None);
    r.upload();

    // Attach a synthetic kept recording via the same save hook as the sampler.
    let mut bytes = vec![0x31; PART];
    bytes.extend_from_slice(b"last part");
    let size = bytes.len() as u64;
    let key = MediaKey::content(Kind::Video, &hex::encode(Sha256::digest(&bytes))).unwrap();
    Local::new(&r.store.settings)
        .write(&key, &mut bytes.as_slice(), size)
        .unwrap();
    r.save("lmnopqrstuv", Some((&key, size)));
    let path = format!("/example/library/{}", key.as_str());
    let part = |n| {
        r.request(
            Method::PUT,
            &format!("{path}?partNumber={n}&uploadId=one%2Btwo%2F3%3D"),
        )
    };

    let worker = r.worker();
    r.request(Method::POST, &format!("{path}?uploads"))
        .respond(concat!(
            "<InitiateMultipartUploadResult><UploadId>one+two/3=</UploadId>",
            "</InitiateMultipartUploadResult>"
        ));
    let first = part(1);
    assert!(first.body.as_ref() == &bytes[..PART]);
    first.respond([("etag", "\"part-one\"")]);
    let second = part(2);
    assert_eq!(second.body.as_ref(), b"last part");
    // Kill while the second part still has no acknowledgement.
    drop(worker);
    drop(second);
    r.state(&key, "pending", "pending");
    let db = r.db();
    let (upload, parts): (String, String) = db
        .query_row(
            "SELECT upload_id,parts FROM media_transfers
         WHERE key=? AND owner IS NOT NULL AND until>unixepoch()",
            [key.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(upload, "one+two/3=");
    assert_eq!(
        serde_json::from_str::<Value>(&parts).unwrap(),
        json!(["\"part-one\""])
    );
    r.worker().finish();
    db.execute(
        "UPDATE media_transfers SET until=0 WHERE key=?",
        [key.as_str()],
    )
    .unwrap();
    let resumed = r.worker();
    let retried = part(2);
    assert_eq!(retried.body.as_ref(), b"last part");
    retried.respond([("etag", "\"part-two\"")]);
    let finish = r.request(Method::POST, &format!("{path}?uploadId=one%2Btwo%2F3%3D"));
    let xml = quick_xml::escape::unescape(std::str::from_utf8(&finish.body).unwrap()).unwrap();
    assert_eq!(
        xml,
        concat!(
            "<CompleteMultipartUpload>",
            "<Part><PartNumber>1</PartNumber><ETag>\"part-one\"</ETag></Part>",
            "<Part><PartNumber>2</PartNumber><ETag>\"part-two\"</ETag></Part>",
            "</CompleteMultipartUpload>"
        )
    );
    finish.respond(
        "<CompleteMultipartUploadResult><ETag>\"video\"</ETag></CompleteMultipartUploadResult>",
    );
    let head = r.request(Method::HEAD, &path);
    r.state(&key, "pending", "pending");
    // Completion consumed the upload ID. Losing the first confirmation
    // must retry HEAD, not start another upload or finish the same ID twice.
    head.respond(StatusCode::SERVICE_UNAVAILABLE);
    r.request(Method::HEAD, &path).metadata(size);
    resumed.finish();
    r.state(&key, "remote", "uploaded");
    r.backlog(0, 0);
    assert!(
        !db.prepare("SELECT 1 FROM media_transfers")
            .unwrap()
            .exists([])
            .unwrap()
    );
}
