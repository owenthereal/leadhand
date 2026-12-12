//! Writer accounting (design E2; D4, D19): whether every process a Claude worker's Bash calls
//! started is accounted for, asked at its handback and again in recovery, before leadhand
//! stages or commits anything of the worker's. No commit happens beside a writer it can't
//! account for.
//!
//! - `census`: what the guard's hook recorded of each call, and of the processes it had;
//! - `transcript`: the calls the worker's transcript shows for the dispatch;
//! - `coverage`: the mechanism that holds every descendant of those calls, if there is one;
//! - `account`: the answer.
//!
//! `account` stops what the census attributes to the dispatch (each recorded process still
//! alive under its recorded identity, and its live descendants) with the stop ladder, whatever
//! the answer turns out to be. It never signals this process or an ancestor of it (the command
//! making the handback, the supervisor's shell, `claude`), nor a group one of them is in, nor
//! anything the census doesn't attribute: a process the mechanism holds and the census doesn't
//! name is a gap, not a target, since nothing here can tell a worker's process from one of
//! Claude Code's helpers or another of the supervisor's commands. It makes no sweep of its
//! own, by the run's variables or of a session: what left a call's tree is the mechanism's to
//! hold.
//!
//! Every input that can't be read is a gap or an error, never a pass: the transcript, a census
//! line, the process table. In an unguarded run a worker could have written the census, so
//! recovery there reads none of it and stops nothing on it.

pub mod census;
pub mod coverage;
pub mod transcript;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::process::{Pid, getpid, getsid};

use crate::dispatch::StoppedProc;
use crate::dispatch::tracker::{self, Tracker};
use crate::engine::cards::{Dispatch, Log, Run};
use crate::error::Result;
use crate::launch::GuardMode;
use crate::launch::history::launches;
use crate::procs::{self, Presence, ProcInfo};
use crate::state::RunPaths;
use crate::sys::{self, Lookup};
use crate::usage::claude::{claude_subagent_transcript, projects_dir};

use census::{CensusEvent, Line, ProcRecord};
use coverage::{Coverage, Reach};
use transcript::CallEnd;

/// When the accounting is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
    /// At the worker's handback, in the session that ran it.
    Handback,
    /// For a dispatch found without a result after its supervisor's session ended.
    Recovery,
}

/// The answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Accounting {
    /// Every process the worker's calls started is stopped and gone: `stopped` are those
    /// this accounting stopped.
    Accounted { stopped: Vec<StoppedProc> },
    /// Something isn't accounted for: nothing may be staged or committed.
    Unaccounted { gaps: Vec<Gap> },
}

/// Why a dispatch's writers aren't accounted for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gap {
    /// No coverage mechanism holds the worker's processes: none is established for the launch
    /// mode, or the run is unguarded and this is recovery, where its census is no evidence.
    NoMechanism,
    /// The transcript shows a call ran and the census lacks its start or its end, which the
    /// mechanism needed. For a census line that can't be read or is out of sequence, whose
    /// call isn't known, `tool_use_id` is `census line <n>`.
    LostRecord { tool_use_id: String },
    /// The transcript shows a call with no result: it may have run, and nothing recorded its
    /// end.
    NoResult { tool_use_id: String },
    /// The worker's transcript can't be read for the dispatch's calls: why, naming it.
    Transcript(String),
    /// A recorded process is still alive: it must not be signalled, or the process table
    /// still shows it after the stop, or the mechanism still holds it then.
    Alive(ProcRecord),
    /// A process that can't be told to be the worker's or not: one the mechanism holds and
    /// the census doesn't attribute, or a malformed record (no start time, or a pid no process
    /// can have).
    Unclassified(ProcRecord),
    /// The mechanism lived in the launcher, which is gone.
    LauncherGone,
    /// The process table can't be read, so nothing is known to be stopped.
    TableUnreadable,
}

/// How long a stop waits for what it signalled to be gone: a cancel's wait.
const STOP_WAIT: Duration = crate::dispatch::cancel::CANCEL_TIMEOUT;

/// Whether every process the worker of dispatch `d` could have left writing is accounted for,
/// under the mechanism established for a launch in `mode` (`coverage::for_mode`). What it can
/// attribute to the dispatch it stops first.
pub fn account(run: &Run, d: &Dispatch, mode: GuardMode, when: When) -> Result<Accounting> {
    let mechanism = coverage::for_mode(mode);
    let worker = worker_of(&run.paths, d, &projects_dir())?;
    account_with(
        &run.paths,
        worker.as_ref().map_err(String::as_str),
        &mechanism,
        mode,
        when,
        STOP_WAIT,
    )
}

/// A dispatch's worker, as the accounting reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Worker {
    /// Its agent ID: what its census lines carry.
    agent_id: String,
    /// The nonce of the launch it was started under, when the run's events record one.
    launch: Option<String>,
    transcript: PathBuf,
    /// The dispatch's brief path, which the prompt that opened its span holds.
    opener: String,
}

/// The worker of dispatch `d`, with its transcript under `projects`; or why its transcript
/// can't be read for the dispatch.
fn worker_of(
    paths: &RunPaths,
    d: &Dispatch,
    projects: &Path,
) -> Result<std::result::Result<Worker, String>> {
    let id = d.id();
    let recorded = d.started.and_then(|s| s.worker_id.as_ref());
    let recorded = recorded.or(d.result.and_then(|r| r.worker_id.as_ref()));
    let Some(worker_id) = recorded.filter(|w| !w.is_empty()) else {
        return Ok(Err(format!(
            "dispatch {id} has no worker recorded, so no transcript shows its calls"
        )));
    };
    let Ok(agent_id) = worker_id.encode_utf8() else {
        return Ok(Err(format!(
            "the worker ID of dispatch {id} is not UTF-8, so no transcript is its"
        )));
    };
    let brief = d.req.brief.as_ref().filter(|b| !b.is_empty());
    let Some(Ok(opener)) = brief.map(|b| b.encode_utf8()) else {
        return Ok(Err(format!(
            "dispatch {id} has no brief path a transcript's prompt could hold"
        )));
    };
    let Some(transcript) = claude_subagent_transcript(worker_id, projects) else {
        return Ok(Err(format!(
            "no transcript of worker {agent_id} (dispatch {id}) under {}",
            projects.display()
        )));
    };
    // The launch the worker ran under: the last before it started.
    let log = Log::read(paths)?;
    let began = d.started.map_or(d.req.seq, |s| s.seq);
    let launch = launches(&log.events)
        .filter(|l| l.seq < began)
        .last()
        .and_then(|l| l.launch.clone());
    Ok(Ok(Worker {
        agent_id: agent_id.to_string(),
        launch,
        transcript,
        opener: opener.to_string(),
    }))
}

/// `account`, for `worker` (or why there is no transcript to read) under `coverage`, waiting
/// `wait` for a stop.
fn account_with(
    paths: &RunPaths,
    worker: std::result::Result<&Worker, &str>,
    coverage: &dyn Coverage,
    mode: GuardMode,
    when: When,
    wait: Duration,
) -> Result<Accounting> {
    account_on(paths, worker, coverage, mode, when, wait, &Table::live())
}

/// The process table as the stop reads it: the live one (`Table::live`), or a test's.
struct Table<'a> {
    /// Whether the process a record names is alive under that identity.
    presence: &'a dyn Fn(&ProcRecord) -> Presence,
    /// Every live process below a pid; `None` when the table can't be read.
    descendants: &'a dyn Fn(i32) -> Option<Vec<ProcInfo>>,
}

impl Table<'static> {
    fn live() -> Table<'static> {
        Table {
            presence: &|p| procs::presence(Some(p.pid), Some(&p.start)),
            descendants: &procs::descendants,
        }
    }
}

