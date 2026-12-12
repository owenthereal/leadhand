//! Process identity, over the process table in `crate::sys` (the Python `procs` module).
//!
//! A process's identity is (pid, start time): a pid alone can be reused, so code that
//! signals a recorded process first checks that the pid still has the start time it was
//! recorded with. The start time is opaque, compared for equality as an identity (only
//! `started_before` orders two of them), and byte-identical to the Python `procs` module's,
//! so a Rust process and a Python process can verify each other's recorded identities.
//! Zombies (exited, not yet reaped, every thread of them: `ProcInfo::zombie`) count as gone:
//! they cannot run or write anything.
//!
//! Whether a recorded process is still there has three answers (`Presence`): alive, gone, or
//! unknown when the table cannot say. Unknown is treated as alive wherever being wrong is
//! unsafe (a launch, the run-anchor check, a stop's "stopped", recovery's "is the runner still
//! alive"), and nothing is ever signalled on it: the signalling helpers need `Alive`.

use std::collections::{HashMap, HashSet};

use rustix::process::{Pid, Signal, getpgrp, getpid, getuid, kill_process_group};
use serde::{Deserialize, Serialize};

use crate::sys;
pub use crate::sys::ProcInfo;

/// A process's identity: its pid and the start time that pid had when it was recorded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcId {
    pub pid: i32,
    pub start: String,
}

/// Whether a recorded process is still the one recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    /// Its pid is in the table with its recorded start time, and not a zombie.
    Alive,
    /// No process was recorded, or its pid is not in the table, or has another start time
    /// (reused), or is a zombie.
    Gone,
    /// The table cannot say: its record of the pid could not be read, or the table does not
    /// read this process back as itself. Treated as alive wherever being wrong is unsafe, and
    /// never signalled.
    Unknown,
}

/// Whether the process `pid` is alive with start time `start`, gone, or not to be told
/// (`presence_with`, over the process table).
pub fn presence(pid: Option<i32>, start: Option<&str>) -> Presence {
    presence_with(pid, start, getpid().as_raw_pid(), &sys::proc_lookup)
}

/// Whether an original identity still belongs to the expected session after its listing.
/// Read membership first, then revalidate pid/start: a reused pid cannot use its new
/// session membership with the original identity's earlier liveness check.
pub(crate) fn session_presence(pid: i32, start: &str, sid: i32) -> Presence {
    session_presence_with(
        pid,
        start,
        sid,
        getpid().as_raw_pid(),
        &sys::proc_lookup,
        &|pid| rustix::process::getsid(Some(pid)),
    )
}

fn session_presence_with(
    pid: i32,
    start: &str,
    sid: i32,
    me: i32,
    lookup: &dyn Fn(i32) -> sys::Lookup,
    session: &dyn Fn(Pid) -> rustix::io::Result<Pid>,
) -> Presence {
    if pid <= 0 || sid <= 1 {
        return Presence::Gone;
    }
    let Some(pid) = Pid::from_raw(pid) else {
        return Presence::Gone;
    };
    match session(pid) {
        Ok(current) if current.as_raw_pid() == sid => {}
        Ok(_) | Err(rustix::io::Errno::SRCH) => return Presence::Gone,
        Err(_) => return Presence::Unknown,
    }
    presence_with(Some(pid.as_raw_pid()), Some(start), me, lookup)
}

/// `presence`, with this process's pid `me` and the table's answers from `lookup`, in this
/// order (ruling S1-R23):
/// 1. A missing pid, or one of 0 or less, is `Gone`, whatever the table says: there is no
///    process it could name.
/// 2. When the table does not read this process back as itself (`reads_me`), it cannot be
///    trusted: `Unknown`, whatever else was recorded.
/// 3. A missing or empty start is `Gone` (`procs.same_process`'s false).
/// 4. `lookup(pid)`: `Found` with start time `start`, and not a zombie, is `Alive`; `Found`
///    otherwise (another start time: the pid was reused; or a zombie), or `Missing`, is
///    `Gone`; `Unreadable` is `Unknown`.
pub(crate) fn presence_with(
    pid: Option<i32>,
    start: Option<&str>,
    me: i32,
    lookup: &dyn Fn(i32) -> sys::Lookup,
) -> Presence {
    judged(pid, start, me, lookup).0
}

/// `presence_with`, and the table's entry for the pid when it is `Alive`: what a signal is
/// decided on.
fn judged(
    pid: Option<i32>,
    start: Option<&str>,
    me: i32,
    lookup: &dyn Fn(i32) -> sys::Lookup,
) -> (Presence, Option<ProcInfo>) {
    let Some(pid) = pid.filter(|&pid| pid > 0) else {
        return (Presence::Gone, None);
    };
    if !reads_me(me, lookup) {
        return (Presence::Unknown, None);
    }
    let Some(start) = start.filter(|start| !start.is_empty()) else {
        return (Presence::Gone, None);
    };
    match lookup(pid) {
        sys::Lookup::Found(info) if !info.zombie && info.start == start => {
            (Presence::Alive, Some(info))
        }
        sys::Lookup::Found(_) | sys::Lookup::Missing => (Presence::Gone, None),
        sys::Lookup::Unreadable => (Presence::Unknown, None),
    }
}

/// Whether the table reads this process (pid `me`) back as itself: `Found` with pid `me`. On
/// Linux the lookup of `me` is `Unreadable` unless `/proc/self` names `me` too
/// (`sys::linux`), so a `/proc` of another pid namespace fails here.
fn reads_me(me: i32, lookup: &dyn Fn(i32) -> sys::Lookup) -> bool {
    matches!(lookup(me), sys::Lookup::Found(info) if info.pid == me)
}

/// The live process's identity; `None` if it is gone or a zombie, or the table cannot say
/// (`procs.process_start_time`).
pub fn identify(pid: i32) -> Option<ProcId> {
    let info = sys::proc_info(pid).filter(|i| !i.zombie)?;
    Some(ProcId {
        pid: info.pid,
        start: info.start,
    })
}

/// True when `pid` is alive (not a zombie) and still has start time `start`: `presence` is
/// `Alive` (`procs.same_process`: a missing or zero pid, or a missing or empty start, is
/// false). A table that cannot say is false here too, so a caller that signals on it signals
/// nothing; a caller deciding whether a process is gone asks `presence`.
pub fn same_process(pid: Option<i32>, start: Option<&str>) -> bool {
    presence(pid, start) == Presence::Alive
}

/// What the finders (`descendants`, `tagged`, `in_session`) read: this process's pid, a lookup
/// of one process, the whole table, and the listing of one session. `Source::live` is the
/// process table; the tests make one up.
struct Source<'a> {
    me: i32,
    lookup: &'a dyn Fn(i32) -> sys::Lookup,
    all: &'a dyn Fn() -> Option<Vec<ProcInfo>>,
    session: &'a dyn Fn(i32) -> Option<Vec<ProcInfo>>,
}

impl Source<'static> {
    /// The process table (`crate::sys`), for this process.
    fn live() -> Source<'static> {
        Source {
            me: getpid().as_raw_pid(),
            lookup: &sys::proc_lookup,
            all: &sys::all_procs,
            session: &sys::session_procs,
        }
    }
}

impl Source<'_> {
    /// Whether the table reads this process back as itself (`reads_me`): a table that answers,
    /// but not about this process (a `/proc` of another pid namespace), is no table to a
    /// finder, which then says it could not read one.
    fn reads_me(&self) -> bool {
        reads_me(self.me, self.lookup)
    }

    /// The whole table; `None` when it cannot be read, or does not read this process back.
    fn table(&self) -> Option<Vec<ProcInfo>> {
        if self.reads_me() { (self.all)() } else { None }
    }
}

/// Whether the process `pid` runs the file `file` (its device and inode): what the kernel
/// records of the process's executable (`sys::exe_file`), never what its arguments say.
/// `None` when that cannot be read.
pub fn runs_file(pid: i32, file: (u64, u64)) -> Option<bool> {
    Some(sys::exe_file(pid)? == file)
}

/// Every live process below `root` in the ppid tree, not `root` itself (`procs.descendants`);
/// `None` when the table cannot be read or does not read this process back as itself.
/// Zombies are left out, though the walk still goes below them.
pub fn descendants(root: i32) -> Option<Vec<ProcInfo>> {
    descendants_in(root, &Source::live())
}

/// `descendants`, from `source`.
fn descendants_in(root: i32, source: &Source) -> Option<Vec<ProcInfo>> {
    let mut children: HashMap<i32, Vec<ProcInfo>> = HashMap::new();
    for p in source.table()? {
        if p.pid != p.ppid {
            children.entry(p.ppid).or_default().push(p);
        }
    }
    let (mut out, mut todo, mut seen) = (Vec::new(), vec![root], HashSet::from([root]));
    while let Some(parent) = todo.pop() {
        for child in children.remove(&parent).unwrap_or_default() {
            if seen.insert(child.pid) {
                todo.push(child.pid);
                if !child.zombie {
                    out.push(child);
                }
            }
        }
    }
    Some(out)
}

