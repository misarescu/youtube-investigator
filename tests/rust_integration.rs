//! Native Rust integration tests covering schema 0–12 migrations, rollback,
//! v0.1–v0.13 SHA-256 digests, native SQLite UDFs, parsers, analysis, semantic search,
//! coordination, findings, reports, maintenance, and RBAC.

use std::collections::HashSet;
use std::path::PathBuf;

use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;

use youtube_investigator::analysis::{AnalysisRequest, EntityInput, analyze};
use youtube_investigator::config::{ProviderKind, Settings};
use youtube_investigator::coordination::coordinate;
use youtube_investigator::db::Store;
use youtube_investigator::db::migrate::migrate;
use youtube_investigator::events::{EventRequest, events};
use youtube_investigator::evidence::{Chapter, Provenance, Segment};
use youtube_investigator::findings::{Finding, FindingQuery, Review, findings, review_finding, submit_finding};
use youtube_investigator::ingestion::{IngestArgs, Investigator};
use youtube_investigator::maintenance::{MaintenanceRequest, maintenance};
use youtube_investigator::mcp::{call_tool, list_tools};
use youtube_investigator::monitor::monitor;
use youtube_investigator::operations::{DiagnosticsRequest, diagnostics, measured};
use youtube_investigator::parsers::{Format, parse_document};
use youtube_investigator::reports::{AuditRequest, ExportRequest, ReportCitation, ReportClaim, audit_citations, export_evidence};
use youtube_investigator::results::{ResultFormat, ResultRequest, research_results};
use youtube_investigator::search::{MatchMode, SearchOptions, WordMode};
use youtube_investigator::semantic::{SemanticRequest, semantic_search};
use youtube_investigator::speakers::{SpeakerRequest, Turn, speaker_turns};
use youtube_investigator::workflow::investigate;

fn fixture_settings(db: PathBuf) -> Settings {
    let mut s = Settings::default();
    s.evidence_db = db;
    s.youtube_provider = ProviderKind::Fixture;
    s
}

#[test]
fn schema_rollback_preserves_previous_version_on_corrupted_db() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("corrupt.sqlite3");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE unrelated(x INT); PRAGMA user_version=3;",
    )
    .unwrap();
    assert!(migrate(&conn).is_err());
    let ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    assert_eq!(ver, 3);
}

