use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::error::{Error, Result, check_range, parse_json};
use crate::evidence::{set_id_re, video_id};
use crate::findings;
use crate::ingestion::Investigator;
use crate::investigations::RETENTION_SECONDS;
use crate::providers::{Discovery, pacific_day_and_midnight, validate_channel_ref};
use crate::search::{MatchMode, SearchOptions, WordMode, keywords};
use crate::sources;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorRequest {
    pub action: String,
    #[serde(default)]
    pub monitor_id: Option<String>,
    #[serde(default)]
    pub run: Option<i64>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default)]
    pub entity: Option<String>,
    #[serde(default)]
    pub claim_id: Option<String>,
    #[serde(default = "default_interval")]
    pub interval_seconds: i64,
    #[serde(default = "default_budget")]
    pub daily_budget: i64,
    #[serde(default = "default_max_runs")]
    pub max_runs: i64,
}

fn default_interval() -> i64 {
    3600
}
fn default_budget() -> i64 {
    10
}
fn default_max_runs() -> i64 {
    24
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn validate_monitor(raw: &Value) -> Result<MonitorRequest> {
    let mut req: MonitorRequest =
        parse_json(raw.clone(), "request")?;
    for s in [
        &mut req.query,
        &mut req.channel_id,
        &mut req.topic,
        &mut req.entity,
    ] {
        if let Some(val) = s.take() {
            let trimmed = val.trim().to_string();
            *s = Some(trimmed);
        }
    }
    if !matches!(req.action.as_str(), "create" | "status" | "tick" | "stop") {
        return Err(Error::validation(
            "Invalid monitor action: expected one of create, status, tick, stop",
        ));
    }
    for (name, label) in [("topic", &req.topic), ("entity", &req.entity)] {
        if label
            .as_ref()
            .is_some_and(|v| v.is_empty() || v.chars().count() > 256)
        {
            return Err(Error::validation(format!(
                "{name} must be 1–256 characters"
            )));
        }
    }
    check_range("interval_seconds", req.interval_seconds, 60, 604_800)?;
    check_range("daily_budget", req.daily_budget, 1, 1000)?;
    check_range("max_runs", req.max_runs, 1, 1000)?;
    if let Some(ref mid) = req.monitor_id {
        if !set_id_re().is_match(mid) {
            return Err(Error::invalid_hex_id("monitor_id"));
        }
    }
    if let Some(run) = req.run {
        if !(1..=1000).contains(&run) {
            return Err(Error::out_of_range("run", 1, 1000));
        }
    }
    if let Some(ref cid) = req.claim_id {
        if !set_id_re().is_match(cid) {
            return Err(Error::invalid_hex_id("claim_id"));
        }
    }
    if let Some(ref ch) = req.channel_id {
        validate_channel_ref(ch)?;
    }

    if req.action == "create" {
        let scopes = usize::from(req.query.is_some())
            + usize::from(req.topic.is_some() || req.channel_id.is_some())
            + usize::from(req.entity.is_some())
            + usize::from(req.claim_id.is_some());
        if req.monitor_id.is_some() || req.run.is_some() || scopes != 1 {
            return Err(Error::validation(
                "Create with one query, topic/channel, entity or claim_id",
            ));
        }
        if let Some(ref q) = req.query {
            if q.is_empty() || q.chars().count() > 1024 {
                return Err(Error::validation("Invalid query"));
            }
            keywords(q, MatchMode::All, WordMode::Exact, None, false, false)?;
        }
    } else {
        if let Some(obj) = raw.as_object() {
            for k in obj.keys() {
                let ok = k == "action"
                    || k == "monitor_id"
                    || (req.action == "status" && k == "run");
                if !ok {
                    return Err(Error::validation("Cannot change a saved monitor"));
                }
            }
        }
        if req.action != "tick" && req.monitor_id.is_none() {
            return Err(Error::validation("Supply monitor_id"));
        }
    }
    Ok(req)
}

fn ledger_snapshot(db: &Connection, plan: &MonitorRequest) -> Result<(BTreeMap<String, BTreeSet<String>>, bool)> {
    let stamp = sources::iso_micros(sources::now_utc());
    let (sql, params): (String, Vec<String>) = if let Some(ref cid) = plan.claim_id {
        (
            format!(
                "SELECT f.kind,f.id,r.source_id,r.ordinal,s.video FROM findings f \
                 JOIN finding_refs r ON f.id=r.finding JOIN sources s ON r.source_id=s.id \
                 WHERE f.id IN (SELECT b.finding FROM finding_refs a JOIN finding_refs b \
                 USING(source_id,ordinal) JOIN findings f ON f.id=a.finding \
                 WHERE a.finding=? AND f.kind='claim' AND {}) AND {} \
                 ORDER BY f.created DESC,f.id,r.source_id,r.ordinal LIMIT 101",
                findings::ACTIVE,
                findings::ACTIVE
            ),
            vec![cid.clone(), stamp.clone(), stamp],
        )
    } else {
        let ent = plan.entity.clone().unwrap_or_default();
        (
            format!(
                "SELECT f.kind,f.id,r.source_id,r.ordinal,s.video FROM findings f \
                 JOIN finding_refs r ON f.id=r.finding JOIN sources s ON r.source_id=s.id \
                 WHERE (f.subject=? OR f.object=?) AND {} \
                 ORDER BY f.created DESC,f.id,r.source_id,r.ordinal LIMIT 101",
                findings::ACTIVE
            ),
            vec![ent.clone(), ent, stamp],
        )
    };
    let mut stmt = db.prepare(&sql)?;
    let rows: Vec<(String, String, String, i64, String)> = stmt
        .query_map(rusqlite::params_from_iter(params.iter()), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    let partial = rows.len() > 100;
    let mut snap: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (kind, key, src, ord, vid) in rows.into_iter().take(100) {
        snap.entry(kind).or_default().insert(key);
        snap.entry("citations".into())
            .or_default()
            .insert(format!("{src}:{ord}"));
        snap.entry("videos".into()).or_default().insert(vid);
    }
    Ok((snap, partial))
}

fn observe(app: &Investigator, plan: &MonitorRequest) -> Result<(BTreeMap<String, BTreeSet<String>>, bool)> {
    if plan.entity.is_some() || plan.claim_id.is_some() {
        let db = app.store.connect()?;
        return ledger_snapshot(&db, plan);
    }
    if let Some(ref q) = plan.query {
        let rows = app.store.search_window(q, &SearchOptions::default())?;
        let partial = rows.len() > 100;
        let mut snap: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut cits = BTreeSet::new();
        let mut vids = BTreeSet::new();
        for item in rows.into_iter().take(100) {
            cits.insert(item.evidence_id);
            vids.insert(item.video_id);
        }
        snap.insert("citations".into(), cits);
        snap.insert("videos".into(), vids);
        return Ok((snap, partial));
    }
    let resolved_ch = match &plan.channel_id {
        Some(ch) => Some(app.provider.resolve_channel(ch)?),
        None => None,
    };
    let page = app.provider.search(
        Discovery {
            query: plan.topic.clone(),
            channel_id: resolved_ch,
            published_after: None,
            published_before: None,
            limit: 50,
            page_token: None,
        },
        None::<fn() -> Result<()>>,
    )?;
    let mut vids = BTreeSet::new();
    for v in &page.videos {
        vids.insert(video_id(&v.video_id)?);
    }
    let mut snap = BTreeMap::new();
    snap.insert("videos".into(), vids);
    Ok((snap, page.next_page_token.is_some()))
}

fn diff_sets(
    new: &BTreeMap<String, BTreeSet<String>>,
    old: &BTreeMap<String, BTreeSet<String>>,
) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, ids) in new {
        let empty = BTreeSet::new();
        let prev = old.get(k).unwrap_or(&empty);
        let diff: Vec<String> = ids.difference(prev).cloned().collect();
        if !diff.is_empty() {
            out.insert(k.clone(), json!(diff));
        }
    }
    out
}

