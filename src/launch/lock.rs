//! The run's ownership (`launch.RunLock`): an exclusive `flock(2)` on `run.lock`, which the
//! launcher holds for its own lifetime and passes to nobody (spec 1.10), and `holder.json`,
//! which names the launcher, the supervisor and the launch.
//!
//! A launch is refused while another process holds the flock, and while `holder.json` names
//! a supervisor whose pid still has its recorded start time, which outlives a launcher that
//! was killed, or one the process table cannot tell about (`Presence::Unknown`).
//! An existing malformed holder also refuses a launch; only an absent file is no record.
//! `holder.json` is checked before `run.lock` is opened (so a refusal creates nothing) and
//! again once the flock is held (the authoritative check). The flock is the Python's, on the
//! same file, so a Rust and a Python launcher exclude each other.
//!
//! The operator's acknowledgment (D27) takes the same flock, so it is refused while a launch
//! holds the run and a launch is refused while it acts. It writes no `holder.json`, whose
//! launch nonce the launch history checks: it names itself in `run.lock` instead, for as long
//! as it holds the flock (`mark_acknowledging`), so whoever finds the flock taken is told
//! which process holds it. A record left by an acknowledgment that died is read as no holder:
//! its process is gone, or the pid is another process's now.
//!
//! `holder.json`'s `launch` is a nonce new at each launch. A command of a supervisor's
//! session acts only when `holder.json` names a live supervisor among its ancestors
//! (`recorded_session`, spec 1.6): a `claude` the launcher did not record, or an earlier
//! launch's, gets nothing.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;
use serde::Serialize;
use serde_json::value::RawValue;

use crate::dispatch::caller::py_str_of;
use crate::dispatch::{field, open_lock_file, read_json_object, truthy};
use crate::error::{Error, Result};
use crate::procs::{self, Presence};
use crate::state::{RunPaths, utc_now};
use crate::store::{random_hex, write_json_atomic};
use crate::wire::{PyMap, PyStr};

/// `holder.json` as read: its entries, or none when it is missing or not a JSON object.
pub type Holder = PyMap<Box<RawValue>>;

/// The run lock, held: its open `run.lock` (close-on-exec, as every file Rust opens), and
/// this launch's nonce, which `record_supervisor` writes.
#[derive(Debug)]
pub struct RunLock {
    file: File,
    paths: RunPaths,
    run_id: PyStr,
    launch: String,
    /// Whether `run.lock` names this process as the acknowledgment holding it.
    marked: bool,
}

/// `holder.json`'s entries (`RunLock._holder`): none when it is missing, not UTF-8, not JSON
/// or not an object; any other I/O error is an error.
pub fn read_holder(paths: &RunPaths) -> Result<Holder> {
    Ok(read_json_object(&paths.holder)?.unwrap_or_default())
}

/// The holder used to decide whether a new launch may acquire the run. An absent file is
/// allowed; an existing file that is not a UTF-8 JSON object is a refusal, never absence.
/// Descriptive callers retain `read_holder`'s historical fallback.
fn read_holder_for_acquire(paths: &RunPaths) -> Result<Holder> {
    Ok(existing_holder(paths)?.unwrap_or_default())
}

fn existing_holder(paths: &RunPaths) -> Result<Option<Holder>> {
    let bytes = match std::fs::read(&paths.holder) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A dangling link is an existing record we cannot read.
            return match std::fs::symlink_metadata(&paths.holder) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(Error::io(&paths.holder, e)),
                Ok(_) => Err(Error::io(&paths.holder, e)),
            };
        }
        Err(e) => return Err(Error::io(&paths.holder, e)),
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|_| {
        Error::refused(format!(
            "cannot determine run ownership: {} is not a valid JSON object",
            crate::paths::shown(&paths.holder).display()
        ))
    })
}

/// The launch nonce `holder.json` names, for the launch history's check (D20): `None` when
/// there is no `holder.json` and an invalid empty nonce for any object without a string
/// `launch`, including an empty object. Other malformed records fail as at acquisition.
pub fn holder_launch(paths: &RunPaths) -> Result<Option<String>> {
    Ok(
        existing_holder(paths)?
            .map(|holder| field::<String>(&holder, "launch").unwrap_or_default()),
    )
}

