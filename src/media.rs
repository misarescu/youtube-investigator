//! Media by reference. The database holds a root name, a key, a content hash
//! and a size, never an address and never the bytes. `IMPORT_ROOT` is only
//! read. `MEDIA_ROOT` holds what the worker writes, under keys made from
//! content hashes. The working cache is a third place with a byte cap.
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};

use crate::config::Settings;
use crate::error::{Error, Result};
use crate::imports::open_import;

/// The reason a queued job shows while the cache has no room for it.
pub const WAITING_FOR_CACHE: &str = "waiting_for_cache";
pub const MEDIA_ROOT_REQUIRED: &str = "Visual analysis needs MEDIA_ROOT. Only the operator can set it, \
     to a dedicated writable storage root";
pub const MEDIA_ROOT_LAYOUT: &str =
    "MEDIA_ROOT must be a dedicated directory outside IMPORT_ROOT and AUDIO_ARCHIVE_ROOT";
pub const CACHE_LAYOUT: &str =
    "MEDIA_CACHE_DIR must be outside IMPORT_ROOT, AUDIO_ARCHIVE_ROOT and MEDIA_ROOT";
pub const CACHE_TOO_SMALL: &str = "This job needs more working space than MEDIA_CACHE_MAX_BYTES allows";
/// One fixed message for every stored object that cannot be used.
pub const MEDIA_UNAVAILABLE: &str = "Stored media is missing or has changed";

/// The folder in the cache that holds crops of stored frames, and their entry kind.
pub const VIEWS: &str = "views";
pub const VIEW: &str = "view";

/// The two operator-defined roots a reference can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Root {
    /// Inputs. Only ever read.
    Import,
    /// Everything the worker writes.
    Media,
}

impl Root {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::Media => "media",
        }
    }
}

/// What a stored object is. It picks the folder and the file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Frame,
    Video,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Frame => "frame",
            Self::Video => "video",
        }
    }

    fn place(self) -> (&'static str, &'static str) {
        match self {
            Self::Frame => ("frames", "jpg"),
            Self::Video => ("video", "bin"),
        }
    }
}

fn sha256_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{64}$").unwrap())
}

/// A key under `MEDIA_ROOT`. It can only be built from a content hash, so no
/// caller text ever names a file the worker writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaKey(String);

impl MediaKey {
    pub fn content(kind: Kind, sha256: &str) -> Result<Self> {
        if !sha256_re().is_match(sha256) {
            return Err(Error::runtime(MEDIA_UNAVAILABLE));
        }
        let (folder, extension) = kind.place();
        Ok(Self(format!("{folder}/{}/{sha256}.{extension}", &sha256[..2])))
    }

    /// Accept a key read back from the database only in the shape `content` writes.
    pub fn stored(key: &str) -> Result<Self> {
        let kind = if key.starts_with("frames/") { Kind::Frame } else { Kind::Video };
        let hash = key.rsplit('/').next().unwrap_or_default().split('.').next().unwrap_or_default();
        let canonical = Self::content(kind, hash)?;
        if canonical.as_str() != key {
            return Err(Error::runtime(MEDIA_UNAVAILABLE));
        }
        Ok(canonical)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The content hash the key was made from.
    pub fn sha256(&self) -> &str {
        let name = self.0.rsplit('/').next().unwrap_or_default();
        &name[..name.len().min(64)]
    }

    fn parts(&self) -> (Vec<&str>, &str) {
        let mut parts: Vec<&str> = self.0.split('/').collect();
        let name = parts.pop().unwrap_or_default();
        (parts, name)
    }
}

/// What the pipeline needs from wherever media lives, and nothing more.
/// This side of storage exposes only seekable local copies. Remote transfers
/// run separately, behind the transport interface in storage.
pub trait Storage {
    /// The size of a stored object, or `None` when it is not there.
    fn check(&self, key: &MediaKey) -> Result<Option<u64>>;
    /// Open an object of at most `limit` bytes for reading.
    fn read(&self, root: Root, key: &str, limit: u64) -> Result<File>;
    /// Store exactly `bytes` bytes from `data` under a content key.
    fn write(&self, key: &MediaKey, data: &mut dyn Read, bytes: u64) -> Result<()>;
    /// Remove an object. A missing object is not an error.
    fn delete(&self, key: &MediaKey) -> Result<()>;
}

/// Both roots as local directories. Every path component is opened without
/// following links, as imports are.
pub struct Local {
    import_root: Option<PathBuf>,
    media_root: Option<PathBuf>,
}

impl Local {
    pub fn new(settings: &Settings) -> Self {
        Self {
            import_root: settings.import_root.clone(),
            media_root: if settings.remote_media.is_some() {
                Some(settings.cache_dir().join("objects"))
            } else {
                settings.media_root.clone()
            },
        }
    }

