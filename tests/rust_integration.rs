//! Native Rust integration tests covering schema initialization, rollback,
//! source digests, native SQLite UDFs, parsers, analysis, semantic search,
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
fn all_44_tools_advertised_and_end_to_end_workspace_flow() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("ws.sqlite3");
    let mut s = fixture_settings(db);
    s.import_root = Some(dir.path().to_path_buf());
    let app = Investigator::new(s).unwrap();

    let tools = list_tools(None);
    assert_eq!(tools.len(), 49);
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
            fuzzy: false,
            evidence_ids: None,
            set_id: None,
            operation: None,
            other_id: None,
            video: None,
            videos: None,
            source_id: None,
            source_ids: None,
            channel: None,
            language: None,
            speakers: None,
            version: None,
            modality: None,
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
                include_provenance: false,
                include_notes: false,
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
                    accent_insensitive: None,
                    time: None,
                    sha256: None,
                }],
            }],
            accent_insensitive: false,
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
    assert_eq!(maint["backup"]["schema"], 18);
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
        "search_videos",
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
fn raw_panel_fixtures_match_expected_segments() {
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
        tool(&app, "find_evidence", args)["structuredContent"]["items"]
            .as_array()
            .unwrap()
            .len()
    };
    assert_eq!(count(json!({"query": "primărie", "word_mode": "romanian"})), 1);
    assert_eq!(count(json!({"query": "primarie", "word_mode": "romanian"})), 1);
    assert_eq!(count(json!({"query": "primărie", "word_mode": "romanian", "accent_insensitive": false})), 1);
    assert_eq!(count(json!({"query": "primărie", "word_mode": "romanian", "accent_insensitive": true})), 3);

    let slim = tool(&app, "list_sources", json!({"view": "summary"}));
    assert_eq!(slim["structuredContent"]["total"], 1);
    assert_eq!(slim["structuredContent"]["next_offset"], serde_json::Value::Null);
    let row = slim["structuredContent"]["result"][0].as_object().unwrap();
    let keys: Vec<&str> = row.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "source_id",
            "video_id",
            "title",
            "channel",
            "language",
            "languages",
            "segments",
            "added_at",
            "last_end"
        ]
    );
    assert_eq!(row["segments"], 3);
    assert_eq!(row["last_end"], 9.0);
    assert!(error_text(&tool(&app, "list_sources", json!({"view": "slim"}))).contains("full or summary"));
}

#[test]
fn text_content_mirrors_structured_content() {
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
    let empty = tool(&pretty, "find_evidence", json!({"query": "zzzzzz"}));
    for response in [reply, empty] {
        let expected = serde_json::to_string_pretty(&response["structuredContent"]).unwrap();
        assert_eq!(response["content"], json!([{"type":"text","text":expected}]));
    }
}