/// `holder`'s `supervisor_pid`, an integer (not a boolean) that is a pid.
pub(crate) fn supervisor_pid(holder: &Holder) -> Option<i32> {
    field::<i64>(holder, "supervisor_pid").and_then(|p| i32::try_from(p).ok())
}

/// Whether `holder` names a supervisor that is still alive (`_supervisor_alive`), gone, or one
/// the process table cannot tell about: an integer `supervisor_pid` (not a boolean) and a
/// string `supervisor_start`, as `procs::presence` judges them. Without either it names no
/// supervisor: `Gone`.
pub fn supervisor_presence(holder: &Holder) -> Presence {
    let start = field::<String>(holder, "supervisor_start");
    procs::presence(supervisor_pid(holder), start.as_deref())
}

/// The random bytes of a launch's nonce, holder.json's `launch`.
const LAUNCH_BYTES: usize = 16;

/// The refusal of a command from a session the launcher did not record for its run.
/// The refusal of a session the launcher didn't record (`recorded_in`).
pub(crate) const NOT_RECORDED: &str = "refused: this session is not the one the launcher recorded for this \
                            run; start the run with the leadhand launch command";

/// The launch the calling process `me` belongs to (spec 1.6, "The session must be the
/// recorded one"): `holder.json`'s `launch`, when the supervisor it names is alive
/// (`supervisor_presence`) and is one of `me`'s ancestors (`procs::ancestors`). Otherwise
/// refused, as `recorded_in` says. A `holder.json` that cannot be read is an error.
pub fn recorded_session(paths: &RunPaths, me: i32) -> Result<String> {
    recorded_holder(paths, me).map(|(launch, _)| launch)
}

/// `recorded_session`, with the `holder.json` it read: for a caller that needs more of it
/// than the launch (the guard's hook: the supervisor's pid, the plugin folder).
pub fn recorded_holder(paths: &RunPaths, me: i32) -> Result<(String, Holder)> {
    let holder = read_holder(paths)?;
    let launch = recorded_in(&holder, supervisor_presence(&holder), || {
        procs::ancestors(me)
    })?;
    Ok((launch, holder))
}

/// `recorded_session` for `holder`, whose supervisor the process table finds `supervisor`, with
/// the caller's ancestors from `chain` (asked only of a live supervisor). Refused, with the
/// "cannot tell" sentence, when the table cannot tell whether the supervisor runs or cannot
/// tell the chain (rulings S1-R22, S1-R23); and as not the session the launcher recorded when
/// no supervisor is named, it is gone, it is not in the chain, or `holder` has no launch nonce
/// (32 lowercase hex digits) for it.
fn recorded_in(
    holder: &Holder,
    supervisor: Presence,
    chain: impl FnOnce() -> Option<Vec<i32>>,
) -> Result<String> {
    let not_recorded = || Error::msg(NOT_RECORDED);
    let cannot_tell = || {
        let unknown = ownership_message(holder, &PyStr::from("unknown"), Presence::Unknown);
        Error::msg(format!("refused: {unknown}"))
    };
    match supervisor {
        Presence::Alive => {}
        Presence::Unknown => return Err(cannot_tell()),
        Presence::Gone => return Err(not_recorded()),
    }
    let Some(chain) = chain() else {
        return Err(cannot_tell());
    };
    if !supervisor_pid(holder).is_some_and(|pid| chain.contains(&pid)) {
        return Err(not_recorded());
    }
    field::<String>(holder, "launch")
        .filter(|launch| is_launch_nonce(launch))
        .ok_or_else(not_recorded)
}

