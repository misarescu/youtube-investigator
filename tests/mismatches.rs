//! `find_mismatches` on a synthetic video: a transcript and a visual run with
//! planted disagreements between what is said and what is on screen.
//!
//! Nothing here is from a real video. The example in `docs/analysis.md` is
//! the first test below.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use youtube_investigator::config::{McpProfile, ProviderKind, Role, Settings};
use youtube_investigator::evidence::{ASR_METHOD, Acquisition, Provenance, Segment};
use youtube_investigator::ingestion::Investigator;
use youtube_investigator::jobs::frames::{Kept, Reason};
use youtube_investigator::jobs::ocr::TextPassage;
use youtube_investigator::mcp::{call_tool, list_tools, profile_allowed, role_tools};
use youtube_investigator::visual::{self, VisualRun};

const VIDEO: &str = "abcdefghijk";
const OTHER: &str = "zyxwvutsrqp";

fn said(start: f64, end: f64, text: &str) -> Segment {
    Segment { start, end, text: text.into(), speaker: None, confidence: None, language: None }
}

/// What the narration says, as (start, end, text).
const NARRATION: &[(f64, f64, &str)] = &[
    (0.0, 5.0, "The company was founded in 1976 in a small workshop."),
    (5.0, 10.0, "They sold 500 guitars that first year."),
    (20.0, 25.0, "The first model cost 200 dollars."),
    (40.0, 45.0, "By 1980 they had moved to a larger building."),
    (80.0, 85.0, "Bugetul a fost de 5 milioane lei."),
    (90.0, 95.0, "Au vândut 3 mii de bucăți."),
    (100.0, 105.0, "He played a Gibson that night."),
    (120.0, 125.0, "The Fender was louder."),
];

/// What the screen shows, as (start, end, text).
const SCREEN: &[(f64, f64, &str)] = &[
    // A different year from the narration beside it.
    (1.0, 6.0, "FOUNDED 1972"),
    // The same number as the narration.
    (5.0, 10.0, "500 GUITARS"),
    // A different amount in the same currency.
    (21.0, 24.0, "PRICE $250"),
    // A different year, fifteen seconds after the narration names one.
    (60.0, 65.0, "1985"),
    // A different amount in lei, with the scale as a word.
    (81.0, 86.0, "BUGET: 7 milioane lei"),
    // The same number, written with a Romanian thousands separator.
    (90.0, 95.0, "3.000 bucăți"),
    // A different brand from the one named in the narration.
    (101.0, 104.0, "FENDER STRATOCASTER"),
    (120.0, 125.0, "Fender"),
];

struct Rig {
    dir: TempDir,
    app: Investigator,
    speech: String,
    visual: String,
}

fn settings(root: &Path) -> Settings {
    Settings {
        evidence_db: root.join("evidence.db"),
        media_root: Some(root.join("media")),
        youtube_provider: ProviderKind::Fixture,
        ..Settings::default()
    }
}

fn save_speech(app: &Investigator, video: &str, origin: &str, method: Option<&str>, rows: &[(f64, f64, &str)]) -> String {
    let mut provenance = Provenance::new(origin);
    if let Some(method) = method {
        provenance.extraction_method = method.into();
    }
    let rows = rows.iter().map(|&(start, end, text)| said(start, end, text)).collect();
    app.store.save(video, rows, provenance, &[], false, false).unwrap().source_id
}

