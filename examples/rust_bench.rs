//! Repeatable offline benchmark of indexing, retrieval and analysis.

use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::time::Instant;

use serde_json::{Value, json};
use tempfile::TempDir;

use youtube_investigator::analysis::{AnalysisRequest, Entity, EntityInput, analyze};
use youtube_investigator::config::{ProviderKind, Settings};
use youtube_investigator::db::Store;
use youtube_investigator::evidence::{Provenance, Segment};
use youtube_investigator::operations::measured;
use youtube_investigator::parsers::{Format, parse_document};
use youtube_investigator::results::{ResultFormat, ResultRequest, research_results};
use youtube_investigator::search::{MatchMode, SearchOptions, WordMode};
use youtube_investigator::semantic::{SemanticRequest, semantic_search};

fn pct(mut vals: Vec<f64>, p: usize) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let idx = ((p * vals.len()).div_ceil(100)).saturating_sub(1);
    (vals[idx] * 1000.0).round() / 1000.0
}

fn stats(vals: &[f64], wall_s: Option<f64>) -> Value {
    let mean_ms = if vals.is_empty() {
        0.0
    } else {
        vals.iter().sum::<f64>() / vals.len() as f64
    };
    let total_s = wall_s.unwrap_or_else(|| vals.iter().sum::<f64>() / 1000.0);
    let cps = if total_s > 0.0 {
        vals.len() as f64 / total_s
    } else {
        0.0
    };
    json!({
        "n": vals.len(),
        "mean_ms": (mean_ms * 1000.0).round() / 1000.0,
        "p50_ms": pct(vals.to_vec(), 50),
        "p95_ms": pct(vals.to_vec(), 95),
        "max_ms": (vals.iter().copied().fold(0.0f64, f64::max) * 1000.0).round() / 1000.0,
        "calls_per_sec": (cps * 10.0).round() / 10.0,
    })
}

fn settings(db: PathBuf) -> Settings {
    let mut s = Settings::default();
    s.evidence_db = db;
    s.youtube_provider = ProviderKind::Fixture;
    s.reader_pool_size = 8;
    s
}

fn seed_multilingual(store: &Store, videos: usize, passages: usize) -> Vec<String> {
    let mut prov = Provenance::new("Synthetic v1.0 profiling corpus");
    prov.extraction_method = "fixture".into();
    prov.language = Some("en".into());
    prov.languages = Some(vec!["en".into(), "ro".into(), "ja".into()]);
    prov.channel = Some("SyntheticProfileChannel".into());
    prov.title = Some("Synthetic Profiling Record".into());
    prov.published_at = Some("2026-01-15T12:00:00Z".into());

    let mut sources = Vec::with_capacity(videos);
    for i in 0..videos {
        let mut rows = Vec::with_capacity(passages);
        for j in 0..passages {
            let mut text = format!(
                "Synthetic record{i} item{j} {}",
                if j % 10 == 0 { "budget" } else { "minutes" }
            );
            if j % 10 == 0 {
                text.push_str(if j % 20 == 0 {
                    " primărie universitate"
                } else {
                    " primarie universitati"
                });
            } else if j % 10 == 3 {
                text.push_str(" primarii asistenta");
            }
            if j % 50 == 0 {
                text.push_str(" AI policy EU");
            } else if j % 50 == 1 {
                text.push_str(" j'ai un avis sur ai");
            }
            if j == passages - 1 && i == videos - 1 {
                text.push_str(" 人工知能 予算案");
            } else if j % 25 == 0 {
                text.push_str(" 会議記録");
            }
            rows.push(Segment {
                start: (j * 3) as f64,
                end: (j * 3 + 3) as f64,
                text,
                speaker: None,
                confidence: None,
                language: None,
            });
        }
        let rec = store
            .save(&format!("syn{i:08}"), rows, prov.clone(), &[], false, false)
            .unwrap();
        sources.push(rec.source_id);
    }
    sources
}