#[test]
fn all_45_tools_advertised_and_end_to_end_workspace_flow() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("ws.sqlite3");
    let mut s = fixture_settings(db);
    s.import_root = Some(dir.path().to_path_buf());
    let app = Investigator::new(s).unwrap();

    // 45 tools advertised
    let tools = list_tools(None);
    assert_eq!(tools.len(), 45);
    let names: HashSet<&str> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(|v| v.as_str()))
        .collect();
    assert!(names.contains("find_evidence"));
    assert!(names.contains("research_results"));
    assert!(names.contains("set_source_languages"));

    // Ingest fixture track
    let receipt = app
        .ingest(
            "abcdefghijk",
            "Synthetic integration",
            IngestArgs {
                track_id: Some("demo-en"),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(receipt.segments, 2);
    let sid = receipt.source_id.clone();

    // Search + compact research_results
    let rr = research_results(
        &app.store,
        ResultRequest {
            query: Some("revenue".into()),
            alternatives: None,
            word_mode: WordMode::Exact,
            match_mode: MatchMode::All,
            accent_insensitive: false,
            case_sensitive: false,
            evidence_ids: None,
            set_id: None,
            operation: None,
            other_id: None,
            video: None,
            source_id: None,
            channel: None,
            language: None,
            sort: Default::default(),
            group_by: None,
            format: ResultFormat::Compact,
            limit: 5,
            offset: 0,
            save: true,
            max_bytes: 262_144,
            max_tokens: None,
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(rr["format"], "compact");
    let set_id = rr["set_id"].as_str().unwrap().to_string();

    // Analyze saved set
    let an = analyze(
        &app.store,
        AnalysisRequest {
            set_id: Some(set_id.clone()),
            evidence_ids: None,
            entities: vec![EntityInput::Label("revenue".into())],
            speaker_mappings: Vec::new(),
            near_threshold: 0.75,
            format: "compact".into(),
        },
    )
    .unwrap();
    assert_eq!(an["method"], "lexical-v1");

    // Findings + independent review
    let cid = format!("{sid}:1");
    let f = submit_finding(
        &app.store,
        Finding {
            kind: "claim".into(),
            statement: "Synthetic revenue statement".into(),
            evidence_ids: vec![cid.clone()],
            model: "test-model".into(),
            method: "manual".into(),
            version: "1".into(),
            subject: None,
            relation: None,
            object: None,
            speaker: None,
            recorded_at: None,
            event_at: None,
            qualification: None,
            speech: None,
        },
        "analyst-a",
    )
    .unwrap();
    let fid = f["finding_id"].as_str().unwrap().to_string();
    assert!(
        review_finding(
            &app.store,
            Review {
                finding_id: fid.clone(),
                axis: "quotation".into(),
                verdict: "supported".into(),
                reason: "Self-review should fail".into(),
            },
            "analyst-a",
        )
        .is_err()
    );
    let rev = review_finding(
        &app.store,
        Review {
            finding_id: fid.clone(),
            axis: "quotation".into(),
            verdict: "supported".into(),
            reason: "Checked literal text".into(),
        },
        "reviewer-b",
    )
    .unwrap();
    assert_eq!(rev["review"], 1);
    let flist = findings(
        &app.store,
        FindingQuery {
            finding_id: Some(fid),
            evidence_id: None,
            entity: None,
            kind: None,
            limit: 10,
            offset: 0,
            reviews_limit: 5,
            reviews_offset: 0,
        },
    )
    .unwrap();
    assert_eq!(flist["items"].as_array().unwrap().len(), 1);

    // Export (all 7 formats) & audit_citations
    for fmt in ["json", "jsonl", "csv", "markdown", "html", "graphml", "bundle"] {
        let exp = export_evidence(
            &app.store,
            ExportRequest {
                confirm: true,
                set_id: Some(set_id.clone()),
                evidence_ids: None,
                format: fmt.into(),
                limit: 10,
                offset: 0,
                max_bytes: 2_097_152,
            },
        )
        .unwrap();
        assert_eq!(exp["format"], fmt);
    }
    let aud = audit_citations(
        &app.store,
        AuditRequest {
            claims: vec![ReportClaim {
                text: "Synthetic claim".into(),
                citations: vec![ReportCitation {
                    evidence_id: cid.clone(),
                    source_id: Some(sid.clone()),
                    quote: Some("revenue".into()),
                    start: None,
                    end: None,
                    timestamp_url: None,
                    context_before: None,
                    context_after: None,
                }],
            }],
        },
    )
    .unwrap();
    assert_eq!(aud["claim_support"], "not_assessed");

    // Coordination lifecycle
    let task = coordinate(
        &app.store,
        &json!({"action": "create", "title": "Verify citations"}),
        "lead",
    )
    .unwrap();
    let tid = task["task_id"].as_str().unwrap().to_string();
    let claimed = coordinate(&app.store, &json!({"action": "claim"}), "worker-1").unwrap();
    assert_eq!(claimed["task_id"], tid);
    let lease = claimed["lease"].as_str().unwrap().to_string();
    let done = coordinate(
        &app.store,
        &json!({"action": "complete", "task_id": tid, "lease": lease, "set_id": set_id}),
        "worker-1",
    )
    .unwrap();
    assert_eq!(done["state"], "complete");

    // Speaker turns
    let sp = speaker_turns(
        &app.store,
        SpeakerRequest {
            source_id: sid.clone(),
            model: "diar-v1".into(),
            model_revision: "rev1".into(),
            turns: vec![Turn {
                start: 0.0,
                end: 15.0,
                label: Some("SPEAKER_00".into()),
                embedding: None,
            }],
            threshold: None,
            attributions: Vec::new(),
        },
    )
    .unwrap();
    assert_eq!(sp["source_id"], sid);

    // Monitor + events + investigate + maintenance + diagnostics
    let mon = monitor(&app, &json!({"action": "create", "query": "revenue"})).unwrap();
    let mid = mon["monitor_id"].as_str().unwrap().to_string();
    let ticked = monitor(&app, &json!({"action": "tick", "monitor_id": mid})).unwrap();
    assert_eq!(ticked["runs"], 1);

    let evs = events(
        &app.store,
        EventRequest {
            after: 0,
            limit: 50,
            wait_seconds: 0,
        },
    )
    .unwrap();
    assert!(!evs["items"].as_array().unwrap().is_empty());

    let run = investigate(&app, &json!({"search": {"query": "revenue"}})).unwrap();
    assert_eq!(run["state"], "complete");
    assert_eq!(run["scope"], "local_index");

    let maint = maintenance(
        &app,
        MaintenanceRequest {
            dry_run: true,
            confirm: false,
            limit: 100,
        },
    )
    .unwrap();
    assert_eq!(maint["backup"]["schema"], 12);
    assert_eq!(maint["backup"]["fts"], "ok");

    let _ = measured(&app.store, "get_evidence", || Ok(json!({"ok": true}))).unwrap();
    let diag = diagnostics(
        &app.store,
        DiagnosticsRequest {
            format: "json".into(),
        },
    )
    .unwrap();
    assert_eq!(diag["metrics"]["attempts"], 1);
}

#[test]
fn semantic_search_cached_and_hybrid_rrf() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("sem.sqlite3");
    let model_path = dir.path().join("model.json");
    std::fs::write(
        &model_path,
        serde_json::to_string(&json!({
            "name": "synth-sem",
            "revision": "1",
            "vectors": {
                "budget": [1.0, 0.0],
                "revenue": [0.9, 0.1],
                "minutes": [0.0, 1.0]
            },
            "translations": {}
        }))
        .unwrap(),
    )
    .unwrap();
    let mut s = fixture_settings(db);
    s.semantic_model = Some(model_path);
    let store = Store::open(None, s).unwrap();
    store
        .save(
            "abcdefghijk",
            vec![
                Segment {
                    start: 0.0,
                    end: 3.0,
                    text: "Quarterly budget review".into(),
                    speaker: None,
                    confidence: None,
                    language: None,
                },
                Segment {
                    start: 3.0,
                    end: 6.0,
                    text: "Meeting minutes only".into(),
                    speaker: None,
                    confidence: None,
                    language: None,
                },
            ],
            Provenance::new("synthetic"),
            &[Chapter {
                start: 0.0,
                title: "Start".into(),
            }],
            false,
            false,
        )
        .unwrap();

    let res = semantic_search(
        &store,
        SemanticRequest {
            query: "revenue".into(),
            mode: "hybrid".into(),
            translate_to: None,
            rerank: true,
            video: None,
            source_id: None,
            language: None,
            candidate_limit: 50,
            limit: 5,
        },
    )
    .unwrap();
    assert_eq!(res["items"].as_array().unwrap().len(), 2);
    assert_eq!(res["items"][0]["evidence"]["start"], 0.0);
}

#[test]
fn mcp_tool_dispatch_and_parsers_glued_cues() {
    let glued = b"0:000 secondsIntro\n0:033 secondsPrim\xc4\x83rie test\n1:091 minute, 9 secondsDone\n";
    let (segs, _) = parse_document(glued, Format::Txt, 100, None).unwrap();
    assert_eq!(segs.len(), 3);
    assert_eq!(segs[1].start, 3.0);
    assert_eq!(segs[1].text, "Primărie test");
    assert_eq!(segs[2].start, 69.0);

    let dir = TempDir::new().unwrap();
    let app = Investigator::new(fixture_settings(dir.path().join("t.sqlite3"))).unwrap();
    let res = call_tool(
        &app,
        None,
        "discover",
        json!({"query": "revenue"}).as_object().unwrap(),
    );
    assert_eq!(res["isError"], false);
    assert_eq!(res["structuredContent"]["videos"][0]["video_id"], "abcdefghijk");

    // Verify search exact vs romanian vs substring directly
    app.store
        .save("abcdefghijk", segs, Provenance::new("glued"), &[], false, false)
        .unwrap();
    let hits = app
        .store
        .search(
            "primarie",
            &SearchOptions {
                word_mode: WordMode::Romanian,
                accent_insensitive: true,
                ..Default::default()
            },
            10,
            0,
        )
        .unwrap();
    assert_eq!(hits.len(), 1);
}

#[test]
fn raw_panel_fixtures_match_python_goldens() {
    // Goldens come from the Python parser (scripts/raw_panel_fixtures.py); Rust must match them exactly.
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/raw_panel");
    let mut checked = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("txt") {
            continue;
        }
        let golden: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path.with_extension("expected.json")).unwrap()).unwrap();
        let want_segs: Vec<Segment> = serde_json::from_value(golden["segments"].clone()).unwrap();
        let want_chapters: Vec<Chapter> = serde_json::from_value(golden["chapters"].clone()).unwrap();
        let (segs, chapters) = parse_document(&std::fs::read(&path).unwrap(), Format::Txt, 100_000, None)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        assert_eq!(segs, want_segs, "{}", path.display());
        assert_eq!(chapters, want_chapters, "{}", path.display());
        checked += 1;
    }
    assert!(checked >= 2);
}

