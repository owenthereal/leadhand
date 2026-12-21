//! Who owns a dispatch (`dispatch._owner_lock`, `_runner_locked`, `_live`, `_starting_runner`,
//! `_runner_alive`, `runner_alive`, `_runner_target`, `_beat`, `_owner_state`, `runner_state`,
//! `_supersede`, `_spawn_runner`).
//!
//! Every ownership decision (look at the folder, then cancel, supersede or spawn), every
//! cancel, and every look's record of what its tag sweep refused runs under the worker
//! folder's `owner.lock`, held only for that step, never while waiting for a runner to finish.
//! A runner holds `runner.lock` for its whole life: a held lock means a live runner, whatever
//! its recorded pid says. A runner is judged gone only from its lock and the start times
//! recorded for it; a process that is not in the table counts as gone there, as in the Python,
//! but never while it holds `runner.lock`. One the process table cannot tell about
//! (`Presence::Unknown`) is never gone: a spawned runner is still starting, a recorded process
//! keeps a dispatch orphaned, never dead, and a stop never confirms it stopped. It is never a
//! signal target either (`runner_target`).

use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use rustix::fs::FlockOperation;
use serde::Serialize;
use serde_json::value::RawValue;

use super::caller::py_name;
use super::runner::POLL;
use super::tracker::Tracker;
use super::{
    CANCEL, HEARTBEAT, LAST, PROCS, RAW, RESULT, RUNNER, RUNNER_LOCK, STDERR, STOPPING, STREAM,
    SUPERSEDED, StoppedProc, field, load_result, open_lock_file, proc_record, proc_record_in,
    read_json_object, wall_now,
};
use crate::error::{Error, Result};
use crate::procs::ProcId;
use crate::store::write_json_atomic;
use crate::sys::detach_session;

/// A live runner whose heartbeat is older than this many seconds is looked at again before
/// it counts as hung.
pub const HEARTBEAT_STALE: f64 = 60.0;
/// How long a stale heartbeat must stay unchanged before the runner counts as hung.
pub const HUNG_RECHECK: Duration = Duration::from_secs(5);
/// A spawned runner that has not written `runner.json` yet counts as starting this long.
pub const SPAWN_GRACE: f64 = 60.0;
/// How often a held `owner.lock` is tried again.
const OWNER_LOCK_RETRY: Duration = Duration::from_millis(50);

/// The pid and start time of the runner `dispatch` spawned, and when.
pub const SPAWN: &str = "spawn.json";
/// Held around each ownership decision and each cancel.
pub const OWNER_LOCK: &str = "owner.lock";
/// The runner's own output.
pub const RUNNER_OUT: &str = "runner.out";
pub const RUNNER_ERR: &str = "runner.err";
/// The runner's commit intent (R39).
pub const COMMIT_INTENT: &str = "commit.json";
/// The files of one generation, moved to `superseded/<n>/` when it is replaced.
pub const GENERATION_FILES: [&str; 14] = [
    SPAWN,
    RUNNER,
    HEARTBEAT,
    PROCS,
    STREAM,
    STDERR,
    LAST,
    RAW,
    CANCEL,
    STOPPING,
    RESULT,
    COMMIT_INTENT,
    RUNNER_OUT,
    RUNNER_ERR,
];

/// `spawn.json`, in the Python's key order.
#[derive(Serialize)]
struct SpawnRecord {
    pid: i32,
    start: Option<String>,
    at: f64,
}

// --------------------------------------------------------------------------
// The locks

/// `owner.lock`, held while this lives.
pub struct OwnerLock {
    _file: File,
}

/// `_owner_lock`: takes the worker folder's `owner.lock`, waiting for it; with a deadline, an
/// error once it passes.
pub fn owner_lock(wd: &Path, deadline: Option<Instant>) -> Result<OwnerLock> {
    let path = wd.join(OWNER_LOCK);
    let file = open_lock_file(&path)?;
    loop {
        match rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(OwnerLock { _file: file }),
            Err(e) if e == rustix::io::Errno::WOULDBLOCK => {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    return Err(Error::msg(format!(
                        "another leadhand process is handling {}",
                        py_name(wd).to_string_lossy()
                    )));
                }
                thread::sleep(OWNER_LOCK_RETRY);
            }
            Err(e) => return Err(Error::io(&path, e.into())),
        }
    }
}

/// `_runner_locked`: whether a runner holds `runner.lock` (a probe holds it for an instant).
fn runner_locked(wd: &Path) -> Result<bool> {
    let path = wd.join(RUNNER_LOCK);
    let file = match OpenOptions::new().read(true).write(true).open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(Error::io(&path, e)),
    };
    match rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {
            rustix::fs::flock(&file, FlockOperation::Unlock)
                .map_err(|e| Error::io(&path, e.into()))?;
            Ok(false)
        }
        Err(e) if e == rustix::io::Errno::WOULDBLOCK => Ok(true),
        Err(e) => Err(Error::io(&path, e.into())),
    }
}

// --------------------------------------------------------------------------
// Who is alive

/// `_live`: the record's process (`proc_record`), while its pid still has the recorded start
/// time: a signal target.
fn live(rec: Option<StoppedProc>) -> Option<ProcId> {
    rec.filter(StoppedProc::alive).and_then(|rec| rec.id())
}

/// `_starting_runner`: a spawned runner that has not written `runner.json` yet, alive or one
/// the process table cannot tell about, and when it was spawned (`spawn.json`'s `at`, 0 when
/// it names none).
fn starting_runner(wd: &Path) -> Result<Option<(ProcId, f64)>> {
    if wd.join(RUNNER).exists() {
        return Ok(None);
    }
    let Some(spawn) = read_json_object(&wd.join(SPAWN))? else {
        return Ok(None);
    };
    let starting = proc_record_in(&spawn).filter(StoppedProc::not_gone);
    let Some(id) = starting.and_then(|rec| rec.id()) else {
        return Ok(None);
    };
    let at = field::<f64>(&spawn, "at").unwrap_or(0.0);
    Ok(Some((id, at)))
}

/// `_runner_alive`: a runner holds `runner.lock`, or was just spawned.
pub(crate) fn runner_alive_in(wd: &Path) -> Result<bool> {
    Ok(runner_locked(wd)? || starting_runner(wd)?.is_some())
}

/// `runner_alive`: whether a runner owns the dispatch now (it holds `runner.lock`, or was just
/// spawned).
pub fn runner_alive(worker_dir: &Path) -> Result<bool> {
    Ok(worker_dir.is_dir() && runner_alive_in(worker_dir)?)
}

/// `_runner_target`: the runner as a signal target, only while its pid and start time match:
/// `runner.json`'s record when there is one, else `spawn.json`'s.
pub(crate) fn runner_target(wd: &Path) -> Result<Option<ProcId>> {
    if let Some(runner) = read_json_object(&wd.join(RUNNER))? {
        let rec = field::<Box<RawValue>>(&runner, "runner").and_then(|raw| proc_record(&raw));
        return Ok(live(rec));
    }
    Ok(live(
        read_json_object(&wd.join(SPAWN))?.and_then(|spawn| proc_record_in(&spawn)),
    ))
}

fn mtime(path: &Path) -> Option<f64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(e) => -e.duration().as_secs_f64(),
    })
}

/// `_beat`: the heartbeat's time, else `runner.json`'s, else `spawn.json`'s, else 0.
pub(crate) fn beat(wd: &Path) -> f64 {
    [HEARTBEAT, RUNNER, SPAWN]
        .iter()
        .filter_map(|name| mtime(&wd.join(name)))
        .find(|t| *t != 0.0)
        .unwrap_or(0.0)
}

/// Who owns a dispatch (`_owner_state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerState {
    Running,
    /// A live runner whose heartbeat is old: `dispatch` looks again before calling it hung.
    Stale,
    /// The runner is gone and a recorded process is alive, or the table cannot tell.
    Orphaned,
    /// The runner and every recorded process are gone.
    Dead,
    /// No runner was ever recorded.
    None,
}

/// How long a look that holds no `owner.lock` waits for it to record its tag sweep's refusals:
/// a state query must not hang on another leadhand process's 30-second cancel. Shorter in this
/// crate's unit tests.
#[cfg(not(test))]
const OBSERVE_LOCK_WAIT: Duration = Duration::from_secs(2);
#[cfg(test)]
const OBSERVE_LOCK_WAIT: Duration = Duration::from_millis(300);

/// A look's record (`Tracker::record_refusals`) for a caller that holds no `owner.lock`: under
/// the lock taken for the record alone and released with it, waited for at most
/// `OBSERVE_LOCK_WAIT`. A lock still busy then means another leadhand process is handling the
/// dispatch, and makes its own record: this look writes nothing, and that is no error; nor is
/// a lock that cannot be taken at all. When `procs.json` already holds what the look refused,
/// the lock is not taken.
fn record_refusals_unlocked(wd: &Path, tracker: &Tracker) {
    if !tracker.has_refusals_to_record() {
        return;
    }
    if let Ok(owner) = owner_lock(wd, Some(Instant::now() + OBSERVE_LOCK_WAIT)) {
        tracker.record_refusals(&owner);
    }
}