/// A launch nonce as `RunLock::acquire` makes one: 32 lowercase hex digits.
pub(crate) fn is_launch_nonce(text: &str) -> bool {
    text.len() == 2 * LAUNCH_BYTES
        && text
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// The refusal (`OwnershipError`): who holds the run, as `holder.json` names it, by what the
/// process table says of its supervisor (`supervisor_presence`).
pub fn ownership_message(holder: &Holder, run_id: &PyStr, supervisor: Presence) -> String {
    let get = |key: &str| holder.get(&PyStr::from(key)).filter(|raw| truthy(raw));
    let run = get("run_id").map_or_else(|| run_id.lossy().into_owned(), |raw| py_str_of(raw));
    let pid = get("supervisor_pid").map(|raw| py_str_of(raw));
    let named = || {
        pid.clone()
            .or_else(|| get("launcher_pid").map(|raw| py_str_of(raw)))
            .unwrap_or_else(|| "unknown".into())
    };
    match supervisor {
        Presence::Alive => {
            let since = get("started_at").map_or_else(|| "unknown".into(), |raw| py_str_of(raw));
            format!(
                "Run already in progress: supervisor pid {} since {since} (run {run})",
                named()
            )
        }
        Presence::Unknown => format!(
            "cannot tell whether supervisor pid {} is still running (run {run})",
            named()
        ),
        Presence::Gone => match pid {
            Some(pid) => format!(
                "Run already in progress: lock held by another process (supervisor pid {pid} \
                 recorded, not running) (run {run})"
            ),
            None => format!(
                "Run already in progress: lock held by another process (no supervisor \
                 recorded) (run {run})"
            ),
        },
    }
}

/// `holder.json` as the launcher writes it, in the Python's key order.
#[derive(Serialize)]
struct HolderRecord<'a> {
    run_id: &'a PyStr,
    launcher_pid: i32,
    launcher_start: Option<String>,
    supervisor_pid: i32,
    supervisor_start: String,
    started_at: String,
    launch: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugin_dir: Option<PyStr>,
}

impl RunLock {
    /// Locks `run.lock` (`RunLock.acquire`), or refuses with exit 3 (`Error::refused`) when
    /// someone else owns the run, or may: a supervisor the process table cannot tell about
    /// counts as running. The refusal's message is printed as it is, with no `error:` in
    /// front. The launch's nonce is made first, so a failure to make it changes nothing.
    pub fn acquire(paths: &RunPaths, run_id: &PyStr) -> Result<RunLock> {
        Self::acquire_with(paths, run_id, || read_holder_for_acquire(paths))
    }