/// Store a visual run whose every passage has a frame of its own.
fn save_screen(app: &Investigator, root: &Path, video: &str, origin: &str, rows: &[(f64, f64, &str)]) -> String {
    let stage = root.join(format!("stage-{}", hex::encode(Sha256::digest(origin.as_bytes()))));
    fs::create_dir(&stage).unwrap();
    let frames: Vec<Kept> = rows
        .iter()
        .enumerate()
        .map(|(index, &(time, _, text))| {
            let image = format!("synthetic image {origin} {index} {text}").into_bytes();
            let sha256 = hex::encode(Sha256::digest(&image));
            fs::write(stage.join(&sha256), &image).unwrap();
            Kept {
                time,
                sha256,
                bytes: image.len() as u64,
                width: 1280,
                height: 720,
                reason: if index == 0 { Reason::First } else { Reason::Text },
            }
        })
        .collect();
    let passages: Vec<TextPassage> = rows
        .iter()
        .zip(&frames)
        .map(|(&(start, end, text), frame)| TextPassage {
            start,
            end,
            text: text.into(),
            confidence: 0.9,
            frame: frame.sha256.clone(),
            boxes: vec![[[10, 10], [600, 10], [600, 60], [10, 60]]],
        })
        .collect();
    let mut provenance = Provenance::new(origin);
    provenance.extraction_method = "video-frames".into();
    provenance.acquisition = Some(Acquisition {
        method: "local_video".into(),
        sha256: "a".repeat(64),
        alignment: "video_stream".into(),
        video_duration_ms: 130_000,
        decoded_samples_16khz: 0,
        stream_offset_ms: None,
    });
    visual::save(
        &app.store,
        VisualRun {
            video,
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
    .unwrap()
    .source_id
}

fn rig() -> Rig {
    let dir = TempDir::new().unwrap();
    let app = Investigator::new(settings(dir.path())).unwrap();
    let speech = save_speech(&app, VIDEO, "Synthetic captions", None, NARRATION);
    let visual = save_screen(&app, dir.path(), VIDEO, "Synthetic recording", SCREEN);
    Rig { dir, app, speech, visual }
}

fn call(app: &Investigator, args: Value) -> Value {
    call_tool(app, None, "find_mismatches", args.as_object().unwrap())
}

fn ok(app: &Investigator, args: Value) -> Value {
    let reply = call(app, args);
    assert_eq!(reply["isError"], false, "{reply}");
    reply["structuredContent"].clone()
}

fn refused(app: &Investigator, args: Value) -> String {
    let reply = call(app, args);
    assert_eq!(reply["isError"], true, "{reply}");
    reply["content"][0]["text"].as_str().unwrap().to_string()
}

/// Every compact row as (kind, qualifier, speech ordinal, speech values,
/// screen ordinal, screen values, frame ordinal).
fn rows(page: &Value) -> Vec<(String, Value, String, Value, String, Value, Value)> {
    assert_eq!(
        page["columns"],
        json!([
            "kind", "qualifier", "speech_ref", "speech_start", "speech_end", "speech_values", "screen_ref",
            "screen_start", "screen_end", "screen_values", "frame_ref"
        ])
    );
    page["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row[0].as_str().unwrap().to_string(),
                row[1].clone(),
                row[2].as_str().unwrap().to_string(),
                row[5].clone(),
                row[6].as_str().unwrap().to_string(),
                row[9].clone(),
                row[10].clone(),
            )
        })
        .collect()
}

fn row(kind: &str, qualifier: Value, speech: &str, said: Value, screen: &str, shown: Value) -> (String, Value, String, Value, String, Value, Value) {
    (kind.into(), qualifier, speech.into(), said, screen.into(), shown, json!(format!("f{screen}")))
}