#[test]
fn glued_singular_label_keeps_leading_s_in_text() {
    let raw = "Transcript\n2:59\nsoucieux de\n3:013 minutes, 1 secondson image. la suite\n3:10 fin\n";
    let (segs, _) = parse_document(raw.as_bytes(), Format::Txt, 100, None).unwrap();
    let texts: Vec<_> = segs.iter().map(|s| (s.start, s.end, s.text.as_str())).collect();
    assert_eq!(
        texts,
        vec![(179.0, 181.0, "soucieux de"), (181.0, 190.0, "son image. la suite"), (190.0, 191.0, "fin")]
    );
    let short = b"0:011 secondsoup is hot\n0:022 secondsSoup\n0:033 secondsSoup again\n";
    let (segs, _) = parse_document(short, Format::Txt, 100, None).unwrap();
    assert_eq!(segs[0].text, "soup is hot");
    // A zero-padded or wrong count is not the spoken label for this timestamp.
    let (segs, _) = parse_document(b"0:01 01 second\n0:05 x\n", Format::Txt, 100, None).unwrap();
    assert_eq!(segs[0].text, "01 second");
}

fn retest_app(dir: &TempDir, text: youtube_investigator::config::TextContentMode) -> Investigator {
    let mut settings = fixture_settings(dir.path().join("retest.sqlite3"));
    settings.mcp_text_content = text;
    let app = Investigator::new(settings).unwrap();
    let segs = vec![
        Segment { start: 0.0, end: 3.0, text: "Bugetul primăriei și \"asistenți\"".into(), speaker: None, confidence: None, language: None },
        Segment { start: 3.0, end: 6.0, text: "Primarii discută despre AI".into(), speaker: None, confidence: None, language: None },
        Segment { start: 6.0, end: 9.0, text: "J'ai un avis sur ai et primarie".into(), speaker: None, confidence: None, language: None },
    ];
    app.store
        .save("abcdefghijk", segs, Provenance::new("Synthetic Romanian"), &[], false, false)
        .unwrap();
    app
}

