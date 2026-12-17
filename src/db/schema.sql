-- Schema 12 baseline for v1 workspaces. Executed inside a single transaction.

CREATE TABLE sources (
    id TEXT PRIMARY KEY,
    video TEXT,
    origin TEXT,
    added TEXT,
    channel TEXT,
    published_at TEXT,
    language TEXT,
    extraction_method TEXT NOT NULL DEFAULT 'import',
    track_id TEXT,
    model TEXT,
    model_revision TEXT,
    refreshed_at TEXT,
    refresh_after TEXT,
    expires_at TEXT,
    acquisition TEXT,
    chapters TEXT NOT NULL DEFAULT '[]',
    title TEXT,
    enriched INTEGER NOT NULL DEFAULT 0,
    languages TEXT
);

CREATE TABLE passages (
    id INTEGER PRIMARY KEY,
    source_id TEXT NOT NULL REFERENCES sources(id),
    ordinal INTEGER NOT NULL,
    start REAL NOT NULL,
    end REAL NOT NULL,
    text TEXT NOT NULL,
    speaker TEXT,
    confidence REAL,
    language TEXT,
    UNIQUE(source_id,ordinal)
);
CREATE INDEX passages_time ON passages(source_id,start);
CREATE INDEX sources_video ON sources(video);
CREATE VIRTUAL TABLE transcript_fts USING fts5(text,content='passages',content_rowid='id', tokenize='unicode61');
CREATE TRIGGER index_passage AFTER INSERT ON passages BEGIN
    INSERT INTO transcript_fts(rowid,text) VALUES (new.id,new.text);
END;

CREATE TABLE investigations (
    id TEXT PRIMARY KEY,
    provider TEXT NOT NULL,
    created INTEGER NOT NULL,
    budget INTEGER NOT NULL,
    day TEXT NOT NULL,
    spent INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL DEFAULT 'ready',
    lease TEXT,
    lease_until INTEGER
);
CREATE INDEX investigations_created ON investigations(created);

