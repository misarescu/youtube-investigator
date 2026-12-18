-- Schema 18: when a job was claimed and when it ended, and which worker
-- processes watch the queue. Nothing here is evidence.
ALTER TABLE media_jobs ADD COLUMN claimed REAL;
ALTER TABLE media_jobs ADD COLUMN finished REAL;
-- A completed job already recorded its last update at the moment it finished.
-- An earlier failure has no recorded time, so it stays null.
UPDATE media_jobs SET finished=updated WHERE state='completed';

-- One row per worker process. `seen` is its last heartbeat and it counts as
-- running until `until`. A worker that stops cleanly ends its own row.
CREATE TABLE workers (
    id TEXT PRIMARY KEY,
    started REAL NOT NULL,
    seen REAL NOT NULL,
    until REAL NOT NULL
) WITHOUT ROWID;
