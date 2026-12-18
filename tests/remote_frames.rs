//! Read a synthetic local frame after pointing MEDIA_ROOT at a loopback S3 server.
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode, Uri};
use image::RgbImage;
use image::codecs::jpeg::JpegEncoder;
use rusqlite::Connection;
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use youtube_investigator::config::{RemoteRoot, Secret, Settings};
use youtube_investigator::db::Store;
use youtube_investigator::evidence::{Acquisition, Provenance};
use youtube_investigator::jobs::frames::{Kept, Reason};
use youtube_investigator::media::{Cache, Kind, Local, MediaKey, Reservation, Storage};
use youtube_investigator::timeline::{FrameRequest, Region, get_frame};
use youtube_investigator::visual::{self, VisualRun};

const CROP: Region = Region { x: 1, y: 1, width: 9, height: 6 };
const EXPIRE: &str = "UPDATE sources SET expires_at='2000-01-01T00:00:00.000000+00:00'";

#[derive(Clone, Copy)]
enum Reply {
    Image,
    WrongHash,
    Short,
    Long,
    Missing,
    Expire,
}

struct Rig {
    store: Store,
    request: FrameRequest,
    key: MediaKey,
    image: Vec<u8>,
    calls: Arc<Mutex<Vec<String>>>,
    _server: tokio::runtime::Runtime,
    _dir: TempDir,
}

fn rig(reply: Reply) -> Rig {
    let dir = TempDir::new().unwrap();
    let mut image = Vec::new();
    JpegEncoder::new(&mut image).encode_image(&RgbImage::new(32, 24)).unwrap();
    let hash = hex::encode(Sha256::digest(&image));
    let key = MediaKey::content(Kind::Frame, &hash).unwrap();
    let stage = dir.path().join("stage");
    fs::write(&stage, &image).unwrap();
    let mut settings = Settings {
        evidence_db: dir.path().join("evidence.db"),
        media_root: Some(dir.path().join("media")),
        local_paths: true,
        ..Settings::default()
    };
    let local = Store::open(None, settings.clone()).unwrap();
    let mut provenance = Provenance::new("Synthetic");
    provenance.extraction_method = "video-frames".into();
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
        sha256: hash,
        bytes: image.len() as u64,
        width: 32,
        height: 24,
        reason: Reason::First,
    };
    let saved = visual::save(
        &local,
        VisualRun {
            video: "abcdefghijk",
            provenance,
            sampling: json!({}),
            frames: &[frame],
            passages: &[],
            chapters: &[],
            enriched: false,
            no_expiry: false,
        },
        |_| fs::File::open(&stage),
        |_, _| Ok(()),
    )
    .unwrap();
    let request = FrameRequest { evidence_id: format!("{}:f1", saved.source_id), crop: None, inline: false };

    let server = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let listener = server.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let log = calls.clone();
    let body = image.clone();
    let db = settings.evidence_db.clone();
    let router = axum::Router::new().fallback(move |method: Method, uri: Uri| {
        log.lock().unwrap().push(format!("{method} {}", uri.path()));
        let mut bytes = body.clone();
        let db = db.clone();
        async move {
            let headers = [("etag", "\"fixture\""), ("last-modified", "Mon, 01 Jan 2024 00:00:00 GMT")];
            match reply {
                Reply::Image => {}
                Reply::WrongHash => bytes[0] ^= 1,
                Reply::Short => bytes.truncate(bytes.len() - 1),
                Reply::Long => bytes.push(0),
                Reply::Missing => {
                    return (StatusCode::NOT_FOUND, headers, b"private server message".to_vec());
                }
                Reply::Expire => {
                    // This write must finish while get_frame waits for the response.
                    Connection::open(db).unwrap().execute(EXPIRE, []).unwrap();
                }
            }
            (StatusCode::OK, headers, bytes)
        }
    });
    server.spawn(async move { axum::serve(listener, router).await.unwrap() });
    settings.media_root = None;
    settings.remote_media = Some(RemoteRoot {
        endpoint,
        prefix: "library".into(),
        bucket: Some("test-bucket".into()),
        region: "us-east-1".into(),
        path_style: true,
        username: Secret::new("user"),
        password: Secret::new("password"),
    });
    let store = Store::open(None, settings).unwrap();
    Rig { store, request, key, image, calls, _server: server, _dir: dir }
}

#[test]
fn a_remote_frame_and_its_crop_are_verified_evictable_views() {
    let mut r = rig(Reply::Image);
    r.request.crop = Some(CROP);
    let frame = get_frame(&r.store, &r.request, true).unwrap();
    let cache = Cache::new(&r.store.settings);
    let name = format!("views/{}-full.jpg", r.key.sha256());
    let path = Path::new(frame.record["path"].as_str().unwrap());
    assert_eq!(path, fs::canonicalize(cache.dir()).unwrap().join(&name));
    assert_eq!(fs::read(path).unwrap(), r.image);
    let crop = Path::new(frame.record["crop"]["path"].as_str().unwrap());
    let crop_image = fs::read(crop).unwrap();
    assert_eq!(image::image_dimensions(crop).unwrap(), (CROP.width, CROP.height));
    let db = r.store.connect().unwrap();
    assert_eq!(Cache::recorded(&db, &name).unwrap(), Some(r.image.len() as u64));
    assert_eq!(Cache::used(&db).unwrap(), (r.image.len() + crop_image.len()) as u64);

    // Reuse is by content, including for a same-length edit to a crop.
    fs::write(crop, vec![0; crop_image.len()]).unwrap();
    get_frame(&r.store, &r.request, true).unwrap();
    assert_eq!(fs::read(crop).unwrap(), crop_image);
    assert_eq!(*r.calls.lock().unwrap(), [format!("GET /test-bucket/library/{}", r.key.as_str())]);
    fs::write(path, vec![0; r.image.len()]).unwrap();
    get_frame(&r.store, &r.request, true).unwrap();
    assert_eq!(fs::read(path).unwrap(), r.image);
    assert_eq!(r.calls.lock().unwrap().len(), 2);

    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    cache.forget_views(&db, r.key.sha256()).unwrap();
    db.execute_batch("COMMIT").unwrap();
    assert!(!path.exists() && !crop.exists());
    assert_eq!(Cache::used(&db).unwrap(), 0);
}

