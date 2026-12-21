//! `state_lock`: an exclusive `flock(2)` on `<run>/state.lock`, re-entrant within the process
//! (`state.state_lock`).
//!
//! The lock is short-held, around every JSONL repair and append and every
//! read-compute-append sequence, so a caller that must read and then append (the event `seq`)
//! takes it first and the append inside re-enters it. Within this process a per-path depth
//! count makes a nested lock neither re-lock nor unlock early; other threads wait for the
//! holder, other processes (Rust or Python) wait on the `flock`.
//!
//! `state_lock_until` waits no later than a deadline, for a caller with a time limit of its
//! own: the guard's hook, which Claude Code gives 10 seconds.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::marker::PhantomData;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;

use crate::error::{Error, Failure, Result};

/// The file name of the state lock inside a run directory.
pub(crate) const STATE_LOCK: &str = "state.lock";

/// This process's hold on one state lock: which thread has it, how deeply, and the file
/// whose `flock` it is.
#[derive(Default)]
struct Held {
    holder: Mutex<Holder>,
    released: Condvar,
}

#[derive(Default)]
struct Holder {
    thread: Option<ThreadId>,
    depth: usize,
    file: Option<File>,
}

/// The hold for each state lock this process has taken, by its real path (Python keys by
/// pid as well, for a forked child; Rust never forks without `exec`).
fn held_for(key: PathBuf) -> Arc<Held> {
    static HELD: OnceLock<Mutex<HashMap<PathBuf, Arc<Held>>>> = OnceLock::new();
    let map = HELD.get_or_init(Mutex::default);
    Arc::clone(locked(map).entry(key).or_default())
}

/// The mutex's contents; nothing panics while holding one, so a poisoned one is still sound.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The held state lock; dropping it releases one level (RAII). It belongs to the thread that
/// took it.
pub struct StateLock {
    held: Arc<Held>,
    /// Not `Send`: the hold is the taking thread's.
    _thread: PhantomData<*const ()>,
}

/// Takes the state lock of `run_dir`, waiting for any other holder.
pub fn state_lock(run_dir: &Path) -> Result<StateLock> {
    try_state_lock(run_dir).map_err(Error::from)
}

/// As `state_lock`, waiting for another holder no later than `deadline`: `None` when the lock
/// is still another's then. A hold this thread has already is re-entered at once.
pub fn state_lock_until(run_dir: &Path, deadline: Instant) -> Result<Option<StateLock>> {
    take(run_dir, Some(deadline)).map_err(Error::from)
}

/// As `state_lock`, with the failure's text kept lossless, for a reader that reports it as
/// data (`status`'s attention lines).
pub fn try_state_lock(run_dir: &Path) -> std::result::Result<StateLock, Failure> {
    loop {
        // With no deadline, `take` returns with the lock or an error.
        if let Some(lock) = take(run_dir, None)? {
            return Ok(lock);
        }
    }
}

/// Takes the state lock of `run_dir`, waiting for any other holder until `deadline`, or for as
/// long as it takes without one: `None` when the deadline came first.
fn take(
    run_dir: &Path,
    deadline: Option<Instant>,
) -> std::result::Result<Option<StateLock>, Failure> {
    let path = run_dir.join(STATE_LOCK);
    let key = fs::canonicalize(run_dir)
        .map_err(|e| Failure::io(&path, e))?
        .join(STATE_LOCK);
    let held = held_for(key);
    let me = thread::current().id();
    {
        let mut holder = locked(&held.holder);
        while holder.thread.is_some_and(|t| t != me) {
            holder = match deadline {
                None => held
                    .released
                    .wait(holder)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(None);
                    }
                    let (holder, _) = held
                        .released
                        .wait_timeout(holder, left)
                        .unwrap_or_else(PoisonError::into_inner);
                    holder
                }
            };
        }
        if holder.thread == Some(me) {
            holder.depth += 1;
            return Ok(Some(StateLock {
                held: Arc::clone(&held),
                _thread: PhantomData,
            }));
        }
        // Reserved: other threads wait while this one waits for the flock.
        holder.thread = Some(me);
    }
    match take_flock(&path, deadline) {
        Ok(Some(file)) => {
            let mut holder = locked(&held.holder);
            holder.file = Some(file);
            holder.depth = 1;
        }
        late_or_failed => {
            locked(&held.holder).thread = None;
            held.released.notify_one();
            return late_or_failed.map(|_| None);
        }
    }
    Ok(Some(StateLock {
        held,
        _thread: PhantomData,
    }))
}

/// How long a wait with a deadline sleeps between two tries of the `flock`.
const FLOCK_POLL: Duration = Duration::from_millis(20);

/// Opens `path` (created `0644`) and takes an exclusive `flock` on it, waiting until
/// `deadline`, or for as long as it takes without one: `None` when the deadline came first.
fn take_flock(
    path: &Path,
    deadline: Option<Instant>,
) -> std::result::Result<Option<File>, Failure> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o644)
        .open(path)
        .map_err(|e| Failure::io(path, e))?;
    let operation = match deadline {
        None => FlockOperation::LockExclusive,
        Some(_) => FlockOperation::NonBlockingLockExclusive,
    };
    loop {
        match (flock(&file, operation), deadline) {
            (Ok(()), _) => return Ok(Some(file)),
            (Err(Errno::INTR), _) => continue,
            // EAGAIN is EWOULDBLOCK on both platforms.
            (Err(Errno::WOULDBLOCK), Some(deadline)) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(None);
                }
                thread::sleep(left.min(FLOCK_POLL));
            }
            (Err(e), _) => return Err(Failure::io(path, e.into())),
        }
    }
}