fn read_status(db: &Connection, key: &str, run: Option<i64>) -> Result<Value> {
    let (provider, plan_raw, due, expires, stopped, runs, day, spent, lease): (
        String,
        String,
        f64,
        f64,
        Option<String>,
        i64,
        Option<String>,
        i64,
        Option<String>,
    ) = db.query_row(
        "SELECT provider,plan,due,expires,stopped,runs,day,spent,lease FROM monitors WHERE id=?",
        [key],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            ))
        },
    )?;
    let plan: MonitorRequest =
        serde_json::from_str(&plan_raw).map_err(|e| Error::runtime(e.to_string()))?;
    let state = if stopped.is_some() {
        "stopped"
    } else if lease.is_some() {
        "running"
    } else {
        "scheduled"
    };
    let mut obj = Map::new();
    obj.insert("monitor_id".into(), json!(key));
    obj.insert("provider".into(), json!(provider));
    obj.insert("state".into(), json!(state));
    obj.insert("stop_reason".into(), json!(stopped));
    obj.insert(
        "next_due".into(),
        if stopped.is_some() {
            Value::Null
        } else {
            json!(due)
        },
    );
    obj.insert("expires".into(), json!(expires));
    obj.insert("runs".into(), json!(runs));
    obj.insert("max_runs".into(), json!(plan.max_runs));
    obj.insert("interval_seconds".into(), json!(plan.interval_seconds));
    obj.insert("day".into(), json!(day));
    obj.insert("spent".into(), json!(spent));
    obj.insert("daily_budget".into(), json!(plan.daily_budget));
    obj.insert("verification_status".into(), json!("unverified"));

    if run.is_some() || runs > 0 {
        let target_run = run.unwrap_or(runs);
        let entry: Option<(i64, f64, String, String)> = db
            .query_row(
                "SELECT run,started,state,detail FROM monitor_history WHERE monitor=? AND run=?",
                rusqlite::params![key, target_run],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .ok();
        let Some((rnum, started, rstate, detail_raw)) = entry else {
            return Err(Error::validation("Monitor run unavailable"));
        };
        let mut obs = Map::new();
        obs.insert("run".into(), json!(rnum));
        obs.insert("started".into(), json!(started));
        obs.insert("state".into(), json!(rstate));
        if let Ok(Value::Object(dmap)) = serde_json::from_str::<Value>(&detail_raw) {
            for (k, v) in dmap {
                obs.insert(k, v);
            }
        }
        obj.insert("observation".into(), Value::Object(obs));
    }
    Ok(Value::Object(obj))
}

