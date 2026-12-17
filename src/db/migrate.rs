use std::collections::HashSet;
use std::sync::OnceLock;

use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::error::{Error, Result};

const BASELINE: &str = include_str!("schema.sql");
const SCHEMA_VERSION: i64 = 15;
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

fn verify_workspace(db: &Connection) -> Result<()> {
    let mut query = db.prepare("SELECT name FROM sqlite_schema WHERE type='table'")?;
    let tables = query
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<HashSet<String>>>()?;
    if !TABLES.iter().all(|table| tables.contains(*table)) {
        return Err(Error::runtime("Not a YouTube Investigator database"));
    }

    // Every supported version has the same triggers and no views. Compare
    // definitions as well as names before running any DDL or data updates.
    static EXPECTED: OnceLock<SchemaObjects> = OnceLock::new();
    if EXPECTED.get().is_none() {
        let reference = Connection::open_in_memory()?;
        reference.execute_batch(BASELINE)?;
        let _ = EXPECTED.set(active_objects(&reference)?);
    }
    if EXPECTED.get() != Some(&active_objects(db)?) {
        return Err(Error::runtime("Unexpected database triggers or views"));
    }
    Ok(())
}

/// Refuse unknown layouts without changing them. Fresh databases and upgrades
/// from schema 12, 13 or 14 apply the same deltas in a single immediate transaction.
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
        12..=SCHEMA_VERSION => verify_workspace(&tx)?,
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
    if version < 13 {
        tx.execute_batch(include_str!("schema13.sql"))?;
    }
    if version < 14 {
        tx.execute_batch(include_str!("schema14.sql"))?;
    }
    if version < 15 {
        tx.execute_batch(include_str!("schema15.sql"))?;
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
    tx.commit()?;
    Ok(())
}
