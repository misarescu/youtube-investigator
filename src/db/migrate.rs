use std::collections::HashSet;

use rusqlite::Connection;

use crate::error::{Error, Result};

const SOURCE_COLUMNS: &[(&str, &str)] = &[
    ("channel", "TEXT"),
    ("published_at", "TEXT"),
    ("language", "TEXT"),
    ("extraction_method", "TEXT NOT NULL DEFAULT 'import'"),
    ("track_id", "TEXT"),
    ("model", "TEXT"),
];

pub const JOBS_SCHEMA: &[&str] = &[
    "ALTER TABLE media_jobs ADD COLUMN work_key TEXT",
    "CREATE UNIQUE INDEX active_work ON media_jobs(work_key) WHERE state IN ('queued','running')",
    "CREATE TABLE job_subscribers(\
        id TEXT PRIMARY KEY, work_id TEXT NOT NULL REFERENCES media_jobs(id),\
        created REAL NOT NULL, priority INTEGER NOT NULL CHECK(priority BETWEEN 0 AND 10),\
        cancelled INTEGER NOT NULL DEFAULT 0, requested_language TEXT)",
    "INSERT INTO job_subscribers(id,work_id,created,priority,requested_language) \
        SELECT id,id,created,0,language FROM media_jobs",
    "CREATE INDEX subscribers_work ON job_subscribers(work_id,cancelled,priority)",
    "CREATE INDEX subscribers_created ON job_subscribers(created DESC,id)",
];

pub const SHARED_PROVIDER_SCHEMA: &[&str] = &[
    "CREATE TABLE provider_requests(\
        id TEXT PRIMARY KEY, started REAL NOT NULL, rpm INTEGER NOT NULL)",
    "CREATE TABLE provider_cache(\
        digest BLOB PRIMARY KEY, created REAL NOT NULL, expires REAL NOT NULL,\
        body BLOB NOT NULL CHECK(length(body)<=2097152))",
    "CREATE TABLE provider_flights(\
        digest BLOB PRIMARY KEY, owner TEXT UNIQUE NOT NULL, expires REAL NOT NULL)",
    "CREATE TRIGGER invalidate_provider_cache AFTER UPDATE ON cache_epoch BEGIN \
        DELETE FROM provider_cache; \
        DELETE FROM provider_flights; \
    END",
];

pub const RESULTS_SCHEMA: &[&str] = &[
    "CREATE TABLE result_sets(\
        id TEXT PRIMARY KEY, expires REAL NOT NULL, citations TEXT NOT NULL, partial INTEGER NOT NULL)",
    "CREATE INDEX results_expiry ON result_sets(expires)",
];

pub const COORDINATION_SCHEMA: &[&str] = &[
    "CREATE TABLE tasks(\
        task_id TEXT PRIMARY KEY, title TEXT NOT NULL, creator TEXT NOT NULL,\
        created REAL NOT NULL, deadline REAL NOT NULL, priority INTEGER NOT NULL,\
        state TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, max_attempts INTEGER NOT NULL,\
        worker TEXT, lease TEXT, lease_until REAL, checkpoint TEXT, set_id TEXT, finished REAL)",
    "CREATE INDEX task_queue ON tasks(state, creator)",
    "CREATE INDEX task_retention ON tasks(finished)",
    "CREATE TABLE task_dependencies(\
        task_id TEXT REFERENCES tasks(task_id) ON DELETE CASCADE,\
        prerequisite TEXT NOT NULL, PRIMARY KEY(task_id, prerequisite))",
    "CREATE INDEX task_children ON task_dependencies(prerequisite)",
    "CREATE TABLE task_events(\
        id INTEGER PRIMARY KEY, task_id TEXT REFERENCES tasks(task_id) ON DELETE CASCADE,\
        at REAL NOT NULL, actor TEXT, event TEXT NOT NULL)",
    "CREATE INDEX task_history ON task_events(task_id, id)",
];

pub const WORKFLOW_SCHEMA: &[&str] = &[
    "CREATE TABLE runs(\
        id TEXT PRIMARY KEY REFERENCES investigations(id) ON DELETE CASCADE,\
        actor TEXT NOT NULL, plan TEXT NOT NULL, lease TEXT, until REAL NOT NULL DEFAULT 0,\
        progress TEXT NOT NULL DEFAULT '{}', cancelled INTEGER NOT NULL DEFAULT 0)",
    "CREATE INDEX active_runs ON runs(until)",
];