fn tool(app: &Investigator, name: &str, args: serde_json::Value) -> serde_json::Value {
    call_tool(app, None, name, args.as_object().unwrap())
}

fn error_text(reply: &serde_json::Value) -> String {
    assert_eq!(reply["isError"], true, "{reply}");
    reply["content"][0]["text"].as_str().unwrap().to_string()
}

#[test]
fn validation_errors_name_the_field_range_and_choices() {
    use youtube_investigator::config::TextContentMode;
    let dir = TempDir::new().unwrap();
    let app = retest_app(&dir, TextContentMode::Compact);
    let search = json!({"query": "primarie"});
    let cases = [
        ("investigate", json!({"request": {"search": search, "steps": 0}}), "steps must be between 1 and 20"),
        ("investigate", json!({"request": {"search": search, "max_videos": 101}}), "max_videos must be between 1 and 100"),
        ("investigate", json!({"request": {"run_id": "nope"}}), "Invalid run_id: expected 32 lowercase hex"),
        ("research_results", json!({"request": {"set_id": "deadbeef"}}), "Invalid set_id: expected 32 lowercase hex"),
        ("monitor", json!({"request": {"action": "list"}}), "expected one of create, status, tick, stop"),
        ("monitor", json!({"request": {"action": "create", "query": "x", "interval_seconds": 5}}), "interval_seconds must be between 60 and 604800"),
        ("start_investigation", json!({"queries": ["x"], "page_size": 0}), "page_size must be between 1 and 50"),
        ("start_investigation", json!({}), "Missing required parameter 'queries'"),
        ("research_results", json!({"query": "x"}), "pass fields inside {\"request\": {...}}"),
        ("coordinate", json!({"request": {"action": "create", "title": "t", "priority": 10}}), "priority must be between 0 and 9"),
        ("get_evidence", json!({"evidence_id": "nope"}), "Invalid evidence_id: expected source_id:ordinal"),
        ("research_results", json!({"request": {"set_id": "0123456789abcdef0123456789abcdef", "operation": "minus"}}), "request.operation: unknown variant `minus`"),
        ("investigate", json!({"request": {"search": {"query": "x", "match": "some"}}}), "request.search.match: unknown variant `some`"),
        ("ingest_transcript", json!({"video": "abcdefghijk", "origin": "x", "segments": [{"start": 0, "end": 1, "text": "a"}, {"start": "two", "end": 3, "text": "b"}]}), "segments[1].start: invalid type"),
        ("analyze", json!({"request": {"evidence_ids": [format!("{}:1", "a".repeat(64))], "entities": [{"name": "X", "kind": "planet"}]}}), "expected one of person, organization, place, legislation, other"),
        ("export_evidence", json!({"request": {"confirm": true, "evidence_ids": [format!("{}:1", "a".repeat(64))], "format": "pdf"}}), "expected one of json, jsonl, csv, markdown, html, graphml, bundle"),
        ("coordinate", json!({"request": {"action": "explode"}}), "expected one of create, claim, heartbeat"),
        ("audit_citations", json!({"request": {"claims": [{"text": "t", "citations": [{"evidence_id": "zz"}]}]}}), "Invalid evidence_id: expected source_id:ordinal"),
    ];
    for (name, args, want) in cases {
        let text = error_text(&tool(&app, name, args.clone()));
        assert!(text.contains(want), "{name} {args}: {text}");
    }
    // start_investigation also accepts the {"request": {...}} envelope used by its siblings.
    let wrapped = tool(&app, "start_investigation", json!({"request": {"queries": ["revenue"]}}));
    assert_eq!(wrapped["isError"], false, "{wrapped}");
    assert_eq!(wrapped["structuredContent"]["queries"][0]["filters"]["query"], "revenue");
}

