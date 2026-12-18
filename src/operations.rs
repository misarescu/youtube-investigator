use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::db::Store;
use crate::error::{Error, Result};
use crate::evidence::format_decimal;
use crate::results::json_size;

const COUNTERS: &[&str] = &[
    "jobs_shared",
    "cache_hits",
    "search_cache_hits",
    "joined_requests",
    "discovery_responses",
    "discovered_videos",
    "indexed_videos",
    "unindexed_videos",
    "untranslated_videos",
    "budget_limited_responses",
    "failed_imports",
    "unexamined_videos",
    "incomplete_responses",
];

thread_local! {
    static SAVINGS: Cell<Option<i64>> = const { Cell::new(None) };
}

pub fn record_savings(bytes: i64) {
    SAVINGS.with(|cell| {
        if cell.get().is_some() {
            cell.set(Some(bytes));
        }
    });
}

/// Persistent mutex-serialized audit writer per DB path (eliminates 2x connect + F_FULLFSYNC stalls under WAL bursts).
fn audit_writer(path: &Path) -> Arc<Mutex<Option<Connection>>> {
    static WRITERS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<Option<Connection>>>>>> =
        OnceLock::new();
    let reg = WRITERS.get_or_init(|| Mutex::new(HashMap::new()));
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut map = crate::db::readers::lock(reg);
    Arc::clone(
        map.entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(None))),
    )
}

fn with_audit_conn<T, F>(store: &Store, f: F) -> Result<T>
where
    F: FnOnce(&Connection) -> Result<T>,
{
    let lock = audit_writer(store.path());
    let mut guard = lock.lock().unwrap_or_else(|poisoned| {
        // A panic interrupted an audit write. Drop that connection and its open transaction.
        let mut guard = poisoned.into_inner();
        *guard = None;
        guard
    });
    if guard.is_none() {
        let conn = Connection::open(store.path())?;
        conn.busy_timeout(Duration::from_secs(15))?;
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        if mode.eq_ignore_ascii_case("wal") {
            conn.execute_batch(
                "PRAGMA foreign_keys=ON; PRAGMA synchronous=NORMAL; PRAGMA trusted_schema=OFF;",
            )?;
        } else {
            conn.execute_batch(
                "PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON; PRAGMA trusted_schema=OFF;",
            )?;
        }
        *guard = Some(conn);
    }
    let conn = guard.as_ref().unwrap();
    let res = f(conn);
    if matches!(res, Err(Error::Database(_))) {
        *guard = None;
    }
    res
}

pub fn count(db: &Connection, name: &str, amount: i64) -> Result<()> {
    db.execute(
        "INSERT INTO counters VALUES(?,?) ON CONFLICT(name) DO UPDATE SET value=value+excluded.value",
        rusqlite::params![name, amount],
    )?;
    Ok(())
}

