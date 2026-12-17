use std::collections::HashSet;

use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::error::{Error, Result};

const SCHEMA_VERSION: i64 = 12;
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

/// Only an empty workspace may be initialized. Refuse unknown layouts without
/// altering any objects, including unversioned indexes from earlier releases.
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
                return Err(Error::runtime(
                    "Expected an empty database or a v1 workspace",
                ));
            }
            tx.execute_batch(include_str!("schema.sql"))?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        SCHEMA_VERSION => {
            let mut query = tx.prepare("SELECT name FROM sqlite_schema WHERE type='table'")?;
            let tables = query
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<HashSet<String>>>()?;
            if !TABLES.iter().all(|table| tables.contains(*table)) {
                return Err(Error::runtime("Not a YouTube Investigator database"));
            }
        }
        _ => {
            return Err(Error::runtime(
                "Unsupported evidence database schema. Expected schema 12",
            ));
        }
    }
    tx.commit()?;
    Ok(())
}
