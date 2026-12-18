use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use rusqlite::backup::Backup;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::coordination;
use crate::error::{Error, Result};
use crate::evidence::validate_limit;
use crate::ingestion::Investigator;
use crate::investigations::RETENTION_SECONDS;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaintenanceRequest {
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default = "default_limit")]
    pub limit: i64,
}

fn default_true() -> bool {
    true
}
fn default_limit() -> i64 {
    100
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn verify_backup(app: &Investigator) -> Result<Value> {
    let tmp_root = std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
    for opt in [&app.settings.import_root, &app.settings.audio_archive_root] {
        if let Some(p) = opt {
            if let Ok(cp) = std::fs::canonicalize(p) {
                if tmp_root.starts_with(&cp) {
                    return Err(Error::validation(
                        "Choose a private TMPDIR outside import and archive roots",
                    ));
                }
            }
        }
    }
    let dir = tmp_root.join(format!("yi-backup-{}", Uuid::new_v4().simple()));
    // The snapshot is a full copy of the evidence database: keep it to this user.
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(&dir)
        .map_err(|_| Error::validation("SQLite backup verification failed"))?;
    let target = dir.join("snapshot.sqlite3");

    let res = (|| -> Result<Value> {
        {
            let live = app.store.connect()?;
            let mut copy = Connection::open(&target)?;
            let backup = Backup::new(&live, &mut copy)?;
            backup.run_to_completion(200, Duration::from_millis(5), None)?;
        }
        let db = Connection::open(&target)?;
        let integrity: Vec<String> = {
            let mut stmt = db.prepare("PRAGMA integrity_check")?;
            stmt.query_map([], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?
        };
        if integrity != ["ok"] {
            return Err(Error::validation("SQLite integrity check failed"));
        }
        let fk_err: Option<i64> = db
            .query_row("PRAGMA foreign_key_check", [], |_| Ok(1))
            .ok();
        if fk_err.is_some() {
            return Err(Error::validation("Foreign key check failed"));
        }
        for (label, query) in [
            (
                "source",
                "SELECT 1 FROM sources s WHERE NOT EXISTS (SELECT 1 FROM passages p WHERE p.source_id=s.id) \
                 AND NOT EXISTS (SELECT 1 FROM frames f WHERE f.source_id=s.id)",
            ),
            (
                "finding",
                "SELECT 1 FROM findings f WHERE NOT EXISTS (SELECT 1 FROM finding_refs r WHERE r.finding=f.id) \
                 AND NOT EXISTS (SELECT 1 FROM finding_frames r WHERE r.finding=f.id)",
            ),
            (
                "citation",
                "SELECT 1 FROM finding_refs r WHERE NOT EXISTS (SELECT 1 FROM passages p WHERE p.source_id=r.source_id AND p.ordinal=r.ordinal)",
            ),
            (
                "frame citation",
                "SELECT 1 FROM finding_frames r WHERE NOT EXISTS (SELECT 1 FROM frames f WHERE f.source_id=r.source_id AND f.ordinal=r.frame)",
            ),
            (
                "frame",
                "SELECT 1 FROM frames f WHERE NOT EXISTS (SELECT 1 FROM media_objects m WHERE m.id=f.media_id)",
            ),
            (
                "job",
                "SELECT 1 FROM media_jobs j WHERE NOT EXISTS (SELECT 1 FROM job_subscribers s WHERE s.work_id=j.id)",
            ),
        ] {
            if db.query_row(query, [], |_| Ok(1)).ok().is_some() {
                return Err(Error::validation(format!("Orphan {label} detected")));
            }
        }
        if db
            .execute(
                "INSERT INTO transcript_fts(transcript_fts,rank) VALUES('integrity-check',1)",
                [],
            )
            .is_err()
            || db
                .execute("INSERT INTO note_fts(note_fts,rank) VALUES('integrity-check',1)", [])
                .is_err()
        {
            return Err(Error::validation("FTS integrity check failed"));
        }
        let schema: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        Ok(json!({
            "schema": schema,
            "sqlite": "ok",
            "foreign_keys": "ok",
            "orphans": "ok",
            "fts": "ok",
        }))
    })();
    let _ = std::fs::remove_dir_all(&dir);
    res
}

fn select_rowids(db: &Connection, table: &str, where_sql: &str, args: &[f64], limit: i64) -> Result<Vec<i64>> {
    let sql = format!("SELECT rowid FROM {table} WHERE {where_sql} ORDER BY rowid LIMIT ?");
    let mut params: Vec<rusqlite::types::Value> = args
        .iter()
        .map(|&v| rusqlite::types::Value::Real(v))
        .collect();
    params.push(rusqlite::types::Value::Integer(limit));
    let mut stmt = db.prepare(&sql)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params.iter()), |r| r.get(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn maintenance(app: &Investigator, req: MaintenanceRequest) -> Result<Value> {
    if !req.dry_run && !req.confirm {
        return Err(Error::validation(
            "Cleanup requires dry_run=false and confirm=true",
        ));
    }
    let limit = validate_limit(req.limit)? as i64;
    let checks = verify_backup(app)?;

    let mut counts: Map<String, Value> = Map::new();
    {
        let db = app.store.connect()?;
        db.execute_batch(if req.dry_run { "BEGIN" } else { "BEGIN IMMEDIATE" })?;
        let res = (|| -> Result<()> {
            let now = now_unix();
            let cutoff = now - RETENTION_SECONDS as f64;

            for table in ["result_sets", "provider_cache", "provider_flights"] {
                let keys = select_rowids(&db, table, "expires<=?", &[now], limit)?;
                counts.insert(table.into(), json!(keys.len()));
                if !keys.is_empty() && !req.dry_run {
                    for k in keys {
                        db.execute(&format!("DELETE FROM {table} WHERE rowid=?"), [k])?;
                    }
                }
            }
            {
                let keys = select_rowids(&db, "monitors", "expires<=? AND until<=?", &[now, now], limit)?;
                counts.insert("monitors".into(), json!(keys.len()));
                if !keys.is_empty() && !req.dry_run {
                    for k in keys {
                        db.execute("DELETE FROM monitors WHERE rowid=?", [k])?;
                    }
                }
            }
            {
                let keys = select_rowids(
                    &db,
                    "investigations",
                    "created<=? AND coalesce(lease_until,0)<=? AND NOT EXISTS (SELECT 1 FROM runs WHERE id=investigations.id AND until>?)",
                    &[cutoff, now, now],
                    limit,
                )?;
                counts.insert("investigations".into(), json!(keys.len()));
                if !keys.is_empty() && !req.dry_run {
                    for k in keys {
                        db.execute("DELETE FROM investigations WHERE rowid=?", [k])?;
                    }
                }
            }
            {
                let mut stmt = db.prepare(
                    "SELECT seq, created < datetime(?, 'unixepoch') FROM changes ORDER BY seq LIMIT ?",
                )?;
                let rows: Vec<(i64, i64)> = stmt
                    .query_map(rusqlite::params![cutoff, limit], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<std::result::Result<_, _>>()?;
                drop(stmt);
                let mut prefix = Vec::new();
                for (seq, stale) in rows {
                    if stale == 0 {
                        break;
                    }
                    prefix.push(seq);
                }
                counts.insert("changes".into(), json!(prefix.len()));
                if let Some(&last_seq) = prefix.last() {
                    if !req.dry_run {
                        db.execute("DELETE FROM changes WHERE seq<=?", [last_seq])?;
                        db.execute("UPDATE feed_state SET floor=max(floor,?)", [last_seq])?;
                    }
                }
            }
            let has_audit: Option<i64> = db
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='audit_log'",
                    [],
                    |r| r.get(0),
                )
                .ok();
            if has_audit.is_some() {
                let keys = select_rowids(
                    &db,
                    "audit_log",
                    "created < datetime(?, 'unixepoch')",
                    &[cutoff],
                    limit,
                )?;
                counts.insert("audit_log".into(), json!(keys.len()));
                if !keys.is_empty() && !req.dry_run {
                    for k in keys {
                        db.execute("DELETE FROM audit_log WHERE rowid=?", [k])?;
                    }
                }
            }

            // Lease recoveries
            for (table, where_sql, args, update_sql) in [
                (
                    "investigations",
                    "lease IS NOT NULL AND lease_until<=? AND created>?",
                    vec![now, cutoff],
                    "lease=NULL,lease_until=NULL",
                ),
                (
                    "runs",
                    "lease IS NOT NULL AND until<=? AND EXISTS (SELECT 1 FROM investigations i WHERE i.id=runs.id AND i.created>?)",
                    vec![now, cutoff],
                    "lease=NULL,until=0",
                ),
                (
                    "monitors",
                    "lease IS NOT NULL AND until<=? AND expires>?",
                    vec![now, now],
                    "lease=NULL,until=0",
                ),
                (
                    "media_jobs",
                    "state='running' AND (lease_until<=? OR deadline<=?)",
                    vec![now, now],
                    "state='failed',lease=NULL,finished=unixepoch('subsec'),error=CASE WHEN deadline<=? THEN 'Runtime limit exceeded' ELSE 'Worker interrupted' END",
                ),
            ] {
                let keys = select_rowids(&db, table, where_sql, &args, limit)?;
                counts.insert(format!("{table}_leases"), json!(keys.len()));
                if req.dry_run || keys.is_empty() {
                    continue;
                }
                if table == "monitors" {
                    for &k in &keys {
                        db.execute(
                            "UPDATE monitor_history SET state='interrupted' \
                             WHERE (monitor,run)=(SELECT id,runs FROM monitors WHERE rowid=?)",
                            [k],
                        )?;
                    }
                }
                for &k in &keys {
                    if table == "media_jobs" {
                        db.execute(
                            &format!("UPDATE {table} SET {update_sql} WHERE rowid=?"),
                            rusqlite::params![now, k],
                        )?;
                    } else {
                        db.execute(&format!("UPDATE {table} SET {update_sql} WHERE rowid=?"), [k])?;
                    }
                }
            }

            let mut stmt = db.prepare(
                "SELECT task_id,deadline,attempts,max_attempts FROM tasks \
                 WHERE state IN ('queued','running') AND (deadline<=? OR lease_until<=?) \
                 ORDER BY rowid LIMIT ?",
            )?;
            let tasks: Vec<(String, f64, i64, i64)> = stmt
                .query_map(rusqlite::params![now, now, limit], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect::<std::result::Result<_, _>>()?;
            drop(stmt);
            counts.insert("task_leases".into(), json!(tasks.len()));
            if !tasks.is_empty() && !req.dry_run {
                for (tid, deadline, attempts, maximum) in tasks {
                    let failed = deadline <= now || attempts >= maximum;
                    coordination::stop_task(&db, &tid, now, if failed { "failed" } else { "queued" })?;
                    coordination::record_event(
                        &db,
                        &tid,
                        now,
                        None,
                        if deadline <= now {
                            "timeout"
                        } else {
                            "lease_expired"
                        },
                    )?;
                }
                coordination::block_descendants(&db, now)?;
            }
            Ok(())
        })();
        match res {
            Ok(()) => {
                if !req.dry_run {
                    db.execute_batch("COMMIT")?;
                }
            }
            Err(e) => {
                let _ = db.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
    }

    let expired = app.sources.expire(req.dry_run, limit)?;
    counts.insert("sources".into(), json!(expired.source_ids.len()));
    Ok(json!({
        "dry_run": req.dry_run,
        "limit": limit,
        "backup": checks,
        "counts": counts,
    }))
}