/// `account_with`, reading the process table through `table`.
fn account_on(
    paths: &RunPaths,
    worker: std::result::Result<&Worker, &str>,
    coverage: &dyn Coverage,
    mode: GuardMode,
    when: When,
    wait: Duration,
    table: &Table,
) -> Result<Accounting> {
    // An unguarded run's census is one its workers could write: once the session is gone it
    // is evidence of nothing, whatever mechanism there is, and nothing is stopped on it.
    if mode == GuardMode::Off && when == When::Recovery {
        return Ok(Accounting::Unaccounted {
            gaps: vec![Gap::NoMechanism],
        });
    }
    let mut gaps: Vec<Gap> = Vec::new();
    let reach = match coverage.reach(when) {
        Ok(reach) => Some(reach),
        Err(gap) => {
            gaps.push(gap);
            None
        }
    };

    // The dispatch's calls. Without them no census line is known to be its.
    let read = worker.map_err(str::to_string).and_then(|worker| {
        let calls = transcript::calls(&worker.transcript, &worker.opener);
        calls.map(|calls| (worker, calls)).map_err(|e| e.message)
    });
    let (worker, calls) = match read {
        Ok(read) => read,
        Err(why) => {
            gaps.push(Gap::Transcript(why));
            return Ok(Accounting::Unaccounted { gaps });
        }
    };
    let census = census::read(paths)?;
    let mine: Vec<&Line> = census
        .lines
        .iter()
        .filter(|l| {
            l.agent_id == worker.agent_id
                && Some(&l.launch) == worker.launch.as_ref()
                && calls.iter().any(|c| c.call.tool_use_id == l.tool_use_id)
        })
        .collect();

    // What the mechanism needs of the census: every line, and each call that ran whole.
    if reach == Some(Reach::Recorded) {
        gaps.extend(census.losses.iter().map(|loss| Gap::LostRecord {
            tool_use_id: format!("census line {}", loss.line),
        }));
        for call in calls.iter().filter(|c| c.tool == "Bash") {
            let tool_use_id = call.call.tool_use_id.clone();
            match call.call.end {
                CallEnd::Denied => {}
                CallEnd::NoResult => gaps.push(Gap::NoResult { tool_use_id }),
                CallEnd::Result if whole(&mine, &tool_use_id) => {}
                CallEnd::Result => gaps.push(Gap::LostRecord { tool_use_id }),
            }
        }
    }

    // Stop what the census attributes to the dispatch, whatever the answer will be.
    let mut recorded: Vec<ProcRecord> = Vec::new();
    for p in mine.iter().flat_map(|l| &l.procs) {
        if !recorded.iter().any(|r| same(r, p)) {
            recorded.push(p.clone());
        }
    }
    let never = never_list();
    let mut unreadable = false;
    let stopped = match &never {
        _ if recorded.is_empty() => Vec::new(),
        Some(never) => stop_recorded(&recorded, never, wait, table, &mut gaps, &mut unreadable),
        None => {
            unreadable = true;
            Vec::new()
        }
    };

    // What the mechanism still holds, after the stop. One the census attributes is alive,
    // whatever the stop made of it; one it doesn't is never signalled.
    if reach.is_some() {
        let attributed = |p: &ProcRecord| {
            recorded.iter().any(|r| same(r, p)) || stopped.iter().any(|t| is(t, p))
        };
        match coverage.held(&recorded) {
            Ok(held) => {
                for p in held {
                    if attributed(&p) {
                        if !gaps.iter().any(|gap| names(gap, &p)) {
                            gaps.push(Gap::Alive(p));
                        }
                        continue;
                    }
                    match &never {
                        Some(never) if never.pids.contains(&p.pid) => {}
                        Some(_) => gaps.push(Gap::Unclassified(p)),
                        None => unreadable = true,
                    }
                }
            }
            Err(Gap::TableUnreadable) => unreadable = true,
            Err(gap) => gaps.push(gap),
        }
    }
    if unreadable {
        gaps.push(Gap::TableUnreadable);
    }
    Ok(if gaps.is_empty() {
        Accounting::Accounted { stopped }
    } else {
        Accounting::Unaccounted { gaps }
    })
}

/// Whether two records name one process.
fn same(a: &ProcRecord, b: &ProcRecord) -> bool {
    a.pid == b.pid && a.start == b.start
}

/// Whether the stop's target `t` is the process `p` records.
fn is(t: &StoppedProc, p: &ProcRecord) -> bool {
    t.pid == p.pid && t.start.as_ref() == Some(&p.start)
}

/// Whether `gap` names the process `p` records already, as alive or as one that can't be
/// classified.
fn names(gap: &Gap, p: &ProcRecord) -> bool {
    matches!(gap, Gap::Alive(q) | Gap::Unclassified(q) if same(q, p))
}

/// Whether the census's lines of a call that has a result are whole: its start and its end;
/// or a refusal, the guard's or Claude Code's, of a call that never ran.
fn whole(mine: &[&Line], tool_use_id: &str) -> bool {
    let events = || {
        let lines = mine.iter().filter(|l| l.tool_use_id == tool_use_id);
        lines.map(|l| &l.event)
    };
    events().any(|e| matches!(e, CensusEvent::Refused | CensusEvent::PermissionDenied))
        || events().any(|e| *e == CensusEvent::Start)
            && events().any(|e| matches!(e, CensusEvent::Ended { .. }))
}

/// What is never signalled (D4): this process and its ancestors (the command making the
/// handback, the supervisor's shell, `claude`), and each process group one of them is in.
struct Never {
    pids: Vec<i32>,
    groups: Vec<i32>,
}

impl Never {
    /// The group `pgid` when it may be signalled through a target that leads it: not 0 or 1,
    /// and not a group that holds a process of the never-list.
    fn group(&self, pgid: i32) -> Option<i32> {
        (pgid > 1 && !self.groups.contains(&pgid)).then_some(pgid)
    }
}

/// The never-list, read now; `None` when the process table can't give it.
fn never_list() -> Option<Never> {
    let me = getpid().as_raw_pid();
    let mut pids = procs::ancestors(me)?;
    pids.push(me);
    let mut groups = Vec::new();
    for &pid in &pids {
        match sys::proc_lookup(pid) {
            Lookup::Found(info) => groups.push(info.pgid),
            // One that went since the chain was read is in no group.
            Lookup::Missing => {}
            Lookup::Unreadable => return None,
        }
    }
    Some(Never { pids, groups })
}

