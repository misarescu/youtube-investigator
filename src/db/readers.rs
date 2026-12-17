use std::collections::{HashMap, VecDeque};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};

use crate::error::{Error, Result};

/// Lock shared state even after a panic elsewhere. The guarded sections only
/// move counters and connections, so the state stays consistent.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Virtual machine steps between checks of a read's deadline.
const PROGRESS_OPS: std::ffi::c_int = 1000;

struct PoolState {
    max_connections: usize,
    slots: usize,
    idle: VecDeque<Connection>,
    waiters: usize,
    pool_refs: usize,
}

pub struct Readers {
    path: PathBuf,
    state: Mutex<PoolState>,
    cond: Condvar,
}

impl Readers {
    pub fn new(path: PathBuf, max_connections: usize) -> Self {
        Self {
            path,
            state: Mutex::new(PoolState {
                max_connections,
                slots: max_connections,
                idle: VecDeque::new(),
                waiters: 0,
                pool_refs: 0,
            }),
            cond: Condvar::new(),
        }
    }

    pub fn resize(&self, max_connections: usize) {
        let mut guard = lock(&self.state);
        if max_connections > guard.max_connections {
            guard.slots += max_connections - guard.max_connections;
            guard.max_connections = max_connections;
            self.cond.notify_all();
        }
    }

    pub fn pooled(self: &Arc<Self>) -> PoolGuard {
        {
            let mut guard = lock(&self.state);
            guard.pool_refs += 1;
        }
        PoolGuard {
            readers: Arc::clone(self),
        }
    }

    fn open_ro(&self) -> Result<Connection> {
        // Read-write so a reader can recover a hot journal; never creates the file.
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&self.path, flags)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
        Ok(conn)
    }

    /// Borrow a read connection whose statements stop once `limit` has passed.
    pub fn read(self: &Arc<Self>, limit: Duration) -> Result<ReadConn> {
        let deadline = Instant::now() + Duration::from_secs(15);
        let maybe_conn = {
            let mut guard = lock(&self.state);
            if guard.slots > 0 {
                guard.slots -= 1;
                guard.idle.pop_front()
            } else {
                if guard.waiters >= 256 {
                    return Err(Error::validation("Read queue full; retry later"));
                }
                guard.waiters += 1;
                let acquired;
                loop {
                    let now = Instant::now();
                    if now >= deadline {
                        guard.waiters -= 1;
                        return Err(Error::validation("Read queue timeout; retry later"));
                    }
                    let (g, wait_res) = self
                        .cond
                        .wait_timeout(guard, deadline.saturating_duration_since(now))
                        .unwrap_or_else(PoisonError::into_inner);
                    guard = g;
                    if guard.slots > 0 {
                        guard.slots -= 1;
                        guard.waiters -= 1;
                        acquired = guard.idle.pop_front();
                        break;
                    }
                    if wait_res.timed_out() {
                        guard.waiters -= 1;
                        return Err(Error::validation("Read queue timeout; retry later"));
                    }
                }
                acquired
            }
        };

        let mut conn = match maybe_conn {
            Some(c) => c,
            None => match self.open_ro() {
                Ok(c) => c,
                Err(e) => {
                    self.release_slot(None);
                    return Err(e);
                }
            },
        };
        let stop = Instant::now() + limit;
        if let Err(e) = conn.progress_handler(PROGRESS_OPS, Some(move || Instant::now() >= stop)) {
            self.release_slot(None);
            return Err(e.into());
        }
        Ok(ReadConn {
            readers: Arc::clone(self),
            conn: Some(conn),
            poisoned: false,
        })
    }

    fn release_slot(&self, conn: Option<Connection>) {
        let mut to_drop = None;
        {
            let mut guard = lock(&self.state);
            guard.slots += 1;
            if let Some(c) = conn {
                if guard.pool_refs > 0 && guard.idle.len() < guard.max_connections {
                    guard.idle.push_back(c);
                } else {
                    to_drop = Some(c);
                }
            }
            self.cond.notify_one();
        }
        drop(to_drop);
    }
}

pub struct PoolGuard {
    readers: Arc<Readers>,
}

impl Drop for PoolGuard {
    fn drop(&mut self) {
        let mut to_close = Vec::new();
        {
            let mut guard = lock(&self.readers.state);
            guard.pool_refs = guard.pool_refs.saturating_sub(1);
            if guard.pool_refs == 0 {
                while let Some(c) = guard.idle.pop_front() {
                    to_close.push(c);
                }
            }
        }
        drop(to_close);
    }
}

pub struct ReadConn {
    readers: Arc<Readers>,
    conn: Option<Connection>,
    poisoned: bool,
}

impl ReadConn {
    pub fn mark_poisoned(&mut self) {
        self.poisoned = true;
    }
}

impl Deref for ReadConn {
    type Target = Connection;
    fn deref(&self) -> &Self::Target {
        self.conn.as_ref().unwrap()
    }
}

impl DerefMut for ReadConn {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn.as_mut().unwrap()
    }
}

impl Drop for ReadConn {
    fn drop(&mut self) {
        let mut conn = self.conn.take();
        if std::thread::panicking() {
            // An unwinding query may have left a matcher or statement behind.
            conn = None;
        }
        if let Some(ref mut c) = conn {
            // Clear the deadline first so the rollback below always completes.
            if c.progress_handler(0, None::<fn() -> bool>).is_err() {
                self.poisoned = true;
            }
            if self.poisoned || c.is_autocommit() == false {
                if !self.poisoned {
                    if c.execute_batch("ROLLBACK").is_err() {
                        conn = None;
                    }
                } else {
                    conn = None;
                }
            }
        }
        self.readers.release_slot(conn);
    }
}

pub fn readers(path: &Path, size: Option<usize>) -> Arc<Readers> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<Readers>>>> = OnceLock::new();
    let reg = REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    });
    let mut map = lock(reg);
    if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
        if let Some(sz) = size {
            existing.resize(sz);
        }
        return existing;
    }
    let group = Arc::new(Readers::new(key.clone(), size.unwrap_or(4)));
    map.insert(key, Arc::downgrade(&group));
    group
}