pub const FINDINGS_SCHEMA: &[&str] = &[
    "CREATE TABLE findings(\
        id TEXT PRIMARY KEY, actor TEXT NOT NULL, created TEXT NOT NULL,\
        kind TEXT NOT NULL, subject TEXT, object TEXT, payload TEXT NOT NULL)",
    "CREATE INDEX by_subject ON findings(subject)",
    "CREATE INDEX by_object ON findings(object)",
    "CREATE TABLE finding_refs(\
        finding TEXT REFERENCES findings(id) ON DELETE CASCADE,\
        source_id TEXT NOT NULL REFERENCES sources(id),ordinal INTEGER NOT NULL,\
        PRIMARY KEY(finding,source_id,ordinal))",
    "CREATE INDEX findings_by_source ON finding_refs(source_id,ordinal)",
    "CREATE TRIGGER remove_derived BEFORE DELETE ON sources BEGIN \
        DELETE FROM findings WHERE id IN (SELECT finding FROM finding_refs WHERE source_id=old.id); \
    END",
    "CREATE TABLE reviews(\
        seq INTEGER PRIMARY KEY, finding TEXT NOT NULL REFERENCES findings(id) ON DELETE CASCADE,\
        actor TEXT NOT NULL, created TEXT NOT NULL, axis TEXT NOT NULL, verdict TEXT NOT NULL, reason TEXT NOT NULL)",
    "CREATE INDEX review_history ON reviews(finding,seq)",
];

pub const MONITOR_SCHEMA: &[&str] = &[
    "CREATE TABLE monitors(\
        id TEXT PRIMARY KEY, actor TEXT NOT NULL, provider TEXT NOT NULL, plan TEXT NOT NULL,\
        due REAL NOT NULL, expires REAL NOT NULL, stopped TEXT, runs INTEGER NOT NULL DEFAULT 0,\
        day TEXT, spent INTEGER NOT NULL DEFAULT 0, lease TEXT, until REAL NOT NULL DEFAULT 0,\
        checkpoint TEXT NOT NULL DEFAULT '{}')",
    "CREATE INDEX due_monitors ON monitors(actor,provider,stopped,due)",
    "CREATE INDEX monitor_expiry ON monitors(expires)",
    "CREATE TABLE monitor_history(\
        monitor TEXT REFERENCES monitors(id) ON DELETE CASCADE, run INTEGER NOT NULL,\
        started REAL NOT NULL, state TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '{}',\
        PRIMARY KEY(monitor,run))",
];

pub const EVENTS_SCHEMA: &[&str] = &[
    "CREATE TABLE changes(\
        seq INTEGER PRIMARY KEY AUTOINCREMENT, created TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,\
        kind TEXT NOT NULL, resource TEXT NOT NULL)",
    "CREATE INDEX changes_created ON changes(created)",
    "CREATE TABLE feed_state(floor INTEGER NOT NULL)",
    "INSERT INTO feed_state VALUES(0)",
    "CREATE TRIGGER feed_source_added AFTER INSERT ON sources BEGIN INSERT INTO changes(kind,resource) VALUES('source_added',new.id); END",
    "CREATE TRIGGER feed_source_removed AFTER DELETE ON sources BEGIN INSERT INTO changes(kind,resource) VALUES('source_removed',old.id); END",
    "CREATE TRIGGER feed_source_refreshed AFTER UPDATE OF refreshed_at ON sources BEGIN INSERT INTO changes(kind,resource) VALUES('source_refreshed',new.id); END",
    "CREATE TRIGGER feed_finding_added AFTER INSERT ON findings BEGIN INSERT INTO changes(kind,resource) VALUES('finding_added',new.id); END",
    "CREATE TRIGGER feed_finding_removed AFTER DELETE ON findings BEGIN INSERT INTO changes(kind,resource) VALUES('finding_removed',old.id); END",
    "CREATE TRIGGER feed_review_added AFTER INSERT ON reviews BEGIN INSERT INTO changes(kind,resource) VALUES('review_added',new.finding); END",
    "CREATE TRIGGER feed_task_changed AFTER INSERT ON task_events BEGIN INSERT INTO changes(kind,resource) VALUES('task_changed',new.task_id); END",
    "CREATE TRIGGER feed_monitor_changed AFTER UPDATE OF state ON monitor_history BEGIN INSERT INTO changes(kind,resource) VALUES('monitor_changed',new.monitor); END",
    "CREATE TRIGGER feed_job_changed AFTER UPDATE OF state ON media_jobs BEGIN INSERT INTO changes(kind,resource) VALUES('job_changed',new.id); END",
];

