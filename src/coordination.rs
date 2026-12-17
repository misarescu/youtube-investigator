use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::db::{Store, check_actor_limit};
use crate::error::{Error, Result, check_range, parse_json};
use crate::evidence::{set_id_re, validate_limit, validate_offset};

pub const MAX_ACTIVE: i64 = 1000;
pub const MAX_PER_CREATOR: i64 = 100;
pub const MAX_RUNNING: i64 = 64;
pub const MAX_PER_WORKER: i64 = 4;
pub const MAX_RETAINED: i64 = 10_000;
pub const MAX_CHECKPOINTS: i64 = 64;
pub const LEASE_SECONDS: f64 = 120.0;
pub const RETENTION: f64 = 30.0 * 86_400.0;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskRequest {
    pub action: String,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub priority: i64,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: i64,
    #[serde(default = "default_max_attempts")]
    pub max_attempts: i64,
    #[serde(default)]
    pub lease: Option<String>,
    #[serde(default)]
    pub checkpoint: Option<String>,
    #[serde(default)]
    pub set_id: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default)]
    pub offset: i64,
}

fn default_timeout() -> i64 {
    86_400
}
fn default_max_attempts() -> i64 {
    3
}
fn default_limit() -> i64 {
    20
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn record_event(
    db: &Connection,
    key: &str,
    now: f64,
    actor: Option<&str>,
    event: &str,
) -> Result<()> {
    db.execute(
        "INSERT INTO task_events(task_id,at,actor,event) VALUES(?,?,?,?)",
        rusqlite::params![key, now, actor, event],
    )?;
    Ok(())
}

pub fn stop_task(db: &Connection, key: &str, now: f64, state: &str) -> Result<()> {
    let finished: Option<f64> = if state == "queued" { None } else { Some(now) };
    db.execute(
        "UPDATE tasks SET state=?, finished=?, worker=NULL, lease=NULL, lease_until=NULL WHERE task_id=?",
        rusqlite::params![state, finished, key],
    )?;
    Ok(())
}

pub fn block_descendants(db: &Connection, now: f64) -> Result<()> {
    let mut stmt = db.prepare(
        "WITH RECURSIVE blocked(id) AS (\
            SELECT d.task_id FROM task_dependencies d \
            JOIN tasks t ON t.task_id=d.task_id \
            JOIN tasks p ON p.task_id=d.prerequisite \
            WHERE t.state='queued' AND p.state IN ('failed','cancelled') \
            UNION \
            SELECT d.task_id FROM task_dependencies d JOIN blocked b ON d.prerequisite=b.id\
        ) SELECT id FROM blocked",
    )?;
    let blocked: Vec<String> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    drop(stmt);
    for key in blocked {
        stop_task(db, &key, now, "failed")?;
        record_event(db, &key, now, None, "dependency_failed")?;
    }
    Ok(())
}

fn recover(db: &Connection, now: f64) -> Result<()> {
    let mut stmt = db.prepare(
        "SELECT task_id,deadline,attempts,max_attempts FROM tasks \
         WHERE state IN ('queued','running') AND (deadline<=? OR lease_until<=?)",
    )?;
    let expired: Vec<(String, f64, i64, i64)> = stmt
        .query_map(rusqlite::params![now, now], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    drop(stmt);
    let any = !expired.is_empty();
    for (tid, deadline, attempts, max_attempts) in expired {
        let dl = deadline <= now;
        let exhausted = attempts >= max_attempts;
        stop_task(db, &tid, now, if dl || exhausted { "failed" } else { "queued" })?;
        record_event(
            db,
            &tid,
            now,
            None,
            if dl { "timeout" } else { "lease_expired" },
        )?;
    }
    if any {
        block_descendants(db, now)?;
    }
    db.execute(
        "DELETE FROM tasks WHERE finished<=? AND NOT EXISTS (\
            SELECT 1 FROM task_dependencies d JOIN tasks t ON t.task_id=d.task_id \
            WHERE d.prerequisite=tasks.task_id AND t.finished IS NULL)",
        [now - RETENTION],
    )?;
    Ok(())
}

fn read_task_row(db: &Connection, key: &str) -> Result<Option<TaskRow>> {
    Ok(db
        .query_row(
            "SELECT task_id,title,creator,created,deadline,priority,state,attempts,max_attempts,\
             worker,lease,lease_until,checkpoint,set_id,finished FROM tasks WHERE task_id=?",
            [key],
            |r| {
                Ok(TaskRow {
                    task_id: r.get(0)?,
                    title: r.get(1)?,
                    creator: r.get(2)?,
                    created: r.get(3)?,
                    deadline: r.get(4)?,
                    priority: r.get(5)?,
                    state: r.get(6)?,
                    attempts: r.get(7)?,
                    max_attempts: r.get(8)?,
                    worker: r.get(9)?,
                    lease: r.get(10)?,
                    lease_until: r.get(11)?,
                    checkpoint: r.get(12)?,
                    set_id: r.get(13)?,
                    finished: r.get(14)?,
                })
            },
        )
        .ok())
}

struct TaskRow {
    task_id: String,
    title: String,
    creator: String,
    created: f64,
    deadline: f64,
    priority: i64,
    state: String,
    attempts: i64,
    max_attempts: i64,
    worker: Option<String>,
    lease: Option<String>,
    lease_until: Option<f64>,
    checkpoint: Option<String>,
    set_id: Option<String>,
    finished: Option<f64>,
}

fn public_task(db: &Connection, row: &TaskRow, claimed: bool) -> Result<Value> {
    let mut stmt = db.prepare(
        "SELECT prerequisite FROM task_dependencies WHERE task_id=? ORDER BY rowid",
    )?;
    let deps: Vec<String> = stmt
        .query_map([&row.task_id], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let mut obj = Map::new();
    obj.insert("task_id".into(), json!(row.task_id));
    obj.insert("title".into(), json!(row.title));
    obj.insert("creator".into(), json!(row.creator));
    obj.insert("created".into(), json!(row.created));
    obj.insert("deadline".into(), json!(row.deadline));
    obj.insert("priority".into(), json!(row.priority));
    obj.insert("state".into(), json!(row.state));
    obj.insert("attempts".into(), json!(row.attempts));
    obj.insert("max_attempts".into(), json!(row.max_attempts));
    obj.insert("worker".into(), json!(row.worker));
    if claimed {
        obj.insert("lease".into(), json!(row.lease));
    }
    obj.insert("lease_until".into(), json!(row.lease_until));
    obj.insert("checkpoint".into(), json!(row.checkpoint));
    obj.insert("set_id".into(), json!(row.set_id));
    obj.insert("finished".into(), json!(row.finished));
    obj.insert("dependencies".into(), json!(deps));
    Ok(Value::Object(obj))
}

fn validate_request(raw: &Value) -> Result<TaskRequest> {
    let req: TaskRequest =
        parse_json(raw.clone(), "request")?;
    if !matches!(
        req.action.as_str(),
        "create"
            | "claim"
            | "heartbeat"
            | "checkpoint"
            | "complete"
            | "fail"
            | "cancel"
            | "status"
            | "list"
            | "history"
    ) {
        return Err(Error::validation(
            "Unknown task action: expected one of create, claim, heartbeat, checkpoint, complete, fail, cancel, status, list, history",
        ));
    }
    check_range("priority", req.priority, 0, 9)?;
    check_range("timeout_seconds", req.timeout_seconds, 1, 604_800)?;
    check_range("max_attempts", req.max_attempts, 1, 10)?;
    if req.dependencies.len() > 16 {
        return Err(Error::validation("dependencies must have at most 16 items"));
    }
    validate_limit(req.limit)?;
    validate_offset(req.offset)?;
    if let Some(ref tid) = req.task_id {
        if !set_id_re().is_match(tid) {
            return Err(Error::invalid_hex_id("task_id"));
        }
    }
    if let Some(ref lease) = req.lease {
        if !set_id_re().is_match(lease) {
            return Err(Error::invalid_hex_id("lease"));
        }
    }
    if let Some(ref sid) = req.set_id {
        if !set_id_re().is_match(sid) {
            return Err(Error::invalid_hex_id("set_id"));
        }
    }
    if let Some(ref title) = req.title {
        if title.trim().is_empty() || title.chars().count() > 256 {
            return Err(Error::validation("Invalid title"));
        }
    }
    if let Some(ref cp) = req.checkpoint {
        if cp.trim().is_empty() || cp.chars().count() > 512 {
            return Err(Error::validation("Invalid checkpoint"));
        }
    }
    for d in &req.dependencies {
        if !set_id_re().is_match(d) {
            return Err(Error::validation("Invalid dependency task_id"));
        }
    }

    let mut required: HashSet<&str> = HashSet::new();
    let mut optional: HashSet<&str> = HashSet::new();
    if req.action == "create" {
        required.insert("title");
        optional.extend(["priority", "dependencies", "timeout_seconds", "max_attempts"]);
        let uniq: HashSet<&String> = req.dependencies.iter().collect();
        if uniq.len() != req.dependencies.len() {
            return Err(Error::validation("Duplicate dependency"));
        }
    } else if !matches!(req.action.as_str(), "claim" | "list") {
        required.insert("task_id");
    }
    if matches!(
        req.action.as_str(),
        "heartbeat" | "checkpoint" | "complete" | "fail"
    ) {
        required.insert("lease");
    }
    if req.action == "checkpoint" {
        required.insert("checkpoint");
    }
    if matches!(req.action.as_str(), "complete" | "checkpoint") {
        optional.insert("set_id");
    }
    if matches!(req.action.as_str(), "history" | "list") {
        optional.extend(["limit", "offset"]);
    }
    let mut sorted_req: Vec<&str> = required.iter().copied().collect();
    sorted_req.sort_unstable();
    for field in sorted_req {
        let missing = match field {
            "title" => req.title.is_none(),
            "task_id" => req.task_id.is_none(),
            "lease" => req.lease.is_none(),
            "checkpoint" => req.checkpoint.is_none(),
            _ => false,
        };
        if missing {
            return Err(Error::validation(format!("{} requires {field}", req.action)));
        }
    }
    if let Some(obj) = raw.as_object() {
        for k in obj.keys() {
            if k != "action" && !required.contains(k.as_str()) && !optional.contains(k.as_str()) {
                return Err(Error::validation(format!(
                    "Unexpected fields for {}",
                    req.action
                )));
            }
        }
    }
    Ok(req)
}

pub fn coordinate(store: &Store, raw: &Value, actor: &str) -> Result<Value> {
    if actor.trim().is_empty() || actor.len() > 128 {
        return Err(Error::validation("A configured actor is required"));
    }
    let req = validate_request(raw)?;
    let db = store.connect()?;
    db.execute_batch("BEGIN IMMEDIATE")?;
    let res = (|| -> Result<Value> {
        let now = now_unix();
        recover(&db, now)?;
        match req.action.as_str() {
            "list" => {
                let mut stmt = db.prepare(
                    "SELECT task_id FROM tasks ORDER BY rowid DESC LIMIT ? OFFSET ?",
                )?;
                let ids: Vec<String> = stmt
                    .query_map(rusqlite::params![req.limit, req.offset], |r| r.get(0))?
                    .collect::<std::result::Result<_, _>>()?;
                drop(stmt);
                let mut items = Vec::with_capacity(ids.len());
                for id in ids {
                    if let Some(row) = read_task_row(&db, &id)? {
                        items.push(public_task(&db, &row, false)?);
                    }
                }
                return Ok(json!({"items": items}));
            }
            "create" => {
                check_actor_limit(
                    &db,
                    "SELECT 1 FROM tasks WHERE creator=?",
                    actor,
                    "MAX_TASKS_PER_ACTOR",
                    store.settings.max_tasks_per_actor,
                )?;
                let (total, active, mine): (i64, i64, i64) = db.query_row(
                    "SELECT count(*), count(CASE WHEN finished IS NULL THEN 1 END),\
                     count(CASE WHEN finished IS NULL AND creator=? THEN 1 END) FROM tasks",
                    [actor],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
                if total >= MAX_RETAINED || active >= MAX_ACTIVE || mine >= MAX_PER_CREATOR {
                    return Err(Error::validation(
                        "Task capacity reached for workspace or creator",
                    ));
                }
                for dep in &req.dependencies {
                    let ok: Option<i64> = db
                        .query_row(
                            "SELECT 1 FROM tasks WHERE task_id=? AND state IN ('queued','running','complete')",
                            [dep],
                            |r| r.get(0),
                        )
                        .ok();
                    if ok.is_none() {
                        return Err(Error::validation("Unknown or unsuccessful dependency"));
                    }
                }
                let key = Uuid::new_v4().simple().to_string();
                db.execute(
                    "INSERT INTO tasks(task_id,title,creator,created,deadline,priority,state,max_attempts) \
                     VALUES(?,?,?,?,?,?,'queued',?)",
                    rusqlite::params![
                        &key,
                        req.title.as_deref().unwrap(),
                        actor,
                        now,
                        now + req.timeout_seconds as f64,
                        req.priority,
                        req.max_attempts
                    ],
                )?;
                for dep in &req.dependencies {
                    db.execute(
                        "INSERT INTO task_dependencies VALUES(?,?)",
                        rusqlite::params![&key, dep],
                    )?;
                }
                record_event(&db, &key, now, Some(actor), "create")?;
                let row = read_task_row(&db, &key)?.unwrap();
                return public_task(&db, &row, false);
            }
            "claim" => {
                let (running, mine): (i64, i64) = db.query_row(
                    "SELECT count(*),coalesce(sum(worker=?),0) FROM tasks WHERE state='running'",
                    [actor],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                if running >= MAX_RUNNING || mine >= MAX_PER_WORKER {
                    return Err(Error::validation(
                        "Concurrent task capacity reached for workspace or worker",
                    ));
                }
                let next_id: Option<String> = db
                    .query_row(
                        "SELECT task_id FROM tasks t WHERE state='queued' AND NOT EXISTS (\
                            SELECT 1 FROM task_dependencies d LEFT JOIN tasks p ON p.task_id=d.prerequisite \
                            WHERE d.task_id=t.task_id AND p.state IS NOT 'complete'\
                        ) ORDER BY created - priority * 60, t.rowid LIMIT 1",
                        [],
                        |r| r.get(0),
                    )
                    .ok();
                let Some(key) = next_id else {
                    return Ok(json!({"state": "idle"}));
                };
                let lease = Uuid::new_v4().simple().to_string();
                db.execute(
                    "UPDATE tasks SET state='running', worker=?, lease=?, attempts=attempts+1, \
                     lease_until=min(deadline, ?) WHERE task_id=?",
                    rusqlite::params![actor, &lease, now + LEASE_SECONDS, &key],
                )?;
                record_event(&db, &key, now, Some(actor), "claim")?;
                let row = read_task_row(&db, &key)?.unwrap();
                return public_task(&db, &row, true);
            }
            _ => {}
        }

        let key = req.task_id.as_deref().unwrap();
        let row = read_task_row(&db, key)?
            .ok_or_else(|| Error::validation("Unknown task"))?;
        if req.action == "status" {
            return public_task(&db, &row, false);
        }
        if req.action == "history" {
            let mut stmt = db.prepare(
                "SELECT at, actor, event FROM task_events WHERE task_id=? ORDER BY id LIMIT ? OFFSET ?",
            )?;
            let items: Vec<Value> = stmt
                .query_map(rusqlite::params![key, req.limit, req.offset], |r| {
                    Ok(json!({
                        "at": r.get::<_, f64>(0)?,
                        "actor": r.get::<_, Option<String>>(1)?,
                        "event": r.get::<_, String>(2)?,
                    }))
                })?
                .collect::<std::result::Result<_, _>>()?;
            return Ok(json!({"items": items}));
        }

        if req.action == "cancel" {
            if row.creator != actor || row.finished.is_some() {
                return Err(Error::validation(
                    "Only the creator can cancel active tasks",
                ));
            }
            stop_task(&db, key, now, "cancelled")?;
            block_descendants(&db, now)?;
        } else {
            if row.state != "running"
                || row.worker.as_deref() != Some(actor)
                || row.lease != req.lease
            {
                return Err(Error::validation("Missing or stale worker lease"));
            }
            if req.action == "heartbeat" {
                db.execute(
                    "UPDATE tasks SET lease_until=min(deadline,?) WHERE task_id=?",
                    rusqlite::params![now + LEASE_SECONDS, key],
                )?;
            } else {
                if let Some(ref sid) = req.set_id {
                    let ok: Option<i64> = db
                        .query_row(
                            "SELECT 1 FROM result_sets WHERE id=? AND expires>?",
                            rusqlite::params![sid, now],
                            |r| r.get(0),
                        )
                        .ok();
                    if ok.is_none() {
                        return Err(Error::validation("Result set unavailable or expired"));
                    }
                    db.execute(
                        "UPDATE tasks SET set_id=? WHERE task_id=?",
                        rusqlite::params![sid, key],
                    )?;
                }
                if req.action == "checkpoint" {
                    let count: i64 = db.query_row(
                        "SELECT count(*) FROM task_events WHERE task_id=? AND event='checkpoint'",
                        [key],
                        |r| r.get(0),
                    )?;
                    if count >= MAX_CHECKPOINTS {
                        return Err(Error::validation("Checkpoint limit reached"));
                    }
                    db.execute(
                        "UPDATE tasks SET checkpoint=? WHERE task_id=?",
                        rusqlite::params![req.checkpoint.as_deref(), key],
                    )?;
                } else if req.action == "fail" {
                    stop_task(&db, key, now, "failed")?;
                    block_descendants(&db, now)?;
                } else {
                    stop_task(&db, key, now, "complete")?;
                }
            }
        }
        if req.action != "heartbeat" {
            record_event(&db, key, now, Some(actor), &req.action)?;
        }
        let updated = read_task_row(&db, key)?.unwrap();
        public_task(&db, &updated, false)
    })();
    match res {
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
