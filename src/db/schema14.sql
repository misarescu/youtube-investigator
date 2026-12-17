-- Manual speaker attributions live beside the source record, never in it.
-- A source ID hashes passages.speaker, so that column stays as ingested.
CREATE TABLE speaker_labels (
    source_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    speaker TEXT NOT NULL,
    actor TEXT NOT NULL,
    created TEXT NOT NULL,
    PRIMARY KEY(source_id,ordinal),
    FOREIGN KEY(source_id,ordinal) REFERENCES passages(source_id,ordinal) ON DELETE CASCADE
) WITHOUT ROWID;