CREATE TABLE discovery_queries (
    investigation TEXT NOT NULL REFERENCES investigations(id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    filters TEXT NOT NULL,
    token TEXT,
    pages INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(investigation,position)
);

CREATE TABLE discovery_tokens (
    investigation TEXT NOT NULL,
    position INTEGER NOT NULL,
    digest BLOB NOT NULL,
    PRIMARY KEY(investigation,position,digest),
    FOREIGN KEY(investigation,position) REFERENCES discovery_queries ON DELETE CASCADE
);

CREATE TABLE discovery_matches (
    investigation TEXT NOT NULL,
    video TEXT NOT NULL,
    position INTEGER NOT NULL,
    PRIMARY KEY(investigation,video,position),
    FOREIGN KEY(investigation,position) REFERENCES discovery_queries ON DELETE CASCADE
);

CREATE TABLE discovery_quota (
    provider TEXT PRIMARY KEY,
    day TEXT NOT NULL,
    budget INTEGER NOT NULL,
    spent INTEGER NOT NULL DEFAULT 0,
    retry_at INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX sources_expiry ON sources(expires_at);

CREATE TABLE cache_epoch (
    generation INTEGER NOT NULL
);
INSERT INTO cache_epoch VALUES(0);
CREATE TRIGGER unindex_passage AFTER DELETE ON passages BEGIN
    INSERT INTO transcript_fts(transcript_fts,rowid,text) VALUES ('delete',old.id,old.text);
END;

CREATE TABLE media_jobs (
    id TEXT PRIMARY KEY,
    video TEXT NOT NULL,
    file TEXT,
    identity TEXT,
    origin TEXT,
    language TEXT,
    model_revision TEXT,
    state TEXT NOT NULL,
    error TEXT,
    created REAL NOT NULL,
    lease TEXT,
    lease_until REAL,
    deadline REAL,
    source_id TEXT REFERENCES sources(id) ON DELETE SET NULL,
    input_kind TEXT NOT NULL DEFAULT 'local',
    work_key TEXT
);
CREATE INDEX job_queue ON media_jobs(state,created);
CREATE UNIQUE INDEX active_work ON media_jobs(work_key) WHERE state IN ('queued','running');

CREATE TABLE job_subscribers (
    id TEXT PRIMARY KEY,
    work_id TEXT NOT NULL REFERENCES media_jobs(id),
    created REAL NOT NULL,
    priority INTEGER NOT NULL CHECK(priority BETWEEN 0 AND 10),
    cancelled INTEGER NOT NULL DEFAULT 0,
    requested_language TEXT
);
CREATE INDEX subscribers_work ON job_subscribers(work_id,cancelled,priority);
CREATE INDEX subscribers_created ON job_subscribers(created DESC,id);

CREATE TABLE provider_requests (
    id TEXT PRIMARY KEY,
    started REAL NOT NULL,
    rpm INTEGER NOT NULL
);

CREATE TABLE provider_cache (
    digest BLOB PRIMARY KEY,
    created REAL NOT NULL,
    expires REAL NOT NULL,
    body BLOB NOT NULL CHECK(length(body)<=2097152)
);

CREATE TABLE provider_flights (
    digest BLOB PRIMARY KEY,
    owner TEXT UNIQUE NOT NULL,
    expires REAL NOT NULL
);
CREATE TRIGGER invalidate_provider_cache AFTER UPDATE ON cache_epoch BEGIN
    DELETE FROM provider_cache;
    DELETE FROM provider_flights;
END;

CREATE TABLE result_sets (
    id TEXT PRIMARY KEY,
    expires REAL NOT NULL,
    citations TEXT NOT NULL,
    partial INTEGER NOT NULL
);
CREATE INDEX results_expiry ON result_sets(expires);

CREATE TABLE tasks (
    task_id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    creator TEXT NOT NULL,
    created REAL NOT NULL,
    deadline REAL NOT NULL,
    priority INTEGER NOT NULL,
    state TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    max_attempts INTEGER NOT NULL,
    worker TEXT,
    lease TEXT,
    lease_until REAL,
    checkpoint TEXT,
    set_id TEXT,
    finished REAL
);
CREATE INDEX task_queue ON tasks(state, creator);
CREATE INDEX task_retention ON tasks(finished);

CREATE TABLE task_dependencies (
    task_id TEXT REFERENCES tasks(task_id) ON DELETE CASCADE,
    prerequisite TEXT NOT NULL,
    PRIMARY KEY(task_id, prerequisite)
);
CREATE INDEX task_children ON task_dependencies(prerequisite);

CREATE TABLE task_events (
    id INTEGER PRIMARY KEY,
    task_id TEXT REFERENCES tasks(task_id) ON DELETE CASCADE,
    at REAL NOT NULL,
    actor TEXT,
    event TEXT NOT NULL
);
CREATE INDEX task_history ON task_events(task_id, id);

CREATE TABLE runs (
    id TEXT PRIMARY KEY REFERENCES investigations(id) ON DELETE CASCADE,
    actor TEXT NOT NULL,
    plan TEXT NOT NULL,
    lease TEXT,
    until REAL NOT NULL DEFAULT 0,
    progress TEXT NOT NULL DEFAULT '{}',
    cancelled INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX active_runs ON runs(until);

CREATE TABLE findings (
    id TEXT PRIMARY KEY,
    actor TEXT NOT NULL,
    created TEXT NOT NULL,
    kind TEXT NOT NULL,
    subject TEXT,
    object TEXT,
    payload TEXT NOT NULL
);
CREATE INDEX by_subject ON findings(subject);
CREATE INDEX by_object ON findings(object);

CREATE TABLE finding_refs (
    finding TEXT REFERENCES findings(id) ON DELETE CASCADE,
    source_id TEXT NOT NULL REFERENCES sources(id),
    ordinal INTEGER NOT NULL,
    PRIMARY KEY(finding,source_id,ordinal)
);
CREATE INDEX findings_by_source ON finding_refs(source_id,ordinal);
CREATE TRIGGER remove_derived BEFORE DELETE ON sources BEGIN
    DELETE FROM findings WHERE id IN (SELECT finding FROM finding_refs WHERE source_id=old.id);
END;

CREATE TABLE reviews (
    seq INTEGER PRIMARY KEY,
    finding TEXT NOT NULL REFERENCES findings(id) ON DELETE CASCADE,
    actor TEXT NOT NULL,
    created TEXT NOT NULL,
    axis TEXT NOT NULL,
    verdict TEXT NOT NULL,
    reason TEXT NOT NULL
);
CREATE INDEX review_history ON reviews(finding,seq);

CREATE TABLE monitors (
    id TEXT PRIMARY KEY,
    actor TEXT NOT NULL,
    provider TEXT NOT NULL,
    plan TEXT NOT NULL,
    due REAL NOT NULL,
    expires REAL NOT NULL,
    stopped TEXT,
    runs INTEGER NOT NULL DEFAULT 0,
    day TEXT,
    spent INTEGER NOT NULL DEFAULT 0,
    lease TEXT,
    until REAL NOT NULL DEFAULT 0,
    checkpoint TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX due_monitors ON monitors(actor,provider,stopped,due);
CREATE INDEX monitor_expiry ON monitors(expires);

CREATE TABLE monitor_history (
    monitor TEXT REFERENCES monitors(id) ON DELETE CASCADE,
    run INTEGER NOT NULL,
    started REAL NOT NULL,
    state TEXT NOT NULL,
    detail TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY(monitor,run)
);

CREATE TABLE changes (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    created TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    kind TEXT NOT NULL,
    resource TEXT NOT NULL
);
CREATE INDEX changes_created ON changes(created);

CREATE TABLE feed_state (
    floor INTEGER NOT NULL
);
INSERT INTO feed_state VALUES(0);
CREATE TRIGGER feed_source_added AFTER INSERT ON sources BEGIN
    INSERT INTO changes(kind,resource) VALUES('source_added',new.id);
END;
CREATE TRIGGER feed_source_removed AFTER DELETE ON sources BEGIN
    INSERT INTO changes(kind,resource) VALUES('source_removed',old.id);
END;
CREATE TRIGGER feed_source_refreshed AFTER UPDATE OF refreshed_at ON sources BEGIN
    INSERT INTO changes(kind,resource) VALUES('source_refreshed',new.id);
END;
CREATE TRIGGER feed_finding_added AFTER INSERT ON findings BEGIN
    INSERT INTO changes(kind,resource) VALUES('finding_added',new.id);
END;
CREATE TRIGGER feed_finding_removed AFTER DELETE ON findings BEGIN
    INSERT INTO changes(kind,resource) VALUES('finding_removed',old.id);
END;
CREATE TRIGGER feed_review_added AFTER INSERT ON reviews BEGIN
    INSERT INTO changes(kind,resource) VALUES('review_added',new.finding);
END;
CREATE TRIGGER feed_task_changed AFTER INSERT ON task_events BEGIN
    INSERT INTO changes(kind,resource) VALUES('task_changed',new.task_id);
END;
CREATE TRIGGER feed_monitor_changed AFTER UPDATE OF state ON monitor_history BEGIN
    INSERT INTO changes(kind,resource) VALUES('monitor_changed',new.monitor);
END;
CREATE TRIGGER feed_job_changed AFTER UPDATE OF state ON media_jobs BEGIN
    INSERT INTO changes(kind,resource) VALUES('job_changed',new.id);
END;

CREATE TABLE audit_log (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    created TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    actor TEXT NOT NULL,
    operation TEXT NOT NULL,
    outcome TEXT NOT NULL,
    elapsed_ms REAL,
    response_bytes INTEGER,
    saved_bytes INTEGER
);
CREATE INDEX actor_window ON audit_log(actor,created);
CREATE INDEX audit_time ON audit_log(created);

CREATE TABLE counters (
    name TEXT PRIMARY KEY,
    value INTEGER NOT NULL
);
CREATE TRIGGER shared_job_count AFTER INSERT ON job_subscribers
WHEN (SELECT count(*) FROM job_subscribers WHERE work_id=new.work_id AND cancelled=0)>1 BEGIN
    INSERT INTO counters VALUES('jobs_shared',1)
    ON CONFLICT(name) DO UPDATE SET value=value+1;
END;