#[test]
fn planted_conflicts_are_candidates_and_agreeing_or_distant_pairs_are_not() {
    let rig = rig();
    let page = ok(&rig.app, json!({"video": VIDEO}));
    assert_eq!(
        rows(&page),
        vec![
            // The year on screen is not the year in the narration.
            row("date", Value::Null, "1", json!(["1976"]), "1", json!(["1972"])),
            // Two amounts in dollars, written two ways.
            row("amount", json!("usd"), "3", json!(["200 dollars"]), "3", json!(["$250"])),
            // Romanian scale words and the currency are read by the same rules.
            row("amount", json!("ron"), "5", json!(["5 milioane lei"]), "5", json!(["7 milioane lei"])),
        ],
        "{page}"
    );
    // 500 beside 500, and 3 mii beside 3.000, agree. 1980 and 1985 are
    // fifteen seconds apart. Without entities, brand names are not compared.
    assert_eq!((&page["total"], &page["truncated"], &page["next_offset"]), (&json!(3), &json!(false), &Value::Null));
    assert_eq!(page["format"], "compact");
    assert_eq!(page["method"], "lexical-v2");
    assert_eq!(page["verification_status"], "unverified");
    assert_eq!(page["video_id"], VIDEO);
    assert_eq!(page["speech_source_id"], rig.speech.as_str());
    assert_eq!(page["visual_source_id"], rig.visual.as_str());
    assert_eq!(page["source_counts"], json!({"speech": 1, "visual": 1}));
    assert_eq!(page["window_seconds"], 5.0);
    assert_eq!(page["incomplete_passages"], 0);
    // Times travel with every row.
    let first = &page["candidates"][0];
    assert_eq!((&first[3], &first[4], &first[7], &first[8]), (&json!(0.0), &json!(5.0), &json!(1.0), &json!(6.0)));

    // A wider window reaches the year shown fifteen seconds later.
    let wide = ok(&rig.app, json!({"video": VIDEO, "window_seconds": 15}));
    assert_eq!(wide["total"], 4, "{wide}");
    assert_eq!(rows(&wide)[2], row("date", Value::Null, "4", json!(["1980"]), "4", json!(["1985"])));
    // One second short of the gap does not.
    assert_eq!(ok(&rig.app, json!({"video": VIDEO, "window_seconds": 14}))["total"], 3);
}

#[test]
fn a_candidate_names_both_citations_the_frame_the_times_and_the_spans() {
    let rig = rig();
    let (speech, visual) = (&rig.speech, &rig.visual);
    let page = ok(&rig.app, json!({"video": VIDEO, "format": "standard"}));
    assert!(page.get("columns").is_none());
    let year = &page["candidates"][0];
    assert_eq!(year["kind"], "date");
    assert_eq!(year["verification_status"], "unverified");
    assert_eq!(year["frame"], format!("{visual}:f1"));
    assert_eq!(
        year["speech"],
        json!({
            "evidence_id": format!("{speech}:1"),
            "start": 0.0,
            "end": 5.0,
            "text": NARRATION[0].2,
            "timestamp_url": format!("https://www.youtube.com/watch?v={VIDEO}&t=0s"),
            "values": [{"text": "1976", "start": 27, "end": 31}],
        })
    );
    assert_eq!(
        year["screen"],
        json!({
            "evidence_id": format!("{visual}:1"),
            "frame": format!("{visual}:f1"),
            "confidence": 0.9,
            "start": 1.0,
            "end": 6.0,
            "text": "FOUNDED 1972",
            "timestamp_url": format!("https://www.youtube.com/watch?v={VIDEO}&t=1s"),
            "values": [{"text": "1972", "start": 8, "end": 12}],
        })
    );
    assert!(year.get("unit").is_none() && year.get("entity_kind").is_none());
    let price = &page["candidates"][1];
    assert_eq!((&price["kind"], &price["unit"]), (&json!("amount"), &json!("usd")));
    // Offsets count characters, so they hold after a Romanian letter.
    let budget = &page["candidates"][2];
    assert_eq!(budget["unit"], "ron");
    assert_eq!(budget["speech"]["values"], json!([{"text": "5 milioane lei", "start": 18, "end": 32}]));

    // Each citation resolves, and the frame is the one the text was read from.
    for cited in [&year["speech"]["evidence_id"], &year["screen"]["evidence_id"], &year["frame"]] {
        let found = call_tool(&rig.app, None, "get_evidence", json!({"evidence_id": cited}).as_object().unwrap());
        assert_eq!(found["isError"], false, "{found}");
    }

    // Full adds the provenance of both passages.
    let full = ok(&rig.app, json!({"video": VIDEO, "format": "full", "limit": 1}));
    let whole = &full["candidates"][0];
    assert_eq!(whole["speech"]["origin"], "Synthetic captions");
    assert_eq!(whole["speech"]["modality"], "speech");
    assert_eq!(whole["screen"]["origin"], "Synthetic recording");
    assert_eq!(whole["screen"]["modality"], "ocr");
    assert_eq!(whole["screen"]["values"][0]["text"], "1972");
}