fn coverage_counts(result: &Value) -> Vec<(&'static str, i64)> {
    let Some(discovered) = result.get("discovered").and_then(Value::as_i64) else {
        return Vec::new();
    };
    let cov = result.get("coverage");
    let arr_len = |k: &str| {
        cov.and_then(|c| c.get(k))
            .and_then(Value::as_array)
            .map(|a| a.len() as i64)
            .unwrap_or(0)
    };
    let obj_len = |k: &str| {
        cov.and_then(|c| c.get(k))
            .and_then(Value::as_object)
            .map(|o| o.len() as i64)
            .unwrap_or(0)
    };
    let int_val = |k: &str| {
        cov.and_then(|c| c.get(k))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };
    vec![
        ("discovery_responses", 1),
        ("discovered_videos", discovered),
        ("indexed_videos", int_val("indexed")),
        ("unindexed_videos", arr_len("unindexed")),
        ("untranslated_videos", arr_len("untranslated")),
        (
            "budget_limited_responses",
            i64::from(
                result
                    .get("budget_limited")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
        ),
        ("failed_imports", obj_len("failed")),
        ("unexamined_videos", int_val("not_examined")),
        (
            "incomplete_responses",
            i64::from(
                result
                    .get("incomplete")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
        ),
    ]
}

/// Record a call to a tool the caller may not use, within the same request window.
/// The requested name is never stored.
pub fn refused(store: &Store) -> Result<()> {
    let actor = &store.settings.agent_name;
    let limit = store.settings.actor_requests_per_minute;
    with_audit_conn(store, |db| {
        if limit > 0 {
            let recent: i64 = db.query_row(
                "SELECT count(*) FROM audit_log WHERE actor=? AND created>datetime('now','-60 seconds')",
                [actor],
                |r| r.get(0),
            )?;
            if recent >= limit as i64 {
                return Ok(());
            }
        }
        db.execute(
            "INSERT INTO audit_log(actor,operation,outcome,elapsed_ms) VALUES(?,'refused','error',0)",
            [actor],
        )?;
        Ok(())
    })
}

pub fn measured<F>(store: &Store, operation: &str, call: F) -> Result<Value>
where
    F: FnOnce() -> Result<Value>,
{
    let actor = &store.settings.agent_name;
    let limit = store.settings.actor_requests_per_minute;

    let seq: i64 = with_audit_conn(store, |db| {
        db.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> Result<i64> {
            if limit > 0 {
                let recent: i64 = db.query_row(
                    "SELECT count(*) FROM audit_log WHERE actor=? AND created>datetime('now','-60 seconds')",
                    [actor],
                    |r| r.get(0),
                )?;
                if recent >= limit as i64 {
                    return Err(Error::validation(
                        "Actor request limit reached; retry after 60 seconds",
                    ));
                }
            }
            db.execute(
                "INSERT INTO audit_log(actor,operation,outcome) VALUES(?,?,'started')",
                rusqlite::params![actor, operation],
            )?;
            Ok(db.last_insert_rowid())
        })();
        match res {
            Ok(id) => {
                db.execute_batch("COMMIT")?;
                Ok(id)
            }
            Err(e) => {
                let _ = db.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    })?;

    let started = Instant::now();
    let prev = SAVINGS.with(|c| c.replace(Some(0)));
    let call_res = call();
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let saved = SAVINGS.with(|c| c.replace(prev));

    let (outcome, measured_bytes, observations) = match &call_res {
        Ok(val) => {
            let bytes = if val.is_object() {
                Some(json_size(val) as i64)
            } else {
                None
            };
            let obs = if operation == "investigate" && val.is_object() {
                coverage_counts(val)
            } else {
                Vec::new()
            };
            ("ok", bytes, obs)
        }
        Err(_) => ("error", None, Vec::new()),
    };

    let _ = with_audit_conn(store, |db| {
        db.execute_batch("BEGIN IMMEDIATE")?;
        let r = (|| -> Result<()> {
            let updated = db.execute(
                "UPDATE audit_log SET outcome=?, elapsed_ms=?, response_bytes=?, saved_bytes=? WHERE seq=?",
                rusqlite::params![outcome, elapsed_ms, measured_bytes, saved, seq],
            )?;
            if updated > 0 {
                for (name, amount) in &observations {
                    if *amount != 0 {
                        count(db, name, *amount)?;
                    }
                }
            }
            Ok(())
        })();
        match r {
            Ok(()) => {
                db.execute_batch("COMMIT")?;
                Ok(())
            }
            Err(e) => {
                let _ = db.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    });

    call_res
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticsRequest {
    #[serde(default = "default_diag_format")]
    pub format: String,
}

fn default_diag_format() -> String {
    "json".to_string()
}

/// Read both queues from the diagnostics snapshot. Only aggregate values leave SQLite.
fn storage_backlog(db: &Connection, now: i64) -> Result<Map<String, Value>> {
    let queue = |sql: &str| {
        db.query_row(sql, [], |row| {
            let oldest: Option<i64> = row.get(1)?;
            let age = oldest.map(|created| (now - created).max(0));
            Ok((row.get::<_, i64>(0)?, age))
        })
    };
    let (uploads, upload_age) = queue(
        "SELECT count(*),min(unixepoch(created)) FROM media_objects WHERE state='pending'",
    )?;
    let (deletions, deletion_age) =
        queue("SELECT count(*),min(unixepoch(created)) FROM media_deletions")?;
    Ok(Map::from_iter([
        ("pending_uploads".into(), json!(uploads)),
        ("pending_deletions".into(), json!(deletions)),
        ("oldest_upload_seconds".into(), json!(upload_age)),
        ("oldest_deletion_seconds".into(), json!(deletion_age)),
    ]))
}

/// Whether any worker process watches the queue, and how long ago one last
/// did. Read from the heartbeats workers leave in the workspace.
fn worker_presence(db: &Connection, now: f64) -> Result<Map<String, Value>> {
    let (running, seen): (i64, Option<f64>) = db.query_row(
        "SELECT count(*) FILTER (WHERE until>?1),max(seen) FROM workers",
        [now],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let waiting: i64 = if running == 0 {
        db.query_row("SELECT count(*) FROM media_jobs WHERE state='queued'", [], |row| row.get(0))?
    } else {
        0
    };
    Ok(Map::from_iter([
        ("running".into(), json!(running)),
        ("last_seen_seconds".into(), json!(seen.map(|seen| (now - seen).max(0.0) as i64))),
        ("queued_without_worker".into(), json!(waiting)),
    ]))
}

pub fn diagnostics(store: &Store, request: DiagnosticsRequest) -> Result<Value> {
    if !matches!(request.format.as_str(), "json" | "prometheus") {
        return Err(Error::validation("format must be json or prometheus"));
    }
    let db = store.connect()?;
    db.execute_batch("BEGIN")?;

    let mut values: Map<String, Value> = Map::new();
    for &c in COUNTERS {
        values.insert(c.to_string(), json!(0));
    }
    {
        let mut stmt = db.prepare("SELECT name,value FROM counters")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (name, val) = row?;
            if values.contains_key(&name) {
                values.insert(name, json!(val));
            }
        }
    }

    let page_size: i64 = db.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    let page_count: i64 = db.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    values.insert("storage_bytes".into(), json!(page_size * page_count));

    for table in [
        "sources",
        "passages",
        "findings",
        "provider_cache",
        "result_sets",
        "monitors",
    ] {
        let cnt: i64 = db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?;
        values.insert(table.into(), json!(cnt));
    }
    for table in ["media_jobs", "tasks"] {
        for state in ["queued", "running", "failed"] {
            let cnt: i64 = db.query_row(
                &format!("SELECT count(*) FROM {table} WHERE state=?"),
                [state],
                |r| r.get(0),
            )?;
            values.insert(format!("{table}_{state}"), json!(cnt));
        }
    }

    let cap = store.settings.worker_concurrency as i64;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let slots_used: i64 = db.query_row(
        "SELECT count(*) FROM media_jobs WHERE state='running' AND lease_until>? AND deadline>?",
        rusqlite::params![now, now],
        |r| r.get(0),
    )?;
    values.insert("worker_capacity".into(), json!(cap));
    // Whether this process has a download proxy set. Never the value.
    values.insert(
        "url_media_proxy_configured".into(),
        json!(i64::from(store.settings.url_media_proxy.is_some())),
    );
    // Today's URL downloads against the operator's caps, and stored media against its cap.
    let downloads = crate::jobs::ledger::today(&db, now as i64)?;
    values.insert("url_downloads_today".into(), json!(downloads.downloads));
    values.insert("url_downloads_daily_limit".into(), json!(store.settings.url_media_daily_downloads));
    values.insert("url_download_bytes_today".into(), json!(downloads.bytes));
    values.insert("url_download_bytes_daily_limit".into(), json!(store.settings.url_media_daily_bytes));
    values.insert("media_root_bytes".into(), json!(crate::media::stored_bytes(&db)?));
    values.insert("media_root_max_bytes".into(), json!(store.settings.media_root_max_bytes));
    values.insert("worker_slots_used".into(), json!(slots_used));
    values.insert(
        "worker_utilization_ratio".into(),
        json!(slots_used as f64 / cap.max(1) as f64),
    );
    let jobs_done: i64 = db.query_row(
        "SELECT count(*) FROM media_jobs WHERE state='completed'",
        [],
        |r| r.get(0),
    )?;
    values.insert("media_jobs_completed".into(), json!(jobs_done));

    let calls_min: i64 = db.query_row(
        "SELECT count(*) FROM audit_log WHERE created>datetime('now','-60 seconds')",
        [],
        |r| r.get(0),
    )?;
    values.insert("calls_last_minute".into(), json!(calls_min));
    values.insert("calls_per_second".into(), json!(calls_min as f64 / 60.0));

    let (day, _) = crate::providers::pacific_day_and_midnight(now as i64);
    let search_cap = store.settings.discovery_daily_budget;
    let unit_cap = store.settings.youtube_daily_budget;
    for prov in ["youtube", "fixture"] {
        values.insert(format!("{prov}_search_spent"), json!(0));
        values.insert(format!("{prov}_search_budget"), json!(search_cap));
        values.insert(format!("{prov}_units_spent"), json!(0));
        values.insert(format!("{prov}_unit_budget"), json!(unit_cap));
    }
    {
        let mut stmt = db.prepare(
            "SELECT provider,spent,budget,units_spent,unit_budget FROM discovery_quota WHERE day=?",
        )?;
        let rows = stmt.query_map([day], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<i64>>(4)?,
            ))
        })?;
        for row in rows {
            let (prov, spent, budget, units, cap) = row?;
            if matches!(prov.as_str(), "youtube" | "fixture") {
                values.insert(format!("{prov}_search_spent"), json!(spent));
                values.insert(format!("{prov}_search_budget"), json!(budget.min(search_cap)));
                values.insert(format!("{prov}_units_spent"), json!(units));
                values.insert(format!("{prov}_unit_budget"), json!(cap.unwrap_or(unit_cap).min(unit_cap)));
            }
        }
    }
    let yt_spent = values
        .get("youtube_search_spent")
        .cloned()
        .unwrap_or_else(|| json!(0));
    values.insert("youtube_search_reservations".into(), yt_spent);

    let mut calls = Vec::new();
    let mut total_attempts = 0i64;
    let mut total_completed = 0i64;
    let mut total_failures = 0i64;
    let mut total_dict_bytes = 0i64;
    let mut total_saved_bytes = 0i64;
    let mut total_elapsed = 0.0f64;
    // Preserve SQLite types. coalesce(..., 0) is INTEGER 0 when an operation has no timings.
    let mut max_ms = json!(0);
    {
        let mut stmt = db.prepare(
            "SELECT operation,count(*) attempts, sum(outcome='error') failures, \
             count(elapsed_ms) completed, coalesce(sum(elapsed_ms),0) elapsed_ms, \
             coalesce(round(avg(elapsed_ms),3),0) mean_ms, \
             coalesce(round(max(elapsed_ms),3),0) max_ms, \
             coalesce(sum(response_bytes),0) dict_bytes, \
             coalesce(sum(saved_bytes),0) saved_bytes \
             FROM audit_log GROUP BY operation ORDER BY operation",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                sql_number(r.get(4)?),
                sql_number(r.get(5)?),
                sql_number(r.get(6)?),
                r.get::<_, i64>(7)?,
                r.get::<_, i64>(8)?,
            ))
        })?;
        for row in rows {
            let (op, att, fail, comp, el, avg_ms, mx_ms, dbytes, sbytes) = row?;
            total_attempts += att;
            total_failures += fail;
            total_completed += comp;
            total_elapsed += el.as_f64().unwrap_or(0.0);
            // Keep the first maximal value and its type.
            if mx_ms.as_f64().unwrap_or(0.0) > max_ms.as_f64().unwrap_or(0.0) {
                max_ms = mx_ms.clone();
            }
            total_dict_bytes += dbytes;
            total_saved_bytes += sbytes;
            calls.push(json!({
                "operation": op,
                "attempts": att,
                "failures": fail,
                "completed": comp,
                "elapsed_ms": el,
                "mean_ms": avg_ms,
                "max_ms": mx_ms,
                "dict_bytes": dbytes,
                "saved_bytes": sbytes,
            }));
        }
    }
    values.insert("attempts".into(), json!(total_attempts));
    values.insert("completed".into(), json!(total_completed));
    values.insert("failures".into(), json!(total_failures));
    values.insert("dict_bytes".into(), json!(total_dict_bytes));
    values.insert("saved_bytes".into(), json!(total_saved_bytes));
    let mean_ms = ((total_elapsed / (total_completed.max(1) as f64)) * 1000.0).round() / 1000.0;
    values.insert("latency_mean_ms".into(), json!(mean_ms));
    values.insert("latency_max_ms".into(), max_ms);
    values.insert(
        "estimated_response_tokens".into(),
        json!(total_dict_bytes / 4),
    );
    values.insert(
        "estimated_tokens_saved".into(),
        json!(total_saved_bytes / 4),
    );

    let storage = storage_backlog(&db, now as i64)?;
    let workers = worker_presence(&db, now)?;
    if request.format == "prometheus" {
        for (prefix, group) in [("storage", storage), ("workers", workers)] {
            for (key, value) in group {
                // An empty queue has no age in JSON, and neither has a worker that
                // was never seen. Export zero for the numeric gauge.
                let gauge = if value.is_null() { json!(0) } else { value };
                values.insert(format!("{prefix}_{key}"), gauge);
            }
        }
        let mut keys: Vec<&String> = values.keys().collect();
        keys.sort();
        let mut content = String::new();
        for k in keys {
            let value = match &values[k] {
                Value::Number(n) if n.is_f64() => format_decimal(n.as_f64().unwrap_or(0.0)),
                other => other.to_string(),
            };
            content.push_str(&format!("youtube_investigator_{k} {value}\n"));
        }
        return Ok(json!({"content": content}));
    }

    Ok(json!({
        "metrics": values,
        "storage": storage,
        "workers": workers,
        "operations": calls,
        "measurement": "Retained audited calls. Rate uses starts over 60 seconds. Latency includes completed \
            successes and errors. Dictionary response bytes and net savings vs full items use \
            compact UTF-8 JSON, estimated at four bytes per token. Discovery counts accumulate \
            audited investigate responses including resumes. Gaps count reported coverage only. \
            Provider units, search calls and URL downloads use the current Pacific day. URL download \
            counts include downloads that are queued and not yet started. Stored media is counted from \
            its reference rows. Local usage counts retained \
            completed media jobs and live worker slots, without pricing or CPU-time estimates.",
    }))
}

/// Convert an SQLite aggregate to JSON without turning INTEGER results into floats.
fn sql_number(value: rusqlite::types::Value) -> Value {
    match value {
        rusqlite::types::Value::Integer(i) => json!(i),
        rusqlite::types::Value::Real(f) => json!(f),
        _ => json!(0),
    }
}