/// `_owner_state`. Its tag sweep only looks: what it refused is recorded under `owner.lock`,
/// with the caller's guard `owner` when the caller holds it (as `dispatch` does: a second lock
/// from the same process would wait on itself), else with the lock taken for the record alone
/// (`record_refusals_unlocked`).
pub fn owner_state(wd: &Path, owner: Option<&OwnerLock>) -> Result<OwnerState> {
    let now = wall_now();
    if runner_locked(wd)? {
        return Ok(if now - beat(wd) > HEARTBEAT_STALE {
            OwnerState::Stale
        } else {
            OwnerState::Running
        });
    }
    if let Some((_, at)) = starting_runner(wd)? {
        return Ok(if now - at < SPAWN_GRACE {
            OwnerState::Running
        } else {
            OwnerState::Stale
        });
    }
    if !wd.join(RUNNER).exists() {
        return Ok(OwnerState::None);
    }
    let mut tracker = Tracker::load(wd)?;
    tracker.find_tagged();
    match owner {
        Some(owner) => tracker.record_refusals(owner),
        None => record_refusals_unlocked(wd, &tracker),
    }
    Ok(if tracker.alive().is_empty() && !tracker.unconfirmed() {
        OwnerState::Dead
    } else {
        OwnerState::Orphaned
    })
}

/// What a stop says when it could not confirm anything stopped and has no process to name:
/// the tag sweep, or a walk of Codex's tree, could not read the process table.
pub(crate) fn unconfirmed_stop(wd: &Path) -> Error {
    Error::msg(format!(
        "nothing {} left can be confirmed stopped: the process table could not be read",
        py_name(wd).to_string_lossy()
    ))
}

/// A dispatch's runner, for recovery after a relaunch (`runner_state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunnerState {
    /// `result.json` is there.
    Finished,
    Running,
    /// Alive, with a heartbeat that stayed stale.
    Hung,
    Orphaned,
    Dead,
    /// No runner was ever recorded.
    None,
}

impl RunnerState {
    /// The Python's name for the state, as `reconciled{runner}` records it.
    pub fn as_str(self) -> &'static str {
        match self {
            RunnerState::Finished => "finished",
            RunnerState::Running => "running",
            RunnerState::Hung => "hung",
            RunnerState::Orphaned => "orphaned",
            RunnerState::Dead => "dead",
            RunnerState::None => "none",
        }
    }
}

/// `stop_strays`: stops the recorded Codex processes of a dispatch whose runner is gone (a
/// SIGKILLed runner leaves Codex's tool and helper processes under init, P14). What is still
/// alive after `timeout`, empty when everything is stopped. A live runner is left alone: it
/// stops its own. Its first tag sweep only looks, and records what it refused as
/// `owner_state`'s does, under `owner.lock` taken for the record alone: so a sweep that
/// refuses everything it finds leaves its record too. The lock is released before the stop.
/// An error when the stop ends `unconfirmed` with no process to name (`unconfirmed_stop`).
pub fn stop_strays(worker_dir: &Path, timeout: Duration) -> Result<Vec<StoppedProc>> {
    let wd = worker_dir;
    if !wd.join(RUNNER).exists() || runner_alive_in(wd)? {
        return Ok(Vec::new());
    }
    let mut tracker = Tracker::load(wd)?;
    tracker.find_tagged();
    record_refusals_unlocked(wd, &tracker);
    if tracker.alive().is_empty() && !tracker.unconfirmed() {
        return Ok(Vec::new());
    }
    let deadline = Instant::now() + timeout;
    let left = super::tracker::stop(&mut tracker, Some(deadline));
    if left.is_empty() && tracker.unconfirmed() {
        return Err(unconfirmed_stop(wd));
    }
    Ok(left)
}

/// `runner_state`: a live runner whose heartbeat is stale is looked at again for `recheck`
/// (default `HUNG_RECHECK`) before it counts as hung: after a laptop sleep the runner
/// refreshes it as soon as it runs again. Each look takes `owner.lock` for its record alone,
/// so the wait between them holds no lock.
pub fn runner_state(worker_dir: &Path, recheck: Option<Duration>) -> Result<RunnerState> {
    let wd = worker_dir;
    if load_result(wd)?.is_some() {
        return Ok(RunnerState::Finished);
    }
    if !wd.is_dir() {
        return Ok(RunnerState::None);
    }
    let of = |state| match state {
        OwnerState::Running => RunnerState::Running,
        OwnerState::Stale => RunnerState::Hung,
        OwnerState::Orphaned => RunnerState::Orphaned,
        OwnerState::Dead => RunnerState::Dead,
        OwnerState::None => RunnerState::None,
    };
    let mut state = of(owner_state(wd, None)?);
    if state == RunnerState::Hung {
        let (seen, until) = (beat(wd), Instant::now() + recheck.unwrap_or(HUNG_RECHECK));
        while Instant::now() < until {
            if load_result(wd)?.is_some() {
                return Ok(RunnerState::Finished);
            }
            if beat(wd) != seen {
                return Ok(RunnerState::Running);
            }
            thread::sleep(POLL);
        }
        state = of(owner_state(wd, None)?);
    }
    if load_result(wd)?.is_some() {
        return Ok(RunnerState::Finished);
    }
    Ok(state)
}

// --------------------------------------------------------------------------
// Replacing a runner, and spawning one

/// `_supersede`: moves the generation's files to `superseded/<n>/`, `n` its generation (one
/// more than the generations already there when it names none), the next free number if that
/// one is taken.
pub fn supersede(wd: &Path) -> Result<()> {
    let runner = read_json_object(&wd.join(RUNNER))?.unwrap_or_default();
    let superseded = wd.join(SUPERSEDED);
    if let Err(e) = fs::create_dir(&superseded)
        && !(e.kind() == ErrorKind::AlreadyExists && superseded.is_dir())
    {
        return Err(Error::io(&superseded, e));
    }
    let named = field::<i64>(&runner, "generation").filter(|n| *n != 0);
    let mut n = match named {
        Some(n) => n,
        None => {
            let entries = fs::read_dir(&superseded).map_err(|e| Error::io(&superseded, e))?;
            1 + i64::try_from(entries.count()).unwrap_or(i64::MAX - 1)
        }
    };
    let mut dest = superseded.join(n.to_string());
    while dest.exists() {
        n += 1;
        dest = superseded.join(n.to_string());
    }
    fs::create_dir(&dest).map_err(|e| Error::io(&dest, e))?;
    for name in GENERATION_FILES {
        match fs::rename(wd.join(name), dest.join(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io(&wd.join(name), e)),
        }
    }
    Ok(())
}

/// `_spawn_runner`: `dispatch-runner <wd>` (this CLI, as `testing::self_path` names it), in a
/// new session, in the worker folder, with stdin from `/dev/null` and its output appended to
/// `runner.out` and `runner.err`; and `spawn.json`. Nothing else this process holds reaches it
/// (`Popen(close_fds=True)`): the spawn itself first marks every inherited descriptor
/// close-on-exec, whoever calls it.
pub fn spawn_runner(wd: &Path) -> Result<Child> {
    let program = crate::testing::self_path();
    let mut cmd = Command::new(&program);
    cmd.arg("dispatch-runner")
        .arg(crate::paths::worker_argument(wd).as_ref());
    spawn_detached(wd, cmd)
}