impl Drop for StateLock {
    fn drop(&mut self) {
        let mut holder = locked(&self.held.holder);
        holder.depth -= 1;
        if holder.depth == 0 {
            if let Some(file) = holder.file.take() {
                // Closing the file releases it as well.
                let _ = flock(&file, FlockOperation::Unlock);
            }
            holder.thread = None;
            drop(holder);
            self.held.released.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::path::Path;

    use rustix::fs::{FlockOperation, flock};

    use super::*;

    /// Whether another open file description could take the lock now.
    fn try_flock(run: &Path) -> bool {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(run.join(STATE_LOCK))
            .unwrap();
        let free = flock(&file, FlockOperation::NonBlockingLockExclusive).is_ok();
        if free {
            flock(&file, FlockOperation::Unlock).unwrap();
        }
        free
    }

    fn run_dir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("run with spaces")
            .tempdir()
            .unwrap()
    }

    #[test]
    fn state_lock_is_reentrant_within_a_process() {
        let tmp = run_dir();
        let run = tmp.path();
        {
            let _outer = state_lock(run).unwrap();
            {
                let _inner = state_lock(run).unwrap();
                assert!(!try_flock(run));
            }
            // Leaving the inner level must not release the lock.
            assert!(!try_flock(run));
        }
        assert!(try_flock(run));
    }

    #[test]
    fn state_lock_released_after_exception() {
        let tmp = run_dir();
        let run = tmp.path();
        let panicked = std::panic::catch_unwind(|| {
            let _held = state_lock(run).unwrap();
            panic!("boom");
        });
        assert!(panicked.is_err());
        assert!(try_flock(run));

        // An early error return releases it too.
        let failing = || -> Result<()> {
            let _held = state_lock(run)?;
            Err(crate::Error::msg("boom"))
        };
        assert!(failing().is_err());
        assert!(try_flock(run));
    }

    #[test]
    fn another_thread_waits_for_the_holder() {
        let tmp = run_dir();
        let run = tmp.path().to_path_buf();
        let held = state_lock(&run).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _lock = state_lock(&run).unwrap();
            tx.send(()).unwrap();
        });
        let early = rx.recv_timeout(std::time::Duration::from_millis(200));
        assert!(early.is_err(), "the other thread took a held lock");
        drop(held);
        rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        waiter.join().unwrap();
    }

    /// Holds the state lock of `run` as another process would, through an open file
    /// description of its own, until the returned file is dropped.
    fn held_elsewhere(run: &Path) -> File {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(run.join(STATE_LOCK))
            .unwrap();
        flock(&file, FlockOperation::NonBlockingLockExclusive).unwrap();
        file
    }

    fn in_ms(ms: u64) -> Instant {
        Instant::now() + std::time::Duration::from_millis(ms)
    }

    #[test]
    fn state_lock_until_takes_a_free_lock_and_re_enters_its_own_at_once() {
        let tmp = run_dir();
        let run = tmp.path();
        {
            let outer = state_lock_until(run, in_ms(1000)).unwrap();
            assert!(outer.is_some());
            assert!(!try_flock(run));
            // A hold of this thread's own is re-entered, even past the deadline.
            let inner = state_lock_until(run, Instant::now()).unwrap();
            assert!(inner.is_some());
            drop(inner);
            assert!(!try_flock(run));
        }
        assert!(try_flock(run));
    }

    #[test]
    fn state_lock_until_gives_up_on_another_process_at_its_deadline_and_waits_out_a_shorter_hold() {
        let tmp = run_dir();
        let run = tmp.path().to_path_buf();
        let hold = held_elsewhere(&run);
        let asked = Instant::now();
        let none = state_lock_until(&run, in_ms(300)).unwrap();
        let waited = asked.elapsed();
        assert!(none.is_none());
        assert!(
            waited >= std::time::Duration::from_millis(300),
            "{waited:?}"
        );
        assert!(waited < std::time::Duration::from_secs(5), "{waited:?}");
        // Nothing of the failed wait is left reserved: another thread can take the lock once
        // the other process lets it go.
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(hold);
        });
        let asked = Instant::now();
        let taken = state_lock_until(&run, in_ms(10_000)).unwrap();
        assert!(taken.is_some());
        assert!(asked.elapsed() >= std::time::Duration::from_millis(150));
        releaser.join().unwrap();
        drop(taken);
        assert!(try_flock(&run));
    }

    #[test]
    fn state_lock_until_gives_up_on_another_thread_at_its_deadline_and_waits_out_a_shorter_hold() {
        let tmp = run_dir();
        let run = tmp.path().to_path_buf();
        let (taken_tx, taken_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let other = {
            let run = run.clone();
            std::thread::spawn(move || {
                let held = state_lock(&run).unwrap();
                taken_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(200));
                drop(held);
            })
        };
        taken_rx.recv().unwrap();
        let asked = Instant::now();
        assert!(state_lock_until(&run, in_ms(300)).unwrap().is_none());
        assert!(asked.elapsed() >= std::time::Duration::from_millis(300));
        go_tx.send(()).unwrap();
        let taken = state_lock_until(&run, in_ms(10_000)).unwrap();
        assert!(taken.is_some());
        other.join().unwrap();
        drop(taken);
        assert!(try_flock(&run));
    }

    #[test]
    fn a_missing_run_dir_names_the_lock_file() {
        let tmp = run_dir();
        let gone = tmp.path().join("nope");
        let err = state_lock(&gone).err().unwrap();
        assert_eq!(
            err.message,
            format!(
                "[Errno 2] No such file or directory: '{}'",
                gone.join(STATE_LOCK).display()
            )
        );
    }
}