    fn media_root(&self) -> Result<&Path> {
        self.media_root
            .as_deref()
            .ok_or_else(|| Error::validation(MEDIA_ROOT_REQUIRED))
    }

    /// Where a stored object is on this machine. Output only: no tool takes a path.
    pub fn local_path(&self, key: &MediaKey) -> Result<PathBuf> {
        let root =
            std::fs::canonicalize(self.media_root()?).map_err(|_| Error::runtime(MEDIA_UNAVAILABLE))?;
        Ok(root.join(key.as_str()))
    }
}

fn unavailable<E>(_: E) -> Error {
    Error::runtime(MEDIA_UNAVAILABLE)
}

impl Storage for Local {
    fn check(&self, key: &MediaKey) -> Result<Option<u64>> {
        let (folders, name) = key.parts();
        match confined::stat(self.media_root()?, &folders, name) {
            Ok(size) => Ok(Some(size)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(unavailable(error)),
        }
    }

    fn read(&self, root: Root, key: &str, limit: u64) -> Result<File> {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        match root {
            Root::Import => open_import(self.import_root.as_deref(), key, limit),
            Root::Media => {
                let key = MediaKey::stored(key)?;
                open_import(Some(self.media_root()?), key.as_str(), limit).map_err(unavailable)
            }
        }
    }

    fn write(&self, key: &MediaKey, data: &mut dyn Read, bytes: u64) -> Result<()> {
        let (folders, name) = key.parts();
        confined::write(self.media_root()?, &folders, name, data, bytes).map_err(unavailable)
    }

    fn delete(&self, key: &MediaKey) -> Result<()> {
        let (folders, name) = key.parts();
        match confined::remove(self.media_root()?, &folders, name) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(unavailable(error)),
            _ => Ok(()),
        }
    }
}

/// Create a directory for the owner alone. An existing directory keeps its mode.
pub fn private_dir(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// The path with links resolved as far as it exists, so two spellings of one
/// place compare equal before either directory has been created.
fn resolved(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut missing = Vec::new();
    let mut existing = absolute.as_path();
    loop {
        if let Ok(real) = std::fs::canonicalize(existing) {
            return missing.iter().rev().fold(real, |path, part| path.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_owned());
                existing = parent;
            }
            _ => return absolute,
        }
    }
}

fn apart(a: &Path, b: &Path) -> bool {
    !a.starts_with(b) && !b.starts_with(a)
}

/// Keep the worker's writable areas disjoint from all authorized inputs.
pub fn prepare(settings: &Settings) -> Result<()> {
    let remote = settings.remote_import.is_some() || settings.remote_media.is_some();
    if settings.media_root.is_none() && !remote {
        return Ok(());
    }
    let inputs: Vec<PathBuf> = [&settings.import_root, &settings.audio_archive_root]
        .into_iter()
        .flatten()
        .map(|root| resolved(root))
        .collect();
    let cache = resolved(&settings.cache_dir());
    if let Some(media) = &settings.media_root {
        let media_real = resolved(media);
        if !inputs.iter().all(|input| apart(&media_real, input)) {
            return Err(Error::validation(MEDIA_ROOT_LAYOUT));
        }
        if !apart(&cache, &media_real) {
            return Err(Error::validation(CACHE_LAYOUT));
        }
    }
    if !inputs.iter().all(|input| apart(&cache, input)) {
        return Err(Error::validation(CACHE_LAYOUT));
    }
    if let Some(media) = &settings.media_root {
        private_dir(media)
            .map_err(|_| Error::validation("Cannot create MEDIA_ROOT. Check the path and its permissions"))?;
    }
    if remote {
        let dir = settings.cache_dir();
        for path in [
            Some(dir.clone()),
            settings.remote_media.as_ref().map(|_| dir.join("objects")),
        ]
        .into_iter()
        .flatten()
        {
            private_dir(&path).map_err(|_| Error::validation(CACHE_LAYOUT))?;
            let meta = std::fs::symlink_metadata(&path).map_err(|_| Error::validation(CACHE_LAYOUT))?;
            if !meta.is_dir() || meta.is_symlink() {
                return Err(Error::validation(CACHE_LAYOUT));
            }
        }
    }
    Ok(())
}

pub fn waiting_reason(db: &Connection) -> Result<&'static str> {
    let pending = db
        .prepare("SELECT 1 FROM cache_entries WHERE kind='pending'")?
        .exists([])?;
    Ok(if pending {
        "waiting_for_upload"
    } else {
        WAITING_FOR_CACHE
    })
}

