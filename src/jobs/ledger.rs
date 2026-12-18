//! Daily caps on URL downloads and the cap on stored media.
//!
//! Nothing here costs money per call. What can run out is download volume
//! through the operator's connection and disk under `MEDIA_ROOT`. The counters
//! live in the workspace database and every function runs inside the caller's
//! immediate transaction, so two processes can never both take the last
//! download of a day. A day is a Pacific day, as for the provider ledger.
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::config::Settings;
use crate::error::{Error, Result};
use crate::media::stored_bytes;
use crate::providers::pacific_day_and_midnight;

pub const DAILY_DOWNLOADS_REACHED: &str = "Daily URL download limit reached (URL_MEDIA_DAILY_DOWNLOADS). \
     Nothing was queued or fetched. Retry after midnight Pacific time. Only the operator can raise \
     the limit, and it is never a reason to obtain the media another way";
pub const DAILY_BYTES_REACHED: &str = "Daily URL download volume reached (URL_MEDIA_DAILY_BYTES). \
     Nothing more is fetched today. Retry after midnight Pacific time. Only the operator can raise \
     the limit, and it is never a reason to obtain the media another way";
pub const DOWNLOADS_OFF: &str = "URL downloads are turned off by a daily limit of 0 \
     (URL_MEDIA_DAILY_DOWNLOADS or URL_MEDIA_DAILY_BYTES). Only the operator can change it";
pub const MEDIA_ROOT_FULL: &str = "Stored media has reached MEDIA_ROOT_MAX_BYTES, so new visual jobs are \
     refused. Nothing stored is deleted to make room. Only the operator can raise the limit or \
     delete sources that are no longer needed";

/// Ledger rows older than this many days are dropped when a day is opened.
const KEEP_DAYS: i64 = 90;

/// What is left of today's URL download allowance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadsLeft {
    /// Downloads that may still be queued today.
    pub downloads_left: u64,
    /// Bytes that may still be transferred today.
    pub bytes_left: u64,
    /// The Pacific day the counters belong to.
    pub day: String,
    /// Seconds since the epoch at which the counters reset.
    pub resets_at: i64,
}

/// Today's counters, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Today {
    pub day: String,
    pub downloads: u64,
    pub bytes: u64,
    pub resets_at: i64,
}

/// Read today's counters without changing anything.
pub fn today(db: &Connection, now_secs: i64) -> Result<Today> {
    let (day, resets_at) = pacific_day_and_midnight(now_secs);
    let row: Option<(i64, i64)> = db
        .query_row("SELECT downloads,bytes FROM download_ledger WHERE day=?", [&day], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    let (downloads, bytes) = row.unwrap_or((0, 0));
    Ok(Today { day, downloads: downloads.max(0) as u64, bytes: bytes.max(0) as u64, resets_at })
}

/// What a caller may still use today under the operator's caps.
pub fn left(db: &Connection, settings: &Settings, now_secs: i64) -> Result<DownloadsLeft> {
    let now = today(db, now_secs)?;
    Ok(DownloadsLeft {
        downloads_left: settings.url_media_daily_downloads.saturating_sub(now.downloads),
        bytes_left: settings.url_media_daily_bytes.saturating_sub(now.bytes),
        day: now.day,
        resets_at: now.resets_at,
    })
}

fn open_day(db: &Connection, day: &str) -> Result<()> {
    db.execute("INSERT OR IGNORE INTO download_ledger(day) VALUES(?)", [day])?;
    // Days are ISO dates, so text order is date order.
    db.execute(
        "DELETE FROM download_ledger WHERE day<date(?,?) AND day NOT IN
            (SELECT download_day FROM media_jobs WHERE download_day IS NOT NULL)",
        params![day, format!("-{KEEP_DAYS} days")],
    )?;
    Ok(())
}

/// Take one of today's downloads, or refuse with a fixed message. A refused
/// call changes nothing. Returns the day the download is counted on.
pub fn reserve(db: &Connection, settings: &Settings, now_secs: i64) -> Result<String> {
    if settings.url_media_daily_downloads == 0 || settings.url_media_daily_bytes == 0 {
        return Err(Error::validation(DOWNLOADS_OFF));
    }
    let now = today(db, now_secs)?;
    if now.downloads >= settings.url_media_daily_downloads {
        return Err(Error::validation(DAILY_DOWNLOADS_REACHED));
    }
    if now.bytes >= settings.url_media_daily_bytes {
        return Err(Error::validation(DAILY_BYTES_REACHED));
    }
    open_day(db, &now.day)?;
    db.execute("UPDATE download_ledger SET downloads=downloads+1 WHERE day=?", [&now.day])?;
    Ok(now.day)
}

/// Give back a download that was counted on `day` and never started.
pub fn release(db: &Connection, day: &str) -> Result<()> {
    db.execute("UPDATE download_ledger SET downloads=max(downloads-1,0) WHERE day=?", [day])?;
    Ok(())
}

/// Give back the downloads of jobs that ended before their download began:
/// cancelled, failed first, or finished from a download an earlier attempt left.
pub fn release_ended(db: &Connection) -> Result<()> {
    const ENDED: &str = "download_day IS NOT NULL AND state NOT IN ('queued','running')";
    let pending: bool = db.prepare(&format!("SELECT 1 FROM media_jobs WHERE {ENDED}"))?.exists([])?;
    if !pending {
        return Ok(());
    }
    db.execute(
        &format!(
            "UPDATE download_ledger SET downloads=max(downloads-
                (SELECT count(*) FROM media_jobs WHERE download_day=download_ledger.day AND {ENDED}),0)
             WHERE day IN (SELECT download_day FROM media_jobs WHERE {ENDED})"
        ),
        [],
    )?;
    db.execute(&format!("UPDATE media_jobs SET download_day=NULL WHERE {ENDED}"), [])?;
    Ok(())
}