#[test]
fn romanian_is_accent_sensitive_by_default_and_list_sources_summary() {
    use youtube_investigator::config::TextContentMode;
    let dir = TempDir::new().unwrap();
    let app = retest_app(&dir, TextContentMode::Compact);
    let count = |args: serde_json::Value| {
        tool(&app, "find_evidence", args)["structuredContent"]["result"].as_array().unwrap().len()
    };
    assert_eq!(count(json!({"query": "primărie", "word_mode": "romanian"})), 1);
    assert_eq!(count(json!({"query": "primarie", "word_mode": "romanian"})), 1);
    assert_eq!(count(json!({"query": "primărie", "word_mode": "romanian", "accent_insensitive": false})), 1);
    assert_eq!(count(json!({"query": "primărie", "word_mode": "romanian", "accent_insensitive": true})), 3);

    let slim = tool(&app, "list_sources", json!({"view": "summary"}));
    let row = slim["structuredContent"]["result"][0].as_object().unwrap();
    let keys: Vec<&str> = row.keys().map(String::as_str).collect();
    assert_eq!(keys, ["source_id", "video_id", "title", "channel", "language", "languages", "segments"]);
    assert_eq!(row["segments"], 3);
    assert!(error_text(&tool(&app, "list_sources", json!({"view": "slim"}))).contains("full or summary"));
}