#[test]
fn supplied_entities_of_one_kind_that_differ_are_candidates() {
    let rig = rig();
    let page = ok(&rig.app, json!({"video": VIDEO, "entities": ["Gibson", "Fender"]}));
    assert_eq!(page["total"], 4, "{page}");
    // Gibson is said while a Fender is on screen. Fender beside Fender agrees.
    assert_eq!(rows(&page)[3], row("entity", json!("other"), "7", json!(["Gibson"]), "7", json!(["FENDER"])));
    let standard = ok(&rig.app, json!({"video": VIDEO, "entities": ["Gibson", "Fender"], "format": "standard", "offset": 3}));
    let brand = &standard["candidates"][0];
    assert_eq!((&brand["kind"], &brand["entity_kind"]), (&json!("entity"), &json!("other")));
    assert_eq!(brand["speech"]["values"], json!([{"text": "Gibson", "start": 12, "end": 18, "entities": ["Gibson"]}]));
    assert_eq!(brand["screen"]["values"], json!([{"text": "FENDER", "start": 0, "end": 6, "entities": ["Fender"]}]));

    // Entities of different kinds are not compared with each other.
    let kinds = json!([{"name": "Gibson", "kind": "organization"}, {"name": "Fender", "kind": "person"}]);
    assert_eq!(ok(&rig.app, json!({"video": VIDEO, "entities": kinds}))["total"], 3);
    // An alias stands for its entity, so the two sides name the same one.
    let alias = json!([{"name": "Gibson", "aliases": ["Fender"]}]);
    assert_eq!(ok(&rig.app, json!({"video": VIDEO, "entities": alias}))["total"], 3);
    // The checks are the ones analyze makes.
    let many: Vec<String> = (0..33).map(|n| format!("Name {n}")).collect();
    assert_eq!(refused(&rig.app, json!({"video": VIDEO, "entities": many})), "At most 32 entities allowed");
    assert!(
        refused(&rig.app, json!({"video": VIDEO, "entities": [{"name": "X", "kind": "planet"}]}))
            .contains("expected one of person, organization, place, legislation, other")
    );
}

#[test]
fn captions_on_screen_that_repeat_the_narration_are_not_reported() {
    let dir = TempDir::new().unwrap();
    let app = Investigator::new(settings(dir.path())).unwrap();
    // Burned-in captions: every line is on screen while it is said, so each
    // line also lies within the window of the lines before and after it.
    let lines: &[(f64, f64, &str)] = &[
        (0.0, 4.0, "In 1976 it began with 12 people"),
        (4.0, 8.0, "and in 1980 it ended with 40"),
        (8.0, 12.0, "after 3 good years"),
        // One caption that does not say what the narration says.
        (30.0, 34.0, "It was sold in 1990"),
    ];
    let mut captions = lines.to_vec();
    captions[3].2 = "It was sold in 1991";
    save_speech(&app, VIDEO, "Synthetic captions", None, lines);
    save_screen(&app, dir.path(), VIDEO, "Synthetic recording", &captions);
    let page = ok(&app, json!({"video": VIDEO}));
    assert_eq!(rows(&page), vec![row("date", Value::Null, "4", json!(["1990"]), "4", json!(["1991"]))], "{page}");
}