/// Called by the worker just before the downloader starts. The job's download
/// counts from here on, whatever happens to it. Returns the day it is counted
/// on and how many bytes may still be transferred today.
pub fn begin(db: &Connection, settings: &Settings, lease: &str, now_secs: i64) -> Result<(String, u64)> {
    if settings.url_media_daily_downloads == 0 || settings.url_media_daily_bytes == 0 {
        return Err(Error::archive(DOWNLOADS_OFF));
    }
    let now = today(db, now_secs)?;
    let budget = settings.url_media_daily_bytes.saturating_sub(now.bytes);
    if budget == 0 {
        return Err(Error::archive(DAILY_BYTES_REACHED));
    }
    let reserved: Option<String> = db
        .query_row(
            "SELECT download_day FROM media_jobs WHERE lease=? AND state='running'",
            [lease],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| Error::runtime("Job is no longer active"))?;
    let day = match reserved {
        Some(day) => day,
        // Queued before the caps existed, or its count was given back.
        None => reserve(db, settings, now_secs).map_err(|error| Error::archive(error.to_string()))?,
    };
    db.execute(
        "UPDATE media_jobs SET download_day=NULL,downloaded_bytes=0 WHERE lease=? AND state='running'",
        [lease],
    )?;
    Ok((day, budget))
}

/// Record bytes that arrived, on the day they arrived, and on the job.
pub fn arrived(db: &Connection, lease: &str, bytes: u64, now_secs: i64) -> Result<()> {
    if bytes == 0 {
        return Ok(());
    }
    let (day, _) = pacific_day_and_midnight(now_secs);
    open_day(db, &day)?;
    db.execute(
        "UPDATE download_ledger SET bytes=bytes+? WHERE day=?",
        params![bytes as i64, day],
    )?;
    db.execute(
        "UPDATE media_jobs SET downloaded_bytes=coalesce(downloaded_bytes,0)+? WHERE lease=?",
        params![bytes as i64, lease],
    )?;
    Ok(())
}

/// Refuse a new visual job once stored media has reached its cap. Usage comes
/// from the reference rows, never from walking the directory.
pub fn check_media_root(db: &Connection, settings: &Settings, adding: u64) -> Result<()> {
    if media_root_full(db, settings, adding)? {
        return Err(Error::validation(MEDIA_ROOT_FULL));
    }
    Ok(())
}

/// Whether `adding` more bytes would pass the cap. With nothing to add, the
/// question is whether the cap is already reached.
pub fn media_root_full(db: &Connection, settings: &Settings, adding: u64) -> Result<bool> {
    let used = stored_bytes(db)?;
    let cap = settings.media_root_max_bytes;
    Ok(if adding == 0 { used >= cap } else { used.saturating_add(adding) > cap })
}

/// What a visual job on `video` is likely to take, from what the workspace
/// already knows. Nothing is asked of the platform.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Estimate {
    /// Frames the sampler will read text from, or null when the video's length is unknown.
    pub frames: Option<i64>,
    /// Seconds the job will take at this machine's measured speed, or null
    /// when the length or the speed is unknown.
    pub seconds: Option<f64>,
}

