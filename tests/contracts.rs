//! Exercise the shipped stdio protocol with a fresh fictional workspace.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use jiff::Timestamp;
use regex::Regex;
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::tempdir;
use youtube_investigator::config::{ProviderKind, RemoteRoot, Secret, Settings};
use youtube_investigator::db::Store;
use youtube_investigator::db::migrate::migrate;
use youtube_investigator::evidence::{Acquisition, Provenance};
use youtube_investigator::jobs::frames::{Kept, Reason};
use youtube_investigator::jobs::ocr::TextPassage;
use youtube_investigator::operations::{DiagnosticsRequest, diagnostics};
use youtube_investigator::visual::{self, VisualRun};

const VISUAL_REPLAY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/contracts/v4-visual.json");

/// Put the replay's visual source into a workspace before any server opens it:
/// frames of the fixture video with on-screen text that repeats the words the
/// speech replay searches for. Returns its source ID.
fn seed_visual_source(dir: &Path) -> String {
    let replay: Value = serde_json::from_str(&fs::read_to_string(VISUAL_REPLAY).unwrap()).unwrap();
    let spec = &replay["visual_source"];
    let store = Store::open(
        None,
        Settings {
            evidence_db: dir.join("workspace.db"),
            media_root: Some(dir.join("media")),
            youtube_provider: ProviderKind::Fixture,
            ..Settings::default()
        },
    )
    .unwrap();
    let stage = dir.join("stage");
    fs::create_dir(&stage).unwrap();
    let frames: Vec<Kept> = spec["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|frame| {
            let image = frame["image"].as_str().unwrap().as_bytes();
            let sha256 = hex::encode(Sha256::digest(image));
            fs::write(stage.join(&sha256), image).unwrap();
            Kept {
                time: frame["time"].as_f64().unwrap(),
                sha256,
                bytes: image.len() as u64,
                width: 1280,
                height: 720,
                reason: Reason::Picture,
            }
        })
        .collect();
    let passages: Vec<TextPassage> = spec["passages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|passage| TextPassage {
            start: passage["start"].as_f64().unwrap(),
            end: passage["end"].as_f64().unwrap(),
            text: passage["text"].as_str().unwrap().into(),
            confidence: passage["confidence"].as_f64().unwrap(),
            frame: frames[passage["frame"].as_u64().unwrap() as usize - 1].sha256.clone(),
            boxes: vec![[[10, 10], [600, 10], [600, 60], [10, 60]]],
        })
        .collect();
    let mut provenance = Provenance::new(spec["origin"].as_str().unwrap());
    provenance.extraction_method = "video-frames".into();
    provenance.model = Some("PP-OCRv6-small".into());
    provenance.model_revision = Some("0".repeat(64));
    provenance.acquisition = Some(Acquisition {
        method: "local_video".into(),
        sha256: "a".repeat(64),
        alignment: "video_stream".into(),
        video_duration_ms: 30_000,
        decoded_samples_16khz: 0,
        stream_offset_ms: None,
    });
    let stored = visual::save(
        &store,
        VisualRun {
            video: spec["video"].as_str().unwrap(),
            provenance,
            sampling: json!({"interval_seconds": 2.0}),
            frames: &frames,
            passages: &passages,
            chapters: &[],
            enriched: false,
            no_expiry: false,
        },
        |sha256: &str| fs::File::open(stage.join(sha256)),
        |_, _| Ok(()),
    )
    .unwrap();
    assert!(!stored.duplicate);
    assert_eq!((stored.frames, stored.passages), (frames.len(), passages.len()));
    assert_eq!(spec["source_id"], stored.source_id.as_str());
    stored.source_id
}

