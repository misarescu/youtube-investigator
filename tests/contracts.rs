//! Exercise the shipped stdio protocol with a fresh fictional workspace.
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use jiff::Timestamp;
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::tempdir;
use youtube_investigator::db::migrate::migrate;

#[test]
fn stdio_contract() {
    let dir = tempdir().unwrap();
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
            "job_status" | "submit_job" | "acquire_audio" | "transcribe_url" | "cancel_job"
            | "retry_job" => Some(&tool["outputSchema"]),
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
            // Fields added in v1.6 are optional, so a speech job reads as it did.
            assert_eq!(job["properties"]["analysis"]["enum"], json!(["visual"]));
            assert_eq!(job["properties"]["waiting"]["enum"], json!(["waiting_for_cache"]));
            let methods = json!(["faster-whisper", "video-frames"]);
            assert_eq!(job["properties"]["extraction_method"]["enum"], methods);
            assert_eq!(job["properties"]["images_stored"]["maximum"], 600);
            for optional in [
                "analysis",
                "waiting",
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
    assert_eq!(names.len(), 44);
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
}

#[test]
fn unsupported_databases_are_untouched() {
    for version in [0, 1, 3, 10, 11, 12, 13, 14, 15, 16] {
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