#[test]
fn layout_numbers_names_rounding_and_numbers_in_words_are_not_reported() {
    let dir = TempDir::new().unwrap();
    let app = Investigator::new(settings(dir.path())).unwrap();
    save_speech(&app, VIDEO, "Synthetic narration", None, &[
        // Beside a code listing with a margin of line numbers and a counter.
        (0.0, 4.0, "It was trained on 6.5 million proofs"),
        // Rounded percentages, as a narrator reads them.
        (20.0, 24.0, "Accuracy rose from 8% to 48 percent"),
        // A model name beside a matrix.
        (40.0, 44.0, "GPT-6 solves it"),
        // A number in words beside the digit, with another number near it.
        (60.0, 64.0, "It found four of the 30 proofs"),
        // Still a candidate: the percentage on screen is not a rounding.
        (80.0, 84.0, "It solved 60% of them"),
        // Still a candidate: a bare number on a line with words.
        (100.0, 104.0, "It ran for 12 hours"),
    ]);
    save_screen(&app, dir.path(), VIDEO, "Synthetic recording", &[
        (0.0, 4.0, "41\n42 theorem add_zero (n : Nat) : n + 0 = n := by\n43   simp\n44 end\n1 goal"),
        (20.0, 24.0, "7.9%\nbefore\n48.1%\nafter"),
        (40.0, 44.0, "0.2 0.6 0.1\n0.7 0.3 0.9\n3"),
        (60.0, 64.0, "4 / 31 proofs found"),
        (80.0, 84.0, "Solved: 52.4%"),
        (100.0, 104.0, "Runtime: 21 hours"),
    ]);
    let page = ok(&app, json!({"video": VIDEO}));
    assert_eq!(
        rows(&page),
        vec![
            row("amount", json!("percent"), "5", json!(["60%"]), "5", json!(["52.4%"])),
            row("number", Value::Null, "6", json!(["12"]), "6", json!(["21"])),
        ],
        "{page}"
    );
}