#[test]
fn stdio_contract() {
    let dir = tempdir().unwrap();
    // The speech replay below is the one v1.5 shipped with. It runs beside a
    // visual source and must not notice it.
    let visual = seed_visual_source(dir.path());
    let mut server = Command::new(env!("CARGO_BIN_EXE_yt-investigator-mcp"))
        .env_clear()
        .env("EVIDENCE_DB", dir.path().join("workspace.db"))
        .env("YOUTUBE_PROVIDER", "fixture")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    let mut id = 0;
    let mut request = |method: &str, params: Value| {
        id += 1;
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        let reply: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(reply["id"], id);
        assert!(reply.get("error").is_none(), "{reply}");
        reply["result"].clone()
    };
    let init = request(
        "initialize",
        json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"offline","version":"1"}}),
    );
    assert_eq!(init["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
    let list = request("tools/list", json!({}));
    let mut names = HashSet::new();
    for tool in list["tools"].as_array().unwrap() {
        assert!(names.insert(tool["name"].as_str().unwrap()));
        assert!(tool["inputSchema"].is_object() && tool["outputSchema"].is_object());
        assert!(!tool["description"].as_str().unwrap().is_empty());
        // Every tool that returns a job advertises the download failure class.
        let job = match tool["name"].as_str().unwrap() {
            "list_jobs" => Some(&tool["outputSchema"]["$defs"]["Job"]),
            "job_status" | "submit_job" | "acquire_audio" | "transcribe_url" | "watch_url"
            | "cancel_job" | "retry_job" => Some(&tool["outputSchema"]),
            _ => None,
        };
        if let Some(job) = job {
            let class = &job["properties"]["error_class"];
            assert_eq!(
                class["anyOf"][0]["enum"],
                json!([
                    "refused",
                    "unavailable",
                    "no_stream",
                    "proxy_unreachable",
                    "downloader",
                    "over_limit",
                    "other"
                ]),
                "{}",
                tool["name"]
            );
            assert_eq!(class["anyOf"][1]["type"], "null");
            assert!(job["required"].as_array().unwrap().contains(&json!("error_class")));
            assert_eq!(job["properties"]["analysis"]["enum"], json!(["visual"]));
            assert_eq!(
                job["properties"]["waiting"]["anyOf"][0]["enum"],
                json!(["waiting_for_cache", "waiting_for_download", "waiting_for_upload", "waiting_for_worker"])
            );
            assert_eq!(job["properties"]["waiting"]["anyOf"][1]["type"], "null");
            let transfer = &job["properties"]["transfer"]["anyOf"];
            assert_eq!(transfer[1]["type"], "null");
            assert_eq!(
                transfer[0]["required"],
                json!(["phase", "bytes_done", "bytes_total"])
            );
            assert_eq!(transfer[0]["properties"]["phase"]["const"], "download");
            assert_eq!(transfer[0]["additionalProperties"], false);
            for bytes in ["bytes_done", "bytes_total"] {
                assert_eq!(transfer[0]["properties"][bytes]["type"], "integer");
                assert_eq!(transfer[0]["properties"][bytes]["minimum"], 0);
            }
            assert_eq!(job["properties"]["input_kind"]["enum"][3], "url_video");
            let methods = json!(["faster-whisper", "video-frames"]);
            assert_eq!(job["properties"]["extraction_method"]["enum"], methods);
            assert_eq!(job["properties"]["images_stored"]["maximum"], 600);
            for optional in [
                "analysis",
                "waiting",
                "transfer",
                "visual_job",
                "video_seconds",
                "frames_sampled",
                "images_stored",
                "cap_reached",
                "text_passages",
            ] {
                assert!(!job["required"].as_array().unwrap().contains(&json!(optional)));
                if optional != "visual_job" {
                    assert!(job["properties"][optional]["description"].is_string(), "{optional}");
                }
            }
        }
        if tool["name"] == "diagnostics" {
            let storage = &tool["outputSchema"]["properties"]["storage"];
            assert_eq!(storage["additionalProperties"], false);
            assert_eq!(
                storage["required"],
                json!([
                    "pending_uploads",
                    "pending_deletions",
                    "oldest_upload_seconds",
                    "oldest_deletion_seconds"
                ])
            );
        }
        // A record of the picture has no decoded audio, so that field is no longer required.
        let acquisition = &tool["outputSchema"]["$defs"]["Acquisition"];
        if acquisition.is_object() {
            assert_eq!(acquisition["required"], json!(["sha256", "video_duration_ms"]));
            assert_eq!(acquisition["properties"]["method"]["enum"][2], "local_video");
            assert_eq!(acquisition["properties"]["stream_offset_ms"]["type"], "integer");
            assert_eq!(acquisition["additionalProperties"], false);
        }
        if tool["name"] == "submit_job" {
            let analysis = &tool["inputSchema"]["properties"]["analysis"];
            assert_eq!(analysis["enum"], json!(["speech", "visual", "both"]));
            assert_eq!(analysis["default"], "speech");
            assert_eq!(tool["outputSchema"]["properties"]["visual_job"]["type"], "object");
            let cap = &tool["inputSchema"]["properties"]["max_images"]["anyOf"][0];
            assert_eq!((&cap["minimum"], &cap["maximum"]), (&json!(1), &json!(600)));
        }
        if tool["name"] == "find_evidence" {
            let channel = &tool["inputSchema"]["properties"]["channel"];
            assert_eq!(channel["anyOf"][0]["maxLength"], 256);
            assert_eq!(channel["anyOf"][1]["type"], "null");
        }
    }
    assert_eq!(names.len(), 49);
    for (alias, replacement) in [
        ("discover", "search_videos"),
        ("metadata", "get_video_metadata"),
        ("search_transcripts", "find_evidence"),
    ] {
        assert!(!names.contains(alias));
        let result = request("tools/call", json!({"name":alias,"arguments":{}}));
        assert_eq!(result["isError"], true);
        assert_eq!(
            result["content"][0]["text"].as_str().unwrap(),
            format!("Renamed in contract 4: use {replacement}")
        );
    }
    let unknown = request("tools/call", json!({"name":"no_such_tool","arguments":{}}));
    assert_eq!(unknown["isError"], true);
    assert_eq!(unknown["content"][0]["text"], "Unknown tool: no_such_tool");

    let replay: Value = serde_json::from_str(include_str!("../contracts/v4.json")).unwrap();
    assert_eq!(replay["contract_version"], 4);
    let mut timestamp = None;
    for case in replay["calls"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        assert!(names.contains(name));
        let reply = request(
            "tools/call",
            json!({"name":name,"arguments":case["arguments"]}),
        );
        assert_eq!(reply["isError"], case["isError"], "{name}: {reply}");
        let mut actual = reply["structuredContent"].clone();
        let expected = &case["structuredContent"];
        if actual.is_object() {
            let text: Value =
                serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(text, actual);
        }
        // Only the extraction time varies. Verify it once and require it to
        // agree across the source and all of its evidence before normalizing.
        if name == "get_source" {
            let added = actual["added"].as_str().unwrap();
            added.parse::<Timestamp>().unwrap();
            assert_eq!(added.len(), "2026-01-01T00:00:00.000000+00:00".len());
            assert!(added.ends_with("+00:00"));
            timestamp = Some((actual["added"].clone(), expected["added"].clone()));
        }
        let rows = if actual["result"].is_array() {
            actual["result"].as_array_mut().unwrap().as_mut_slice()
        } else if actual["items"].is_array()
            && actual["items"]
                .as_array()
                .is_some_and(|arr| arr.first().is_some_and(Value::is_object))
        {
            actual["items"].as_array_mut().unwrap().as_mut_slice()
        } else {
            std::slice::from_mut(&mut actual)
        };
        for row in rows {
            for field in ["added", "extracted_at"] {
                if let Some(value) = row.get_mut(field) {
                    let (observed, recorded) = timestamp.as_ref().unwrap();
                    assert_eq!(value, observed);
                    *value = recorded.clone();
                }
            }
        }
        assert_eq!(&actual, expected, "{name}");
    }
    drop(input);
    assert!(server.wait().unwrap().success());
    // Reopen the same workspace via the other binary and resolve the citation.
    let hit = Command::new(env!("CARGO_BIN_EXE_yt-investigator"))
        .env_clear()
        .env("EVIDENCE_DB", dir.path().join("workspace.db"))
        .env("YOUTUBE_PROVIDER", "fixture")
        .args(["search", "doubled"])
        .output()
        .unwrap();
    assert!(
        hit.status.success(),
        "CLI search of the MCP workspace failed ({}): {}",
        hit.status,
        String::from_utf8_lossy(&hit.stderr)
    );
    let hits: Value = serde_json::from_slice(&hit.stdout).unwrap();
    assert_eq!(
        hits[0]["evidence_id"],
        replay["calls"][6]["arguments"]["evidence_id"]
    );
    // The slide says "doubled" too. The CLI finds it only when asked for
    // on-screen text, and then says what it is and which frame showed it.
    for hit in hits.as_array().unwrap() {
        assert!(hit["source_id"] != visual.as_str() && hit.get("modality").is_none(), "{hit}");
    }
    let seen = Command::new(env!("CARGO_BIN_EXE_yt-investigator"))
        .env_clear()
        .env("EVIDENCE_DB", dir.path().join("workspace.db"))
        .env("YOUTUBE_PROVIDER", "fixture")
        .args(["search", "doubled", "--modality", "ocr"])
        .output()
        .unwrap();
    assert!(seen.status.success(), "{}", String::from_utf8_lossy(&seen.stderr));
    let seen: Value = serde_json::from_slice(&seen.stdout).unwrap();
    assert_eq!(seen.as_array().unwrap().len(), 1);
    assert_eq!(seen[0]["evidence_id"], format!("{visual}:1"));
    assert_eq!(seen[0]["modality"], "ocr");
    assert_eq!(seen[0]["frame"], format!("{visual}:f1"));
    let refused = Command::new(env!("CARGO_BIN_EXE_yt-investigator"))
        .env_clear()
        .env("EVIDENCE_DB", dir.path().join("workspace.db"))
        .env("YOUTUBE_PROVIDER", "fixture")
        .args(["transcript", &visual])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("get_timeline"));
}