/// A start time of one of the two forms `ProcInfo::start` takes, as numbers to compare.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum StartTime {
    /// Linux: `ticks:<n>`, clock ticks since boot.
    Ticks(u64),
    /// macOS: `<sec>.<usec>`, seconds and microseconds since the epoch.
    Micros(u64, u64),
}

/// `s` as a u64 when it is one or more plain ASCII digits, nothing else (no sign, no space).
fn plain_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

impl StartTime {
    fn parse(s: &str) -> Option<StartTime> {
        if let Some(ticks) = s.strip_prefix("ticks:") {
            return plain_u64(ticks).map(StartTime::Ticks);
        }
        let (sec, usec) = s.split_once('.')?;
        if usec.len() != 6 {
            return None;
        }
        Some(StartTime::Micros(plain_u64(sec)?, plain_u64(usec)?))
    }
}

/// Whether start time `a` is strictly earlier than start time `b`: `Some(false)` when they are
/// equal or `b` is earlier, `None` when they cannot be ordered. Each must be exactly one of
/// `ProcInfo::start`'s two forms, and both the same one: `ticks:<n>` (Linux), compared by `n`,
/// or `<sec>.<usec>` with exactly six digits after the point (macOS), compared by seconds and
/// then microseconds. Every number is one or more plain ASCII digits (leading zeros allowed)
/// that fits in a u64: no sign, no space, no empty part, nothing before or after. Anything else
/// (`"gone"`, `""`, `"1.5"`, a number too large) does not parse, and neither does a pair of the
/// two forms. So `started_before(s, s)` is `Some(false)` exactly when `s` parses.
pub fn started_before(a: &str, b: &str) -> Option<bool> {
    match (StartTime::parse(a)?, StartTime::parse(b)?) {
        (a @ StartTime::Ticks(_), b @ StartTime::Ticks(_))
        | (a @ StartTime::Micros(..), b @ StartTime::Micros(..)) => Some(a < b),
        _ => None,
    }
}

/// `pid`'s parent, its parent, and so on, nearest first, read from the process table; `pid`
/// itself is left out. `None` when the chain cannot be told: a link the table cannot read, or
/// a table that does not read this process back as itself (`ancestors_in`). The walk ends as
/// `ancestors_with` describes; here a pid has no parent when the table has no such process. A
/// zombie still has an entry, so it is walked through: its parent is the live process that
/// will reap it. The table is read one step at a time, so a process that leaves the table
/// mid-walk ends the chain there, and a pid reused mid-walk can bend it.
pub fn ancestors(pid: i32) -> Option<Vec<i32>> {
    ancestors_in(pid, getpid().as_raw_pid(), &sys::proc_lookup)
}

/// `ancestors`, with this process's pid `me` and the table's answers from `lookup`: `None`
/// when the table does not read this process back as itself (`reads_me`), or a link is
/// `Unreadable`. Pid 1 and a pid of 0 or less have no chain, whatever the table says.
fn ancestors_in(pid: i32, me: i32, lookup: &dyn Fn(i32) -> sys::Lookup) -> Option<Vec<i32>> {
    if pid <= 1 {
        return Some(Vec::new());
    }
    if !reads_me(me, lookup) {
        return None;
    }
    ancestors_with(pid, |p| match lookup(p) {
        sys::Lookup::Found(info) => Parent::Of(info.ppid),
        sys::Lookup::Missing => Parent::NoProcess,
        sys::Lookup::Unreadable => Parent::Unknown,
    })
}

/// What the table says of a process's parent, for `ancestors_with`.
enum Parent {
    /// The process's parent pid.
    Of(i32),
    /// There is no such process: the chain ends.
    NoProcess,
    /// The table cannot say: the chain cannot be told.
    Unknown,
}

/// `ancestors`, with each process's parent from `parent_of`. The walk starts at `pid` and adds
/// each parent in turn. It ends without adding the parent when `parent_of` says there is no
/// such process, when the parent is 0 (or less: no process), or when the parent is `pid` or
/// already in the chain (a cycle, or a process its own parent); and it ends just after adding
/// pid 1, whose parent is never asked. It is `None` as soon as `parent_of` cannot say. Pid 1
/// and a pid of 0 or less have no chain, and `parent_of` is not asked about them. Each round
/// adds a pid not yet in the chain, so the walk always ends.
fn ancestors_with(pid: i32, parent_of: impl Fn(i32) -> Parent) -> Option<Vec<i32>> {
    let mut chain = Vec::new();
    let mut current = pid;
    while current > 1 {
        let parent = match parent_of(current) {
            Parent::Of(parent) => parent,
            Parent::NoProcess => break,
            Parent::Unknown => return None,
        };
        if parent <= 0 || parent == pid || chain.contains(&parent) {
            break;
        }
        chain.push(parent);
        current = parent;
    }
    Some(chain)
}

/// An entry no environment can hold: an environment is a run of NUL-terminated entries, so a
/// correct reader never finds one with a NUL in it. A reader that does would find anything.
const IMPOSSIBLE_ENTRY: &[u8] = b"LEADHAND_TAG_SWEEP_CHECK=\0";

/// Whether `answer`, the environment reader's answer for `IMPOSSIBLE_ENTRY` in this process's
/// environment, is a failed self-check (`Some(true)`). The first failed one, by `said`, writes
/// one line saying so to `err`; later ones write nothing. A write error is ignored.
fn note_failed_self_check(
    answer: Option<bool>,
    err: &mut dyn std::io::Write,
    said: &std::sync::atomic::AtomicBool,
) -> bool {
    if answer != Some(true) {
        return false;
    }
    if !said.swap(true, std::sync::atomic::Ordering::Relaxed) {
        let _ = writeln!(
            err,
            "leadhand: the process-environment reader failed its self-check; tag sweeps are skipped"
        );
    }
    true
}

