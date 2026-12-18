use std::collections::HashSet;
use std::sync::OnceLock;

use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::error::{Error, Result};

const BASELINE: &str = include_str!("schema.sql");
/// Deltas applied in order after the baseline. Schema 16 is the first to add triggers.
const DELTAS: &[(i64, &str)] = &[
    (13, include_str!("schema13.sql")),
    (14, include_str!("schema14.sql")),
    (15, include_str!("schema15.sql")),
    (16, include_str!("schema16.sql")),
    (17, include_str!("schema17.sql")),
    (18, include_str!("schema18.sql")),
];
const SCHEMA_VERSION: i64 = 18;
const TABLES: &[&str] = &[
    "sources",
    "passages",
    "transcript_fts",
    "investigations",
    "discovery_queries",
    "discovery_matches",
    "discovery_tokens",
    "discovery_quota",
    "cache_epoch",
    "media_jobs",
    "result_sets",
    "provider_cache",
    "provider_flights",
    "provider_requests",
    "job_subscribers",
    "tasks",
    "task_dependencies",
    "task_events",
    "runs",
    "findings",
    "finding_refs",
    "reviews",
    "monitors",
    "monitor_history",
    "changes",
    "feed_state",
    "audit_log",
    "counters",
];

type SchemaObjects = Vec<(String, String, String)>;

fn active_objects(db: &Connection) -> Result<SchemaObjects> {
    let mut stmt = db.prepare(
        "SELECT name,tbl_name,sql FROM sqlite_schema \
         WHERE type IN ('trigger','view') ORDER BY name",
    )?;
    let rows = stmt.query_map([], |row| {
        let sql: String = row.get(2)?;
        // The v1.2 trigger bodies were written on single lines. The baseline
        // uses indentation. None of the expected string literals contain spaces.
        let normalized = sql.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
        Ok((row.get(0)?, row.get(1)?, normalized))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The triggers and views a workspace at `version` must have, and no others.
fn expected_objects(version: i64) -> Result<&'static SchemaObjects> {
    // Schemas 12 to 15 share the baseline's triggers. Schema 16 adds its own.
    static EXPECTED: [OnceLock<SchemaObjects>; 2] = [OnceLock::new(), OnceLock::new()];
    let slot = &EXPECTED[usize::from(version >= 16)];
    if slot.get().is_none() {
        let reference = Connection::open_in_memory()?;
        reference.execute_batch(BASELINE)?;
        if version >= 16 {
            for (_, delta) in DELTAS.iter().take_while(|(version, _)| *version <= 16) {
                reference.execute_batch(delta)?;
            }
        }
        let _ = slot.set(active_objects(&reference)?);
    }
    Ok(slot.get().expect("set above"))
}

fn verify_workspace(db: &Connection, version: i64) -> Result<()> {
    let mut query = db.prepare("SELECT name FROM sqlite_schema WHERE type='table'")?;
    let tables = query
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<HashSet<String>>>()?;
    if !TABLES.iter().all(|table| tables.contains(*table)) {
        return Err(Error::runtime("Not a YouTube Investigator database"));
    }

    // Compare definitions as well as names before running any DDL or data updates.
    if expected_objects(version)? != &active_objects(db)? {
        return Err(Error::runtime("Unexpected database triggers or views"));
    }
    Ok(())
}

/// Refuse unknown layouts without changing them. Fresh databases and upgrades
/// from schema 12 to 17 apply the same deltas in a single immediate transaction.
pub fn migrate(db: &Connection) -> Result<()> {
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    match version {
        0 => {
            let occupied: bool =
                tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |row| {
                    row.get(0)
                })?;
            if occupied {
                return Err(Error::runtime(format!(
                    "Expected an empty database or a v1 workspace (schema 12 to {SCHEMA_VERSION}); found unversioned schema 0"
                )));
            }
            tx.execute_batch(BASELINE)?;
        }
        12..=SCHEMA_VERSION => verify_workspace(&tx, version)?,
        v if v > SCHEMA_VERSION => {
            return Err(Error::runtime(format!(
                "database schema {v} is newer than this binary supports ({SCHEMA_VERSION})"
            )));
        }
        v => {
            return Err(Error::runtime(format!(
                "database schema {v} is older than this binary supports (expected schema 12 to {SCHEMA_VERSION})"
            )));
        }
    }
    for (delta_version, delta) in DELTAS {
        if version < *delta_version {
            tx.execute_batch(delta)?;
        }
    }
    if version < SCHEMA_VERSION {
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    // Reject a database whose claimed version does not match these columns.
    tx.prepare("SELECT actor FROM result_sets LIMIT 0")?;
    tx.prepare("SELECT units_spent,unit_budget FROM discovery_quota LIMIT 0")?;
    tx.prepare("SELECT source_id,ordinal,speaker,actor,created FROM speaker_labels LIMIT 0")?;
    tx.prepare(
        "SELECT no_expiry,audio_seconds,done_seconds,resumed_seconds,started,updated,flagged,device \
         FROM media_jobs LIMIT 0",
    )?;
    tx.prepare("SELECT work_key,idx,plan,language,segments,created FROM job_chunks LIMIT 0")?;
    tx.prepare("SELECT source_id,ordinal,flag FROM passage_flags LIMIT 0")?;
    for probe in [
        "SELECT transfer_done,transfer_total,input_hash FROM media_jobs",
        "SELECT key,etag,bytes,sha256 FROM import_hashes",
        "SELECT key,owner,until,retry_at,upload_id,parts FROM media_transfers",
        "SELECT modality,sampling FROM sources",
        "SELECT id,root,key,sha256,bytes,kind,state,created FROM media_objects",
        "SELECT id,root,key,state,created FROM media_deletions",
        "SELECT source_id,ordinal,time,media_id,width,height,reason FROM frames",
        "SELECT source_id,media_id,role FROM source_media",
        "SELECT source_id,ordinal,frame,boxes FROM passage_frames",
        "SELECT id,source_id,frame,actor,created,note FROM frame_notes",
        "SELECT rowid,note FROM note_fts",
        "SELECT finding,source_id,frame FROM finding_frames",
        "SELECT name,kind,bytes,work_key,created,used FROM cache_entries",
        "SELECT work_key,bytes,created FROM cache_reservations",
        "SELECT day,downloads,bytes FROM download_ledger",
        "SELECT name,owner,until FROM worker_locks",
        "SELECT claimed,finished FROM media_jobs",
        "SELECT id,started,seen,until FROM workers",
        "SELECT analysis,waiting,wait_until,image_cap,frames_sampled,images_stored,cap_reached,\
         download_day,downloaded_bytes,cpu_seconds,wall_seconds,stored_bytes FROM media_jobs",
    ] {
        tx.prepare(&format!("{probe} LIMIT 0"))?;
    }
    // The upgraded layout must carry exactly the triggers this version defines.
    if expected_objects(SCHEMA_VERSION)? != &active_objects(&tx)? {
        return Err(Error::runtime("Unexpected database triggers or views"));
    }
    tx.commit()?;
    Ok(())
}