/// Stops the recorded processes still alive under their recorded identity, and their live
/// descendants, with the stop ladder, waiting `wait` for them to be gone: what it stopped.
/// Each it must not signal, can't name or couldn't stop is added to `gaps`; `unreadable` is
/// set when the process table (`table`) couldn't say, at any read, and nothing is signalled
/// after that.
fn stop_recorded(
    recorded: &[ProcRecord],
    never: &Never,
    wait: Duration,
    table: &Table,
    gaps: &mut Vec<Gap>,
    unreadable: &mut bool,
) -> Vec<StoppedProc> {
    let mut targets: Vec<ProcRecord> = Vec::new();
    for p in recorded {
        // A malformed record is never a process that is gone: one with no start time names no
        // process that can be told from another, and one with a pid no process can have
        // names none to look for.
        if p.start.is_empty() || p.pid <= 0 {
            gaps.push(Gap::Unclassified(p.clone()));
            continue;
        }
        let presence = || (table.presence)(p);
        match presence() {
            // Gone, or its pid is another process's now: nothing of this record's to stop.
            Presence::Gone => continue,
            Presence::Unknown => {
                *unreadable = true;
                return Vec::new();
            }
            Presence::Alive => {}
        }
        if never.pids.contains(&p.pid) {
            gaps.push(Gap::Alive(p.clone()));
            continue;
        }
        let Some(below) = (table.descendants)(p.pid) else {
            *unreadable = true;
            return Vec::new();
        };
        // The tree below the pid is this record's only while the pid still is.
        match presence() {
            Presence::Gone => continue,
            Presence::Unknown => {
                *unreadable = true;
                return Vec::new();
            }
            Presence::Alive => {}
        }
        let below = below.into_iter().map(|info| ProcRecord {
            sid: Pid::from_raw(info.pid)
                .and_then(|pid| getsid(Some(pid)).ok())
                .map_or(0, Pid::as_raw_pid),
            pid: info.pid,
            start: info.start,
            ppid: info.ppid,
            pgid: info.pgid,
        });
        for t in std::iter::once(p.clone()).chain(below) {
            if never.pids.contains(&t.pid) {
                gaps.push(Gap::Unclassified(t));
            } else if !targets.iter().any(|seen| same(seen, &t)) {
                targets.push(t);
            }
        }
    }
    if targets.is_empty() {
        return Vec::new();
    }
    // A group is signalled only through a target that leads it (`Tracker::signal`).
    let records = targets.iter().map(|t| StoppedProc {
        pid: t.pid,
        pgid: never.group(t.pgid),
        start: Some(t.start.clone()),
    });
    let mut tracker = Tracker::of_recorded(records.collect());
    tracker::stop(&mut tracker, Some(Instant::now() + wait));
    *unreadable |= tracker.unconfirmed();
    // Every target is looked at again, whatever the ladder made of it: only one the table
    // shows gone is stopped.
    for t in &targets {
        match (table.presence)(t) {
            Presence::Gone => {}
            Presence::Alive => gaps.push(Gap::Alive(t.clone())),
            Presence::Unknown => *unreadable = true,
        }
    }
    tracker.stopped()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    use rustix::process::{Signal, getpid, getppid};

    use super::census::tests::{ended, line, run_dir};
    use super::census::{CensusEvent, Outcome};
    use super::coverage::{Mechanism, Reach};
    use super::transcript::tests::{
        built, denied_bash_lines, denied_brief, handback_brief, resumed_brief, saved, sent,
        with_decision,
    };
    use super::*;
    use crate::engine::cards::Log;
    use crate::procs::{self, Presence, ProcId};
    use crate::state::run_paths;
    use crate::sys::detach_session;
    use crate::sys::tests::{Kid, sleeper};

    const AGENT: &str = "a0000000000000001";
    const LAUNCH: &str = "n2";
    const WAIT: Duration = Duration::from_secs(20);

    /// What a made-up mechanism holds, given the recorded processes.
    type Held = Box<dyn Fn(&[ProcRecord]) -> std::result::Result<Vec<ProcRecord>, Gap>>;

    /// A mechanism made up for a test.
    struct Double {
        reach: std::result::Result<Reach, Gap>,
        held: Held,
    }

    impl Coverage for Double {
        fn reach(&self, _when: When) -> std::result::Result<Reach, Gap> {
            self.reach.clone()
        }

        fn held(&self, recorded: &[ProcRecord]) -> std::result::Result<Vec<ProcRecord>, Gap> {
            (self.held)(recorded)
        }
    }

    fn alive(p: &ProcRecord) -> bool {
        procs::presence(Some(p.pid), Some(&p.start)) == Presence::Alive
    }

    /// A mechanism that needs the census's records, and holds every recorded process.
    fn covers() -> Double {
        Double {
            reach: Ok(Reach::Recorded),
            held: Box::new(|recorded| Ok(recorded.iter().filter(|p| alive(p)).cloned().collect())),
        }
    }

    /// A mechanism that holds every descendant of the session with no census record: here,
    /// `held`, while each is alive.
    fn session(held: Vec<ProcRecord>) -> Double {
        Double {
            reach: Ok(Reach::Session),
            held: Box::new(move |_| Ok(held.iter().filter(|p| alive(p)).cloned().collect())),
        }
    }

    /// A run directory, and the worker of a dispatch whose transcript is a saved one.
    struct World {
        _tmp: tempfile::TempDir,
        paths: RunPaths,
        worker: Worker,
    }

    /// The worker whose transcript is the saved `transcript`, opened by `opener`.
    fn world_of(transcript: &str, opener: &str) -> World {
        let tmp = run_dir();
        let paths = run_paths(tmp.path());
        let worker = Worker {
            agent_id: AGENT.to_string(),
            launch: Some(LAUNCH.to_string()),
            transcript: saved(transcript),
            opener: opener.to_string(),
        };
        World {
            _tmp: tmp,
            paths,
            worker,
        }
    }

    /// The worker of `worker-handback`: Bash calls `toolu_fixture_2` to `_5`, each with a
    /// result, the last two started in the background; then `toolu_fixture_7`, its handback.
    fn world() -> World {
        world_of("worker-handback", &handback_brief())
    }

    fn call(n: u32) -> String {
        format!("toolu_fixture_{n}")
    }

    impl World {
        /// Appends a census line of this worker's call `n`.
        fn record(&self, n: u32, event: CensusEvent, procs: Vec<ProcRecord>) {
            census::append(&self.paths, &line(LAUNCH, AGENT, &call(n), event, procs)).unwrap();
        }

        /// Records the calls `calls` whole: a start, and an end that came back clean.
        fn record_whole(&self, calls: &[u32]) {
            for &n in calls {
                self.record(n, CensusEvent::Start, vec![]);
                self.record(n, ended(Outcome::Succeeded), vec![]);
            }
        }

        fn account(&self, coverage: &dyn Coverage, mode: GuardMode, when: When) -> Accounting {
            account_with(&self.paths, Ok(&self.worker), coverage, mode, when, WAIT).unwrap()
        }

        /// The accounting at a guarded handback.
        fn handback(&self, coverage: &dyn Coverage) -> Accounting {
            self.account(coverage, GuardMode::On, When::Handback)
        }

        /// The accounting at a guarded handback, reading the process table through `table`.
        fn handback_on(&self, coverage: &dyn Coverage, table: &Table) -> Accounting {
            let (mode, when) = (GuardMode::On, When::Handback);
            account_on(
                &self.paths,
                Ok(&self.worker),
                coverage,
                mode,
                when,
                WAIT,
                table,
            )
            .unwrap()
        }
    }

    /// A mechanism that needs the census's records, and holds nothing.
    fn holds_nothing() -> Double {
        Double {
            reach: Ok(Reach::Recorded),
            held: Box::new(|_| Ok(Vec::new())),
        }
    }

    /// The live table's presence, but for the read numbered `nth` (from 1), which is `odd`.
    fn presence_but(nth: usize, odd: Presence) -> impl Fn(&ProcRecord) -> Presence {
        let asked = Cell::new(0);
        move |p| {
            asked.set(asked.get() + 1);
            if asked.get() == nth {
                odd
            } else {
                procs::presence(Some(p.pid), Some(&p.start))
            }
        }
    }

    fn accounted(stopped: &[&ProcRecord]) -> Accounting {
        let mut stopped: Vec<StoppedProc> = stopped
            .iter()
            .map(|p| StoppedProc {
                pid: p.pid,
                pgid: Some(p.pgid),
                start: Some(p.start.clone()),
            })
            .collect();
        stopped.sort_by_key(|p| p.pid);
        Accounting::Accounted { stopped }
    }

    fn unaccounted(gaps: &[Gap]) -> Accounting {
        Accounting::Unaccounted {
            gaps: gaps.to_vec(),
        }
    }

    fn lost(n: u32) -> Gap {
        Gap::LostRecord {
            tool_use_id: call(n),
        }
    }

    /// The record of the live process `pid`, which leads a session of its own when `leads`.
    fn record_of(pid: i32, leads: bool) -> ProcRecord {
        let start = procs::identify(pid).expect("a live process").start;
        let me = getpid().as_raw_pid();
        let group = if leads { pid } else { me };
        ProcRecord {
            pid,
            start,
            ppid: me,
            pgid: group,
            sid: group,
        }
    }

    /// `sleep 30` in a session of its own, as a tool call's shell is, and its record.
    fn running() -> (Kid, ProcRecord) {
        let kid = sleeper(true);
        let record = record_of(kid.pid(), true);
        (kid, record)
    }

    const ALL: [u32; 4] = [2, 3, 4, 5];
    const MODES: [(GuardMode, When); 4] = [
        (GuardMode::On, When::Handback),
        (GuardMode::On, When::Recovery),
        (GuardMode::Off, When::Handback),
        (GuardMode::Off, When::Recovery),
    ];

    #[test]
    fn no_mechanism_is_unaccounted_in_both_modes() {
        let w = world();
        w.record_whole(&ALL);
        let none = unaccounted(&[Gap::NoMechanism]);
        for (mode, when) in MODES {
            for mechanism in [
                Mechanism::None,
                Mechanism::CensusOnly,
                Mechanism::SandboxProfile,
            ] {
                assert_eq!(
                    w.account(&mechanism, mode, when),
                    none,
                    "{mechanism:?} {mode:?} {when:?}"
                );
            }
        }
        // A subreaper lived in the launcher: at a handback it is not built, and in recovery
        // it is gone.
        let subreaper = Mechanism::LauncherSubreaper;
        assert_eq!(w.handback(&subreaper), none);
        assert_eq!(
            w.account(&subreaper, GuardMode::On, When::Recovery),
            unaccounted(&[Gap::LauncherGone])
        );
        // The control: the same records under a mechanism that covers them.
        assert_eq!(w.handback(&covers()), accounted(&[]));
    }

    #[test]
    fn a_covered_dispatch_with_nothing_alive_is_accounted_except_in_unguarded_recovery() {
        let w = world();
        w.record_whole(&ALL);
        for (mode, when) in &MODES[..3] {
            assert_eq!(
                w.account(&covers(), *mode, *when),
                accounted(&[]),
                "{mode:?} {when:?}"
            );
            assert_eq!(w.account(&session(vec![]), *mode, *when), accounted(&[]));
        }
        // An unguarded run's census is one its worker could have written: it is no evidence
        // once the session is gone, whatever mechanism there is, and nothing is stopped on it.
        let (kid, sleeping) = running();
        w.record(5, ended(Outcome::Succeeded), vec![sleeping.clone()]);
        for double in [covers(), session(vec![])] {
            assert_eq!(
                w.account(&double, GuardMode::Off, When::Recovery),
                unaccounted(&[Gap::NoMechanism])
            );
        }
        assert!(alive(&sleeping), "stopped on an unguarded run's census");
        drop(kid);
    }

    #[test]
    fn a_call_with_no_result_is_a_gap_unless_the_mechanism_needs_no_record() {
        // The saved transcript of a killed session: `toolu_fixture_2` has a result, and
        // `toolu_fixture_3` none.
        let w = world_of("worker-killed", &handback_brief());
        w.record_whole(&[2]);
        w.record(3, CensusEvent::Start, vec![]);
        let no_result = Gap::NoResult {
            tool_use_id: call(3),
        };
        assert_eq!(
            w.handback(&covers()),
            unaccounted(std::slice::from_ref(&no_result))
        );
        assert_eq!(
            w.account(&covers(), GuardMode::On, When::Recovery),
            unaccounted(&[no_result])
        );
        // A mechanism that holds every descendant of the session with no census record: the
        // call needs none, and the dispatch is accounted once nothing it holds is alive.
        assert_eq!(w.handback(&session(vec![])), accounted(&[]));
        let (kid, held) = running();
        let holding = session(vec![held.clone()]);
        assert_eq!(
            w.handback(&holding),
            unaccounted(&[Gap::Unclassified(held.clone())])
        );
        // The census doesn't attribute it, so it was never signalled.
        assert!(alive(&held));
        drop(kid);
        assert!(!alive(&held));
        assert_eq!(w.handback(&holding), accounted(&[]));
    }

    #[test]
    fn a_call_missing_from_the_census_is_a_lost_record_when_the_mechanism_needs_it() {
        let w = world();
        // `_2` whole; `_3` with an end and no start; `_4` with a start and no end; `_5` not
        // there at all.
        w.record_whole(&[2]);
        w.record(3, ended(Outcome::Succeeded), vec![]);
        w.record(4, CensusEvent::Start, vec![]);
        assert_eq!(
            w.handback(&covers()),
            unaccounted(&[lost(3), lost(4), lost(5)])
        );
        // Not a gap for a mechanism that needs no record.
        assert_eq!(w.handback(&session(vec![])), accounted(&[]));
        // A call that never ran is whole with its refusal: the guard's, or Claude Code's.
        w.record(3, CensusEvent::Refused, vec![]);
        w.record(4, CensusEvent::PermissionDenied, vec![]);
        w.record(5, CensusEvent::PermissionDenied, vec![]);
        assert_eq!(w.handback(&covers()), accounted(&[]));
    }

    #[test]
    fn a_call_a_deny_rule_refused_needs_no_census_line() {
        // The saved transcript's calls are an Edit and a Write a deny rule refused, which no
        // hook saw, and calls of other tools: none is a Bash call that ran.
        let w = world_of("worker-rule-denied", &denied_brief());
        assert_eq!(w.handback(&covers()), accounted(&[]));
        // Built: the refused Edit as a Bash call. It never ran, and the census has no line
        // of it: no record is lost.
        let lines = denied_bash_lines();
        let (_tmp, transcript) = built(&lines, "");
        let worker = Worker {
            transcript,
            ..w.worker.clone()
        };
        let handback = |worker: &Worker| {
            account_with(
                &w.paths,
                Ok(worker),
                &covers(),
                GuardMode::On,
                When::Handback,
                WAIT,
            )
        };
        assert_eq!(handback(&worker).unwrap(), accounted(&[]));
        // Built: refused by anything but a rule, it has a result like a call that ran, and
        // the hook that saw it start left a record that is missing here.
        let by_hook = serde_json::json!({
            "decision": "reject", "source": "hook", "reasonType": "hook",
            "reasonCode": "hook:PreToolUse",
        });
        let (_tmp, transcript) = built(&with_decision(&lines, "toolu_fixture_2", &by_hook), "");
        let worker = Worker {
            transcript,
            ..w.worker.clone()
        };
        assert_eq!(handback(&worker).unwrap(), unaccounted(&[lost(2)]));
        // The guard's own refusal of it is that record.
        w.record(2, CensusEvent::Refused, vec![]);
        assert_eq!(handback(&worker).unwrap(), accounted(&[]));
    }

    #[test]
    fn a_background_call_whose_process_is_still_running_is_stopped() {
        let w = world();
        let (_kid, shell) = running();
        w.record_whole(&[2, 3, 5]);
        // A background call's end is recorded when its shell is started, with the shell.
        let returned = ended(Outcome::Failed {
            exit: None,
            interrupt: false,
        });
        w.record(4, CensusEvent::Start, vec![]);
        w.record(4, returned, vec![shell.clone()]);
        assert_eq!(w.handback(&covers()), accounted(&[&shell]));
        assert!(!alive(&shell));
        // Asked again, there is nothing left to stop.
        assert_eq!(w.handback(&covers()), accounted(&[]));
    }

    #[test]
    fn a_clean_end_never_implies_its_processes_stopped() {
        let w = world();
        let (_kid, left) = running();
        let (_kid, handed) = running();
        w.record_whole(&[2, 4, 5]);
        // A foreground call that came back clean, with a process still alive; and the same
        // process on a second line, which is one process to stop.
        w.record(3, CensusEvent::Start, vec![]);
        w.record(3, ended(Outcome::Succeeded), vec![left.clone()]);
        w.record(5, ended(Outcome::Succeeded), vec![left.clone()]);
        // The handback's own line is the span's too.
        w.record(7, CensusEvent::Start, vec![handed.clone()]);
        assert_eq!(w.handback(&covers()), accounted(&[&left, &handed]));
        assert!(!alive(&left) && !alive(&handed));
    }

    #[test]
    fn what_the_census_attributes_is_stopped_even_when_nothing_covers_it() {
        let w = world();
        let (_kid, left) = running();
        w.record_whole(&[2, 4, 5]);
        w.record(3, CensusEvent::Start, vec![]);
        w.record(3, ended(Outcome::Succeeded), vec![left.clone()]);
        assert_eq!(
            w.handback(&Mechanism::None),
            unaccounted(&[Gap::NoMechanism])
        );
        assert!(!alive(&left));
    }

    #[test]
    fn a_recorded_process_that_must_not_be_signalled_is_alive() {
        let w = world();
        w.record_whole(&ALL);
        // This process, which makes the handback, and its parent: never signalled.
        let me = record_of(getpid().as_raw_pid(), false);
        let parent = record_of(getppid().unwrap().as_raw_pid(), false);
        w.record(
            3,
            ended(Outcome::Succeeded),
            vec![me.clone(), parent.clone()],
        );
        let (_kid, other) = running();
        w.record(4, ended(Outcome::Succeeded), vec![other.clone()]);
        assert_eq!(
            w.handback(&covers()),
            unaccounted(&[Gap::Alive(me.clone()), Gap::Alive(parent.clone())])
        );
        assert!(alive(&me) && alive(&parent));
        // What could be stopped was.
        assert!(!alive(&other));
    }

    #[test]
    fn the_never_list_is_this_process_its_ancestors_and_their_groups() {
        let never = never_list().unwrap();
        let me = getpid().as_raw_pid();
        let parent = getppid().unwrap().as_raw_pid();
        assert!(never.pids.contains(&me) && never.pids.contains(&parent));
        let own_group = rustix::process::getpgrp().as_raw_pid();
        assert!(never.groups.contains(&own_group));
        // No group of theirs is signalled, nor 0 or 1; any other may be.
        for pgid in never.groups.iter().copied().chain([0, 1, -1]) {
            assert_eq!(never.group(pgid), None, "{pgid}");
        }
        let (kid, other) = running();
        assert_eq!(never.group(other.pgid), Some(kid.pid()));
    }

    #[test]
    fn a_recorded_process_in_this_processs_group_is_stopped_alone() {
        let w = world();
        w.record_whole(&ALL);
        // A process a call left in the group of the command making the handback (here this
        // test): it is stopped by its identity, and its group, which is ours, never signalled.
        let kid = sleeper(false);
        let me = getpid().as_raw_pid();
        let own_group = rustix::process::getpgrp().as_raw_pid();
        let shared = ProcRecord {
            pid: kid.pid(),
            start: procs::identify(kid.pid()).unwrap().start,
            ppid: me,
            pgid: own_group,
            sid: own_group,
        };
        w.record(4, ended(Outcome::Succeeded), vec![shared.clone()]);
        let stopped = StoppedProc {
            pid: shared.pid,
            pgid: None,
            start: Some(shared.start.clone()),
        };
        let want = Accounting::Accounted {
            stopped: vec![stopped],
        };
        assert_eq!(w.handback(&covers()), want);
        assert!(!alive(&shared));
    }

    #[test]
    fn a_record_that_names_no_live_process_is_neither_stopped_nor_a_gap() {
        let w = world();
        w.record_whole(&ALL);
        let (kid, sleeping) = running();
        // The sleeper's pid under another start time: a process that is gone, whose pid
        // another has now.
        let reused = ProcRecord {
            start: format!("{}0", sleeping.start),
            ..sleeping.clone()
        };
        w.record(3, ended(Outcome::Succeeded), vec![reused]);
        assert_eq!(w.handback(&covers()), accounted(&[]));
        assert!(alive(&sleeping), "a stranger was signalled");
        // A record with no start time names no process that can be told from another.
        let unnamed = ProcRecord {
            start: String::new(),
            ..sleeping.clone()
        };
        w.record(4, ended(Outcome::Succeeded), vec![unnamed.clone()]);
        assert_eq!(
            w.handback(&covers()),
            unaccounted(&[Gap::Unclassified(unnamed)])
        );
        assert!(alive(&sleeping), "a stranger was signalled");
        drop(kid);
    }

    #[test]
    fn a_record_with_a_pid_no_process_can_have_is_unclassified_never_gone() {
        let w = world();
        w.record_whole(&ALL);
        // A census record whose pid is none a process can have names nothing to look for,
        // which is not a process that is gone: the record is malformed, like one with no
        // start time.
        let (kid, sleeping) = running();
        let zero = ProcRecord {
            pid: 0,
            ..sleeping.clone()
        };
        let negative = ProcRecord {
            pid: -1,
            ..sleeping.clone()
        };
        let both = vec![zero.clone(), negative.clone()];
        w.record(4, ended(Outcome::Succeeded), both);
        for double in [covers(), session(vec![])] {
            assert_eq!(
                w.handback(&double),
                unaccounted(&[
                    Gap::Unclassified(zero.clone()),
                    Gap::Unclassified(negative.clone())
                ])
            );
        }
        // Nor is the group or session such a record names signalled.
        assert!(alive(&sleeping), "a stranger was signalled");
        drop(kid);
    }

    /// Set in `parent_child`'s process only; unset in an ordinary run.
    const PARENT_CHILD: &str = "LEADHAND_QUIESCE_TEST_PARENT_CHILD";

    /// Not a test of its own: the process `a_live_descendant_of_a_recorded_process_is_stopped_
    /// with_it` starts (this test binary, running this test alone). It starts `sleep 30` in a
    /// session of its own, prints its pid, and waits for its stdin to close. Does nothing in
    /// an ordinary run.
    // The child is left behind on purpose, never waited for, as a worker's call leaves one.
    #[allow(clippy::zombie_processes)]
    #[test]
    fn parent_child() {
        if std::env::var_os(PARENT_CHILD).is_none() {
            return;
        }
        let mut cmd = Command::new("sleep");
        cmd.arg("30").stdin(Stdio::null()).stdout(Stdio::null());
        detach_session(&mut cmd);
        let child = cmd.spawn().unwrap();
        // On a line of its own: libtest has printed `test <name> ... ` without a newline.
        println!("\nchild {}", child.id());
        let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new());
    }

    /// A process this test recorded by identity: killed when the test ends if it is still
    /// that process.
    struct Stray(ProcId);

    impl Drop for Stray {
        fn drop(&mut self) {
            procs::signal_if_same(&self.0, Signal::KILL);
        }
    }

    #[test]
    fn a_live_descendant_of_a_recorded_process_is_stopped_with_it() {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "quiesce::tests::parent_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PARENT_CHILD, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        detach_session(&mut cmd);
        let mut parent = Kid(cmd.spawn().expect("run the test binary"));
        let mut stdout = BufReader::new(parent.0.stdout.take().unwrap());
        let mut said = String::new();
        let child: i32 = loop {
            said.clear();
            assert_ne!(stdout.read_line(&mut said).unwrap(), 0, "no child");
            if let Some(pid) = said.trim_end().strip_prefix("child ") {
                break pid.parse().unwrap();
            }
        };
        // The child left its parent's group and session: only the tree still joins them.
        let below = ProcRecord {
            ppid: parent.pid(),
            ..record_of(child, true)
        };
        let _stray = Stray(ProcId {
            pid: below.pid,
            start: below.start.clone(),
        });
        let shell = record_of(parent.pid(), true);

        let w = world();
        w.record_whole(&[2, 3, 5]);
        w.record(4, CensusEvent::Start, vec![]);
        w.record(4, ended(Outcome::Succeeded), vec![shell.clone()]);
        assert_eq!(w.handback(&covers()), accounted(&[&shell, &below]));
        assert!(!alive(&shell) && !alive(&below));
    }

    #[test]
    fn a_mechanism_that_cannot_read_the_process_table_is_a_gap() {
        let w = world();
        w.record_whole(&ALL);
        let blind = Double {
            reach: Ok(Reach::Session),
            held: Box::new(|_| Err(Gap::TableUnreadable)),
        };
        assert_eq!(w.handback(&blind), unaccounted(&[Gap::TableUnreadable]));
    }

    #[test]
    fn a_recorded_process_the_table_loses_sight_of_is_never_accounted() {
        let w = world();
        w.record_whole(&ALL);
        let (kid, sleeping) = running();
        w.record(4, ended(Outcome::Succeeded), vec![sleeping.clone()]);
        // The table shows it alive, reads the tree below it, and then can't say whether it is
        // still that process. The mechanism holds it, alive, as the table says again later.
        let presence = presence_but(2, Presence::Unknown);
        let table = Table {
            presence: &presence,
            descendants: &procs::descendants,
        };
        assert_eq!(
            w.handback_on(&covers(), &table),
            unaccounted(&[Gap::Alive(sleeping.clone()), Gap::TableUnreadable])
        );
        // Nothing is signalled once the table couldn't say.
        assert!(alive(&sleeping));
        // Under a mechanism that holds nothing, the table that couldn't say is the gap.
        let presence = presence_but(2, Presence::Unknown);
        let table = Table {
            presence: &presence,
            descendants: &procs::descendants,
        };
        assert_eq!(
            w.handback_on(&holds_nothing(), &table),
            unaccounted(&[Gap::TableUnreadable])
        );
        assert!(alive(&sleeping));
        drop(kid);
    }

    #[test]
    fn a_table_that_cannot_say_at_any_read_of_the_stop_is_a_gap() {
        // A stop of two recorded processes reads, in order: the first one's presence, the tree
        // below it and its presence again (reads 1 and 2), the same of the second (3 and 4);
        // then, after the signals, each one's presence once more (5 and 6). `unsure` is the
        // presence read that can't say, and `blind` the tree read that can't (0: none).
        let case = |unsure: usize, blind: usize| {
            let w = world();
            w.record_whole(&ALL);
            let (first_kid, first) = running();
            let (second_kid, second) = running();
            let both = vec![first.clone(), second.clone()];
            w.record(4, ended(Outcome::Succeeded), both);
            let presence = presence_but(unsure, Presence::Unknown);
            let walked = Cell::new(0);
            let descendants = |pid: i32| {
                walked.set(walked.get() + 1);
                if walked.get() == blind {
                    None
                } else {
                    procs::descendants(pid)
                }
            };
            let table = Table {
                presence: &presence,
                descendants: &descendants,
            };
            let got = w.handback_on(&holds_nothing(), &table);
            let left = (alive(&first), alive(&second));
            drop((first_kid, second_kid));
            (got, left, first, second)
        };
        let unreadable = unaccounted(&[Gap::TableUnreadable]);
        // Before the signals: neither process is signalled, the one already read included.
        for (unsure, blind) in [(1, 0), (2, 0), (3, 0), (4, 0), (0, 1), (0, 2)] {
            let (got, left, ..) = case(unsure, blind);
            assert_eq!(got, unreadable, "presence {unsure}, tree {blind}");
            assert_eq!(left, (true, true), "presence {unsure}, tree {blind}");
        }
        // After them: both are gone, and the stop of the one the table can't say of isn't
        // confirmed.
        for unsure in [5, 6] {
            let (got, left, ..) = case(unsure, 0);
            assert_eq!(got, unreadable, "presence {unsure}");
            assert_eq!(left, (false, false), "presence {unsure}");
        }
        // The control: a table that says every time.
        let (got, left, first, second) = case(0, 0);
        assert_eq!(got, accounted(&[&first, &second]));
        assert_eq!(left, (false, false));
    }

    #[test]
    fn a_recorded_process_the_table_still_shows_after_the_stop_is_alive() {
        let w = world();
        w.record_whole(&ALL);
        let (_kid, sleeping) = running();
        w.record(4, ended(Outcome::Succeeded), vec![sleeping.clone()]);
        // The third read of its presence is the one after the signals: it outlived them.
        let presence = presence_but(3, Presence::Alive);
        let table = Table {
            presence: &presence,
            descendants: &procs::descendants,
        };
        assert_eq!(
            w.handback_on(&holds_nothing(), &table),
            unaccounted(&[Gap::Alive(sleeping.clone())])
        );
    }

    #[test]
    fn a_recorded_process_the_mechanism_still_holds_after_the_stop_is_alive() {
        let w = world();
        w.record_whole(&ALL);
        // A record the stop passes over, since the table shows no process under its pid and
        // start (here a live sleeper's pid, under another start): the mechanism says it holds
        // that process all the same, so it isn't accounted for.
        let (kid, sleeping) = running();
        let passed_over = ProcRecord {
            start: format!("{}0", sleeping.start),
            ..sleeping.clone()
        };
        w.record(4, ended(Outcome::Succeeded), vec![passed_over.clone()]);
        for reach in [Reach::Recorded, Reach::Session] {
            let holding = Double {
                reach: Ok(reach),
                held: Box::new(|recorded| Ok(recorded.to_vec())),
            };
            assert_eq!(
                w.handback(&holding),
                unaccounted(&[Gap::Alive(passed_over.clone())]),
                "{reach:?}"
            );
        }
        assert!(alive(&sleeping), "a stranger was signalled");
        drop(kid);
    }

    /// Set in `blind_child`'s process only; unset in an ordinary run.
    #[cfg(feature = "testing")]
    const BLIND_CHILD: &str = "LEADHAND_QUIESCE_TEST_BLIND_CHILD";

    /// Not a test of its own: the process `an_unreadable_process_table_is_a_gap_and_nothing_
    /// is_signalled` starts (this test binary, running this test alone) with the process table
    /// unreadable. It records a sleeper of its own for a covered dispatch, and prints the
    /// accounting and whether the sleeper is still running. Does nothing in an ordinary run.
    #[cfg(feature = "testing")]
    #[test]
    fn blind_child() {
        let Some(start) = std::env::var_os(BLIND_CHILD) else {
            return;
        };
        let mut kid = sleeper(true);
        // The table can't say when the sleeper started; any start names it for this test,
        // since nothing can be looked up.
        let sleeping = ProcRecord {
            pid: kid.pid(),
            start: start.to_string_lossy().into_owned(),
            ppid: getpid().as_raw_pid(),
            pgid: kid.pid(),
            sid: kid.pid(),
        };
        let w = world();
        w.record_whole(&[2, 3, 5]);
        w.record(4, CensusEvent::Start, vec![]);
        w.record(4, ended(Outcome::Succeeded), vec![sleeping]);
        let double = Double {
            reach: Ok(Reach::Recorded),
            held: Box::new(|_| Ok(Vec::new())),
        };
        let got = w.handback(&double);
        let running = kid.0.try_wait().unwrap().is_none();
        println!("\nanswer {got:?} running {running}");
    }

    #[cfg(feature = "testing")]
    #[test]
    fn an_unreadable_process_table_is_a_gap_and_nothing_is_signalled() {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "quiesce::tests::blind_child",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(BLIND_CHILD, "1797038463.000001")
            .env("LEADHAND_TESTING", "1")
            .env("LEADHAND_TEST_PROC_TABLE", "unreadable")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let answer = text
            .lines()
            .find_map(|l| l.strip_prefix("answer "))
            .unwrap_or_else(|| panic!("no answer: {text}{}", String::from_utf8_lossy(&out.stderr)));
        assert_eq!(
            answer,
            "Unaccounted { gaps: [TableUnreadable] } running true"
        );
    }

    #[test]
    fn nothing_is_accounted_when_an_input_cannot_be_read() {
        let w = world();
        w.record_whole(&ALL);
        let (_kid, sleeping) = running();
        w.record(3, ended(Outcome::Succeeded), vec![sleeping.clone()]);
        let handback = |worker: std::result::Result<&Worker, &str>, coverage: &dyn Coverage| {
            account_with(
                &w.paths,
                worker,
                coverage,
                GuardMode::On,
                When::Handback,
                WAIT,
            )
        };
        let transcript_gap = |got: Result<Accounting>| -> String {
            match got.unwrap() {
                Accounting::Unaccounted { gaps } => match gaps.as_slice() {
                    [Gap::Transcript(why)] => why.clone(),
                    other => panic!("{other:?}"),
                },
                other => panic!("{other:?}"),
            }
        };

        // Review Focus 2: a transcript that is missing, cut short, or names a call twice; one
        // with no prompt of this dispatch's; and a worker with none. Each blocks naming the
        // transcript, under any mechanism, and nothing is read as "no calls".
        let tmp = tempfile::tempdir().unwrap();
        let whole = std::fs::read_to_string(saved("worker-handback")).unwrap();
        let lines: Vec<&str> = whole.lines().collect();
        let cut = &whole[..whole.len() - 40];
        let twice = format!("{whole}{}\n", lines[4]);
        for (name, text) in [("cut", cut), ("twice", twice.as_str())] {
            let path = tmp.path().join(format!("agent-{name}.jsonl"));
            std::fs::write(&path, text).unwrap();
            let worker = Worker {
                transcript: path.clone(),
                ..w.worker.clone()
            };
            for double in [covers(), session(vec![])] {
                let why = transcript_gap(handback(Ok(&worker), &double));
                assert!(why.contains(path.to_str().unwrap()), "{name}: {why}");
            }
        }
        let missing = Worker {
            transcript: tmp.path().join("agent-gone.jsonl"),
            ..w.worker.clone()
        };
        let why = transcript_gap(handback(Ok(&missing), &session(vec![])));
        assert!(why.contains("agent-gone.jsonl"), "{why}");
        let elsewhere = Worker {
            opener: "/ws/.leadhand/1/c1-a1-fix-1/brief.md".to_string(),
            ..w.worker.clone()
        };
        let why = transcript_gap(handback(Ok(&elsewhere), &covers()));
        assert!(why.contains("worker-handback.jsonl"), "{why}");
        let why = transcript_gap(handback(
            Err("dispatch c1-a1-fix-1 has no worker"),
            &covers(),
        ));
        assert_eq!(why, "dispatch c1-a1-fix-1 has no worker");
        // With no mechanism either, both are named.
        assert_eq!(
            handback(Ok(&missing), &Mechanism::None).unwrap(),
            unaccounted(&[
                Gap::NoMechanism,
                Gap::Transcript(transcript_gap(handback(Ok(&missing), &covers()))),
            ])
        );
        // Without the span, no census line is this dispatch's: nothing was stopped.
        assert!(alive(&sleeping));

        // A census line that can't be read is a lost record for a mechanism that needs the
        // census, whichever call it was.
        let w = world();
        w.record_whole(&ALL);
        let mut text = std::fs::read(&w.paths.guard_census).unwrap();
        text.extend_from_slice(b"{\"seq\":9,\"at\":");
        std::fs::write(&w.paths.guard_census, &text).unwrap();
        let torn = Gap::LostRecord {
            tool_use_id: "census line 9".to_string(),
        };
        assert_eq!(
            w.handback(&covers()),
            unaccounted(std::slice::from_ref(&torn))
        );
        assert_eq!(w.handback(&session(vec![])), accounted(&[]));
        // And so is a break in its sequence.
        let w = world();
        w.record_whole(&ALL);
        let text = std::fs::read_to_string(&w.paths.guard_census).unwrap();
        let without_third: String = text
            .lines()
            .filter(|l| !l.starts_with("{\"seq\":3,"))
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(&w.paths.guard_census, without_third).unwrap();
        let skipped = Gap::LostRecord {
            tool_use_id: "census line 3".to_string(),
        };
        assert_eq!(w.handback(&covers()), unaccounted(&[skipped, lost(3)]));

        // A census that can't be read at all is an error.
        let w = world();
        std::fs::create_dir_all(&w.paths.guard_census).unwrap();
        for double in [covers(), session(vec![])] {
            assert!(handback_of(&w, &double).is_err());
        }
    }

    fn handback_of(w: &World, coverage: &dyn Coverage) -> Result<Accounting> {
        account_with(
            &w.paths,
            Ok(&w.worker),
            coverage,
            GuardMode::On,
            When::Handback,
            WAIT,
        )
    }

    #[test]
    fn census_lines_of_another_agent_or_launch_or_span_are_not_this_dispatchs() {
        let w = world();
        let (_kid, others) = running();
        let (_kid, earlier) = running();
        // Every call of the span recorded whole, by another agent and under an earlier
        // launch, each with a live process.
        for &n in &ALL {
            for (launch, agent, left) in [
                (LAUNCH, "a0000000000000002", &others),
                ("n1", AGENT, &earlier),
            ] {
                let start = line(launch, agent, &call(n), CensusEvent::Start, vec![]);
                let end = line(
                    launch,
                    agent,
                    &call(n),
                    ended(Outcome::Succeeded),
                    vec![left.clone()],
                );
                census::append(&w.paths, &start).unwrap();
                census::append(&w.paths, &end).unwrap();
            }
        }
        // None is this dispatch's record, and none of their processes is its to stop.
        let all_lost: Vec<Gap> = ALL.iter().map(|&n| lost(n)).collect();
        assert_eq!(w.handback(&covers()), unaccounted(&all_lost));
        assert_eq!(w.handback(&session(vec![])), accounted(&[]));
        assert!(alive(&others) && alive(&earlier));
        // A worker with no launch recorded has no census line at all.
        let unlaunched = Worker {
            launch: None,
            ..w.worker.clone()
        };
        let got = account_with(
            &w.paths,
            Ok(&unlaunched),
            &covers(),
            GuardMode::On,
            When::Handback,
            WAIT,
        );
        assert_eq!(got.unwrap(), unaccounted(&all_lost));

        // A resumed worker: its earlier dispatch's calls are in the same transcript, by the
        // same agent under the same launch, and are not this dispatch's.
        let w = world_of("worker-resumed", &resumed_brief("c1-a1-fix-1"));
        let (_kid, implements) = running();
        w.record_whole(&[1, 2, 5, 6]);
        w.record(3, CensusEvent::Start, vec![]);
        w.record(3, ended(Outcome::Succeeded), vec![implements.clone()]);
        assert_eq!(w.handback(&covers()), accounted(&[]));
        assert!(alive(&implements));
    }

    #[test]
    fn a_supervisors_message_in_the_middle_of_a_dispatch_drops_none_of_its_calls() {
        // Built: the saved handback transcript, with a message the supervisor sent after the
        // worker's first Bash call, which opens no other dispatch.
        let w = world();
        let whole = std::fs::read_to_string(saved("worker-handback")).unwrap();
        let mut lines: Vec<String> = whole.lines().map(str::to_string).collect();
        assert!(lines[7].contains("\"id\":\"toolu_fixture_3\""));
        lines.insert(7, sent("Run the tests again before you report."));
        let (_tmp, transcript) = built(&lines, "");
        let worker = Worker {
            transcript,
            ..w.worker.clone()
        };
        let handback = || {
            let (mode, when) = (GuardMode::On, When::Handback);
            account_with(&w.paths, Ok(&worker), &covers(), mode, when, WAIT).unwrap()
        };
        // The calls after the message are the dispatch's still: a record one lacks is lost,
        w.record_whole(&[2, 3]);
        assert_eq!(handback(), unaccounted(&[lost(4), lost(5)]));
        // and a process the census attributes to one is stopped.
        let (_kid, shell) = running();
        w.record_whole(&[5]);
        w.record(4, CensusEvent::Start, vec![]);
        w.record(4, ended(Outcome::Succeeded), vec![shell.clone()]);
        assert_eq!(handback(), accounted(&[&shell]));
        assert!(!alive(&shell));
    }

    // ----------------------------------------------------------------------
    // The dispatch's worker, from its events

    const ID: &str = "c1-a1-implement-1";

    /// A run directory whose events record two launches, and dispatch `ID` requested under
    /// the first with the brief `brief`; then `more`.
    fn events(brief: &str, more: &str) -> (tempfile::TempDir, RunPaths) {
        let tmp = run_dir();
        let paths = run_paths(tmp.path());
        let text = format!(
            r#"{{"seq":1,"ts":"t","kind":"launched","run_id":"r","launch":"n1","guard":"on"}}
{{"seq":2,"ts":"t","kind":"dispatch_requested","dispatch_id":"{ID}","card":1,"attempt":1,"dispatch_kind":"implement","role":"implementer","vendor":"claude","model":"sonnet","effort":"medium","brief":{brief},"report":"/r","extra":{{}},"notes":"","resumes":null,"resume_worker":null,"resume_session":null,"minutes":60}}
{{"seq":3,"ts":"t","kind":"launched","run_id":"r","launch":"n2","guard":"on"}}
{more}"#
        );
        std::fs::write(&paths.events, text).unwrap();
        (tmp, paths)
    }

    fn started(seq: u32, worker: &str) -> String {
        format!(
            r#"{{"seq":{seq},"ts":"t","kind":"worker_started","dispatch_id":"{ID}","worker_id":{worker},"card":1,"deadline":"2099-01-01T00:00:00Z","session":null}}
"#
        )
    }

    const LATER: &str = r#"{"seq":5,"ts":"t","kind":"launched","run_id":"r","launch":"n3","guard":"on"}
