use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::db::{Store, check_actor_limit};
use crate::error::{Error, Result, check_range, parse_json};
use crate::evidence::{id_re, set_id_re, validate_origin};
use crate::ingestion::{IngestArgs, Investigator};
use crate::investigations::RETENTION_SECONDS;
use crate::providers::{Discovery, pacific_day_and_midnight, validate_channel_ref, validate_track_id};
use crate::results::{ResultRequest, check_set_capacity, research_results_with_lease, reserve_set};
use crate::search::{SearchOptions, search_clause};
use crate::sources;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRequest {
    #[serde(default)]
    pub search: Option<ResultRequest>,
    #[serde(default)]
    pub discovery: Option<Vec<String>>,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub published_after: Option<String>,
    #[serde(default)]
    pub published_before: Option<String>,
    #[serde(default = "default_budget")]
    pub daily_budget: i64,
    #[serde(default = "default_page_size")]
    pub page_size: usize,
    #[serde(default = "default_max_videos")]
    pub max_videos: usize,
    #[serde(default)]
    pub authorized_tracks: HashMap<String, String>,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub cancel: bool,
    #[serde(default = "default_steps")]
    pub steps: usize,
    #[serde(default = "default_seconds")]
    pub seconds: u64,
}

fn default_budget() -> i64 {
    10
}
fn default_page_size() -> usize {
    10
}
fn default_max_videos() -> usize {
    20
}
fn default_steps() -> usize {
    5
}
fn default_seconds() -> u64 {
    30
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn validate_run_request(raw: &Value) -> Result<RunRequest> {
    let mut req: RunRequest =
        parse_json(raw.clone(), "request")?;
    check_range("daily_budget", req.daily_budget, 1, 1_000_000)?;
    check_range("page_size", req.page_size, 1, 50)?;
    check_range("max_videos", req.max_videos, 1, 100)?;
    check_range("steps", req.steps, 1, 20)?;
    check_range("seconds", req.seconds, 1, 120)?;
    if req.authorized_tracks.len() > 100 {
        return Err(Error::validation("At most 100 authorized_tracks"));
    }
    for (vid, tid) in &req.authorized_tracks {
        if !id_re().is_match(vid) {
            return Err(Error::validation("Invalid video ID in authorized_tracks"));
        }
        validate_track_id(tid)?;
    }
    if let Some(ref origin) = req.origin {
        validate_origin(origin)?;
    }
    if let Some(ref ch) = req.channel_id {
        validate_channel_ref(ch)?;
    }
    if let Some(ref rid) = req.run_id {
        if !set_id_re().is_match(rid) {
            return Err(Error::invalid_hex_id("run_id"));
        }
        if let Some(obj) = raw.as_object() {
            for k in obj.keys() {
                if !matches!(k.as_str(), "run_id" | "cancel" | "steps" | "seconds") {
                    return Err(Error::validation("A resumed run uses its original plan"));
                }
            }
        }
        return Ok(req);
    }
    if req.cancel {
        return Err(Error::validation(
            "Start with a search query, or supply run_id to resume or cancel",
        ));
    }
    let Some(ref mut s) = req.search else {
        return Err(Error::validation(
            "Start with a search query, or supply run_id to resume or cancel",
        ));
    };
    s.validate()?;
    if s.query.is_none() || s.other_id.is_some() {
        return Err(Error::validation(
            "Start with a search query, or supply run_id to resume or cancel",
        ));
    }
    let q = s.query.as_deref().unwrap();
    let opts = SearchOptions {
        video: s.video.as_deref(),
        channel: s.channel.as_deref(),
        language: s.language.as_deref(),
        source_id: s.source_id.as_deref(),
        source_ids: s.source_ids.as_deref(),
        match_mode: s.match_mode,
        word_mode: s.word_mode,
        alternatives: s.alternatives.as_deref(),
        videos: s.videos.as_deref(),
        accent_insensitive: s.accent_insensitive,
        case_sensitive: s.case_sensitive,
        fuzzy: s.fuzzy,
        speakers: s.speakers.as_deref(),
        version: s.version,
        modality: s.modality.unwrap_or_default(),
    };
    search_clause(q, &opts)?;

    if let Some(ref disc) = req.discovery {
        if disc.is_empty() || disc.len() > 20 {
            return Err(Error::validation("Expected 1–20 discovery queries"));
        }
        let mut d = Discovery {
            query: Some(disc[0].clone()),
            channel_id: req
                .channel_id
                .as_ref()
                .filter(|c| c.starts_with("UC"))
                .cloned(),
            published_after: req.published_after.clone(),
            published_before: req.published_before.clone(),
            limit: req.page_size,
            page_token: None,
        };
        d.validate()?;
    } else if !req.authorized_tracks.is_empty()
        || req.channel_id.is_some()
        || req.published_after.is_some()
        || req.published_before.is_some()
    {
        return Err(Error::validation(
            "Discovery filters and caption imports require discovery queries",
        ));
    }
    if req.authorized_tracks.is_empty() == req.origin.is_some() {
        return Err(Error::validation(
            "Supply exact authorized video-to-track mappings and origin together",
        ));
    }
    Ok(req)
}

fn checkpoint(store: &Store, key: &str, lease: &str, progress: &Map<String, Value>) -> Result<()> {
    let db = store.connect()?;
    let raw = serde_json::to_string(progress).map_err(|e| Error::runtime(e.to_string()))?;
    let changed = db.execute(
        "UPDATE runs SET progress=? WHERE id=? AND lease=? AND until>? AND cancelled=0",
        rusqlite::params![raw, key, lease, now_unix()],
    )?;
    if changed == 0 {
        return Err(Error::validation("Run cancelled or lease expired"));
    }
    Ok(())
}

fn local_videos(store: &Store, search: &ResultRequest) -> Result<Vec<String>> {
    let modality = search.modality.unwrap_or_default();
    let mut conds = vec![sources::ACTIVE.to_string(), modality.sources().to_string()];
    let mut params: Vec<String> = Vec::new();
    if let Some(ref v) = search.video {
        conds.push("s.video=?".into());
        params.push(v.clone());
    }
    if let Some(ref vs) = search.videos {
        let marks = vec!["?"; vs.len()].join(",");
        conds.push(format!("s.video IN ({marks})"));
        params.extend(vs.iter().cloned());
    }
    if let Some(ref sid) = search.source_id {
        conds.push("s.id=?".into());
        params.push(sid.clone());
    }
    if let Some(ref sids) = search.source_ids {
        let marks = vec!["?"; sids.len()].join(",");
        conds.push(format!("s.id IN ({marks})"));
        params.extend(sids.iter().cloned());
    }
    if let Some(ref ch) = search.channel {
        conds.push("s.channel=?".into());
        params.push(ch.clone());
    }
    let db = store.connect()?;
    let stamp = sources::read_snapshot_sources(
        &db,
        search.source_id.as_deref(),
        search.source_ids.as_deref(),
        modality,
    )?;
    let mut all_p: Vec<String> = Vec::with_capacity(params.len() + 1);
    all_p.push(stamp);
    all_p.extend(params);
    let sql = format!(
        "SELECT DISTINCT s.video FROM sources s WHERE {} ORDER BY s.video",
        conds.join(" AND ")
    );
    let mut stmt = db.prepare(&sql)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(all_p.iter()), |r| {
            r.get::<_, String>(0)
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn check_active_capacity(db: &Connection, store: &Store, now: f64) -> Result<()> {
    let active: i64 = db.query_row("SELECT count(*) FROM runs WHERE until>?", [now], |r| r.get(0))?;
    let limit = store.settings.max_active_runs;
    if active >= limit as i64 {
        return Err(Error::validation(format!(
            "Workspace active run limit reached (MAX_ACTIVE_RUNS={limit}). Try again later"
        )));
    }
    Ok(())
}

fn check_start_capacity(db: &Connection, store: &Store, now: f64) -> Result<()> {
    // Match discovery retention even if this actor only starts local searches.
    db.execute(
        "DELETE FROM investigations WHERE created<=? AND coalesce(lease_until,0)<=? \
         AND NOT EXISTS (SELECT 1 FROM runs WHERE id=investigations.id AND until>?)",
        rusqlite::params![now as i64 - RETENTION_SECONDS, now, now],
    )?;
    check_actor_limit(
        db,
        "SELECT 1 FROM runs WHERE actor=?",
        &store.settings.agent_name,
        "MAX_RUNS_PER_ACTOR",
        store.settings.max_runs_per_actor,
    )?;
    check_active_capacity(db, store, now)
}

struct RunClaim {
    plan: RunRequest,
    progress: Map<String, Value>,
    reserved: bool,
}

fn claim_run(
    app: &Investigator,
    request: &RunRequest,
    key: &str,
    lease: &str,
) -> Result<RunClaim> {
    let store = &app.store;
    let actor = &store.settings.agent_name;
    let mut db = store.connect()?;
    let filters = if let Some(queries) = &request.discovery {
        // Never spend a handle lookup for an actor already at capacity. Roll back
        // this preflight before contacting the provider, then recheck under lock.
        if request.channel_id.as_deref().is_some_and(|id| id.starts_with('@')) {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = now_unix();
            check_start_capacity(&tx, store, now)?;
            if request.search.as_ref().is_some_and(|s| s.save) {
                check_set_capacity(&tx, store, now)?;
            }
            tx.rollback()?;
        }
        Some(app.investigations.prepare_start(
            queries,
            request.daily_budget,
            request.page_size,
            request.channel_id.as_deref(),
            request.published_after.as_deref(),
            request.published_before.as_deref(),
        )?)
    } else {
        None
    };

    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = now_unix();
    let until = now + 300.0;
    let (plan, progress) = if request.run_id.is_some() {
        let row: Option<(f64, String, String)> = tx
            .query_row(
                "SELECT until,plan,progress FROM runs WHERE id=? AND actor=? AND cancelled=0",
                rusqlite::params![key, actor],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((busy_until, plan_raw, prog_raw)) = row else {
            return Err(Error::validation("Run unavailable or cancelled"));
        };
        if busy_until > now {
            return Err(Error::validation(format!("Run busy. Resume run_id={key} later")));
        }
        check_active_capacity(&tx, store, now)?;
        let plan: RunRequest =
            serde_json::from_str(&plan_raw).map_err(|e| Error::runtime(e.to_string()))?;
        let progress: Map<String, Value> =
            serde_json::from_str(&prog_raw).map_err(|e| Error::runtime(e.to_string()))?;
        (plan, progress)
    } else {
        check_start_capacity(&tx, store, now)?;
        (request.clone(), Map::new())
    };

    // A resumed local run can reuse its previous set even at the limit.
    // If the citations change, save_set checks the new allocation itself.
    let reserved = plan.search.as_ref().is_some_and(|s| s.save) && !progress.contains_key("set_id");
    if reserved {
        reserve_set(&tx, store, lease, now, until)?;
    }
    if request.run_id.is_some() {
        tx.execute(
            "UPDATE runs SET lease=?,until=? WHERE id=?",
            rusqlite::params![lease, until, key],
        )?;
    } else {
        if let Some(filters) = filters {
            let (day, _) = pacific_day_and_midnight(now as i64);
            app.investigations.insert_start(
                &tx, key, now as i64, &day, request.daily_budget, &filters,
            )?;
        } else {
            tx.execute(
                "INSERT INTO investigations(id,provider,created,budget,day,spent,state) \
                 VALUES(?,'local',?,0,'',0,'complete')",
                rusqlite::params![key, now as i64],
            )?;
        }
        let plan_json = serde_json::to_string(request).map_err(|e| Error::runtime(e.to_string()))?;
        tx.execute(
            "INSERT INTO runs(id,actor,plan,lease,until) VALUES(?,?,?,?,?)",
            rusqlite::params![key, actor, plan_json, lease, until],
        )?;
    }
    tx.commit()?;
    Ok(RunClaim { plan, progress, reserved })
}

pub fn investigate(app: &Investigator, raw: &Value) -> Result<Value> {
    let request = validate_run_request(raw)?;
    let store = &app.store;
    let actor = &store.settings.agent_name;
    let key = request.run_id.clone().unwrap_or_else(|| Uuid::new_v4().simple().to_string());
    if request.cancel {
        let mut db = store.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM result_sets WHERE id=(SELECT 'pending:'||lease FROM runs WHERE id=? AND actor=?)",
            rusqlite::params![&key, actor],
        )?;
        let changed = tx.execute(
            "UPDATE runs SET cancelled=1,until=0,lease=NULL WHERE id=? AND actor=?",
            rusqlite::params![&key, actor],
        )?;
        if changed == 0 {
            return Err(Error::validation("Run unavailable"));
        }
        tx.commit()?;
        return Ok(json!({"run_id": key, "state": "cancelled"}));
    }

    let lease = Uuid::new_v4().simple().to_string();
    let RunClaim { plan, mut progress, reserved } = claim_run(app, &request, &key, &lease)?;
    let slot = reserved.then_some(lease.as_str());

    /// Frees the run when this attempt ends, including by a panic.
    struct Release<'a> {
        store: &'a Store,
        key: &'a str,
        lease: &'a str,
        reserved: bool,
    }
    impl Drop for Release<'_> {
        fn drop(&mut self) {
            if let Ok(db) = self.store.connect() {
                if self.reserved {
                    let _ = db.execute("DELETE FROM result_sets WHERE id='pending:'||?", [self.lease]);
                }
                let _ = db.execute(
                    "UPDATE runs SET lease=NULL,until=0 WHERE id=? AND lease=?",
                    rusqlite::params![self.key, self.lease],
                );
            }
        }
    }
    let _release = Release {
        store,
        key: &key,
        lease: &lease,
        reserved,
    };

    let run_res = (|| -> Result<Value> {
        let search_req = plan.search.clone().unwrap();
        let modality = search_req.modality.unwrap_or_default();
        if plan.discovery.is_none() {
            let all_videos = local_videos(store, &search_req)?;
            let accessible: Vec<String> = all_videos.iter().take(plan.max_videos).cloned().collect();
            let matching = if let Some(ref lang) = search_req.language {
                app.sources
                    .indexed_videos(&accessible, Some(lang), modality)?
            } else {
                accessible.clone()
            };
            let match_set: HashSet<&str> = matching.iter().map(String::as_str).collect();
            let untranslated: Vec<String> = accessible
                .iter()
                .filter(|v| !match_set.contains(v.as_str()))
                .cloned()
                .collect();
            let not_examined = all_videos.len() - accessible.len();
            let prev_set = progress.get("set_id").and_then(Value::as_str).map(ToString::to_string);
            let results = research_results_with_lease(
                store, search_req.clone(), None, prev_set.as_deref(), slot,
            )?;
            if let Some(new_sid) = results.get("set_id").and_then(Value::as_str) {
                if prev_set.as_deref() != Some(new_sid) {
                    progress.insert("set_id".into(), Value::String(new_sid.to_string()));
                    checkpoint(store, &key, &lease, &progress)?;
                }
            }
            let truncated = results
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let incomplete = !untranslated.is_empty() || not_examined > 0 || truncated;
            return Ok(json!({
                "run_id": key,
                "state": "complete",
                "scope": "local_index",
                "results": results,
                "coverage": {
                    "indexed": all_videos.len(),
                    "accessible": accessible,
                    "inaccessible": [],
                    "not_attempted": [],
                    "untranslated": untranslated,
                    "requested_language": search_req.language,
                    "unindexed": [],
                    "failed": {},
                    "not_examined": not_examined,
                    "translation": "not_attempted",
                },
                "incomplete": incomplete,
            }));
        }

        let deadline = Instant::now() + Duration::from_secs(request.seconds);
        let mut remaining = request.steps;
        let mut status = app.investigations.status(&key, plan.max_videos as i64, 0)?;
        while matches!(
            status.state.as_str(),
            "ready" | "provider_error" | "access_denied"
        ) && remaining > 0
            && Instant::now() < deadline
        {
            checkpoint(store, &key, &lease, &progress)?;
            status = app.investigations.resume(&key)?;
            remaining -= 1;
            if status.state != "ready" {
                break;
            }
        }
        let budget_limited = status.state == "budget_exhausted";
        if status.state != "complete" {
            return Ok(json!({
                "run_id": key,
                "state": status.state,
                "discovered": status.total_videos,
                "spent": status.spent,
                "budget_limited": budget_limited,
                "retry_after": status.retry_after,
                "message": status.message,
                "incomplete": true,
            }));
        }
        status = app.investigations.status(&key, plan.max_videos as i64, 0)?;
        let videos: Vec<String> = status.videos.iter().map(|m| m.video_id.clone()).collect();
        for video in &videos {
            if progress.contains_key(video) {
                continue;
            }
            if let Some(tid) = plan.authorized_tracks.get(video) {
                if remaining == 0 || Instant::now() >= deadline {
                    return Ok(json!({
                        "run_id": key,
                        "state": "ready",
                        "discovered": status.total_videos,
                        "spent": status.spent,
                        "budget_limited": budget_limited,
                        "retry_after": status.retry_after,
                        "processed": progress.len(),
                        "incomplete": true,
                    }));
                }
                checkpoint(store, &key, &lease, &progress)?;
                remaining -= 1;
                let origin = plan.origin.as_deref().unwrap_or("");
                match app.ingest(
                    video,
                    origin,
                    IngestArgs {
                        track_id: Some(tid),
                        ..Default::default()
                    },
                ) {
                    Ok(_) => {
                        progress.insert(video.clone(), Value::String("imported".into()));
                    }
                    Err(e @ (Error::Provider { .. } | Error::DailyBudget { .. })) => {
                        if let Some(ra) = e.retry_after() {
                            return Ok(json!({
                                "run_id": key,
                                "state": "cooldown",
                                "discovered": status.total_videos,
                                "spent": status.spent,
                                "budget_limited": budget_limited,
                                "retry_after": ra,
                                "incomplete": true,
                            }));
                        }
                        let tag = if matches!(e.http_status(), 401 | 403) {
                            "access_denied"
                        } else {
                            "provider_error"
                        };
                        progress.insert(video.clone(), Value::String(tag.into()));
                    }
                    Err(_) => {
                        progress.insert(video.clone(), Value::String("invalid_transcript".into()));
                    }
                }
                checkpoint(store, &key, &lease, &progress)?;
            }
        }

        let available = app.sources.indexed_videos(&videos, None, modality)?;
        let avail_set: HashSet<&str> = available.iter().map(String::as_str).collect();
        let missing: Vec<String> = videos
            .iter()
            .filter(|v| !avail_set.contains(v.as_str()))
            .cloned()
            .collect();
        let matching = if let Some(ref lang) = search_req.language {
            app.sources.indexed_videos(&available, Some(lang), modality)?
        } else {
            available.clone()
        };
        let match_set: HashSet<&str> = matching.iter().map(String::as_str).collect();
        let untranslated: Vec<String> = available
            .iter()
            .filter(|v| !match_set.contains(v.as_str()))
            .cloned()
            .collect();
        let mut failures: Map<String, Value> = Map::new();
        for (v, st) in &progress {
            if st.as_str() != Some("imported") {
                failures.insert(v.clone(), st.clone());
            }
        }
        let inaccessible: Vec<String> = missing
            .iter()
            .filter(|v| failures.contains_key(*v))
            .cloned()
            .collect();
        let not_attempted: Vec<String> = missing
            .iter()
            .filter(|v| !failures.contains_key(*v))
            .cloned()
            .collect();
        checkpoint(store, &key, &lease, &progress)?;
        let results = research_results_with_lease(
            store, search_req.clone(), Some(&available), None, slot,
        )?;
        let truncated = results
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let not_examined = status.total_videos - videos.len() as i64;
        let incomplete = !missing.is_empty()
            || !untranslated.is_empty()
            || !failures.is_empty()
            || not_examined > 0
            || truncated;
        Ok(json!({
            "run_id": key,
            "state": status.state,
            "discovered": status.total_videos,
            "spent": status.spent,
            "budget_limited": budget_limited,
            "retry_after": status.retry_after,
            "results": results,
            "coverage": {
                "indexed": available.len(),
                "accessible": available,
                "inaccessible": inaccessible,
                "not_attempted": not_attempted,
                "untranslated": untranslated,
                "requested_language": search_req.language,
                "unindexed": missing,
                "failed": failures,
                "not_examined": not_examined,
                "translation": "not_attempted",
            },
            "incomplete": incomplete,
        }))
    })();
    run_res
}