    /// Both ownership checks use the same reader, including the authoritative check with
    /// the flock held. The reader is supplied so tests can change the file between them.
    fn acquire_with(
        paths: &RunPaths,
        run_id: &PyStr,
        mut read: impl FnMut() -> Result<Holder>,
    ) -> Result<RunLock> {
        let refuse = |holder: &Holder, supervisor: Presence| {
            Error::refused(ownership_message(holder, run_id, supervisor))
        };
        let launch = random_hex(LAUNCH_BYTES)?;
        let holder = read()?;
        let supervisor = supervisor_presence(&holder);
        if supervisor != Presence::Gone {
            return Err(refuse(&holder, supervisor));
        }
        let file = open_lock_file(&paths.lock)?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            // EAGAIN is EWOULDBLOCK on both platforms.
            Err(Errno::WOULDBLOCK | Errno::ACCESS) => {
                let acknowledging = acknowledgment_holding(&file);
                drop(file);
                if let Some(message) = acknowledging {
                    return Err(Error::refused(format!(
                        "{message} (run {})",
                        run_id.lossy()
                    )));
                }
                let holder = read()?;
                return Err(refuse(&holder, supervisor_presence(&holder)));
            }
            Err(e) => return Err(Error::io(&paths.lock, e.into())),
        }
        let lock = RunLock {
            file,
            paths: paths.clone(),
            run_id: run_id.clone(),
            launch,
            marked: false,
        };
        let holder = read()?;
        let supervisor = supervisor_presence(&holder);
        if supervisor != Presence::Gone {
            lock.release();
            return Err(refuse(&holder, supervisor));
        }
        Ok(lock)
    }

    /// Writes `holder.json` (`record_supervisor`): the launcher's pid and start, the
    /// supervisor's, the run ID, when, this launch's nonce, and the plugin directory when the
    /// session loads one. The supervisor `pid` is the launcher's own child, not yet reaped, so
    /// the process table has an entry for it (a zombie's at least): none means the table
    /// cannot be read. Then nothing is written and that is the error, since a supervisor
    /// recorded without its start reads as none at all (ruling S1-R20).
    pub fn record_supervisor(&self, pid: i32, plugin_dir: Option<&Path>) -> Result<()> {
        let Some(supervisor) = crate::sys::proc_info(pid) else {
            return Err(Error::msg(
                "the process table could not be read, so its start time is not known",
            ));
        };
        let me = rustix::process::getpid().as_raw_pid();
        let holder = HolderRecord {
            run_id: &self.run_id,
            launcher_pid: me,
            launcher_start: procs::identify(me).map(|id| id.start),
            supervisor_pid: pid,
            supervisor_start: supervisor.start,
            started_at: utc_now(),
            launch: &self.launch,
            plugin_dir: plugin_dir.map(|dir| PyStr::from_os(dir.as_os_str())),
        };
        write_json_atomic(&self.paths.holder, &holder)
    }

    /// Names this process in `run.lock` as the operator's acknowledgment holding the run (D27),
    /// until the lock is released: its pid, its start time and when. Without the start time
    /// it can't be told from a later process with its pid, so a table that can't give it is
    /// the error, and nothing is written.
    pub fn mark_acknowledging(&mut self) -> Result<()> {
        let me = rustix::process::getpid().as_raw_pid();
        let Some(start) = procs::identify(me).map(|id| id.start) else {
            return Err(Error::msg(
                "the process table could not be read, so this process's start time is not known",
            ));
        };
        let record = AcknowledgingRecord {
            acknowledging_pid: me,
            acknowledging_start: start,
            started_at: utc_now(),
        };
        let text = serde_json::to_vec(&record).map_err(|e| Error::msg(e.to_string()))?;
        self.marked = true;
        self.file
            .set_len(0)
            .and_then(|()| self.file.write_all_at(&text, 0))
            .map_err(|e| Error::io(&self.paths.lock, e))
    }

    /// This launch's nonce: the one `record_supervisor` writes to `holder.json`, and its
    /// `launched` event carries (D20).
    pub fn launch(&self) -> &str {
        &self.launch
    }

    /// `holder.json`'s path.
    pub fn holder_path(&self) -> &Path {
        &self.paths.holder
    }

    /// Unlocks and closes (`release`), whether or not its supervisor still runs.
    /// Dropping the lock releases it as well.
    pub fn release(self) {
        drop(self);
    }
}