#[test]
fn one_speech_version_and_one_visual_run_are_compared_and_named() {
    let rig = rig();
    let app = &rig.app;
    // A speech-recognition run that heard the year the screen shows.
    let mut heard = NARRATION.to_vec();
    heard[0].2 = "The company was founded in 1972 in a small workshop.";
    let asr = save_speech(app, VIDEO, "Synthetic recognition", Some(ASR_METHOD), &heard);
    // A later visual run that read a different price.
    let mut read = SCREEN.to_vec();
    read[2].2 = "PRICE $200";
    let rerun = save_screen(app, rig.dir.path(), VIDEO, "Synthetic second run", &read);
    let elsewhere = save_speech(app, OTHER, "Synthetic captions", None, &[(0.0, 5.0, "Another video from 1999")]);

    let pairs = |page: &Value| -> Vec<(String, String)> {
        rows(page).into_iter().map(|row| (row.0, row.2)).collect()
    };
    let named = |page: &Value| (page["speech_source_id"].clone(), page["visual_source_id"].clone());
    // By default: the speech-recognition run and the newest visual run.
    let page = ok(app, json!({"video": VIDEO}));
    assert_eq!(named(&page), (json!(asr), json!(rerun)));
    assert_eq!(page["source_counts"], json!({"speech": 2, "visual": 2}));
    assert_eq!(pairs(&page), vec![("amount".to_string(), "5".to_string())]);
    // Naming a transcript keeps the default visual run.
    let page = ok(app, json!({"video": VIDEO, "source_ids": [rig.speech]}));
    assert_eq!(named(&page), (json!(rig.speech), json!(rerun)));
    assert_eq!(pairs(&page), vec![("date".to_string(), "1".to_string()), ("amount".to_string(), "5".to_string())]);
    // Naming a visual run keeps the default transcript.
    let page = ok(app, json!({"video": VIDEO, "source_ids": [rig.visual]}));
    assert_eq!(named(&page), (json!(asr), json!(rig.visual)));
    assert_eq!(pairs(&page), vec![("amount".to_string(), "3".to_string()), ("amount".to_string(), "5".to_string())]);
    // Naming one of each compares exactly those.
    let page = ok(app, json!({"video": VIDEO, "source_ids": [rig.visual, rig.speech]}));
    assert_eq!(named(&page), (json!(rig.speech), json!(rig.visual)));
    assert_eq!(page["total"], 3);

    // A source of another video, an unknown one and an expired one are refused.
    assert_eq!(
        refused(app, json!({"video": VIDEO, "source_ids": [elsewhere]})),
        "source_ids must name sources of this video"
    );
    assert_eq!(
        refused(app, json!({"video": VIDEO, "source_ids": ["f".repeat(64)]})),
        "Source unavailable or expired"
    );
    let db = Connection::open(rig.dir.path().join("evidence.db")).unwrap();
    let expire = |id: &str| {
        db.execute("UPDATE sources SET expires_at='2000-01-01T00:00:00.000000+00:00' WHERE id=?", [id]).unwrap()
    };
    expire(&rerun);
    assert_eq!(refused(app, json!({"video": VIDEO, "source_ids": [rerun]})), "Source unavailable or expired");
    // An expired run is never chosen: the earlier one is compared again.
    let page = ok(app, json!({"video": VIDEO}));
    assert_eq!(named(&page), (json!(asr), json!(rig.visual)));
    assert_eq!(page["source_counts"], json!({"speech": 2, "visual": 1}));

    // A video needs a transcript and a visual run.
    expire(&rig.visual);
    assert_eq!(
        refused(app, json!({"video": VIDEO})),
        "No on-screen text is stored for this video. Run a visual job on it first"
    );
    let only_screen = save_screen(app, rig.dir.path(), OTHER, "Synthetic third run", &[(0.0, 5.0, "1998")]);
    expire(&elsewhere);
    assert_eq!(
        refused(app, json!({"video": OTHER})),
        "No transcript is stored for this video. Ingest its captions or transcribe it first"
    );
    assert_eq!(
        refused(app, json!({"video": OTHER, "source_ids": [only_screen]})),
        "No transcript is stored for this video. Ingest its captions or transcribe it first"
    );
}

#[test]
fn pages_and_arguments_are_bounded() {
    let rig = rig();
    let app = &rig.app;
    let first = ok(app, json!({"video": VIDEO, "limit": 2}));
    assert_eq!((&first["total"], &first["truncated"], &first["next_offset"]), (&json!(3), &json!(true), &json!(2)));
    assert_eq!(first["candidates"].as_array().unwrap().len(), 2);
    let rest = ok(app, json!({"video": VIDEO, "limit": 2, "offset": 2}));
    assert_eq!((&rest["total"], &rest["truncated"], &rest["next_offset"]), (&json!(3), &json!(false), &Value::Null));
    assert_eq!(rows(&rest)[0].0, "amount");
    let past = ok(app, json!({"video": VIDEO, "offset": 10}));
    assert_eq!((&past["total"], &past["candidates"]), (&json!(3), &json!([])));
    // A video URL is accepted as elsewhere.
    assert_eq!(ok(app, json!({"video": format!("https://www.youtube.com/watch?v={VIDEO}")}))["total"], 3);

    for (args, message) in [
        (json!({"video": VIDEO, "window_seconds": 0.5}), "window_seconds must be between 1 and 60"),
        (json!({"video": VIDEO, "window_seconds": 61}), "window_seconds must be between 1 and 60"),
        (json!({"video": VIDEO, "limit": 0}), "Limit must be between 1 and 100"),
        (json!({"video": VIDEO, "limit": 101}), "Limit must be between 1 and 100"),
        (json!({"video": VIDEO, "offset": -1}), "Offset must be between 0 and 10000000"),
        (json!({"video": VIDEO, "format": "csv"}), "Expected format compact, standard or full"),
        (json!({"video": VIDEO, "source_ids": []}), "Expected 1–100 source_ids"),
        (json!({"video": OTHER}), "No transcript is stored for this video. Ingest its captions or transcribe it first"),
    ] {
        assert_eq!(refused(app, args.clone()), message, "{args}");
    }
    for extra in ["version", "modality", "path", "set_id"] {
        let mut args = json!({"video": VIDEO});
        args[extra] = json!("x");
        assert!(refused(app, args).starts_with(&format!("Unknown parameter '{extra}'")));
    }
    assert!(refused(app, json!({})).contains("video"));
}