#[test]
fn schema16_jobs_and_storage_queues_survive_upgrade() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("workspace.db");
    let db = Connection::open(&path).unwrap();
    for sql in [
        include_str!("../src/db/schema.sql"),
        include_str!("../src/db/schema13.sql"),
        include_str!("../src/db/schema14.sql"),
        include_str!("../src/db/schema15.sql"),
        include_str!("../src/db/schema16.sql"),
    ] {
        db.execute_batch(sql).unwrap();
    }
    db.execute_batch(
        "PRAGMA user_version=16;
         INSERT INTO media_jobs(id,video,state,created,waiting)
             VALUES('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','abcdefghijk','queued',1,'waiting_for_cache');
         INSERT INTO job_subscribers(id,work_id,created,priority) SELECT id,id,created,0 FROM media_jobs;
         INSERT INTO media_objects(root,key,sha256,bytes,kind,state,created) VALUES
             ('media','private-local','h1',10,'frame','local','1970-01-01 00:00:00'),
             ('media','private-remote','h2',20,'frame','remote','1970-01-01 00:00:01'),
             ('media','private-old','h3',30,'frame','pending','1970-01-01T00:01:00.000000+00:00'),
             ('media','private-new','h4',40,'frame','pending','1970-01-01 01:00:00');
         INSERT INTO media_deletions(root,key,state,created) VALUES
             ('media','private-first','local','1970-01-01 00:02:00'),
             ('media','private-next','remote','1970-01-01 02:00:00'),
             ('media','private-last','pending','1970-01-01 03:00:00');",
    )
    .unwrap();
    let settings = Settings {
        evidence_db: path,
        remote_media: Some(RemoteRoot {
            endpoint: "https://private-host.invalid".into(),
            prefix: "private-prefix".into(),
            bucket: Some("private-bucket".into()),
            region: "private-region".into(),
            path_style: true,
            username: Secret::new("private-username"),
            password: Secret::new("private-password"),
        }),
        ..Settings::default()
    };
    let store = Store::open(None, settings).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0)).unwrap(),
        18
    );
    let read = |format: &str| diagnostics(&store, DiagnosticsRequest { format: format.into() }).unwrap();
    let jobs = youtube_investigator::jobs::Jobs::new(store.clone());
    let status = || jobs.status("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap();
    // No worker has ever watched this queue, and the job says so before any
    // reason an earlier worker left on it.
    let job = status();
    assert_eq!(job.waiting.as_deref(), Some("waiting_for_worker"));
    assert!(job.transfer.is_none());
    assert_eq!(job.created_at.as_deref(), Some("1970-01-01T00:00:01.000000+00:00"));
    assert_eq!((job.started_at, job.finished_at), (None, None));
    assert_eq!(
        read("json")["workers"],
        json!({"running": 0, "last_seen_seconds": null, "queued_without_worker": 1})
    );
    let text = read("prometheus")["content"].as_str().unwrap().to_owned();
    assert!(text.contains("youtube_investigator_workers_running 0\n"));
    assert!(text.contains("youtube_investigator_workers_last_seen_seconds 0\n"));
    assert!(text.contains("youtube_investigator_workers_queued_without_worker 1\n"));
    // A worker whose heartbeat is three seconds old is running.
    db.execute_batch(
        "INSERT INTO workers(id,started,seen,until)
             VALUES('w',unixepoch()-60,unixepoch('subsec')-3,unixepoch('subsec')+27)",
    )
    .unwrap();
    assert_eq!(status().waiting.as_deref(), Some("waiting_for_cache"));
    let workers = read("json")["workers"].clone();
    assert_eq!((&workers["running"], &workers["queued_without_worker"]), (&json!(1), &json!(0)));
    assert!((3..=5).contains(&workers["last_seen_seconds"].as_i64().unwrap()), "{workers}");
    // Once its heartbeat lapses it is no longer counted, and its last one is still told.
    db.execute_batch("UPDATE workers SET seen=unixepoch('subsec')-90,until=unixepoch('subsec')-60").unwrap();
    assert_eq!(status().waiting.as_deref(), Some("waiting_for_worker"));
    let workers = read("json")["workers"].clone();
    assert_eq!((&workers["running"], &workers["queued_without_worker"]), (&json!(0), &json!(1)));
    assert!((90..=92).contains(&workers["last_seen_seconds"].as_i64().unwrap()), "{workers}");
    assert!(read("prometheus")["content"].as_str().unwrap().contains("youtube_investigator_workers_last_seen_seconds 9"));

    let before = Timestamp::now().as_second();
    let report = read("json");
    let storage = &report["storage"];
    assert_eq!(storage["pending_uploads"], 2);
    assert_eq!(storage["pending_deletions"], 3);
    let after = Timestamp::now().as_second();
    for (field, created) in [("oldest_upload_seconds", 60), ("oldest_deletion_seconds", 120)] {
        assert!((before..=after).contains(&(storage[field].as_i64().unwrap() + created)));
    }
    let metrics = read("prometheus");
    let text = metrics["content"].as_str().unwrap();
    assert!(text.contains("youtube_investigator_storage_pending_uploads 2\n"));
    assert!(text.contains("youtube_investigator_storage_pending_deletions 3\n"));
    assert!(!report.to_string().contains("private-") && !text.contains("private-"));

    db.execute_batch("DELETE FROM media_objects; DELETE FROM media_deletions;").unwrap();
    let empty = read("prometheus");
    let text = empty["content"].as_str().unwrap();
    assert!(text.contains("youtube_investigator_storage_oldest_upload_seconds 0\n"));
    assert!(text.contains("youtube_investigator_storage_oldest_deletion_seconds 0\n"));
}