pub fn monitor(app: &Investigator, raw: &Value) -> Result<Value> {
    let mut req = validate_monitor(raw)?;
    let actor = app.settings.agent_name.clone();
    let prov_name = app.settings.provider_name().to_string();
    if req.action == "create" {
        if let Some(ref ch) = req.channel_id {
            if ch.starts_with('@') {
                req.channel_id = Some(app.provider.resolve_channel(ch)?);
            }
        }
    }

    let claimed: Option<(String, MonitorRequest, String, i64, String)> = {
        let db = app.store.connect()?;
        db.execute_batch("BEGIN IMMEDIATE")?;
        let step = (|| -> Result<ResultOrClaim> {
            let now = now_unix();
            db.execute("DELETE FROM monitors WHERE expires<=?", [now])?;
            if req.action == "create" {
                if let Some(ref cid) = req.claim_id {
                    let sql = format!(
                        "SELECT 1 FROM findings f WHERE f.id=? AND f.kind='claim' AND {}",
                        findings::ACTIVE
                    );
                    let ok: Option<i64> = db
                        .query_row(
                            &sql,
                            rusqlite::params![cid, sources::iso_micros(sources::now_utc())],
                            |r| r.get(0),
                        )
                        .ok();
                    if ok.is_none() {
                        return Err(Error::validation("Claim unavailable"));
                    }
                }
                let cnt: i64 = db.query_row("SELECT count(*) FROM monitors", [], |r| r.get(0))?;
                if cnt >= 1000 {
                    return Err(Error::validation("Monitor capacity reached"));
                }
                let key = Uuid::new_v4().simple().to_string();
                let plan_json =
                    serde_json::to_string(&req).map_err(|e| Error::runtime(e.to_string()))?;
                db.execute(
                    "INSERT INTO monitors(id,actor,provider,plan,due,expires) VALUES(?,?,?,?,?,?)",
                    rusqlite::params![
                        &key,
                        &actor,
                        &prov_name,
                        &plan_json,
                        now,
                        now + RETENTION_SECONDS as f64
                    ],
                )?;
                return Ok(ResultOrClaim::Done(read_status(&db, &key, None)?));
            }
            let key = if let Some(ref mid) = req.monitor_id {
                mid.clone()
            } else {
                let due: Option<String> = db
                    .query_row(
                        "SELECT id FROM monitors WHERE actor=? AND provider=? AND stopped IS NULL \
                         AND ((lease IS NULL AND due<=?) OR (lease IS NOT NULL AND until<=?)) \
                         ORDER BY due,id LIMIT 1",
                        rusqlite::params![&actor, &prov_name, now, now],
                        |r| r.get(0),
                    )
                    .ok();
                let Some(k) = due else {
                    return Ok(ResultOrClaim::Done(json!({"state": "idle"})));
                };
                k
            };
            let row: Option<(String, f64, Option<String>, i64, Option<String>, i64, Option<String>, f64, String)> = db
                .query_row(
                    "SELECT plan,due,stopped,runs,day,spent,lease,until,checkpoint \
                     FROM monitors WHERE id=? AND actor=? AND provider=?",
                    rusqlite::params![&key, &actor, &prov_name],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                        ))
                    },
                )
                .ok();
            let Some((plan_raw, due, stopped, runs, day_opt, spent_prev, lease_opt, until, cp)) = row
            else {
                return Err(Error::validation("Monitor unavailable or expired"));
            };
            let plan: MonitorRequest =
                serde_json::from_str(&plan_raw).map_err(|e| Error::runtime(e.to_string()))?;
            let is_stop = req.action == "stop";
            if lease_opt.is_some() && (is_stop || until <= now) {
                db.execute(
                    "UPDATE monitor_history SET state=? WHERE monitor=? AND run=?",
                    rusqlite::params![if is_stop { "cancelled" } else { "interrupted" }, &key, runs],
                )?;
                db.execute("UPDATE monitors SET lease=NULL,until=0 WHERE id=?", [&key])?;
            } else if lease_opt.is_some() {
                return Ok(ResultOrClaim::Done(read_status(&db, &key, req.run)?));
            }
            if is_stop || runs >= plan.max_runs {
                db.execute(
                    "UPDATE monitors SET stopped=coalesce(stopped,?) WHERE id=?",
                    rusqlite::params![if is_stop { "manual" } else { "max_runs" }, &key],
                )?;
            }
            if is_stop
                || stopped.is_some()
                || runs >= plan.max_runs
                || req.action == "status"
                || due > now
            {
                return Ok(ResultOrClaim::Done(read_status(&db, &key, req.run)?));
            }
            let (day, midnight) = pacific_day_and_midnight(now as i64);
            let spent = if day_opt.as_deref() == Some(day.as_str()) {
                spent_prev + 1
            } else {
                1
            };
            let next_due = (now + plan.interval_seconds as f64)
                .max(if spent >= plan.daily_budget { midnight as f64 } else { 0.0 });
            let lease = Uuid::new_v4().simple().to_string();
            let run = runs + 1;
            db.execute(
                "UPDATE monitors SET lease=?,until=?,day=?,spent=?,runs=?,due=? WHERE id=?",
                rusqlite::params![&lease, now + 120.0, &day, spent, run, next_due, &key],
            )?;
            db.execute(
                "INSERT INTO monitor_history(monitor,run,started,state) VALUES(?,?,?,'running')",
                rusqlite::params![&key, run, now],
            )?;
            Ok(ResultOrClaim::Claimed(key, plan, lease, run, cp))
        })();
        match step {
            Ok(ResultOrClaim::Done(val)) => {
                db.execute_batch("COMMIT")?;
                return Ok(val);
            }
            Ok(ResultOrClaim::Claimed(k, p, l, r, cp)) => {
                db.execute_batch("COMMIT")?;
                Some((k, p, l, r, cp))
            }
            Err(e) => {
                let _ = db.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
    };

    let (key, plan, lease, run, mut checkpoint) = claimed.unwrap();
    let mut retry = 0u64;
    let (state, detail) = match observe(app, &plan) {
        Ok((snapshot, partial)) => {
            let mut saved: BTreeMap<String, BTreeMap<String, Vec<String>>> =
                serde_json::from_str(&checkpoint).unwrap_or_default();
            let mut seen: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for section in ["complete", "partial"] {
                if let Some(m) = saved.get(section) {
                    for (k, ids) in m {
                        let e = seen.entry(k.clone()).or_default();
                        for id in ids {
                            e.insert(id.clone());
                        }
                    }
                }
            }
            let st = if partial { "partial" } else { "complete" };
            let added = diff_sets(&snapshot, &seen);
            let removed = if !partial {
                saved.clear();
                diff_sets(&seen, &snapshot)
            } else {
                Map::new()
            };
            let serialized_snap: BTreeMap<String, Vec<String>> = snapshot
                .into_iter()
                .map(|(k, v)| (k, v.into_iter().collect()))
                .collect();
            saved.insert(st.to_string(), serialized_snap);
            checkpoint = serde_json::to_string(&saved).unwrap_or_else(|_| "{}".into());
            (st.to_string(), json!({"added": added, "removed": removed}))
        }
        Err(Error::Provider {
            status,
            retry_after,
            ..
        }) => {
            retry = retry_after.unwrap_or(0);
            let err_tag = if status == 429 {
                "quota_or_rate_limit"
            } else {
                "provider_error"
            };
            (
                "failed".to_string(),
                json!({"error": err_tag, "retry_after": retry}),
            )
        }
        Err(_) => (
            "failed".to_string(),
            json!({"error": "invalid_observation"}),
        ),
    };

    let db = app.store.connect()?;
    db.execute_batch("BEGIN IMMEDIATE")?;
    let fin_res = (|| -> Result<Value> {
        let finished = now_unix();
        let stopped_reason = if run >= plan.max_runs {
            Some("max_runs")
        } else {
            None
        };
        let updated = db.execute(
            "UPDATE monitors SET lease=NULL,until=0,checkpoint=?,due=max(due,?),stopped=? \
             WHERE id=? AND lease=? AND until>? AND expires>?",
            rusqlite::params![
                &checkpoint,
                finished + retry as f64,
                stopped_reason,
                &key,
                &lease,
                finished,
                finished
            ],
        )?;
        if updated == 0 {
            return Err(Error::validation("Monitor stopped or lease expired"));
        }
        let detail_json = serde_json::to_string(&detail).map_err(|e| Error::runtime(e.to_string()))?;
        db.execute(
            "UPDATE monitor_history SET state=?,detail=? WHERE monitor=? AND run=?",
            rusqlite::params![&state, &detail_json, &key, run],
        )?;
        read_status(&db, &key, None)
    })();
    match fin_res {
        Ok(v) => {
            db.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(e) => {
            let _ = db.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

enum ResultOrClaim {
    Done(Value),
    Claimed(String, MonitorRequest, String, i64, String),
}
