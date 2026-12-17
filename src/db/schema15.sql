-- Progress of one transcription attempt. All values describe the decoded audio
-- and say nothing about its content.
ALTER TABLE media_jobs ADD COLUMN no_expiry INTEGER NOT NULL DEFAULT 0;
ALTER TABLE media_jobs ADD COLUMN audio_seconds REAL;
ALTER TABLE media_jobs ADD COLUMN done_seconds REAL;
ALTER TABLE media_jobs ADD COLUMN resumed_seconds REAL;
ALTER TABLE media_jobs ADD COLUMN started REAL;
ALTER TABLE media_jobs ADD COLUMN updated REAL;
ALTER TABLE media_jobs ADD COLUMN flagged INTEGER;
ALTER TABLE media_jobs ADD COLUMN device TEXT;

-- Finished windows of an unfinished attempt, so a retry resumes after the last
-- one. Keyed by the work key, which survives a retry. Rows leave with the job.
CREATE TABLE job_chunks (
    work_key TEXT NOT NULL,
    idx INTEGER NOT NULL,
    plan TEXT NOT NULL,
    language TEXT NOT NULL,
    segments TEXT NOT NULL,
    created REAL NOT NULL,
    PRIMARY KEY(work_key,idx)
) WITHOUT ROWID;
CREATE INDEX job_chunks_created ON job_chunks(created);

-- Quality flags live beside the source record, never in it, like speaker labels.
CREATE TABLE passage_flags (
    source_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    flag TEXT NOT NULL,
    PRIMARY KEY(source_id,ordinal,flag),
    FOREIGN KEY(source_id,ordinal) REFERENCES passages(source_id,ordinal) ON DELETE CASCADE
) WITHOUT ROWID;
