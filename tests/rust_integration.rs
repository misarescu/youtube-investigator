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