/// Whether this process has said its environment reader failed the self-check.
static SAID_FAILED_SELF_CHECK: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Why a tag sweep did not run (`tagged`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoSweep {
    /// The environment reader failed its self-check: its answers cannot be trusted.
    Environments,
    /// The process table could not be read, or does not read this process back as itself:
    /// what carries the tag is not known.
    Table,
}

/// This user's live processes whose initial environment holds `entry` (`NAME=value`), and
/// the pids of this user's live processes whose environment could not be read; never the
/// calling process (`procs.tagged_processes`). No sweep (`NoSweep`) when the process table
/// cannot be read or does not read this process back (`Table`, whatever else is wrong: it is
/// read first), or when the environment reader finds `IMPOSSIBLE_ENTRY` in this process's
/// environment (`Environments`: its answers cannot be trusted then, and a stop that swept on
/// them could signal anything; that failure is said once per process on stderr,
/// `note_failed_self_check`).
pub fn tagged(entry: &str) -> Result<(Vec<ProcInfo>, Vec<i32>), NoSweep> {
    tagged_bytes(entry.as_bytes())
}

/// `tagged`, for an entry given as bytes: a path in its value need not be UTF-8.
pub fn tagged_bytes(entry: &[u8]) -> Result<(Vec<ProcInfo>, Vec<i32>), NoSweep> {
    tagged_in(
        entry,
        getuid().as_raw(),
        &Source::live(),
        &sys::env_has,
        &|answer| note_failed_self_check(answer, &mut std::io::stderr(), &SAID_FAILED_SELF_CHECK),
    )
}

/// `tagged`, for the user `uid`, from `source`, with the environment reader `env_has`, and
/// `failed_check` deciding whether the reader's answer for `IMPOSSIBLE_ENTRY` in this
/// process's environment is a failed self-check.
fn tagged_in(
    entry: impl AsRef<[u8]>,
    uid: u32,
    source: &Source,
    env_has: &dyn Fn(i32, &[u8]) -> Option<bool>,
    failed_check: &dyn Fn(Option<bool>) -> bool,
) -> Result<(Vec<ProcInfo>, Vec<i32>), NoSweep> {
    let me = source.me;
    // The table first: when it cannot be read, what carries the tag is not known whatever the
    // environment reader says, and a stop must not be confirmed (parked finding 1).
    let table = source.table().ok_or(NoSweep::Table)?;
    if failed_check(env_has(me, IMPOSSIBLE_ENTRY)) {
        return Err(NoSweep::Environments);
    }
    let (mut found, mut unreadable) = (Vec::new(), Vec::new());
    for info in table {
        if info.zombie || info.pid == 0 || info.pid == me || info.uid != uid {
            continue;
        }
        match env_has(info.pid, entry.as_ref()) {
            Some(true) => found.push(info),
            Some(false) => {}
            // Still there with the same start time: alive, and unreadable. Otherwise gone.
            None => {
                let still = presence_with(Some(info.pid), Some(&info.start), me, source.lookup);
                if still == Presence::Alive {
                    unreadable.push(info.pid);
                }
            }
        }
    }
    Ok((found, unreadable))
}

/// Every live process in session `sid` (`sys::session_procs`, whose leader may have exited),
/// never a zombie and never this process; `None` when the table cannot be read or does not
/// read this process back as itself. Session 1 and a session of 0 or less are none Codex can
/// lead (a detached child leads its own, with its own pid): empty, whatever the table says.
pub fn in_session(sid: i32) -> Option<Vec<ProcInfo>> {
    in_session_in(sid, &Source::live())
}

/// `in_session`, from `source`.
fn in_session_in(sid: i32, source: &Source) -> Option<Vec<ProcInfo>> {
    if sid <= 1 {
        return Some(Vec::new());
    }
    if !source.reads_me() {
        return None;
    }
    let members = (source.session)(sid)?;
    Some(
        members
            .into_iter()
            .filter(|p| !p.zombie && p.pid != source.me)
            .collect(),
    )
}

/// Sends `sig` to process group `pgid` only while `owner`, its recorded leader, is alive with
/// its recorded start time and still in that group: while a live member holds it, the group
/// id cannot have been reused. Never this process's own group, nor 0 or 1. True when the
/// signal was sent.
pub fn signal_group_if_same(owner: &ProcId, pgid: i32, sig: Signal) -> bool {
    let target = group_target(
        owner,
        pgid,
        getpid().as_raw_pid(),
        getpgrp().as_raw_pid(),
        &sys::proc_lookup,
    );
    target.is_some_and(|group| kill_process_group(group, sig).is_ok())
}

/// The group `signal_group_if_same` signals, with this process's pid `me` and group
/// `own_group`, and the table's answers from `lookup`: only when the owner is `Alive` by the
/// checked answer (`judged`, the table reading this process back as itself included) and its
/// entry is in group `pgid`.
fn group_target(
    owner: &ProcId,
    pgid: i32,
    me: i32,
    own_group: i32,
    lookup: &dyn Fn(i32) -> sys::Lookup,
) -> Option<Pid> {
    if pgid <= 1 || pgid == own_group {
        return None;
    }
    match judged(Some(owner.pid), Some(&owner.start), me, lookup) {
        (Presence::Alive, Some(info)) if info.pgid == pgid => Pid::from_raw(pgid),
        _ => None,
    }
}

/// Sends `sig` to the process `id` names only while it is alive with its recorded start time
/// (`_Tracker.signal`'s per-process step, for a recorded process whose group was not
/// signalled). Never this process. True when the signal was sent.
pub fn signal_if_same(id: &ProcId, sig: Signal) -> bool {
    let target = signal_target(id, getpid().as_raw_pid(), &sys::proc_lookup);
    target.is_some_and(|pid| rustix::process::kill_process(pid, sig).is_ok())
}

/// The process `signal_if_same` signals, with this process's pid `me` and the table's answers
/// from `lookup`.
fn signal_target(id: &ProcId, me: i32, lookup: &dyn Fn(i32) -> sys::Lookup) -> Option<Pid> {
    if id.pid == me || presence_with(Some(id.pid), Some(&id.start), me, lookup) != Presence::Alive {
        return None;
    }
    Pid::from_raw(id.pid)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::ExitStatusExt;
    use std::process::{ChildStdin, Command, Stdio};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use rustix::process::getppid;

    use super::*;
    use crate::sys::tests::{Kid, sleeper};
    use crate::sys::{self, detach_session};

    fn me() -> i32 {
        getpid().as_raw_pid()
    }

    fn pids(procs: &[ProcInfo]) -> Vec<i32> {
        let mut out: Vec<i32> = procs.iter().map(|p| p.pid).collect();
        out.sort_unstable();
        out
    }

    /// `descendants(root)`, from a table that reads.
    #[track_caller]
    fn walk(root: i32) -> Vec<ProcInfo> {
        descendants(root).expect("the process table reads")
    }

    /// Polls `cond` for up to five seconds.
    fn eventually(mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// A unique `LEADHAND_TEST_TAG=…` entry: the pid, a process-wide counter (two tests in
    /// parallel can read the same clock time) and the time.
    fn unique_tag() -> String {
        static TAKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TAKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("LEADHAND_TEST_TAG=t-{}-{n}-{nanos}", me())
    }

    #[test]
    fn a_process_runs_the_file_the_kernel_says_it_runs() {
        let own = sys::exe_file(me()).expect("this process's file reads");
        assert_eq!(runs_file(me(), own), Some(true));
        let kid = sleeper(false);
        let theirs = sys::exe_file(kid.pid()).expect("a child's file reads");
        assert_eq!(runs_file(kid.pid(), theirs), Some(true));
        assert_eq!(runs_file(kid.pid(), own), Some(false));
        assert_eq!(runs_file(me(), theirs), Some(false));
        // A process that is gone runs nothing that can be read.
        let pid = kid.pid();
        drop(kid);
        assert_eq!(runs_file(pid, theirs), None);
    }

    #[test]
    fn unique_tags_never_repeat() {
        let tags: Vec<String> = std::thread::scope(|s| {
            let workers: Vec<_> = (0..4)
                .map(|_| s.spawn(|| (0..2500).map(|_| unique_tag()).collect::<Vec<_>>()))
                .collect();
            workers
                .into_iter()
                .flat_map(|w| w.join().unwrap())
                .collect()
        });
        let distinct: std::collections::HashSet<&String> = tags.iter().collect();
        assert_eq!(distinct.len(), tags.len());
    }

    /// Set in `detached_sleeper_parent_child`'s process only; unset in an ordinary run.
    const SLEEPER_PARENT: &str = "LEADHAND_PROCS_TEST_SLEEPER_PARENT";

    /// Not a test of its own: the child `parent_of_detached_sleeper` starts (this test binary,
    /// running this test alone). It starts `sleep 30` in a new session, prints its pid, and
    /// kills it when its stdin closes. Does nothing in an ordinary run.
    #[test]
    fn detached_sleeper_parent_child() {
        if std::env::var_os(SLEEPER_PARENT).is_none() {
            return;
        }
        let mut cmd = Command::new("sleep");
        cmd.arg("30").stdin(Stdio::null());
        detach_session(&mut cmd);
        let mut sleeper = cmd.spawn().expect("spawn sleep");
        // On a line of its own: libtest has printed `test <name> ... ` without a newline.
        println!("\nsleeper {}", sleeper.id());
        let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new());
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
    }

    /// What `kid` wrote on its stderr (a pipe), read to its end: for a failure's message only.
    fn stderr_of(kid: &mut Kid) -> String {
        let mut err = String::new();
        if let Some(mut pipe) = kid.0.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut pipe, &mut err);
        }
        err
    }

    /// For a failure's message: how `kid` ended and its stderr when it has exited, or nothing
    /// while it runs (its stderr would not end).
    fn ending_of(kid: &mut Kid) -> String {
        match kid.0.try_wait() {
            Ok(Some(status)) => {
                format!(
                    "the child exited ({status}); its stderr:\n{}",
                    stderr_of(kid)
                )
            }
            _ => String::new(),
        }
    }

    /// A child in a new session (this test binary, as `detached_sleeper_parent_child`) that
    /// starts `sleep 30` in another new session, prints its pid, and kills it when its stdin
    /// closes; with `tag` in its environment, if given. Returns the child, its stdin, and the
    /// grandchild's pid.
    fn parent_of_detached_sleeper(tag: Option<&str>) -> (Kid, ChildStdin, i32) {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "procs::tests::detached_sleeper_parent_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(SLEEPER_PARENT, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        if let Some((name, value)) = tag.and_then(|t| t.split_once('=')) {
            cmd.env(name, value);
        }
        detach_session(&mut cmd);
        let mut kid = Kid(cmd.spawn().expect("spawn the test binary"));
        let stdin = kid.0.stdin.take().unwrap();
        let mut out = BufReader::new(kid.0.stdout.take().unwrap());
        let mut line = String::new();
        while !line.starts_with("sleeper ") {
            line.clear();
            if out.read_line(&mut line).unwrap() == 0 {
                panic!(
                    "no sleeper line; the child's stderr:\n{}",
                    stderr_of(&mut kid)
                );
            }
        }
        let grandchild = line["sleeper ".len()..]
            .trim()
            .parse()
            .expect("the grandchild's pid");
        // The child's libtest summary is still to come: read it in the background so the
        // child never blocks on a full pipe.
        std::thread::spawn(move || std::io::copy(&mut out, &mut std::io::sink()));
        (kid, stdin, grandchild)
    }

    // ----------------------------------------------------------------------
    // The catalogue's `procs` rows (test_procs::ProcsTests)

    #[test]
    fn own_process_info() {
        let info = sys::proc_info(me()).expect("our own process is in the table");
        assert_eq!(info.pid, me());
        assert_eq!(info.ppid, Pid::as_raw(getppid()));
        assert_eq!(info.pgid, getpgrp().as_raw_pid());
        assert!(!info.zombie);
        assert_eq!(info.uid, getuid().as_raw());
    }

    #[test]
    fn start_time_is_stable_and_differs_between_processes() {
        let (a, b) = (sleeper(false), sleeper(false));
        let sa = identify(a.pid()).expect("a is alive").start;
        assert!(!sa.is_empty());
        assert_eq!(identify(a.pid()).unwrap().start, sa);
        assert_ne!(identify(me()).unwrap().start, sa);
        assert!(identify(b.pid()).is_some_and(|p| !p.start.is_empty()));
    }

    #[test]
    fn child_in_new_session_has_own_group_and_is_a_descendant() {
        let child = sleeper(true);
        let info = sys::proc_info(child.pid()).unwrap();
        assert_eq!((info.ppid, info.pgid), (me(), child.pid()));
        assert!(pids(&walk(me())).contains(&child.pid()));
        assert!(pids(&sys::all_procs().unwrap()).contains(&child.pid()));
    }

    #[test]
    fn same_process_checks_start_time_and_zombies() {
        let mut child = sleeper(false);
        let pid = child.pid();
        let start = identify(pid).unwrap().start;
        assert!(same_process(Some(pid), Some(&start)));
        assert!(!same_process(Some(pid), Some(&format!("{start}x"))));
        assert!(!same_process(Some(pid), None));
        assert!(!same_process(None, Some(&start)));
        assert!(!same_process(Some(pid), Some("")));
        child.0.kill().unwrap();
        // Killed but not yet reaped: a zombie counts as gone.
        assert!(eventually(|| !same_process(Some(pid), Some(&start))));
        child.0.wait().unwrap();
        assert_eq!(identify(pid), None);
        assert!(!pids(&walk(me())).contains(&pid));
    }

    // test_ps_fallback_parses_lstart_with_spaces is not ported (S2-R19): it tests the
    // Python's `ps` fallback, and Rust never runs `ps`.

    /// Set in `waiting_child`'s process only; unset in an ordinary run.
    pub(crate) const WAITING: &str = "LEADHAND_PROCS_TEST_WAITING";

    /// Not a test of its own: the tagged process `tagged_processes_finds_a_process_by_an_
    /// environment_entry` starts, and the processes `dispatch::own`'s `waiting_kid` starts (this
    /// test binary, running this test alone). It waits for its stdin to close, starting
    /// nothing. Does nothing in an ordinary run.
    #[test]
    fn waiting_child() {
        if std::env::var_os(WAITING).is_some() {
            let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new());
        }
    }

    #[test]
    fn tagged_processes_finds_a_process_by_an_environment_entry() {
        let tag = unique_tag();
        let (name, value) = tag.split_once('=').unwrap();
        // This test binary as `waiting_child`, with the entry also as an argument (a libtest
        // filter that names no test).
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "procs::tests::waiting_child",
            "--exact",
            "--test-threads=1",
            &format!("{name}={value}-argv"),
        ])
        .env(WAITING, "1")
        .env(name, value)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
        detach_session(&mut cmd);
        let mut p = Kid(cmd.spawn().expect("spawn the test binary"));
        let other = sleeper(true);
        std::thread::sleep(Duration::from_millis(200));
        let (found, _) = tagged(&tag).expect("environments are readable on Linux and macOS");
        assert_eq!(pids(&found), vec![p.pid()], "{}", ending_of(&mut p));
        assert_eq!(
            Some(found[0].start.clone()),
            identify(p.pid()).map(|i| i.start)
        );
        // An argument is not the environment.
        assert_eq!(tagged(&format!("{tag}-argv")).unwrap().0, vec![]);
        assert!(!pids(&tagged(&tag).unwrap().0).contains(&other.pid()));
    }

    #[test]
    fn missing_pid() {
        assert_eq!(sys::proc_info(0), None);
        assert_eq!(sys::proc_info((1 << 22) + 12345), None);
    }

    // ----------------------------------------------------------------------
    // Three answers: alive, gone, unknown

    /// This process's pid in a made-up table.
    const ME: i32 = 100;

    /// A made-up table entry: `pid` with start time `start`, a zombie or not.
    fn found(pid: i32, start: &str, zombie: bool) -> sys::Lookup {
        sys::Lookup::Found(ProcInfo {
            pid,
            ppid: 1,
            pgid: pid,
            start: start.into(),
            zombie,
            uid: 0,
        })
    }

    /// A made-up table: each pid's answer, and `Missing` for any other. This process (`ME`)
    /// reads back as itself unless `entries` says otherwise.
    fn made_up_table(entries: &[(i32, sys::Lookup)]) -> impl Fn(i32) -> sys::Lookup + use<> {
        let mut answers: HashMap<i32, sys::Lookup> = HashMap::from([(ME, found(ME, "me", false))]);
        answers.extend(entries.iter().cloned());
        move |pid| answers.get(&pid).cloned().unwrap_or(sys::Lookup::Missing)
    }

    /// The table most of these tests ask: pid 7 alive with start `s7`, pid 8 a zombie with
    /// start `s8`, pid 9 unreadable, and no other.
    fn sample_table() -> impl Fn(i32) -> sys::Lookup {
        made_up_table(&[
            (7, found(7, "s7", false)),
            (8, found(8, "s8", true)),
            (9, sys::Lookup::Unreadable),
        ])
    }

    #[test]
    fn session_presence_requires_current_membership_and_original_identity() {
        use rustix::io::Errno;
        let same = Ok(Pid::from_raw(70).unwrap());
        for (session, info, want) in [
            (same, found(7, "s7", false), Presence::Alive),
            (
                Ok(Pid::from_raw(71).unwrap()),
                found(7, "s7", false),
                Presence::Gone,
            ),
            (Err(Errno::SRCH), found(7, "s7", false), Presence::Gone),
            (Err(Errno::ACCESS), found(7, "s7", false), Presence::Unknown),
            (Err(Errno::INTR), found(7, "s7", false), Presence::Unknown),
            (same, sys::Lookup::Missing, Presence::Gone),
            (same, sys::Lookup::Unreadable, Presence::Unknown),
            (same, found(7, "reused", false), Presence::Gone),
            (same, found(7, "s7", true), Presence::Gone),
        ] {
            let lookup = made_up_table(&[(7, info.clone())]);
            assert_eq!(
                session_presence_with(7, "s7", 70, ME, &lookup, &|pid| {
                    assert_eq!(pid.as_raw_pid(), 7);
                    session
                }),
                want,
                "{session:?}, {info:?}"
            );
        }
        let blind = made_up_table(&[(ME, sys::Lookup::Unreadable), (7, found(7, "s7", false))]);
        assert_eq!(
            session_presence_with(7, "s7", 70, ME, &blind, &|_| same),
            Presence::Unknown
        );
        for (pid, sid) in [(0, 70), (-1, 70), (7, 0), (7, -1), (7, 1)] {
            assert_eq!(
                session_presence_with(
                    pid,
                    "s7",
                    sid,
                    ME,
                    &|_| panic!("invalid identity read"),
                    &|_| panic!("invalid session read")
                ),
                Presence::Gone,
            );
        }
    }

    #[test]
    fn session_presence_reads_membership_before_final_identity() {
        use std::cell::{Cell, RefCell};
        for reused in [false, true] {
            let membership_read = Cell::new(false);
            let calls = RefCell::new(Vec::new());
            let answer = session_presence_with(
                7,
                "s7",
                70,
                ME,
                &|pid| {
                    assert!(membership_read.get(), "identity checked before membership");
                    calls.borrow_mut().push(pid);
                    match pid {
                        ME => found(ME, "me", false),
                        7 => found(7, if reused { "reused" } else { "s7" }, false),
                        _ => panic!("unexpected lookup {pid}"),
                    }
                },
                &|pid| {
                    assert_eq!(pid.as_raw_pid(), 7);
                    assert!(calls.borrow().is_empty());
                    membership_read.set(true);
                    Ok(Pid::from_raw(70).unwrap())
                },
            );
            assert_eq!(
                answer,
                if reused {
                    Presence::Gone
                } else {
                    Presence::Alive
                }
            );
            assert_eq!(*calls.borrow(), [ME, 7]);
        }
    }

    #[test]
    fn presence_is_alive_only_with_the_recorded_start() {
        let table = sample_table();
        let ask = |pid: i32, start: &str| presence_with(Some(pid), Some(start), ME, &table);
        assert_eq!(ask(7, "s7"), Presence::Alive);
        assert_eq!(ask(ME, "me"), Presence::Alive);
        // Another start time: the pid is another process's now.
        assert_eq!(ask(7, "s7x"), Presence::Gone);
        assert_eq!(ask(7, "s"), Presence::Gone);
        // A zombie, even with its start time; and a pid not in the table.
        assert_eq!(ask(8, "s8"), Presence::Gone);
        assert_eq!(ask(4242, "s7"), Presence::Gone);
    }

    #[test]
    fn presence_without_a_pid_or_a_start_is_gone() {
        let table = sample_table();
        assert_eq!(
            presence_with(Some(7), Some("s7"), ME, &table),
            Presence::Alive,
            "the control"
        );
        for (pid, start) in [
            (None, Some("s7")),
            (Some(0), Some("s7")),
            (Some(-1), Some("s7")),
            (Some(7), None),
            (Some(7), Some("")),
            (None, None),
        ] {
            assert_eq!(
                presence_with(pid, start, ME, &table),
                Presence::Gone,
                "{pid:?} {start:?}"
            );
        }
        // A table that does not read this process back (ruling S1-R23): a record with no pid
        // is gone whatever the table says, since there is no process it could name; one with
        // a pid and no start is not to be told.
        for me_as in [
            sys::Lookup::Unreadable,
            sys::Lookup::Missing,
            found(ME + 1, "me", false),
        ] {
            let blind = made_up_table(&[(ME, me_as.clone())]);
            for (pid, start, want) in [
                (None, Some("s7"), Presence::Gone),
                (None, None, Presence::Gone),
                (Some(0), Some("s7"), Presence::Gone),
                (Some(-1), Some("s7"), Presence::Gone),
                (Some(7), Some(""), Presence::Unknown),
                (Some(7), None, Presence::Unknown),
            ] {
                assert_eq!(
                    presence_with(pid, start, ME, &blind),
                    want,
                    "this process {me_as:?}: {pid:?} {start:?}"
                );
            }
        }
    }

    #[test]
    fn nothing_is_signalled_when_the_table_does_not_read_this_process_back() {
        // Pid 7 leads group 7 with start s7, in a table whose other answers are right.
        let owner = ProcId {
            pid: 7,
            start: "s7".into(),
        };
        let with_me =
            |me_as: sys::Lookup| made_up_table(&[(ME, me_as), (7, found(7, "s7", false))]);
        let good = with_me(found(ME, "me", false));
        let own_group = 99;
        assert_eq!(
            group_target(&owner, 7, ME, own_group, &good),
            Pid::from_raw(7),
            "the control: the group"
        );
        assert_eq!(
            signal_target(&owner, ME, &good),
            Pid::from_raw(7),
            "the control: the process"
        );
        for (what, me_as) in [
            ("missing", sys::Lookup::Missing),
            ("unreadable", sys::Lookup::Unreadable),
            ("another pid's record", found(ME + 1, "me", false)),
        ] {
            let table = with_me(me_as);
            assert_eq!(
                group_target(&owner, 7, ME, own_group, &table),
                None,
                "this process {what}: the group"
            );
            assert_eq!(
                signal_target(&owner, ME, &table),
                None,
                "this process {what}: the process"
            );
        }
        // And, the table reading as itself, what was refused before still is: another start,
        // another group, a zombie, an unreadable owner, this process's own group or process,
        // and groups 0 and 1.
        let stale = ProcId {
            pid: 7,
            start: "s7x".into(),
        };
        assert_eq!(group_target(&stale, 7, ME, own_group, &good), None);
        assert_eq!(signal_target(&stale, ME, &good), None);
        assert_eq!(group_target(&owner, 8, ME, own_group, &good), None);
        let zombie = made_up_table(&[(7, found(7, "s7", true))]);
        assert_eq!(group_target(&owner, 7, ME, own_group, &zombie), None);
        assert_eq!(signal_target(&owner, ME, &zombie), None);
        let unreadable = made_up_table(&[(7, sys::Lookup::Unreadable)]);
        assert_eq!(group_target(&owner, 7, ME, own_group, &unreadable), None);
        assert_eq!(signal_target(&owner, ME, &unreadable), None);
        assert_eq!(group_target(&owner, 7, ME, 7, &good), None);
        for pgid in [0, 1] {
            assert_eq!(group_target(&owner, pgid, ME, own_group, &good), None);
        }
        let me = ProcId {
            pid: ME,
            start: "me".into(),
        };
        assert_eq!(signal_target(&me, ME, &good), None);
    }

    /// A made-up source for the finders: `lookup` for one process, `listing` as the whole table
    /// (`None`: it cannot be read) and as every session's listing.
    fn made_up_source<'a>(
        lookup: &'a dyn Fn(i32) -> sys::Lookup,
        listing: &'a dyn Fn() -> Option<Vec<ProcInfo>>,
        session: &'a dyn Fn(i32) -> Option<Vec<ProcInfo>>,
    ) -> Source<'a> {
        Source {
            me: ME,
            lookup,
            all: listing,
            session,
        }
    }

    /// A made-up table entry for a listing: `pid`, its parent `ppid`, a zombie or not.
    fn listed(pid: i32, ppid: i32, zombie: bool) -> ProcInfo {
        ProcInfo {
            pid,
            ppid,
            pgid: pid,
            start: format!("s{pid}"),
            zombie,
            uid: 0,
        }
    }

    /// The environment reader's self-check, passed or failed, for `tagged_in`.
    fn check_passes(_: Option<bool>) -> bool {
        false
    }
    fn check_fails(_: Option<bool>) -> bool {
        true
    }

    #[test]
    fn a_sweep_that_cannot_read_the_table_is_not_stopped_whatever_the_environments_say() {
        // Parked finding 1: with both the table and the environment reader's self-check
        // failing, the sweep must say the table could not be read (the stop is then not
        // confirmed), never only that the environments could not be trusted (which confirms a
        // stop with nothing swept).
        let lookup = made_up_table(&[]);
        let no_table = || None;
        let readable = || Some(vec![listed(ME, 1, false), listed(7, 1, false)]);
        let no_session = |_: i32| None;
        let env = |_: i32, _: &[u8]| Some(false);
        let blind = made_up_source(&lookup, &no_table, &no_session);
        assert_eq!(
            tagged_in("A=1", 0, &blind, &env, &check_passes),
            Err(NoSweep::Table),
            "the control: the table alone"
        );
        let sighted = made_up_source(&lookup, &readable, &no_session);
        assert_eq!(
            tagged_in("A=1", 0, &sighted, &env, &check_fails),
            Err(NoSweep::Environments),
            "the control: the self-check alone"
        );
        assert_eq!(
            tagged_in("A=1", 0, &blind, &env, &check_fails),
            Err(NoSweep::Table),
            "both"
        );
    }

    #[test]
    fn a_table_that_does_not_read_this_process_back_finds_nothing() {
        // Parked finding 2: a table that answers, but not about this process (a `/proc` of
        // another pid namespace), is no table to the three finders: each says it could not
        // read it, so a stop that finds nothing there is not confirmed.
        let listing = || {
            Some(vec![
                listed(ME, 1, false),
                listed(7, 1, false),
                listed(8, 7, false),
                listed(9, 8, false),
            ])
        };
        let session = |_: i32| Some(vec![listed(7, 1, false), listed(8, 7, false)]);
        let env = |pid: i32, _: &[u8]| Some(pid == 8);
        // What each finder makes of the table, this process read back as `me_as`: the walk
        // below 7, the tag sweep, and session 7.
        let finds = |me_as: sys::Lookup| {
            let lookup = made_up_table(&[(ME, me_as)]);
            let source = made_up_source(&lookup, &listing, &session);
            (
                descendants_in(7, &source).as_deref().map(pids),
                tagged_in("A=1", 0, &source, &env, &check_passes).map(|(found, _)| pids(&found)),
                in_session_in(7, &source).as_deref().map(pids),
            )
        };
        assert_eq!(
            finds(found(ME, "me", false)),
            (Some(vec![8, 9]), Ok(vec![8]), Some(vec![7, 8])),
            "the control: this process read back"
        );
        for (what, me_as) in [
            ("missing", sys::Lookup::Missing),
            ("unreadable", sys::Lookup::Unreadable),
            ("another pid's record", found(ME + 1, "me", false)),
        ] {
            assert_eq!(
                finds(me_as),
                (None, Err(NoSweep::Table), None),
                "this process {what}"
            );
        }
    }

    #[test]
    fn a_session_sweep_lists_its_live_processes_but_this_one() {
        // A session's live processes, as the platform lists them: never a zombie, never this
        // process; the session asked for is the one listed.
        let lookup = made_up_table(&[]);
        let no_table = || None;
        let asked = std::cell::Cell::new(0);
        let session = |sid: i32| {
            asked.set(sid);
            Some(vec![
                listed(30, 1, false),
                listed(ME, 1, false),
                listed(31, 30, true),
                listed(32, 30, false),
            ])
        };
        let source = made_up_source(&lookup, &no_table, &session);
        assert_eq!(
            in_session_in(30, &source).as_deref().map(pids),
            Some(vec![30, 32])
        );
        assert_eq!(asked.get(), 30);
        // A listing that cannot be read.
        let unreadable = |_: i32| None;
        let source = made_up_source(&lookup, &no_table, &unreadable);
        assert_eq!(in_session_in(30, &source), None);
        // Session 1 and a session of 0 or less are none Codex can lead: empty, whatever the
        // table says, and never asked for.
        asked.set(0);
        let blind = made_up_table(&[(ME, sys::Lookup::Unreadable)]);
        for sid in [1, 0, -3] {
            for lookup in [&lookup, &blind] {
                let source = made_up_source(lookup, &no_table, &session);
                assert_eq!(in_session_in(sid, &source), Some(vec![]), "session {sid}");
            }
        }
        assert_eq!(asked.get(), 0, "a session of 1 or less was listed");
    }

    #[test]
    fn an_unreadable_record_is_unknown() {
        let table = sample_table();
        assert_eq!(
            presence_with(Some(9), Some("s9"), ME, &table),
            Presence::Unknown
        );
        assert_eq!(
            presence_with(Some(9), Some("s7"), ME, &table),
            Presence::Unknown
        );
    }

    #[test]
    fn a_table_that_does_not_read_this_process_back_is_unknown_for_every_pid() {
        let me_as = |answer: sys::Lookup| {
            made_up_table(&[
                (ME, answer),
                (7, found(7, "s7", false)),
                (8, found(8, "s8", true)),
                (9, sys::Lookup::Unreadable),
            ])
        };
        for (what, answer) in [
            ("missing", sys::Lookup::Missing),
            ("unreadable", sys::Lookup::Unreadable),
            ("another pid's record", found(ME + 1, "me", false)),
        ] {
            let table = me_as(answer);
            for (pid, start) in [
                (7, "s7"),
                (7, "s7x"),
                (8, "s8"),
                (9, "s9"),
                (4242, "s"),
                (ME, "me"),
            ] {
                assert_eq!(
                    presence_with(Some(pid), Some(start), ME, &table),
                    Presence::Unknown,
                    "this process {what}: pid {pid} {start:?}"
                );
            }
        }
    }

    // ----------------------------------------------------------------------
    // The brief's own tests

    /// `procs-start-times.json`: process-table records of a `sleep` child, with what the
    /// reference's parser derives from each (`info`) and the start string it reports
    /// (`start_time`, none for a zombie or an unreadable record).
    #[derive(Deserialize)]
    struct Samples {
        // Each platform reads its own samples.
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        linux_stat: Vec<Sample>,
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        macos_kinfo: Vec<Sample>,
    }

    #[derive(Deserialize)]
    struct Sample {
        name: String,
        pid: i32,
        /// A `/proc/<pid>/stat` line, a surrogate escape for each byte that is not UTF-8.
        #[serde(default)]
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        stat: Option<crate::wire::PyStr>,
        /// A `KERN_PROC_PID` buffer, in hex.
        #[serde(default)]
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        kinfo: Option<String>,
        info: Option<Derived>,
        start_time: Option<String>,
    }

    #[derive(Debug, PartialEq, Deserialize)]
    struct Derived {
        pid: i32,
        ppid: i32,
        pgid: i32,
        start: String,
        zombie: bool,
    }

    /// The samples of this platform's format, as the bytes the platform gives.
    fn platform_samples(samples: &Samples) -> Vec<(&Sample, Vec<u8>)> {
        #[cfg(target_os = "linux")]
        let (mine, raw) = (&samples.linux_stat, |s: &Sample| {
            use std::os::unix::ffi::OsStringExt;
            s.stat
                .as_ref()
                .expect("a stat line")
                .to_os()
                .unwrap()
                .into_vec()
        });
        #[cfg(target_os = "macos")]
        let (mine, raw) = (&samples.macos_kinfo, |s: &Sample| {
            let hex = s.kinfo.as_deref().expect("a kinfo buffer");
            (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect::<Vec<u8>>()
        });
        mine.iter().map(|s| (s, raw(s))).collect()
    }

    /// The start string's form on this platform: `"<sec>.<usec:06>"` on macOS,
    /// `"ticks:<n>"` on Linux.
    fn start_has_platform_form(start: &str) -> bool {
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if cfg!(target_os = "linux") {
            start.strip_prefix("ticks:").is_some_and(digits)
        } else {
            start
                .split_once('.')
                .is_some_and(|(sec, usec)| digits(sec) && usec.len() == 6 && digits(usec))
        }
    }

    /// A start time Rust reads is byte-identical to the one the reference reads from the same
    /// record, so either implementation can verify the other's recorded identities: Rust's
    /// pure parser derives, from each recorded sample of this platform's format, what the
    /// reference derived from it. And a live child's start time, so read, identifies it.
    #[test]
    fn start_time_parsers_match_reference_samples() {
        let samples: Samples = serde_json::from_slice(&crate::wire::tests::read_reference(
            "procs-start-times.json",
        ))
        .unwrap();
        let mine = platform_samples(&samples);
        assert!(mine.len() >= 5, "too few samples for this platform");
        assert!(
            mine.iter().any(|(s, _)| s.start_time.is_some()),
            "no sample the reference could read"
        );
        for (s, raw) in &mine {
            let got = sys::parse_record(s.pid, raw);
            let derived = got.as_ref().map(|i| Derived {
                pid: i.pid,
                ppid: i.ppid,
                pgid: i.pgid,
                start: i.start.clone(),
                zombie: i.zombie,
            });
            assert_eq!(derived, s.info, "{}", s.name);
            let start = got.filter(|i| !i.zombie).map(|i| i.start);
            assert_eq!(start, s.start_time, "{}", s.name);
        }

        let kid = sleeper(false);
        let id = identify(kid.pid()).expect("the child is alive");
        assert!(start_has_platform_form(&id.start), "{}", id.start);
        assert!(same_process(Some(kid.pid()), Some(&id.start)));
    }

    #[test]
    fn zombie_counts_as_gone() {
        let mut child = sleeper(false);
        let pid = child.pid();
        let start = identify(pid).unwrap().start;
        child.0.kill().unwrap();
        assert!(
            eventually(|| sys::proc_info(pid).is_some_and(|i| i.zombie)),
            "killed and not reaped: in the table as a zombie"
        );
        assert_eq!(identify(pid), None);
        assert!(!same_process(Some(pid), Some(&start)));
        assert!(!pids(&walk(me())).contains(&pid));
        let owner = ProcId { pid, start };
        assert!(!signal_group_if_same(&owner, pid, Signal::TERM));
        child.0.wait().unwrap();
        assert_eq!(sys::proc_info(pid), None);
    }

    /// Set in `main_thread_ends_alone_child`'s process only; unset in an ordinary run.
    #[cfg(target_os = "linux")]
    const MAIN_ENDS: &str = "LEADHAND_PROCS_TEST_MAIN_THREAD_ENDS";

    /// Not a test of its own: the child `a_zombie_leader_with_a_live_thread_is_alive` starts
    /// (this test binary, running this test alone). Its main thread ends alone, so its leader
    /// is a zombie; it says so, and this thread, the one left, sleeps until its stdin closes,
    /// then ends the process. Does nothing in an ordinary run.
    #[cfg(target_os = "linux")]
    #[test]
    fn main_thread_ends_alone_child() {
        if std::env::var_os(MAIN_ENDS).is_none() {
            return;
        }
        if let Err(e) = sys::end_main_thread_alone() {
            println!("\nfailed: {e}");
            std::process::exit(1);
        }
        // On a line of its own: libtest has printed `test <name> ... ` without a newline.
        println!("\nmain thread ended");
        let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new());
        std::process::exit(0);
    }

    /// A process whose leader has exited while another thread of it sleeps (a program whose
    /// main thread ended with `pthread_exit`) reads `Z` in `/proc/<pid>/stat`, but it still
    /// runs, and holds its files and locks: alive, and identified.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_zombie_leader_with_a_live_thread_is_alive() {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "procs::tests::main_thread_ends_alone_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(MAIN_ENDS, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut kid = Kid(cmd.spawn().expect("spawn the test binary"));
        let pid = kid.pid();
        let start = identify(pid).expect("the child is alive").start;
        // Its lines, read in the background: a child stuck with its main thread gone fails
        // this test after 30 s (the child is killed when `kid` drops) instead of hanging it.
        let out = BufReader::new(kid.0.stdout.take().unwrap());
        let (lines, said) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                if lines.send(line).is_err() {
                    break;
                }
            }
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match said.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(line) if line.trim() == "main thread ended" => break,
                Ok(line) if line.starts_with("failed: ") => {
                    panic!("{line}\n{}", ending_of(&mut kid))
                }
                Ok(_) => {}
                Err(e) => panic!(
                    "no word from the child ({e}) within 30 s\n{}",
                    ending_of(&mut kid)
                ),
            }
        }
        // The scene: the leader reads as a zombie, and another thread of the process lives.
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let state = stat[stat.rfind(')').unwrap() + 2..]
            .split_whitespace()
            .next();
        assert_eq!(state, Some("Z"), "{stat}");
        assert!(kid.0.try_wait().unwrap().is_none(), "the child exited");
        assert_eq!(presence(Some(pid), Some(&start)), Presence::Alive);
        assert_eq!(
            identify(pid),
            Some(ProcId {
                pid,
                start: start.clone()
            })
        );
        assert!(same_process(Some(pid), Some(&start)));
        assert!(walk(me()).iter().any(|p| p.pid == pid && !p.zombie));
        drop(kid.0.stdin.take());
    }

    #[test]
    fn descendants_found_across_groups() {
        let (child, stdin, grandchild) = parent_of_detached_sleeper(None);
        let infos = walk(me());
        let child_info = infos
            .iter()
            .find(|p| p.pid == child.pid())
            .expect("the child");
        let grand_info = infos
            .iter()
            .find(|p| p.pid == grandchild)
            .expect("the grandchild");
        assert_eq!(child_info.pgid, child.pid());
        assert_eq!(
            (grand_info.ppid, grand_info.pgid),
            (child.pid(), grandchild)
        );
        assert_eq!(pids(&walk(child.pid())), vec![grandchild]);
        assert_eq!(walk(grandchild), vec![]);
        drop(stdin);
        let mut child = child;
        assert!(child.0.wait().unwrap().success());
        assert!(!pids(&walk(me())).contains(&grandchild));
    }

    #[test]
    fn tagged_finds_env_entry() {
        // The dispatch case: a descendant in another session inherits the tag.
        let tag = unique_tag();
        let (child, stdin, grandchild) = parent_of_detached_sleeper(Some(&tag));
        let untagged = sleeper(true);
        let (found, _) = tagged(&tag).unwrap();
        let mut want = vec![child.pid(), grandchild];
        want.sort_unstable();
        assert_eq!(pids(&found), want);
        // Only the whole entry matches.
        assert_eq!(tagged(&tag[..tag.len() - 1]).unwrap().0, vec![]);
        assert_eq!(tagged("LEADHAND_TEST_TAG").unwrap().0, vec![]);
        assert!(!pids(&found).contains(&untagged.pid()));
        // Never this process, even when it carries the entry.
        let path = std::env::var("PATH").unwrap();
        assert!(!pids(&tagged(&format!("PATH={path}")).unwrap().0).contains(&me()));
        drop(stdin);
        let mut child = child;
        child.0.wait().unwrap();
        assert!(eventually(|| tagged(&tag).unwrap().0.is_empty()));
    }

    #[test]
    fn a_tag_sweep_matches_an_entry_that_is_not_utf_8_byte_for_byte() {
        use std::os::unix::ffi::OsStrExt;

        // A value that is a path can hold bytes that are no UTF-8.
        let text = unique_tag();
        let (name, unique) = text.split_once('=').unwrap();
        let value = [unique.as_bytes(), b"-\xff\xfe"].concat();
        let mut cmd = Command::new("sleep");
        cmd.arg("30")
            .stdin(Stdio::null())
            .env(name, std::ffi::OsStr::from_bytes(&value));
        let kid = Kid(cmd.spawn().expect("spawn sleep"));
        let entry = [name.as_bytes(), b"=", value.as_slice()].concat();
        let (found, _) = tagged_bytes(&entry).unwrap();
        assert_eq!(pids(&found), [kid.pid()]);
        // The text those bytes would be shown as is another entry, which nothing carries.
        let shown = String::from_utf8_lossy(&entry).into_owned();
        assert_eq!(tagged(&shown).unwrap().0, vec![]);
    }

    #[test]
    fn sweep_check_reads_this_process_and_finds_no_impossible_entry() {
        // `tagged`'s check guards only while this process's own environment can be read: a
        // `None` here would leave a reader that finds anything unchecked.
        assert_eq!(sys::env_has(me(), IMPOSSIBLE_ENTRY), Some(false));
    }

    #[test]
    fn a_failed_self_check_says_so_once() {
        let said = std::sync::atomic::AtomicBool::new(false);
        let mut err = Vec::new();
        assert!(note_failed_self_check(Some(true), &mut err, &said));
        assert!(note_failed_self_check(Some(true), &mut err, &said));
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "leadhand: the process-environment reader failed its self-check; tag sweeps are skipped\n"
        );
        for answer in [Some(false), None] {
            let said = std::sync::atomic::AtomicBool::new(false);
            let mut err = Vec::new();
            assert!(!note_failed_self_check(answer, &mut err, &said));
            assert!(err.is_empty());
        }
    }

    #[test]
    fn signal_group_if_same_needs_a_live_matching_leader() {
        let mut kid = sleeper(true);
        let pid = kid.pid();
        let owner = identify(pid).unwrap();
        let other = sleeper(true);
        let stale = ProcId {
            pid,
            start: format!("{}x", owner.start),
        };
        assert!(
            !signal_group_if_same(&stale, pid, Signal::TERM),
            "a stale identity"
        );
        assert!(
            !signal_group_if_same(&owner, other.pid(), Signal::TERM),
            "a group the owner is not in"
        );
        // Never our own group, nor 0 or 1. SIGCHLD, ignored by default, in case it were sent.
        let mine = identify(me()).unwrap();
        assert!(!signal_group_if_same(
            &mine,
            getpgrp().as_raw_pid(),
            Signal::CHILD
        ));
        assert!(!signal_group_if_same(&mine, 0, Signal::CHILD));
        assert!(!signal_group_if_same(&mine, 1, Signal::CHILD));
        assert_eq!(kid.0.try_wait().unwrap(), None, "nothing was signalled");

        assert!(signal_group_if_same(&owner, pid, Signal::TERM));
        assert_eq!(kid.0.wait().unwrap().signal(), Some(Signal::TERM.as_raw()));
        assert!(!signal_group_if_same(&owner, pid, Signal::TERM), "gone");
        let mut other = other;
        assert_eq!(other.0.try_wait().unwrap(), None);
    }

    #[test]
    fn signal_if_same_needs_the_recorded_start_time() {
        let mut kid = sleeper(false);
        let pid = kid.pid();
        let id = identify(pid).unwrap();
        let stale = ProcId {
            pid,
            start: format!("{}x", id.start),
        };
        assert!(!signal_if_same(&stale, Signal::TERM), "a stale identity");
        // Never this process. SIGCHLD, ignored by default, in case it were sent.
        assert!(!signal_if_same(&identify(me()).unwrap(), Signal::CHILD));
        assert_eq!(kid.0.try_wait().unwrap(), None, "nothing was signalled");
        assert!(signal_if_same(&id, Signal::TERM));
        assert_eq!(kid.0.wait().unwrap().signal(), Some(Signal::TERM.as_raw()));
        assert!(!signal_if_same(&id, Signal::TERM), "gone");
    }

    // ----------------------------------------------------------------------
    // Ordering start times, and the parent chain

    #[test]
    fn started_before_orders_linux_ticks_by_value() {
        assert_eq!(started_before("ticks:5", "ticks:6"), Some(true));
        assert_eq!(started_before("ticks:6", "ticks:5"), Some(false));
        assert_eq!(started_before("ticks:5", "ticks:5"), Some(false));
        // By value, not by text: "ticks:10" sorts before "ticks:9" as a string.
        assert_eq!(started_before("ticks:9", "ticks:10"), Some(true));
        assert_eq!(started_before("ticks:10", "ticks:9"), Some(false));
        assert_eq!(started_before("ticks:0", "ticks:1"), Some(true));
        // Leading zeros parse.
        assert_eq!(started_before("ticks:05", "ticks:6"), Some(true));
        // The largest u64 still parses.
        assert_eq!(
            started_before("ticks:18446744073709551614", "ticks:18446744073709551615"),
            Some(true)
        );
    }

    #[test]
    fn started_before_orders_macos_seconds_then_microseconds() {
        assert_eq!(
            started_before("1700000000.000042", "1700000000.000043"),
            Some(true)
        );
        assert_eq!(
            started_before("1700000000.000043", "1700000000.000042"),
            Some(false)
        );
        assert_eq!(
            started_before("1700000000.000042", "1700000000.000042"),
            Some(false)
        );
        // Seconds decide before microseconds, by value: "10.000000" sorts before "9.999999"
        // as a string.
        assert_eq!(started_before("9.999999", "10.000000"), Some(true));
        assert_eq!(started_before("10.000000", "9.999999"), Some(false));
        assert_eq!(started_before("1.999999", "2.000000"), Some(true));
        assert_eq!(started_before("2.000000", "1.999999"), Some(false));
        assert_eq!(started_before("0.000000", "0.000001"), Some(true));
        assert_eq!(
            started_before("18446744073709551614.999999", "18446744073709551615.000000"),
            Some(true)
        );
    }

    #[test]
    fn started_before_refuses_mixed_formats_and_anything_else() {
        // The control: two well-formed starts of one format are ordered.
        assert_eq!(started_before("1.500000", "1.600000"), Some(true));
        assert_eq!(started_before("ticks:5", "1.000000"), None);
        assert_eq!(started_before("1.000000", "ticks:5"), None);
        assert_eq!(started_before("gone", "ticks:5"), None);
        assert_eq!(started_before("", ""), None);
        assert_eq!(started_before("1.5", "1.6"), None);
        let malformed = [
            "",
            "gone",
            "ticks:",
            "ticks:+5",
            "ticks:-5",
            "ticks: 5",
            " ticks:5",
            "ticks:5 ",
            "ticks:5x",
            "ticks:0x5",
            "TICKS:5",
            "ticks5",
            "ticks:\u{0665}",
            "ticks:1.000000",
            "ticks:18446744073709551616",
            "1",
            "1.",
            ".000000",
            "1.5",
            "1.00000",
            "1.0000000",
            "+1.000000",
            "-1.000000",
            "1.+00000",
            "1.-00000",
            " 1.000000",
            "1.000000 ",
            "1. 00000",
            "1,000000",
            "1.000000.0",
            "1.00000a",
            "1.0000\u{0665}",
            "18446744073709551616.000000",
        ];
        for bad in malformed {
            for good in ["ticks:5", "1.000000"] {
                assert_eq!(started_before(bad, good), None, "{bad:?} before {good:?}");
                assert_eq!(started_before(good, bad), None, "{good:?} before {bad:?}");
            }
            assert_eq!(started_before(bad, bad), None, "{bad:?} before itself");
        }
    }

    /// A process table as a parent lookup: each `(pid, ppid)` pair, and no such process for any
    /// other pid.
    fn table(pairs: &[(i32, i32)]) -> impl Fn(i32) -> Parent + use<> {
        unreadable_at(pairs, &[])
    }

    /// `table`, and the pids `unknown` whose entry cannot be read.
    fn unreadable_at(pairs: &[(i32, i32)], unknown: &[i32]) -> impl Fn(i32) -> Parent + use<> {
        let parents: HashMap<i32, i32> = pairs.iter().copied().collect();
        let unknown = unknown.to_vec();
        move |pid| match parents.get(&pid) {
            Some(&ppid) => Parent::Of(ppid),
            None if unknown.contains(&pid) => Parent::Unknown,
            None => Parent::NoProcess,
        }
    }

    /// `ancestors_with`'s chain, from a lookup that can say every link.
    #[track_caller]
    fn walked(pid: i32, parent_of: impl Fn(i32) -> Parent) -> Vec<i32> {
        ancestors_with(pid, parent_of).expect("every link can be read")
    }

    #[test]
    fn ancestors_with_is_unknown_at_a_link_the_table_cannot_read() {
        // The control: with every link read, a chain.
        assert_eq!(
            ancestors_with(7, unreadable_at(&[(7, 3), (3, 4), (4, 1)], &[])),
            Some(vec![3, 4, 1])
        );
        // A link that cannot be read anywhere on the way makes the chain unknown: it is not cut
        // short there, as a missing one is.
        for unknown in [7, 3, 4] {
            let mut pairs = vec![(7, 3), (3, 4), (4, 1)];
            pairs.retain(|(pid, _)| *pid != unknown);
            assert_eq!(
                ancestors_with(7, unreadable_at(&pairs, &[unknown])),
                None,
                "pid {unknown} unreadable"
            );
        }
        // Nothing is asked past a link that ends the chain, nor of pid 1.
        assert_eq!(
            ancestors_with(7, unreadable_at(&[(7, 3), (3, 0)], &[0])),
            Some(vec![3])
        );
        assert_eq!(
            ancestors_with(7, unreadable_at(&[(7, 1)], &[1])),
            Some(vec![1])
        );
    }

    #[test]
    fn ancestors_are_unknown_when_the_table_does_not_read_this_process_back() {
        let chain = |me_as: sys::Lookup| {
            let table =
                made_up_table(&[(ME, me_as), (7, with_parent(7, 3)), (3, with_parent(3, 1))]);
            ancestors_in(7, ME, &table)
        };
        assert_eq!(chain(with_parent(ME, 1)), Some(vec![3, 1]), "the control");
        for (what, me_as) in [
            ("missing", sys::Lookup::Missing),
            ("unreadable", sys::Lookup::Unreadable),
            ("another pid's record", with_parent(ME + 1, 1)),
        ] {
            assert_eq!(chain(me_as), None, "this process {what}");
        }
        // Pid 1 and a pid of 0 or less have no chain, whatever the table says.
        let blind = made_up_table(&[(ME, sys::Lookup::Unreadable)]);
        for pid in [1, 0, -3] {
            assert_eq!(ancestors_in(pid, ME, &blind), Some(vec![]), "pid {pid}");
        }
    }

    /// A made-up table entry: `pid`, its parent `ppid`.
    fn with_parent(pid: i32, ppid: i32) -> sys::Lookup {
        sys::Lookup::Found(ProcInfo {
            pid,
            ppid,
            pgid: pid,
            start: format!("s{pid}"),
            zombie: false,
            uid: 0,
        })
    }

    #[test]
    fn ancestors_with_walks_up_to_pid_1() {
        assert_eq!(walked(7, table(&[(7, 3), (3, 1), (1, 0)])), [3, 1]);
        // Pid 1 ends the chain once added, whatever the lookup gives as its parent.
        assert_eq!(walked(7, table(&[(7, 3), (3, 1), (1, 5)])), [3, 1]);
        assert_eq!(walked(7, table(&[(7, 1), (1, 7)])), [1]);
        // Nearest first.
        assert_eq!(
            walked(9, table(&[(9, 8), (8, 4), (4, 2), (2, 1)])),
            [8, 4, 2, 1]
        );
    }

    #[test]
    fn ancestors_with_ends_at_a_pid_already_in_the_chain() {
        // A parent cycle ends the walk.
        assert_eq!(walked(7, table(&[(7, 3), (3, 7)])), [3]);
        assert_eq!(walked(7, table(&[(7, 3), (3, 4), (4, 3)])), [3, 4]);
        assert_eq!(
            walked(7, table(&[(7, 3), (3, 4), (4, 5), (5, 3)])),
            [3, 4, 5]
        );
        // A process its own parent.
        assert_eq!(walked(7, table(&[(7, 3), (3, 3)])), [3]);
        assert_eq!(walked(7, table(&[(7, 7)])), Vec::<i32>::new());
    }

    #[test]
    fn ancestors_with_ends_where_there_is_no_parent() {
        // A missing parent ends the walk, after the last pid that has one.
        assert_eq!(walked(7, table(&[(7, 3)])), [3]);
        assert_eq!(walked(7, table(&[(7, 3), (3, 4)])), [3, 4]);
        assert_eq!(walked(7, table(&[])), Vec::<i32>::new());
        // A parent of 0 (the kernel), or one that cannot be a pid, ends it without being added.
        assert_eq!(walked(7, table(&[(7, 3), (3, 0)])), [3]);
        assert_eq!(walked(7, table(&[(7, 0)])), Vec::<i32>::new());
        assert_eq!(walked(7, table(&[(7, 3), (3, -1)])), [3]);
        assert_eq!(walked(7, table(&[(7, -1)])), Vec::<i32>::new());
        // Pid 1, and a pid of 0 or less, have no chain, whatever the lookup gives.
        let everyone = table(&[(1, 5), (0, 5), (-3, 5), (5, 6)]);
        assert_eq!(walked(1, &everyone), Vec::<i32>::new());
        assert_eq!(walked(0, &everyone), Vec::<i32>::new());
        assert_eq!(walked(-3, &everyone), Vec::<i32>::new());
    }

    #[test]
    fn ancestors_of_this_process_begin_with_its_parent() {
        let chain = ancestors(me()).expect("the table reads");
        assert_eq!(chain.first(), Some(&Pid::as_raw(getppid())));
        assert!(!chain.contains(&me()));
        assert_eq!(ancestors(0), Some(vec![]));
        assert_eq!(ancestors((1 << 22) + 12345), Some(vec![]));
    }

    #[test]
    fn ancestors_walk_through_a_zombie() {
        let mut child = sleeper(false);
        let pid = child.pid();
        child.0.kill().unwrap();
        assert!(
            eventually(|| sys::proc_info(pid).is_some_and(|i| i.zombie)),
            "killed and not reaped: in the table as a zombie"
        );
        // Its parent, this process, will reap it: a real ancestor still.
        assert_eq!(
            ancestors(pid).expect("the table reads").first(),
            Some(&me())
        );
        child.0.wait().unwrap();
    }
}