/// What happened to a request for working space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reservation {
    Reserved,
    /// Other jobs hold the space. Ask again later.
    Waiting,
    /// The request is larger than the whole cache and can never fit.
    TooLarge,
}

fn entry_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9_.-]{0,95}(/[a-z0-9][a-z0-9_.-]{0,95})?$").unwrap())
}

/// The capped working cache. Its accounting lives in the database, and every
/// method runs inside the caller's immediate transaction, so two worker
/// processes can never both take the last space.
pub struct Cache<'a> {
    settings: &'a Settings,
}

/// Pending outputs have no other durable copy. Shared input files remain
/// pinned until the last job using that digest finishes.
const EVICTABLE: &str = "kind <> 'pending'
    AND (work_key IS NULL OR work_key NOT IN
        (SELECT work_key FROM media_jobs WHERE state IN ('queued','running') AND work_key IS NOT NULL))
    AND name NOT IN (SELECT 'inputs/' || input_hash FROM media_jobs
        WHERE state IN ('queued','running') AND input_hash IS NOT NULL)";

impl<'a> Cache<'a> {
    pub fn new(settings: &'a Settings) -> Self {
        Self { settings }
    }

    pub fn dir(&self) -> PathBuf {
        self.settings.cache_dir()
    }

    /// Where an entry is on disk. Names are generated by the worker.
    pub fn path(&self, name: &str) -> Result<PathBuf> {
        if let Some(key) = name.strip_prefix("objects/") {
            MediaKey::stored(key)?;
        } else if !entry_re().is_match(name) || name.contains("..") {
            return Err(Error::runtime("Invalid cache entry"));
        }
        Ok(self.dir().join(name))
    }