"#;

    /// A folder of Claude Code's, whose `projects` folder holds the transcript of the worker
    /// `agent`: the folder, and the transcript.
    fn projects(agent: &str) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp
            .path()
            .join("projects/-ws/00000000-0000-4000-8000-000000000002/subagents");
        std::fs::create_dir_all(&folder).unwrap();
        let transcript = folder.join(format!("agent-{agent}.jsonl"));
        std::fs::copy(saved("worker-handback"), &transcript).unwrap();
        (tmp, transcript)
    }

    /// The worker of dispatch `ID`, with Claude Code's folder at `claude`.
    fn found(paths: &RunPaths, claude: &Path) -> std::result::Result<Worker, String> {
        let log = Log::read(paths).unwrap();
        let d = log.dispatch(Some(ID)).unwrap();
        worker_of(paths, &d, &claude.join("projects")).unwrap()
    }

    #[test]
    fn a_dispatchs_worker_is_read_from_its_events() {
        let brief = handback_brief();
        let quoted = format!("\"{brief}\"");
        let (projects_tmp, transcript) = projects(AGENT);
        // Started under the second launch, with a third after it: its launch is the last
        // before its start, whichever launch requested it.
        let more = format!("{}{LATER}", started(4, &format!("\"{AGENT}\"")));
        let (_tmp, paths) = events(&quoted, &more);
        let want = Worker {
            agent_id: AGENT.to_string(),
            launch: Some("n2".to_string()),
            transcript,
            opener: brief.clone(),
        };
        assert_eq!(found(&paths, projects_tmp.path()), Ok(want.clone()));
        // And the accounting reads that worker's calls.
        let worker = found(&paths, projects_tmp.path()).unwrap();
        let got = account_with(
            &paths,
            Ok(&worker),
            &covers(),
            GuardMode::On,
            When::Handback,
            WAIT,
        );
        let all_lost: Vec<Gap> = ALL.iter().map(|&n| lost(n)).collect();
        assert_eq!(got.unwrap(), unaccounted(&all_lost));

        // What gives no transcript to read, each said with the dispatch or the worker named.
        let why = |paths: &RunPaths, projects: &Path| found(paths, projects).unwrap_err();
        let (_tmp, never_started) = events(&quoted, "");
        assert!(why(&never_started, projects_tmp.path()).contains(ID));
        let (_tmp, no_worker) = events(&quoted, &started(4, "null"));
        assert!(why(&no_worker, projects_tmp.path()).contains(ID));
        let (_tmp, no_brief) = events("null", &started(4, &format!("\"{AGENT}\"")));
        assert!(why(&no_brief, projects_tmp.path()).contains(ID));
        let (_tmp, elsewhere) = events(&quoted, &started(4, "\"a0000000000000009\""));
        assert!(why(&elsewhere, projects_tmp.path()).contains("a0000000000000009"));
        let empty = tempfile::tempdir().unwrap();
        assert!(why(&paths, empty.path()).contains(AGENT));
        // Every one of them blocks.
        let reason = why(&no_worker, projects_tmp.path());
        let got = account_with(
            &paths,
            Err(&reason),
            &covers(),
            GuardMode::On,
            When::Handback,
            WAIT,
        );
        assert_eq!(got.unwrap(), unaccounted(&[Gap::Transcript(reason)]));
    }

    #[test]
    fn a_dispatch_of_a_run_with_no_launch_recorded_has_no_launch() {
        let brief = format!("\"{}\"", handback_brief());
        let (projects_tmp, _) = projects(AGENT);
        let (_tmp, paths) = events(&brief, &started(4, &format!("\"{AGENT}\"")));
        let text = std::fs::read_to_string(&paths.events).unwrap();
        let unlaunched: String = text
            .lines()
            .filter(|l| !l.contains("\"kind\":\"launched\""))
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(&paths.events, unlaunched).unwrap();
        let worker = found(&paths, projects_tmp.path()).unwrap();
        assert_eq!(worker.launch, None);
    }

    /// Writes what `Run::load` reads in the run directory `root`, beside its events.
    fn loadable(root: &Path) {
        std::fs::write(
            root.join("deck.md"),
            "# Deck: demo\nSource: docs/plan.md\nBase: main @ abc\nBranch: leadhand/demo\nBuild: true\nTest: true\n",
        )
        .unwrap();
        let meta = serde_json::json!({
            "repo": root, "workspace": root.join("ws"), "branch": "leadhand/demo",
        });
        std::fs::write(root.join("run.json"), meta.to_string()).unwrap();
        let user = root.join("user.toml");
        std::fs::write(&user, "docs_dir = 'docs'\n").unwrap();
        let config = crate::config::load_config_from(root, &user).unwrap();
        crate::store::write_json_atomic(
            &root.join(crate::config::SNAPSHOT),
            &crate::config::ConfigSnapshot(&config),
        )
        .unwrap();
    }

    /// The whole of `account`, on a run as `Run::load` reads one: the mechanism is the one
    /// `coverage::for_mode` establishes, which is none.
    #[test]
    fn account_finds_no_mechanism_for_a_run_in_either_mode() {
        let brief = format!("\"{}\"", handback_brief());
        let (tmp, paths) = events(&brief, "");
        let root = tmp.path();
        loadable(root);
        let run = Run::load(root).unwrap();
        let log = Log::read(&paths).unwrap();
        let d = log.dispatch(Some(ID)).unwrap();
        // The dispatch has no worker recorded either, so there is no transcript to read.
        for (mode, when) in MODES {
            let Accounting::Unaccounted { gaps } = account(&run, &d, mode, when).unwrap() else {
                panic!("accounted: {mode:?} {when:?}");
            };
            assert_eq!(gaps[0], Gap::NoMechanism, "{mode:?} {when:?}");
            match &gaps[1..] {
                [] => assert_eq!((mode, when), (GuardMode::Off, When::Recovery)),
                [Gap::Transcript(why)] => assert!(why.contains(ID), "{why}"),
                more => panic!("{more:?}"),
            }
        }
    }

    /// The run directory `account_child` reads; unset in an ordinary run.
    #[cfg(feature = "testing")]
    const ACCOUNT_CHILD: &str = "LEADHAND_QUIESCE_TEST_ACCOUNT_CHILD";

    /// Not a test of its own: the process `account_under` starts (this test binary, running
    /// this test alone), which prints what `account` answers at a guarded handback for the
    /// dispatch `ID` of the run directory it was given. Does nothing in an ordinary run.
    #[cfg(feature = "testing")]
    #[test]
    fn account_child() {
        let Some(root) = std::env::var_os(ACCOUNT_CHILD) else {
            return;
        };
        let run = Run::load(Path::new(&root)).unwrap();
        let log = Log::read(&run.paths).unwrap();
        let d = log.dispatch(Some(ID)).unwrap();
        let got = account(&run, &d, GuardMode::On, When::Handback).unwrap();
        // On a line of its own: libtest has printed `test <name> ... ` without a newline.
        println!("\nanswer {got:?}");
    }

    /// What `account` answers for the run in `root` in a process whose coverage hook says
    /// `coverage`, with Claude Code's folder at `claude`.
    #[cfg(feature = "testing")]
    fn account_under(root: &Path, claude: &Path, coverage: &str) -> String {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "quiesce::tests::account_child",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ACCOUNT_CHILD, root)
            .env("CLAUDE_CONFIG_DIR", claude)
            .env("LEADHAND_TESTING", "1")
            .env("LEADHAND_TEST_COVERAGE", coverage)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let answer = text.lines().find_map(|l| l.strip_prefix("answer "));
        let err = String::from_utf8_lossy(&out.stderr);
        answer
            .unwrap_or_else(|| panic!("no answer: {text}{err}"))
            .to_string()
    }

    /// The whole of `account` under the testing build's stand-in mechanism: the dispatch's
    /// worker from the run's events, its transcript from Claude Code's folder, its census
    /// lines, and the stop.
    #[cfg(feature = "testing")]
    #[test]
    fn account_under_the_test_mechanism_accounts_once_the_recorded_processes_are_stopped() {
        let brief = format!("\"{}\"", handback_brief());
        let (tmp, paths) = events(&brief, &started(4, &format!("\"{AGENT}\"")));
        loadable(tmp.path());
        let (claude, _) = projects(AGENT);
        let record = |n: u32, event: CensusEvent, procs: Vec<ProcRecord>| {
            census::append(&paths, &line(LAUNCH, AGENT, &call(n), event, procs)).unwrap();
        };
        for n in ALL {
            record(n, CensusEvent::Start, vec![]);
        }
        for n in [2, 3, 5] {
            record(n, ended(Outcome::Succeeded), vec![]);
        }
        // Nothing recorded an end for one call: its record is lost, mechanism or not.
        let lost_end = format!("{:?}", unaccounted(&[lost(4)]));
        assert_eq!(account_under(tmp.path(), claude.path(), "covers"), lost_end);
        // Its end, with a process it left running: stopped, and the dispatch is accounted.
        let (_kid, left) = running();
        let returned = ended(Outcome::Failed {
            exit: None,
            interrupt: false,
        });
        record(4, returned, vec![left.clone()]);
        let stopped = format!("{:?}", accounted(&[&left]));
        assert_eq!(account_under(tmp.path(), claude.path(), "covers"), stopped);
        assert!(!alive(&left));
        // With no mechanism stood in, what the census attributes is stopped all the same.
        let (_kid, left) = running();
        record(5, ended(Outcome::Succeeded), vec![left.clone()]);
        let none = format!("{:?}", unaccounted(&[Gap::NoMechanism]));
        assert_eq!(account_under(tmp.path(), claude.path(), "none"), none);
        assert!(!alive(&left));
    }
}