pub const OPERATIONS_SCHEMA: &[&str] = &[
    "CREATE TABLE audit_log(\
        seq INTEGER PRIMARY KEY AUTOINCREMENT, created TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,\
        actor TEXT NOT NULL, operation TEXT NOT NULL, outcome TEXT NOT NULL,\
        elapsed_ms REAL, response_bytes INTEGER, saved_bytes INTEGER)",
    "CREATE INDEX actor_window ON audit_log(actor,created)",
    "CREATE INDEX audit_time ON audit_log(created)",
    "CREATE TABLE counters(name TEXT PRIMARY KEY, value INTEGER NOT NULL)",
    "CREATE TRIGGER shared_job_count AFTER INSERT ON job_subscribers \
       WHEN (SELECT count(*) FROM job_subscribers WHERE work_id=new.work_id AND cancelled=0)>1 \
       BEGIN INSERT INTO counters VALUES('jobs_shared',1) \
       ON CONFLICT(name) DO UPDATE SET value=value+1; END",
];

/// Run transactional schema 0–12 migration identically to v0.13 Python `storage.migrate()`.
pub fn migrate(db: &Connection) -> Result<()> {
    // Fast check if already at schema 12: still verify table integrity inside transaction?
    // Keep exact semantics of storage.migrate(): BEGIN IMMEDIATE + verify expected tables.
    db.execute_batch("BEGIN IMMEDIATE")?;
    let res = migrate_inner(db);
    match res {
        Ok(()) => {
            db.execute_batch("COMMIT")?;
            Ok(())
        }
        Err(err) => {
            let _ = db.execute_batch("ROLLBACK");
            Err(err)
        }
    }
}