fn bench_parsers() -> Value {
    let n = 10_000usize;
    let json_payload = serde_json::to_vec(
        &(0..n)
            .map(|i| json!({"start": (i*2) as f64, "end": (i*2+2) as f64, "text": format!("Segment {i} discussing budget policy")}))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let mut srt = String::new();
    let mut vtt = String::from("WEBVTT\n\n");
    let mut yt_s = String::from("Transcript\n");
    let mut yt_g = String::new();
    for i in 0..n {
        let s0 = i * 2;
        let s1 = s0 + 2;
        let (h0, m0, sec0) = (s0 / 3600, (s0 % 3600) / 60, s0 % 60);
        let (h1, m1, sec1) = (s1 / 3600, (s1 % 3600) / 60, s1 % 60);
        srt.push_str(&format!(
            "{}\n{:02}:{:02}:{:02},000 --> {:02}:{:02}:{:02},000\nSegment {i} discussing budget policy\n\n",
            i + 1, h0, m0, sec0, h1, m1, sec1
        ));
        vtt.push_str(&format!(
            "{:02}:{:02}:{:02}.000 --> {:02}:{:02}:{:02}.000\n<v Speaker1>Segment {i} discussing budget policy\n\n",
            h0, m0, sec0, h1, m1, sec1
        ));
        let ts = if h0 > 0 {
            format!("{h0}:{m0:02}:{sec0:02}")
        } else {
            format!("{m0}:{sec0:02}")
        };
        yt_s.push_str(&format!("{ts}\nSegment {i} discussing budget policy\n"));
        let mut parts = Vec::new();
        if h0 > 0 {
            parts.push(format!("{h0} {}", if h0 == 1 { "hour" } else { "hours" }));
        }
        if m0 > 0 {
            parts.push(format!("{m0} {}", if m0 == 1 { "minute" } else { "minutes" }));
        }
        if sec0 > 0 || (h0 == 0 && m0 == 0) {
            parts.push(format!("{sec0} {}", if sec0 == 1 { "second" } else { "seconds" }));
        }
        yt_g.push_str(&format!(
            "{ts}{}Segment {i} discussing budget policy\n",
            parts.join(", ")
        ));
    }

    let mut out = serde_json::Map::new();
    for (label, fmt, data) in [
        ("parse_json", Format::Json, json_payload.as_slice()),
        ("parse_srt", Format::Srt, srt.as_bytes()),
        ("parse_vtt", Format::Vtt, vtt.as_bytes()),
        ("parse_yt_standalone", Format::YtTranscript, yt_s.as_bytes()),
        ("parse_yt_glued_clipboard", Format::YtTranscript, yt_g.as_bytes()),
    ] {
        let t0 = Instant::now();
        let (rows, _) = parse_document(data, fmt, 100_000, None).unwrap();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(rows.len(), n);
        out.insert(
            label.into(),
            json!({"ms": (ms * 1000.0).round() / 1000.0, "segments_per_sec": ((n as f64 / (ms / 1000.0)) * 10.0).round() / 10.0}),
        );
    }
    Value::Object(out)
}

fn bench_analysis() -> Value {
    let dir = TempDir::new().unwrap();
    let store = Store::open(None, settings(dir.path().join("an.db"))).unwrap();
    let mut prov = Provenance::new("Synthetic analysis benchmark");
    prov.extraction_method = "fixture".into();
    prov.published_at = Some("2026-05-01T00:00:00Z".into());
    let mut segs = Vec::with_capacity(100);
    for i in 0..100 {
        let neg = if i % 2 == 1 { "not " } else { "" };
        let amt = format!("${} million", 10 + (i % 5));
        let day = format!("202{}-0{}-15", 4 + (i % 3), (i % 9) + 1);
        let text = format!(
            "In Bucharest and London on {day}, Minister Alpha said Law nr. {} will {neg}promise {amt} for AI and EU infrastructure projects. {}",
            100 + i % 10,
            "Additional policy discussion on fiscal allocation and regional oversight. ".repeat(9)
        );
        segs.push(Segment {
            start: (i * 10) as f64,
            end: (i * 10 + 9) as f64,
            text,
            speaker: Some(format!("SPEAKER_{}", i % 4)),
            confidence: None,
            language: None,
        });
    }
    let rec = store
        .save("abcdefghijk", segs, prov, &[], false, false)
        .unwrap();
    let eids: Vec<String> = (1..=100).map(|i| format!("{}:{i}", rec.source_id)).collect();
    let entities: Vec<EntityInput> = (0..32)
        .map(|k| {
            let name = match k {
                0 => "Minister Alpha".into(),
                1 => "AI".into(),
                2 => "EU".into(),
                _ => format!("Entity{k}"),
            };
            EntityInput::Full(Entity {
                name,
                kind: if k == 0 { "person".into() } else { "organization".into() },
                aliases: vec![format!("Alias{k}A"), format!("Alias{k}B")],
                case_sensitive: None,
            })
        })
        .collect();

    let mut lats = Vec::new();
    for _ in 0..5 {
        let t0 = Instant::now();
        let res = analyze(
            &store,
            AnalysisRequest {
                set_id: None,
                evidence_ids: Some(eids.clone()),
                entities: entities.clone(),
                speaker_mappings: Vec::new(),
                near_threshold: 0.75,
                format: "compact".into(),
            },
        )
        .unwrap();
        lats.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert!(res["potential_conflicts"].as_array().unwrap().len() > 100);
    }
    stats(&lats, None)
}

fn bench_semantic(db: &std::path::Path) -> Value {
    let dir = TempDir::new().unwrap();
    let model_path = dir.path().join("model_10000x64.json");
    let mut vectors = serde_json::Map::new();
    for i in 0..10_000usize {
        let phrase = match i {
            0 => "budget".into(),
            1 => "minutes".into(),
            2 => "synthetic".into(),
            _ => format!("record{i}"),
        };
        let vec: Vec<f64> = (0..64)
            .map(|d| ((((i + 1) * (d + 1)) as f64 * 0.13).sin() * 10_000.0).round() / 10_000.0)
            .collect();
        vectors.insert(phrase, json!(vec));
    }
    std::fs::write(
        &model_path,
        serde_json::to_vec(&json!({
            "name": "synthetic-10000x64",
            "revision": "v1-profile",
            "vectors": vectors,
            "translations": {},
        }))
        .unwrap(),
    )
    .unwrap();
    let mut s = settings(db.to_path_buf());
    s.semantic_model = Some(model_path);
    let store = Store::attach(db.to_path_buf(), s);
    let _guard = store.pooled();

    let req = SemanticRequest {
        query: "synthetic budget".into(),
        mode: "hybrid".into(),
        translate_to: None,
        rerank: false,
        video: None,
        source_id: None,
        language: None,
        candidate_limit: 500,
        limit: 20,
    };
    let t0 = Instant::now();
    let r0 = semantic_search(&store, req.clone()).unwrap();
    let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(r0["items"].as_array().unwrap().len(), 20);

    let mut warm = Vec::new();
    for _ in 0..10 {
        let t = Instant::now();
        let _ = semantic_search(&store, req.clone()).unwrap();
        warm.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    json!({
        "cold_ms": (cold_ms * 1000.0).round() / 1000.0,
        "warm": stats(&warm, None),
    })
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let videos: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(200);
    let passages: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(500);
    let iters: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(100);

    let dir = TempDir::new().unwrap();
    let db = dir.path().join("bench.sqlite3");
    let store = Store::open(None, settings(db.clone())).unwrap();
    let t_seed = Instant::now();
    let sources = seed_multilingual(&store, videos, passages);
    let seed_s = t_seed.elapsed().as_secs_f64();
    store.enable_wal().unwrap();
    let _pool_guard = store.pooled();

    // Layers
    let mut t_search = Vec::new();
    let mut t_lookup = Vec::new();
    let mut t_rr_c = Vec::new();
    let mut t_rr_f = Vec::new();
    for k in 0..iters {
        let q = format!("record{}", k % sources.len());
        let t0 = Instant::now();
        let rows = store.search(&q, &SearchOptions::default(), 5, 0).unwrap();
        t_search.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(rows.len(), 5);

        let eid = format!("{}:{}", sources[k % sources.len()], k % passages + 1);
        let t0 = Instant::now();
        let row = store.lookup(&eid).unwrap();
        t_lookup.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert!(row.is_some());

        let t0 = Instant::now();
        let _ = research_results(
            &store,
            ResultRequest {
                query: Some(q.clone()),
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
                save: false,
                max_bytes: 262_144,
                max_tokens: None,
            },
            None,
            None,
        )
        .unwrap();
        t_rr_c.push(t0.elapsed().as_secs_f64() * 1000.0);

        let t0 = Instant::now();
        let _ = research_results(
            &store,
            ResultRequest {
                query: Some(q),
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
                format: ResultFormat::Full,
                limit: 5,
                offset: 0,
                save: false,
                max_bytes: 262_144,
                max_tokens: None,
            },
            None,
            None,
        )
        .unwrap();
        t_rr_f.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    // Audit single-client & 32-thread burst
    let mut audit_s = settings(db.clone());
    audit_s.audit_calls = true;
    audit_s.actor_requests_per_minute = 10_000;
    let audit_store = Arc::new(Store::attach(db.clone(), audit_s));
    let mut t_audit = Vec::new();
    for k in 0..100 {
        let eid = format!("{}:{}", sources[k % sources.len()], k % passages + 1);
        let t0 = Instant::now();
        let _ = measured(&audit_store, "get_evidence", || {
            Ok(serde_json::to_value(audit_store.lookup(&eid)?.unwrap()).unwrap())
        })
        .unwrap();
        t_audit.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    let burst_bench = |with_audit: bool| -> Value {
        let barrier = Arc::new(Barrier::new(32));
        let mut handles = Vec::new();
        let t_wall = Instant::now();
        for c in 0..32usize {
            let b = Arc::clone(&barrier);
            let st = Arc::clone(&audit_store);
            let eid = format!("{}:{}", sources[c % sources.len()], c % passages + 1);
            handles.push(std::thread::spawn(move || {
                b.wait();
                let t0 = Instant::now();
                if with_audit {
                    let _ = measured(&st, "get_evidence", || {
                        Ok(serde_json::to_value(st.lookup(&eid)?.unwrap()).unwrap())
                    })
                    .unwrap();
                } else {
                    let _ = st.lookup(&eid).unwrap().unwrap();
                }
                t0.elapsed().as_secs_f64() * 1000.0
            }));
        }
        let lats: Vec<f64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        stats(&lats, Some(t_wall.elapsed().as_secs_f64()))
    };
    let burst_no_audit = burst_bench(false);
    let burst_audit = burst_bench(true);

    // UDF / broad queries
    let udf_cases: Vec<(&str, &str, SearchOptions<'_>, usize)> = vec![
        ("exact_broad_budget", "budget", SearchOptions::default(), 10),
        (
            "exact_case_sensitive_AI",
            "AI",
            SearchOptions {
                case_sensitive: true,
                ..Default::default()
            },
            10,
        ),
        (
            "romanian_broad_accent_sensitive",
            "primărie",
            SearchOptions {
                word_mode: WordMode::Romanian,
                accent_insensitive: false,
                ..Default::default()
            },
            5,
        ),
        (
            "romanian_broad_accent_insensitive",
            "primărie",
            SearchOptions {
                word_mode: WordMode::Romanian,
                accent_insensitive: true,
                ..Default::default()
            },
            5,
        ),
        (
            "romanian_phrase_broad",
            "primărie universitate",
            SearchOptions {
                match_mode: MatchMode::Phrase,
                word_mode: WordMode::Romanian,
                accent_insensitive: true,
                ..Default::default()
            },
            5,
        ),
        (
            "substring_rare_full_scan_sensitive",
            "人工知能",
            SearchOptions {
                word_mode: WordMode::Substring,
                accent_insensitive: false,
                ..Default::default()
            },
            5,
        ),
        (
            "substring_rare_full_scan_accent_insensitive",
            "人工知能",
            SearchOptions {
                word_mode: WordMode::Substring,
                accent_insensitive: true,
                ..Default::default()
            },
            5,
        ),
    ];
    let mut udf_out = serde_json::Map::new();
    for (label, q, opts, runs) in udf_cases {
        let mut lats = Vec::new();
        for _ in 0..runs {
            let t0 = Instant::now();
            let rows = store.search(q, &opts, 5, 0).unwrap();
            lats.push(t0.elapsed().as_secs_f64() * 1000.0);
            assert!(!rows.is_empty());
        }
        udf_out.insert(label.into(), stats(&lats, None));
    }

    let report = json!({
        "corpus": {
            "videos": videos,
            "passages_per_video": passages,
            "total_passages": videos * passages,
            "seed_seconds": (seed_s * 1000.0).round() / 1000.0,
            "database_bytes": std::fs::metadata(&db).unwrap().len(),
        },
        "layers": {
            "store_search_targeted": stats(&t_search, None),
            "store_lookup": stats(&t_lookup, None),
            "research_results_compact": stats(&t_rr_c, None),
            "research_results_full": stats(&t_rr_f, None),
            "measured_audit_lookup_wal": stats(&t_audit, None),
        },
        "concurrency": {
            "burst_32_lookup_audit_False": burst_no_audit,
            "burst_32_lookup_audit_True": burst_audit,
        },
        "udf": udf_out,
        "parsers": if videos * passages <= 100_000 { bench_parsers() } else { Value::Null },
        "analysis": if videos * passages <= 100_000 { bench_analysis() } else { Value::Null },
        "semantic": if videos * passages <= 100_000 { bench_semantic(&db) } else { Value::Null },
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
}