/// `cmd` started as the runner is, and recorded in `spawn.json`; an error, the process stopped
/// and nothing recorded, when its start time cannot be read.
fn spawn_detached(wd: &Path, mut cmd: Command) -> Result<Child> {
    crate::sys::keep_inherited_fds_from_children()
        .map_err(|e| Error::msg(format!("cannot list this process's descriptors: {e}")))?;
    let append = |name: &str| -> Result<File> {
        let path = wd.join(name);
        OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
            .map_err(|e| Error::io(&path, e))
    };
    let (out, err) = (append(RUNNER_OUT)?, append(RUNNER_ERR)?);
    cmd.current_dir(wd)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    detach_session(&mut cmd);
    let program = PathBuf::from(cmd.get_program());
    let mut child = cmd.spawn().map_err(|e| Error::io(&program, e))?;
    let pid = i32::try_from(child.id()).unwrap_or(i32::MAX);
    // Our own unreaped child is in the table (a zombie at least), so no entry means the table
    // cannot be read. A record without a start would later read as gone (ruling S1-R20): stop
    // it through the handle instead, whose pid cannot have been reused, and say why.
    let Some(info) = crate::sys::proc_info(pid) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Error::msg(format!(
            "cannot record {} (pid {pid}), which was stopped: the process table could not be \
             read, so its start time is not known",
            program.display()
        )));
    };
    let record = SpawnRecord {
        pid,
        start: Some(info.start),
        at: wall_now(),
    };
    write_json_atomic(&wd.join(SPAWN), &record)?;
    Ok(child)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::process::ExitStatusExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rustix::process::Signal;

    use super::*;
    use crate::procs;

    /// A process this test started, in its own session: killed (its whole group) and reaped
    /// when the test ends, pass or fail.
    struct Kid(Child);

    impl Drop for Kid {
        fn drop(&mut self) {
            if let Ok(None) = self.0.try_wait()
                && let Some(id) = procs::identify(self.pid())
            {
                procs::signal_group_if_same(&id, self.pid(), Signal::KILL);
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl Kid {
        fn pid(&self) -> i32 {
            i32::try_from(self.0.id()).unwrap()
        }

        /// `{pid, pgid, start}`, as the process table shows it.
        fn record(&self) -> String {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(info) = crate::sys::proc_info(self.pid()) {
                    return format!(
                        "{{\"pid\": {}, \"pgid\": {}, \"start\": \"{}\"}}",
                        info.pid, info.pgid, info.start
                    );
                }
                assert!(Instant::now() < deadline, "no process record");
                thread::sleep(Duration::from_millis(20));
            }
        }

        /// Its start time, as the process table shows it.
        fn start(&self) -> String {
            procs::identify(self.pid())
                .expect("the process is alive")
                .start
        }

        fn running(&mut self) -> bool {
            self.0.try_wait().unwrap().is_none()
        }

        /// Whether it ends (and is reaped) within 10 s.
        fn ends(&mut self) -> bool {
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.running() {
                if Instant::now() >= deadline {
                    return false;
                }
                thread::sleep(Duration::from_millis(20));
            }
            true
        }

        fn kill(mut self) {
            if let Some(id) = procs::identify(self.pid()) {
                procs::signal_group_if_same(&id, self.pid(), Signal::KILL);
            }
            let status = self.0.wait().unwrap();
            assert!(status.signal().is_some() || status.code().is_some());
        }
    }

    /// `cmd` started in a session of its own, its stdout a pipe.
    fn spawn_kid(mut cmd: Command) -> Kid {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        detach_session(&mut cmd);
        Kid(cmd.spawn().unwrap())
    }

    /// `sleep 120`, in a session of its own.
    fn sleeper() -> Kid {
        let mut cmd = Command::new("sleep");
        cmd.arg("120");
        spawn_kid(cmd)
    }

    /// A process whose environment a sweep reads: this test binary as `procs::tests::
    /// waiting_child` (the process table shows its environment on macOS too, unlike a platform
    /// binary's such as `/bin/sleep`), in a session of its own, waiting for its stdin, held open
    /// here, to close. It carries the dispatch tag `tag`, or with `None` no tag variable at all
    /// (not even one this test inherited, as inside a dispatch). Returned once it has printed:
    /// it runs then, past its `exec`, so a sweep sees its environment.
    fn waiting_kid(tag: Option<&str>) -> Kid {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["procs::tests::waiting_child", "--exact", "--test-threads=1"])
            .env(procs::tests::WAITING, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        match tag {
            Some(tag) => cmd.env(super::super::TAG_VAR, tag),
            None => cmd.env_remove(super::super::TAG_VAR),
        };
        detach_session(&mut cmd);
        let mut kid = Kid(cmd.spawn().unwrap());
        let mut line = String::new();
        let read = BufReader::new(kid.0.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert!(read > 0, "the waiting child ended before it ran");
        kid
    }

    /// The lock file `lock_holder_child` takes; unset in an ordinary run.
    const LOCK_HOLDER: &str = "LEADHAND_OWN_TEST_LOCK_HOLDER";

    /// Not a test of its own: the process `holding_runner_lock` starts (this test binary,
    /// running this test alone). It opens the file it was given (created if missing), takes an
    /// exclusive `flock` on it, says so and sleeps. Does nothing in an ordinary run.
    #[test]
    fn lock_holder_child() {
        let Some(lock) = std::env::var_os(LOCK_HOLDER) else {
            return;
        };
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock)
            .unwrap();
        rustix::fs::flock(&file, FlockOperation::LockExclusive).unwrap();
        // On a line of its own: libtest has printed `test <name> ... ` without a newline.
        println!("\nlocked");
        thread::sleep(Duration::from_secs(120));
    }

    /// A process holding `runner.lock`, once it holds it: this test binary again, in a
    /// session of its own.
    fn holding_runner_lock(wd: &Path) -> Kid {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "dispatch::own::tests::lock_holder_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(LOCK_HOLDER, wd.join(RUNNER_LOCK));
        let mut kid = spawn_kid(cmd);
        let mut stdout = BufReader::new(kid.0.stdout.as_mut().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            if stdout.read_line(&mut line).unwrap() == 0 || line.trim() == "locked" {
                break;
            }
        }
        assert_eq!(line.trim(), "locked");
        kid
    }

    fn worker_dir() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::Builder::new()
            .prefix("lh runner ")
            .tempdir()
            .unwrap();
        let wd = tmp.path().join("worker dir");
        fs::create_dir(&wd).unwrap();
        (tmp, wd)
    }

    /// A dispatch tag for one of the tests of the second proof of ownership,
    /// `own-guard-<test>-<this pid>-<n>:d1:1`: each such test names its own `<test>`, so no two
    /// tests, here or elsewhere, share a tag and stop each other's processes.
    fn guard_tag(test: &str) -> String {
        static TAGS: AtomicU64 = AtomicU64::new(0);
        let n = TAGS.fetch_add(1, Ordering::Relaxed);
        format!("own-guard-{test}-{}-{n}:d1:1", std::process::id())
    }

    /// The pause between two spawns whose start times must differ: Linux's start times are
    /// 10 ms clock ticks, so two processes spawned in turn can share one.
    const SPAWN_PAUSE: Duration = Duration::from_millis(50);

    /// A process carrying `tag`, then (after a pause) an untagged one, the stand-in runner, and
    /// the runner's start time: D1's floor. That the tagged one started strictly before the
    /// floor is asserted from their start times: spawn order alone allows a tie, which D1 lets
    /// through.
    fn started_before_a_runner(tag: &str) -> (Kid, Kid, String) {
        let early = waiting_kid(Some(tag));
        thread::sleep(SPAWN_PAUSE);
        let runner = waiting_kid(None);
        let floor = runner.start();
        assert_eq!(
            procs::started_before(&early.start(), &floor),
            Some(true),
            "the tagged process did not start strictly before the runner"
        );
        (early, runner, floor)
    }

    /// A process carrying `tag` that started after the runner whose start time is `floor`
    /// (not strictly before it: asserted), as every true carrier of the tag does.
    fn started_after_the_runner(tag: &str, floor: &str) -> Kid {
        thread::sleep(SPAWN_PAUSE);
        let late = waiting_kid(Some(tag));
        assert_eq!(
            procs::started_before(&late.start(), floor),
            Some(false),
            "the tagged process started before the runner"
        );
        late
    }

    /// `runner.json` of a gone runner (pid 1, holding no `runner.lock` here) recorded with
    /// start time `start`, and its dispatch tag.
    fn gone_runner(wd: &Path, start: &str, tag: &str) {
        let record = format!(
            "{{\"runner\": {{\"pid\": 1, \"pgid\": 1, \"start\": \"{start}\"}}, \"codex\": null, \
             \"tag\": \"{tag}\"}}"
        );
        fs::write(wd.join(RUNNER), record).unwrap();
    }

    /// `procs.json`'s field `key`; `None` when it has none.
    fn procs_field(wd: &Path, key: &str) -> Option<serde_json::Value> {
        let text = fs::read_to_string(wd.join(PROCS)).unwrap();
        let procs: serde_json::Value = serde_json::from_str(&text).unwrap();
        procs.get(key).cloned()
    }

    /// The worker folder `sweeper_parent_child` is given; unset in an ordinary run.
    const SWEEP_PARENT: &str = "LEADHAND_OWN_TEST_SWEEP_PARENT";
    /// The worker folder `sweeping_child` makes its call on, and the call; unset in an ordinary
    /// run.
    const SWEEP_WD: &str = "LEADHAND_OWN_TEST_SWEEP_WD";
    const SWEEP_CALL: &str = "LEADHAND_OWN_TEST_SWEEP_CALL";

    /// Not a test of its own: the process `sweeper` starts (this test binary, running this test
    /// alone). It says it is ready; then for each line on its stdin, which names a call, it
    /// starts `sweeping_child` to make that call on the worker folder it was given, and prints
    /// the child's answer line; it ends when its stdin closes. Does nothing in an ordinary run.
    #[test]
    fn sweeper_parent_child() {
        let Some(wd) = std::env::var_os(SWEEP_PARENT) else {
            return;
        };
        // On a line of its own: libtest has printed `test <name> ... ` without a newline.
        println!("\nready");
        for call in std::io::stdin().lines() {
            let out = Command::new(std::env::current_exe().unwrap())
                .args([
                    "dispatch::own::tests::sweeping_child",
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env_remove(SWEEP_PARENT)
                .env(SWEEP_WD, &wd)
                .env(SWEEP_CALL, call.unwrap())
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .unwrap();
            let out = String::from_utf8_lossy(&out.stdout);
            let answer = out.lines().find(|l| l.starts_with("answer "));
            println!("{}", answer.unwrap_or("answer none"));
        }
    }

    /// Not a test of its own: `sweeper_parent_child`'s child (this test binary again), and
    /// `answer_blind`'s. It makes the call `SWEEP_CALL` names on the worker folder `SWEEP_WD`,
    /// and prints its answer. Does nothing in an ordinary run.
    #[test]
    fn sweeping_child() {
        let Some(wd) = std::env::var_os(SWEEP_WD) else {
            return;
        };
        let wd = Path::new(&wd);
        let stop = |timeout| match super::stop_strays(wd, timeout) {
            Ok(left) => format!("Ok({:?})", left.iter().map(|p| p.pid).collect::<Vec<_>>()),
            Err(e) => format!("Err({})", e.message),
        };
        let answer = match std::env::var(SWEEP_CALL).as_deref() {
            Ok("owner_state") => format!("{:?}", owner_state(wd, None)),
            Ok("runner_state") => format!("{:?}", super::runner_state(wd, None)),
            Ok("runner_alive") => format!("{:?}", super::runner_alive(wd)),
            Ok("stop_strays") => stop(Duration::from_secs(15)),
            Ok("stop_strays_briefly") => stop(Duration::from_millis(500)),
            Ok("cancel_briefly") => {
                match super::super::cancel::cancel(wd, Duration::from_millis(500)) {
                    Ok(result) => format!("Ok({})", result.exit_reason.as_str()),
                    Err(e) => format!("Err({})", e.message),
                }
            }
            Ok("spawn_sleeper") => {
                let mut cmd = Command::new("sleep");
                cmd.arg("30");
                match spawn_detached(wd, cmd) {
                    Ok(mut child) => {
                        let pid = child.id();
                        let _ = child.kill();
                        let _ = child.wait();
                        format!("Ok(pid {pid})")
                    }
                    Err(e) => format!("Err({})", e.message),
                }
            }
            call => format!("no such call {call:?}"),
        };
        println!("\nanswer {answer}");
    }

    /// `sweeping_child`'s answer to `call` on `wd`, in a child whose process table cannot be
    /// read (the testing build's `LEADHAND_TEST_PROC_TABLE=unreadable`).
    #[cfg(feature = "testing")]
    fn answer_blind(wd: &Path, call: &str) -> String {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "dispatch::own::tests::sweeping_child",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_remove(SWEEP_PARENT)
            .env(SWEEP_WD, wd)
            .env(SWEEP_CALL, call)
            .env("LEADHAND_TESTING", "1")
            .env("LEADHAND_TEST_PROC_TABLE", "unreadable")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .find_map(|l| l.strip_prefix("answer "))
            .unwrap_or_else(|| panic!("no answer: {text}{}", String::from_utf8_lossy(&out.stderr)))
            .to_string()
    }

    #[cfg(feature = "testing")]
    #[test]
    fn a_look_or_a_stop_that_cannot_read_the_table_counts_nothing_gone() {
        // A runner that is gone (no runner.lock here) and what it left: Codex and a tool.
        let (_tmp, wd) = worker_dir();
        let mut codex = sleeper();
        let mut tool = sleeper();
        let record = format!(
            "{{\"runner\": {{\"pid\": 1, \"pgid\": 1, \"start\": \"gone\"}}, \"codex\": {}}}",
            codex.record()
        );
        fs::write(wd.join(RUNNER), record).unwrap();
        let procs = format!("{{\"descendants\": [{}]}}", tool.record());
        fs::write(wd.join(PROCS), procs).unwrap();
        // The control: with the table readable, both are alive.
        assert_eq!(owner_state(&wd, None).unwrap(), OwnerState::Orphaned);
        // A table that cannot be read cannot tell they are gone: never dead, and a stop never
        // confirms them stopped, nor signals them.
        assert_eq!(answer_blind(&wd, "owner_state"), "Ok(Orphaned)");
        assert_eq!(answer_blind(&wd, "runner_state"), "Ok(Orphaned)");
        assert_eq!(
            answer_blind(&wd, "stop_strays_briefly"),
            format!("Ok([{}, {}])", codex.pid(), tool.pid())
        );
        assert!(
            codex.running() && tool.running(),
            "a process the table could not read was signalled"
        );
        // Both gone: dead to a table that reads, still not to one that cannot.
        codex.kill();
        tool.kill();
        assert_eq!(owner_state(&wd, None).unwrap(), OwnerState::Dead);
        assert_eq!(answer_blind(&wd, "owner_state"), "Ok(Orphaned)");
    }

    #[cfg(feature = "testing")]
    #[test]
    fn a_spawned_runner_the_table_cannot_tell_about_is_starting() {
        // Only spawn.json names the runner (it has not written runner.json yet), here a
        // process long gone.
        let (_tmp, wd) = worker_dir();
        let spawn = format!(
            "{{\"pid\": 1, \"start\": \"gone\", \"at\": {}}}",
            wall_now()
        );
        fs::write(wd.join(SPAWN), spawn).unwrap();
        // The control: with the table readable, it is gone, and nothing else was recorded.
        assert_eq!(owner_state(&wd, None).unwrap(), OwnerState::None);
        assert!(!super::runner_alive(&wd).unwrap());
        // A table that cannot be read cannot tell: the runner is still starting.
        assert_eq!(answer_blind(&wd, "owner_state"), "Ok(Running)");
        assert_eq!(answer_blind(&wd, "runner_state"), "Ok(Running)");
        assert_eq!(answer_blind(&wd, "runner_alive"), "Ok(true)");
    }

    #[cfg(feature = "testing")]
    #[test]
    fn a_sweep_that_cannot_read_the_table_leaves_a_dispatch_neither_dead_nor_stopped() {
        // A runner that is gone (no runner.lock here) with a dispatch tag and nothing recorded:
        // only the tag sweep could find what it left.
        let (tmp, wd) = worker_dir();
        let tag = guard_tag("blind-sweep");
        let record = format!(
            "{{\"runner\": {{\"pid\": 1, \"pgid\": 1, \"start\": \"gone\"}}, \"codex\": null, \
             \"tag\": \"{tag}\"}}"
        );
        fs::write(wd.join(RUNNER), record).unwrap();
        let run = tmp.path().join("run dir");
        fs::create_dir(&run).unwrap();
        fs::write(run.join("run.json"), "{\"run_id\": \"r1\"}").unwrap();
        let req = crate::dispatch::DispatchRequest {
            model: "gpt-6-luna".into(),
            effort: "low".into(),
            role: "implementer".into(),
            brief: tmp.path().join("brief.md"),
            report: tmp.path().join("report.md"),
            cwd: tmp.path().to_path_buf(),
            run_dir: run,
            card: Some(1),
            attempt: 1,
            dispatch_id: "d1".into(),
            steps: 50,
            minutes: 5,
            network: false,
            writable_dirs: vec![],
            resume: None,
            kind: None,
            branch: None,
        };
        write_json_atomic(&wd.join("request.json"), &req).unwrap();
        // The control: with the table readable, nothing carries the tag, so it is dead.
        assert_eq!(owner_state(&wd, None).unwrap(), OwnerState::Dead);
        // A sweep that cannot read the table does not know what carries the tag: the dispatch
        // is not dead (so never replaced unstopped), and neither the stop of strays nor a cancel
        // confirms anything stopped, nor finalizes.
        assert_eq!(answer_blind(&wd, "owner_state"), "Ok(Orphaned)");
        let unconfirmed = "the process table could not be read";
        let strays = answer_blind(&wd, "stop_strays_briefly");
        assert!(
            strays.starts_with("Err(") && strays.contains(unconfirmed),
            "{strays}"
        );
        let cancelled = answer_blind(&wd, "cancel_briefly");
        assert!(
            cancelled.starts_with("Err(") && cancelled.contains(unconfirmed),
            "{cancelled}"
        );
        assert!(!wd.join(RESULT).exists(), "a result was written");
    }

    #[cfg(feature = "testing")]
    #[test]
    fn a_runner_whose_start_cannot_be_read_is_stopped_and_not_recorded() {
        // The process `spawn_detached` starts (here `sleep 30`), when the table cannot be read
        // just after: no spawn.json naming it without a start, the process stopped through the
        // handle `spawn_detached` holds, and the error names why.
        let (_tmp, wd) = worker_dir();
        let answer = answer_blind(&wd, "spawn_sleeper");
        assert!(
            answer.starts_with("Err(") && answer.contains("the process table could not be read"),
            "{answer}"
        );
        assert!(!wd.join(SPAWN).exists(), "spawn.json was written");
        let pid: i32 = answer
            .split("pid ")
            .nth(1)
            .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|digits| digits.parse().ok())
            .unwrap_or_else(|| panic!("no pid in {answer}"));
        assert_eq!(crate::sys::proc_lookup(pid), crate::sys::Lookup::Missing);
        // The control: with the table readable, it is recorded with its start.
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let mut child = spawn_detached(&wd, cmd).unwrap();
        let spawn = read_json_object(&wd.join(SPAWN)).unwrap().unwrap();
        assert!(
            field::<String>(&spawn, "start").is_some_and(|s| !s.is_empty()),
            "{spawn:?}"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    /// A process carrying `tag` (`sweeper_parent_child`, in a session of its own) whose child
    /// makes a call on the worker folder `wd` when asked: a caller with a tagged parent, as
    /// `stop-dispatch` run from one of the dispatch's tool shells is. Returned once it has said
    /// it is ready: it runs then, past its `exec`, so a sweep sees its environment.
    struct Sweeper {
        kid: Kid,
        out: BufReader<std::process::ChildStdout>,
    }

    fn sweeper(wd: &Path, tag: &str) -> Sweeper {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "dispatch::own::tests::sweeper_parent_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(SWEEP_PARENT, wd)
        .env(super::super::TAG_VAR, tag)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        detach_session(&mut cmd);
        let mut kid = Kid(cmd.spawn().unwrap());
        let mut out = BufReader::new(kid.0.stdout.take().unwrap());
        let mut line = String::new();
        while line.trim() != "ready" {
            line.clear();
            let read = out.read_line(&mut line).unwrap();
            assert!(read > 0, "the sweeper ended before it was ready");
        }
        Sweeper { kid, out }
    }

    impl Sweeper {
        /// Its child's answer to `call` (`owner_state` or `stop_strays`); `None` when the
        /// sweeper ended first.
        fn call(&mut self, call: &str) -> Option<String> {
            use std::io::Write;
            let stdin = self.kid.0.stdin.as_mut().unwrap();
            writeln!(stdin, "{call}").ok()?;
            let mut line = String::new();
            loop {
                line.clear();
                if self.out.read_line(&mut line).unwrap_or(0) == 0 {
                    return None;
                }
                if let Some(answer) = line.trim().strip_prefix("answer ") {
                    return Some(answer.to_string());
                }
            }
        }
    }

    fn age(path: &Path, seconds: u64) {
        let old = std::time::SystemTime::now() - Duration::from_secs(seconds);
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    // CATALOG: test_recovery::RunnerHelpers::test_runner_state
    #[test]
    fn runner_state() {
        let (tmp, wd) = worker_dir();
        let short = Some(Duration::from_millis(200));
        assert_eq!(
            super::runner_state(&tmp.path().join("missing"), None).unwrap(),
            RunnerState::None
        );
        assert_eq!(super::runner_state(&wd, None).unwrap(), RunnerState::None);
        let runner = holding_runner_lock(&wd);
        let record = format!("{{\"runner\": {}, \"codex\": null}}", runner.record());
        fs::write(wd.join(RUNNER), record).unwrap();
        File::create(wd.join(HEARTBEAT)).unwrap();
        assert_eq!(
            super::runner_state(&wd, short).unwrap(),
            RunnerState::Running
        );
        age(&wd.join(HEARTBEAT), 600);
        assert_eq!(super::runner_state(&wd, short).unwrap(), RunnerState::Hung);
        runner.kill();
        let codex = sleeper();
        let record = format!(
            "{{\"runner\": {}, \"codex\": {}}}",
            codex.record(),
            codex.record()
        );
        fs::write(wd.join(RUNNER), record).unwrap();
        assert_eq!(
            super::runner_state(&wd, None).unwrap(),
            RunnerState::Orphaned
        );
        codex.kill();
        assert_eq!(super::runner_state(&wd, None).unwrap(), RunnerState::Dead);
        fs::write(
            wd.join(RESULT),
            "{\"status\": \"READY\", \"exit_reason\": \"completed\"}",
        )
        .unwrap();
        assert_eq!(
            super::runner_state(&wd, None).unwrap(),
            RunnerState::Finished
        );
    }

    #[test]
    fn a_stale_heartbeat_refreshed_during_the_recheck_is_running() {
        // A live runner whose heartbeat is stale at the first look is looked at again: one
        // that refreshes it meanwhile (as after a laptop sleep) is running, not hung.
        let (_tmp, wd) = worker_dir();
        let runner = holding_runner_lock(&wd);
        let record = format!("{{\"runner\": {}, \"codex\": null}}", runner.record());
        fs::write(wd.join(RUNNER), record).unwrap();
        let heartbeat = wd.join(HEARTBEAT);
        File::create(&heartbeat).unwrap();
        age(&heartbeat, 600);
        let refresh = {
            let heartbeat = heartbeat.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(300));
                age(&heartbeat, 0);
            })
        };
        let state = super::runner_state(&wd, Some(Duration::from_secs(5))).unwrap();
        refresh.join().unwrap();
        assert_eq!(
            state,
            RunnerState::Running,
            "a heartbeat refreshed during the recheck still counted as hung"
        );
        runner.kill();
    }

    #[test]
    fn stop_strays_gives_a_stray_its_sigterm_grace_before_sigkill() {
        // The stop ladder waits after SIGTERM before it sends SIGKILL: a stray that handles
        // SIGTERM (a tool shell cleaning up) has the time to finish.
        let (tmp, wd) = worker_dir();
        let marker = tmp.path().join("cleaned up");
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "trap 'sleep 1; : > \"$0\"; exit 0' TERM; echo trapped; while :; do sleep 0.1; done",
        ])
        .arg(&marker);
        let mut stray = spawn_kid(cmd);
        // Its trap is set before it can be signalled.
        let mut line = String::new();
        BufReader::new(stray.0.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "trapped");
        fs::write(
            wd.join(RUNNER),
            "{\"runner\": {\"pid\": 1, \"pgid\": 1, \"start\": \"gone\"}, \"codex\": null}",
        )
        .unwrap();
        let procs = format!("{{\"descendants\": [{}]}}", stray.record());
        fs::write(wd.join(PROCS), procs).unwrap();
        let left = super::stop_strays(&wd, Duration::from_secs(15)).unwrap();
        assert!(
            marker.exists(),
            "a stray handling SIGTERM was killed before its grace"
        );
        assert_eq!(left, []);
    }

    // test_recovery::RunnerHelpers::test_stop_strays_stops_what_a_dead_runner_left_and_
    // leaves_a_live_runner_alone (P14), against real processes.
    #[test]
    fn stop_strays_stops_what_a_dead_runner_left_and_leaves_a_live_runner_alone() {
        let (_tmp, wd) = worker_dir();
        let timeout = Duration::from_secs(15);
        assert!(super::stop_strays(&wd, timeout).unwrap().is_empty());
        let mut tool = sleeper();
        let mut codex = sleeper();
        let record = format!(
            "{{\"runner\": {{\"pid\": 1, \"pgid\": 1, \"start\": \"gone\"}}, \"codex\": {}}}",
            codex.record()
        );
        fs::write(wd.join(RUNNER), record).unwrap();
        let procs = format!("{{\"descendants\": [{}]}}", tool.record());
        fs::write(wd.join(PROCS), procs).unwrap();
        let runner = holding_runner_lock(&wd);
        // A live runner stops its own.
        assert!(super::stop_strays(&wd, timeout).unwrap().is_empty());
        assert!(codex.0.try_wait().unwrap().is_none());
        assert!(tool.0.try_wait().unwrap().is_none());
        runner.kill();
        assert!(super::stop_strays(&wd, timeout).unwrap().is_empty());
        for kid in [&mut codex, &mut tool] {
            let deadline = Instant::now() + Duration::from_secs(10);
            while kid.0.try_wait().unwrap().is_none() {
                assert!(Instant::now() < deadline, "a stray outlived stop_strays");
                thread::sleep(Duration::from_millis(20));
            }
        }
        // Nothing left: a no-op.
        assert!(super::stop_strays(&wd, timeout).unwrap().is_empty());
    }

    #[test]
    fn stop_strays_stops_only_what_carries_the_dispatch_tag() {
        // A dead runner's tag sweep stops the process whose environment holds the tag's exact
        // entry, and nothing else: not one with a longer value of the same variable, nor one
        // without the variable.
        static TAGS: AtomicU64 = AtomicU64::new(0);
        let n = TAGS.fetch_add(1, Ordering::Relaxed);
        // A prefix of its own: the shell worlds' tags are `r<pid>-<n>:d1:1` and the tracker's
        // `tracker-stray-<pid>-<n>:d1:1`, and two tests sharing a tag would stop each other's
        // processes.
        let tag = format!("own-strays-{}-{n}:d1:1", std::process::id());
        let (_tmp, wd) = worker_dir();
        let mut stray = waiting_kid(Some(&tag));
        let mut longer = waiting_kid(Some(&format!("{tag}0")));
        let mut untagged = waiting_kid(None);
        let record = format!(
            "{{\"runner\": {{\"pid\": 1, \"pgid\": 1, \"start\": \"gone\"}}, \"codex\": null, \
             \"tag\": \"{tag}\"}}"
        );
        fs::write(wd.join(RUNNER), record).unwrap();
        assert_eq!(
            super::stop_strays(&wd, Duration::from_secs(15)).unwrap(),
            []
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while stray.0.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "the tagged stray outlived stop_strays"
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            longer.0.try_wait().unwrap().is_none(),
            "a process with another tag was stopped"
        );
        assert!(
            untagged.0.try_wait().unwrap().is_none(),
            "an untagged process was stopped"
        );
        longer.kill();
        untagged.kill();
    }

    #[test]
    fn stop_strays_leaves_a_tagged_process_that_started_before_the_runner() {
        // D1: the runner made the tag, so a process carrying it that started before the runner
        // is no true carrier. It is left running and named in `tag_refused`; one started after
        // the runner is stopped.
        let tag = guard_tag("floor");
        let (_tmp, wd) = worker_dir();
        let (mut early, _runner, floor) = started_before_a_runner(&tag);
        let mut late = started_after_the_runner(&tag, &floor);
        gone_runner(&wd, &floor, &tag);
        assert_eq!(
            super::stop_strays(&wd, Duration::from_secs(15)).unwrap(),
            []
        );
        assert!(
            late.ends(),
            "a tagged process started after the runner outlived stop_strays"
        );
        assert!(
            early.running(),
            "a tagged process started before the runner was stopped"
        );
        assert_eq!(
            procs_field(&wd, "tag_refused"),
            Some(serde_json::json!([early.pid()]))
        );
    }

    #[test]
    fn stop_strays_takes_the_floor_from_spawn_json_when_the_runner_record_has_none() {
        // With no start time in runner.json's record, spawn.json's is the floor, but only when
        // spawn.json names the same runner (pid): one of a later runner would give a floor too
        // late, and leave real strays running.
        let tag = guard_tag("spawn-floor");
        let (_tmp, wd) = worker_dir();
        let (mut early, _runner, floor) = started_before_a_runner(&tag);
        let mut late = started_after_the_runner(&tag, &floor);
        gone_runner(&wd, "gone", &tag);
        let spawn = |pid: i32| {
            let record = format!("{{\"pid\": {pid}, \"start\": \"{floor}\", \"at\": 0}}");
            fs::write(wd.join(SPAWN), record).unwrap();
        };
        spawn(1);
        assert_eq!(
            super::stop_strays(&wd, Duration::from_secs(15)).unwrap(),
            []
        );
        assert!(
            late.ends(),
            "a tagged process started after the runner outlived stop_strays"
        );
        assert!(
            early.running(),
            "a tagged process started before the runner was stopped"
        );
        assert_eq!(
            procs_field(&wd, "tag_refused"),
            Some(serde_json::json!([early.pid()]))
        );
        // Another runner's spawn.json: no floor, and the sweep stops what carries the tag, as
        // before D1.
        spawn(2);
        assert_eq!(
            super::stop_strays(&wd, Duration::from_secs(15)).unwrap(),
            []
        );
        assert!(
            early.ends(),
            "with no floor, a tagged process outlived stop_strays"
        );
        assert_eq!(procs_field(&wd, "tag_refused"), None);
    }

    #[test]
    fn stop_strays_leaves_the_callers_ancestors() {
        // D2: a sweep never stops its caller's parent chain. A tagged process's child calls
        // stop_strays: the tagged parent is left running and named in `tag_refused`, and a
        // tagged process outside that chain is stopped.
        let tag = guard_tag("chain");
        let (_tmp, wd) = worker_dir();
        let mut sibling = waiting_kid(Some(&tag));
        gone_runner(&wd, "gone", &tag);
        let mut parent = sweeper(&wd, &tag);
        let answer = parent.call("stop_strays");
        assert!(
            parent.kid.running(),
            "the caller's tagged parent was stopped"
        );
        assert_eq!(answer.as_deref(), Some("Ok([])"));
        assert!(
            sibling.ends(),
            "a tagged process outside the caller's chain outlived stop_strays"
        );
        assert_eq!(
            procs_field(&wd, "tag_refused"),
            Some(serde_json::json!([parent.kid.pid()]))
        );
    }

    #[test]
    fn stop_strays_records_a_refusal_when_nothing_else_is_left() {
        // A sweep that refuses everything it finds returns before any stop, and so before any
        // snapshot: its look still records the refusal. And once that process is gone, the
        // next look clears the list.
        let tag = guard_tag("only-refused");
        let (_tmp, wd) = worker_dir();
        let (mut early, _runner, floor) = started_before_a_runner(&tag);
        gone_runner(&wd, &floor, &tag);
        assert!(!wd.join(PROCS).exists());
        assert_eq!(
            super::stop_strays(&wd, Duration::from_secs(15)).unwrap(),
            []
        );
        assert!(
            early.running(),
            "a tagged process started before the runner was stopped"
        );
        let pid = early.pid();
        assert_eq!(
            procs_field(&wd, "tag_refused"),
            Some(serde_json::json!([pid]))
        );
        early.kill();
        assert_eq!(
            super::stop_strays(&wd, Duration::from_secs(15)).unwrap(),
            []
        );
        assert_eq!(procs_field(&wd, "tag_refused"), None, "a stale tag_refused");
        assert_eq!(procs_field(&wd, "descendants"), Some(serde_json::json!([])));
    }

    #[test]
    fn a_look_adds_no_signal_target() {
        // A look records what it refused and nothing else. Two tagged processes, each with a
        // caller child of its own: K1's child looks (owner_state), which refuses K1 and sees
        // K2. Had the look written K2 into `descendants`, K2's child's stop_strays would load
        // it as a recorded process and stop it, its own caller's parent.
        let tag = guard_tag("look");
        let (_tmp, wd) = worker_dir();
        gone_runner(&wd, "gone", &tag);
        fs::write(wd.join(PROCS), "{\"descendants\": []}").unwrap();
        let mut k1 = sweeper(&wd, &tag);
        let mut k2 = sweeper(&wd, &tag);
        assert_eq!(k1.call("owner_state").as_deref(), Some("Ok(Orphaned)"));
        assert_eq!(
            procs_field(&wd, "tag_refused"),
            Some(serde_json::json!([k1.kid.pid()]))
        );
        assert_eq!(procs_field(&wd, "descendants"), Some(serde_json::json!([])));
        let answer = k2.call("stop_strays");
        assert!(k2.kid.running(), "the caller's tagged parent was stopped");
        assert_eq!(answer.as_deref(), Some("Ok([])"));
        assert!(
            k1.kid.ends(),
            "a tagged process outside the caller's chain outlived stop_strays"
        );
        assert_eq!(
            procs_field(&wd, "tag_refused"),
            Some(serde_json::json!([k2.kid.pid()]))
        );
    }

    #[test]
    fn a_look_writes_nothing_for_another_generation() {
        // A look's record is bound to the generation it swept for: once runner.json names
        // another tag (a replacement's), `procs.json` is left exactly as it was. Nor does it
        // write while a runner is alive, which records its own sweeps.
        let tag = guard_tag("look-generation");
        let (_tmp, wd) = worker_dir();
        let (early, _runner, floor) = started_before_a_runner(&tag);
        gone_runner(&wd, &floor, &tag);
        let before = "{\"descendants\": []}";
        fs::write(wd.join(PROCS), before).unwrap();
        let mut tracker = Tracker::load(&wd).unwrap();
        tracker.find_tagged();
        let owner = owner_lock(&wd, None).unwrap();
        gone_runner(&wd, &floor, &tag.replace(":d1:1", ":d1:2"));
        tracker.record_refusals(&owner);
        assert_eq!(fs::read_to_string(wd.join(PROCS)).unwrap(), before);
        gone_runner(&wd, &floor, &tag);
        let runner = holding_runner_lock(&wd);
        tracker.record_refusals(&owner);
        assert_eq!(fs::read_to_string(wd.join(PROCS)).unwrap(), before);
        runner.kill();
        // The control: its own generation, no runner alive: the refusal is recorded.
        tracker.record_refusals(&owner);
        assert_eq!(
            procs_field(&wd, "tag_refused"),
            Some(serde_json::json!([early.pid()]))
        );
        assert_eq!(procs_field(&wd, "descendants"), Some(serde_json::json!([])));
    }

    #[test]
    fn a_replacement_cannot_publish_while_a_look_is_recording() {
        // A look's record is one critical section under owner.lock, from its re-check through
        // its rename. Held just after the re-check, it keeps a replacement (which takes
        // owner.lock, as `dispatch` does) from publishing its generation until it is done: the
        // look's record lands in the old generation, and the new generation's `procs.json` is
        // left as the replacement wrote it.
        let tag = guard_tag("look-hold");
        let (_tmp, wd) = worker_dir();
        let (early, _runner, floor) = started_before_a_runner(&tag);
        gone_runner(&wd, &floor, &tag);
        let hold = super::super::tracker::hold::hold(&wd);
        let look = {
            let wd = wd.clone();
            thread::spawn(move || owner_state(&wd, None).unwrap())
        };
        assert!(
            hold.reached.recv_timeout(Duration::from_secs(10)).is_ok(),
            "the look never reached its record"
        );
        let descendant = sleeper();
        let theirs = format!("{{\"descendants\": [{}]}}", descendant.record());
        let (published, done) = std::sync::mpsc::channel();
        let replace = {
            let (wd, theirs) = (wd.clone(), theirs.clone());
            let next = format!(
                "{{\"runner\": null, \"codex\": null, \"tag\": \"{}\"}}",
                tag.replace(":d1:1", ":d1:2")
            );
            thread::spawn(move || {
                let _owner = owner_lock(&wd, None).unwrap();
                supersede(&wd).unwrap();
                fs::write(wd.join(RUNNER), next).unwrap();
                fs::write(wd.join(PROCS), theirs).unwrap();
                published.send(()).unwrap();
            })
        };
        assert!(
            done.recv_timeout(Duration::from_millis(300)).is_err(),
            "the replacement published its generation while the look was recording"
        );
        hold.release.send(()).unwrap();
        assert_eq!(look.join().unwrap(), OwnerState::Dead);
        replace.join().unwrap();
        assert_eq!(fs::read_to_string(wd.join(PROCS)).unwrap(), theirs);
        let old = fs::read_to_string(wd.join(SUPERSEDED).join("1").join(PROCS)).unwrap();
        let old: serde_json::Value = serde_json::from_str(&old).unwrap();
        assert_eq!(
            old.get("tag_refused"),
            Some(&serde_json::json!([early.pid()])),
            "{old}"
        );
    }

    #[test]
    fn a_look_skips_its_record_when_the_lock_stays_busy() {
        // A look that cannot take owner.lock within OBSERVE_LOCK_WAIT writes nothing (the
        // holder handles the dispatch, and makes its own record) and still answers.
        let tag = guard_tag("look-busy");
        let (_tmp, wd) = worker_dir();
        let (early, _runner, floor) = started_before_a_runner(&tag);
        gone_runner(&wd, &floor, &tag);
        let before = "{\"descendants\": []}";
        fs::write(wd.join(PROCS), before).unwrap();
        let held = owner_lock(&wd, None).unwrap();
        let (answered, answer) = std::sync::mpsc::channel();
        let look = {
            let wd = wd.clone();
            thread::spawn(move || answered.send(owner_state(&wd, None)).unwrap())
        };
        let state = answer.recv_timeout(OBSERVE_LOCK_WAIT + Duration::from_secs(5));
        drop(held);
        look.join().unwrap();
        assert_eq!(
            state,
            Ok(Ok(OwnerState::Dead)),
            "the look did not answer within its wait for the lock"
        );
        assert_eq!(fs::read_to_string(wd.join(PROCS)).unwrap(), before);
        // The control: with owner.lock free, the same look records the refusal.
        assert_eq!(owner_state(&wd, None).unwrap(), OwnerState::Dead);
        assert_eq!(
            procs_field(&wd, "tag_refused"),
            Some(serde_json::json!([early.pid()]))
        );
    }

    #[test]
    fn a_look_under_its_callers_owner_lock_records_its_refusal() {
        // `dispatch` holds owner.lock when it asks who owns the dispatch, and passes its guard
        // down: the look records its refusal under that guard. A look that tried to take the
        // lock itself would conflict with its own caller's guard (a flock belongs to the open
        // file, so it conflicts within one process too), give up after OBSERVE_LOCK_WAIT and
        // record nothing: the `tag_refused` assertion shows it did not. The wait for the
        // answer only guards against a hang.
        let tag = guard_tag("look-guarded");
        let (_tmp, wd) = worker_dir();
        let (early, _runner, floor) = started_before_a_runner(&tag);
        gone_runner(&wd, &floor, &tag);
        fs::write(wd.join(PROCS), "{\"descendants\": []}").unwrap();
        let guard = owner_lock(&wd, None).unwrap();
        let (answered, answer) = std::sync::mpsc::channel();
        let look = {
            let wd = wd.clone();
            thread::spawn(move || answered.send(owner_state(&wd, Some(&guard))).unwrap())
        };
        let state = answer.recv_timeout(OBSERVE_LOCK_WAIT + Duration::from_secs(5));
        assert_eq!(state, Ok(Ok(OwnerState::Dead)), "the look did not answer");
        look.join().unwrap();
        assert_eq!(
            procs_field(&wd, "tag_refused"),
            Some(serde_json::json!([early.pid()]))
        );
        assert_eq!(procs_field(&wd, "descendants"), Some(serde_json::json!([])));
    }

    #[test]
    fn a_refusal_is_not_an_error_when_procs_json_cannot_be_written() {
        use std::os::unix::fs::PermissionsExt;
        // A record that cannot be made is not an error, as for a snapshot: with the worker
        // folder read-only, first with no owner.lock (it cannot be created), then with one (the
        // write itself fails), stop_strays still answers that nothing is left. As root,
        // permissions do not stop a write.
        if rustix::process::geteuid().is_root() {
            return;
        }
        let tag = guard_tag("read-only");
        let (_tmp, wd) = worker_dir();
        let (mut early, _runner, floor) = started_before_a_runner(&tag);
        gone_runner(&wd, &floor, &tag);
        let mode = |mode| fs::set_permissions(&wd, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o555);
        let without_lock = super::stop_strays(&wd, Duration::from_secs(15));
        mode(0o755);
        File::create(wd.join(OWNER_LOCK)).unwrap();
        mode(0o555);
        let with_lock = super::stop_strays(&wd, Duration::from_secs(15));
        mode(0o755);
        assert_eq!(without_lock, Ok(Vec::new()));
        assert_eq!(with_lock, Ok(Vec::new()));
        assert!(!wd.join(PROCS).exists());
        assert!(
            early.running(),
            "a tagged process started before the runner was stopped"
        );
        // The control: writable again, the refusal is recorded.
        assert_eq!(
            super::stop_strays(&wd, Duration::from_secs(15)).unwrap(),
            []
        );
        assert_eq!(
            procs_field(&wd, "tag_refused"),
            Some(serde_json::json!([early.pid()]))
        );
    }

    #[test]
    fn a_runner_holding_its_lock_is_never_gone_whatever_its_record_says() {
        // "Gone" (a record whose start time does not match, or none at all) never makes a
        // runner holding runner.lock dead or orphaned.
        let (_tmp, wd) = worker_dir();
        let runner = holding_runner_lock(&wd);
        for record in [
            "{\"runner\": {\"pid\": 1, \"pgid\": 1, \"start\": \"gone\"}, \"codex\": null}",
            "{\"runner\": {\"pid\": 1, \"pgid\": 1, \"start\": null}, \"codex\": null}",
        ] {
            fs::write(wd.join(RUNNER), record).unwrap();
            File::create(wd.join(HEARTBEAT)).unwrap();
            assert_eq!(owner_state(&wd, None).unwrap(), OwnerState::Running);
            assert!(runner_alive(&wd).unwrap());
            assert_eq!(runner_target(&wd).unwrap(), None);
            age(&wd.join(HEARTBEAT), 600);
            assert_eq!(owner_state(&wd, None).unwrap(), OwnerState::Stale);
        }
        runner.kill();
        assert_eq!(owner_state(&wd, None).unwrap(), OwnerState::Dead);
        assert!(!runner_alive(&wd).unwrap());
    }

    #[test]
    fn a_spawned_runner_counts_as_starting_until_runner_json() {
        let (_tmp, wd) = worker_dir();
        assert_eq!(owner_state(&wd, None).unwrap(), OwnerState::None);
        let kid = sleeper();
        let record = kid.record();
        let with_at = |at: f64| format!("{}, \"at\": {at}}}", record.trim_end_matches('}'));
        fs::write(wd.join(SPAWN), with_at(wall_now())).unwrap();
        assert_eq!(owner_state(&wd, None).unwrap(), OwnerState::Running);
        assert_eq!(
            runner_target(&wd).unwrap().map(|id| id.pid),
            Some(kid.pid())
        );
        fs::write(wd.join(SPAWN), with_at(wall_now() - 120.0)).unwrap();
        assert_eq!(owner_state(&wd, None).unwrap(), OwnerState::Stale);
        // Once runner.json is written, spawn.json no longer speaks for the runner.
        fs::write(wd.join(RUNNER), "{\"runner\": null, \"codex\": null}").unwrap();
        assert_eq!(owner_state(&wd, None).unwrap(), OwnerState::Dead);
        assert_eq!(runner_target(&wd).unwrap(), None);
        kid.kill();
    }

    #[test]
    fn supersede_moves_the_generation_to_its_number() {
        let (_tmp, wd) = worker_dir();
        for name in [RUNNER, RESULT, HEARTBEAT, COMMIT_INTENT, RUNNER_ERR] {
            fs::write(wd.join(name), "{\"generation\": 2}").unwrap();
        }
        fs::write(wd.join(super::super::REQUEST), "{}").unwrap();
        fs::write(wd.join(super::super::UNTRACKED), "{}").unwrap();
        supersede(&wd).unwrap();
        let two = wd.join(SUPERSEDED).join("2");
        for name in [RUNNER, RESULT, HEARTBEAT, COMMIT_INTENT, RUNNER_ERR] {
            assert!(two.join(name).exists(), "{name}");
            assert!(!wd.join(name).exists(), "{name}");
        }
        // The request and the untracked files at the first launch stay.
        assert!(wd.join(super::super::REQUEST).exists());
        assert!(wd.join(super::super::UNTRACKED).exists());
        // Generation 2 again (or none): the next free number.
        fs::write(wd.join(RUNNER), "{\"generation\": 2}").unwrap();
        supersede(&wd).unwrap();
        assert!(wd.join(SUPERSEDED).join("3").join(RUNNER).exists());
        supersede(&wd).unwrap();
        assert!(wd.join(SUPERSEDED).join("4").is_dir());
    }

    #[test]
    fn supersede_fails_when_a_generation_file_cannot_be_moved() {
        use std::os::unix::fs::PermissionsExt;
        // A generation file that cannot be moved is an error, never left behind for the next
        // generation to read as its own. As root, permissions do not stop a rename.
        if rustix::process::geteuid().is_root() {
            return;
        }
        let (_tmp, wd) = worker_dir();
        fs::write(wd.join(RUNNER), "{\"generation\": 2}").unwrap();
        fs::write(wd.join(RESULT), "{}").unwrap();
        fs::create_dir(wd.join(SUPERSEDED)).unwrap();
        let mode = |mode| fs::set_permissions(&wd, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o555);
        let moved = supersede(&wd);
        mode(0o755);
        assert!(
            moved.is_err(),
            "supersede succeeded with its generation files left behind"
        );
        for name in [RUNNER, RESULT] {
            assert!(wd.join(name).exists(), "{name}");
        }
        // The error is the failed move itself, of runner.json (the first generation file
        // there), not a step before the moves.
        assert_eq!(
            moved.unwrap_err().message,
            format!(
                "[Errno 13] Permission denied: '{}'",
                wd.join(RUNNER).display()
            )
        );
    }

    #[test]
    fn owner_lock_waits_and_gives_up_at_its_deadline() {
        let (_tmp, wd) = worker_dir();
        let held = owner_lock(&wd, None).unwrap();
        let started = Instant::now();
        let e = owner_lock(&wd, Some(Instant::now() + Duration::from_millis(200)))
            .err()
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert_eq!(e.message, "another leadhand process is handling worker dir");
        drop(held);
        // Free again (a test elsewhere forking at that moment can hold a copy of the closed
        // descriptor until its child execs, so not necessarily at the first try).
        assert!(owner_lock(&wd, Some(Instant::now() + Duration::from_secs(5))).is_ok());
    }

    /// The children of the descriptor tests: this test binary run again with a pipe on its
    /// stdout and stderr and another inherited without close-on-exec, as a supervisor's Bash
    /// tool starts `dispatch`. Neither marks any descriptor itself first: the spawn must.
    const SPAWN_WD: &str = "LEADHAND_TEST_SPAWN_WD";

    /// `spawn_detached` of `sleep 30`.
    #[test]
    fn spawn_child() {
        let Some(wd) = std::env::var_os(SPAWN_WD) else {
            return;
        };
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let child = spawn_detached(Path::new(&wd), cmd).unwrap();
        println!("spawned {}", child.id());
        std::process::exit(0);
    }

    /// The library's `dispatch` (no command wrapper), on a run in `SPAWN_WD`, waiting 1.5 s.
    /// The runner it spawns is `LEADHAND_TEST_CLI`, a stand-in that sleeps.
    #[cfg(feature = "testing")]
    #[test]
    fn dispatch_child() {
        let Some(run) = std::env::var_os(SPAWN_WD) else {
            return;
        };
        let run = PathBuf::from(run);
        let req = crate::dispatch::DispatchRequest {
            model: "gpt-6-luna".into(),
            effort: "low".into(),
            role: "implementer".into(),
            brief: run.join("brief.md"),
            report: run.join("report.md"),
            cwd: run.clone(),
            run_dir: run.clone(),
            card: Some(1),
            attempt: 1,
            dispatch_id: "d1".into(),
            steps: 50,
            minutes: 5,
            network: false,
            writable_dirs: vec![],
            resume: None,
            kind: None,
            branch: None,
        };
        let e = crate::dispatch::dispatch(&req, Duration::from_millis(1500)).unwrap_err();
        println!("{}", e.message);
        std::process::exit(0);
    }

    /// Runs the test `child` as the caller, with `env`; returns its stdout once every pipe it
    /// held (stdout, stderr and the inherited one) has reached its end, which fails the test if
    /// whatever it spawned still holds one.
    fn caller_with_pipes(child: &str, env: &[(&str, &OsStr)]) -> String {
        let (reader, writer) = std::io::pipe().unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([child, "--exact", "--test-threads=1", "--nocapture"])
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        {
            use std::os::fd::AsFd;
            crate::sys::pass_fd_to_child(&mut cmd, writer.as_fd());
        }
        let mut caller = cmd.spawn().unwrap();
        drop(writer);
        let (tx, rx) = std::sync::mpsc::channel();
        let mut pipes: Vec<Box<dyn Read + Send>> = vec![
            Box::new(caller.stdout.take().unwrap()),
            Box::new(caller.stderr.take().unwrap()),
            Box::new(reader),
        ];
        for (i, mut pipe) in pipes.drain(..).enumerate() {
            let tx = tx.clone();
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                let _ = tx.send((i, buf));
            });
        }
        let mut out = Vec::new();
        for _ in 0..3 {
            let (i, buf) = rx
                .recv_timeout(Duration::from_secs(20))
                .expect("a pipe stayed open: the spawned process holds it");
            if i == 0 {
                out = buf;
            }
        }
        assert!(caller.wait().unwrap().success());
        String::from_utf8(out).unwrap()
    }

    /// The process `spawn.json` names: still alive, in its own session's group; then killed.
    fn spawned_is_alive_then_killed(wd: &Path) -> ProcId {
        let spawn = read_json_object(&wd.join(SPAWN)).unwrap().unwrap();
        let id = live(proc_record_in(&spawn)).expect("the spawned process is still alive");
        let info = crate::sys::proc_info(id.pid);
        assert!(info.is_none_or(|i| i.pgid == id.pid || i.zombie));
        assert!(crate::procs::signal_if_same(&id, Signal::KILL));
        id
    }

    #[test]
    fn spawned_process_holds_none_of_the_callers_descriptors() {
        let (_tmp, wd) = worker_dir();
        let out = caller_with_pipes(
            "dispatch::own::tests::spawn_child",
            &[(SPAWN_WD, wd.as_os_str())],
        );
        let id = spawned_is_alive_then_killed(&wd);
        assert!(out.contains(&format!("spawned {}", id.pid)), "{out}");
    }

    #[cfg(feature = "testing")]
    #[test]
    fn the_library_dispatch_spawns_its_runner_without_the_callers_descriptors() {
        let (tmp, run) = worker_dir();
        let stand_in = tmp.path().join("runner stand-in");
        crate::test_executable::write_executable(&stand_in, "#!/bin/sh\nexec sleep 30\n");
        let out = caller_with_pipes(
            "dispatch::own::tests::dispatch_child",
            &[
                (SPAWN_WD, run.as_os_str()),
                ("LEADHAND_TESTING", OsStr::new("1")),
                ("LEADHAND_TEST_CLI", stand_in.as_os_str()),
            ],
        );
        assert!(
            out.contains("still running: run the same command again (dispatch d1)"),
            "{out}"
        );
        spawned_is_alive_then_killed(&run.join("workers").join("d1"));
    }

    #[test]
    fn a_live_process_recorded_without_a_group_is_alive_not_dead() {
        // Liveness is the pid and start time alone, as the Python's `alive()` judges it: a
        // record without `pgid` still names a live Codex, so the runner is orphaned (stopped,
        // never replaced alongside it), not dead.
        let (_tmp, wd) = worker_dir();
        let codex = sleeper();
        let tool = sleeper();
        let without_group = |kid: &Kid| {
            let info = crate::sys::proc_info(kid.pid()).unwrap();
            format!("{{\"pid\": {}, \"start\": \"{}\"}}", info.pid, info.start)
        };
        let record = format!("{{\"runner\": null, \"codex\": {}}}", without_group(&codex));
        fs::write(wd.join(RUNNER), record).unwrap();
        let procs = format!("{{\"descendants\": [{}]}}", without_group(&tool));
        fs::write(wd.join(PROCS), procs).unwrap();
        assert_eq!(owner_state(&wd, None).unwrap(), OwnerState::Orphaned);
        assert_eq!(
            super::runner_state(&wd, None).unwrap(),
            RunnerState::Orphaned
        );
        let mut tracker = Tracker::load(&wd).unwrap();
        let alive: Vec<i32> = tracker.alive().iter().map(|p| p.pid).collect();
        assert_eq!(alive, [codex.pid(), tool.pid()]);
        // Stopped by its own pid (never as a group), and listed without one.
        assert_eq!(
            crate::dispatch::tracker::stop(
                &mut tracker,
                Some(Instant::now() + Duration::from_secs(15))
            ),
            []
        );
        assert!(tracker.stopped().iter().all(|p| p.pgid.is_none()));
        assert_eq!(owner_state(&wd, None).unwrap(), OwnerState::Dead);
        assert!(!wd.join(SUPERSEDED).exists());
        codex.kill();
        tool.kill();
    }
}
