-- Schema 16: what a video shows. Media is stored by reference, never as bytes
-- or as an address. Everything here sits beside the source record: nothing in
-- `sources` or `passages` that a source ID hashes is changed.

-- One indexed predicate separates speech from what was read off the picture.
ALTER TABLE sources ADD COLUMN modality TEXT NOT NULL DEFAULT 'speech'
    CHECK(modality IN ('speech','visual'));
CREATE INDEX sources_modality ON sources(video,modality);
-- How a visual run sampled its video. Null on speech sources.
ALTER TABLE sources ADD COLUMN sampling TEXT;

-- A stored file: the name of an operator-defined root, a key under it, the
-- content hash and the size. `state` says where the bytes are. v1.6 writes
-- `local` only. Remote backends use `pending` and `remote` without a rewrite.
CREATE TABLE media_objects (
    id INTEGER PRIMARY KEY,
    root TEXT NOT NULL CHECK(root IN ('import','media')),
    key TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    bytes INTEGER NOT NULL CHECK(bytes>=0),
    kind TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'local' CHECK(state IN ('local','pending','remote')),
    created TEXT NOT NULL,
    UNIQUE(root,key)
);
CREATE INDEX media_objects_state ON media_objects(state);

-- Objects whose last reference went. The row is written by the transaction
-- that removed the reference, so a file is deleted only after that commit.
CREATE TABLE media_deletions (
    id INTEGER PRIMARY KEY,
    root TEXT NOT NULL,
    key TEXT NOT NULL,
    state TEXT NOT NULL,
    created TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

-- A stored image of a visual source, cited as SOURCE_ID:fN in time order.
CREATE TABLE frames (
    source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
    ordinal INTEGER NOT NULL CHECK(ordinal>=1),
    time REAL NOT NULL CHECK(time>=0),
    media_id INTEGER NOT NULL REFERENCES media_objects(id),
    width INTEGER NOT NULL CHECK(width>0),
    height INTEGER NOT NULL CHECK(height>0),
    reason TEXT NOT NULL,
    PRIMARY KEY(source_id,ordinal)
) WITHOUT ROWID;
CREATE INDEX frames_time ON frames(source_id,time);
CREATE INDEX frames_media ON frames(media_id);

-- A file kept whole beside a source, such as a downloaded video the operator retains.
CREATE TABLE source_media (
    source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
    media_id INTEGER NOT NULL REFERENCES media_objects(id),
    role TEXT NOT NULL,
    PRIMARY KEY(source_id,media_id)
) WITHOUT ROWID;
CREATE INDEX source_media_object ON source_media(media_id);

-- Objects are shared by content, so a file leaves with its last reference.
-- Only the worker's own root is ever queued for deletion.
CREATE TRIGGER release_frame_media AFTER DELETE ON frames
WHEN NOT EXISTS (SELECT 1 FROM frames WHERE media_id=old.media_id)
    AND NOT EXISTS (SELECT 1 FROM source_media WHERE media_id=old.media_id) BEGIN
    INSERT INTO media_deletions(root,key,state)
        SELECT root,key,state FROM media_objects WHERE id=old.media_id AND root='media';
    DELETE FROM media_objects WHERE id=old.media_id;
END;
CREATE TRIGGER release_source_media AFTER DELETE ON source_media
WHEN NOT EXISTS (SELECT 1 FROM frames WHERE media_id=old.media_id)
    AND NOT EXISTS (SELECT 1 FROM source_media WHERE media_id=old.media_id) BEGIN
    INSERT INTO media_deletions(root,key,state)
        SELECT root,key,state FROM media_objects WHERE id=old.media_id AND root='media';
    DELETE FROM media_objects WHERE id=old.media_id;
END;

-- Where an on-screen text passage first appeared. Like speaker labels, this is
-- an annotation keyed by citation and stays out of `passages`.
CREATE TABLE passage_frames (
    source_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    frame INTEGER NOT NULL,
    boxes TEXT NOT NULL DEFAULT '[]',
    PRIMARY KEY(source_id,ordinal),
    FOREIGN KEY(source_id,ordinal) REFERENCES passages(source_id,ordinal) ON DELETE CASCADE,
    FOREIGN KEY(source_id,frame) REFERENCES frames(source_id,ordinal) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX passage_frames_frame ON passage_frames(source_id,frame);

-- What an agent recorded after looking at a frame. Authored and unverified.
CREATE TABLE frame_notes (
    id INTEGER PRIMARY KEY,
    source_id TEXT NOT NULL,
    frame INTEGER NOT NULL,
    actor TEXT NOT NULL,
    created TEXT NOT NULL,
    note TEXT NOT NULL,
    FOREIGN KEY(source_id,frame) REFERENCES frames(source_id,ordinal) ON DELETE CASCADE
);
CREATE INDEX frame_notes_frame ON frame_notes(source_id,frame);
CREATE INDEX frame_notes_actor ON frame_notes(actor);
-- Notes have their own index, so the passage index and its triggers are untouched.
CREATE VIRTUAL TABLE note_fts USING fts5(note,content='frame_notes',content_rowid='id',tokenize='unicode61');
CREATE TRIGGER index_note AFTER INSERT ON frame_notes BEGIN
    INSERT INTO note_fts(rowid,note) VALUES (new.id,new.note);
END;
CREATE TRIGGER unindex_note AFTER DELETE ON frame_notes BEGIN
    INSERT INTO note_fts(note_fts,rowid,note) VALUES ('delete',old.id,old.note);
END;
CREATE TRIGGER reindex_note AFTER UPDATE OF note ON frame_notes BEGIN
    INSERT INTO note_fts(note_fts,rowid,note) VALUES ('delete',old.id,old.note);
    INSERT INTO note_fts(rowid,note) VALUES (new.id,new.note);
END;

-- Findings that cite a frame. A finding leaves with any source it cites.
CREATE TABLE finding_frames (
    finding TEXT REFERENCES findings(id) ON DELETE CASCADE,
    source_id TEXT NOT NULL REFERENCES sources(id),
    frame INTEGER NOT NULL,
    PRIMARY KEY(finding,source_id,frame)
);
CREATE INDEX findings_by_frame ON finding_frames(source_id,frame);
CREATE TRIGGER remove_frame_findings BEFORE DELETE ON sources BEGIN
    DELETE FROM findings WHERE id IN (SELECT finding FROM finding_frames WHERE source_id=old.id);
END;

-- Files in the working cache, by a name the worker generates. `work_key` names
-- the job that still needs the file. Entries without one are free to evict.
CREATE TABLE cache_entries (
    name TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    bytes INTEGER NOT NULL CHECK(bytes>=0),
    work_key TEXT,
    created REAL NOT NULL,
    used REAL NOT NULL
) WITHOUT ROWID;
CREATE INDEX cache_lru ON cache_entries(used);
CREATE INDEX cache_work ON cache_entries(work_key);

-- Space promised to a running job before it writes anything.
CREATE TABLE cache_reservations (
    work_key TEXT PRIMARY KEY,
    bytes INTEGER NOT NULL CHECK(bytes>0),
    created REAL NOT NULL
) WITHOUT ROWID;

-- URL downloads per day, on the provider ledger's clock.
CREATE TABLE download_ledger (
    day TEXT PRIMARY KEY,
    downloads INTEGER NOT NULL DEFAULT 0 CHECK(downloads>=0),
    bytes INTEGER NOT NULL DEFAULT 0 CHECK(bytes>=0)
) WITHOUT ROWID;

-- Named locks shared by worker processes on one workspace, each with an expiry.
CREATE TABLE worker_locks (
    name TEXT PRIMARY KEY,
    owner TEXT NOT NULL,
    until REAL NOT NULL
) WITHOUT ROWID;

-- What a job analyzes, why a queued job is waiting, and what a visual run did.
ALTER TABLE media_jobs ADD COLUMN analysis TEXT NOT NULL DEFAULT 'speech'
    CHECK(analysis IN ('speech','visual'));
ALTER TABLE media_jobs ADD COLUMN waiting TEXT;
ALTER TABLE media_jobs ADD COLUMN wait_until REAL;
ALTER TABLE media_jobs ADD COLUMN image_cap INTEGER;
ALTER TABLE media_jobs ADD COLUMN frames_sampled INTEGER;
ALTER TABLE media_jobs ADD COLUMN images_stored INTEGER;
ALTER TABLE media_jobs ADD COLUMN cap_reached INTEGER;
ALTER TABLE media_jobs ADD COLUMN download_day TEXT;
ALTER TABLE media_jobs ADD COLUMN downloaded_bytes INTEGER;
ALTER TABLE media_jobs ADD COLUMN cpu_seconds REAL;
ALTER TABLE media_jobs ADD COLUMN wall_seconds REAL;
ALTER TABLE media_jobs ADD COLUMN stored_bytes INTEGER;
