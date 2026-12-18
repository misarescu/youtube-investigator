-- Transfer state is separate from evidence and never names a server.
ALTER TABLE media_jobs ADD COLUMN transfer_done INTEGER;
ALTER TABLE media_jobs ADD COLUMN transfer_total INTEGER;
ALTER TABLE media_jobs ADD COLUMN input_hash TEXT;
CREATE TABLE import_hashes (
    key TEXT NOT NULL,
    etag TEXT NOT NULL,
    bytes INTEGER NOT NULL,
    sha256 TEXT NOT NULL,
    PRIMARY KEY(key,etag,bytes)
) WITHOUT ROWID;

-- One lease per content key serializes uploads with last-reference deletes.
-- It survives deletion of a reference so an in-flight upload can be aborted.
CREATE TABLE media_transfers (
    key TEXT PRIMARY KEY,
    owner TEXT,
    until REAL NOT NULL DEFAULT 0,
    retry_at REAL NOT NULL DEFAULT 0,
    upload_id TEXT,
    parts TEXT NOT NULL DEFAULT '[]'
) WITHOUT ROWID;
