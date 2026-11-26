//! The profile store as the app uses it: one DuckDB database per process, opened once, read through a
//! small pool of cloned connections (DuckDB runs them concurrently), with an extra clone per job.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use store::Store;

/// Idle read connections kept for reuse; more are cloned on demand under load. A fresh clone has an
/// empty prepared-statement cache, which costs ~6 ms more on `get_pass_breakdown` (9 statements): the
/// pool must hold a whole UI burst (6 category lanes + breakdown + stats + series ≈ 10 concurrent reads),
/// or every burst re-clones and re-prepares (`examples/read_concurrency`: burst wall 16 → 10 ms).
pub const MAX_IDLE: usize = 16;
/// How long a command waits for the database to finish opening at startup.
const OPEN_WAIT: Duration = Duration::from_secs(60);

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Db {
    /// Connection every other one is cloned from (`Store` is `Send`, not `Sync`).
    base: Mutex<Store>,
    idle: Mutex<Vec<Store>>,
    path: Option<PathBuf>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self, String> {
        let t = Instant::now();
        let mut s = Store::open(path).map_err(|e| format!("Cannot open the profile store {}: {e}", path.display()))?;
        log::info!("store: opened {} in {} ms", path.display(), t.elapsed().as_millis());
        // Imports interrupted by a crash or kill leave traces never flagged complete: remove them.
        // Nothing imports into this database yet (it was just opened), so none of these is in progress.
        match s.delete_incomplete_traces() {
            Ok(ids) if ids.is_empty() => {}
            Ok(ids) => log::warn!("store: deleted {} incomplete trace(s) left by an interrupted import: {ids:?}", ids.len()),
            Err(e) => log::error!("store: could not delete incomplete traces: {e}"),
        }
        Ok(Self { base: Mutex::new(s), idle: Mutex::new(Vec::new()), path: Some(path.to_path_buf()) })
    }

    /// Wrap an already open store (tests: `Store::open_in_memory()`).
    pub fn from_store(store: Store) -> Self {
        Self { base: Mutex::new(store), idle: Mutex::new(Vec::new()), path: None }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// A fresh connection of its own (for a job).
    pub fn connection(&self) -> Result<Store, String> {
        lock(&self.base).try_clone().map_err(|e| format!("store connection: {e}"))
    }

    fn checkout(&self) -> Result<Store, String> {
        match lock(&self.idle).pop() {
            Some(s) => Ok(s),
            None => self.connection(),
        }
    }

    fn checkin(&self, s: Store) {
        let mut idle = lock(&self.idle);
        if idle.len() < MAX_IDLE {
            idle.push(s);
        }
    }

    /// Run a read on a pooled connection.
    pub fn read<R>(&self, f: impl FnOnce(&Store) -> store::Result<R>) -> Result<R, String> {
        let s = self.checkout()?;
        let r = f(&s);
        self.checkin(s);
        r.map_err(|e| e.to_string())
    }

    /// Run a write on a pooled connection.
    pub fn write<R>(&self, f: impl FnOnce(&mut Store) -> store::Result<R>) -> Result<R, String> {
        let mut s = self.checkout()?;
        let r = f(&mut s);
        self.checkin(s);
        r.map_err(|e| e.to_string())
    }
}

enum SlotState {
    Opening,
    Ready(Arc<Db>),
    Failed(String),
}

/// The current database. Opened off the main thread at startup (commands wait for it), replaced when
/// the store path setting changes.
pub struct DbSlot {
    state: Mutex<SlotState>,
    cv: Condvar,
}

impl DbSlot {
    pub fn opening() -> Self {
        Self { state: Mutex::new(SlotState::Opening), cv: Condvar::new() }
    }

    pub fn ready(db: Db) -> Self {
        Self { state: Mutex::new(SlotState::Ready(Arc::new(db))), cv: Condvar::new() }
    }

    pub fn set(&self, r: Result<Db, String>) {
        let mut st = lock(&self.state);
        *st = match r {
            Ok(db) => SlotState::Ready(Arc::new(db)),
            Err(e) => {
                log::error!("{e}");
                SlotState::Failed(e)
            }
        };
        self.cv.notify_all();
    }

    pub fn get(&self) -> Result<Arc<Db>, String> {
        let deadline = Instant::now() + OPEN_WAIT;
        let mut st = lock(&self.state);
        loop {
            match &*st {
                SlotState::Ready(db) => return Ok(Arc::clone(db)),
                SlotState::Failed(e) => return Err(format!("{e} (change the store path in Settings)")),
                SlotState::Opening => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err("The profile store is still opening.".into());
                    }
                    st = self.cv.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
                }
            }
        }
    }

    /// Path of the open database, if one is open.
    pub fn current_path(&self) -> Option<PathBuf> {
        match &*lock(&self.state) {
            SlotState::Ready(db) => db.path().map(Path::to_path_buf),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Reads issued at once run at the same time, each on a connection of its own (no lock around the
    /// store), and the pool keeps every connection of the burst for the next one.
    #[test]
    fn parallel_reads_run_concurrently_and_stay_pooled() {
        let db = Arc::new(Db::from_store(Store::open_in_memory().unwrap()));
        const N: usize = 8;
        let hold = Duration::from_millis(150);
        let (active, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let t = Instant::now();
        let threads: Vec<_> = (0..N)
            .map(|_| {
                let (db, active, peak) = (Arc::clone(&db), Arc::clone(&active), Arc::clone(&peak));
                std::thread::spawn(move || {
                    db.read(|s| {
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(hold);
                        let r = s.list_traces();
                        active.fetch_sub(1, Ordering::SeqCst);
                        r
                    })
                    .unwrap()
                })
            })
            .collect();
        for h in threads {
            h.join().unwrap();
        }
        let elapsed = t.elapsed();
        assert_eq!(peak.load(Ordering::SeqCst), N, "reads did not overlap");
        assert!(elapsed < hold * 3, "{N} parallel reads of {hold:?} took {elapsed:?}");
        assert_eq!(lock(&db.idle).len(), N, "the burst's connections are kept warm");
    }
}
