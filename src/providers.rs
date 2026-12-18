use std::collections::BTreeMap;
use std::io::Read;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jiff::{Timestamp, tz};
use regex::Regex;
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::config::{ProviderKind, Settings};
use crate::datetime::{Rfc3339, parse_rfc3339};
use crate::db::Store;
use crate::error::{Error, Result};
use crate::evidence::{source_url, validate_language, video_id};
use crate::operations::count;

const FIXTURE_JSON: &str = include_str!("fixture.json");
const BASE_URL: &str = "https://www.googleapis.com/youtube/v3/";
const INVALID: &str = "YouTube returned malformed data";
/// Invoked only for an uncached page, under the coordinator's write lock.
pub type PageReservation<'a> = &'a dyn Fn(&rusqlite::Connection, i64, &str) -> Result<()>;

/// https://developers.google.com/youtube/v3/determine_quota_cost
/// Fail closed when adding an endpoint without a known charge.
fn unit_cost(resource: &str) -> Result<i64> {
    match resource {
        "search" | "channels" | "videos" | "commentThreads" => Ok(1),
        "captions" => Ok(50),
        name if name.starts_with("captions/") => Ok(200),
        _ => Err(Error::runtime("Unknown YouTube quota cost")),
    }
}

pub(crate) fn roll_quota_day(
    db: &rusqlite::Connection,
    provider: &str,
    day: &str,
    settings: &Settings,
) -> Result<()> {
    db.execute(
        "INSERT INTO discovery_quota(provider,day,budget,unit_budget) VALUES (?,?,?,?) \
         ON CONFLICT(provider) DO UPDATE SET day=excluded.day, \
         spent=CASE WHEN day=excluded.day THEN spent ELSE 0 END, \
         units_spent=CASE WHEN day=excluded.day THEN units_spent ELSE 0 END, \
         budget=CASE WHEN day=excluded.day THEN min(budget,excluded.budget) ELSE excluded.budget END, \
         unit_budget=CASE WHEN day=excluded.day AND unit_budget IS NOT NULL \
         THEN min(unit_budget,excluded.unit_budget) ELSE excluded.unit_budget END",
        rusqlite::params![provider, day, settings.discovery_daily_budget, settings.youtube_daily_budget],
    )?;
    Ok(())
}

fn channel_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^UC[a-zA-Z0-9_-]{22}$").unwrap())
}

fn channel_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:UC[a-zA-Z0-9_-]{22}|@[a-zA-Z0-9_.-]{3,30})$").unwrap())
}

fn track_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9_-]{1,256}={0,2}$").unwrap())
}

pub fn validate_channel_ref(ch: &str) -> Result<String> {
    if !channel_ref_re().is_match(ch) {
        return Err(Error::validation(
            "Expected a YouTube channel ID (UC...) or @handle",
        ));
    }
    Ok(ch.to_string())
}

pub fn validate_channel_id(ch: &str) -> Result<String> {
    if !channel_id_re().is_match(ch) {
        return Err(Error::validation("Expected a UC... YouTube channel ID"));
    }
    Ok(ch.to_string())
}

pub fn validate_track_id(tid: &str) -> Result<String> {
    if !track_id_re().is_match(tid) {
        return Err(Error::validation("Invalid caption track_id"));
    }
    Ok(tid.to_string())
}