fn migrate_inner(db: &Connection) -> Result<()> {
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let mut stmt = db.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
    )?;
    let tables: HashSet<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<_, _>>()?;
    drop(stmt);

    if (1..=12).contains(&version) {
        let mut expected: HashSet<&str> = ["sources", "passages", "transcript_fts"].into();
        if version >= 2 {
            expected.extend([
                "investigations",
                "discovery_queries",
                "discovery_matches",
                "discovery_tokens",
                "discovery_quota",
            ]);
        }
        if version >= 3 {
            expected.extend(["cache_epoch", "media_jobs"]);
        }
        if version >= 6 {
            expected.extend([
                "result_sets",
                "provider_cache",
                "provider_flights",
                "provider_requests",
                "job_subscribers",
            ]);
        }
        if version >= 7 {
            expected.extend(["tasks", "task_dependencies", "task_events", "runs"]);
        }
        if version >= 8 {
            expected.extend(["findings", "finding_refs", "reviews"]);
        }
        if version >= 9 {
            expected.extend(["monitors", "monitor_history", "changes", "feed_state"]);
        }
        if version >= 10 {
            expected.extend(["audit_log", "counters"]);
        }
        if !expected.iter().all(|t| tables.contains(*t)) {
            return Err(Error::runtime("Not a YouTube Investigator database"));
        }
    } else if version == 0 {
        create_index(db, &tables)?;
    } else {
        return Err(Error::runtime("Unsupported evidence database schema"));
    }

    if version < 2 {
        create_investigations(db)?;
    }
    if version < 3 {
        create_lifecycle(db)?;
    }
    if version < 4 {
        db.execute("ALTER TABLE sources ADD COLUMN acquisition TEXT", [])?;
        db.execute(
            "ALTER TABLE media_jobs ADD COLUMN input_kind TEXT NOT NULL DEFAULT 'local'",
            [],
        )?;
        db.execute_batch("PRAGMA user_version=4")?;
    }
    if version < 5 {
        db.execute(
            "ALTER TABLE sources ADD COLUMN chapters TEXT NOT NULL DEFAULT '[]'",
            [],
        )?;
        db.execute_batch("PRAGMA user_version=5")?;
    }
    if version < 6 {
        for sql in JOBS_SCHEMA
            .iter()
            .chain(SHARED_PROVIDER_SCHEMA)
            .chain(RESULTS_SCHEMA)
        {
            db.execute(sql, [])?;
        }
        db.execute_batch("PRAGMA user_version=6")?;
    }
    if version < 7 {
        for sql in COORDINATION_SCHEMA.iter().chain(WORKFLOW_SCHEMA) {
            db.execute(sql, [])?;
        }
        db.execute_batch("PRAGMA user_version=7")?;
    }
    if version < 8 {
        for sql in FINDINGS_SCHEMA {
            db.execute(sql, [])?;
        }
        db.execute_batch("PRAGMA user_version=8")?;
    }
    if version < 9 {
        for sql in MONITOR_SCHEMA.iter().chain(EVENTS_SCHEMA) {
            db.execute(sql, [])?;
        }
        db.execute_batch("PRAGMA user_version=9")?;
    }
    if version < 10 {
        for sql in OPERATIONS_SCHEMA {
            db.execute(sql, [])?;
        }
        db.execute_batch("PRAGMA user_version=10")?;
    }
    if version < 11 {
        db.execute("ALTER TABLE sources ADD COLUMN title TEXT", [])?;
        db.execute(
            "ALTER TABLE sources ADD COLUMN enriched INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
        db.execute(
            "UPDATE sources SET enriched=1 WHERE expires_at IS NOT NULL AND extraction_method<>'youtube_captions'",
            [],
        )?;
        db.execute_batch("PRAGMA user_version=11")?;
    }
    if version < 12 {
        db.execute("ALTER TABLE sources ADD COLUMN languages TEXT", [])?;
        db.execute_batch("PRAGMA user_version=12")?;
    }
    Ok(())
}

fn create_index(db: &Connection, tables: &HashSet<String>) -> Result<()> {
    if !tables.is_empty() {
        let mut s1 = db.prepare("PRAGMA table_info(sources)")?;
        let columns: Vec<String> = s1
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<std::result::Result<_, _>>()?;
        let mut s2 = db.prepare("PRAGMA table_info(segments)")?;
        let segments: Vec<String> = s2
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<std::result::Result<_, _>>()?;
        if columns != ["id", "video", "origin", "added"]
            || segments != ["source_id", "video", "start", "end", "text"]
            || !tables.contains("segments_data")
        {
            return Err(Error::runtime(
                "Unrecognized database. Use an empty file or a v0.1 index",
            ));
        }
    }
    db.execute(
        "CREATE TABLE IF NOT EXISTS sources (id TEXT PRIMARY KEY, video TEXT, origin TEXT, added TEXT)",
        [],
    )?;
    for (name, kind) in SOURCE_COLUMNS {
        db.execute(&format!("ALTER TABLE sources ADD COLUMN {name} {kind}"), [])?;
    }
    db.execute(
        "CREATE TABLE passages (\
            id INTEGER PRIMARY KEY, source_id TEXT NOT NULL REFERENCES sources(id),\
            ordinal INTEGER NOT NULL, start REAL NOT NULL, end REAL NOT NULL, text TEXT NOT NULL,\
            speaker TEXT, confidence REAL, language TEXT, UNIQUE(source_id,ordinal))",
        [],
    )?;
    db.execute("CREATE INDEX passages_time ON passages(source_id,start)", [])?;
    db.execute("CREATE INDEX sources_video ON sources(video)", [])?;
    db.execute(
        "CREATE VIRTUAL TABLE transcript_fts USING fts5(text,content='passages',content_rowid='id', tokenize='unicode61')",
        [],
    )?;
    db.execute(
        "CREATE TRIGGER index_passage AFTER INSERT ON passages BEGIN \
            INSERT INTO transcript_fts(rowid,text) VALUES (new.id,new.text); END",
        [],
    )?;
    if !tables.is_empty() {
        db.execute(
            "INSERT INTO passages(source_id,ordinal,start,end,text) \
             SELECT source_id,row_number() OVER (PARTITION BY source_id ORDER BY start,end,rowid),\
             start,end,text FROM segments",
            [],
        )?;
        db.execute("DROP TABLE segments", [])?;
    }
    db.execute_batch("PRAGMA user_version=1")?;
    Ok(())
}

