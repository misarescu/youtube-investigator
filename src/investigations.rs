use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::db::Store;
use crate::error::{Error, Result};
use crate::evidence::{set_id_re, validate_limit, validate_offset, video_id};
use crate::providers::{Discovery, Provider, VideoPage, pacific_day_and_midnight, roll_quota_day};

pub const LEASE_SECONDS: i64 = 120;
pub const RETENTION_SECONDS: i64 = 30 * 86_400;

const PENDING_SQL: &str = "SELECT position,filters,token,pages FROM discovery_queries \
    WHERE investigation=? AND (pages=0 OR token IS NOT NULL) ORDER BY pages,position LIMIT 1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryProgress {
    pub filters: Discovery,
    pub pages: i64,
    pub complete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Match {
    pub video_id: String,
    pub queries: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Investigation {
    pub investigation_id: String,
    pub provider: String,
    pub state: String,
    pub message: String,
    pub retry_after: Option<i64>,
    pub day: String,
    pub day_timezone: String,
    pub daily_budget: i64,
    pub spent: i64,
    pub shared_daily_budget: i64,
    pub shared_spent: i64,
    pub queries: Vec<QueryProgress>,
    pub total_videos: i64,
    pub videos: Vec<Match>,
}

fn state_message(state: &str) -> &'static str {
    match state {
        "ready" => "Resume to fetch one page.",
        "running" => "Page in progress. Check status again or resume after the lease expires.",
        "complete" => "All queries complete.",
        "budget_exhausted" => "Daily provider budget exhausted. Resume after midnight Pacific time.",
        "cooldown" => "Provider rate or quota limit. Wait at least retry_after seconds before resuming.",
        "invalid_page_token" => "Rejected or repeated page token. Start a new investigation.",
        "provider_error" => "Search failed. Check credentials, filters and connectivity before resuming.",
        "access_denied" => "Check API key and permissions before resuming.",
        _ => "Unknown state.",
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub struct Investigations {
    store: Store,
    provider: Provider,
    name: &'static str,
}

impl Investigations {
    pub fn new(store: Store, provider: Provider) -> Self {
        let name = store.settings.provider_name();
        Self {
            store,
            provider,
            name,
        }
    }

    fn with_tx<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection, i64, &str) -> Result<T>,
    {
        let db = self.store.connect()?;
        db.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> Result<T> {
            let now = now_secs();
            let (day, _) = pacific_day_and_midnight(now);
            db.execute(
                "DELETE FROM investigations WHERE created<=?",
                [now - RETENTION_SECONDS],
            )?;
            roll_quota_day(&db, self.name, &day, &self.store.settings)?;
            f(&db, now, &day)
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

    fn get_row(&self, db: &Connection, key: &str, day: &str) -> Result<InvRow> {
        db.execute(
            "UPDATE investigations SET spent=0,day=?, \
             state=CASE WHEN state='budget_exhausted' THEN 'ready' ELSE state END \
             WHERE id=? AND day<>?",
            rusqlite::params![day, key, day],
        )?;
        db.query_row(
            "SELECT i.budget,i.spent,i.state,i.lease,i.lease_until,\
             q.budget shared_budget,q.spent shared_spent,q.retry_at \
             FROM investigations i JOIN discovery_quota q ON i.provider=q.provider \
             WHERE i.id=? AND i.provider=?",
            rusqlite::params![key, self.name],
            |r| {
                Ok(InvRow {
                    budget: r.get(0)?,
                    spent: r.get(1)?,
                    state: r.get(2)?,
                    lease: r.get(3)?,
                    lease_until: r.get(4)?,
                    shared_budget: r.get(5)?,
                    shared_spent: r.get(6)?,
                    retry_at: r.get(7)?,
                })
            },
        )
        .map_err(|_| {
            Error::validation("Investigation unavailable. Check ID, provider and 30-day expiry")
        })
    }

    pub fn start(
        &self,
        queries: &[String],
        daily_budget: i64,
        page_size: usize,
        channel_id: Option<&str>,
        published_after: Option<&str>,
        published_before: Option<&str>,
    ) -> Result<Investigation> {
        let filters = self.prepare_start(
            queries, daily_budget, page_size, channel_id, published_after, published_before,
        )?;
        let key = Uuid::new_v4().simple().to_string();
        self.with_tx(|db, now, day| {
            self.insert_start(db, &key, now, day, daily_budget, &filters)
        })?;
        self.status(&key, 20, 0)
    }

    /// Resolve handles outside the write transaction, including for workflow runs.
    pub(crate) fn prepare_start(
        &self,
        queries: &[String],
        daily_budget: i64,
        page_size: usize,
        channel_id: Option<&str>,
        published_after: Option<&str>,
        published_before: Option<&str>,
    ) -> Result<Vec<Discovery>> {
        if queries.is_empty() || queries.len() > 20 {
            return Err(Error::validation("Expected 1–20 queries"));
        }
        if !(0..=1_000_000).contains(&daily_budget) {
            return Err(Error::out_of_range("daily_budget", 0, 1_000_000));
        }
        if !(1..=50).contains(&page_size) {
            return Err(Error::out_of_range("page_size", 1, 50));
        }
        let resolved_channel = match channel_id {
            Some(ch) => Some(self.provider.resolve_channel(ch)?),
            None => None,
        };
        let mut filters = Vec::with_capacity(queries.len());
        let mut seen = HashSet::new();
        for q in queries {
            let mut d = Discovery {
                query: Some(q.clone()),
                channel_id: resolved_channel.clone(),
                published_after: published_after.map(ToString::to_string),
                published_before: published_before.map(ToString::to_string),
                limit: page_size,
                page_token: None,
            };
            d.validate()?;
            if !seen.insert(d.query.clone().unwrap()) {
                return Err(Error::validation("Provide distinct queries"));
            }
            filters.push(d);
        }
        Ok(filters)
    }

    pub(crate) fn insert_start(
        &self,
        db: &Connection,
        key: &str,
        now: i64,
        day: &str,
        daily_budget: i64,
        filters: &[Discovery],
    ) -> Result<()> {
        db.execute(
            "INSERT INTO investigations(id,provider,created,budget,day) VALUES (?,?,?,?,?)",
            rusqlite::params![key, self.name, now, daily_budget, day],
        )?;
        for (i, f) in filters.iter().enumerate() {
            let raw = serde_json::to_string(f).map_err(|e| Error::runtime(e.to_string()))?;
            db.execute(
                "INSERT INTO discovery_queries(investigation,position,filters) VALUES (?,?,?)",
                rusqlite::params![key, i as i64, raw],
            )?;
        }
        Ok(())
    }

    pub fn status(&self, investigation_id: &str, limit: i64, offset: i64) -> Result<Investigation> {
        if !set_id_re().is_match(investigation_id) {
            return Err(Error::invalid_hex_id("investigation_id"));
        }
        let limit = validate_limit(limit)? as i64;
        let offset = validate_offset(offset)? as i64;
        self.with_tx(|db, now, day| {
            let row = self.get_row(db, investigation_id, day)?;
            let mut progress = Vec::new();
            {
                let mut stmt = db.prepare(
                    "SELECT filters,token,pages FROM discovery_queries WHERE investigation=? ORDER BY position",
                )?;
                let items = stmt.query_map([investigation_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })?;
                for item in items {
                    let (raw, tok, pages) = item?;
                    let mut filters: Discovery =
                        serde_json::from_str(&raw).map_err(|e| Error::runtime(e.to_string()))?;
                    let complete = pages > 0 && tok.is_none();
                    filters.page_token = tok;
                    progress.push(QueryProgress {
                        filters,
                        pages,
                        complete,
                    });
                }
            }
            let total: i64 = db.query_row(
                "SELECT count(DISTINCT video) FROM discovery_matches WHERE investigation=?",
                [investigation_id],
                |r| r.get(0),
            )?;
            let mut matches = Vec::new();
            {
                let mut stmt = db.prepare(
                    "SELECT video,group_concat(position) FROM discovery_matches \
                     WHERE investigation=? GROUP BY video ORDER BY video LIMIT ? OFFSET ?",
                )?;
                let rows = stmt.query_map(rusqlite::params![investigation_id, limit, offset], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?;
                for r in rows {
                    let (vid, pos_str) = r?;
                    let mut positions: Vec<usize> = pos_str
                        .split(',')
                        .filter_map(|s| s.parse::<usize>().ok())
                        .collect();
                    positions.sort_unstable();
                    let qnames: Vec<String> = positions
                        .into_iter()
                        .filter_map(|i| progress.get(i).and_then(|p| p.filters.query.clone()))
                        .collect();
                    matches.push(Match {
                        video_id: vid,
                        queries: qnames,
                    });
                }
            }
            let mut state = row.state;
            let mut retry = None;
            if !matches!(state.as_str(), "complete" | "invalid_page_token") {
                if row.lease_until.unwrap_or(0) > now {
                    retry = Some(row.lease_until.unwrap_or(0) - now);
                    state = "running".into();
                } else if row.retry_at > now {
                    retry = Some(row.retry_at - now);
                    state = "cooldown".into();
                } else if state == "budget_exhausted" {
                    let (_, midnight) = pacific_day_and_midnight(now);
                    retry = Some((midnight - now).max(1));
                }
            }
            let message = if row.budget == 0 && state == "ready" {
                "Saved plan only (daily_budget=0); no discovery pages will be dispatched.".to_string()
            } else {
                state_message(&state).to_string()
            };
            Ok(Investigation {
                investigation_id: investigation_id.to_string(),
                provider: self.name.to_string(),
                state,
                message,
                retry_after: retry,
                day: day.to_string(),
                day_timezone: "America/Los_Angeles (Pacific)".to_string(),
                daily_budget: row.budget,
                spent: row.spent,
                shared_daily_budget: row.shared_budget,
                shared_spent: row.shared_spent,
                queries: progress,
                total_videos: total,
                videos: matches,
            })
        })
    }

    // Called inside the same immediate transaction as the shared reservation.
    fn reserve_page(
        &self,
        db: &Connection,
        key: &str,
        lease: &str,
        now: i64,
        day: &str,
    ) -> Result<()> {
        let row = self.get_row(db, key, day)?;
        if row.lease.as_deref() != Some(lease)
            || row.lease_until.unwrap_or(0) <= now
            || row.retry_at > now
        {
            return Err(Error::runtime("Investigation lease unavailable"));
        }
        if row.spent >= row.budget {
            let (_, midnight) = pacific_day_and_midnight(now);
            return Err(Error::DailyBudget {
                retry_after: (midnight - now).max(1) as u64,
            });
        }
        db.execute(
            "UPDATE investigations SET spent=spent+1 WHERE id=?",
            [key],
        )?;
        Ok(())
    }

    pub fn resume(&self, investigation_id: &str) -> Result<Investigation> {
        if !set_id_re().is_match(investigation_id) {
            return Err(Error::invalid_hex_id("investigation_id"));
        }
        let lease = Uuid::new_v4().simple().to_string();
        let claimed: Option<(i64, String, Option<String>)> = self.with_tx(|db, now, day| {
            let row = self.get_row(db, investigation_id, day)?;
            let item: Option<(i64, String, Option<String>)> = db
                .query_row(PENDING_SQL, [investigation_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .ok();
            if item.is_none()
                || row.state == "invalid_page_token"
                || row.lease_until.unwrap_or(0) > now
                || row.retry_at > now
            {
                return Ok(None);
            }
            db.execute(
                "UPDATE investigations SET lease=?,lease_until=? WHERE id=?",
                rusqlite::params![&lease, now + LEASE_SECONDS, investigation_id],
            )?;
            Ok(item)
        })?;
        if let Some((position, filters_json, token)) = claimed {
            self.fetch(investigation_id, &lease, position, &filters_json, token)?;
        }
        self.status(investigation_id, 20, 0)
    }

    fn fetch(
        &self,
        key: &str,
        lease: &str,
        position: i64,
        filters_json: &str,
        token: Option<String>,
    ) -> Result<()> {
        let mut filters: Discovery =
            serde_json::from_str(filters_json).map_err(|e| Error::runtime(e.to_string()))?;
        let had_token = token.is_some();
        filters.page_token = token;

        let mut page: Option<VideoPage> = None;
        let mut state = "ready".to_string();
        let mut retry: i64 = 0;

        let res = self.provider.search(
            filters,
            Some(&|db, now, day| self.reserve_page(db, key, lease, now, day)),
        );
        match res {
            Ok(vp) => page = Some(vp),
            Err(Error::DailyBudget { .. }) => state = "budget_exhausted".into(),
            Err(e) => {
                if let Error::Provider {
                    status,
                    retry_after,
                    ..
                } = e
                {
                    if retry_after.is_some() || status == 429 {
                        retry = retry_after.unwrap_or(60) as i64;
                    } else if status == 400 && had_token {
                        state = "invalid_page_token".into();
                    } else if matches!(status, 401 | 403) {
                        state = "access_denied".into();
                    } else {
                        state = "provider_error".into();
                    }
                } else {
                    state = "provider_error".into();
                }
            }
        }

        self.with_tx(|db, _now, day| {
            if retry > 0 {
                db.execute(
                    "UPDATE discovery_quota SET retry_at=max(retry_at,?) WHERE provider=?",
                    rusqlite::params![now_secs() + retry, self.name],
                )?;
            }
            if self.get_row(db, key, day)?.lease.as_deref() != Some(lease) {
                return Ok(());
            }
            if let Some(ref vp) = page {
                if let Some(ref next_tok) = vp.next_page_token {
                    let digest = Sha256::digest(next_tok.as_bytes());
                    let inserted = db.execute(
                        "INSERT INTO discovery_tokens(investigation,position,digest) \
                         VALUES (?,?,?) ON CONFLICT DO NOTHING",
                        rusqlite::params![key, position, digest.as_slice()],
                    )?;
                    if inserted == 0 {
                        page = None;
                        state = "invalid_page_token".into();
                    }
                }
            }
            if let Some(vp) = page {
                for v in &vp.videos {
                    db.execute(
                        "INSERT INTO discovery_matches(investigation,video,position) \
                         VALUES (?,?,?) ON CONFLICT DO NOTHING",
                        rusqlite::params![key, video_id(&v.video_id)?, position],
                    )?;
                }
                db.execute(
                    "UPDATE discovery_queries SET token=?,pages=pages+1 \
                     WHERE investigation=? AND position=?",
                    rusqlite::params![vp.next_page_token, key, position],
                )?;
                let more: Option<i64> = db
                    .query_row(PENDING_SQL, [key], |r| r.get(0))
                    .ok();
                if more.is_none() {
                    state = "complete".into();
                }
            }
            db.execute(
                "UPDATE investigations SET state=?,lease=NULL,lease_until=NULL WHERE id=?",
                rusqlite::params![&state, key],
            )?;
            Ok(())
        })
    }
}

struct InvRow {
    budget: i64,
    spent: i64,
    state: String,
    lease: Option<String>,
    lease_until: Option<i64>,
    shared_budget: i64,
    shared_spent: i64,
    retry_at: i64,
}