pub fn pacific_day_and_midnight(now_secs: i64) -> (String, i64) {
    static PACIFIC: tz::TimeZone = tz::get!("America/Los_Angeles");
    let utc = Timestamp::from_second(now_secs).unwrap_or_else(|_| Timestamp::now());
    let day = PACIFIC.to_datetime(utc).date();
    // Resolve the next local midnight independently. Its UTC offset may change today.
    let midnight = day
        .tomorrow()
        .and_then(|date| PACIFIC.to_timestamp(date.at(0, 0, 0, 0)))
        .map_or_else(|_| utc.as_second() + 86_400, |ts| ts.as_second());
    (day.to_string(), midnight)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Discovery {
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub published_after: Option<String>,
    #[serde(default)]
    pub published_before: Option<String>,
    #[serde(default = "default_page_size")]
    pub limit: usize,
    #[serde(default)]
    pub page_token: Option<String>,
}

fn default_page_size() -> usize {
    10
}

impl Discovery {
    pub fn validate(&mut self) -> Result<()> {
        self.validate_and_parse_dates().map(|_| ())
    }

    fn validate_and_parse_dates(&mut self) -> Result<(Option<Rfc3339>, Option<Rfc3339>)> {
        if let Some(q) = self.query.take() {
            let trimmed = q.trim().to_string();
            if trimmed.is_empty() || trimmed.chars().count() > 256 {
                return Err(Error::validation("Query must be 1–256 characters"));
            }
            self.query = Some(trimmed);
        }
        if let Some(ch) = &self.channel_id {
            validate_channel_id(ch)?;
        }
        if self.query.is_none() && self.channel_id.is_none() {
            return Err(Error::validation("Supply query or channel_id"));
        }
        if !(1..=50).contains(&self.limit) {
            return Err(Error::validation("limit must be between 1 and 50"));
        }
        if let Some(tok) = &self.page_token {
            if tok.is_empty() || tok.chars().count() > 512 {
                return Err(Error::validation("Invalid page_token"));
            }
        }
        let after = match &self.published_after {
            Some(s) => Some(
                parse_rfc3339(s)
                    .ok_or_else(|| Error::validation("published_after must be RFC3339 with timezone"))?,
            ),
            None => None,
        };
        let before = match &self.published_before {
            Some(s) => Some(
                parse_rfc3339(s)
                    .ok_or_else(|| Error::validation("published_before must be RFC3339 with timezone"))?,
            ),
            None => None,
        };
        if let (Some(a), Some(b)) = (after, before) {
            if a >= b {
                return Err(Error::validation(
                    "published_after must precede published_before",
                ));
            }
        }
        Ok((after, before))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Video {
    pub video_id: String,
    pub title: String,
    pub channel: String,
    pub channel_id: Option<String>,
    pub published_at: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoPage {
    pub videos: Vec<Video>,
    pub next_page_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommentPage {
    pub comments: Vec<Value>,
    pub next_page_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Track {
    pub track_id: String,
    pub language: String,
    pub name: String,
}

pub fn parse_video_page(result: &Value) -> Result<VideoPage> {
    let items = result
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::provider(INVALID, 502, None))?;
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut videos: Vec<Video> = Vec::new();
    for item in items {
        let vid_raw = item
            .get("id")
            .and_then(|v| v.get("videoId"))
            .and_then(Value::as_str)
            .ok_or_else(|| Error::provider(INVALID, 502, None))?;
        let v = video_id(vid_raw).map_err(|_| Error::provider(INVALID, 502, None))?;
        let s = item
            .get("snippet")
            .and_then(Value::as_object)
            .ok_or_else(|| Error::provider(INVALID, 502, None))?;
        let title = s
            .get("title")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::provider(INVALID, 502, None))?
            .to_string();
        let channel = s
            .get("channelTitle")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::provider(INVALID, 502, None))?
            .to_string();
        let published_at = s
            .get("publishedAt")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::provider(INVALID, 502, None))?
            .to_string();
        let channel_id = s
            .get("channelId")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let url = source_url(&v).map_err(|_| Error::provider(INVALID, 502, None))?;
        let video = Video {
            video_id: v.clone(),
            title,
            channel,
            channel_id,
            published_at,
            url,
        };
        if let Some(&pos) = seen.get(&v) {
            videos[pos] = video;
        } else {
            seen.insert(v, videos.len());
            videos.push(video);
        }
    }
    let next_page_token = result
        .get("nextPageToken")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    Ok(VideoPage {
        videos,
        next_page_token,
    })
}

/// Longest wait a provider response may impose. The cooldown is shared by every
/// actor on the workspace, so one response must not close the provider for longer.
pub const MAX_RETRY_SECONDS: u64 = 86_400;

pub fn retry_seconds(value: &str) -> u64 {
    if value.is_ascii() && !value.is_empty() && value.len() <= 9 && value.bytes().all(|b| b.is_ascii_digit())
    {
        return value.parse::<u64>().unwrap_or(60).clamp(1, MAX_RETRY_SECONDS);
    }
    if let Ok(when) = httpdate::parse_http_date(value) {
        let now = SystemTime::now();
        return when
            .duration_since(now)
            .map(|d| d.as_secs().clamp(1, MAX_RETRY_SECONDS))
            .unwrap_or(1);
    }
    60
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub struct SharedCoordinator {
    store: Store,
    name: &'static str,
}

impl SharedCoordinator {
    pub fn new(store: Store, name: &'static str) -> Self {
        Self { store, name }
    }

    pub fn clear(&self) -> Result<()> {
        let db = self.store.connect()?;
        db.execute_batch("BEGIN IMMEDIATE")?;
        db.execute("DELETE FROM provider_cache", [])?;
        db.execute("DELETE FROM provider_flights", [])?;
        db.execute_batch("COMMIT")?;
        Ok(())
    }

    fn charge(
        &self,
        db: &rusqlite::Connection,
        resource: &str,
        now: f64,
        reserve: Option<PageReservation<'_>>,
    ) -> Result<()> {
        let units = unit_cost(resource)?;
        let searches = i64::from(resource == "search");
        let (day, midnight) = pacific_day_and_midnight(now as i64);
        roll_quota_day(db, self.name, &day, &self.store.settings)?;
        let available: bool = db.query_row(
            "SELECT units_spent+?<=unit_budget AND (?=0 OR spent<budget) \
             FROM discovery_quota WHERE provider=?",
            rusqlite::params![units, searches, self.name],
            |r| r.get(0),
        )?;
        if !available {
            return Err(Error::DailyBudget {
                retry_after: (midnight as f64 - now).ceil().max(1.0) as u64,
            });
        }
        if let Some(reserve_page) = reserve {
            reserve_page(db, now as i64, &day)?;
        }
        db.execute(
            "UPDATE discovery_quota SET spent=spent+?,units_spent=units_spent+? WHERE provider=?",
            rusqlite::params![searches, units, self.name],
        )?;
        Ok(())
    }

    fn fixture_charge(&self, resource: &str, reserve: Option<PageReservation<'_>>) -> Result<()> {
        let mut db = self.store.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let result = self.charge(&tx, resource, now_unix(), reserve);
        if matches!(result, Ok(()) | Err(Error::DailyBudget { .. })) {
            tx.commit()?;
        }
        result
    }

    fn check_rate(&self, db: &rusqlite::Connection, now: f64) -> Result<()> {
        let cooldown: Option<i64> = db
            .query_row(
                "SELECT retry_at FROM discovery_quota WHERE provider=?",
                [self.name],
                |r| r.get(0),
            )
            .ok();
        let mut wait = cooldown
            .map(|c| ((c as f64) - now).ceil().max(0.0) as i64)
            .unwrap_or(0);
        db.execute(
            "DELETE FROM provider_requests WHERE started<=?",
            [now - 60.0],
        )?;
        let mut stmt =
            db.prepare("SELECT started,rpm FROM provider_requests ORDER BY started")?;
        let starts: Vec<(f64, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        let mut limit = self.store.settings.youtube_requests_per_minute as i64;
        for &(_, rpm) in &starts {
            limit = limit.min(rpm);
        }
        if (starts.len() as i64) >= limit && limit > 0 {
            let idx = starts.len() - (limit as usize);
            let w = (starts[idx].0 + 60.0 - now).ceil() as i64;
            wait = wait.max(w);
        }
        if wait > 0 {
            return Err(Error::provider(
                format!("Rate limited. Retry in {wait}s"),
                429,
                Some(wait as u64),
            ));
        }
        Ok(())
    }

    fn cached(&self, db: &rusqlite::Connection, digest: &[u8], now: f64) -> Option<Vec<u8>> {
        db.query_row(
            "SELECT body FROM provider_cache WHERE digest=? AND expires>? AND created>?",
            rusqlite::params![
                digest,
                now,
                now - self.store.settings.youtube_cache_seconds as f64
            ],
            |r| r.get(0),
        )
        .ok()
    }

    fn wait_flight(&self, digest: &[u8], owner: &str) -> Result<Vec<u8>> {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            let db = self.store.connect()?;
            let now = now_unix();
            let active: Option<i64> = db
                .query_row(
                    "SELECT 1 FROM provider_flights WHERE owner=? AND expires>?",
                    rusqlite::params![owner, now],
                    |r| r.get(0),
                )
                .ok();
            if active.is_some() {
                continue;
            }
            if let Some(hit) = self.cached(&db, digest, now) {
                return Ok(hit);
            }
            break;
        }
        Err(Error::provider(
            "Concurrent YouTube request unavailable. Retry later",
            503,
            None,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn request<F>(
        &self,
        resource: &str,
        params: &BTreeMap<String, String>,
        download: F,
        oauth: bool,
        fresh: bool,
        reserve: Option<PageReservation<'_>>,
    ) -> Result<Vec<u8>>
    where
        F: FnOnce() -> Result<Vec<u8>>,
    {
        let digest = if !oauth {
            let key_json = serde_json::to_vec(&(resource, params))
                .map_err(|e| Error::runtime(e.to_string()))?;
            Some(Sha256::digest(&key_json).to_vec())
        } else {
            None
        };
        let owner = Uuid::new_v4().simple().to_string();
        let ttl = self.store.settings.youtube_cache_seconds;
        let mut other_owner: Option<String> = None;

        {
            let db = self.store.connect()?;
            db.execute_batch("BEGIN IMMEDIATE")?;
            let pre = (|| -> Result<Option<Vec<u8>>> {
                let now = now_unix();
                db.execute("DELETE FROM provider_cache WHERE expires<=?", [now])?;
                db.execute("DELETE FROM provider_flights WHERE expires<=?", [now])?;
                if let Some(ref dig) = digest {
                    if ttl > 0 && !fresh {
                        if let Some(hit) = self.cached(&db, dig, now) {
                            count(&db, "cache_hits", 1)?;
                            if resource == "search" {
                                count(&db, "search_cache_hits", 1)?;
                            }
                            return Ok(Some(hit));
                        }
                    }
                    other_owner = db
                        .query_row(
                            "SELECT owner FROM provider_flights WHERE digest=?",
                            [dig.as_slice()],
                            |r| r.get(0),
                        )
                        .ok();
                }
                if other_owner.is_some() {
                    count(&db, "joined_requests", 1)?;
                } else {
                    self.check_rate(&db, now)?;
                    self.charge(&db, resource, now, reserve)?;
                    db.execute(
                        "INSERT INTO provider_requests VALUES (?,?,?)",
                        rusqlite::params![
                            &owner,
                            now,
                            self.store.settings.youtube_requests_per_minute as i64
                        ],
                    )?;
                    if let Some(ref dig) = digest {
                        db.execute("DELETE FROM provider_cache WHERE digest=?", [dig.as_slice()])?;
                        db.execute(
                            "INSERT INTO provider_flights VALUES (?,?,?)",
                            rusqlite::params![dig.as_slice(), &owner, now + 120.0],
                        )?;
                    }
                }
                Ok(None)
            })();
            match pre {
                Ok(Some(hit)) => {
                    db.execute_batch("COMMIT")?;
                    return Ok(hit);
                }
                Ok(None) => {
                    db.execute_batch("COMMIT")?;
                }
                Err(e @ Error::DailyBudget { .. }) => {
                    // A tighter limit still applies to the rest of this Pacific day.
                    db.execute_batch("COMMIT")?;
                    return Err(e);
                }
                Err(e) => {
                    let _ = db.execute_batch("ROLLBACK");
                    return Err(e);
                }
            }
        }

        if let (Some(other), Some(dig)) = (other_owner, &digest) {
            if ttl == 0 {
                return Err(Error::provider(
                    "Identical YouTube request in progress. Retry later",
                    503,
                    None,
                ));
            }
            return self.wait_flight(dig, &other);
        }
        let result = download();
        let cooldown = result
            .as_ref()
            .err()
            .and_then(Error::retry_after)
            .map(|ra| (now_unix() + ra as f64).ceil() as i64);

        if let Ok(db) = self.store.connect() {
            if db.execute_batch("BEGIN IMMEDIATE").is_ok() {
                if let Some(cd) = cooldown {
                    let _ = db.execute(
                        "INSERT INTO discovery_quota(provider,day,budget,retry_at) VALUES (?,'',?,?) \
                         ON CONFLICT(provider) DO UPDATE SET retry_at=max(retry_at,excluded.retry_at)",
                        rusqlite::params![self.name, self.store.settings.discovery_daily_budget, cd],
                    );
                }
                let now = now_unix();
                let owned = db
                    .execute(
                        "DELETE FROM provider_flights WHERE owner=? AND expires>?",
                        rusqlite::params![&owner, now],
                    )
                    .unwrap_or(0);
                if owned > 0 && ttl > 0 {
                    if let (Ok(data), Some(dig)) = (&result, &digest) {
                        let _ = db.execute(
                            "INSERT INTO provider_cache VALUES (?,?,?,?)",
                            rusqlite::params![dig.as_slice(), now, now + ttl as f64, data.as_slice()],
                        );
                        let _ = db.execute(
                            "DELETE FROM provider_cache WHERE rowid IN \
                             (SELECT rowid FROM provider_cache ORDER BY created DESC,rowid DESC LIMIT -1 OFFSET 64)",
                            [],
                        );
                    }
                }
                let _ = db.execute_batch("COMMIT");
            }
        }
        result
    }
}

fn check_fixture_id(data: &Value, video: &str) -> Result<()> {
    if data["id"].as_str() != Some(video) {
        return Err(Error::provider("Unknown fixture video", 404, None));
    }
    Ok(())
}

pub enum Provider {
    Fixture {
        data: Value,
        shared: SharedCoordinator,
    },
    YouTube {
        settings: Settings,
        shared: SharedCoordinator,
        client: Client,
    },
}

impl Provider {
    pub fn new(store: &Store) -> Result<Self> {
        match store.settings.youtube_provider {
            ProviderKind::Fixture => {
                let data: Value = serde_json::from_str(FIXTURE_JSON)
                    .map_err(|e| Error::runtime(format!("Invalid fixture.json: {e}")))?;
                Ok(Self::Fixture {
                    data,
                    shared: SharedCoordinator::new(store.clone(), "fixture"),
                })
            }
            ProviderKind::Youtube => {
                let client = crate::http::blocking_client_builder()
                    .https_only(true)
                    .timeout(Duration::from_secs(15))
                    // object_store enables HTTP/2. Keep one dispatch per quota reservation.
                    .retry(reqwest::retry::never())
                    .redirect(Policy::none())
                    .no_proxy()
                    .build()
                    .map_err(|e| Error::runtime(e.to_string()))?;
                Ok(Self::YouTube {
                    settings: store.settings.clone(),
                    shared: SharedCoordinator::new(store.clone(), "youtube"),
                    client,
                })
            }
        }
    }

    pub fn resolve_channel(&self, channel: &str) -> Result<String> {
        let ch = validate_channel_ref(channel)?;
        match self {
            Self::Fixture { data, shared } => {
                if ch.starts_with('@') {
                    shared.fixture_charge("channels", None)?;
                }
                let cid = data["snippet"]["channelId"].as_str().unwrap_or("");
                if ch == cid
                    || matches!(
                        ch.to_ascii_lowercase().as_str(),
                        "@syntheticresearchchannel" | "@synthetic"
                    )
                {
                    return Ok(cid.to_string());
                }
                Err(Error::provider(
                    format!(
                        "YOUTUBE_PROVIDER=fixture only contains synthetic channel {cid} (@SyntheticResearchChannel). \
                         Set YOUTUBE_PROVIDER=youtube and YOUTUBE_API_KEY for live channels."
                    ),
                    404,
                    None,
                ))
            }
            Self::YouTube { .. } => {
                if ch.starts_with("UC") {
                    return Ok(ch);
                }
                let mut params = BTreeMap::new();
                params.insert("part".into(), "id".into());
                params.insert("forHandle".into(), ch);
                let data = self.yt_api("channels", &params, false, false, None)?;
                let items = data["items"]
                    .as_array()
                    .ok_or_else(|| Error::provider(INVALID, 502, None))?;
                if items.is_empty() {
                    return Err(Error::provider("Channel handle not found", 404, None));
                }
                let id = items[0]
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Error::provider(INVALID, 502, None))?;
                validate_channel_id(id).map_err(|_| Error::provider(INVALID, 502, None))
            }
        }
    }

    pub fn search(
        &self,
        mut filters: Discovery,
        reserve: Option<PageReservation<'_>>,
    ) -> Result<VideoPage> {
        let (after, before) = filters.validate_and_parse_dates()?;
        match self {
            Self::Fixture { data, shared } => {
                shared.fixture_charge("search", reserve)?;
                let s = &data["snippet"];
                let cid = s["channelId"].as_str().unwrap_or("");
                if let Some(ref fcid) = filters.channel_id {
                    if fcid != cid && filters.query.is_none() && filters.page_token.is_none() {
                        return Err(Error::provider(
                            format!(
                                "YOUTUBE_PROVIDER=fixture only contains synthetic channel {cid} (@SyntheticResearchChannel). \
                                 Set YOUTUBE_PROVIDER=youtube and YOUTUBE_API_KEY for live channels."
                            ),
                            404,
                            None,
                        ));
                    }
                }
                let pub_dt = s["publishedAt"].as_str().and_then(parse_rfc3339);
                let mut text = String::new();
                if let Some(obj) = s.as_object() {
                    for v in obj.values() {
                        if let Some(st) = v.as_str() {
                            text.push_str(st);
                            text.push(' ');
                        }
                    }
                }
                let text_low = text.to_lowercase();
                let query_miss = filters.query.as_deref().is_some_and(|q| {
                    !q.to_lowercase()
                        .split_whitespace()
                        .all(|w| text_low.contains(w))
                });
                let after_miss = matches!((pub_dt, after), (Some(p), Some(a)) if p < a);
                let before_miss = matches!((pub_dt, before), (Some(p), Some(b)) if p >= b);
                if filters.page_token.is_some()
                    || query_miss
                    || filters.channel_id.as_deref().is_some_and(|c| c != cid)
                    || after_miss
                    || before_miss
                {
                    return Ok(VideoPage {
                        videos: Vec::new(),
                        next_page_token: None,
                    });
                }
                parse_video_page(&serde_json::json!({
                    "items": [{"id": {"videoId": data["id"]}, "snippet": s}]
                }))
            }
            Self::YouTube { .. } => {
                let mut params = BTreeMap::new();
                params.insert("part".into(), "snippet".into());
                params.insert("type".into(), "video".into());
                params.insert("maxResults".into(), filters.limit.to_string());
                if let Some(q) = &filters.query {
                    params.insert("q".into(), q.clone());
                } else {
                    params.insert("order".into(), "date".into());
                }
                if let Some(c) = &filters.channel_id {
                    params.insert("channelId".into(), c.clone());
                }
                if let Some(tok) = &filters.page_token {
                    params.insert("pageToken".into(), tok.clone());
                }
                if let Some(a) = after {
                    params.insert("publishedAfter".into(), a.format_utc("Z"));
                }
                if let Some(b) = before {
                    params.insert("publishedBefore".into(), b.format_utc("Z"));
                }
                let data = self.yt_api("search", &params, false, false, reserve)?;
                parse_video_page(&data)
            }
        }
    }

    pub fn metadata(&self, video: &str, fresh: bool) -> Result<Value> {
        let v = video_id(video)?;
        match self {
            Self::Fixture { data, shared } => {
                shared.fixture_charge("videos", None)?;
                check_fixture_id(data, &v)?;
                Ok(serde_json::json!({"id": data["id"], "snippet": data["snippet"]}))
            }
            Self::YouTube { .. } => {
                let mut params = BTreeMap::new();
                params.insert("part".into(), "snippet,contentDetails,statistics".into());
                params.insert("id".into(), v.clone());
                let data = self.yt_api("videos", &params, false, fresh, None)?;
                let items = data["items"]
                    .as_array()
                    .ok_or_else(|| Error::provider(INVALID, 502, None))?;
                if items.is_empty() {
                    return Err(Error::provider("Video unavailable or private", 404, None));
                }
                let item = &items[0];
                if item.get("id").and_then(Value::as_str) != Some(v.as_str())
                    || !item.get("snippet").is_some_and(Value::is_object)
                {
                    return Err(Error::provider(INVALID, 502, None));
                }
                Ok(item.clone())
            }
        }
    }

    pub fn comments(
        &self,
        video: &str,
        limit: usize,
        page_token: Option<&str>,
    ) -> Result<CommentPage> {
        let v = video_id(video)?;
        if !(1..=50).contains(&limit) {
            return Err(Error::validation("limit must be between 1 and 50"));
        }
        match self {
            Self::Fixture { data, shared } => {
                shared.fixture_charge("commentThreads", None)?;
                check_fixture_id(data, &v)?;
                let comments = if page_token.is_some() {
                    Vec::new()
                } else {
                    vec![serde_json::json!({
                        "id": "fictional",
                        "snippet": {"textDisplay": data["comment"]}
                    })]
                };
                Ok(CommentPage {
                    comments,
                    next_page_token: None,
                })
            }
            Self::YouTube { .. } => {
                let mut params = BTreeMap::new();
                params.insert("part".into(), "snippet".into());
                params.insert("videoId".into(), v);
                params.insert("maxResults".into(), limit.to_string());
                params.insert("textFormat".into(), "plainText".into());
                if let Some(tok) = page_token {
                    if tok.is_empty() || tok.chars().count() > 512 {
                        return Err(Error::validation("Invalid page_token"));
                    }
                    params.insert("pageToken".into(), tok.to_string());
                }
                let data = self.yt_api("commentThreads", &params, false, false, None)?;
                let items = data["items"]
                    .as_array()
                    .ok_or_else(|| Error::provider(INVALID, 502, None))?;
                let mut comments = Vec::with_capacity(items.len());
                for item in items {
                    let top = item
                        .get("snippet")
                        .and_then(|s| s.get("topLevelComment"))
                        .ok_or_else(|| Error::provider(INVALID, 502, None))?;
                    comments.push(top.clone());
                }
                Ok(CommentPage {
                    comments,
                    next_page_token: data
                        .get("nextPageToken")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                })
            }
        }
    }

    pub fn tracks(&self, video: &str) -> Result<Vec<Track>> {
        let v = video_id(video)?;
        match self {
            Self::Fixture { data, shared } => {
                shared.fixture_charge("captions", None)?;
                check_fixture_id(data, &v)?;
                Ok(vec![Track {
                    track_id: "demo-en".into(),
                    language: "en".into(),
                    name: "Fictional English".into(),
                }])
            }
            Self::YouTube { .. } => {
                let mut params = BTreeMap::new();
                params.insert("part".into(), "snippet".into());
                params.insert("videoId".into(), v.clone());
                let data = self.yt_api("captions", &params, true, false, None)?;
                let items = data["items"]
                    .as_array()
                    .ok_or_else(|| Error::provider(INVALID, 502, None))?;
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let sn = item
                        .get("snippet")
                        .and_then(Value::as_object)
                        .ok_or_else(|| Error::provider(INVALID, 502, None))?;
                    if sn.get("videoId").and_then(Value::as_str) != Some(v.as_str()) {
                        return Err(Error::provider(INVALID, 502, None));
                    }
                    let tid = item
                        .get("id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| Error::provider(INVALID, 502, None))?;
                    let lang = sn
                        .get("language")
                        .and_then(Value::as_str)
                        .ok_or_else(|| Error::provider(INVALID, 502, None))?;
                    validate_track_id(tid).map_err(|_| Error::provider(INVALID, 502, None))?;
                    validate_language(lang).map_err(|_| Error::provider(INVALID, 502, None))?;
                    let name = sn
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    out.push(Track {
                        track_id: tid.to_string(),
                        language: lang.to_string(),
                        name,
                    });
                }
                Ok(out)
            }
        }
    }

    pub fn captions(&self, video: &str, track_id: &str) -> Result<(Vec<u8>, String)> {
        let tid = validate_track_id(track_id)?;
        match self {
            Self::Fixture { data, shared } => {
                let tracks = self.tracks(video)?;
                if tracks.first().map(|t| t.track_id.as_str()) != Some(tid.as_str()) {
                    return Err(Error::provider("Unknown fixture track", 404, None));
                }
                shared.fixture_charge(&format!("captions/{tid}"), None)?;
                let vtt = data["captions"].as_str().unwrap_or("");
                Ok((vtt.as_bytes().to_vec(), "en".to_string()))
            }
            Self::YouTube { .. } => {
                for track in self.tracks(video)? {
                    if track.track_id == tid {
                        let mut params = BTreeMap::new();
                        params.insert("tfmt".into(), "vtt".into());
                        let bytes = self.yt_request(
                            &format!("captions/{tid}"),
                            &params,
                            true,
                            false,
                            None,
                        )?;
                        return Ok((bytes, track.language));
                    }
                }
                Err(Error::provider(
                    "Caption track unavailable for this video",
                    404,
                    None,
                ))
            }
        }
    }

    fn yt_api(
        &self,
        resource: &str,
        params: &BTreeMap<String, String>,
        oauth: bool,
        fresh: bool,
        reserve: Option<PageReservation<'_>>,
    ) -> Result<Value> {
        let bytes = self.yt_request(resource, params, oauth, fresh, reserve)?;
        let mut parsed: Value =
            serde_json::from_slice(&bytes).map_err(|_| Error::provider(INVALID, 502, None))?;
        let obj = parsed
            .as_object_mut()
            .ok_or_else(|| Error::provider(INVALID, 502, None))?;
        if !obj.contains_key("items")
            && resource == "channels"
            && obj.get("pageInfo").is_some_and(Value::is_object)
        {
            obj.insert("items".into(), Value::Array(Vec::new()));
        } else if !obj.get("items").is_some_and(Value::is_array) {
            return Err(Error::provider(INVALID, 502, None));
        }
        Ok(parsed)
    }

    fn yt_request(
        &self,
        resource: &str,
        params: &BTreeMap<String, String>,
        oauth: bool,
        fresh: bool,
        reserve: Option<PageReservation<'_>>,
    ) -> Result<Vec<u8>> {
        let Self::YouTube {
            settings,
            shared,
            client,
        } = self
        else {
            unreachable!()
        };
        let secret = if oauth {
            settings.youtube_oauth_token.as_ref().map(crate::config::Secret::expose).ok_or_else(|| {
                Error::provider("Set YOUTUBE_OAUTH_TOKEN with caption edit rights", 503, None)
            })?
        } else {
            settings.youtube_api_key.as_ref().map(crate::config::Secret::expose).ok_or_else(|| {
                Error::provider(
                    "Set YOUTUBE_API_KEY for discovery or select the fixture provider",
                    503,
                    None,
                )
            })?
        };
        let cap = if oauth {
            settings.max_transcript_bytes
        } else {
            2 * 1024 * 1024
        };
        shared.request(
            resource,
            params,
            || {
                let mut req = client.get(format!("{BASE_URL}{resource}")).query(params);
                if oauth {
                    req = req.header("Authorization", format!("Bearer {secret}"));
                } else {
                    req = req.header("X-Goog-Api-Key", secret);
                }
                let resp = req
                    .send()
                    .map_err(|_| Error::provider("YouTube network request failed", 502, None))?;
                let status = resp.status().as_u16();
                let retry_hdr = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .map(ToString::to_string);
                let mut body = Vec::new();
                resp.take((cap as u64) + 1)
                    .read_to_end(&mut body)
                    .map_err(|_| Error::provider("YouTube network request failed", 502, None))?;
                if body.len() > cap {
                    return Err(Error::provider(
                        "YouTube response exceeds byte limit",
                        502,
                        None,
                    ));
                }
                if status != 200 {
                    let is_quota_403 = status == 403
                        && [
                            &b"quotaExceeded"[..],
                            &b"rateLimitExceeded"[..],
                            &b"dailyLimitExceeded"[..],
                            &b"userRateLimitExceeded"[..],
                        ]
                        .iter()
                        .any(|needle| body.windows(needle.len()).any(|w| w == *needle));
                    if status == 429 || (status == 503 && retry_hdr.is_some()) || is_quota_403 {
                        let secs = retry_seconds(retry_hdr.as_deref().unwrap_or(""));
                        if status == 503 {
                            return Err(Error::provider(
                                "YouTube temporarily unavailable",
                                502,
                                Some(secs),
                            ));
                        }
                        return Err(Error::provider(
                            format!(
                                "YouTube rate or quota limit reached. Retry in {secs}s or after quota reset"
                            ),
                            429,
                            Some(secs),
                        ));
                    }
                    if matches!(status, 401 | 403) {
                        return Err(Error::provider(
                            "Access denied. Check credentials, permissions or disabled comments",
                            403,
                            None,
                        ));
                    }
                    if status == 404 {
                        return Err(Error::provider("YouTube resource unavailable", 404, None));
                    }
                    if status == 400 {
                        return Err(Error::provider(
                            "YouTube rejected the request. Check filters and page token",
                            400,
                            None,
                        ));
                    }
                    return Err(Error::provider(
                        format!("YouTube request failed (HTTP {status})"),
                        502,
                        None,
                    ));
                }
                Ok(body)
            },
            oauth,
            fresh,
            reserve,
        )
    }
}
