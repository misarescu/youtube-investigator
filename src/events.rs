use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::db::Store;
use crate::error::{Error, Result};
use crate::evidence::validate_limit;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventRequest {
    #[serde(default)]
    pub after: i64,
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default)]
    pub wait_seconds: u64,
}

fn default_limit() -> i64 {
    50
}

pub fn events(store: &Store, req: EventRequest) -> Result<Value> {
    if req.after < 0 {
        return Err(Error::validation("after must be non-negative"));
    }
    let limit = validate_limit(req.limit)? as i64;
    if req.wait_seconds > 20 {
        return Err(Error::validation("wait_seconds must be between 0 and 20"));
    }
    let deadline = Instant::now() + Duration::from_secs(req.wait_seconds);
    loop {
        let (floor, items, last_seq) = {
            let db = store.connect()?;
            db.execute_batch("BEGIN")?;
            let floor: i64 = db.query_row("SELECT floor FROM feed_state", [], |r| r.get(0))?;
            if req.after > 0 && req.after < floor {
                return Err(Error::validation(
                    "Cursor expired; rebuild the workspace snapshot",
                ));
            }
            let mut stmt = db.prepare(
                "SELECT seq,created,kind,resource FROM changes WHERE seq>? ORDER BY seq LIMIT ?",
            )?;
            let mut items = Vec::new();
            let mut last_seq = None;
            let rows = stmt.query_map(rusqlite::params![req.after, limit], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            for row in rows {
                let (seq, created, kind, resource) = row?;
                last_seq = Some(seq);
                items.push(json!({
                    "seq": seq,
                    "created": created,
                    "kind": kind,
                    "resource": resource,
                }));
            }
            (floor, items, last_seq)
        };
        let now = Instant::now();
        if !items.is_empty() || now >= deadline {
            let cursor = last_seq.unwrap_or_else(|| req.after.max(floor));
            return Ok(json!({
                "items": items,
                "floor": floor,
                "cursor": cursor,
            }));
        }
        let sleep_dur = (deadline - now).min(Duration::from_millis(500));
        std::thread::sleep(sleep_dur);
    }
}

pub fn notify(store: &Store, req: EventRequest) -> Result<Value> {
    let endpoint = store
        .settings
        .notification_url
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::validation("Configure NOTIFICATION_URL and NOTIFICATION_TOKEN"))?;
    let token = store
        .settings
        .notification_token
        .as_ref()
        .map(crate::config::Secret::expose)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::validation("Configure NOTIFICATION_URL and NOTIFICATION_TOKEN"))?;
    let batch = events(store, req)?;
    let count = batch["items"].as_array().map(Vec::len).unwrap_or(0);
    if count > 0 {
        let client = Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(Policy::none())
            .no_proxy()
            .build()
            .map_err(|_| Error::validation("Notification failed; keep previous cursor"))?;
        let resp = client
            .post(endpoint)
            .header("Authorization", format!("Bearer {token}"))
            .json(&batch)
            .send()
            .map_err(|_| Error::validation("Notification failed; keep previous cursor"))?;
        if !resp.status().is_success() {
            return Err(Error::validation(
                "Notification rejected; keep previous cursor",
            ));
        }
    }
    Ok(json!({
        "cursor": batch["cursor"],
        "count": count,
    }))
}