#[test]
fn the_tool_is_read_only_and_offered_to_research_and_complete() {
    let tools = list_tools(None);
    let tool = tools.iter().find(|tool| tool["name"] == "find_mismatches").unwrap();
    assert_eq!(
        tool["annotations"],
        json!({"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false})
    );
    let description = tool["description"].as_str().unwrap();
    for said in ["unverified", "never a verdict", "speech-recognition error", "legitimately differ", "submit_finding"] {
        assert!(description.contains(said), "{said}");
    }
    let offered = |profile: McpProfile| profile_allowed(profile).is_none_or(|set| set.contains("find_mismatches"));
    assert!(!offered(McpProfile::Essential));
    assert!(offered(McpProfile::Research));
    assert!(offered(McpProfile::Complete));
    let roles: HashSet<bool> = [Role::Reader, Role::Worker, Role::Reviewer, Role::Administrator]
        .into_iter()
        .map(|role| role_tools(role).contains("find_mismatches"))
        .collect();
    assert_eq!(roles, HashSet::from([false]));
    assert!(role_tools(Role::Investigator).contains("find_mismatches"));

    // A call changes nothing in the workspace, not even a row of bookkeeping.
    let rig = rig();
    let db = Connection::open(rig.dir.path().join("evidence.db")).unwrap();
    let version = |db: &Connection| db.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0)).unwrap();
    let before = version(&db);
    for format in ["compact", "standard", "full"] {
        ok(&rig.app, json!({"video": VIDEO, "format": format, "entities": ["Gibson", "Fender"]}));
    }
    refused(&rig.app, json!({"video": OTHER}));
    assert_eq!(version(&db), before);
}

#[test]
fn the_cli_prints_the_same_candidates() {
    let rig = rig();
    let run = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_yt-investigator"))
            .env_clear()
            .env("EVIDENCE_DB", rig.dir.path().join("evidence.db"))
            .env("YOUTUBE_PROVIDER", "fixture")
            .arg("find-mismatches")
            .args(args)
            .output()
            .unwrap();
        (output.status.success(), String::from_utf8_lossy(&output.stdout).to_string(), String::from_utf8_lossy(&output.stderr).to_string())
    };
    let (success, stdout, stderr) = run(&[VIDEO]);
    assert!(success, "{stderr}");
    let printed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(printed, ok(&rig.app, json!({"video": VIDEO})));
    let (success, stdout, stderr) =
        run(&[VIDEO, "--window", "15", "--entities", r#"["Gibson","Fender"]"#, "--format", "standard", "--limit", "5", "--source-id", &rig.speech]);
    assert!(success, "{stderr}");
    let printed: Value = serde_json::from_str(&stdout).unwrap();
    // The wider window also reaches the year shown fifteen seconds late and
    // the second caption that names the other brand.
    assert_eq!((&printed["total"], &printed["truncated"], &printed["next_offset"]), (&json!(6), &json!(true), &json!(5)));
    assert_eq!(printed["speech_source_id"], rig.speech.as_str());
    assert_eq!(printed["candidates"][4]["entity_kind"], "other");
    let (success, _, stderr) = run(&[VIDEO, "--window", "0"]);
    assert!(!success);
    assert!(stderr.contains("window_seconds must be between 1 and 60"), "{stderr}");
}