    /// Charge the larger of each reservation and its indexed files, plus
    /// unreserved files. An unusually large JPEG can exceed the estimate.
    pub fn used(db: &Connection) -> Result<u64> {
        let used: i64 = db.query_row(
            "SELECT (SELECT coalesce(sum(max(r.bytes, (SELECT coalesce(sum(c.bytes),0)
                    FROM cache_entries c WHERE c.work_key=r.work_key))),0) FROM cache_reservations r)
                + (SELECT coalesce(sum(bytes),0) FROM cache_entries WHERE work_key IS NULL
                    OR work_key NOT IN (SELECT work_key FROM cache_reservations))",
            [],
            |row| row.get(0),
        )?;
        Ok(used.max(0) as u64)
    }

    /// Promise `bytes` to one job, all or nothing. The amount covers every file
    /// the job will keep in the cache, including ones left by an earlier attempt.
    pub fn reserve(&self, db: &Connection, work_key: &str, bytes: u64, now: f64) -> Result<Reservation> {
        let cap = self.settings.media_cache_max_bytes;
        if bytes == 0 || bytes > cap {
            return Ok(Reservation::TooLarge);
        }
        db.execute("DELETE FROM cache_reservations WHERE work_key=?", [work_key])?;
        let own: i64 = db.query_row(
            "SELECT coalesce(sum(bytes),0) FROM cache_entries WHERE work_key=?",
            [work_key],
            |row| row.get(0),
        )?;
        // This job's own files move inside its reservation.
        let mut others = Self::used(db)?.saturating_sub(own.max(0) as u64);
        let bytes = bytes.max(own.max(0) as u64);
        if bytes > cap {
            return Ok(Reservation::TooLarge);
        }
        if others + bytes > cap {
            others = others.saturating_sub(self.evict(db, others + bytes - cap)?);
        }
        if others + bytes > cap {
            return Ok(Reservation::Waiting);
        }
        db.execute(
            "INSERT INTO cache_reservations(work_key,bytes,created) VALUES(?,?,?)",
            params![work_key, bytes as i64, now],
        )?;
        Ok(Reservation::Reserved)
    }

    /// Lower a reservation once the job knows its real size. It never grows.
    pub fn shrink(db: &Connection, work_key: &str, bytes: u64) -> Result<()> {
        db.execute(
            "UPDATE cache_reservations SET bytes=? WHERE work_key=? AND bytes>?",
            params![bytes.max(1) as i64, work_key, bytes.max(1) as i64],
        )?;
        Ok(())
    }

    /// Run in the staging transaction, before writing any additional bytes.
    pub(crate) fn check_space(&self, db: &Connection) -> Result<()> {
        let excess = Self::used(db)?.saturating_sub(self.settings.media_cache_max_bytes);
        if excess > 0 && self.evict(db, excess)? < excess {
            return Err(Error::archive(CACHE_TOO_SMALL));
        }
        Ok(())
    }

    /// Drop the reservations of jobs that are no longer running: finished,
    /// failed, cancelled, or stopped at an expired lease.
    pub fn release_ended(db: &Connection) -> Result<()> {
        db.execute(
            "DELETE FROM cache_reservations WHERE work_key NOT IN
                (SELECT work_key FROM media_jobs WHERE state='running' AND work_key IS NOT NULL)",
            [],
        )?;
        Ok(())
    }

    /// Account for a file or folder in the cache. Call it before writing, so
    /// nothing is on disk that the database does not know about.
    pub fn record(
        &self,
        db: &Connection,
        name: &str,
        kind: &str,
        bytes: u64,
        work_key: Option<&str>,
        now: f64,
    ) -> Result<()> {
        self.path(name)?;
        db.execute(
            "INSERT INTO cache_entries(name,kind,bytes,work_key,created,used) VALUES(?1,?2,?3,?4,?5,?5)
             ON CONFLICT(name) DO UPDATE SET bytes=excluded.bytes,work_key=excluded.work_key,used=excluded.used",
            params![name, kind, bytes as i64, work_key, now],
        )?;
        Ok(())
    }

    /// Record the destination copy inside the job reservation before writing
    /// it. If the process dies before commit the unreferenced file is evictable.
    pub(crate) fn stage_output(
        &self,
        db: &Connection,
        key: &MediaKey,
        bytes: u64,
        work: &str,
        now: f64,
    ) -> Result<()> {
        let name = format!("objects/{}", key.as_str());
        if !Self::touch(db, &name, now)? {
            self.record(db, &name, "staging", bytes, Some(work), now)?;
        }
        Ok(())
    }

    /// Commit the local copies and their upload obligation with the evidence.
    pub(crate) fn queue_outputs(&self, db: &Connection, source: &str) -> Result<()> {
        let mut stmt = db.prepare(
            "SELECT id,key,bytes,state FROM media_objects WHERE root='media' AND id IN (
                SELECT media_id FROM frames WHERE source_id=?1 UNION
                SELECT media_id FROM source_media WHERE source_id=?1)",
        )?;
        let rows = stmt
            .query_map([source], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        for (id, key, size, state) in rows {
            let name = format!("objects/{key}");
            let kind = if state == "remote" { "uploaded" } else { "pending" };
            self.record(db, &name, kind, size as u64, None, now)?;
            db.execute(
                "UPDATE cache_entries SET kind=? WHERE name=?",
                params![kind, name],
            )?;
            if state == "local" {
                db.execute("UPDATE media_objects SET state='pending' WHERE id=?", [id])?;
            }
        }
        Self::release_ended(db)?;
        if Self::used(db)? > self.settings.media_cache_max_bytes {
            return Err(Error::archive(CACHE_TOO_SMALL));
        }
        Ok(())
    }

    /// Account for a file no job owns, evicting what no job needs to make
    /// room. False when the cache cannot hold it now. An entry of the same
    /// name is replaced.
    pub fn admit(&self, db: &Connection, name: &str, kind: &str, bytes: u64, now: f64) -> Result<bool> {
        self.path(name)?;
        self.forget(db, name)?;
        let cap = self.settings.media_cache_max_bytes;
        let mut used = Self::used(db)?;
        if used + bytes > cap {
            used = used.saturating_sub(self.evict(db, used + bytes - cap)?);
        }
        if used + bytes > cap {
            return Ok(false);
        }
        self.record(db, name, kind, bytes, None, now)?;
        Ok(true)
    }

    /// Remove every crop cut from one stored image.
    pub fn forget_views(&self, db: &Connection, sha256: &str) -> Result<()> {
        let names: Vec<String> = {
            let mut query = db.prepare("SELECT name FROM cache_entries WHERE kind=? AND name LIKE ?")?;
            query
                .query_map(params![VIEW, format!("{VIEWS}/{sha256}-%")], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        for name in &names {
            self.forget(db, name)?;
        }
        Ok(())
    }

    /// The recorded size of an entry, when there is one.
    pub fn recorded(db: &Connection, name: &str) -> Result<Option<u64>> {
        let bytes: Option<i64> = db
            .query_row("SELECT bytes FROM cache_entries WHERE name=?", [name], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(bytes.map(|bytes| bytes.max(0) as u64))
    }

    /// Mark an entry as just used, so it is the last to be evicted.
    pub fn touch(db: &Connection, name: &str, now: f64) -> Result<bool> {
        Ok(db.execute("UPDATE cache_entries SET used=? WHERE name=?", params![now, name])? == 1)
    }

    /// Remove an entry and its file or folder.
    pub fn forget(&self, db: &Connection, name: &str) -> Result<()> {
        self.unlink(name)?;
        db.execute("DELETE FROM cache_entries WHERE name=?", [name])?;
        Ok(())
    }

    fn unlink(&self, name: &str) -> Result<()> {
        let path = self.path(name)?;
        let result = if let Some(key) = name.strip_prefix("objects/") {
            let key = MediaKey::stored(key)?;
            let (mut folders, file) = key.parts();
            folders.insert(0, "objects");
            confined::remove(&self.dir(), &folders, file)
        } else if let Some((folder @ ("inputs" | "views"), file)) = name.split_once('/') {
            confined::remove(&self.dir(), &[folder], file)
        } else {
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&path),
                Ok(_) => std::fs::remove_file(&path),
                Err(error) => Err(error),
            }
        };
        match result {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(unavailable(error)),
            _ => Ok(()),
        }
    }

    /// Free at least `need` bytes, least recently used first. A file that a
    /// queued or running job needs is never removed. Returns the bytes freed.
    fn evict(&self, db: &Connection, need: u64) -> Result<u64> {
        let victims: Vec<(String, i64)> = {
            let mut query = db.prepare(&format!(
                "SELECT name,bytes FROM cache_entries
                 WHERE {EVICTABLE} ORDER BY used,name"
            ))?;
            query
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        // Evict nothing unless evicting can make the room that is asked for.
        let available: u64 = victims.iter().map(|(_, bytes)| (*bytes).max(0) as u64).sum();
        if available < need {
            return Ok(0);
        }
        let mut freed = 0;
        for (name, bytes) in victims {
            if freed >= need {
                break;
            }
            self.forget(db, &name)?;
            freed += bytes.max(0) as u64;
        }
        Ok(freed)
    }

    /// Remove entries that no job needs and that have not been used since `before`.
    pub fn sweep(&self, db: &Connection, before: f64) -> Result<usize> {
        let stale: Vec<String> = {
            let mut query = db.prepare(&format!(
                "SELECT name FROM cache_entries WHERE used<=?
                 AND kind <> 'partial' AND {EVICTABLE}"
            ))?;
            query
                .query_map([before], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        for name in &stale {
            self.forget(db, name)?;
        }
        Ok(stale.len())
    }
}

/// Register a stored object, or find the one already stored under its key.
/// Objects are shared by content, so a second reference adds no row.
pub fn register(db: &Connection, key: &MediaKey, kind: Kind, bytes: u64, created: &str) -> Result<i64> {
    // A reference arriving now cancels a deletion queued for the same file.
    db.execute(
        "DELETE FROM media_deletions WHERE root='media' AND key=?",
        [key.as_str()],
    )?;
    db.execute(
        "INSERT INTO media_objects(root,key,sha256,bytes,kind,created) VALUES('media',?,?,?,?,?)
         ON CONFLICT(root,key) DO NOTHING",
        params![key.as_str(), key.sha256(), bytes as i64, kind.as_str(), created],
    )?;
    Ok(db.query_row(
        "SELECT id FROM media_objects WHERE root='media' AND key=?",
        [key.as_str()],
        |row| row.get(0),
    )?)
}

/// Bytes stored under `MEDIA_ROOT`, from the reference rows alone.
pub fn stored_bytes(db: &Connection) -> Result<u64> {
    let bytes: i64 = db.query_row(
        "SELECT coalesce(sum(bytes),0) FROM media_objects WHERE root='media'",
        [],
        |row| row.get(0),
    )?;
    Ok(bytes.max(0) as u64)
}

/// Delete the files whose last reference went, then forget them. It runs in
/// the caller's immediate transaction, so a file being referenced again at the
/// same moment is either seen here or registered after this commit.
pub fn purge_deleted(
    db: &Connection,
    storage: &dyn Storage,
    cache: &Cache<'_>,
    limit: usize,
) -> Result<usize> {
    if cache.settings.remote_media.is_some() || cache.settings.media_root.is_none() {
        return Ok(0);
    }
    let queued: Vec<(i64, String)> = {
        let mut query = db.prepare(
            "SELECT d.id,d.key FROM media_deletions d WHERE d.root='media' AND d.state='local'
             ORDER BY d.id LIMIT ?",
        )?;
        query
            .query_map([limit as i64], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut removed = 0;
    for (id, key) in queued {
        let referenced: Option<i64> = db
            .query_row(
                "SELECT 1 FROM media_objects WHERE root='media' AND key=?",
                [&key],
                |row| row.get(0),
            )
            .optional()?;
        if referenced.is_none() {
            // A key in any other shape was not written by this program. Leave the file.
            if let Ok(key) = MediaKey::stored(&key) {
                storage.delete(&key)?;
                // Crops of the image leave with it.
                cache.forget_views(db, key.sha256())?;
                removed += 1;
            }
        }
        db.execute("DELETE FROM media_deletions WHERE id=?", [id])?;
    }
    Ok(removed)
}

/// Run `purge_deleted` in a transaction of its own. Does nothing without `MEDIA_ROOT`.
pub fn purge(store: &crate::db::Store) -> Result<usize> {
    if store.settings.media_root.is_none() {
        return Ok(0);
    }
    let db = store.connect()?;
    db.execute_batch("BEGIN IMMEDIATE")?;
    let cache = Cache::new(&store.settings);
    match purge_deleted(&db, &Local::new(&store.settings), &cache, 10_000) {
        Ok(removed) => {
            db.execute_batch("COMMIT")?;
            Ok(removed)
        }
        Err(error) => {
            let _ = db.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

#[cfg(unix)]
pub(crate) mod confined {
    //! `openat` traversal from the root, never following a link.
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    fn c(text: &[u8]) -> io::Result<CString> {
        CString::new(text).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
    }

    fn folder(root: &Path, folders: &[&str], create: bool) -> io::Result<OwnedFd> {
        let root = c(root.as_os_str().as_bytes())?;
        // SAFETY: every descriptor is checked and owned before the next call.
        unsafe {
            let fd = libc::open(
                root.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut dir = OwnedFd::from_raw_fd(fd);
            for part in folders {
                let part = c(part.as_bytes())?;
                if create && libc::mkdirat(dir.as_raw_fd(), part.as_ptr(), 0o700) != 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::AlreadyExists {
                        return Err(error);
                    }
                }
                let next = libc::openat(
                    dir.as_raw_fd(),
                    part.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                );
                if next < 0 {
                    return Err(io::Error::last_os_error());
                }
                dir = OwnedFd::from_raw_fd(next);
            }
            Ok(dir)
        }
    }

    fn size(dir: &OwnedFd, name: &CString) -> io::Result<u64> {
        // SAFETY: `st` is written by a successful call only.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) != 0 {
                return Err(io::Error::last_os_error());
            }
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_size < 0 {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
            Ok(st.st_size as u64)
        }
    }

    pub fn stat(root: &Path, folders: &[&str], name: &str) -> io::Result<u64> {
        size(&folder(root, folders, false)?, &c(name.as_bytes())?)
    }

    pub fn write(
        root: &Path,
        folders: &[&str],
        name: &str,
        data: &mut dyn Read,
        bytes: u64,
    ) -> io::Result<()> {
        let dir = folder(root, folders, true)?;
        let target = c(name.as_bytes())?;
        // The key names the content, so a file of the right size is already this object.
        if size(&dir, &target).is_ok_and(|found| found == bytes) {
            return Ok(());
        }
        let partial = c(format!(".{name}.{}.part", uuid::Uuid::new_v4().simple()).as_bytes())?;
        // SAFETY: the new descriptor is owned by `file` at once.
        let mut file = unsafe {
            let fd = libc::openat(
                dir.as_raw_fd(),
                partial.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            File::from_raw_fd(fd)
        };
        let done = (|| {
            let copied = io::copy(&mut data.take(bytes.saturating_add(1)), &mut file)?;
            if copied != bytes {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
            file.flush()?;
            file.sync_all()?;
            // SAFETY: both names are in the directory held open above.
            if unsafe {
                libc::renameat(
                    dir.as_raw_fd(),
                    partial.as_ptr(),
                    dir.as_raw_fd(),
                    target.as_ptr(),
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })();
        if done.is_err() {
            // SAFETY: removes only the partial file this call created.
            unsafe { libc::unlinkat(dir.as_raw_fd(), partial.as_ptr(), 0) };
        }
        done
    }

    pub fn remove(root: &Path, folders: &[&str], name: &str) -> io::Result<()> {
        let dir = folder(root, folders, false)?;
        let name = c(name.as_bytes())?;
        // SAFETY: removes one name inside the directory held open above.
        if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(not(unix))]
pub(crate) mod confined {
    //! Path-based traversal that refuses links and reparse points at every step.
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::path::{Path, PathBuf};

    use crate::imports::is_reparse_or_symlink;

    fn refused() -> io::Error {
        io::Error::from(io::ErrorKind::InvalidInput)
    }

    fn folder(root: &Path, folders: &[&str], create: bool) -> io::Result<PathBuf> {
        let mut dir = fs::canonicalize(root)?;
        for part in folders {
            dir.push(part);
            if create && fs::symlink_metadata(&dir).is_err() {
                fs::create_dir(&dir)?;
            }
            let meta = fs::symlink_metadata(&dir)?;
            if !meta.is_dir() || is_reparse_or_symlink(&meta) {
                return Err(refused());
            }
        }
        Ok(dir)
    }

    fn size(path: &Path) -> io::Result<u64> {
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_file() || is_reparse_or_symlink(&meta) {
            return Err(refused());
        }
        Ok(meta.len())
    }

    pub fn stat(root: &Path, folders: &[&str], name: &str) -> io::Result<u64> {
        size(&folder(root, folders, false)?.join(name))
    }

    pub fn write(
        root: &Path,
        folders: &[&str],
        name: &str,
        data: &mut dyn Read,
        bytes: u64,
    ) -> io::Result<()> {
        let dir = folder(root, folders, true)?;
        let target = dir.join(name);
        if size(&target).is_ok_and(|found| found == bytes) {
            return Ok(());
        }
        let partial = dir.join(format!(".{name}.{}.part", uuid::Uuid::new_v4().simple()));
        let done = (|| {
            let mut file: File = OpenOptions::new().write(true).create_new(true).open(&partial)?;
            let copied = io::copy(&mut data.take(bytes.saturating_add(1)), &mut file)?;
            if copied != bytes {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
            file.flush()?;
            file.sync_all()?;
            drop(file);
            fs::rename(&partial, &target)
        })();
        if done.is_err() {
            let _ = fs::remove_file(&partial);
        }
        done
    }

    pub fn remove(root: &Path, folders: &[&str], name: &str) -> io::Result<()> {
        let target = folder(root, folders, false)?.join(name);
        size(&target)?;
        fs::remove_file(target)
    }
}