#[test]
fn unsupported_databases_are_untouched() {
    for version in [0, 1, 3, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE sources(id TEXT PRIMARY KEY, video TEXT, origin TEXT, added TEXT);
            CREATE VIRTUAL TABLE segments USING fts5(source_id,video,start,end,text);
            INSERT INTO segments VALUES('id','abcdefghijk',0,1,'fictional');",
        )
        .unwrap();
        db.pragma_update(None, "user_version", version).unwrap();
        assert!(migrate(&db).is_err());
        assert!(db.is_autocommit());
        assert_eq!(
            db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap(),
            version
        );
        assert_eq!(
            db.query_row("SELECT text FROM segments", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "fictional"
        );
    }
}

/// Replace what differs from run to run and nothing else: random identifiers,
/// the tool's own clock stamps, and the few fields that hold a time or a size
/// on disk.
fn settle(value: &mut Value, key: Option<&str>) {
    thread_local! {
        static ID: Regex = Regex::new("^[0-9a-f]{32}$").unwrap();
        static STAMP: Regex =
            Regex::new(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{6}\+00:00").unwrap();
    }
    const CLOCK: [&str; 9] = [
        "created",
        "started",
        "deadline",
        "next_due",
        "expires",
        "day",
        "storage_bytes",
        "lease_until",
        "finished",
    ];
    match value {
        Value::Null | Value::Bool(_) => {}
        Value::Number(_) | Value::String(_) if key.is_some_and(|k| CLOCK.contains(&k)) => {
            *value = json!("<clock>");
        }
        Value::Number(_) => {}
        // Where a frame is on this machine. The stdio test below opens it.
        Value::String(text) if key == Some("path") => *text = "<path>".into(),
        Value::String(text) => {
            if ID.with(|id| id.is_match(text)) {
                *text = "<id>".into();
            } else {
                *text = STAMP.with(|stamp| stamp.replace_all(text, "<time>").into_owned());
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| settle(item, key)),
        Value::Object(fields) => {
            for (name, field) in fields.iter_mut() {
                settle(field, Some(name));
            }
        }
    }
}

/// Fill `${name}` in an argument with a value an earlier call returned.
fn fill(value: &mut Value, held: &HashMap<String, String>) {
    match value {
        Value::String(text) => {
            for (name, kept) in held {
                *text = text.replace(&format!("${{{name}}}"), kept);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| fill(item, held)),
        Value::Object(fields) => fields.values_mut().for_each(|field| fill(field, held)),
        _ => {}
    }
}

/// `contracts/v4-visual.json` has at least one case for every tool, replayed
/// against a workspace that holds a visual source beside the transcripts.
///
/// A case without `differs` was recorded from the v1.5.0 server on a workspace
/// that had no visual source, so any difference from v1.5.0 fails here. A case
/// with `differs` says why v1.5.0 could not have answered it: it passes an
/// argument or a visual source ID that v1.5.0 did not have, or it reports on
/// the whole workspace.
///
/// To record again, build the tag and run this test twice:
/// `REPLAY_RECORD=v1.5.0 REPLAY_SERVER=<v1.5.0 yt-investigator-mcp>` writes
/// the cases without `differs`, then `REPLAY_RECORD=current` writes the rest.
#[test]
fn every_tool_answers_as_v1_5_0_beside_a_visual_source() {
    let mut replay: Value = serde_json::from_str(&fs::read_to_string(VISUAL_REPLAY).unwrap()).unwrap();
    assert_eq!(replay["contract_version"], 4);
    let record = std::env::var("REPLAY_RECORD").ok();
    let old = record.as_deref() == Some("v1.5.0");
    assert!(matches!(record.as_deref(), None | Some("v1.5.0" | "current")));
    let binary = match std::env::var_os("REPLAY_SERVER") {
        Some(path) if old => path,
        _ => env!("CARGO_BIN_EXE_yt-investigator-mcp").into(),
    };
    let dir = tempdir().unwrap();
    // v1.5.0 has no visual sources. Everything newer answers beside one.
    if !old {
        seed_visual_source(dir.path());
    }
    let mut server = Command::new(binary)
        .env_clear()
        .env("EVIDENCE_DB", dir.path().join("workspace.db"))
        .env("YOUTUBE_PROVIDER", "fixture")
        // Where the seeded frames are. v1.5.0 does not read it.
        .env("MEDIA_ROOT", dir.path().join("media"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    let mut id = 0;
    let mut request = |method: &str, params: Value| {
        id += 1;
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        let reply: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert!(reply.get("error").is_none(), "{reply}");
        reply["result"].clone()
    };
    request(
        "initialize",
        json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"offline","version":"1"}}),
    );
    let tools: Vec<String> = request("tools/list", json!({}))["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect();

    let mut held: HashMap<String, String> = HashMap::new();
    // For each tool: how many cases v1.5.0 recorded, and how many it could not.
    let mut cases: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (index, case) in replay["calls"].as_array_mut().unwrap().iter_mut().enumerate() {
        let name = case["name"].as_str().unwrap().to_string();
        let differs = case.get("differs").is_some();
        if differs {
            assert!(case["differs"].as_str().is_some_and(|why| why.len() > 20), "{name}");
        }
        let count = cases.entry(name.clone()).or_default();
        if differs {
            count.1 += 1;
        } else {
            count.0 += 1;
        }
        if old && differs {
            continue;
        }
        if case["seed_transfer_jobs"] == true {
            // Simulate two worker snapshots after the frozen empty-queue cases.
            // No storage service, worker process or downloaded file is needed.
            assert!(differs);
            Connection::open(dir.path().join("workspace.db"))
                .unwrap()
                .execute_batch(
                    "INSERT INTO media_jobs(id,video,state,created,analysis,waiting,transfer_done,transfer_total,lease_until,deadline)
                     VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','abcdefghijk','queued',1,'visual','waiting_for_upload',NULL,NULL,NULL,NULL),
                            ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb','abcdefghijk','running',2,'speech',NULL,4096,16384,unixepoch()+3600,unixepoch()+3600);
                     INSERT INTO job_subscribers(id,work_id,created,priority)
                         SELECT id,id,created,0 FROM media_jobs;
                     UPDATE media_jobs SET claimed=3 WHERE state='running';
                     INSERT INTO workers(id,started,seen,until) VALUES('w',2,unixepoch(),unixepoch()+3600);",
                )
                .unwrap();
        }
        let mut arguments = case["arguments"].clone();
        fill(&mut arguments, &held);
        let reply = request("tools/call", json!({"name":name,"arguments":arguments}));
        let failed = reply["isError"] == true;
        let text = reply["content"][0]["text"].as_str().unwrap();
        let mut actual = if failed {
            json!(text)
        } else {
            let structured = reply["structuredContent"].clone();
            assert_eq!(serde_json::from_str::<Value>(text).unwrap(), structured, "{name}");
            structured
        };
        // Over stdio a frame comes with the path of its file, and the file
        // is the image the record names.
        if let Some(path) = actual.get("path").and_then(Value::as_str) {
            let stored = fs::read(path).unwrap();
            assert_eq!(hex::encode(Sha256::digest(&stored)), actual["sha256"].as_str().unwrap(), "{name}");
        }
        if let Some(capture) = case.get("capture").and_then(Value::as_object) {
            for (variable, pointer) in capture {
                let kept = actual.pointer(pointer.as_str().unwrap()).and_then(Value::as_str);
                held.insert(variable.clone(), kept.unwrap_or_else(|| panic!("{name}: {actual}")).into());
            }
        }
        settle(&mut actual, None);
        let field = if failed { "text" } else { "structuredContent" };
        if record.is_some() && differs != old {
            let fields = case.as_object_mut().unwrap();
            fields.remove("text");
            fields.remove("structuredContent");
            fields.insert("isError".into(), json!(failed));
            fields.insert(field.into(), actual);
        } else {
            assert_eq!(case["isError"], failed, "case {index} {name}: {actual}");
            assert_eq!(case[field], actual, "case {index} {name}");
        }
    }
    drop(input);
    assert!(server.wait().unwrap().success());

    // Every tool has a case, and only tools that report on the whole
    // workspace lack one recorded from v1.5.0.
    if !old {
        let mut unrecorded = Vec::new();
        for tool in &tools {
            let (same, different) = cases.get(tool).copied().unwrap_or_default();
            assert!(same + different > 0, "{tool} has no case");
            if same == 0 {
                unrecorded.push(tool.as_str());
            }
        }
        unrecorded.sort_unstable();
        let mut excused: Vec<&str> = replay["only_differs"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        excused.sort_unstable();
        assert_eq!(unrecorded, excused);
    }
    if record.is_some() {
        let mut out = serde_json::to_string_pretty(&replay).unwrap();
        out.push('\n');
        fs::write(VISUAL_REPLAY, out).unwrap();
    }
}