#[test]
fn metadata_needs_no_request_and_inline_has_no_paths() {
    let mut r = rig(Reply::Image);
    let record = get_frame(&r.store, &r.request, false).unwrap();
    assert!(record.record.get("path").is_none() && record.image.is_none());
    r.store.settings.local_paths = false;
    let unprivileged = get_frame(&r.store, &r.request, true).unwrap();
    assert_eq!(unprivileged.record, record.record);
    assert!(r.calls.lock().unwrap().is_empty());
    r.request.inline = true;
    let answer = get_frame(&r.store, &r.request, false).unwrap();
    assert_eq!(answer.image.unwrap(), r.image);
    assert!(!answer.record.to_string().contains("path"));
    assert!(!answer.record.to_string().contains("library"));
    assert!(!r.store.settings.cache_dir().join("views").exists());
    assert_eq!(r.calls.lock().unwrap().len(), 1);
}

#[test]
fn pending_and_retained_local_objects_are_verified_but_never_named() {
    let r = rig(Reply::Missing);
    let storage = Local::new(&r.store.settings);
    storage.write(&r.key, &mut r.image.as_slice(), r.image.len() as u64).unwrap();
    let db = r.store.connect().unwrap();
    for state in ["pending", "remote"] {
        db.execute("UPDATE media_objects SET state=?", [state]).unwrap();
        let frame = get_frame(&r.store, &r.request, true).unwrap();
        let path = Path::new(frame.record["path"].as_str().unwrap());
        assert_eq!(path.parent().unwrap().file_name().unwrap(), "views");
        assert_eq!(fs::read(path).unwrap(), r.image);
    }
    fs::write(storage.local_path(&r.key).unwrap(), vec![0; r.image.len()]).unwrap();
    assert!(get_frame(&r.store, &r.request, true).is_err());
    assert!(r.calls.lock().unwrap().is_empty());
}

#[test]
fn failed_fetches_return_no_file_or_cache_charge() {
    for reply in [Reply::WrongHash, Reply::Short, Reply::Long, Reply::Missing] {
        let r = rig(reply);
        let error = get_frame(&r.store, &r.request, true).unwrap_err().to_string();
        assert_eq!(error, "Remote frame unavailable. Retry the request");
        assert_eq!(r.calls.lock().unwrap().len(), 1);
        assert!(!r.store.settings.cache_dir().join("views").exists());
        assert_eq!(Cache::used(&r.store.connect().unwrap()).unwrap(), 0);
    }
}

#[test]
fn expiry_during_the_fetch_prevents_both_serving_and_caching() {
    for paths in [false, true] {
        let mut r = rig(Reply::Expire);
        r.request.inline = true;
        for _ in 0..2 {
            let error = get_frame(&r.store, &r.request, paths).unwrap_err();
            assert_eq!(error.to_string(), "Evidence not found");
        }
        assert_eq!(r.calls.lock().unwrap().len(), 1);
        assert!(!r.store.settings.cache_dir().join("views").exists());
        assert_eq!(Cache::used(&r.store.connect().unwrap()).unwrap(), 0);
    }
}

#[test]
fn the_cache_must_fit_both_paths_in_the_answer() {
    let mut r = rig(Reply::Missing);
    Local::new(&r.store.settings).write(&r.key, &mut r.image.as_slice(), r.image.len() as u64).unwrap();
    r.store.settings.media_cache_max_bytes = r.image.len() as u64;
    r.request.crop = Some(CROP);
    let err = get_frame(&r.store, &r.request, true).unwrap_err();
    assert!(err.to_string().contains("no room"));
    assert_eq!(Cache::used(&r.store.connect().unwrap()).unwrap(), 0);
    assert!(!r.store.settings.cache_dir().join("views").exists());
    r.request.crop = None;
    let frame = get_frame(&r.store, &r.request, true).unwrap();
    let path = Path::new(frame.record["path"].as_str().unwrap());
    assert_eq!(fs::read(path).unwrap(), r.image);
    let cache = Cache::new(&r.store.settings);
    let db = r.store.connect().unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(cache.reserve(&db, "waiting-job", 1, 0.0).unwrap(), Reservation::Reserved);
    db.execute_batch("COMMIT").unwrap();
    assert!(!path.exists());
    assert_eq!(Cache::used(&db).unwrap(), 1);
    assert!(r.calls.lock().unwrap().is_empty());
}

#[test]
fn oversized_images_and_recording_keys_never_reach_the_server() {
    let r = rig(Reply::Image);
    let db = r.store.connect().unwrap();
    db.execute("UPDATE media_objects SET bytes=2097153", []).unwrap();
    assert!(get_frame(&r.store, &r.request, true).is_err());
    let video = MediaKey::content(Kind::Video, r.key.sha256()).unwrap();
    db.execute(
        "UPDATE media_objects SET bytes=?,key=?",
        rusqlite::params![r.image.len() as i64, video.as_str()],
    )
    .unwrap();
    assert!(get_frame(&r.store, &r.request, true).is_err());
    assert!(r.calls.lock().unwrap().is_empty());
}
