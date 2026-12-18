use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use rusqlite::params_from_iter;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::db::Store;
use crate::error::{Error, Result};
use crate::evidence::{validate_language, validate_source_id, video_id};
use crate::imports::{metadata_stamp, open_import, read_open_import};
use crate::search::{
    MatchMode, Modality, SearchAlternative, WordMode, fold_nfc, keywords, language_condition, words,
};
use crate::sources;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SemanticRequest {
    pub query: String,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub translate_to: Option<String>,
    #[serde(default)]
    pub rerank: bool,
    #[serde(default)]
    pub video: Option<String>,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default = "default_cand_limit")]
    pub candidate_limit: usize,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

fn default_mode() -> String {
    "hybrid".to_string()
}
fn default_cand_limit() -> usize {
    250
}
fn default_limit() -> usize {
    20
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModel {
    name: String,
    revision: String,
    vectors: HashMap<String, Vec<f64>>,
    #[serde(default)]
    translations: HashMap<String, HashMap<String, String>>,
}

struct LoadedModel {
    vectors: HashMap<Vec<String>, Vec<f64>>,
    translations: HashMap<(Vec<String>, String), String>,
    width: usize,
    meta: Value,
}

#[derive(PartialEq, Eq, Hash)]
struct CacheKey {
    path: PathBuf,
    dev: u64,
    ino: u64,
    mtime_ns: i128,
    size: u64,
}

fn model_cache() -> &'static Mutex<HashMap<CacheKey, Arc<LoadedModel>>> {
    static CACHE: OnceLock<Mutex<HashMap<CacheKey, Arc<LoadedModel>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn tokens(text: &str) -> Vec<String> {
    words(&fold_nfc(text))
}

fn unit_vec(values: &[f64]) -> Result<Option<Vec<f64>>> {
    let mut sum_sq = 0.0f64;
    for &v in values {
        if !v.is_finite() {
            return Err(Error::validation("Invalid norm"));
        }
        sum_sq += v * v;
    }
    let norm = sum_sq.sqrt();
    if !norm.is_finite() {
        return Err(Error::validation("Invalid norm"));
    }
    if norm == 0.0 {
        return Ok(None);
    }
    Ok(Some(values.iter().map(|&v| v / norm).collect()))
}

fn load_model(path: Option<&Path>) -> Result<Arc<LoadedModel>> {
    let path = path.ok_or_else(|| {
        Error::validation(
            "Semantic search disabled. Configure SEMANTIC_MODEL with a local vector JSON file (see docs/semantic.md).",
        )
    })?;
    let bad = || {
        Error::validation("Invalid or unreadable SEMANTIC_MODEL. Check format and bounds")
    };
    const LIMIT: usize = 16 * 1024 * 1024;
    let parent = path.parent().ok_or_else(bad)?;
    let name = path.file_name().and_then(|s| s.to_str()).ok_or_else(bad)?;
    let file = open_import(Some(parent), name, LIMIT).map_err(|_| bad())?;
    let (dev, ino, size, mtime_ns, _) = metadata_stamp(&file).map_err(|_| bad())?;
    let key = CacheKey {
        path: path.to_path_buf(),
        dev,
        ino,
        mtime_ns,
        size,
    };
    if let Some(cached) = crate::db::readers::lock(model_cache()).get(&key) {
        return Ok(Arc::clone(cached));
    }

    let data = read_open_import(file, LIMIT).map_err(|_| bad())?;
    let raw: RawModel = serde_json::from_slice(&data).map_err(|_| bad())?;
    if raw.name.trim().is_empty()
        || raw.name.chars().count() > 256
        || raw.revision.trim().is_empty()
        || raw.revision.chars().count() > 256
        || raw.vectors.is_empty()
        || raw.vectors.len() > 50_000
        || raw.translations.len() > 10_000
    {
        return Err(bad());
    }
    let dim = raw.vectors.values().next().map(Vec::len).unwrap_or(0);
    if dim == 0 || dim > 1024 {
        return Err(bad());
    }
    let mut vectors = HashMap::with_capacity(raw.vectors.len());
    let mut width = 1usize;
    for (phrase, vec) in raw.vectors {
        if phrase.trim().is_empty() || phrase.chars().count() > 256 || vec.len() != dim {
            return Err(bad());
        }
        let k = tokens(&phrase);
        if k.is_empty() || k.len() > 8 || vectors.contains_key(&k) {
            return Err(bad());
        }
        let u = unit_vec(&vec).map_err(|_| bad())?.ok_or_else(bad)?;
        width = width.max(k.len());
        vectors.insert(k, u);
    }
    let mut translations = HashMap::new();
    for (phrase, targets) in raw.translations {
        let pk = tokens(&phrase);
        if pk.is_empty() {
            return Err(bad());
        }
        for (tag, text) in targets {
            if validate_language(&tag).is_err() || tokens(&text).is_empty() {
                return Err(bad());
            }
            let pair = (pk.clone(), tag.to_ascii_lowercase());
            if translations.contains_key(&pair) {
                return Err(bad());
            }
            translations.insert(pair, text);
        }
    }
    let sha = hex::encode(Sha256::digest(&data));
    let loaded = Arc::new(LoadedModel {
        vectors,
        translations,
        width,
        meta: json!({
            "name": raw.name,
            "revision": raw.revision,
            "sha256": sha,
            "dimensions": dim,
        }),
    });
    let mut cache = crate::db::readers::lock(model_cache());
    if cache.len() >= 8 {
        cache.clear();
    }
    cache.insert(key, Arc::clone(&loaded));
    Ok(loaded)
}

fn embed(words: &[String], vectors: &HashMap<Vec<String>, Vec<f64>>, width: usize) -> Option<Vec<f64>> {
    let mut seen: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut i = 0;
    while i < words.len() {
        let mut matched = false;
        let max_size = width.min(words.len() - i);
        for sz in (1..=max_size).rev() {
            let slice = &words[i..i + sz];
            if vectors.contains_key(slice) {
                seen.insert(slice.to_vec());
                i += sz;
                matched = true;
                break;
            }
        }
        if !matched {
            i += 1;
        }
    }
    if seen.is_empty() {
        return None;
    }
    let dim = vectors.get(seen.iter().next().unwrap())?.len();
    let mut acc = vec![0.0f64; dim];
    for key in &seen {
        let v = &vectors[key];
        for (a, &b) in acc.iter_mut().zip(v.iter()) {
            *a += b;
        }
    }
    unit_vec(&acc).ok().flatten()
}

pub fn semantic_search(store: &Store, request: SemanticRequest) -> Result<Value> {
    if !matches!(request.mode.as_str(), "semantic" | "hybrid") {
        return Err(Error::validation("mode must be semantic or hybrid"));
    }
    if !(1..=500).contains(&request.candidate_limit) || !(1..=100).contains(&request.limit) {
        return Err(Error::validation("Invalid limit or candidate_limit"));
    }
    if request.query.chars().count() > 1024 {
        return Err(Error::validation("Query exceeds 1024 characters"));
    }
    if request.query.trim().is_empty() {
        return Err(Error::validation(
            "Search query cannot be empty. Provide at least one word to search.",
        ));
    }
    if let Some(ref lang) = request.translate_to {
        validate_language(lang)?;
    }
    let model = load_model(store.settings.semantic_model.as_deref())?;
    let mut queries = vec![tokens(&request.query)];
    let mut translation: Option<Value> = None;
    let mut alt_vec: Option<Vec<SearchAlternative>> = None;
    if let Some(ref target_lang) = request.translate_to {
        let key = (queries[0].clone(), target_lang.to_ascii_lowercase());
        let Some(text) = model.translations.get(&key) else {
            return Err(Error::validation(
                "No dictionary translation for this query and target language",
            ));
        };
        translation = Some(json!({
            "language": target_lang,
            "text": text,
            "method": "query_dictionary",
        }));
        queries.push(tokens(text));
        alt_vec = Some(vec![SearchAlternative::Text(text.clone())]);
    }
    let expression = keywords(
        &request.query,
        MatchMode::Any,
        WordMode::Exact,
        alt_vec.as_deref(),
        false,
        false,
    )?;
    let embeddings: Vec<Vec<f64>> = queries
        .iter()
        .filter_map(|q| embed(q, &model.vectors, model.width))
        .collect();
    if embeddings.is_empty() {
        return Err(Error::validation(
            "Query has no usable embedding in SEMANTIC_MODEL",
        ));
    }

    // Candidate retrieval via pooled reader + fast bounded FTS5 range query (fixes 500x =M1 slowdown!)
    // Meaning is matched against what was said. On-screen text is left out.
    let mut filters = vec![
        sources::ACTIVE.to_string(),
        Modality::Speech.sources().to_string(),
    ];
    let mut params: Vec<String> = Vec::new();
    if let Some(ref sid) = request.source_id {
        validate_source_id(sid)?;
        filters.push("p.source_id=?".into());
        params.push(sid.clone());
    }
    if let Some(ref v) = request.video {
        filters.push("s.video=?".into());
        params.push(video_id(v)?);
    }
    if let Some(ref lang) = request.language {
        let (lsql, lparams) = language_condition(lang)?;
        filters.push(lsql);
        params.extend(lparams);
    }

    let (rows, lexical, partial) = {
        let conn = store.read()?;
        let stamp = sources::read_snapshot_sources(
            &conn,
            request.source_id.as_deref(),
            None,
            Modality::Speech,
        )?;
        if conn.is_autocommit() {
            conn.execute_batch("BEGIN")?;
        }
        let sql = format!(
            "SELECT p.id,p.source_id,p.ordinal,p.text FROM passages p \
             JOIN sources s ON s.id=p.source_id WHERE {} ORDER BY p.id LIMIT ?",
            filters.join(" AND ")
        );
        let mut all_params: Vec<rusqlite::types::Value> = Vec::with_capacity(params.len() + 2);
        all_params.push(rusqlite::types::Value::Text(stamp));
        for p in params {
            all_params.push(rusqlite::types::Value::Text(p));
        }
        all_params.push(rusqlite::types::Value::Integer(
            (request.candidate_limit + 1) as i64,
        ));
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut rows: Vec<(i64, String, i64, String)> = stmt
            .query_map(params_from_iter(all_params.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let partial = rows.len() > request.candidate_limit;
        if partial {
            rows.pop();
        }
        let mut lexical: HashMap<i64, usize> = HashMap::new();
        if !rows.is_empty() && request.mode == "hybrid" {
            let min_id = rows.first().unwrap().0;
            let max_id = rows.last().unwrap().0;
            let cand_set: HashSet<i64> = rows.iter().map(|r| r.0).collect();
            let mut fts_stmt = conn.prepare_cached(
                "SELECT rowid FROM transcript_fts WHERE transcript_fts MATCH ? \
                 AND rowid >= ? AND rowid <= ? ORDER BY bm25(transcript_fts),rowid",
            )?;
            let mut rank = 0usize;
            for rid_res in fts_stmt.query_map(rusqlite::params![&expression, min_id, max_id], |r| {
                r.get::<_, i64>(0)
            })? {
                let rid = rid_res?;
                if cand_set.contains(&rid) {
                    rank += 1;
                    lexical.insert(rid, rank);
                }
            }
        }
        (rows, lexical, partial)
    };

    struct Scored {
        cosine: Option<f64>,
        lexical_rank: Option<usize>,
        semantic_rank: Option<usize>,
        rrf: Option<f64>,
        rerank_score: Option<f64>,
    }

    let query_sets: Vec<HashSet<&str>> = queries
        .iter()
        .map(|q| q.iter().map(String::as_str).collect())
        .collect();

    let mut items: HashMap<i64, Scored> = HashMap::new();
    let mut positive: Vec<(i64, f64)> = Vec::new();
    let mut id_to_citation: HashMap<i64, String> = HashMap::with_capacity(rows.len());

    for (key, src_id, ordinal, text) in &rows {
        id_to_citation.insert(*key, format!("{src_id}:{ordinal}"));
        let pwords = tokens(text);
        let pvec = embed(&pwords, &model.vectors, model.width);
        let mut cosine = None;
        let mut is_pos = false;
        if let Some(pv) = pvec {
            let mut best = f64::NEG_INFINITY;
            for qv in &embeddings {
                let dot: f64 = qv.iter().zip(pv.iter()).map(|(a, b)| a * b).sum();
                if dot > best {
                    best = dot;
                }
            }
            let clamped = best.clamp(-1.0, 1.0);
            cosine = Some(clamped);
            if clamped > 0.0 {
                positive.push((*key, clamped));
                is_pos = true;
            }
        }
        let lex = lexical.get(key).copied();
        if !is_pos && lex.is_none() {
            continue;
        }
        let coverage = if request.rerank {
            let term_set: HashSet<&str> = pwords.iter().map(String::as_str).collect();
            let cov = query_sets
                .iter()
                .map(|qs| {
                    let hit = term_set.intersection(qs).count();
                    hit as f64 / qs.len().max(1) as f64
                })
                .fold(0.0f64, f64::max);
            Some(cov)
        } else {
            None
        };
        items.insert(
            *key,
            Scored {
                cosine,
                lexical_rank: lex,
                semantic_rank: None,
                rrf: None,
                rerank_score: coverage,
            },
        );
    }

    positive.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (rank_idx, (key, _)) in positive.iter().enumerate() {
        if let Some(item) = items.get_mut(key) {
            item.semantic_rank = Some(rank_idx + 1);
        }
    }
    let is_hybrid = request.mode == "hybrid";
    if is_hybrid {
        for item in items.values_mut() {
            let mut rrf = 0.0f64;
            if let Some(r) = item.lexical_rank {
                rrf += 1.0 / (60.0 + r as f64);
            }
            if let Some(r) = item.semantic_rank {
                rrf += 1.0 / (60.0 + r as f64);
            }
            item.rrf = Some(rrf);
        }
    }

    let mut ordered: Vec<i64> = items.keys().copied().collect();
    ordered.sort_by(|a, b| {
        let ia = &items[a];
        let ib = &items[b];
        let ra = ia.rerank_score.unwrap_or(0.0);
        let rb = ib.rerank_score.unwrap_or(0.0);
        let sa = if is_hybrid {
            ia.rrf.unwrap_or(0.0)
        } else {
            ia.cosine.unwrap_or(0.0)
        };
        let sb = if is_hybrid {
            ib.rrf.unwrap_or(0.0)
        } else {
            ib.cosine.unwrap_or(0.0)
        };
        rb.total_cmp(&ra).then_with(|| sb.total_cmp(&sa))
    });
    let total = items.len();
    let winners: Vec<i64> = ordered.into_iter().take(request.limit).collect();
    let winner_cids: Vec<String> = winners.iter().map(|k| id_to_citation[k].clone()).collect();
    let evidence = store.resolve(&winner_cids)?;
    let out_items: Vec<Value> = winners
        .iter()
        .zip(evidence.into_iter())
        .map(|(k, ev)| {
            let sc = &items[k];
            json!({
                "evidence": ev,
                "cosine": sc.cosine,
                "lexical_rank": sc.lexical_rank,
                "semantic_rank": sc.semantic_rank,
                "rrf": sc.rrf,
                "rerank_score": sc.rerank_score,
            })
        })
        .collect();

    Ok(json!({
        "model": model.meta,
        "mode": request.mode,
        "embedding": "longest_phrase_unit_mean_v1",
        "fusion": if is_hybrid { Value::String("bm25_any_cosine_rrf_60".into()) } else { Value::Null },
        "reranker": if request.rerank { Value::String("query_word_coverage".into()) } else { Value::Null },
        "query": request.query,
        "query_translation": translation,
        "candidates": rows.len(),
        "partial": partial,
        "total": total,
        "items": out_items,
    }))
}