#[test]
fn exports_audit_and_diagnostics_have_stable_formatting() {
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
    assert!(!graphml.contains("&quot;"), "XML text escapes only & < > in text");
    assert!(graphml.contains(r#"{"acquisition": null, "added": "#), "sorted keys and spaced separators: {graphml}");
    assert!(graphml.contains(r#"prim\u0103riei \u0219i \"asisten\u021bi\""#), "ensure_ascii escapes");

    // Statuses in first-seen claim order, stable across runs.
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

#[test]
fn unknown_arguments_are_rejected_across_all_tools_and_raw_text_ingests() {
    use youtube_investigator::config::TextContentMode;
    let dir = TempDir::new().unwrap();
    let mut settings = fixture_settings(dir.path().join("p0.sqlite3"));
    settings.import_root = None;
    settings.mcp_text_content = TextContentMode::Compact;
    let app = Investigator::new(settings).unwrap();

    // P0.1: Reject unknown top-level arguments on all non-wrapped tools and schema-sync check.
    let tools = list_tools(None);
    for t in &tools {
        let name = t["name"].as_str().unwrap();
        let reply = tool(&app, name, json!({"unexpected_param_xyz": 1}));
        let err = error_text(&reply);
        if t["inputSchema"]["properties"].get("request").is_some() {
            assert!(
                err.contains("Missing required object parameter") || err.contains("Unknown parameter"),
                "{name}: {err}"
            );
            let with_extra = tool(&app, name, json!({"request": {}, "unexpected_param_xyz": 1}));
            assert!(
                error_text(&with_extra).contains("Unknown parameter 'unexpected_param_xyz'"),
                "{name}: {with_extra}"
            );
        } else {
            assert!(
                err.contains("Unknown parameter 'unexpected_param_xyz'"),
                "{name}: {err}"
            );
        }
    }
    assert!(error_text(&tool(
        &app,
        "find_evidence",
        json!({"query": "Nvidia", "bogus": true})
    ))
    .contains("Unknown parameter 'bogus'"));

    // P0.2: ingest_transcript raw_text works without IMPORT_ROOT and matches file ingestion hash.
    let panel = "In this video\n\n\nChapters\n\n0:00\nNvidia chips arrived.\n0:05\nEnd cue.\n";
    let res = tool(
        &app,
        "ingest_transcript",
        json!({"video": "abcdefghijk", "origin": "Panel paste", "raw_text": panel}),
    );
    assert_eq!(res["isError"], false, "{res}");
    let sid_raw = res["structuredContent"]["source_id"].as_str().unwrap().to_string();
    assert_eq!(res["structuredContent"]["segments"], 2);

    // Mutually exclusive raw_text | segments checks
    assert!(error_text(&tool(
        &app,
        "ingest_transcript",
        json!({"video": "abcdefghijk", "origin": "x"})
    ))
    .contains("Supply exactly one of raw_text or segments"));
    assert!(error_text(&tool(
        &app,
        "ingest_transcript",
        json!({
            "video": "abcdefghijk",
            "origin": "x",
            "raw_text": panel,
            "segments": [{"start": 0, "end": 1, "text": "hi"}]
        })
    ))
    .contains("Supply exactly one of raw_text or segments"));

    // SRT and VTT through raw_text
    let srt = "1\n00:00:00,000 --> 00:00:02,000\nSRT raw cue\n";
    let srt_res = tool(
        &app,
        "ingest_transcript",
        json!({"video": "abcdefghijk", "origin": "SRT paste", "raw_text": srt}),
    );
    assert_eq!(srt_res["isError"], false, "{srt_res}");
    let vtt = "WEBVTT\n\n00:00:00.000 --> 00:00:02.000\nVTT raw cue\n";
    let vtt_res = tool(
        &app,
        "ingest_transcript",
        json!({"video": "abcdefghijk", "origin": "VTT paste", "raw_text": vtt}),
    );
    assert_eq!(vtt_res["isError"], false, "{vtt_res}");

    // Verify identical file import yields byte-identical source_id.
    let dir2 = TempDir::new().unwrap();
    let mut s2 = fixture_settings(dir2.path().join("file.sqlite3"));
    s2.import_root = Some(dir2.path().to_path_buf());
    std::fs::write(dir2.path().join("panel.txt"), panel).unwrap();
    let app2 = Investigator::new(s2).unwrap();
    let file_receipt = app2
        .ingest(
            "abcdefghijk",
            "Panel paste",
            IngestArgs {
                file: Some("panel.txt"),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(file_receipt.source_id, sid_raw);
}

#[test]
fn parser_chapters_headers_warnings_and_line_numbered_errors() {
    // P1.3: Standalone "Chapters" panel heading is skipped.
    let panel = "In this video\n\n\nChapters\n\n0:00\nFirst cue\n0:05\nSecond cue\n";
    let (segs, chs) = parse_document(panel.as_bytes(), Format::Txt, 100, None).unwrap();
    assert_eq!(segs.len(), 2);
    assert!(chs.is_empty());

    // P1.4: Consecutive chapter headings with no cues drop empty chapter with warning.
    let dir = TempDir::new().unwrap();
    let app = Investigator::new(fixture_settings(dir.path().join("ch.sqlite3"))).unwrap();
    let consec = "Chapter 1: Intro\nChapter 2: Clean test\n0:23\nHello world\n0:30\nDone\nChapter 3: Trailing empty\n";
    let receipt = app
        .ingest(
            "abcdefghijk",
            "Consecutive chapters",
            IngestArgs {
                raw_text: Some(consec),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(receipt.segments, 2);
    assert_eq!(receipt.warnings.len(), 2, "{:?}", receipt.warnings);
    assert!(receipt.warnings[0].contains("Intro"));
    assert!(receipt.warnings[1].contains("Trailing empty"));
    let src = app.sources.inspect(&receipt.source_id).unwrap();
    assert_eq!(
        src.chapters,
        vec![Chapter {
            start: 23.0,
            title: "Clean test".into()
        }]
    );

    // P1.5: Parse errors include 1-based line number and snippet <= 120 chars.
    let long_bad = format!("0:00\nFirst\n0:05\n{}\n0:02\nBackwards", "x".repeat(200));
    let err = parse_document(long_bad.as_bytes(), Format::Txt, 100, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("line 5:"), "{err}");
    let unparsed = format!("Unknown header {}\n0:00 bad\n0:05 bad\n0:10 {}\n", "q".repeat(180), "z".repeat(180));
    let err_unparsed = parse_document(unparsed.as_bytes(), Format::Txt, 100, None)
        .unwrap_err()
        .to_string();
    assert!(err_unparsed.contains("line 1:"), "{err_unparsed}");
    let u_start = err_unparsed.find("line 1: \"").unwrap() + "line 1: \"".len();
    let u_snip = err_unparsed[u_start..].strip_suffix("\")").unwrap();
    assert!(u_snip.chars().count() <= 120, "len={}", u_snip.chars().count());
    let bad_srt = format!("1\n00:00:01,000 --> bad {}\nHi\n", "y".repeat(200));
    let err_srt = parse_document(bad_srt.as_bytes(), Format::Srt, 100, None)
        .unwrap_err()
        .to_string();
    assert!(err_srt.contains("line 2:"), "{err_srt}");
    let snippet_start = err_srt.find("line 2: \"").unwrap() + "line 2: \"".len();
    let snippet = err_srt[snippet_start..].strip_suffix("\")").unwrap();
    assert!(snippet.chars().count() <= 120, "len={}", snippet.chars().count());

    let bad_json = "{\n  \"segments\": [\n    {\"start\": }\n  ]\n}";
    let err_json = parse_document(bad_json.as_bytes(), Format::Json, 100, None)
        .unwrap_err()
        .to_string();
    assert!(err_json.contains("line 3:"), "{err_json}");
}

#[test]
fn compact_find_evidence_get_context_get_transcript_and_multi_source_filters() {
    use youtube_investigator::config::TextContentMode;
    let dir = TempDir::new().unwrap();
    let mut settings = fixture_settings(dir.path().join("compact.sqlite3"));
    settings.mcp_text_content = TextContentMode::Compact;
    let app = Investigator::new(settings).unwrap();

    // Ingest 9 videos; put 40 matching segments across them.
    let mut sids = Vec::new();
    let mut vids = Vec::new();
    for i in 0..9 {
        let vid = format!("vid0000000{i}");
        let mut segs = Vec::new();
        for j in 0..5 {
            let start = (j * 5) as f64;
            segs.push(Segment {
                start,
                end: start + 4.0,
                text: format!("Nvidia chip announcement segment {i}-{j} in briefing."),
                speaker: None,
                confidence: None,
                language: Some("en".into()),
            });
        }
        let r = app
            .ingest(
                &vid,
                "Multi-video corpus",
                IngestArgs {
                    segments: Some(segs),
                    ..Default::default()
                },
            )
            .unwrap();
        vids.push(vid);
        sids.push(r.source_id);
    }

    // P1.6: 40-hit find_evidence compact < 10 KB, standard/full supported
    let compact = tool(
        &app,
        "find_evidence",
        json!({"query": "Nvidia", "limit": 40}),
    );
    assert_eq!(compact["isError"], false, "{compact}");
    assert_eq!(compact["structuredContent"]["format"], "compact");
    assert_eq!(compact["structuredContent"]["items"].as_array().unwrap().len(), 40);
    let compact_bytes = serde_json::to_vec(&compact["structuredContent"]).unwrap().len();
    assert!(compact_bytes < 10_240, "compact_bytes={compact_bytes}");

    let standard = tool(
        &app,
        "find_evidence",
        json!({"query": "Nvidia", "limit": 5, "format": "standard"}),
    );
    assert_eq!(standard["structuredContent"]["format"], "standard");
    assert!(standard["structuredContent"]["items"][0]["timestamp_url"].is_string());

    let full = tool(
        &app,
        "find_evidence",
        json!({"query": "Nvidia", "limit": 5, "format": "full"}),
    );
    assert_eq!(full["structuredContent"]["format"], "full");
    assert!(full["structuredContent"]["items"][0]["origin"].is_string());

    let ctx = tool(
        &app,
        "get_context",
        json!({"source_id": sids[0], "start": 0.0, "end": 12.0}),
    );
    assert_eq!(ctx["structuredContent"]["format"], "compact");
    assert_eq!(ctx["structuredContent"]["items"].as_array().unwrap().len(), 3);

    let tr = tool(
        &app,
        "get_transcript",
        json!({"source_id": sids[0]}),
    );
    assert_eq!(tr["structuredContent"]["format"], "compact");
    assert_eq!(tr["structuredContent"]["items"].as_array().unwrap().len(), 5);

    // P1.7: multi-source filters source_ids[] and videos[] on find_evidence and research_results
    let by_sids = tool(
        &app,
        "find_evidence",
        json!({"query": "Nvidia", "source_ids": [sids[0], sids[1]], "limit": 50}),
    );
    assert_eq!(by_sids["structuredContent"]["sources"].as_array().unwrap().len(), 2);
    assert_eq!(by_sids["structuredContent"]["items"].as_array().unwrap().len(), 10);

    let by_vids = tool(
        &app,
        "find_evidence",
        json!({"query": "Nvidia", "videos": [vids[2], vids[3], vids[4]], "limit": 50}),
    );
    assert_eq!(by_vids["structuredContent"]["videos"].as_array().unwrap().len(), 3);
    assert_eq!(by_vids["structuredContent"]["items"].as_array().unwrap().len(), 15);

    let rr_sids = tool(
        &app,
        "research_results",
        json!({"request": {"query": "Nvidia", "source_ids": [sids[0], sids[2]], "limit": 50}}),
    );
    assert_eq!(rr_sids["structuredContent"]["total"], 10);

    let rr_vids = tool(
        &app,
        "research_results",
        json!({"request": {"query": "Nvidia", "videos": [vids[5], vids[6]], "sort": "time", "limit": 50}}),
    );
    assert_eq!(rr_vids["structuredContent"]["total"], 10);
}

#[test]
fn search_totals_case_sensitive_alternatives_and_fuzzy_matching() {
    use youtube_investigator::config::TextContentMode;
    let dir = TempDir::new().unwrap();
    let mut settings = fixture_settings(dir.path().join("search_plus.sqlite3"));
    settings.mcp_text_content = TextContentMode::Compact;
    let app = Investigator::new(settings).unwrap();

    // P2.10: >100 matching segments reports true total (135) instead of capped 100.
    let mut many = Vec::new();
    for i in 0..135 {
        let st = i as f64;
        many.push(Segment {
            start: st,
            end: st + 0.5,
            text: format!("Budget item number {i}"),
            speaker: None,
            confidence: None,
            language: None,
        });
    }
    app.ingest(
        "many0000001",
        "Many cues",
        IngestArgs {
            segments: Some(many),
            ..Default::default()
        },
    )
    .unwrap();
    let rr_fast = tool(
        &app,
        "research_results",
        json!({"request": {"query": "Budget", "limit": 20}}),
    );
    assert_eq!(rr_fast["structuredContent"]["total"], 135);
    assert_eq!(rr_fast["structuredContent"]["truncated"], true);
    assert_eq!(rr_fast["structuredContent"]["next_offset"], 20);

    let rr_end = tool(
        &app,
        "research_results",
        json!({"request": {"query": "Budget", "limit": 20, "offset": 80}}),
    );
    assert_eq!(rr_end["structuredContent"]["total"], 135);
    assert_eq!(rr_end["structuredContent"]["truncated"], true);
    assert_eq!(rr_end["structuredContent"]["partial"], true);
    assert_eq!(rr_end["structuredContent"]["next_offset"], serde_json::Value::Null);

    let rr_slow = tool(
        &app,
        "research_results",
        json!({"request": {"query": "Budget", "sort": "time", "limit": 20}}),
    );
    assert_eq!(rr_slow["structuredContent"]["total"], 135);
    assert_eq!(rr_slow["structuredContent"]["truncated"], true);

    // P2.15 + P3.18: Per-term case sensitivity & Fuzzy ASR variants
    let segs = vec![
        Segment { start: 0.0, end: 2.0, text: "Serviciul Român de Informații".into(), speaker: None, confidence: None, language: None },
        Segment { start: 2.0, end: 4.0, text: "Raport SRI despre buget".into(), speaker: None, confidence: None, language: None },
        Segment { start: 4.0, end: 6.0, text: "El a sri ceva gresit".into(), speaker: None, confidence: None, language: None },
        Segment { start: 6.0, end: 8.0, text: "Modelul Deep Seek rulează local".into(), speaker: None, confidence: None, language: None },
        Segment { start: 8.0, end: 10.0, text: "ASR a scris DeepC aici".into(), speaker: None, confidence: None, language: None },
        Segment { start: 10.0, end: 12.0, text: "Nicușordan a comentat bugetul".into(), speaker: None, confidence: None, language: None },
        Segment { start: 12.0, end: 14.0, text: "Nicusordan fara diacritice".into(), speaker: None, confidence: None, language: None },
        Segment { start: 14.0, end: 16.0, text: "Unrelated debate deeply".into(), speaker: None, confidence: None, language: None },
    ];
    let r2 = app
        .ingest(
            "fuzzy000001",
            "ASR variants",
            IngestArgs {
                segments: Some(segs),
                ..Default::default()
            },
        )
        .unwrap();

    let per_term = tool(
        &app,
        "find_evidence",
        json!({
            "query": "Serviciul Român",
            "source_id": r2.source_id,
            "match": "any",
            "alternatives": [{"term": "SRI", "case_sensitive": true}]
        }),
    );
    assert_eq!(per_term["isError"], false, "{per_term}");
    assert_eq!(per_term["structuredContent"]["items"].as_array().unwrap().len(), 2);
    assert!(per_term["structuredContent"].get("warnings").is_none());

    // Also test per-term case_sensitive alternative via research_results across word modes.
    for wm in ["exact", "prefix", "romanian", "substring"] {
        let rr_alt = tool(
            &app,
            "research_results",
            json!({
                "request": {
                    "query": "Serviciul Român",
                    "source_id": r2.source_id,
                    "match": "any",
                    "word_mode": wm,
                    "alternatives": [{"term": "SRI", "case_sensitive": true}]
                }
            }),
        );
        assert_eq!(rr_alt["isError"], false, "{wm}: {rr_alt}");
        assert_eq!(rr_alt["structuredContent"]["total"], 2, "{wm}: {rr_alt}");
        assert!(rr_alt["structuredContent"].get("warnings").is_none(), "{wm}");
    }

    let fuzzy_ds_off = tool(
        &app,
        "find_evidence",
        json!({"query": "Deepseek", "source_id": r2.source_id, "fuzzy": false}),
    );
    assert_eq!(fuzzy_ds_off["structuredContent"]["items"].as_array().unwrap().len(), 0);

    let fuzzy_nd_off = tool(
        &app,
        "find_evidence",
        json!({"query": "Nicușor Dan", "source_id": r2.source_id, "fuzzy": false}),
    );
    assert_eq!(fuzzy_nd_off["structuredContent"]["items"].as_array().unwrap().len(), 0);

    let fuzzy_ds = tool(
        &app,
        "find_evidence",
        json!({"query": "Deepseek", "source_id": r2.source_id, "fuzzy": true}),
    );
    assert_eq!(fuzzy_ds["isError"], false, "{fuzzy_ds}");
    let ds_items = fuzzy_ds["structuredContent"]["items"].as_array().unwrap();
    assert_eq!(ds_items.len(), 2, "{fuzzy_ds}");

    let fuzzy_deep_seek = tool(
        &app,
        "find_evidence",
        json!({"query": "Deep Seek", "source_id": r2.source_id, "fuzzy": true}),
    );
    assert_eq!(fuzzy_deep_seek["structuredContent"]["items"].as_array().unwrap().len(), 2);

    let fuzzy_nd = tool(
        &app,
        "find_evidence",
        json!({"query": "Nicușor Dan", "source_id": r2.source_id, "fuzzy": true}),
    );
    assert_eq!(fuzzy_nd["isError"], false, "{fuzzy_nd}");
    assert_eq!(fuzzy_nd["structuredContent"]["items"].as_array().unwrap().len(), 2);

    let rr_fuzzy = tool(
        &app,
        "research_results",
        json!({"request": {"query": "Nicușor Dan", "source_id": r2.source_id, "fuzzy": true}}),
    );
    assert_eq!(rr_fuzzy["structuredContent"]["total"], 2);

    let r3 = app
        .ingest(
            "fuzzy000003",
            "ASR reverse variants",
            IngestArgs {
                segments: Some(vec![
                    Segment { start: 0.0, end: 2.0, text: "Forma Deep C apare aici.".into(), speaker: None, confidence: None, language: None },
                    Segment { start: 2.0, end: 4.0, text: "Intervenția lui Nicușor Dan despre proiect.".into(), speaker: None, confidence: None, language: None },
                ]),
                ..Default::default()
            },
        )
        .unwrap();
    let fuzzy_deep_c = tool(
        &app,
        "find_evidence",
        json!({"query": "Deepseek", "source_id": r3.source_id, "fuzzy": true}),
    );
    assert_eq!(fuzzy_deep_c["structuredContent"]["items"].as_array().unwrap().len(), 1);
    let fuzzy_nd_rev = tool(
        &app,
        "find_evidence",
        json!({"query": "Nicușordan", "source_id": r3.source_id, "fuzzy": true}),
    );
    assert_eq!(fuzzy_nd_rev["structuredContent"]["items"].as_array().unwrap().len(), 1);
}

#[test]
fn analyze_compact_dedup_exact_casefold_audit_findings_sources_investigations_exports() {
    use youtube_investigator::config::TextContentMode;
    let dir = TempDir::new().unwrap();
    let mut settings = fixture_settings(dir.path().join("p2_p3.sqlite3"));
    settings.mcp_text_content = TextContentMode::Compact;
    let app = Investigator::new(settings).unwrap();

    // P2.9 + P3.17: analyze compact + repeated_quotes exact_casefold
    let mut segs = Vec::new();
    segs.push(Segment {
        start: 0.0,
        end: 3.0,
        text: "Declarația lui Nicușor Dan despre buget.".into(),
        speaker: None,
        confidence: None,
        language: None,
    });
    segs.push(Segment {
        start: 3.0,
        end: 6.0,
        text: "declarația lui nicușor dan despre buget.".into(),
        speaker: None,
        confidence: None,
        language: None,
    });
    for i in 2..10 {
        let st = (i * 3) as f64;
        segs.push(Segment {
            start: st,
            end: st + 2.0,
            text: format!("Pasaj fără entități {i}."),
            speaker: None,
            confidence: None,
            language: None,
        });
    }
    let rec = app
        .ingest(
            "abcdefghijk",
            "Analyze test",
            IngestArgs {
                segments: Some(segs),
                published_at: Some("2025-05-01T10:00:00Z".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let eids: Vec<String> = (1..=10).map(|i| format!("{}:{i}", rec.source_id)).collect();
    let an = tool(
        &app,
        "analyze",
        json!({
            "request": {
                "evidence_ids": eids,
                "entities": [{"name": "Nicușor Dan", "kind": "person", "aliases": ["Nicușor"]}],
                "format": "compact"
            }
        }),
    );
    assert_eq!(an["isError"], false, "{an}");
    let sc = &an["structuredContent"];
    assert!(sc.get("timeline").is_none(), "publication-only timeline should be omitted: {sc}");
    let claims = sc["claims"].as_array().unwrap();
    assert_eq!(claims.len(), 2, "claims without mentions should be omitted");
    assert_eq!(claims[0]["evidence_id"], "0:1");
    assert_eq!(claims[0]["mentions"].as_array().unwrap().len(), 1, "same-offset alias should be deduped");
    assert_eq!(claims[0]["mentions"][0]["text"], "Nicușor Dan");
    let repeats = sc["repeated_quotes"].as_array().unwrap();
    assert_eq!(repeats[0]["kind"], "exact_casefold");

    // 96-citation set in analyze compact stays well under 16 KB when passages don't duplicate/conflict.
    let subjects = [
        "ministerul energiei electrice",
        "consiliul județean local",
        "administrația drumurilor publice",
        "direcția apelor minerale",
        "autoritatea portuară maritimă",
        "agenția spațială civilă",
        "inspectoratul școlar regional",
        "comisia pieței interne",
        "institutul cercetării fundamentale",
        "compania transportului feroviar",
        "fondul dezvoltării rurale",
        "camera comerțului exterior",
    ];
    let actions = [
        "extinde capacitatea",
        "reduce costurile",
        "revizuiește planul",
        "modifică regulamentul",
        "optimizează fluxul",
        "actualizează normele",
        "clarifică procedura",
        "reorganizează structura",
    ];
    let segs96: Vec<Segment> = (0..96)
        .map(|i| {
            let g = i / actions.len();
            let t = i % actions.len();
            let subj = subjects[g];
            let act = actions[t];
            Segment {
                start: (i * 5) as f64,
                end: (i * 5 + 4) as f64,
                text: if t == 0 {
                    format!("Nicușor Dan observă {subj}.")
                } else {
                    format!("Structura {subj} {act}.")
                },
                speaker: None,
                confidence: None,
                language: None,
            }
        })
        .collect();
    let rec96 = app
        .ingest(
            "analyze0096",
            "96-citation set",
            IngestArgs {
                segments: Some(segs96),
                published_at: Some("2025-05-01T10:00:00Z".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let eids96: Vec<String> = (1..=96).map(|i| format!("{}:{i}", rec96.source_id)).collect();
    let an96 = tool(
        &app,
        "analyze",
        json!({
            "request": {
                "evidence_ids": eids96,
                "entities": [{"name": "Nicușor Dan", "kind": "person", "aliases": ["Nicușor"]}],
                "format": "compact"
            }
        }),
    );
    let sc96 = &an96["structuredContent"];
    assert!(sc96.get("timeline").is_none());
    assert_eq!(sc96["claims"].as_array().unwrap().len(), 12);
    let sz96 = serde_json::to_vec(sc96).unwrap().len();
    assert!(sz96 < 16_384, "96-citation analyze compact size={sz96}");

    // When a passage contains a claim date, compact analyze retains timeline with source_index:ordinal IDs.
    let rec_dated = app
        .ingest(
            "analyzedate",
            "Analyze dated claim",
            IngestArgs {
                segments: Some(vec![Segment {
                    start: 0.0,
                    end: 4.0,
                    text: "În 2024 Nicușor Dan a aprobat planul.".into(),
                    speaker: None,
                    confidence: None,
                    language: None,
                }]),
                published_at: Some("2025-05-01T10:00:00Z".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let an_dated = tool(
        &app,
        "analyze",
        json!({
            "request": {
                "evidence_ids": [format!("{}:1", rec_dated.source_id)],
                "entities": [{"name": "Nicușor Dan", "kind": "person"}],
                "format": "compact"
            }
        }),
    );
    let tl = an_dated["structuredContent"]["timeline"].as_array().unwrap();
    assert!(!tl.is_empty(), "{an_dated}");
    assert!(tl.iter().all(|e| e["evidence_id"] == "0:1"), "{tl:?}");
    assert!(tl.iter().any(|e| e["kind"] == "claim" && e["date"] == "2024"), "{tl:?}");

    // P2.11: audit_citations expected vs supplied + text + accent_insensitive
    let aud_mismatch = tool(
        &app,
        "audit_citations",
        json!({
            "request": {
                "claims": [{
                    "text": "Test",
                    "citations": [{
                        "evidence_id": format!("{}:1", rec.source_id),
                        "start": 99.0,
                        "quote": "Nicusor Dan"
                    }]
                }]
            }
        }),
    );
    let cit_res = &aud_mismatch["structuredContent"]["claims"][0]["citations"][0];
    assert_eq!(cit_res["status"], "mismatch");
    assert_eq!(cit_res["text"], "Declarația lui Nicușor Dan despre buget.");
    let mm = cit_res["mismatches"].as_array().unwrap();
    assert_eq!(mm[0], json!({"field": "start", "expected": 0.0, "supplied": 99.0}));
    assert_eq!(mm[1]["field"], "quote");

    let aud_accent = tool(
        &app,
        "audit_citations",
        json!({
            "request": {
                "accent_insensitive": true,
                "claims": [{
                    "text": "Test",
                    "citations": [{
                        "evidence_id": format!("{}:1", rec.source_id),
                        "quote": "Declaratia lui Nicusor Dan"
                    }]
                }]
            }
        }),
    );
    assert_eq!(aud_accent["structuredContent"]["claims"][0]["citations"][0]["status"], "quote_matched");

    // P2.13 & P2.12: submit_finding citation echo + review_finding self-withdraw
    let sub = tool(
        &app,
        "submit_finding",
        json!({
            "request": {
                "kind": "claim",
                "statement": "Budget statement",
                "evidence_ids": [format!("{}:1", rec.source_id)],
                "model": "m",
                "method": "manual",
                "version": "1"
            }
        }),
    );
    assert_eq!(
        sub["structuredContent"]["citations"],
        json!([{
            "evidence_id": format!("{}:1", rec.source_id),
            "start": 0.0,
            "text": "Declarația lui Nicușor Dan despre buget."
        }])
    );
    let fid = sub["structuredContent"]["finding_id"].as_str().unwrap();
    assert!(error_text(&tool(
        &app,
        "review_finding",
        json!({"request": {"finding_id": fid, "axis": "quotation", "verdict": "supported", "reason": "self"}})
    ))
    .contains("An independent reviewer is required"));
    let withdraw = tool(
        &app,
        "review_finding",
        json!({"request": {"finding_id": fid, "axis": "quotation", "verdict": "withdrawn", "reason": "retracted"}}),
    );
    assert_eq!(withdraw["isError"], false, "{withdraw}");

    // P3.21: export_evidence markdown omits provenance JSON by default
    let exp_def = tool(
        &app,
        "export_evidence",
        json!({"request": {"confirm": true, "evidence_ids": [format!("{}:1", rec.source_id)], "format": "markdown"}}),
    );
    let md_def = exp_def["structuredContent"]["content"].as_str().unwrap();
    assert!(!md_def.contains("extraction_method"), "{md_def}");
    let exp_full = tool(
        &app,
        "export_evidence",
        json!({"request": {"confirm": true, "evidence_ids": [format!("{}:1", rec.source_id)], "format": "markdown", "include_provenance": true}}),
    );
    let md_full = exp_full["structuredContent"]["content"].as_str().unwrap();
    assert!(md_full.contains("extraction_method"), "{md_full}");

    // P2.14: list_sources pagination (25 sources)
    for i in 0..25 {
        app.ingest(
            &format!("srcpag{i:05}"),
            "Paginate",
            IngestArgs {
                segments: Some(vec![Segment {
                    start: 0.0,
                    end: (i + 1) as f64,
                    text: format!("Item {i}"),
                    speaker: None,
                    confidence: None,
                    language: None,
                }]),
                ..Default::default()
            },
        )
        .unwrap();
    }
    let page1 = tool(&app, "list_sources", json!({"view": "summary"}));
    assert_eq!(page1["structuredContent"]["total"], 28);
    assert_eq!(page1["structuredContent"]["next_offset"], 20);
    assert_eq!(page1["structuredContent"]["result"].as_array().unwrap().len(), 20);
    assert!(page1["structuredContent"]["result"][0]["added_at"].is_string());
    assert!(page1["structuredContent"]["result"][0]["last_end"].is_f64());
    let page2 = tool(&app, "list_sources", json!({"view": "summary", "offset": 20}));
    assert_eq!(page2["structuredContent"]["total"], 28);
    assert_eq!(page2["structuredContent"]["next_offset"], serde_json::Value::Null);
    assert_eq!(page2["structuredContent"]["result"].as_array().unwrap().len(), 8);

    // P3.16: start_investigation Pacific timezone label + daily_budget=0
    let inv = tool(
        &app,
        "start_investigation",
        json!({"queries": ["revenue"], "daily_budget": 0}),
    );
    assert_eq!(inv["isError"], false, "{inv}");
    assert!(inv["structuredContent"]["day_timezone"]
        .as_str()
        .unwrap()
        .contains("Pacific"));
    assert_eq!(inv["structuredContent"]["daily_budget"], 0);
    let resumed = tool(
        &app,
        "resume_investigation",
        json!({"investigation_id": inv["structuredContent"]["investigation_id"]}),
    );
    assert_eq!(resumed["structuredContent"]["state"], "budget_exhausted");
    assert_eq!(resumed["structuredContent"]["shared_spent"], 0);

    // P3.20: Schema refusal names versions
    let newer_db = Connection::open_in_memory().unwrap();
    newer_db.pragma_update(None, "user_version", 19).unwrap();
    let msg18 = migrate(&newer_db).unwrap_err().to_string();
    assert!(
        msg18.contains("database schema 19 is newer than this binary supports (18)"),
        "{msg18}"
    );
    let older_db = Connection::open_in_memory().unwrap();
    older_db.pragma_update(None, "user_version", 11).unwrap();
    let msg11 = migrate(&older_db).unwrap_err().to_string();
    assert!(
        msg11.contains("database schema 11 is older than this binary supports"),
        "{msg11}"
    );
}

fn paging_app(dir: &TempDir) -> (Investigator, String) {
    let app = Investigator::new(fixture_settings(dir.path().join("paging.sqlite3"))).unwrap();
    let segs = (0..7)
        .map(|i| Segment {
            start: f64::from(i) * 10.0,
            end: f64::from(i) * 10.0 + 10.0,
            text: format!("Fictional hearing remark {i} about the budget."),
            speaker: None,
            confidence: None,
            language: None,
        })
        .collect();
    let receipt = app
        .store
        .save("abcdefghijk", segs, Provenance::new("Synthetic paging"), &[], false, false)
        .unwrap();
    (app, receipt.source_id)
}

#[test]
fn evidence_pages_report_total_truncated_and_next_offset() {
    let dir = TempDir::new().unwrap();
    let (app, sid) = paging_app(&dir);

    // More hits than the limit: every format says so, compact by default.
    for format in [None, Some("compact"), Some("standard"), Some("full")] {
        let mut args = json!({"query": "budget", "limit": 3});
        if let Some(format) = format {
            args["format"] = json!(format);
        }
        let page = tool(&app, "find_evidence", args);
        assert_eq!(page["isError"], false, "{page}");
        let body = &page["structuredContent"];
        let items = body["items"].as_array().unwrap();
        assert_eq!(body["format"], format.unwrap_or("compact"));
        assert_eq!(items.len(), 3);
        assert_eq!(body["total"], 7);
        assert!(body["total"].as_u64().unwrap() > items.len() as u64);
        assert_eq!(body["truncated"], true);
        assert_eq!(body["next_offset"], 3);
    }

    // Following next_offset reaches every match exactly once.
    let mut seen = Vec::new();
    let mut offset = json!(0);
    while !offset.is_null() {
        let page = tool(
            &app,
            "find_evidence",
            json!({"query": "budget", "limit": 3, "offset": offset}),
        );
        let body = &page["structuredContent"];
        assert_eq!(body["total"], 7);
        for item in body["items"].as_array().unwrap() {
            seen.push(item[1].as_i64().unwrap());
        }
        assert_eq!(body["truncated"], !body["next_offset"].is_null());
        offset = body["next_offset"].clone();
    }
    seen.sort_unstable();
    assert_eq!(seen, [1, 2, 3, 4, 5, 6, 7]);

    // A page that holds everything, an exact fit and an offset past the end.
    for (args, returned, total) in [
        (json!({"query": "budget"}), 7, 7),
        (json!({"query": "budget", "limit": 7}), 7, 7),
        (json!({"query": "budget", "limit": 4, "offset": 3}), 4, 7),
        (json!({"query": "budget", "limit": 3, "offset": 50}), 0, 7),
        (json!({"query": "absent"}), 0, 0),
    ] {
        let page = tool(&app, "find_evidence", args.clone());
        let body = &page["structuredContent"];
        assert_eq!(body["items"].as_array().unwrap().len(), returned, "{args}");
        assert_eq!(body["total"], total, "{args}");
        assert_eq!(body["truncated"], false, "{args}");
        assert!(body["next_offset"].is_null(), "{args}");
    }

    // The count covers matcher-backed modes as well as the FTS index.
    for extra in [
        json!({"word_mode": "substring"}),
        json!({"fuzzy": true}),
        json!({"case_sensitive": true}),
        json!({"word_mode": "romanian", "accent_insensitive": true}),
    ] {
        let mut args = json!({"query": "budget", "limit": 2});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let body = tool(&app, "find_evidence", args.clone())["structuredContent"].clone();
        assert_eq!(body["total"], 7, "{args}");
        assert_eq!(body["truncated"], true, "{args}");
        assert_eq!(body["next_offset"], 2, "{args}");
    }

    // The total applies the matcher, not only the index: capitals match the index alone.
    let shouted = vec![
        Segment { start: 0.0, end: 5.0, text: "A fictional BUDGET in capitals.".into(), speaker: None, confidence: None, language: None },
        Segment { start: 5.0, end: 9.0, text: "Another fictional BUDGET.".into(), speaker: None, confidence: None, language: None },
    ];
    app.store
        .save("abcdefghijl", shouted, Provenance::new("Synthetic capitals"), &[], false, false)
        .unwrap();
    for (extra, total) in [
        (json!({}), 9),
        (json!({"case_sensitive": true}), 7),
        (json!({"case_sensitive": true, "word_mode": "substring"}), 7),
        (json!({"source_id": sid}), 7),
        (json!({"video": "abcdefghijl"}), 2),
    ] {
        let mut args = json!({"query": "budget", "limit": 1});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let body = tool(&app, "find_evidence", args.clone())["structuredContent"].clone();
        assert_eq!(body["total"], total, "{args}");
        assert_eq!(body["truncated"], true, "{args}");
    }

    // get_transcript and get_context carry the same fields.
    let transcript = tool(&app, "get_transcript", json!({"source_id": sid, "limit": 5}));
    let body = &transcript["structuredContent"];
    assert_eq!(body["items"].as_array().unwrap().len(), 5);
    assert_eq!((&body["total"], &body["truncated"], &body["next_offset"]), (&json!(7), &json!(true), &json!(5)));
    let rest = tool(&app, "get_transcript", json!({"source_id": sid, "limit": 5, "offset": 5}));
    let body = &rest["structuredContent"];
    assert_eq!(body["items"].as_array().unwrap().len(), 2);
    assert_eq!((&body["total"], &body["truncated"]), (&json!(7), &json!(false)));
    assert!(body["next_offset"].is_null());

    // [15, 45) overlaps the cues starting at 10, 20, 30 and 40.
    let context = tool(
        &app,
        "get_context",
        json!({"source_id": sid, "start": 15, "end": 45, "limit": 3, "format": "standard"}),
    );
    let body = &context["structuredContent"];
    assert_eq!(body["items"].as_array().unwrap().len(), 3);
    assert_eq!((&body["total"], &body["truncated"], &body["next_offset"]), (&json!(4), &json!(true), &json!(3)));
    let whole = tool(&app, "get_context", json!({"source_id": sid, "start": 15, "end": 45}));
    let body = &whole["structuredContent"];
    assert_eq!((&body["total"], &body["truncated"]), (&json!(4), &json!(false)));
    assert!(body["next_offset"].is_null());
}

#[test]
fn tool_annotations_mark_reads_and_only_reads_as_read_only() {
    let read_only: HashSet<&str> = [
        "analyze",
        "audit_citations",
        "diagnostics",
        "events",
        "export_evidence",
        "find_evidence",
        "find_mismatches",
        "findings",
        "get_channel_videos",
        "get_comments",
        "get_context",
        "get_evidence",
        "get_frame",
        "get_source",
        "get_timeline",
        "get_transcript",
        "get_video_metadata",
        "investigation_status",
        "job_status",
        "list_caption_tracks",
        "list_jobs",
        "list_languages",
        "list_sources",
        "research_results",
        "search_videos",
        "semantic_search",
        "speaker_turns",
    ]
    .into();
    let writes: HashSet<&str> = [
        "acquire_audio",
        "cancel_job",
        "coordinate",
        "delete_source",
        "expire_sources",
        "ingest_batch",
        "ingest_transcript",
        "ingest_video",
        "investigate",
        "label_speaker",
        "monitor",
        "note_frame",
        "refresh_source",
        "resume_investigation",
        "retry_job",
        "review_finding",
        "set_source_languages",
        "start_investigation",
        "submit_finding",
        "submit_job",
        "transcribe_url",
        "watch_url",
    ]
    .into();
    let destructive: HashSet<&str> = [
        "cancel_job",
        "delete_source",
        "expire_sources",
        "label_speaker",
        "set_source_languages",
    ]
    .into();

    let tools = list_tools(None);
    assert_eq!(tools.len(), read_only.len() + writes.len());
    for tool in &tools {
        let name = tool["name"].as_str().unwrap();
        let hints = tool["annotations"].as_object().unwrap_or_else(|| panic!("{name} has no annotations"));
        assert_eq!(hints.len(), 4, "{name}");
        for hint in ["readOnlyHint", "destructiveHint", "idempotentHint", "openWorldHint"] {
            assert!(hints[hint].is_boolean(), "{name}.{hint}");
        }
        assert!(
            read_only.contains(name) != writes.contains(name),
            "classify {name} as a read or a write"
        );
        assert_eq!(hints["readOnlyHint"], read_only.contains(name), "{name}");
        assert_eq!(hints["destructiveHint"], destructive.contains(name), "{name}");
        if read_only.contains(name) {
            assert_eq!(hints["idempotentHint"], true, "{name}");
        }
    }
    let transcript = tools.iter().find(|t| t["name"] == "get_transcript").unwrap();
    assert_eq!(
        transcript["annotations"],
        json!({
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false,
        })
    );

    // The annotations reach a client over the protocol.
    let dir = TempDir::new().unwrap();
    let app = Investigator::new(fixture_settings(dir.path().join("hints.sqlite3"))).unwrap();
    let listed = youtube_investigator::mcp::handle_jsonrpc(
        &app,
        Some(&youtube_investigator::mcp::essential_tools()),
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    )
    .unwrap();
    for tool in listed["result"]["tools"].as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        assert_eq!(tool["annotations"]["readOnlyHint"], read_only.contains(name), "{name}");
    }
}

#[test]
fn speaker_labels_are_returned_filtered_and_kept_out_of_the_source_record() {
    let dir = TempDir::new().unwrap();
    let (app, sid) = paging_app(&dir);
    let before = tool(&app, "get_transcript", json!({"source_id": sid, "format": "full"}));
    let before_compact = tool(&app, "get_transcript", json!({"source_id": sid}));

    // [20, 40) covers the third and fourth cues.
    let labeled = tool(
        &app,
        "label_speaker",
        json!({"source_id": sid, "start": 20, "end": 40, "speaker": "  Fictional Chair "}),
    );
    assert_eq!(labeled["isError"], false, "{labeled}");
    assert_eq!(
        labeled["structuredContent"],
        json!({
            "source_id": sid,
            "start": 20.0,
            "end": 40.0,
            "speaker": "Fictional Chair",
            "passages": 2,
            "replaced": 0,
            "first_evidence_id": format!("{sid}:3"),
            "last_evidence_id": format!("{sid}:4"),
            "verification_status": "unverified",
        })
    );
    tool(
        &app,
        "label_speaker",
        json!({"source_id": sid, "start": 60, "end": 61, "speaker": "Fictional Witness"}),
    );

    // Compact rows keep their columns. Labels sit beside them, one per item.
    let compact = tool(&app, "get_transcript", json!({"source_id": sid}));
    let body = &compact["structuredContent"];
    assert_eq!(body["items"], before_compact["structuredContent"]["items"]);
    assert_eq!(body["columns"], before_compact["structuredContent"]["columns"]);
    assert_eq!(
        body["speaker_labels"],
        json!([null, null, "Fictional Chair", "Fictional Chair", null, null, "Fictional Witness"])
    );
    assert!(before_compact["structuredContent"].get("speaker_labels").is_none());
    let unlabeled = tool(&app, "get_context", json!({"source_id": sid, "start": 0, "end": 15}));
    assert!(unlabeled["structuredContent"].get("speaker_labels").is_none());

    // Standard and full add speaker_label to labeled passages only.
    for format in ["standard", "full"] {
        let page = tool(
            &app,
            "get_context",
            json!({"source_id": sid, "start": 10, "end": 30, "format": format}),
        );
        let items = page["structuredContent"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert!(items[0].get("speaker_label").is_none(), "{format}");
        assert_eq!(items[1]["speaker_label"], "Fictional Chair", "{format}");
        assert!(items[1]["speaker"].is_null(), "{format}");
    }
    let after = tool(&app, "get_transcript", json!({"source_id": sid, "format": "full"}));
    let (old, new) = (
        before["structuredContent"]["items"].as_array().unwrap(),
        after["structuredContent"]["items"].as_array().unwrap(),
    );
    for (index, (old, new)) in old.iter().zip(new).enumerate() {
        let mut stripped = new.clone();
        let label = stripped.as_object_mut().unwrap().remove("speaker_label");
        assert_eq!(&stripped, old);
        assert_eq!(label.is_some(), [2, 3, 6].contains(&index));
        if label.is_none() {
            assert_eq!(serde_json::to_string(new).unwrap(), serde_json::to_string(old).unwrap());
        }
    }
    let cited = tool(&app, "get_evidence", json!({"evidence_id": format!("{sid}:3")}));
    assert_eq!(cited["structuredContent"]["speaker_label"], "Fictional Chair");

    // Closed output schemas declare every field a labeled result carries.
    let schemas = list_tools(None);
    for (name, reply) in [
        ("get_evidence", &cited),
        ("get_source", &tool(&app, "get_source", json!({"source_id": sid}))),
    ] {
        let schema = &schemas.iter().find(|t| t["name"] == name).unwrap()["outputSchema"];
        // get_evidence answers with a passage or with a frame, each closed.
        let schema = if name == "get_evidence" { &schema["$defs"]["Passage"] } else { schema };
        assert_eq!(schema["additionalProperties"], false, "{name}");
        let body = reply["structuredContent"].as_object().unwrap();
        assert!(body.keys().any(|key| key.starts_with("speaker_label")), "{name}");
        for key in body.keys() {
            assert!(schema["properties"].get(key).is_some(), "{name} schema lacks {key}");
        }
    }

    // A filter value also matches in the trimmed, composed form labels are stored in.
    for spelling in [" Fictional Chair ", "Fictional Chair"] {
        let found = tool(&app, "find_evidence", json!({"query": "budget", "speakers": [spelling]}));
        assert_eq!(found["structuredContent"]["total"], 2, "{spelling:?}");
    }
    let composed = tool(
        &app,
        "label_speaker",
        json!({"source_id": sid, "start": 0, "end": 5, "speaker": "Fictional Cafe\u{301}"}),
    );
    assert_eq!(composed["structuredContent"]["speaker"], "Fictional Caf\u{e9}");
    for spelling in ["Fictional Caf\u{e9}", "Fictional Cafe\u{301}"] {
        let found = tool(&app, "find_evidence", json!({"query": "budget", "speakers": [spelling]}));
        assert_eq!(found["structuredContent"]["total"], 1, "{spelling:?}");
    }
    let unaccented = tool(&app, "find_evidence", json!({"query": "budget", "speakers": ["Fictional Cafe"]}));
    assert_eq!(unaccented["structuredContent"]["total"], 0);
    tool(&app, "label_speaker", json!({"source_id": sid, "start": 0, "end": 5, "speaker": null}));

    // Compact analysis keeps the labels of its evidence rows.
    let analysis = tool(
        &app,
        "analyze",
        json!({"request": {"evidence_ids": [format!("{sid}:2"), format!("{sid}:3")]}}),
    );
    assert_eq!(analysis["isError"], false, "{analysis}");
    assert_eq!(
        analysis["structuredContent"]["evidence_speaker_labels"],
        json!([null, "Fictional Chair"])
    );
    let plain = tool(&app, "analyze", json!({"request": {"evidence_ids": [format!("{sid}:1")]}}));
    assert!(plain["structuredContent"].get("evidence_speaker_labels").is_none());

    // speakers[] filters search, with totals, in both search tools.
    let chair = tool(
        &app,
        "find_evidence",
        json!({"query": "budget", "speakers": ["Fictional Chair"], "limit": 1}),
    );
    let body = &chair["structuredContent"];
    assert_eq!((&body["total"], &body["truncated"], &body["next_offset"]), (&json!(2), &json!(true), &json!(1)));
    assert_eq!(body["speaker_labels"], json!(["Fictional Chair"]));
    let both = tool(
        &app,
        "find_evidence",
        json!({"query": "budget", "speakers": ["Fictional Chair", "Fictional Witness"], "format": "standard"}),
    );
    let ordinals: HashSet<String> = both["structuredContent"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["evidence_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        ordinals,
        [3, 4, 7].map(|n| format!("{sid}:{n}")).into_iter().collect::<HashSet<_>>()
    );
    let nobody = tool(&app, "find_evidence", json!({"query": "budget", "speakers": ["fictional chair"]}));
    assert_eq!(nobody["structuredContent"]["total"], 0);
    let results = tool(
        &app,
        "research_results",
        json!({"request": {"query": "budget", "speakers": ["Fictional Witness"], "format": "standard"}}),
    );
    assert_eq!(results["isError"], false, "{results}");
    assert_eq!(results["structuredContent"]["total"], 1);
    assert_eq!(results["structuredContent"]["items"][0]["speaker_label"], "Fictional Witness");
    let by_ids = tool(
        &app,
        "research_results",
        json!({"request": {
            "evidence_ids": [format!("{sid}:1"), format!("{sid}:3"), format!("{sid}:7")],
            "speakers": ["Fictional Chair"],
        }}),
    );
    assert_eq!(by_ids["structuredContent"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(by_ids["structuredContent"]["speaker_labels"], json!(["Fictional Chair"]));

    // A report reproduces the source record, so labels never change an export.
    let report = |app: &Investigator, format: &str| {
        let reply = tool(
            app,
            "export_evidence",
            json!({"request": {
                "evidence_ids": [format!("{sid}:2"), format!("{sid}:3")],
                "format": format,
                "confirm": true,
                "include_provenance": true,
            }}),
        );
        assert_eq!(reply["isError"], false, "{reply}");
        serde_json::to_string(&reply["structuredContent"]).unwrap()
    };
    let labeled_reports = ["json", "markdown", "csv", "html", "jsonl", "graphml"].map(|format| report(&app, format));
    assert!(labeled_reports.iter().all(|text| !text.contains("Fictional Chair")));

    // The source lists its labels in order of first appearance.
    let source = tool(&app, "get_source", json!({"source_id": sid}));
    assert_eq!(
        source["structuredContent"]["speaker_labels"],
        json!([
            {"speaker": "Fictional Chair", "passages": 2},
            {"speaker": "Fictional Witness", "passages": 1},
        ])
    );
    let listed = tool(&app, "list_sources", json!({}));
    assert!(listed["structuredContent"]["result"][0].get("speaker_labels").is_none());

    // Relabeling replaces. Null removes, and only when it is explicit.
    let relabeled = tool(
        &app,
        "label_speaker",
        json!({"source_id": sid, "start": 30, "end": 70, "speaker": "Fictional Clerk"}),
    );
    assert_eq!(relabeled["structuredContent"]["passages"], 4);
    assert_eq!(relabeled["structuredContent"]["replaced"], 2);
    let source = tool(&app, "get_source", json!({"source_id": sid}));
    assert_eq!(
        source["structuredContent"]["speaker_labels"],
        json!([
            {"speaker": "Fictional Chair", "passages": 1},
            {"speaker": "Fictional Clerk", "passages": 4},
        ])
    );
    let missing = tool(&app, "label_speaker", json!({"source_id": sid, "start": 0, "end": 70}));
    assert!(error_text(&missing).contains("pass a name, or null to remove labels"));
    // The CLI takes the same request and refuses the same omission.
    let cli = |request: serde_json::Value| {
        std::process::Command::new(env!("CARGO_BIN_EXE_yt-investigator"))
            .env_clear()
            .env("EVIDENCE_DB", dir.path().join("paging.sqlite3"))
            .env("YOUTUBE_PROVIDER", "fixture")
            .args(["label-speaker", &request.to_string()])
            .output()
            .unwrap()
    };
    let omitted = cli(json!({"source_id": sid, "start": 0, "end": 70}));
    assert!(!omitted.status.success());
    assert!(String::from_utf8_lossy(&omitted.stderr).contains("speaker"));
    let kept = tool(&app, "get_source", json!({"source_id": sid}));
    assert_eq!(kept["structuredContent"]["speaker_labels"].as_array().unwrap().len(), 2);
    let named = cli(json!({"source_id": sid, "start": 0, "end": 5, "speaker": "Fictional Usher"}));
    assert!(named.status.success(), "{}", String::from_utf8_lossy(&named.stderr));
    let receipt: serde_json::Value = serde_json::from_slice(&named.stdout).unwrap();
    assert_eq!((&receipt["passages"], &receipt["replaced"]), (&json!(1), &json!(0)));
    let cleared = tool(
        &app,
        "label_speaker",
        json!({"source_id": sid, "start": 0, "end": 70, "speaker": null}),
    );
    assert_eq!(cleared["structuredContent"]["passages"], 7);
    assert_eq!(cleared["structuredContent"]["replaced"], 6);
    assert!(cleared["structuredContent"]["speaker"].is_null());
    let source = tool(&app, "get_source", json!({"source_id": sid}));
    assert!(source["structuredContent"].get("speaker_labels").is_none());
    let restored = tool(&app, "get_transcript", json!({"source_id": sid, "format": "full"}));
    assert_eq!(
        serde_json::to_string(&restored["structuredContent"]).unwrap(),
        serde_json::to_string(&before["structuredContent"]).unwrap()
    );

    assert_eq!(["json", "markdown", "csv", "html", "jsonl", "graphml"].map(|format| report(&app, format)), labeled_reports);

    // Invalid requests name the problem and write nothing.
    for (args, message) in [
        (json!({"source_id": sid, "start": 5, "end": 5, "speaker": "X"}), "Invalid time interval"),
        (json!({"source_id": sid, "start": -1, "end": 5, "speaker": "X"}), "Invalid time interval"),
        (json!({"source_id": sid, "start": 500, "end": 501, "speaker": "X"}), "No passages overlap"),
        (json!({"source_id": sid, "start": 0, "end": 5, "speaker": "   "}), "Speaker must be"),
        (json!({"source_id": sid, "start": 0, "end": 5, "speaker": "a\nb"}), "Speaker must be"),
        (json!({"source_id": sid, "start": 0, "end": 5, "speaker": "x".repeat(257)}), "Speaker must be"),
        (json!({"source_id": sid, "start": 0, "end": 5, "speaker": 7}), "Expected string"),
        (json!({"source_id": "f".repeat(64), "start": 0, "end": 5, "speaker": "X"}), "unavailable"),
        (json!({"source_id": sid, "start": 0, "end": 5, "speaker": "X", "basis": "y"}), "Unknown parameter"),
    ] {
        let reply = tool(&app, "label_speaker", args.clone());
        assert!(error_text(&reply).contains(message), "{args}: {reply}");
    }
    for (args, message) in [
        (json!({"query": "budget", "speakers": []}), "Expected 1–20 speakers"),
        (json!({"query": "budget", "speakers": [""]}), "Speaker must be"),
        (json!({"query": "budget", "speakers": "Fictional Chair"}), "Expected array"),
    ] {
        let reply = tool(&app, "find_evidence", args.clone());
        assert!(error_text(&reply).contains(message), "{args}: {reply}");
    }
    let db = Connection::open(dir.path().join("paging.sqlite3")).unwrap();
    let labels: i64 = db
        .query_row("SELECT count(*) FROM speaker_labels", [], |r| r.get(0))
        .unwrap();
    assert_eq!(labels, 0);
}

#[test]
fn speaker_filter_falls_back_to_the_ingested_speaker_and_labels_leave_with_the_source() {
    let segs_again = || {
        vec![
            Segment { start: 0.0, end: 5.0, text: "Fictional opening budget note.".into(), speaker: Some("Host".into()), confidence: None, language: None },
            Segment { start: 5.0, end: 9.0, text: "Fictional budget clip.".into(), speaker: Some("Host".into()), confidence: None, language: None },
        ]
    };
    let dir = TempDir::new().unwrap();
    let app = Investigator::new(fixture_settings(dir.path().join("tags.sqlite3"))).unwrap();
    let segs = vec![
        Segment { start: 0.0, end: 5.0, text: "Fictional opening budget note.".into(), speaker: Some("Host".into()), confidence: None, language: None },
        Segment { start: 5.0, end: 9.0, text: "Fictional budget clip.".into(), speaker: Some("Host".into()), confidence: None, language: None },
    ];
    let sid = app
        .store
        .save("abcdefghijk", segs.clone(), Provenance::new("Synthetic tags"), &[], false, false)
        .unwrap()
        .source_id;
    let hosts = |app: &Investigator| {
        tool(app, "find_evidence", json!({"query": "budget", "speakers": ["Host"]}))["structuredContent"]["total"].clone()
    };
    assert_eq!(hosts(&app), 2);

    // A manual label takes precedence in the filter and leaves the tag in place.
    tool(&app, "label_speaker", json!({"source_id": sid, "start": 5, "end": 9, "speaker": "Fictional Guest"}));
    assert_eq!(hosts(&app), 1);
    let clip = tool(&app, "get_evidence", json!({"evidence_id": format!("{sid}:2")}));
    assert_eq!(clip["structuredContent"]["speaker"], "Host");
    assert_eq!(clip["structuredContent"]["speaker_label"], "Fictional Guest");
    let db = Connection::open(dir.path().join("tags.sqlite3")).unwrap();
    let stored: Vec<Option<String>> = db
        .prepare("SELECT speaker FROM passages WHERE source_id=? ORDER BY ordinal")
        .unwrap()
        .query_map([&sid], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(stored, [Some("Host".to_string()), Some("Host".to_string())]);

    // The same content still hashes to the labeled version.
    let again = app
        .store
        .save("abcdefghijk", segs, Provenance::new("Synthetic tags"), &[], false, false)
        .unwrap();
    assert!(again.duplicate);
    assert_eq!(again.source_id, sid);
    assert_eq!(hosts(&app), 1);

    // Maintenance accepts a labeled workspace, and deletion leaves no label behind.
    let checked = maintenance(
        &app,
        serde_json::from_value::<MaintenanceRequest>(json!({})).unwrap(),
    );
    assert!(checked.is_ok(), "{checked:?}");
    let removed = tool(&app, "delete_source", json!({"source_id": sid, "confirm": true}));
    assert_eq!(removed["isError"], false, "{removed}");
    let labels = |db: &Connection| -> i64 {
        db.query_row("SELECT count(*) FROM speaker_labels", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(labels(&db), 0);

    // Expiry removes labels the same way, and an expired source cannot be labeled.
    let sid = app
        .store
        .save("abcdefghijk", segs_again(), Provenance::new("Synthetic tags"), &[], false, false)
        .unwrap()
        .source_id;
    tool(&app, "label_speaker", json!({"source_id": sid, "start": 0, "end": 9, "speaker": "Fictional Guest"}));
    assert_eq!(labels(&db), 2);
    db.execute("UPDATE sources SET expires_at='2001-01-01T00:00:00.000000+00:00'", [])
        .unwrap();
    let late = tool(&app, "label_speaker", json!({"source_id": sid, "start": 0, "end": 9, "speaker": "Late"}));
    assert!(error_text(&late).contains("unavailable"));
    let expired = tool(&app, "expire_sources", json!({"dry_run": false}));
    assert_eq!(expired["structuredContent"]["source_ids"], json!([sid]));
    assert_eq!(labels(&db), 0);
}

/// One video with captions and a speech-recognition run, one with captions only.
fn versions_app(dir: &TempDir) -> (Investigator, [String; 3]) {
    let app = Investigator::new(fixture_settings(dir.path().join("versions.sqlite3"))).unwrap();
    let save = |video: &str, method: &str, text: &str| {
        let mut meta = Provenance::new("Synthetic versions");
        meta.extraction_method = method.into();
        let segs = vec![Segment {
            start: 0.0,
            end: 4.0,
            text: text.into(),
            speaker: None,
            confidence: None,
            language: None,
        }];
        app.store.save(video, segs, meta, &[], false, false).unwrap().source_id
    };
    let captions = save("abcdefghijk", "vtt", "bugetul primariei fictive");
    let other = save("bbbbbbbbbbb", "youtube_transcript", "bugetul altei primarii fictive");
    let asr = save("abcdefghijk", "faster-whisper", "Bugetul primăriei fictive.");
    (app, [captions, asr, other])
}

#[test]
fn a_speech_recognition_run_is_a_separate_version_that_reads_can_choose() {
    let dir = TempDir::new().unwrap();
    let (app, [captions, asr, other]) = versions_app(&dir);
    assert_ne!(captions, asr);
    let found = |args: serde_json::Value| -> Vec<String> {
        let reply = tool(&app, "find_evidence", args);
        assert_eq!(reply["isError"], false, "{reply}");
        let mut ids: Vec<String> = reply["structuredContent"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["source_id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(reply["structuredContent"]["total"], ids.len());
        ids.sort();
        ids
    };
    let sorted = |ids: &[&String]| {
        let mut ids: Vec<String> = ids.iter().map(|id| (*id).clone()).collect();
        ids.sort();
        ids
    };
    let query = |version: Option<&str>| {
        let mut args = json!({"query": "bugetul", "format": "full"});
        if let Some(version) = version {
            args["version"] = json!(version);
        }
        args
    };
    // Leaving version out keeps the earlier behaviour: every stored version.
    assert_eq!(found(query(None)), sorted(&[&captions, &asr, &other]));
    assert_eq!(found(query(Some("asr"))), sorted(&[&asr]));
    assert_eq!(found(query(Some("youtube"))), sorted(&[&captions, &other]));
    assert_eq!(found(query(Some("best"))), sorted(&[&asr, &other]));
    assert!(error_text(&tool(&app, "find_evidence", query(Some("whisper")))).contains("asr, youtube or best"));

    // The same choice through a saved-set request and the CLI-facing store call.
    let research = tool(
        &app,
        "research_results",
        json!({"request": {"query": "bugetul", "version": "best", "format": "standard"}}),
    );
    assert_eq!(research["structuredContent"]["total"], 2, "{research}");
    let refused = tool(
        &app,
        "research_results",
        json!({"request": {"evidence_ids": [format!("{asr}:1")], "version": "asr"}}),
    );
    assert!(error_text(&refused).contains("require query"));

    // A transcript can be read by video. Every item names the source it came from.
    let transcript = |args: serde_json::Value| tool(&app, "get_transcript", args);
    let source_of = |reply: serde_json::Value| -> String {
        assert_eq!(reply["isError"], false, "{reply}");
        reply["structuredContent"]["items"][0]["source_id"].as_str().unwrap().to_owned()
    };
    let by = |video: &str, version: Option<&str>| {
        let mut args = json!({"video": video, "format": "full"});
        if let Some(version) = version {
            args["version"] = json!(version);
        }
        transcript(args)
    };
    assert_eq!(source_of(by("abcdefghijk", None)), asr);
    assert_eq!(source_of(by("abcdefghijk", Some("best"))), asr);
    assert_eq!(source_of(by("abcdefghijk", Some("asr"))), asr);
    assert_eq!(source_of(by("abcdefghijk", Some("youtube"))), captions);
    assert_eq!(source_of(by("https://youtu.be/bbbbbbbbbbb", Some("best"))), other);
    assert!(error_text(&by("bbbbbbbbbbb", Some("asr"))).contains("No speech-recognition transcript"));
    assert!(error_text(&by("ccccccccccc", None)).contains("No transcript is stored"));
    for bad in [
        json!({}),
        json!({"source_id": asr, "video": "abcdefghijk"}),
        json!({"source_id": asr, "version": "asr"}),
    ] {
        assert!(error_text(&transcript(bad)).contains("Supply source_id, or video"));
    }
    assert_eq!(source_of(transcript(json!({"source_id": captions, "format": "full"}))), captions);

    // Citations made against the captions stay valid beside the new version.
    let audit = tool(&app, "audit_citations", json!({"request": {"claims": [
        {"text": "captions", "citations": [{"evidence_id": format!("{captions}:1"), "quote": "bugetul primariei"}]},
        {"text": "asr", "citations": [{"evidence_id": format!("{asr}:1"), "quote": "Bugetul primăriei"}]},
    ]}}));
    assert_eq!(audit["structuredContent"]["counts"], json!({"quote_matched": 2}), "{audit}");

    // An expired run no longer stands in for the captions.
    let db = app.store.connect().unwrap();
    db.execute(
        "UPDATE sources SET expires_at='2000-01-01T00:00:00.000000+00:00' WHERE id=?",
        [&asr],
    )
    .unwrap();
    assert_eq!(found(query(Some("best"))), sorted(&[&captions, &other]));
    assert_eq!(found(query(Some("asr"))), Vec::<String>::new());
    assert_eq!(source_of(by("abcdefghijk", None)), captions);
}

#[test]
fn quality_flags_travel_beside_the_record_and_stay_out_of_exports() {
    let dir = TempDir::new().unwrap();
    let (app, sid) = paging_app(&dir);
    let before = tool(&app, "get_transcript", json!({"source_id": sid, "format": "full"}));
    assert!(before["structuredContent"]["items"][1].get("quality_flags").is_none());
    assert!(tool(&app, "get_transcript", json!({"source_id": sid}))["structuredContent"]
        .get("quality_flags")
        .is_none());
    let db = app.store.connect().unwrap();
    db.execute("INSERT INTO passage_flags VALUES(?,2,'repetition')", [&sid]).unwrap();
    // A flag needs its passage.
    assert!(db.execute("INSERT INTO passage_flags VALUES(?,99,'repetition')", [&sid]).is_err());

    for format in ["full", "standard"] {
        let page = tool(&app, "get_transcript", json!({"source_id": sid, "format": format}));
        let items = page["structuredContent"]["items"].as_array().unwrap();
        assert_eq!(items[1]["quality_flags"], json!(["repetition"]), "{format}");
        assert!(items[0].get("quality_flags").is_none(), "{format}");
    }
    let compact = tool(&app, "find_evidence", json!({"query": "budget", "limit": 3}));
    assert_eq!(
        compact["structuredContent"]["quality_flags"],
        json!([[], ["repetition"], []]),
        "{compact}"
    );
    assert_eq!(compact["structuredContent"]["columns"].as_array().unwrap().len(), 6);
    let one = tool(&app, "get_evidence", json!({"evidence_id": format!("{sid}:2")}));
    assert_eq!(one["structuredContent"]["quality_flags"], json!(["repetition"]));

    // The source record, its ID and its exports are unchanged by a flag.
    let segs = (0..7)
        .map(|i| Segment {
            start: f64::from(i) * 10.0,
            end: f64::from(i) * 10.0 + 10.0,
            text: format!("Fictional hearing remark {i} about the budget."),
            speaker: None,
            confidence: None,
            language: None,
        })
        .collect();
    let again = app
        .store
        .save("abcdefghijk", segs, Provenance::new("Synthetic paging"), &[], false, false)
        .unwrap();
    assert!(again.duplicate);
    assert_eq!(again.source_id, sid);
    let export = tool(
        &app,
        "export_evidence",
        json!({"request": {"confirm": true, "evidence_ids": [format!("{sid}:2")], "format": "json"}}),
    );
    assert_eq!(export["isError"], false, "{export}");
    assert!(!export["structuredContent"].to_string().contains("quality_flags"));

    // Removing the source removes its flags.
    let removed = tool(&app, "delete_source", json!({"source_id": sid, "confirm": true}));
    assert_eq!(removed["isError"], false, "{removed}");
    let left: i64 = db.query_row("SELECT count(*) FROM passage_flags", [], |r| r.get(0)).unwrap();
    assert_eq!(left, 0);
}