/// The estimate for a visual job, from the length recorded with an earlier
/// source of the same video and the speed of earlier visual jobs here.
pub fn estimate(db: &Connection, settings: &Settings, video: &str, added: &str) -> Result<Estimate> {
    let duration_ms: Option<i64> = db.query_row(
        "SELECT max(json_extract(acquisition,'$.video_duration_ms')) FROM sources
         WHERE video=?1 AND json_valid(acquisition) AND (expires_at IS NULL OR expires_at>?2)",
        params![video, added],
        |row| row.get(0),
    )?;
    let Some(duration) = duration_ms.filter(|ms| *ms > 0).map(|ms| ms as f64 / 1000.0) else {
        return Ok(Estimate { frames: None, seconds: None });
    };
    let interval = settings.ocr_interval_ms as f64 / 1000.0;
    let frames = (duration / interval).ceil().max(1.0) as i64;
    // Wall time for each second of video, over the most recent finished visual jobs.
    let (wall, length): (Option<f64>, Option<f64>) = db.query_row(
        "SELECT sum(wall_seconds),sum(audio_seconds) FROM
            (SELECT wall_seconds,audio_seconds FROM media_jobs
             WHERE analysis='visual' AND state='completed' AND wall_seconds>0 AND audio_seconds>0
             ORDER BY updated DESC LIMIT 20)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let seconds = match (wall, length) {
        (Some(wall), Some(length)) if length > 0.0 => Some((duration * wall / length).ceil()),
        _ => None,
    };
    Ok(Estimate { frames: Some(frames), seconds })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Store;

    fn store(downloads: u64, bytes: u64) -> (tempfile::TempDir, Store) {
        let dir = tempfile::TempDir::new().unwrap();
        let settings = Settings {
            evidence_db: dir.path().join("ledger.db"),
            url_media_daily_downloads: downloads,
            url_media_daily_bytes: bytes,
            ..Settings::default()
        };
        let store = Store::open(None, settings).unwrap();
        (dir, store)
    }

    #[test]
    fn a_day_holds_its_cap_and_a_refusal_changes_nothing() {
        let (_dir, store) = store(2, 1000);
        let db = store.connect().unwrap();
        let s = &store.settings;
        let now = 1_750_000_000;
        assert_eq!(left(&db, s, now).unwrap().downloads_left, 2);
        let day = reserve(&db, s, now).unwrap();
        assert_eq!(reserve(&db, s, now).unwrap(), day);
        assert_eq!(reserve(&db, s, now).unwrap_err().to_string(), DAILY_DOWNLOADS_REACHED);
        assert_eq!(today(&db, now).unwrap().downloads, 2);
        // A released download can be taken again, and a count never goes below zero.
        release(&db, &day).unwrap();
        assert_eq!(left(&db, s, now).unwrap().downloads_left, 1);
        reserve(&db, s, now).unwrap();
        for _ in 0..5 {
            release(&db, &day).unwrap();
        }
        assert_eq!(today(&db, now).unwrap().downloads, 0);
        // Volume that is used up refuses the next download as well.
        db.execute("UPDATE download_ledger SET bytes=1000 WHERE day=?", [&day]).unwrap();
        assert_eq!(reserve(&db, s, now).unwrap_err().to_string(), DAILY_BYTES_REACHED);
        assert_eq!(left(&db, s, now).unwrap().bytes_left, 0);
        assert_eq!(today(&db, now).unwrap().downloads, 0);
    }

    #[test]
    fn zero_turns_downloads_off_without_touching_a_switch() {
        for (downloads, bytes) in [(0, 1000), (5, 0)] {
            let (_dir, store) = store(downloads, bytes);
            let db = store.connect().unwrap();
            let refused = reserve(&db, &store.settings, 1_750_000_000).unwrap_err().to_string();
            assert_eq!(refused, DOWNLOADS_OFF);
            let rows: i64 = db.query_row("SELECT count(*) FROM download_ledger", [], |r| r.get(0)).unwrap();
            assert_eq!(rows, 0);
        }
    }

    #[test]
    fn the_counters_reset_at_pacific_midnight_across_both_clock_changes() {
        // 2026-03-08 is 23 hours long in Pacific time and 2026-11-01 is 25.
        for (day, start, end) in [
            ("2026-03-08", 1_772_956_800, 1_773_039_600),
            ("2026-11-01", 1_793_516_400, 1_793_606_400),
            ("2026-07-01", 1_782_889_200, 1_782_975_600),
        ] {
            assert_eq!(pacific_day_and_midnight(start), (day.to_owned(), end), "{day}");
            let (_dir, store) = store(1, 1000);
            let db = store.connect().unwrap();
            let s = &store.settings;
            // The last second of the day before has a ledger of its own.
            assert_ne!(reserve(&db, s, start - 1).unwrap(), day);
            assert_eq!(reserve(&db, s, start).unwrap(), day);
            assert_eq!(left(&db, s, start).unwrap().resets_at, end);
            // Full until the last second of the day, however long the day is.
            for at in [start + 1, start + 43_200, end - 1] {
                assert_eq!(reserve(&db, s, at).unwrap_err().to_string(), DAILY_DOWNLOADS_REACHED, "{day} {at}");
                assert_eq!(left(&db, s, at).unwrap().downloads_left, 0);
            }
            arrived(&db, "none", 400, end - 1).unwrap();
            assert_eq!(left(&db, s, end - 1).unwrap().bytes_left, 600);
            // Midnight opens a new day with nothing used.
            let next = left(&db, s, end).unwrap();
            assert_eq!((next.downloads_left, next.bytes_left), (1, 1000));
            assert_ne!(reserve(&db, s, end).unwrap(), day);
        }
    }
}