#[test]
fn text_content_compact_default_and_pretty_per_item() {
    use youtube_investigator::config::TextContentMode;
    assert_eq!(Settings::default().mcp_text_content, TextContentMode::Compact);
    let dir = TempDir::new().unwrap();
    let compact = retest_app(&dir, TextContentMode::Compact);
    let reply = tool(&compact, "find_evidence", json!({"query": "primărie", "word_mode": "romanian"}));
    let blocks = reply["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 1);
    let text = blocks[0]["text"].as_str().unwrap();
    assert!(!text.contains('\n'));
    assert_eq!(serde_json::from_str::<serde_json::Value>(text).unwrap(), reply["structuredContent"]);

    let dir = TempDir::new().unwrap();
    let pretty = retest_app(&dir, TextContentMode::Pretty);
    let reply = tool(&pretty, "find_evidence", json!({"query": "primărie", "word_mode": "romanian"}));
    let rows = reply["structuredContent"]["result"].as_array().unwrap();
    let blocks = reply["content"].as_array().unwrap();
    assert_eq!(blocks.len(), rows.len());
    for (block, row) in blocks.iter().zip(rows) {
        let text = block["text"].as_str().unwrap();
        assert_eq!(text, serde_json::to_string_pretty(row).unwrap());
    }
    let empty = tool(&pretty, "find_evidence", json!({"query": "zzzzzz"}));
    assert_eq!(empty["content"], json!([]));
    let single = tool(&pretty, "list_sources", json!({"view": "summary"}));
    assert_eq!(single["content"].as_array().unwrap().len(), 1);
}

#[test]
fn exports_audit_and_diagnostics_match_python_formatting() {
    use youtube_investigator::config::TextContentMode;
    let dir = TempDir::new().unwrap();
    let app = retest_app(&dir, TextContentMode::Compact);
    let sid = tool(&app, "list_sources", json!({"view": "summary"}))["structuredContent"]["result"][0]["source_id"]
        .as_str()
        .unwrap()
        .to_string();
    let ids = json!([format!("{sid}:1"), format!("{sid}:2")]);
    let export = |format: &str| {
        let reply = tool(&app, "export_evidence", json!({"request": {"evidence_ids": ids, "confirm": true, "format": format}}));
        reply["structuredContent"]["content"].as_str().unwrap().to_string()
    };
    let csv = export("csv");
    assert!(csv.contains("\r\n") && !csv.replace("\r\n", "").contains('\n'), "{csv:?}");
    let markdown = export("markdown");
    assert!(markdown.contains(&format!("{sid}:1 (0.0–3.0 s)")), "{markdown}");
    assert!(export("html").contains("(3.0–6.0 s)"));
    let graphml = export("graphml");
    assert!(!graphml.contains("&quot;"), "ElementTree escapes only & < > in text");
    assert!(graphml.contains(r#"{"acquisition": null, "added": "#), "json.dumps default separators: {graphml}");
    assert!(graphml.contains(r#"prim\u0103riei \u0219i \"asisten\u021bi\""#), "ensure_ascii escapes");

    // dict(Counter(...)) order: statuses in first-seen claim order, stable across runs.
    let audit = tool(&app, "audit_citations", json!({"request": {"claims": [
        {"text": "gone", "citations": [{"evidence_id": format!("{sid}:99")}]},
        {"text": "quoted", "citations": [{"evidence_id": format!("{sid}:1"), "quote": "Bugetul"}]},
        {"text": "plain", "citations": [{"evidence_id": format!("{sid}:2")}]},
        {"text": "gone again", "citations": [{"evidence_id": format!("{sid}:98")}]},
    ]}}));
    let counts = audit["structuredContent"]["counts"].as_object().unwrap();
    let keys: Vec<&str> = counts.keys().map(String::as_str).collect();
    assert_eq!(keys, ["unavailable", "quote_matched", "unverifiable"]);
    assert_eq!(counts["unavailable"], 2);
    let top: Vec<&str> = audit["structuredContent"].as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(top, ["claims", "counts", "verification_status", "claim_support"]);

    let diag = tool(&app, "diagnostics", json!({"request": {"format": "prometheus"}}));
    let content = diag["structuredContent"]["content"].as_str().unwrap();
    assert!(content.contains("youtube_investigator_latency_max_ms 0\n"), "{content}");
    assert!(content.contains("youtube_investigator_latency_mean_ms 0.0\n"), "{content}");
}