fn create_investigations(db: &Connection) -> Result<()> {
    db.execute(
        "CREATE TABLE investigations (\
            id TEXT PRIMARY KEY, provider TEXT NOT NULL, created INTEGER NOT NULL,\
            budget INTEGER NOT NULL, day TEXT NOT NULL, spent INTEGER NOT NULL DEFAULT 0,\
            state TEXT NOT NULL DEFAULT 'ready', lease TEXT, lease_until INTEGER)",
        [],
    )?;
    db.execute("CREATE INDEX investigations_created ON investigations(created)", [])?;
    db.execute(
        "CREATE TABLE discovery_queries (\
            investigation TEXT NOT NULL REFERENCES investigations(id) ON DELETE CASCADE,\
            position INTEGER NOT NULL, filters TEXT NOT NULL, token TEXT,\
            pages INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(investigation,position))",
        [],
    )?;
    db.execute(
        "CREATE TABLE discovery_tokens (\
            investigation TEXT NOT NULL, position INTEGER NOT NULL, digest BLOB NOT NULL,\
            PRIMARY KEY(investigation,position,digest),\
            FOREIGN KEY(investigation,position) REFERENCES discovery_queries ON DELETE CASCADE)",
        [],
    )?;
    db.execute(
        "CREATE TABLE discovery_matches (\
            investigation TEXT NOT NULL, video TEXT NOT NULL, position INTEGER NOT NULL,\
            PRIMARY KEY(investigation,video,position),\
            FOREIGN KEY(investigation,position) REFERENCES discovery_queries ON DELETE CASCADE)",
        [],
    )?;
    db.execute(
        "CREATE TABLE discovery_quota (\
            provider TEXT PRIMARY KEY, day TEXT NOT NULL, budget INTEGER NOT NULL,\
            spent INTEGER NOT NULL DEFAULT 0, retry_at INTEGER NOT NULL DEFAULT 0)",
        [],
    )?;
    db.execute_batch("PRAGMA user_version=2")?;
    Ok(())
}

fn create_lifecycle(db: &Connection) -> Result<()> {
    for name in ["model_revision", "refreshed_at", "refresh_after", "expires_at"] {
        db.execute(&format!("ALTER TABLE sources ADD COLUMN {name} TEXT"), [])?;
    }
    db.execute(
        "UPDATE sources SET refreshed_at=added,\
         refresh_after=coalesce(strftime('%Y-%m-%dT%H:%M:%f000+00:00',added,'+25 days'),''),\
         expires_at=coalesce(strftime('%Y-%m-%dT%H:%M:%f000+00:00',added,'+30 days'),'')\
         WHERE extraction_method='youtube_captions' OR (channel IS NOT NULL AND extraction_method<>'fixture')",
        [],
    )?;
    db.execute("CREATE INDEX sources_expiry ON sources(expires_at)", [])?;
    db.execute("CREATE TABLE cache_epoch(generation INTEGER NOT NULL)", [])?;
    db.execute("INSERT INTO cache_epoch VALUES(0)", [])?;
    db.execute(
        "CREATE TRIGGER unindex_passage AFTER DELETE ON passages BEGIN \
            INSERT INTO transcript_fts(transcript_fts,rowid,text) VALUES ('delete',old.id,old.text); END",
        [],
    )?;
    db.execute(
        "CREATE TABLE media_jobs(\
            id TEXT PRIMARY KEY, video TEXT NOT NULL, file TEXT, identity TEXT, origin TEXT,\
            language TEXT, model_revision TEXT, state TEXT NOT NULL, error TEXT,\
            created REAL NOT NULL, lease TEXT, lease_until REAL, deadline REAL,\
            source_id TEXT REFERENCES sources(id) ON DELETE SET NULL)",
        [],
    )?;
    db.execute("CREATE INDEX job_queue ON media_jobs(state,created)", [])?;
    db.execute_batch("PRAGMA user_version=3")?;
    Ok(())
}