impl Drop for RunLock {
    fn drop(&mut self) {
        if self.marked {
            // The record names the holder only while it holds the flock; one left behind is
            // read as no holder anyway, its process gone.
            let _ = self.file.set_len(0);
        }
        // A close-on-exec descriptor can still be duplicated briefly between fork and exec.
        // Explicitly unlock so a duplicate cannot keep the run held.
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}

/// `run.lock`'s record of the acknowledgment holding the run (`mark_acknowledging`).
#[derive(Serialize, serde::Deserialize)]
struct AcknowledgingRecord {
    acknowledging_pid: i32,
    acknowledging_start: String,
    started_at: String,
}

/// Who holds the flock on `file`, when `run.lock` names an acknowledgment whose process is
/// still alive with its recorded start time: the refusal's words. `None` for any other holder,
/// and for a record that can't be read or names a process that is gone or that the process
/// table can't tell about (`holder.json` then says what it can).
fn acknowledgment_holding(file: &File) -> Option<String> {
    let mut bytes = vec![0u8; 4096];
    let n = file.read_at(&mut bytes, 0).ok()?;
    let record: AcknowledgingRecord = serde_json::from_slice(&bytes[..n]).ok()?;
    let pid = record.acknowledging_pid;
    match procs::presence(Some(pid), Some(&record.acknowledging_start)) {
        Presence::Alive => Some(format!(
            "Run already in progress: the operator's acknowledgment holds it, pid {pid} since {}",
            record.started_at
        )),
        Presence::Gone | Presence::Unknown => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::run_paths;

    fn holder(json: &str) -> Holder {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn ownership_messages_name_who_holds_the_run() {
        let id = PyStr::from("abc123");
        let h = holder(
            r#"{"run_id": "r1", "supervisor_pid": 42, "started_at": "2026-11-10T00:00:00.000Z"}"#,
        );
        assert_eq!(
            ownership_message(&h, &id, Presence::Alive),
            "Run already in progress: supervisor pid 42 since 2026-11-10T00:00:00.000Z (run r1)"
        );
        assert_eq!(
            ownership_message(&h, &id, Presence::Gone),
            "Run already in progress: lock held by another process (supervisor pid 42 recorded, \
             not running) (run r1)"
        );
        assert_eq!(
            ownership_message(&h, &id, Presence::Unknown),
            "cannot tell whether supervisor pid 42 is still running (run r1)"
        );
        let empty = Holder::default();
        assert_eq!(
            ownership_message(&empty, &id, Presence::Gone),
            "Run already in progress: lock held by another process (no supervisor recorded) \
             (run abc123)"
        );
        assert_eq!(
            ownership_message(&holder(r#"{"launcher_pid": 7}"#), &id, Presence::Alive),
            "Run already in progress: supervisor pid 7 since unknown (run abc123)"
        );
    }

    #[test]
    fn a_recorded_supervisor_is_alive_only_with_its_start_time() {
        let me = rustix::process::getpid().as_raw_pid();
        let start = procs::identify(me).unwrap().start;
        let presence = |json: String| supervisor_presence(&holder(&json));
        assert_eq!(
            presence(format!(
                r#"{{"supervisor_pid": {me}, "supervisor_start": "{start}"}}"#
            )),
            Presence::Alive
        );
        assert_eq!(
            presence(format!(
                r#"{{"supervisor_pid": {me}, "supervisor_start": "other"}}"#
            )),
            Presence::Gone
        );
        // Not an integer, or no start string: no supervisor (a bool is not a pid).
        for json in [
            format!(r#"{{"supervisor_pid": "{me}", "supervisor_start": "{start}"}}"#),
            format!(r#"{{"supervisor_pid": true, "supervisor_start": "{start}"}}"#),
            format!(r#"{{"supervisor_pid": {me}}}"#),
        ] {
            assert_eq!(presence(json.clone()), Presence::Gone, "{json}");
        }
    }

    #[test]
    fn the_lock_excludes_a_second_owner_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let paths = run_paths(dir.path());
        let id = PyStr::from("abc123");
        let lock = RunLock::acquire(&paths, &id).unwrap();
        let busy = RunLock::acquire(&paths, &id).unwrap_err();
        assert_eq!(busy.exit, 3);
        assert!(busy.message.contains("no supervisor recorded"), "{busy}");
        lock.record_supervisor(rustix::process::getpid().as_raw_pid(), None)
            .unwrap();
        // holder.json now names a live supervisor (this process): refused even once the
        // flock is free.
        lock.release();
        let refused = RunLock::acquire(&paths, &id).unwrap_err();
        assert!(refused.message.contains(" since "), "{refused}");
        std::fs::remove_file(&paths.holder).unwrap();
        RunLock::acquire(&paths, &id).unwrap().release();
    }

    /// Review focus 5: an acknowledgment holding the run is named to whoever finds the flock
    /// taken, by its pid; its record names no holder once it is released, nor when its process
    /// is gone, and `holder.json` is never written.
    #[test]
    fn an_acknowledgment_holding_the_run_is_named_to_whoever_finds_it_taken() {
        let dir = tempfile::tempdir().unwrap();
        let paths = run_paths(dir.path());
        let id = PyStr::from("abc123");
        let mut lock = RunLock::acquire(&paths, &id).unwrap();
        lock.mark_acknowledging().unwrap();
        let busy = RunLock::acquire(&paths, &id).unwrap_err();
        assert_eq!(busy.exit, 3);
        let me = rustix::process::getpid().as_raw_pid();
        assert!(
            busy.message.starts_with(&format!(
                "Run already in progress: the operator's acknowledgment holds it, pid {me} since "
            )) && busy.message.ends_with(" (run abc123)"),
            "{busy}"
        );
        assert!(!paths.holder.exists());
        lock.release();
        assert_eq!(std::fs::read(&paths.lock).unwrap(), b"");
        // A record an acknowledgment that died left behind: its process is gone.
        let other = crate::sys::tests::sleeper(false);
        let start = procs::identify(other.pid()).unwrap().start;
        std::fs::write(
            &paths.lock,
            format!(
                r#"{{"acknowledging_pid": {}, "acknowledging_start": "{start}", "started_at": "t"}}"#,
                other.pid()
            ),
        )
        .unwrap();
        let file = open_lock_file(&paths.lock).unwrap();
        assert!(acknowledgment_holding(&file).is_some());
        drop(other);
        assert_eq!(acknowledgment_holding(&file), None);
        // The flock alone, held by another process's open file: no supervisor recorded.
        flock(&file, FlockOperation::NonBlockingLockExclusive).unwrap();
        let busy = RunLock::acquire(&paths, &id).unwrap_err();
        assert!(busy.message.contains("no supervisor recorded"), "{busy}");
    }

    #[test]
    fn dropping_the_lock_unlocks_its_open_file_description() {
        let dir = tempfile::tempdir().unwrap();
        let paths = run_paths(dir.path());
        let lock = RunLock::acquire(&paths, &PyStr::from("abc123")).unwrap();
        let duplicate = lock.file.try_clone().unwrap();
        drop(lock);
        let file = open_lock_file(&paths.lock).unwrap();
        flock(&file, FlockOperation::NonBlockingLockExclusive).unwrap();
        drop(duplicate);
    }

    /// 32 lowercase hex digits.
    fn is_nonce(text: &str) -> bool {
        text.len() == 32
            && text
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    }

    #[test]
    fn holder_json_has_a_new_launch_nonce_each_launch() {
        let dir = tempfile::tempdir().unwrap();
        let paths = run_paths(dir.path());
        let id = PyStr::from("abc123");
        let mut launches = Vec::new();
        for _ in 0..2 {
            // Each launch's supervisor exits before the next launch, which it would refuse.
            let supervisor = crate::sys::tests::sleeper(false);
            let lock = RunLock::acquire(&paths, &id).unwrap();
            lock.record_supervisor(supervisor.pid(), None).unwrap();
            let holder = read_holder(&paths).unwrap();
            lock.release();
            drop(supervisor);
            let launch = field::<String>(&holder, "launch");
            assert!(launch.as_deref().is_some_and(is_nonce), "{launch:?}");
            launches.push(launch);
        }
        assert_ne!(launches[0], launches[1]);
    }

    #[test]
    fn the_holders_launch_is_none_absent_and_never_none_when_malformed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = run_paths(dir.path());
        assert_eq!(holder_launch(&paths), Ok(None));
        let launch = "0123456789abcdef0123456789abcdef";
        std::fs::write(&paths.holder, format!(r#"{{"launch": "{launch}"}}"#)).unwrap();
        assert_eq!(holder_launch(&paths), Ok(Some(launch.to_string())));
        // Entries, but no string nonce: one no launch carries.
        for json in [r#"{"supervisor_pid": 42}"#, r#"{"launch": 7}"#] {
            std::fs::write(&paths.holder, json).unwrap();
            assert_eq!(holder_launch(&paths), Ok(Some(String::new())), "{json}");
        }
        for bytes in [b"{\"launch\":".as_slice(), b"[]", b"\xff"] {
            std::fs::write(&paths.holder, bytes).unwrap();
            assert!(holder_launch(&paths).is_err(), "{bytes:?}");
        }
    }

    #[test]
    fn a_holder_corrupted_between_the_two_acquisition_checks_is_refused() {
        for bytes in [b"{\"supervisor_pid\":".as_slice(), b"[]", b"\xff"] {
            let dir = tempfile::tempdir().unwrap();
            let paths = run_paths(dir.path());
            std::fs::write(&paths.holder, "{}").unwrap();
            let mut reads = 0;
            let result = RunLock::acquire_with(&paths, &PyStr::from("r1"), || {
                reads += 1;
                if reads == 2 {
                    std::fs::write(&paths.holder, bytes).unwrap();
                }
                read_holder_for_acquire(&paths)
            });
            let error = result.unwrap_err();
            assert_eq!(error.exit, 3);
            assert_eq!(reads, 2);
            assert_eq!(std::fs::read(&paths.holder).unwrap(), bytes);
            let file = open_lock_file(&paths.lock).unwrap();
            flock(&file, FlockOperation::NonBlockingLockExclusive).unwrap();
            // Public descriptive callers retain their historical empty-object fallback.
            assert!(read_holder(&paths).unwrap().0.is_empty());
        }
    }

    #[test]
    fn a_session_is_the_recorded_one_only_under_a_live_supervisor_that_is_its_ancestor() {
        let launch = "0123456789abcdef0123456789abcdef";
        let h = holder(&format!(
            r#"{{"run_id": "r1", "supervisor_pid": 42, "supervisor_start": "s", "launch": "{launch}"}}"#
        ));
        let refusal = |r: Result<String>| {
            let e = r.unwrap_err();
            assert_eq!(e.exit, 1, "{e}");
            e.message
        };
        let cannot_tell =
            "refused: cannot tell whether supervisor pid 42 is still running (run r1)";
        let not_asked =
            || -> Option<Vec<i32>> { panic!("the chain is asked of a live supervisor only") };
        // A live supervisor among the caller's ancestors: its launch.
        let alive = |chain: Option<Vec<i32>>| recorded_in(&h, Presence::Alive, || chain);
        assert_eq!(alive(Some(vec![7, 42, 1])), Ok(launch.to_string()));
        // Not among them: another session, or one the launcher never recorded.
        assert_eq!(refusal(alive(Some(vec![7, 1]))), NOT_RECORDED);
        assert_eq!(refusal(alive(Some(Vec::new()))), NOT_RECORDED);
        // A chain the table cannot tell (ruling S1-R22).
        assert_eq!(refusal(alive(None)), cannot_tell);
        // A supervisor that is gone, or one the table cannot tell about.
        assert_eq!(
            refusal(recorded_in(&h, Presence::Gone, not_asked)),
            NOT_RECORDED
        );
        assert_eq!(
            refusal(recorded_in(&h, Presence::Unknown, not_asked)),
            cannot_tell
        );
        // No holder.json, or one that names no supervisor.
        assert_eq!(
            refusal(recorded_in(&Holder::default(), Presence::Gone, not_asked)),
            NOT_RECORDED
        );
        // No launch nonce, or one that is not 32 lowercase hex digits: not this launcher's.
        for nonce in [
            None,
            Some("null".to_string()),
            Some("7".to_string()),
            Some(r#""""#.to_string()),
            Some(format!(r#""{}""#, launch.to_uppercase())),
            Some(format!(r#""{}""#, &launch[1..])),
            Some(format!(r#""{launch}0""#)),
        ] {
            let mut json = r#"{"supervisor_pid": 42, "supervisor_start": "s""#.to_string();
            if let Some(nonce) = &nonce {
                json += &format!(r#", "launch": {nonce}"#);
            }
            json.push('}');
            let h = holder(&json);
            let r = recorded_in(&h, Presence::Alive, || Some(vec![42]));
            assert_eq!(refusal(r), NOT_RECORDED, "{json}");
        }
    }

    #[test]
    fn a_session_is_told_by_the_process_table() {
        let dir = tempfile::tempdir().unwrap();
        let paths = run_paths(dir.path());
        let me = rustix::process::getpid().as_raw_pid();
        let parent = rustix::process::getppid().unwrap().as_raw_pid();
        let child = crate::sys::tests::sleeper(false);
        let launch = "0123456789abcdef0123456789abcdef";
        let record = |pid: i32| {
            let start = procs::identify(pid).unwrap().start;
            let json = format!(
                r#"{{"run_id": "r1", "supervisor_pid": {pid}, "supervisor_start": "{start}", "launch": "{launch}"}}"#
            );
            std::fs::write(&paths.holder, json).unwrap();
            recorded_session(&paths, me)
        };
        // This process's parent is one of its ancestors.
        assert_eq!(record(parent), Ok(launch.to_string()));
        // This process itself is not one of its own ancestors, nor is its child.
        for pid in [me, child.pid()] {
            assert_eq!(record(pid).unwrap_err().message, NOT_RECORDED, "pid {pid}");
        }
        std::fs::remove_file(&paths.holder).unwrap();
        assert_eq!(
            recorded_session(&paths, me).unwrap_err().message,
            NOT_RECORDED
        );
    }
}
