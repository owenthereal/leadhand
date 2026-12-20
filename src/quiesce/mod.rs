//! Writer accounting (design E2; D4, D19): whether every process a Claude worker's Bash calls
//! started is accounted for, asked at its handback and again in recovery, before leadhand
//! stages or commits anything of the worker's. No commit happens beside a writer it can't
//! account for, but in a launch with no mechanism by rule (unguarded on macOS; Linux): there a
//! handback stops what the census attributes and what the tag sweep finds in its one look
//! (`coverage::Reach::Attributed`), and five kinds of process are neither stopped nor counted,
//! so can still be writing after the commit: one inside the session's tree that no census
//! record names (an unguarded launch keeps none), one outside it whose environment the sweep
//! can't read or that dropped the run's variable, one that runs leadhand's own binary (taken
//! for the supervisor's CLI call, D4), and one started after the sweep's look. That is the
//! limit such a launch is named with; D19's guarantee holds for guarded runs only.
//!
//! - `census`: what the guard's hook recorded of each call, and of the processes it had;
//! - `transcript`: the calls the worker's transcript shows for the dispatch;
//! - `coverage`: the mechanism that holds every descendant of those calls, if there is one;
//! - `account`: the answer.
//!
//! `account` stops what is the dispatch's, whatever the answer turns out to be:
//!
//! - what the census attributes to it: each recorded process still alive under its recorded
//!   identity, and its live descendants, subject to the floor and the launch's profile;
//! - what the mechanism holds (`Coverage::held`) that started no earlier than the dispatch was
//!   issued;
//! - what carries the run's variable (`LEADHAND_RUN_DIR`) outside the session's tree and
//!   started no earlier than that: the tag sweep, under the rules of the Codex runner's
//!   (`tracker::screen_with`).
//!
//! A dispatch was issued when the `next` call that requested it started (`issuer_start` in
//! its `dispatch_requested`): the time floor. A request without one, as a leadhand before
//! 0.4.0 wrote it, has no floor. A mechanism that covers recorded calls can still attribute
//! their processes. A session-wide profile cannot place a process in the dispatch without
//! the floor, even when a census line names it.
//!
//! It never signals (D4) this process or an ancestor of it (the command making the handback,
//! the supervisor's shell, `claude`); the session's `claude`, as `holder.json` names it; a
//! process running leadhand's own binary, or in a guarded run one a used stamp names, or an
//! ancestor of one (another command of the supervisor's, with its shell); nor a process group
//! one of them is in.
//!
//! Being kept from a signal accounts for nothing: a writer can get itself there, as the parent
//! of a process that runs leadhand's binary, say. So a process that is the dispatch's by one
//! of the three proofs above, and is not signalled, is a gap that names it. The one exception
//! is the supervisor's own CLI call. In an unguarded run that is a process that itself runs
//! leadhand's binary. In a guarded run a worker can run that binary too, so there it is a
//! process a used stamp names (spec 1.6): the call that took the stamp, or the shell it ran
//! in. One there that runs leadhand's binary and no used stamp names can't be classified.
//!
//! Every input that can't be read is a gap or an error, never a pass: the transcript, a census
//! line, `holder.json`, the process table, the file a process runs. Nothing is signalled once
//! the process table or `holder.json` couldn't be read. A transcript that can't be read, or a
//! dispatch with no worker recorded, leaves the census's attribution out (no line is known to
//! be the dispatch's); what the mechanism holds and the tag sweep finds are stopped all the
//! same. In an unguarded run a worker could have written the census, so recovery there reads
//! none of it and stops nothing.

pub mod census;
pub mod coverage;
pub mod transcript;

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::process::{Pid, getpid};

use crate::dispatch::tracker::{self, Tracker};
use crate::dispatch::{StoppedProc, field};
use crate::engine::cards::{Dispatch, Log, Run};
use crate::error::{Error, Result};
use crate::guard::stamp;
use crate::launch::GuardMode;
use crate::launch::history::launches;
use crate::launch::lock::{holder_launch, is_launch_nonce, read_holder};
use crate::procs::{self, NoSweep, Presence, ProcId, ProcInfo};
use crate::state::RunPaths;
use crate::state::events::given;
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
    /// No coverage mechanism holds the worker's processes: in recovery, none is established
    /// for the launch mode on this platform (at a handback that launch is accounted by what
    /// the census attributes, `coverage::Reach::Attributed`); or the launch the worker ran
    /// under recorded nothing its mechanism could be asked by, or isn't known
    /// (`coverage::of_launch`); or the run is unguarded and this is recovery, where its census
    /// is no evidence.
    NoMechanism,
    /// A live session can still start an admitted shell or make a native write.
    OpenWriter { tool: String, tool_use_id: String },
    /// The transcript shows a call ran and the census lacks its start or its end, which the
    /// mechanism needed.
    LostRecord { tool_use_id: String },
    /// The census's line `n` (from 1) can't be read or is out of sequence: a record is lost,
    /// whose call isn't known.
    CensusLine(usize),
    /// The transcript shows a call with no result: it may have run, and nothing recorded its
    /// end.
    NoResult { tool_use_id: String },
    /// The worker's transcript can't be read for the dispatch's calls: why, naming it.
    Transcript(String),
    /// A process of the dispatch's is still alive: one the census attributes, the mechanism
    /// holds or the tag sweep finds that must not be signalled (it is on the never-list), or
    /// one the stop signalled that the process table still shows afterwards, or one the
    /// mechanism still holds then.
    Alive(ProcRecord),
    /// A process that can't be told to be the dispatch's or not, and so is never signalled:
    /// one the mechanism holds or the tag sweep finds when the dispatch has no time floor, or
    /// whose start can't be ordered against it; one of theirs that runs leadhand's own binary
    /// in a guarded run, where that shows nothing, and no used stamp names; a live one whose
    /// executable can't be read; one below a recorded process that must not be signalled; a
    /// malformed record (no start time, or a pid no process can have); or, of a launch's
    /// sandbox (`coverage::Sandbox`), a running process it gives no answer about, or a
    /// recorded one it puts outside the launch.
    Unclassified(ProcRecord),
    /// The mechanism lived in the launcher, which is gone.
    LauncherGone,
    /// The process table can't be read or never holds still, `holder.json` can't say which
    /// process is the session's `claude`, or nothing vouches for what the launch's sandbox
    /// says (`coverage::Sandbox`): nothing more is signalled, and nothing is known to be
    /// stopped.
    TableUnreadable,
    /// Nothing vouches for what the launch's sandbox says (`coverage::Sandbox`), though the
    /// process table could be read: its folders are not as they were made (one gone, say,
    /// which never comes back); why. Only the acknowledgment's second look names it, among
    /// what it could not cover (`look_again`); `account` takes it for `TableUnreadable`. A
    /// leadhand that runs in a sandbox itself is no such gap: the look can't be made
    /// (`Gap::Error`).
    Unvouched(String),
    /// The accounting itself failed (`account`'s error: a census file or a record of a launch's
    /// sandbox folders that can't be read, say): the error, naming what. Nothing is known to be
    /// stopped. `account` never answers it; a caller that blocks on the error does.
    Error(String),
}

/// How long a stop waits for what it signalled to be gone: a cancel's wait.
const STOP_WAIT: Duration = crate::dispatch::cancel::CANCEL_TIMEOUT;

/// Whether every process the worker of dispatch `d` could have left writing is accounted for,
/// under the mechanism established for a launch in `mode` (`coverage::for_mode`), as the
/// launch the worker ran under has it (`coverage::of_launch`, `ran_under`). What it can
/// attribute to the dispatch it stops first.
pub fn account(run: &Run, d: &Dispatch, mode: GuardMode, when: When) -> Result<Accounting> {
    let worker = worker_of(&run.paths, d, &projects_dir())?;
    let launch = match &worker {
        Ok(w) => w.launch.as_deref(),
        Err(u) => u.launch.as_deref(),
    };
    let coverage = coverage::of_launch(coverage::for_mode(mode), &run.paths, launch)?;
    account_with(
        &run.paths,
        worker.as_ref(),
        coverage.as_ref(),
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
    /// The start of the process that issued the dispatch, when its request records one
    /// (`issuer_start`): nothing of the dispatch's started before it.
    floor: Option<String>,
}

/// Why a dispatch's worker's calls can't be read, with what the accounting still knows of the
/// dispatch.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Unread {
    /// Why, naming the dispatch or the worker.
    why: String,
    /// The nonce of the launch the dispatch's worker ran under, as far as the run's events say.
    launch: Option<String>,
    /// The start of the process that issued the dispatch, when its request records one.
    floor: Option<String>,
}

/// The worker of dispatch `d`, with its transcript under `projects`; or why its transcript
/// can't be read for the dispatch.
fn worker_of(
    paths: &RunPaths,
    d: &Dispatch,
    projects: &Path,
) -> Result<std::result::Result<Worker, Unread>> {
    let id = d.id();
    let log = Log::read(paths)?;
    let launch = ran_under(&log.events, d).and_then(|l| l.launch.clone());
    let floor = given(&d.req.issuer_start).cloned();
    let unread = |why: String| Unread {
        why,
        launch: launch.clone(),
        floor: floor.clone(),
    };
    let Some(worker_id) = recorded_worker(d) else {
        return Ok(Err(unread(format!(
            "dispatch {id} has no worker recorded, so no transcript shows its calls"
        ))));
    };
    let Ok(agent_id) = worker_id.encode_utf8() else {
        return Ok(Err(unread(format!(
            "the worker ID of dispatch {id} is not UTF-8, so no transcript is its"
        ))));
    };
    let brief = d.req.brief.as_ref().filter(|b| !b.is_empty());
    let Some(Ok(opener)) = brief.map(|b| b.encode_utf8()) else {
        return Ok(Err(unread(format!(
            "dispatch {id} has no brief path a transcript's prompt could hold"
        ))));
    };
    let Some(transcript) = claude_subagent_transcript(worker_id, projects) else {
        return Ok(Err(unread(format!(
            "no transcript of worker {agent_id} (dispatch {id}) under {}",
            projects.display()
        ))));
    };
    Ok(Ok(Worker {
        agent_id: agent_id.to_string(),
        launch,
        transcript,
        opener: opener.to_string(),
        floor,
    }))
}

/// The worker recorded for dispatch `d`: its start's, else its result's; none when its start
/// is one recovery made up for it (`made_up`), whose worker no one recorded.
fn recorded_worker<'a>(d: &Dispatch<'a>) -> Option<&'a crate::wire::PyStr> {
    if d.started.is_some_and(made_up) {
        return None;
    }
    let recorded = d.started.and_then(|s| s.worker_id.as_ref());
    let recorded = recorded.or(d.result.and_then(|r| r.worker_id.as_ref()));
    recorded.filter(|w| !w.is_empty())
}

/// The launch dispatch `d`'s worker ran under, as the run's `events` record it: the last before
/// its start; or, when its own start was never recorded, the last before its request, which a
/// start recovery made up (`made_up`) lands after (C-I1).
fn ran_under<'a>(
    events: &'a [crate::state::Event],
    d: &Dispatch,
) -> Option<&'a crate::state::events::Launched> {
    let began = d
        .started
        .filter(|s| !made_up(s))
        .map_or(d.req.seq, |s| s.seq);
    launches(events).filter(|l| l.seq < began).last()
}

/// A clear process scan can't see a shell still to start or a write inside
/// Claude Code itself. Check the entire live launch, even calls that haven't
/// reached a transcript. A dead session in recovery can start nothing more.
pub(crate) fn admission_gap(paths: &RunPaths, d: &Dispatch) -> Result<Option<Gap>> {
    let log = Log::read(paths)?;
    let holder = holder_launch(paths)?;
    let current = launches(&log.events)
        .last()
        .and_then(|l| l.launch.as_deref());
    let Some(launch) = ran_under(&log.events, d).and_then(|l| l.launch.as_deref()) else {
        return Err(Error::msg("the worker's launch is not recorded"));
    };
    if !is_launch_nonce(launch) || current != Some(launch) || holder.as_deref() != Some(launch) {
        return Err(Error::msg(
            "the worker's launch cannot be confirmed as the current launch",
        ));
    }
    let census = census::read(paths)?;
    if let Some(loss) = census.losses.first() {
        return Ok(Some(Gap::CensusLine(loss.line)));
    }
    let writer = census
        .open_calls(launch, None)?
        .filter(|line| {
            matches!(
                line.tool.as_str(),
                "Bash" | "Write" | "Edit" | "NotebookEdit"
            )
        })
        .min_by_key(|line| line.seq);
    Ok(writer.map(|line| Gap::OpenWriter {
        tool: line.tool.clone(),
        tool_use_id: line.tool_use_id.clone(),
    }))
}

/// The only open worker's floor for the guard's stop advice. A session profile alone
/// cannot distinguish the worker from an earlier call of the same launch.
pub(crate) fn open_floor(paths: &RunPaths, launch: &str) -> Result<Option<String>> {
    let log = Log::read(paths)?;
    let mut open = log.dispatches().filter(|d| d.result.is_none());
    let Some(d) = open.next() else {
        return Ok(None);
    };
    if open.next().is_some()
        || ran_under(&log.events, &d).and_then(|l| l.launch.as_deref()) != Some(launch)
    {
        return Ok(None);
    }
    Ok(given(&d.req.issuer_start).cloned())
}

/// Whether `s` is the start recovery made up for a dispatch whose own start was never recorded
/// (`<id>:unrecorded`, `reconciled`), in the launch that recovered it.
fn made_up(s: &crate::state::events::WorkerStarted) -> bool {
    given(&s.reconciled).copied().unwrap_or(false)
}

/// `account`, for `worker` (or why there is no transcript to read) under `coverage`, waiting
/// `wait` for a stop.
fn account_with(
    paths: &RunPaths,
    worker: std::result::Result<&Worker, &Unread>,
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
    /// Whether a live process runs leadhand's own binary; `None` when what it runs can't be
    /// read.
    runs_leadhand: &'a dyn Fn(i32) -> Option<bool>,
    /// The live processes whose environment holds an entry, or why no sweep could be made
    /// (`procs::tagged_bytes`).
    tagged: &'a dyn Fn(&[u8]) -> Swept,
}

/// What a tag sweep found (`procs::tagged`).
type Swept = std::result::Result<(Vec<ProcInfo>, Vec<i32>), NoSweep>;

impl Table<'static> {
    fn live() -> Table<'static> {
        Table {
            presence: &|p| procs::presence(Some(p.pid), Some(&p.start)),
            descendants: &procs::descendants,
            runs_leadhand: &runs_leadhand,
            tagged: &procs::tagged_bytes,
        }
    }
}

/// Whether the live process `pid` runs the file this process runs, which is leadhand's own
/// binary: by the file's identity as the kernel records it for each (`sys::exe_file`), never
/// by a name or an argument. `None` when either can't be read.
fn runs_leadhand(pid: i32) -> Option<bool> {
    procs::runs_file(pid, sys::exe_file(getpid().as_raw_pid())?)
}

/// `account_with`, reading the process table through `table`.
fn account_on(
    paths: &RunPaths,
    worker: std::result::Result<&Worker, &Unread>,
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

    // The dispatch's calls. Without them no census line is known to be its, and only the
    // census's attribution is left out: what the mechanism holds and what the tag sweep finds
    // are stopped all the same, from the floor the request gives on (C-I1, C-M5).
    let read = worker.map_err(|u| u.why.clone()).and_then(|worker| {
        let calls = transcript::calls(&worker.transcript, &worker.opener);
        calls.map(|calls| (worker, calls)).map_err(|e| e.message)
    });
    let floor = match worker {
        Ok(worker) => worker.floor.as_deref(),
        Err(unread) => unread.floor.as_deref(),
    };
    let mut recorded: Vec<ProcRecord> = Vec::new();
    match read {
        Err(why) => gaps.push(Gap::Transcript(why)),
        Ok((worker, calls)) => {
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

            // What the census must hold: every line, and each call that ran whole, which a
            // mechanism that holds the recorded calls' descendants needs. With none by rule, a
            // line that can't be read and a call with no result still block (either may name a
            // writer), and a call that returned is owed a record only where the launch is
            // guarded, which carries the hook: an unguarded launch carries none, so it keeps no
            // census.
            if reach == Some(Reach::Recorded) || reach == Some(Reach::Attributed) {
                gaps.extend(census.losses.iter().map(|loss| Gap::CensusLine(loss.line)));
                let unguarded_attributed =
                    reach == Some(Reach::Attributed) && mode == GuardMode::Off;
                for call in calls.iter().filter(|c| c.tool == "Bash") {
                    let tool_use_id = call.call.tool_use_id.clone();
                    match call.call.end {
                        CallEnd::Denied => {}
                        CallEnd::NoResult => gaps.push(Gap::NoResult { tool_use_id }),
                        CallEnd::Result if whole(&mine, &tool_use_id) => {}
                        CallEnd::Result if unguarded_attributed => {}
                        CallEnd::Result => gaps.push(Gap::LostRecord { tool_use_id }),
                    }
                }
            }
            for p in mine.iter().flat_map(|l| &l.procs) {
                if !recorded.iter().any(|r| same(r, p)) {
                    recorded.push(p.clone());
                }
            }
        }
    }

    // Stop what is the dispatch's, whatever the answer will be.
    let mut stop = Stop {
        paths,
        coverage,
        reach,
        mode,
        floor: floor.filter(|floor| orders(floor)),
        table,
        recorded: &recorded,
        calls: match mode {
            GuardMode::On => stamp::used_calls(paths),
            GuardMode::Off => None,
        },
        never: None,
        targets: Vec::new(),
        gaps: Vec::new(),
        unreadable: false,
    };
    let stopped = stop.run(wait);
    stop.look_again();
    gaps.append(&mut stop.gaps);
    if stop.unreadable {
        gaps.push(Gap::TableUnreadable);
    }
    Ok(if gaps.is_empty() {
        Accounting::Accounted { stopped }
    } else {
        Accounting::Unaccounted { gaps }
    })
}

/// Whether a start a request records is a time floor here: this process's own start orders
/// against it (`procs::started_before`). One that is no start time, or is in the format of
/// another system's process table, is no floor, and neither is any when this process's start
/// can't be read.
///
/// The check is of the format, not of the boot: on Linux a floor recorded before a reboot
/// (ticks since that boot) orders against starts counted since this one, and wrongly. That is
/// harmless, since no process of the dispatch's outlives a reboot.
fn orders(floor: &str) -> bool {
    procs::identify(getpid().as_raw_pid())
        .is_some_and(|me| procs::started_before(floor, &me.start).is_some())
}

/// Whether two records name one process.
pub(crate) fn same(a: &ProcRecord, b: &ProcRecord) -> bool {
    a.pid == b.pid && a.start == b.start
}

/// Whether `gap` names the process `p` records already, as alive or as one that can't be
/// classified.
fn names(gap: &Gap, p: &ProcRecord) -> bool {
    matches!(gap, Gap::Alive(q) | Gap::Unclassified(q) if same(q, p))
}

/// Whether a record names no process that can be told from another: it has no start time, or
/// a pid no process can have.
pub(crate) fn malformed(p: &ProcRecord) -> bool {
    p.start.is_empty() || p.pid <= 0
}

/// The record of a process the table lists.
pub(crate) fn record_of(info: ProcInfo) -> ProcRecord {
    ProcRecord {
        sid: Pid::from_raw(info.pid)
            .and_then(|pid| sys::session_id(pid).ok())
            .map_or(0, Pid::as_raw_pid),
        pid: info.pid,
        start: info.start,
        ppid: info.ppid,
        pgid: info.pgid,
    }
}

/// Whether the census's lines of a call that has a result are whole: its start and its end;
/// or a refusal, the guard's or Claude Code's, of a call that never ran.
fn whole(mine: &[&Line], tool_use_id: &str) -> bool {
    let mut start = None;
    let mut denied = false;
    let mut ended = false;
    for line in mine
        .iter()
        .filter(|l| l.tool == "Bash" && l.tool_use_id == tool_use_id)
    {
        if line.event == CensusEvent::Start {
            if start.replace(*line).is_some() {
                return false;
            }
        } else if let Some(open) = start {
            ended |= line.closes(open);
        } else {
            denied |= matches!(
                line.event,
                CensusEvent::Refused | CensusEvent::PermissionDenied
            );
        }
    }
    ended || start.is_none() && denied
}

/// What is never signalled (D4): this process and its ancestors (the command making the
/// handback, the supervisor's shell, `claude`), the session's `claude`, each process running
/// leadhand's own binary or, in a guarded run, a used stamp names, with its ancestors, and
/// each process group one of them is in. It keeps a process from a signal and decides nothing
/// else: whether one that is on it is a gap is `Stop::collect`'s to say.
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

    /// Adds `pid`, and the group it is in; `None` when the process table can't say which.
    fn add(&mut self, pid: i32) -> Option<()> {
        match sys::proc_lookup(pid) {
            Lookup::Found(info) => self.groups.push(info.pgid),
            // One that went since it was found is in no group.
            Lookup::Missing => {}
            Lookup::Unreadable => return None,
        }
        self.pids.push(pid);
        Some(())
    }

    /// Adds `pid` and its ancestors, with their groups; `None` when the process table can't
    /// give the chain.
    fn add_chain(&mut self, pid: i32) -> Option<()> {
        let chain = procs::ancestors(pid)?;
        self.add(pid)?;
        chain.into_iter().try_for_each(|above| self.add(above))
    }
}

/// The never-list of this process and its ancestors, read now; `None` when the process table
/// can't give it.
fn never_list() -> Option<Never> {
    let mut never = Never {
        pids: Vec::new(),
        groups: Vec::new(),
    };
    let me = getpid().as_raw_pid();
    let chain = procs::ancestors(me)?;
    chain.into_iter().try_for_each(|above| never.add(above))?;
    never.add(me)?;
    Some(never)
}

/// The session's `claude` while it is alive: the supervisor `holder.json` names, which is the
/// run's current holder's. `Some(None)` when it is gone; `None` when it can't be told: a
/// `holder.json` that can't be read or names no supervisor by pid and start, or a process
/// table that can't say.
///
/// It is the only session `claude` there is to keep. When the dispatch ran under the holder's
/// launch it is the dispatch's own. When it ran under an earlier one, that launch's `claude`
/// was gone before the holder's could start (`RunLock::acquire` refuses until then), and has
/// no tree left; the holder's is then the session running the recovery.
fn session_claude(paths: &RunPaths) -> Option<Option<ProcId>> {
    let holder = read_holder(paths).ok()?;
    let pid = field::<i64>(&holder, "supervisor_pid").and_then(|pid| i32::try_from(pid).ok())?;
    let start = field::<String>(&holder, "supervisor_start")?;
    match procs::presence(Some(pid), Some(&start)) {
        Presence::Alive => Some(Some(ProcId { pid, start })),
        Presence::Gone => Some(None),
        Presence::Unknown => None,
    }
}

/// What a live process is to leadhand itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leadhands {
    /// A CLI call of the supervisor's (D4), such as its `timer`, or in a guarded run the shell
    /// it runs in: never signalled, and no gap.
    Cli,
    /// It runs leadhand's binary, and nothing shows the call to be the supervisor's: never
    /// signalled, and not to be classified.
    Unproven,
    /// Not leadhand's.
    No,
}

/// What the live process `p` records is to leadhand itself; `None` when the file it runs
/// can't be read and nothing else says. No stop signals one that runs leadhand's binary or is
/// `Cli`, nor an ancestor of one.
///
/// - In an unguarded run the binary a process runs, by the file's identity, makes it the
///   supervisor's CLI call (D4).
/// - In a guarded run that shows nothing: a worker can run leadhand's binary itself, and keep
///   it running, to put a writer above it out of a signal's reach. There the supervisor's CLI
///   calls are what the used stamps name, by pid and start (`calls`, spec 1.6): each call that
///   took a stamp, and the shell it ran in. A process they don't name, or any when they
///   can't be read (`calls` is `None`), is no CLI call of the supervisor's.
fn is_leadhands(
    p: &ProcRecord,
    mode: GuardMode,
    calls: Option<&[ProcId]>,
    table: &Table,
) -> Option<Leadhands> {
    if mode == GuardMode::On
        && calls.is_some_and(|calls| calls.iter().any(|c| c.pid == p.pid && c.start == p.start))
    {
        return Some(Leadhands::Cli);
    }
    Some(match ((table.runs_leadhand)(p.pid)?, mode) {
        (false, _) => Leadhands::No,
        (true, GuardMode::Off) => Leadhands::Cli,
        (true, GuardMode::On) => Leadhands::Unproven,
    })
}

/// Why a process is a stop candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Proof {
    /// The census attributes it to the dispatch.
    Recorded,
    /// It is below one the census attributes.
    Below,
    /// The mechanism holds it, or the tag sweep found it, and it started no earlier than the
    /// dispatch was issued.
    Later,
}

/// Adds `p` to the stop candidates with its proof, once.
fn add(candidates: &mut Vec<(ProcRecord, Proof)>, p: ProcRecord, proof: Proof) {
    match candidates.iter_mut().find(|(c, _)| same(c, &p)) {
        // One the census names itself is recorded, whatever else found it first.
        Some((_, known)) if proof == Proof::Recorded => *known = proof,
        Some(_) => {}
        None => candidates.push((p, proof)),
    }
}

/// What a process the mechanism holds, which the census doesn't attribute, is to the
/// dispatch.
enum Held {
    /// The dispatch's: it started no earlier than the dispatch was issued.
    Mine,
    /// Another's: it started before the dispatch was issued.
    Anothers,
    /// Not to be told: a malformed record, a dispatch with no floor, or a start that can't be
    /// ordered against it.
    Unknown,
}

/// One accounting's stop.
struct Stop<'a> {
    paths: &'a RunPaths,
    coverage: &'a dyn Coverage,
    /// Which evidence the mechanism can vouch for, if any.
    reach: Option<Reach>,
    mode: GuardMode,
    /// The start of the process that issued the dispatch, when its request records one.
    floor: Option<&'a str>,
    table: &'a Table<'a>,
    /// The processes the census attributes to the dispatch.
    recorded: &'a [ProcRecord],
    /// In a guarded run, what the used stamps name (`stamp::used_calls`): each CLI call of the
    /// supervisor's that took one, and the shell it ran in. `None` when they can't be read, and
    /// in an unguarded run, which has none to ask.
    calls: Option<Vec<ProcId>>,
    /// The never-list, once every read before the signals has answered.
    never: Option<Never>,
    /// What was signalled.
    targets: Vec<ProcRecord>,
    gaps: Vec<Gap>,
    /// Whether a read couldn't say: nothing is signalled after that.
    unreadable: bool,
}

impl Stop<'_> {
    /// Stops what is the dispatch's with the stop ladder, waiting `wait` for it to be gone:
    /// what it stopped. Nothing, and nothing is signalled, when a read before the signals
    /// couldn't say.
    fn run(&mut self, wait: Duration) -> Vec<StoppedProc> {
        match self.collect() {
            Some(targets) if !targets.is_empty() => self.signal(targets, wait),
            _ => Vec::new(),
        }
    }

    /// `answer`, noting that a read couldn't say when it is `None`.
    fn read<T>(&mut self, answer: Option<T>) -> Option<T> {
        self.unreadable |= answer.is_none();
        answer
    }

    /// Whether the process `p` records is alive under that identity; `None` when the table
    /// can't say.
    fn alive(&mut self, p: &ProcRecord) -> Option<bool> {
        match (self.table.presence)(p) {
            Presence::Alive => Some(true),
            Presence::Gone => Some(false),
            Presence::Unknown => self.read(None),
        }
    }

    /// Notes `p` as one that can't be classified, once.
    fn unclassified(&mut self, p: ProcRecord) {
        if !self.gaps.iter().any(|gap| names(gap, &p)) {
            self.gaps.push(Gap::Unclassified(p));
        }
    }

    /// What `p`, from a census line or held by the mechanism, is to the
    /// dispatch: the time floor decides, strictly. The mechanism's finds are new with the
    /// guard, so one whose start can't be ordered is never signalled; the tag sweep keeps the
    /// rule it was merged with (`sweep`). The never-list has no say here: one of the
    /// dispatch's that it keeps from a signal is still the dispatch's (`collect`).
    fn judge(&self, p: &ProcRecord) -> Held {
        if malformed(p) {
            return Held::Unknown;
        }
        let Some(floor) = self.floor else {
            return Held::Unknown;
        };
        match procs::started_before(&p.start, floor) {
            Some(true) => Held::Anothers,
            Some(false) => Held::Mine,
            None => Held::Unknown,
        }
    }

    /// The mechanism when it can be asked for live processes.
    fn mechanism(&self) -> Option<&dyn Coverage> {
        matches!(self.reach, Some(Reach::Recorded | Reach::Session)).then_some(self.coverage)
    }

    /// Every process to signal; `None` when a read couldn't say or the evidence disagrees.
    fn collect(&mut self) -> Option<Vec<ProcRecord>> {
        let mut never = self.read(never_list())?;
        let claude = self.read(session_claude(self.paths))?;
        if let Some(claude) = &claude {
            self.read(never.add(claude.pid))?;
        }
        self.collect_on(never, claude)
    }

    /// Decide the whole batch before signalling: even a signal to another process's group
    /// can reach a process whose attribution is in doubt.
    fn collect_on(&mut self, mut never: Never, claude: Option<ProcId>) -> Option<Vec<ProcRecord>> {
        let mut candidates: Vec<(ProcRecord, Proof)> = Vec::new();

        // A malformed record is never evidence of exit. Without its identity we can't
        // even rule out hitting it through the sweep or another process's group.
        for p in self.recorded.iter().filter(|p| malformed(p)) {
            self.unclassified(p.clone());
        }
        if !self.gaps.is_empty() {
            return None;
        }

        // What the census attributes: each recorded process still alive under its recorded
        // identity, and its live descendants.
        for p in self.recorded {
            // Gone, or its pid is another process's now: nothing of this record's to stop.
            if !self.alive(p)? {
                continue;
            }
            if never.pids.contains(&p.pid) {
                self.gaps.push(Gap::Alive(p.clone()));
                continue;
            }
            // A session snapshot can include earlier processes. Only call-specific
            // coverage and the legacy best-effort handback can rely on a line alone.
            let line_alone = self.floor.is_none()
                && matches!(self.reach, Some(Reach::Recorded | Reach::Attributed));
            if !line_alone && !matches!(self.judge(p), Held::Mine) {
                self.unclassified(p.clone());
                return None;
            }
            let below = self.read((self.table.descendants)(p.pid))?;
            // The tree below the pid is this record's only while the pid still is.
            if !self.alive(p)? {
                continue;
            }
            add(&mut candidates, p.clone(), Proof::Recorded);
            for info in below {
                add(&mut candidates, record_of(info), Proof::Below);
            }
        }

        // What the mechanism holds besides.
        if let Some(mechanism) = self.mechanism() {
            let held = match mechanism.held(self.recorded) {
                Ok(held) => held,
                Err(Gap::TableUnreadable) => return self.read(None),
                // A profile contradiction or failed query leaves us without the whole
                // classification. Neither a census line nor a tag can overrule it.
                Err(gap) => {
                    self.gaps.push(gap);
                    self.reach = None;
                    return None;
                }
            };
            if self.reach == Some(Reach::Session) {
                for (p, proof) in &candidates {
                    if *proof == Proof::Recorded
                        && !held.iter().any(|h| same(h, p))
                        && self.alive(p)?
                    {
                        self.unclassified(p.clone());
                        return None;
                    }
                }
            }
            for h in held {
                let known = |p: &ProcRecord| same(p, &h);
                if self.recorded.iter().any(known) || candidates.iter().any(|c| known(&c.0)) {
                    continue;
                }
                match self.judge(&h) {
                    Held::Mine => {
                        if self.alive(&h)? {
                            add(&mut candidates, h, Proof::Later);
                        }
                    }
                    Held::Anothers => {}
                    Held::Unknown => self.unclassified(h),
                }
            }
        }

        // The tag sweep: what carries the run's variable and has left the session's tree.
        let below = match &claude {
            Some(claude) => self.read((self.table.descendants)(claude.pid))?,
            None => Vec::new(),
        };
        for info in self.sweep(claude.as_ref(), &below)? {
            let p = record_of(info);
            if candidates.iter().any(|(c, _)| same(c, &p)) {
                continue;
            }
            match self.floor {
                Some(_) => add(&mut candidates, p, Proof::Later),
                None => self.unclassified(p),
            }
        }

        // What runs leadhand's own binary is never signalled, nor is anything above it.
        let mut live = Vec::new();
        for (p, proof) in candidates {
            match is_leadhands(&p, self.mode, self.calls.as_deref(), self.table) {
                Some(what) => {
                    if what != Leadhands::No {
                        self.read(never.add_chain(p.pid))?;
                    }
                    live.push((p, proof, what));
                }
                // One that is gone is no writer and needed no read; a live one whose
                // executable can't be read can't be classified.
                None => {
                    if self.alive(&p)? {
                        self.unclassified(p);
                    }
                }
            }
        }
        // The never-list is whole now. What it keeps from a signal is named, never passed
        // over: a writer could get itself onto it, as the parent of a process that runs
        // leadhand's binary, say. The one exception is the supervisor's own CLI call.
        let mut targets = Vec::new();
        for (p, proof, what) in live {
            if !never.pids.contains(&p.pid) {
                targets.push(p);
                continue;
            }
            match (proof, what) {
                (Proof::Recorded, _) => self.gaps.push(Gap::Alive(p)),
                (Proof::Below, _) => self.unclassified(p),
                (Proof::Later, Leadhands::Cli) => {}
                (Proof::Later, Leadhands::Unproven) => self.unclassified(p),
                (Proof::Later, Leadhands::No) => {
                    if !self.gaps.iter().any(|gap| names(gap, &p)) {
                        self.gaps.push(Gap::Alive(p));
                    }
                }
            }
        }
        self.never = Some(never);
        Some(targets)
    }

    /// The tag sweep: the live processes that carry the run's variable, less the session's
    /// tree (`claude` and all `below` it: what is in it is the session's own, or already the
    /// mechanism's to hold), that the tag sweep's first rule adds (`tracker::screen_with`, as
    /// the Codex runner's sweep applies it): not one that started before the dispatch was
    /// issued. A start that can't be ordered against the floor is not left out, which is the
    /// rule as PR #14 merged it; with no floor nothing is, and the caller signals none of
    /// them. The sweep's second rule, the chain no sweep stops, is the never-list, and
    /// `collect` applies it afterwards to every candidate alike, so that one it keeps from a
    /// signal is named and not dropped here. `None` when the process table can't be read. A
    /// sweep the environment reader's failed self-check keeps from being made finds nothing,
    /// as the runner's does; and a process whose environment can't be read is the mechanism's
    /// to hold, not the sweep's.
    fn sweep(&mut self, claude: Option<&ProcId>, below: &[ProcInfo]) -> Option<Vec<ProcInfo>> {
        // The variable as the run's processes carry it: the run as the call named it.
        let root = crate::paths::shown_absolute(&self.paths.root);
        let entry = [b"LEADHAND_RUN_DIR=", root.as_os_str().as_bytes()].concat();
        let found = match (self.table.tagged)(&entry) {
            Ok((found, _)) => found,
            Err(NoSweep::Environments) => Vec::new(),
            Err(NoSweep::Table) => return self.read(None),
        };
        let in_tree = |p: &ProcInfo| {
            claude.is_some_and(|c| c.pid == p.pid && c.start == p.start)
                || below.iter().any(|t| t.pid == p.pid && t.start == p.start)
        };
        let outside = found.into_iter().filter(|p| !in_tree(p)).collect();
        let (added, _, _) = tracker::screen_with(outside, self.floor, Some(&[]));
        Some(added)
    }

    /// Signals `targets` with the stop ladder, waiting `wait` for them to be gone, and looks
    /// at each again: what the ladder stopped.
    fn signal(&mut self, targets: Vec<ProcRecord>, wait: Duration) -> Vec<StoppedProc> {
        // A group is signalled only through a target that leads it (`Tracker::signal`).
        let group = |pgid: i32| self.never.as_ref().and_then(|never| never.group(pgid));
        let records = targets.iter().map(|t| StoppedProc {
            pid: t.pid,
            pgid: group(t.pgid),
            start: Some(t.start.clone()),
        });
        let mut tracker = Tracker::of_recorded(records.collect());
        tracker::stop(&mut tracker, Some(Instant::now() + wait));
        self.unreadable |= tracker.unconfirmed();
        // Every target is looked at again, whatever the ladder made of it: only one the table
        // shows gone is stopped.
        for t in &targets {
            match (self.table.presence)(t) {
                Presence::Gone => {}
                Presence::Alive => self.gaps.push(Gap::Alive(t.clone())),
                Presence::Unknown => self.unreadable = true,
            }
        }
        self.targets = targets;
        tracker.stopped()
    }

    /// What the mechanism still holds, after the stop. One of the dispatch's is alive,
    /// whatever the stop made of it; nothing is signalled now.
    fn look_again(&mut self) {
        let Some(mechanism) = self.mechanism() else {
            return;
        };
        let held = match mechanism.held(self.recorded) {
            Ok(held) => held,
            Err(Gap::TableUnreadable) => {
                self.unreadable = true;
                return;
            }
            Err(gap) => {
                self.gaps.push(gap);
                return;
            }
        };
        for h in held {
            let known = |p: &ProcRecord| same(p, &h);
            if !(self.recorded.iter().any(known) || self.targets.iter().any(known)) {
                // One the census doesn't attribute and the stop didn't signal. With no
                // never-list a read couldn't say, which is a gap already.
                if self.never.is_none() {
                    continue;
                }
                match self.judge(&h) {
                    Held::Anothers => continue,
                    Held::Unknown => {
                        self.unclassified(h);
                        continue;
                    }
                    // The dispatch's, and alive: one the never-list kept from a signal, or
                    // one that turned up since the signals. Unless it is leadhand's own.
                    Held::Mine => {
                        match is_leadhands(&h, self.mode, self.calls.as_deref(), self.table) {
                            Some(Leadhands::Cli) => continue,
                            Some(Leadhands::No) => {}
                            Some(Leadhands::Unproven) | None => {
                                self.unclassified(h);
                                continue;
                            }
                        }
                    }
                }
            }
            if !self.gaps.iter().any(|gap| names(gap, &h)) {
                self.gaps.push(Gap::Alive(h));
            }
        }
    }
}

// --------------------------------------------------------------------------
// The acknowledgment's second look (D27)

/// What the acknowledgment's second look found (`look_again`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SecondLook {
    /// The live processes it can see that may be the dispatch's writers.
    pub alive: Vec<ProcRecord>,
    /// What it could not cover of the evidence recorded before the crash, which the operator's
    /// word covers: a census line lost (`Gap::CensusLine`), a mechanism that answers nothing or
    /// can't be vouched for (its gap), a recorded process that can't be looked for
    /// (`Gap::Unclassified`).
    pub uncovered: Vec<Gap>,
}

/// The acknowledgment's second look (D27) at every writer leadhand knows of for dispatch `d`,
/// signalling nothing: the live processes it can see that may be the dispatch's writers. While
/// there is one, the acknowledgment changes nothing. It looks at
///
/// - every process recorded for it, by its identity (pid and start time): in the census
///   lines of its worker (any call, any launch), or with no worker recorded in every line of
///   the launch its worker ran under (`ran_under`), and in the gaps its blocked results and
///   `recovery_blocked` record;
/// - every member of a recorded process group or session, but for a group or session whose
///   recorded leader's pid is another process's now (its number reused);
/// - what carries the run's variable (`LEADHAND_RUN_DIR`), the tag sweep's matches;
/// - whatever the coverage mechanism of the launch the worker ran under holds now, asked in
///   that launch's own mode, whatever the run's is now.
///
/// A process recorded for the dispatch, or held by the mechanism, is a writer whoever it is:
/// this process or an ancestor of it too. Of a member or a match, one that started before the
/// dispatch was issued (its time floor, when it has one) is not its, nor is this process or an
/// ancestor (the operator's shell may share a recorded session).
///
/// It needs no `holder.json` and no live supervisor. What is lost of the evidence (a census
/// line that can't be read, a mechanism that answers nothing or that nothing vouches for, its
/// sandbox's folders not as they were made, say, and a process recorded with no start
/// time or a pid no process can have, which can't be looked for) is a gap in it, which the
/// operator's word covers: it looks at the rest, and names the gaps (`SecondLook::uncovered`).
/// Evidence that is there and can't be read now is another matter: a census file or a record
/// of the launch's sandbox folders that can't be read, or a process table, is the error, never
/// a look that found nothing. So is a look that can't be made now: a leadhand that runs in a
/// sandbox itself is no judge of the launch's (`coverage::Sandbox`). Where a mechanism is
/// available, only a complete scan holding no writers can clear the dispatch.
pub fn look_again(run: &Run, d: &Dispatch) -> Result<SecondLook> {
    look_again_with(&run.paths, d, &|mode, launch| {
        coverage::of_launch(coverage::for_mode(mode), &run.paths, launch)
    })
}

/// What covers a launch in a mode, by its nonce (`coverage::of_launch`), or a test's.
type MechanismOf<'a> = dyn Fn(GuardMode, Option<&str>) -> Result<Box<dyn Coverage>> + 'a;

/// `look_again` at the run whose paths are `paths`, asking `mechanism` what covers the launch.
fn look_again_with(paths: &RunPaths, d: &Dispatch, mechanism: &MechanismOf) -> Result<SecondLook> {
    let log = Log::read(paths)?;
    // The launch the dispatch's worker ran under (`ran_under`), in its own mode, whatever the
    // run's is now.
    let ran = ran_under(&log.events, d);
    let launch = ran.and_then(|l| l.launch.clone());
    let mode = match ran {
        Some(l) if l.guard.as_deref() == Some(GuardMode::On.as_str()) => GuardMode::On,
        _ => GuardMode::Off,
    };
    let mut recorded: Vec<ProcRecord> = Vec::new();
    let mut uncovered: Vec<Gap> = Vec::new();
    let note = |p: ProcRecord, recorded: &mut Vec<ProcRecord>| {
        if !recorded.iter().any(|r| same(r, &p)) {
            recorded.push(p);
        }
    };
    for e in &log.events {
        let records = match e {
            crate::state::Event::ResultRecorded(r) if r.dispatch_id.as_deref() == Some(d.id()) => {
                given(&r.gaps)
            }
            crate::state::Event::RecoveryBlocked(b) if b.dispatch_id.as_deref() == Some(d.id()) => {
                b.gaps.as_ref()
            }
            _ => None,
        };
        for p in records
            .into_iter()
            .flatten()
            .filter_map(|g| g.process.as_ref())
        {
            let id = |n: i64| i32::try_from(n).unwrap_or(0);
            let p = ProcRecord {
                pid: id(p.pid),
                start: p.start.clone(),
                ppid: id(p.ppid),
                pgid: id(p.pgid),
                sid: id(p.sid),
            };
            note(p, &mut recorded);
        }
    }
    let worker = recorded_worker(d);
    let agent = worker.and_then(|w| w.encode_utf8().ok());
    // A census that is there and can't be read is no gap: what it records is not known now.
    let read = census::read(paths).map_err(|e| {
        crate::error::Error::msg(format!(
            "the census {} can't be read, so what it records for dispatch {} is not known: {}",
            crate::paths::shown_absolute(&paths.guard_census).display(),
            d.id(),
            e.message
        ))
    })?;
    // A line of it lost is.
    uncovered.extend(read.losses.iter().map(|l| Gap::CensusLine(l.line)));
    // Its worker's lines; with no worker recorded, every line of the launch it ran under may
    // be its.
    let mine = read.lines.into_iter().filter(|l| match worker {
        Some(_) => Some(l.agent_id.as_str()) == agent,
        None => launch.as_deref() == Some(l.launch.as_str()),
    });
    for p in mine.flat_map(|l| l.procs) {
        note(p, &mut recorded);
    }
    let mechanism = mechanism(mode, launch.as_deref())?;
    let held = held_now(mechanism.as_ref(), &recorded, &mut uncovered)?;
    // A record that names no process that can be told from another can't be looked for.
    for p in recorded.iter().filter(|p| malformed(p)) {
        if !uncovered.iter().any(|gap| names(gap, p)) {
            uncovered.push(Gap::Unclassified(p.clone()));
        }
    }
    let floor = given(&d.req.issuer_start).filter(|floor| orders(floor));
    let alive = look_on(
        &crate::paths::shown_absolute(&paths.root),
        &recorded,
        &held,
        floor.map(String::as_str),
        &LookTable::live(),
    )?;
    Ok(SecondLook { alive, uncovered })
}

/// What the mechanism holds now, for the second look: a mechanism that answers nothing, or
/// that nothing vouches for (`Coverage::vouched`, which says why), is a gap in what the look
/// covers (`uncovered`). A scan that can't classify even one running process is an error.
/// It returns no list, even if it already found other writers.
fn held_now(
    mechanism: &dyn Coverage,
    recorded: &[ProcRecord],
    uncovered: &mut Vec<Gap>,
) -> Result<Vec<ProcRecord>> {
    match mechanism.vouched().and_then(|()| mechanism.held(recorded)) {
        Ok(held) if !held.iter().any(malformed) => Ok(held),
        Err(gap @ (Gap::NoMechanism | Gap::LauncherGone | Gap::Unvouched(_))) => {
            uncovered.push(gap);
            Ok(Vec::new())
        }
        Err(Gap::Unclassified(p)) => Err(crate::error::Error::msg(format!(
            "the current scan can't tell whether pid {} (started {}) is a writer of the dispatch",
            p.pid, p.start
        ))),
        Err(Gap::Error(why)) => Err(crate::error::Error::msg(why)),
        _ => Err(unreadable_table()),
    }
}

/// The process table as the second look reads it: the live one (`LookTable::live`), or a
/// test's.
struct LookTable<'a> {
    /// Whether the process a record names is alive under that identity.
    presence: &'a dyn Fn(&ProcRecord) -> Presence,
    /// Every process there is; `None` when the table can't be read.
    all: &'a dyn Fn() -> Option<Vec<ProcInfo>>,
    /// The processes of a session; `None` when the table can't be read.
    session: &'a dyn Fn(i32) -> Option<Vec<ProcInfo>>,
    /// The live processes whose environment holds an entry, or why no sweep could be made.
    tagged: &'a dyn Fn(&[u8]) -> Swept,
    /// This process and its ancestors; `None` when the table can't give the chain.
    chain: &'a dyn Fn() -> Option<Vec<i32>>,
}

impl LookTable<'static> {
    fn live() -> LookTable<'static> {
        LookTable {
            presence: &|p| procs::presence(Some(p.pid), Some(&p.start)),
            all: &sys::all_procs,
            session: &procs::in_session,
            tagged: &procs::tagged_bytes,
            chain: &|| {
                let me = getpid().as_raw_pid();
                procs::ancestors(me).map(|mut chain| {
                    chain.push(me);
                    chain
                })
            },
        }
    }
}

/// The error of a second look that could not read the process table.
fn unreadable_table() -> crate::error::Error {
    crate::error::Error::msg(
        "the process table can't be read, so whether a writer of the dispatch's is still alive \
         is not known",
    )
}

/// `look_again`'s look at the table, for the processes `recorded` for the dispatch, those the
/// mechanism `held`, and the run folder `root`'s tag (the run as its processes carry it, as the
/// call named it): the live ones that may be its writers.
fn look_on(
    root: &Path,
    recorded: &[ProcRecord],
    held: &[ProcRecord],
    floor: Option<&str>,
    table: &LookTable,
) -> Result<Vec<ProcRecord>> {
    let chain = (table.chain)().ok_or_else(unreadable_table)?;
    let mut alive: Vec<ProcRecord> = Vec::new();
    let seen = |p: ProcRecord, alive: &mut Vec<ProcRecord>| {
        if !alive.iter().any(|a| same(a, &p)) {
            alive.push(p);
        }
    };
    // Of a group, a session or the sweep: never this process or an ancestor.
    let member = |p: ProcRecord, alive: &mut Vec<ProcRecord>| {
        if !chain.contains(&p.pid) {
            seen(p, alive);
        }
    };
    // Recorded, and held by the mechanism: each by its identity, whoever it is.
    for p in recorded.iter().chain(held).filter(|p| !malformed(p)) {
        match (table.presence)(p) {
            Presence::Alive => seen(p.clone(), &mut alive),
            // A writer seen on this scan may have started a child before exiting. Its
            // disappearance clears only its own identity, never the launch's profile.
            Presence::Gone if held.iter().any(|h| same(h, p)) => {
                return Err(crate::error::Error::msg(format!(
                    "pid {} (started {}) exited during the scan and may have left a writer, \
                     so try the acknowledgment again",
                    p.pid, p.start
                )));
            }
            Presence::Gone => {}
            Presence::Unknown => return Err(unreadable_table()),
        }
    }
    // Of a group, a session or the sweep: not one that started before the dispatch was issued.
    let after_floor =
        |start: &str| floor.is_none_or(|f| procs::started_before(start, f) != Some(true));
    let all = (table.all)().ok_or_else(unreadable_table)?;
    // A recorded leader's pid that is another process's now: the group or session it led is
    // gone, and its number may be a new one's.
    let reused = |id: i32| {
        recorded.iter().any(|r| r.pid == id && !r.start.is_empty())
            && all.iter().any(|p| p.pid == id)
            && !recorded
                .iter()
                .any(|r| r.pid == id && all.iter().any(|p| p.pid == id && p.start == r.start))
    };
    let mut groups: Vec<i32> = recorded.iter().map(|r| r.pgid).filter(|g| *g > 1).collect();
    groups.sort_unstable();
    groups.dedup();
    for g in groups.into_iter().filter(|g| !reused(*g)) {
        let members = all.iter().filter(|p| p.pgid == g && !p.zombie);
        for p in members.filter(|p| after_floor(&p.start)) {
            member(record_of(p.clone()), &mut alive);
        }
    }
    let mut sessions: Vec<i32> = recorded.iter().map(|r| r.sid).filter(|s| *s > 1).collect();
    sessions.sort_unstable();
    sessions.dedup();
    for s in sessions.into_iter().filter(|s| !reused(*s)) {
        let members = (table.session)(s).ok_or_else(unreadable_table)?;
        for p in members
            .into_iter()
            .filter(|p| !p.zombie && after_floor(&p.start))
        {
            member(record_of(p), &mut alive);
        }
    }
    let entry = [b"LEADHAND_RUN_DIR=", root.as_os_str().as_bytes()].concat();
    match (table.tagged)(&entry) {
        Ok((found, _)) => {
            for p in found
                .into_iter()
                .filter(|p| !p.zombie && after_floor(&p.start))
            {
                member(record_of(p), &mut alive);
            }
        }
        // As the stop's sweep: one the environment reader's failed self-check keeps from
        // being made finds nothing.
        Err(NoSweep::Environments) => {}
        Err(NoSweep::Table) => return Err(unreadable_table()),
    }
    Ok(alive)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::ffi::OsStr;
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::CommandExt;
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

    /// A mechanism of reach `reach` that holds `held`, while each is alive.
    fn holds(reach: Reach, held: Vec<ProcRecord>) -> Double {
        Double {
            reach: Ok(reach),
            held: Box::new(move |_| Ok(held.iter().filter(|p| alive(p)).cloned().collect())),
        }
    }

    /// This test's parent: the session's `claude` of a `World`, unless a test names another.
    /// Everything a test starts is in its tree, as a session's processes are in `claude`'s.
    fn parent() -> ProcId {
        let pid = getppid().unwrap().as_raw_pid();
        // In a process whose table can't be read any start names it: nothing can be looked up.
        let start = procs::identify(pid).map_or_else(|| "0.000001".to_string(), |id| id.start);
        ProcId { pid, start }
    }

    /// Writes the run's `holder.json`, naming `claude` as the session's `claude`.
    fn holder(paths: &RunPaths, claude: &ProcId) {
        let record = serde_json::json!({
            "run_id": "r", "launcher_pid": 1, "launcher_start": null,
            "supervisor_pid": claude.pid, "supervisor_start": claude.start,
            "started_at": "t", "launch": LAUNCH,
        });
        std::fs::write(&paths.holder, record.to_string()).unwrap();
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
        holder(&paths, &parent());
        let worker = Worker {
            agent_id: AGENT.to_string(),
            launch: Some(LAUNCH.to_string()),
            transcript: saved(transcript),
            opener: opener.to_string(),
            // Issued by this test process: nothing a test starts is earlier.
            floor: procs::identify(getpid().as_raw_pid()).map(|me| me.start),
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

    #[test]
    fn overlap_a_file_tool_cannot_complete_a_bash_record_for_handback_or_recovery() {
        let id = call(3);
        let start = line(LAUNCH, AGENT, &id, CensusEvent::Start, vec![]);
        let end = line(LAUNCH, AGENT, &id, ended(Outcome::Succeeded), vec![]);
        let read = Line {
            tool: "Read".into(),
            ..end.clone()
        };
        assert!(!whole(&[&start, &read], &id));
        assert!(whole(&[&start, &end], &id));
    }

    #[test]
    fn overlap_bash_accounting_requires_one_start_before_its_own_end() {
        let id = call(3);
        let start = line(LAUNCH, AGENT, &id, CensusEvent::Start, vec![]);
        let end = line(LAUNCH, AGENT, &id, ended(Outcome::Succeeded), vec![]);
        let wrong = Line {
            agent_id: "another".into(),
            ..end.clone()
        };
        assert!(!whole(&[&start, &wrong], &id));
        assert!(!whole(&[&end, &start], &id));
        assert!(!whole(&[&start, &end, &start], &id));
        assert!(!whole(&[&start, &start, &end], &id));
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

        /// This world, its dispatch issued by a process that started at `floor`; by an older
        /// leadhand, which recorded no start, when `None`.
        fn issued_at(mut self, floor: Option<&str>) -> World {
            self.worker.floor = floor.map(str::to_string);
            self
        }

        /// Names `claude` as the session's `claude`.
        fn names(&self, claude: &ProcRecord) {
            let claude = ProcId {
                pid: claude.pid,
                start: claude.start.clone(),
            };
            holder(&self.paths, &claude);
        }

        /// The run's variable, as the launcher gives it to `claude`.
        fn tag(&self) -> (&'static str, &OsStr) {
            ("LEADHAND_RUN_DIR", self.paths.root.as_os_str())
        }

        /// The accounting at a guarded handback, reading the process table through `table`.
        fn handback_on(&self, coverage: &dyn Coverage, table: &Table) -> Accounting {
            self.handback_in(GuardMode::On, coverage, table)
        }

        /// The accounting at a handback of a run in `mode`, reading the process table through
        /// `table`.
        fn handback_in(
            &self,
            mode: GuardMode,
            coverage: &dyn Coverage,
            table: &Table,
        ) -> Accounting {
            let when = When::Handback;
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

    /// `answer`, its gaps in a set order: a sweep finds processes in the table's.
    fn sorted(answer: Accounting) -> Accounting {
        match answer {
            Accounting::Unaccounted { mut gaps } => {
                gaps.sort_by_key(|gap| format!("{gap:?}"));
                Accounting::Unaccounted { gaps }
            }
            accounted => accounted,
        }
    }

    /// A start no later than that of any process a test can name: the oldest ancestor's own.
    fn long_ago() -> String {
        let chain = procs::ancestors(getpid().as_raw_pid()).expect("this process's ancestors");
        let oldest = *chain.last().expect("an ancestor");
        procs::identify(oldest).expect("a live ancestor").start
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

    /// `running`, with `vars` in the process's environment.
    fn running_with(vars: &[(&str, &OsStr)]) -> (Kid, ProcRecord) {
        let mut cmd = Command::new("sleep");
        cmd.arg("30")
            .stdin(Stdio::null())
            .envs(vars.iter().copied());
        detach_session(&mut cmd);
        let kid = Kid(cmd.spawn().expect("spawn sleep"));
        let record = record_of(kid.pid(), true);
        (kid, record)
    }

    /// The start time of a process started now, strictly later than `earlier`'s.
    fn a_start_after(earlier: &ProcRecord) -> String {
        loop {
            std::thread::sleep(Duration::from_millis(20));
            let later = sleeper(false);
            let start = procs::identify(later.pid()).expect("a live process").start;
            if procs::started_before(&earlier.start, &start) == Some(true) {
                return start;
            }
        }
    }

    /// The live table, but for which processes run leadhand's own binary: `runs` says.
    fn table_where(runs: &dyn Fn(i32) -> Option<bool>) -> Table<'_> {
        Table {
            runs_leadhand: runs,
            ..Table::live()
        }
    }

    const ALL: [u32; 4] = [2, 3, 4, 5];
    const MODES: [(GuardMode, When); 4] = [
        (GuardMode::On, When::Handback),
        (GuardMode::On, When::Recovery),
        (GuardMode::Off, When::Handback),
        (GuardMode::Off, When::Recovery),
    ];

    #[test]
    fn no_mechanism_is_unaccounted_in_both_modes_but_none_by_rule_at_a_handback() {
        let w = world();
        w.record_whole(&ALL);
        let none = unaccounted(&[Gap::NoMechanism]);
        for (mode, when) in MODES {
            for mechanism in [
                Mechanism::None,
                Mechanism::CensusOnly,
                Mechanism::SandboxProfile,
            ] {
                // None by rule, at a handback: every call is whole, and nothing is alive.
                let want = if mechanism == Mechanism::None && when == When::Handback {
                    accounted(&[])
                } else {
                    none.clone()
                };
                assert_eq!(
                    w.account(&mechanism, mode, when),
                    want,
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
        // What it holds of the dispatch's is stopped, with no census record of it either.
        let (_kid, held) = running();
        let holding = session(vec![held.clone()]);
        assert_eq!(w.handback(&holding), accounted(&[&held]));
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
        // A guarded launch's mechanism, missing: its folders were never recorded.
        assert_eq!(
            w.handback(&Mechanism::SandboxProfile),
            unaccounted(&[Gap::NoMechanism])
        );
        assert!(!alive(&left));
    }

    /// A launch with no mechanism by rule (`Mechanism::None`: unguarded on macOS; Linux) is
    /// accounted at a handback by what the census attributes, in either mode: what that is is
    /// stopped, and then the handback is accounted. In recovery it accounts for nothing.
    #[test]
    fn a_launch_with_none_by_rule_is_accounted_at_a_handback_by_what_the_census_attributes() {
        for mode in [GuardMode::On, GuardMode::Off] {
            let w = world();
            let (_kid, left) = running();
            w.record_whole(&[2, 4, 5]);
            w.record(3, CensusEvent::Start, vec![]);
            w.record(3, ended(Outcome::Succeeded), vec![left.clone()]);
            assert_eq!(
                w.account(&Mechanism::None, mode, When::Handback),
                accounted(&[&left]),
                "{mode:?}"
            );
            assert!(!alive(&left), "{mode:?}");
            assert_eq!(
                w.account(&Mechanism::None, mode, When::Recovery),
                unaccounted(&[Gap::NoMechanism]),
                "{mode:?}"
            );
        }
    }

    /// A guarded launch with none by rule (on Linux) carries the hook, so it is owed a whole
    /// census record of each call that returned, as a mechanism is; an unguarded one is owed
    /// none.
    #[test]
    fn a_guarded_launch_with_none_by_rule_is_owed_a_census_record_of_each_call_that_returned() {
        // `_3` with an end and no start, `_4` with a start and no end, `_5` with no line.
        let w = world();
        w.record_whole(&[2]);
        w.record(3, ended(Outcome::Succeeded), vec![]);
        w.record(4, CensusEvent::Start, vec![]);
        assert_eq!(
            w.account(&Mechanism::None, GuardMode::On, When::Handback),
            unaccounted(&[lost(3), lost(4), lost(5)])
        );
        assert_eq!(
            w.account(&Mechanism::None, GuardMode::Off, When::Handback),
            accounted(&[])
        );
    }

    /// With none by rule a handback still blocks on what can't be read and on what may still
    /// run: a census line that can't be read, a call with no result, a recorded process the
    /// stop leaves alive, a transcript that can't be read. A call that returned is owed no
    /// census record: an unguarded launch keeps none.
    #[test]
    fn with_none_by_rule_a_handback_still_blocks_on_what_cant_be_read_or_may_still_run() {
        let none = Mechanism::None;
        let handback = |w: &World| w.account(&none, GuardMode::Off, When::Handback);
        // `_3` with an end and no start, `_4` with a start and no end, `_5` with no line: no
        // gap, though a mechanism that needs the census would have three.
        let w = world();
        w.record_whole(&[2]);
        w.record(3, ended(Outcome::Succeeded), vec![]);
        w.record(4, CensusEvent::Start, vec![]);
        assert_eq!(handback(&w), accounted(&[]));
        assert_eq!(
            w.handback(&covers()),
            unaccounted(&[lost(3), lost(4), lost(5)])
        );
        // A census line that can't be read.
        let w = world();
        w.record_whole(&ALL);
        let mut text = std::fs::read(&w.paths.guard_census).unwrap();
        text.extend_from_slice(b"{\"seq\":9,\"at\":");
        std::fs::write(&w.paths.guard_census, &text).unwrap();
        assert_eq!(handback(&w), unaccounted(&[Gap::CensusLine(9)]));
        // The saved transcript of a killed session: `toolu_fixture_3` has no result.
        let w = world_of("worker-killed", &handback_brief());
        w.record_whole(&[2]);
        w.record(3, CensusEvent::Start, vec![]);
        let no_result = Gap::NoResult {
            tool_use_id: call(3),
        };
        assert_eq!(handback(&w), unaccounted(&[no_result]));
        // A recorded process the table still shows after the signals: it outlived them.
        let w = world();
        w.record_whole(&ALL);
        let (_kid, sleeping) = running();
        w.record(4, ended(Outcome::Succeeded), vec![sleeping.clone()]);
        let presence = presence_but(3, Presence::Alive);
        let table = Table {
            presence: &presence,
            descendants: &procs::descendants,
            ..Table::live()
        };
        assert_eq!(
            w.handback_in(GuardMode::Off, &none, &table),
            unaccounted(&[Gap::Alive(sleeping.clone())])
        );
        // A transcript that is missing.
        let w = world();
        w.record_whole(&ALL);
        let tmp = tempfile::tempdir().unwrap();
        let missing = Worker {
            transcript: tmp.path().join("agent-gone.jsonl"),
            ..w.worker.clone()
        };
        let got = account_with(
            &w.paths,
            Ok(&missing),
            &none,
            GuardMode::Off,
            When::Handback,
            WAIT,
        );
        match got.unwrap() {
            Accounting::Unaccounted { gaps } => match gaps.as_slice() {
                [Gap::Transcript(why)] => assert!(why.contains("agent-gone.jsonl"), "{why}"),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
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

    /// This test binary run again as `parent_child`, in a session of its own with `vars` in its
    /// environment, and the `sleep 30` it started in another: the two processes' records, the
    /// child below its parent only in the tree. The parent is killed and reaped when the test
    /// ends, and the child killed if it is still that process.
    fn parent_and_child(vars: &[(&str, &OsStr)]) -> (Kid, ProcRecord, ProcRecord, Stray) {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "quiesce::tests::parent_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PARENT_CHILD, "1")
        .envs(vars.iter().copied())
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
        let stray = Stray(ProcId {
            pid: below.pid,
            start: below.start.clone(),
        });
        let shell = record_of(parent.pid(), true);
        (parent, shell, below, stray)
    }

    #[test]
    fn a_live_descendant_of_a_recorded_process_is_stopped_with_it() {
        let (_parent, shell, below, _stray) = parent_and_child(&[]);
        let w = world();
        w.record_whole(&[2, 3, 5]);
        w.record(4, CensusEvent::Start, vec![]);
        w.record(4, ended(Outcome::Succeeded), vec![shell.clone()]);
        // The shell here is this test binary, which `account` would take for leadhand's own:
        // the table says it isn't, as a worker's shell isn't.
        let no_one = |_: i32| Some(false);
        let got = w.handback_on(&covers(), &table_where(&no_one));
        assert_eq!(got, accounted(&[&shell, &below]));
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
            ..Table::live()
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
            ..Table::live()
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
                ..Table::live()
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
            ..Table::live()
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
        let handback = |worker: std::result::Result<&Worker, &Unread>, coverage: &dyn Coverage| {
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
        let no_worker = Unread {
            why: "dispatch c1-a1-fix-1 has no worker".to_string(),
            launch: w.worker.launch.clone(),
            floor: w.worker.floor.clone(),
        };
        let why = transcript_gap(handback(Err(&no_worker), &covers()));
        assert_eq!(why, "dispatch c1-a1-fix-1 has no worker");
        // With a guarded launch's mechanism missing as well, both are named.
        assert_eq!(
            handback(Ok(&missing), &Mechanism::SandboxProfile).unwrap(),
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
        let torn = Gap::CensusLine(9);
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
        let skipped = Gap::CensusLine(3);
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
    // What the mechanism holds, and what the tag sweep finds

    #[test]
    fn a_held_process_the_census_lacks_is_stopped_when_it_started_after_the_dispatch_was_issued() {
        let w = world();
        w.record_whole(&ALL);
        // What the mechanism holds as a descendant of a tool call's shell, with no census line
        // that names it: it started after the dispatch was issued, so it is the dispatch's to
        // stop. Under a mechanism that needs no record, and under one that needs the census.
        for reach in [Reach::Session, Reach::Recorded] {
            let (_kid, held) = running();
            let holding = holds(reach, vec![held.clone()]);
            assert_eq!(w.handback(&holding), accounted(&[&held]), "{reach:?}");
            assert!(!alive(&held), "{reach:?}");
        }
    }

    #[test]
    fn a_held_process_that_started_before_the_dispatch_was_issued_is_left_alone() {
        // The mechanism holds every descendant of every tool call's shell. One that started
        // before this dispatch was issued is an earlier dispatch's, or the supervisor's.
        let (kid, earlier) = running();
        let w = world().issued_at(Some(&a_start_after(&earlier)));
        w.record_whole(&ALL);
        let holding = session(vec![earlier.clone()]);
        assert_eq!(w.handback(&holding), accounted(&[]));
        assert!(alive(&earlier), "a process of another's was signalled");
        // The control: the same process, under a dispatch issued before it started.
        let w = world();
        w.record_whole(&ALL);
        assert_eq!(w.handback(&holding), accounted(&[&earlier]));
        drop(kid);
    }

    #[test]
    fn a_held_process_whose_start_cannot_be_ordered_is_unclassified_and_never_signalled() {
        let w = world();
        w.record_whole(&ALL);
        let (kid, sleeping) = running();
        // What the mechanism holds with a start it couldn't read, or with one that is no start
        // time: neither orders against the dispatch's. Nor does a record with a pid no
        // process can have name anything to order.
        let unread = ProcRecord {
            start: String::new(),
            ..sleeping.clone()
        };
        let odd = ProcRecord {
            start: "soon".to_string(),
            ..sleeping.clone()
        };
        let no_one = ProcRecord {
            pid: 0,
            ..sleeping.clone()
        };
        let all = vec![unread.clone(), odd.clone(), no_one.clone()];
        let holding = Double {
            reach: Ok(Reach::Session),
            held: Box::new(move |_| Ok(all.clone())),
        };
        assert_eq!(
            w.handback(&holding),
            unaccounted(&[
                Gap::Unclassified(unread),
                Gap::Unclassified(odd),
                Gap::Unclassified(no_one)
            ])
        );
        assert!(
            alive(&sleeping),
            "one that can't be classified was signalled"
        );
        drop(kid);
    }

    #[test]
    fn a_dispatch_with_no_start_recorded_signals_nothing_the_mechanism_holds_or_the_sweep_finds() {
        // A request an older leadhand wrote records no start. One that is no start time
        // records none either, nor does one in the format of another system's process table,
        // which no start here orders against.
        let elsewhere = if cfg!(target_os = "linux") {
            "1797038463.000001"
        } else {
            "ticks:98765"
        };
        for floor in [None, Some("soon"), Some(elsewhere)] {
            let w = world().issued_at(floor);
            w.record_whole(&ALL);
            // The session's `claude` is a process whose tree holds none of these.
            let (_claude_kid, claude) = running();
            w.names(&claude);
            let (held_kid, held) = running();
            let (tagged_kid, tagged) = running_with(&[w.tag()]);
            // What the census attributes is stopped all the same: its proof is its line.
            let (_kid, recorded) = running();
            w.record(4, ended(Outcome::Succeeded), vec![recorded.clone()]);
            let holding = holds(Reach::Recorded, vec![held.clone()]);
            assert_eq!(
                w.handback(&holding),
                unaccounted(&[
                    Gap::Unclassified(held.clone()),
                    Gap::Unclassified(tagged.clone())
                ]),
                "{floor:?}"
            );
            assert!(alive(&held) && alive(&tagged), "{floor:?}");
            assert!(!alive(&recorded), "{floor:?}");
            drop((held_kid, tagged_kid));
        }
    }

    #[test]
    fn the_tag_sweep_stops_what_left_the_sessions_tree_and_started_after_the_dispatch_was_issued() {
        let w = world();
        // Carrying the run's variable, outside the session's tree: one that started before
        // the dispatch was issued,
        let (early_kid, early) = running_with(&[w.tag()]);
        let w = w.issued_at(Some(&a_start_after(&early)));
        w.record_whole(&ALL);
        // and after it: the session's `claude` (here this test binary run again) and the
        // `sleep` below it, which carry the variable as everything in a session does; one
        // outside that tree; and one outside it that doesn't carry the variable.
        let (_claude_kid, claude, inside, _stray) = parent_and_child(&[w.tag()]);
        w.names(&claude);
        let (_kid, left) = running_with(&[w.tag()]);
        let (other_kid, other) = running();
        assert_eq!(w.handback(&holds_nothing()), accounted(&[&left]));
        assert!(!alive(&left));
        // The first of PR #14's rules refuses what started before the dispatch was issued; the
        // session's tree is left out of the sweep; and `claude` is never signalled.
        assert!(alive(&early), "started before the dispatch was issued");
        assert!(alive(&inside), "in the session's tree");
        assert!(alive(&claude), "the session's claude");
        assert!(alive(&other), "doesn't carry the run's variable");
        drop((early_kid, other_kid));
    }

    #[test]
    fn the_sessions_claude_is_never_signalled_nor_a_group_it_is_in() {
        let w = world();
        w.record_whole(&ALL);
        // A process that leads a group, and the session's `claude` in that group with it.
        let mut cmd = Command::new("sleep");
        cmd.arg("30").stdin(Stdio::null()).process_group(0);
        let leader_kid = Kid(cmd.spawn().expect("spawn sleep"));
        let leader = ProcRecord {
            pgid: leader_kid.pid(),
            ..record_of(leader_kid.pid(), false)
        };
        let mut cmd = Command::new("sleep");
        cmd.arg("30").stdin(Stdio::null()).process_group(leader.pid);
        let claude_kid = Kid(cmd.spawn().expect("spawn sleep"));
        let claude = ProcRecord {
            pgid: leader.pid,
            ..record_of(claude_kid.pid(), false)
        };
        w.names(&claude);
        // The census names the leader, and the mechanism holds it and leaves `claude` out, as
        // its contract says.
        w.record(4, ended(Outcome::Succeeded), vec![leader.clone()]);
        let holding = holds(Reach::Recorded, vec![leader.clone()]);
        // The leader is stopped by its own identity, alone: its group is `claude`'s.
        let stopped = StoppedProc {
            pid: leader.pid,
            pgid: None,
            start: Some(leader.start.clone()),
        };
        let want = Accounting::Accounted {
            stopped: vec![stopped],
        };
        assert_eq!(w.handback(&holding), want);
        assert!(!alive(&leader));
        assert!(alive(&claude), "the session's claude was signalled");
        // A mechanism that holds `claude` all the same doesn't get it signalled. But this one
        // started after the dispatch was issued, as no session's `claude` does: what is kept
        // from a signal is named, never passed over.
        let holding = holds(Reach::Recorded, vec![claude.clone()]);
        let named = unaccounted(&[Gap::Alive(claude.clone())]);
        assert_eq!(w.handback(&holding), named);
        assert!(alive(&claude), "the session's claude was signalled");
        // Named by the census, it is alive and can't be stopped: a gap, and still no signal.
        w.record(5, ended(Outcome::Succeeded), vec![claude.clone()]);
        assert_eq!(w.handback(&holding), named);
        assert!(alive(&claude), "the session's claude was signalled");
    }

    #[test]
    fn a_process_running_leadhands_own_binary_is_never_signalled() {
        for mode in [GuardMode::Off, GuardMode::On] {
            let w = world();
            w.record_whole(&ALL);
            // This test binary run again is, to `account`, leadhand's own binary. The `sleep`
            // it started is not.
            let (_kid, cli, below, _stray) = parent_and_child(&[]);
            let holding = holds(Reach::Recorded, vec![cli.clone(), below.clone()]);
            let want = match mode {
                // Unguarded, the binary it runs makes it a command of the supervisor's, as
                // `next` or `timer` is: left alone, and no gap.
                GuardMode::Off => accounted(&[&below]),
                // Guarded, a worker can run that binary too, so it shows nothing: left alone
                // all the same, and a process that can't be classified.
                GuardMode::On => unaccounted(&[Gap::Unclassified(cli.clone())]),
            };
            assert_eq!(w.account(&holding, mode, When::Handback), want, "{mode:?}");
            assert!(
                alive(&cli),
                "{mode:?}: a process running leadhand's binary was signalled"
            );
            // What it started is stopped either way.
            assert!(!alive(&below), "{mode:?}");
            // Named by the census, it is alive and can't be stopped: a gap, and still no
            // signal.
            w.record(4, ended(Outcome::Succeeded), vec![cli.clone()]);
            assert_eq!(
                w.account(&holding, mode, When::Handback),
                unaccounted(&[Gap::Alive(cli.clone())]),
                "{mode:?}"
            );
            assert!(
                alive(&cli),
                "{mode:?}: a process running leadhand's binary was signalled"
            );
        }
    }

    #[test]
    fn a_held_process_above_one_running_leadhands_binary_is_a_gap_and_never_signalled() {
        for mode in [GuardMode::On, GuardMode::Off] {
            let w = world();
            w.record_whole(&ALL);
            // What a worker's call left writing, and below it a command the table says runs
            // leadhand's binary, which the writer started so as to pass for the shell of a
            // command of the supervisor's.
            let (_kid, writer, cli, _stray) = parent_and_child(&[]);
            let cli_pid = cli.pid;
            let runs = move |pid: i32| Some(pid == cli_pid);
            let table = table_where(&runs);
            let holding = holds(Reach::Recorded, vec![writer.clone(), cli.clone()]);
            // Nothing above such a command is signalled, and the writer is named: what the
            // never-list keeps from a signal is never passed over.
            let want = match mode {
                GuardMode::On => {
                    unaccounted(&[Gap::Alive(writer.clone()), Gap::Unclassified(cli.clone())])
                }
                GuardMode::Off => unaccounted(&[Gap::Alive(writer.clone())]),
            };
            assert_eq!(w.handback_in(mode, &holding, &table), want, "{mode:?}");
            assert!(alive(&writer) && alive(&cli), "{mode:?}");
            // The census names the writer: it is alive and can't be stopped, and the command
            // below it, which the census's line reaches, can't be classified.
            w.record(4, ended(Outcome::Succeeded), vec![writer.clone()]);
            assert_eq!(
                w.handback_in(mode, &holding, &table),
                unaccounted(&[Gap::Alive(writer.clone()), Gap::Unclassified(cli.clone())]),
                "{mode:?}"
            );
            assert!(alive(&writer) && alive(&cli), "{mode:?}");
        }
    }

    #[test]
    fn a_swept_process_above_one_running_leadhands_binary_is_a_gap_and_never_signalled() {
        for mode in [GuardMode::On, GuardMode::Off] {
            let w = world();
            w.record_whole(&ALL);
            // The session's `claude` is a process whose tree holds none of these.
            let (_claude_kid, claude) = running();
            w.names(&claude);
            // Carrying the run's variable outside the session's tree: a writer, and below it a
            // command the table says runs leadhand's binary.
            let (_kid, writer, cli, _stray) = parent_and_child(&[w.tag()]);
            let cli_pid = cli.pid;
            let runs = move |pid: i32| Some(pid == cli_pid);
            let table = table_where(&runs);
            let want = match mode {
                GuardMode::On => {
                    unaccounted(&[Gap::Alive(writer.clone()), Gap::Unclassified(cli.clone())])
                }
                GuardMode::Off => unaccounted(&[Gap::Alive(writer.clone())]),
            };
            let got = w.handback_in(mode, &holds_nothing(), &table);
            assert_eq!(sorted(got), sorted(want), "{mode:?}");
            assert!(alive(&writer) && alive(&cli), "{mode:?}");
        }
    }

    #[test]
    fn a_swept_command_a_used_stamp_names_and_its_shell_are_the_supervisors_in_a_guarded_run() {
        for when in [When::Handback, When::Recovery] {
            let w = world();
            w.record_whole(&ALL);
            // The session's `claude` is a process whose tree holds none of these.
            let (_claude_kid, claude) = running();
            w.names(&claude);
            // Carrying the run's variable outside the session's tree: a shell, and below it a
            // command the table says runs leadhand's binary, as the supervisor's `timer` and
            // its shell are once their session is gone.
            let (_kid, shell, cli, _stray) = parent_and_child(&[w.tag()]);
            let cli_pid = cli.pid;
            let runs = move |pid: i32| Some(pid == cli_pid);
            let table = table_where(&runs);
            let account = |mode| {
                let got = account_on(
                    &w.paths,
                    Ok(&w.worker),
                    &holds_nothing(),
                    mode,
                    when,
                    WAIT,
                    &table,
                );
                sorted(got.unwrap())
            };
            // The command took its stamp: the used stamp names it and its shell, by pid and
            // start. Both are the supervisor's: never signalled, and no gap.
            std::fs::create_dir_all(&w.paths.guard_used).unwrap();
            let by = w
                .paths
                .guard_used
                .join(format!("{}.by.json", "ab".repeat(32)));
            let taken = serde_json::json!({
                "pid": cli.pid, "start": cli.start,
                "parent_pid": shell.pid, "parent_start": shell.start,
            });
            std::fs::write(&by, taken.to_string()).unwrap();
            assert_eq!(account(GuardMode::On), accounted(&[]), "{when:?}");
            assert!(alive(&shell) && alive(&cli), "{when:?}");
            // With no used stamp naming them they are what a worker's writer and a command it
            // started to pass for the supervisor's would be: never signalled, and named. So
            // they are when the used stamps can't be read.
            let named = sorted(unaccounted(&[
                Gap::Alive(shell.clone()),
                Gap::Unclassified(cli.clone()),
            ]));
            std::fs::remove_file(&by).unwrap();
            assert_eq!(account(GuardMode::On), named, "{when:?}");
            std::fs::remove_dir(&w.paths.guard_used).unwrap();
            std::fs::write(&w.paths.guard_used, taken.to_string()).unwrap();
            assert_eq!(account(GuardMode::On), named, "{when:?}");
            assert!(alive(&shell) && alive(&cli), "{when:?}");
            // An unguarded run asks no used stamp: its rule is the binary a process runs.
            if when == When::Handback {
                std::fs::remove_file(&w.paths.guard_used).unwrap();
                std::fs::create_dir_all(&w.paths.guard_used).unwrap();
                std::fs::write(&by, taken.to_string()).unwrap();
                let unguarded = unaccounted(&[Gap::Alive(shell.clone())]);
                assert_eq!(account(GuardMode::Off), unguarded);
                assert!(alive(&shell) && alive(&cli));
            }
        }
    }

    #[test]
    fn a_held_or_swept_ancestor_of_this_command_is_a_gap_when_it_started_after_the_dispatch() {
        // This process, which makes the handback and runs leadhand's binary, and its parent.
        let me = record_of(getpid().as_raw_pid(), false);
        let parent = record_of(getppid().unwrap().as_raw_pid(), false);
        let me_pid = me.pid;
        let runs = move |pid: i32| Some(pid == me_pid);
        let table = table_where(&runs);
        // A mechanism that holds both, which none should: the leadhand CLI runs outside what a
        // mechanism holds.
        let holding = holds(Reach::Recorded, vec![me.clone(), parent.clone()]);
        // The parent started before this dispatch was issued: another's, and no gap.
        let w = world();
        w.record_whole(&ALL);
        assert_eq!(
            w.handback_in(GuardMode::Off, &holding, &table),
            accounted(&[])
        );
        // Under a dispatch issued before it started it is one the never-list keeps from a
        // signal, and is named. This process is the supervisor's own command in an unguarded
        // run, and one that can't be classified in a guarded one.
        let w = world().issued_at(Some(&long_ago()));
        w.record_whole(&ALL);
        assert_eq!(
            w.handback_in(GuardMode::Off, &holding, &table),
            unaccounted(&[Gap::Alive(parent.clone())])
        );
        assert_eq!(
            w.handback_in(GuardMode::On, &holding, &table),
            unaccounted(&[Gap::Unclassified(me.clone()), Gap::Alive(parent.clone())])
        );
        // The same when it is the tag sweep that finds it: here the table says the parent
        // carries the run's variable, and the session's `claude` is another process.
        let (_claude_kid, claude) = running();
        w.names(&claude);
        let info = sys::proc_info(parent.pid).expect("this test's parent");
        let swept = super::record_of(info.clone());
        let carries = move |_: &[u8]| Ok((vec![info.clone()], Vec::new()));
        let table = Table {
            runs_leadhand: &runs,
            tagged: &carries,
            ..Table::live()
        };
        assert_eq!(
            w.handback_in(GuardMode::On, &holds_nothing(), &table),
            unaccounted(&[Gap::Alive(swept)])
        );
    }

    #[test]
    fn a_process_whose_arguments_name_leadhands_binary_is_not_protected() {
        let w = world();
        w.record_whole(&ALL);
        // `/bin/sleep`, started under this binary's name: what a process runs is what the
        // kernel records, whatever its argument area says.
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg0(std::env::current_exe().unwrap())
            .arg("30")
            .stdin(Stdio::null());
        detach_session(&mut cmd);
        let kid = Kid(cmd.spawn().expect("spawn /bin/sleep"));
        let posing = record_of(kid.pid(), true);
        assert_eq!(
            w.handback(&session(vec![posing.clone()])),
            accounted(&[&posing])
        );
        assert!(!alive(&posing));
    }

    #[test]
    fn a_live_candidate_whose_executable_cannot_be_read_is_unclassified_and_never_signalled() {
        let w = world();
        w.record_whole(&ALL);
        let unread = |_: i32| None;
        let table = table_where(&unread);
        // One the census names, one the mechanism holds, and a record of a process that is
        // gone, which is no writer and needs no read.
        let (recorded_kid, recorded) = running();
        let (held_kid, held) = running();
        let gone = ProcRecord {
            start: format!("{}0", recorded.start),
            ..recorded.clone()
        };
        w.record(4, ended(Outcome::Succeeded), vec![gone, recorded.clone()]);
        let holding = holds(Reach::Recorded, vec![recorded.clone(), held.clone()]);
        assert_eq!(
            w.handback_on(&holding, &table),
            unaccounted(&[
                Gap::Unclassified(recorded.clone()),
                Gap::Unclassified(held.clone())
            ])
        );
        assert!(alive(&recorded) && alive(&held));
        drop((recorded_kid, held_kid));
    }

    #[test]
    fn a_run_whose_holder_names_no_session_is_a_gap_and_nothing_is_signalled() {
        let w = world();
        w.record_whole(&ALL);
        let (kid, sleeping) = running();
        w.record(4, ended(Outcome::Succeeded), vec![sleeping.clone()]);
        // Who the session's `claude` is can't be told, so it can't be kept from the stop.
        let unreadable = unaccounted(&[Gap::TableUnreadable]);
        std::fs::remove_file(&w.paths.holder).unwrap();
        assert_eq!(w.handback(&holds_nothing()), unreadable);
        for text in [
            "{}",
            "not json",
            r#"{"supervisor_pid":true,"supervisor_start":"1797038463.000001"}"#,
            r#"{"supervisor_pid":7}"#,
        ] {
            std::fs::write(&w.paths.holder, text).unwrap();
            assert_eq!(w.handback(&holds_nothing()), unreadable, "{text}");
        }
        assert!(alive(&sleeping));
        // One that names a `claude` that is gone has no session to keep: the stop goes on.
        let gone = ProcId {
            pid: sleeping.pid,
            start: format!("{}0", sleeping.start),
        };
        holder(&w.paths, &gone);
        assert_eq!(w.handback(&holds_nothing()), accounted(&[&sleeping]));
        drop(kid);
    }

    #[test]
    fn a_sweep_or_a_session_tree_that_cannot_be_read_is_a_gap_and_nothing_is_signalled() {
        let w = world();
        w.record_whole(&ALL);
        let (claude_kid, claude) = running();
        w.names(&claude);
        let (kid, sleeping) = running();
        w.record(4, ended(Outcome::Succeeded), vec![sleeping.clone()]);
        let unreadable = unaccounted(&[Gap::TableUnreadable]);
        // The sweep can't read the process table.
        let no_table = |_: &[u8]| Err(NoSweep::Table);
        let table = Table {
            tagged: &no_table,
            ..Table::live()
        };
        assert_eq!(w.handback_on(&holds_nothing(), &table), unreadable);
        assert!(alive(&sleeping));
        // The tree below the session's `claude` can't be read.
        let claude_pid = claude.pid;
        let blind_below = move |pid: i32| {
            if pid == claude_pid {
                None
            } else {
                procs::descendants(pid)
            }
        };
        let table = Table {
            descendants: &blind_below,
            ..Table::live()
        };
        assert_eq!(w.handback_on(&holds_nothing(), &table), unreadable);
        assert!(alive(&sleeping));
        // A sweep the environment reader's failed self-check keeps from being made is one
        // PR #14's rules skip: the stop goes on without it.
        let no_reader = |_: &[u8]| Err(NoSweep::Environments);
        let table = Table {
            tagged: &no_reader,
            ..Table::live()
        };
        assert_eq!(
            w.handback_on(&holds_nothing(), &table),
            accounted(&[&sleeping])
        );
        drop((claude_kid, kid));
    }

    /// The mechanism of a guarded launch on macOS, in `account`, over the live process
    /// table. The sandbox is made up, since a test can put no process under a profile of its
    /// choosing where it may itself run in one: it answers for two of this test's processes
    /// as for a launch's, and for every other process as for one in no sandbox.
    #[cfg(target_os = "macos")]
    #[test]
    fn what_a_launchs_sandbox_holds_is_stopped_from_the_floor_on_with_no_census_record() {
        use super::coverage::tests::a_launch;
        use super::coverage::{Asks, Sandbox};

        let made = a_launch();
        // A process of the launch's from before the dispatch was issued: one a call of the
        // supervisor's left, say.
        let (_earlier_kid, earlier) = running();
        let w = world().issued_at(Some(&a_start_after(&earlier)));
        // One a call of the worker's left, in a session of its own. No census line names it.
        let (_kid, left) = running();
        // And one of the operator's, in no sandbox.
        let (_operators_kid, operators) = running();
        let launchs = [earlier.pid, left.pid];
        let granted = made.folders.granted();
        let sandboxed = |pid: i32| Ok(launchs.contains(&pid));
        let may_write = |pid: i32, path: &Path| Ok(!launchs.contains(&pid) || path == granted);
        let asks = Asks {
            me: getpid().as_raw_pid(),
            pids: &sys::all_pids,
            life: &sys::proc_life,
            sandboxed: &sandboxed,
            may_write: &may_write,
        };
        let sandbox = Sandbox::new(made.folders.clone(), asks);
        assert_eq!(w.handback(&sandbox), accounted(&[&left]));
        assert!(!alive(&left));
        assert!(alive(&earlier) && alive(&operators));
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
        holder(&paths, &parent());
        (tmp, paths)
    }

    /// Rewrites the run's events: the request of dispatch `ID` records `start` as the start of
    /// the process that issued it.
    fn issued(paths: &RunPaths, start: &str) {
        let text = std::fs::read_to_string(&paths.events).unwrap();
        let end = format!(r#""minutes":60,"issuer_start":"{start}"}}"#);
        let with_start = text.replace(r#""minutes":60}"#, &end);
        assert_ne!(text, with_start);
        std::fs::write(&paths.events, with_start).unwrap();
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
    fn found(paths: &RunPaths, claude: &Path) -> std::result::Result<Worker, Unread> {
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
            floor: None,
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
        let why = |paths: &RunPaths, projects: &Path| found(paths, projects).unwrap_err().why;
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
        let unread = found(&no_worker, projects_tmp.path()).unwrap_err();
        let reason = unread.why.clone();
        let got = account_with(
            &paths,
            Err(&unread),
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

    #[test]
    fn a_dispatchs_floor_is_the_start_its_request_records() {
        let brief = format!("\"{}\"", handback_brief());
        let (projects_tmp, _) = projects(AGENT);
        let (_tmp, paths) = events(&brief, &started(4, &format!("\"{AGENT}\"")));
        // A request an older leadhand wrote records none.
        assert_eq!(found(&paths, projects_tmp.path()).unwrap().floor, None);
        issued(&paths, "1797038463.000001");
        let worker = found(&paths, projects_tmp.path()).unwrap();
        assert_eq!(worker.floor.as_deref(), Some("1797038463.000001"));
    }

    /// C-I1: a start recovery made up for a dispatch (`<id>:unrecorded`, `reconciled`), after
    /// the relaunch's `launched`, records no worker: no transcript is looked for, and what the
    /// accounting knows of the dispatch is its request's, the launch it was issued under and
    /// the start of the process that issued it, never the relaunch. So it is with no start at
    /// all. A worker recorded whose transcript isn't there ran under the launch before its
    /// start.
    #[test]
    fn a_dispatch_with_no_worker_recorded_is_known_by_its_requests_launch_and_floor() {
        const FLOOR: &str = "1797038463.000001";
        let brief = format!("\"{}\"", handback_brief());
        let (projects_tmp, _) = projects(AGENT);
        let synthesized = format!(
            r#"{{"seq":4,"ts":"t","kind":"worker_started","dispatch_id":"{ID}","worker_id":"{ID}:unrecorded","card":1,"deadline":"2099-01-01T00:00:00Z","session":null,"reconciled":true}}
"#
        );
        let no_worker = Unread {
            why: format!("dispatch {ID} has no worker recorded, so no transcript shows its calls"),
            launch: Some("n1".to_string()),
            floor: Some(FLOOR.to_string()),
        };
        for more in [format!("{synthesized}{LATER}"), String::new()] {
            let (_tmp, paths) = events(&brief, &more);
            issued(&paths, FLOOR);
            assert_eq!(found(&paths, projects_tmp.path()), Err(no_worker.clone()));
        }
        let elsewhere = format!("{}{LATER}", started(4, "\"a0000000000000009\""));
        let (_tmp, paths) = events(&brief, &elsewhere);
        issued(&paths, FLOOR);
        let unread = found(&paths, projects_tmp.path()).unwrap_err();
        let known = (unread.launch.as_deref(), unread.floor.as_deref());
        assert_eq!(known, (Some("n2"), Some(FLOOR)));
    }

    /// C-I1 and C-M5: when the dispatch's calls can't be read (no worker recorded, in
    /// recovery; a transcript that isn't there, at a handback), the accounting still stops
    /// what is the dispatch's by proofs that need no transcript: what the mechanism holds, and
    /// what the tag sweep finds outside the session's tree, each started no earlier than the
    /// dispatch was issued (its request's floor). It still blocks, naming why.
    #[test]
    fn what_is_held_and_swept_is_stopped_even_when_the_dispatchs_calls_cant_be_read() {
        let w = world();
        w.record_whole(&ALL);
        // The session's `claude` is a process whose tree holds none of these.
        let (_claude_kid, claude) = running();
        w.names(&claude);
        let tmp = tempfile::tempdir().unwrap();
        let missing = Worker {
            transcript: tmp.path().join("agent-gone.jsonl"),
            ..w.worker.clone()
        };
        let no_worker = Unread {
            why: format!("dispatch {ID} has no worker recorded, so no transcript shows its calls"),
            launch: w.worker.launch.clone(),
            floor: w.worker.floor.clone(),
        };
        for (worker, when) in [
            (Err(&no_worker), When::Recovery),
            (Ok(&missing), When::Handback),
        ] {
            let (_held_kid, held) = running();
            let (_tagged_kid, tagged) = running_with(&[w.tag()]);
            let holding = holds(Reach::Session, vec![held.clone()]);
            let got = account_with(&w.paths, worker, &holding, GuardMode::On, when, WAIT);
            let Accounting::Unaccounted { gaps } = got.unwrap() else {
                panic!("accounted: {when:?}");
            };
            let [Gap::Transcript(why)] = gaps.as_slice() else {
                panic!("{when:?}: {gaps:?}");
            };
            match worker {
                Err(unread) => assert_eq!(why, &unread.why),
                Ok(_) => assert!(why.contains("agent-gone.jsonl"), "{why}"),
            }
            assert!(
                !alive(&held),
                "{when:?}: what the mechanism holds was left running"
            );
            assert!(
                !alive(&tagged),
                "{when:?}: what the sweep finds was left running"
            );
        }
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
    /// `coverage::for_mode` establishes, as the launch the worker ran under has it
    /// (`coverage::of_launch`). That is none in either mode: where `for_mode` names the
    /// sandbox's profile, no launch of this run has its folders recorded; where it names none,
    /// by rule (unguarded; Linux), a handback is accounted by the census alone, and only
    /// recovery has no mechanism.
    #[test]
    fn account_finds_no_mechanism_for_a_run_in_either_mode_but_none_by_rule_at_a_handback() {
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
            let by_rule = mode == GuardMode::Off || !cfg!(target_os = "macos");
            let rest = if by_rule && when == When::Handback {
                &gaps[..]
            } else {
                assert_eq!(gaps[0], Gap::NoMechanism, "{mode:?} {when:?}");
                &gaps[1..]
            };
            match rest {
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
        // With no mechanism stood in, as for a launch with none by rule, what the census
        // attributes is stopped, and that alone accounts for the handback.
        let (_kid, left) = running();
        record(5, ended(Outcome::Succeeded), vec![left.clone()]);
        let stopped = format!("{:?}", accounted(&[&left]));
        assert_eq!(account_under(tmp.path(), claude.path(), "none"), stopped);
        assert!(!alive(&left));
    }

    /// The whole of `account` again: the floor from the dispatch's request, the session's
    /// `claude` from `holder.json`, and the sweep for the run's variable.
    #[cfg(feature = "testing")]
    #[test]
    fn account_sweeps_for_the_runs_variable_from_the_start_the_request_records() {
        let brief = format!("\"{}\"", handback_brief());
        let (tmp, paths) = events(&brief, &started(4, &format!("\"{AGENT}\"")));
        loadable(tmp.path());
        let (claude_dir, _) = projects(AGENT);
        for n in ALL {
            let start = line(LAUNCH, AGENT, &call(n), CensusEvent::Start, vec![]);
            let end = line(LAUNCH, AGENT, &call(n), ended(Outcome::Succeeded), vec![]);
            census::append(&paths, &start).unwrap();
            census::append(&paths, &end).unwrap();
        }
        // The session's `claude` is a process whose tree holds nothing of this test's.
        let (_claude_kid, claude) = running();
        let claude = ProcId {
            pid: claude.pid,
            start: claude.start,
        };
        holder(&paths, &claude);
        let (_kid, left) = running_with(&[("LEADHAND_RUN_DIR", tmp.path().as_os_str())]);
        // A request that records no start: what carries the run's variable can't be
        // classified, and isn't signalled.
        let unclassified = format!("{:?}", unaccounted(&[Gap::Unclassified(left.clone())]));
        let got = account_under(tmp.path(), claude_dir.path(), "covers");
        assert_eq!(got, unclassified);
        assert!(alive(&left));
        // One that records when its `next` call started (here, when this test did): what
        // carries the variable started later, and is stopped.
        let me = procs::identify(getpid().as_raw_pid()).unwrap();
        issued(&paths, &me.start);
        let stopped = format!("{:?}", accounted(&[&left]));
        let got = account_under(tmp.path(), claude_dir.path(), "covers");
        assert_eq!(got, stopped);
        assert!(!alive(&left));
    }

    /// The whole of `account` under the platform's own mechanism, which on macOS is the
    /// sandbox of the launch the dispatch's worker ran under, once that launch's folders are
    /// recorded. No test can put a process of its own under a launch's profile, so this one
    /// sees what `account` answers when the launch has none running, where the test runs: in
    /// no sandbox, accounted with nothing to stop; in a sandbox (Claude Code's, say), nothing
    /// vouched for; on Linux, none by rule in a guarded launch, which is owed a census record
    /// of each call that returned, and has none here: each is lost.
    #[cfg(feature = "testing")]
    #[test]
    fn account_asks_the_sandbox_of_the_launch_the_dispatchs_worker_ran_under() {
        use super::coverage::record_folders;
        use super::coverage::tests::{NONCE, a_launch, proven};

        let brief = format!("\"{}\"", handback_brief());
        let (tmp, paths) = events(&brief, &started(4, &format!("\"{AGENT}\"")));
        loadable(tmp.path());
        let (claude, _) = projects(AGENT);
        // The worker started under the second launch: by a nonce such as a launcher makes.
        let text = std::fs::read_to_string(&paths.events).unwrap();
        let launched = text.replace(r#""launch":"n2""#, &format!(r#""launch":"{NONCE}""#));
        assert_ne!(text, launched);
        std::fs::write(&paths.events, launched).unwrap();
        let me = procs::identify(getpid().as_raw_pid()).unwrap();
        issued(&paths, &me.start);
        // A process of the operator's, started since the dispatch was issued: never stopped.
        let (_kid, operators) = running();
        let answer = || account_under(tmp.path(), claude.path(), "");
        // On Linux a guarded launch has no mechanism by rule, and carries the hook: each of its
        // calls that returned is owed a census record, and none was kept.
        let none = if cfg!(target_os = "macos") {
            format!("{:?}", unaccounted(&[Gap::NoMechanism]))
        } else {
            format!("{:?}", unaccounted(&[lost(2), lost(3), lost(4), lost(5)]))
        };
        // No folders are recorded for the launch: no mechanism on macOS, the census alone on
        // Linux.
        assert_eq!(answer(), none);
        // Nor do those of another launch of the run make one.
        let made = a_launch();
        record_folders(
            &paths,
            "fedcba9876543210fedcba9876543210",
            proven(&made.folders),
        )
        .unwrap();
        assert_eq!(answer(), none);
        record_folders(&paths, NONCE, proven(&made.folders)).unwrap();
        let want = if !cfg!(target_os = "macos") {
            none
        } else if matches!(sys::sandboxed(getpid().as_raw_pid()), Ok(false)) {
            format!("{:?}", accounted(&[]))
        } else {
            format!("{:?}", unaccounted(&[Gap::TableUnreadable]))
        };
        assert_eq!(answer(), want);
        assert!(alive(&operators));
    }

    // -- the acknowledgment's second look (D27) ------------------------------------------

    /// The second look at the live table, for `recorded` and `held`, with the time floor
    /// `floor`, of a run folder no process is tagged with.
    fn look(recorded: &[ProcRecord], held: &[ProcRecord], floor: Option<&str>) -> Vec<i32> {
        let root = Path::new("/no such run folder");
        let alive = look_on(root, recorded, held, floor, &LookTable::live()).unwrap();
        alive.iter().map(|p| p.pid).collect()
    }

    /// A record of no live process, in process group `pgid` and session `sid`.
    fn gone_in(pgid: i32, sid: i32) -> ProcRecord {
        let (kid, mut gone) = running();
        drop(kid);
        assert!(!alive(&gone));
        gone.pgid = pgid;
        gone.sid = sid;
        gone
    }

    #[test]
    fn the_second_look_names_a_recorded_process_alive_by_its_identity_and_signals_nothing() {
        let (kid, p) = running();
        assert_eq!(look(std::slice::from_ref(&p), &[], None), [p.pid]);
        assert!(alive(&p));
        // Whatever the mechanism holds, too.
        assert_eq!(look(&[], std::slice::from_ref(&p), None), [p.pid]);
        drop(kid);
        assert_eq!(look(std::slice::from_ref(&p), &[], None), Vec::<i32>::new());
    }

    #[test]
    fn the_second_look_names_the_members_of_a_recorded_group_or_session() {
        let (_kid, p) = running();
        assert_eq!(look(&[gone_in(p.pid, 0)], &[], None), [p.pid]);
        assert_eq!(look(&[gone_in(0, p.sid)], &[], None), [p.pid]);
        // But one that started before the dispatch was issued, which isn't its.
        let floor = a_start_after(&p);
        assert_eq!(
            look(&[gone_in(p.pid, p.sid)], &[], Some(&floor)),
            Vec::<i32>::new()
        );
        // A recorded process itself is the dispatch's, floor or none.
        assert_eq!(look(std::slice::from_ref(&p), &[], Some(&floor)), [p.pid]);
    }

    /// Review focus 3: identity is the pid and the start time, never the pid alone.
    #[test]
    fn a_recorded_pid_another_process_has_now_is_not_counted_nor_the_group_or_session_it_led() {
        let (_kid, p) = running();
        let mut reused = p.clone();
        reused.start = long_ago();
        assert_ne!(reused.start, p.start);
        assert_eq!(look(&[reused.clone()], &[], None), Vec::<i32>::new());
        // A member's record naming the reused leader's group and session counts nothing either.
        assert_eq!(
            look(&[reused, gone_in(p.pid, p.sid)], &[], None),
            Vec::<i32>::new()
        );
        assert!(alive(&p));
    }

    /// I1: a process recorded for the dispatch, or held by the mechanism, is a writer whoever
    /// it is: this process and its parent, recorded, are named.
    #[test]
    fn the_second_look_names_a_recorded_or_held_process_even_when_it_is_this_process_or_an_ancestor()
     {
        let me = getpid().as_raw_pid();
        let parent = getppid().unwrap().as_raw_pid();
        // No group or session: only the records themselves are looked at.
        let bare = |pid| ProcRecord {
            pgid: 0,
            sid: 0,
            ..record_of(pid, false)
        };
        assert_eq!(look(&[bare(me), bare(parent)], &[], None), [me, parent]);
        assert_eq!(look(&[], &[bare(me)], None), [me]);
    }

    /// What the look finds by a recorded group or session, or by the tag sweep, is never this
    /// process or an ancestor (the operator's shell may share a recorded session): only the
    /// others are named.
    #[test]
    fn the_second_look_never_counts_this_process_or_an_ancestor_found_by_group_session_or_sweep() {
        let me = getpid().as_raw_pid();
        let info = |pid: i32, pgid: i32| ProcInfo {
            pid,
            ppid: 1,
            pgid,
            start: "1.000000".into(),
            zombie: false,
            uid: 0,
        };
        let (group, session) = (900_001, 900_002);
        let gone = ProcRecord {
            pid: 900_003,
            start: "1.000000".into(),
            ppid: 1,
            pgid: group,
            sid: session,
        };
        let presence = |_: &ProcRecord| Presence::Gone;
        let all = || Some(vec![info(me, group), info(900_004, group)]);
        let in_session = |_: i32| Some(vec![info(me, 1), info(900_005, 1)]);
        let tagged = |_: &[u8]| -> Swept { Ok((vec![info(me, 1), info(900_006, 1)], Vec::new())) };
        let chain = || Some(vec![me]);
        let table = LookTable {
            presence: &presence,
            all: &all,
            session: &in_session,
            tagged: &tagged,
            chain: &chain,
        };
        let alive = look_on(Path::new("/r"), &[gone], &[], None, &table).unwrap();
        let pids: Vec<i32> = alive.iter().map(|p| p.pid).collect();
        assert_eq!(pids, [900_004, 900_005, 900_006]);
    }

    #[test]
    fn the_second_look_names_what_carries_the_runs_tag_since_the_dispatch_was_issued() {
        let tmp = tempfile::tempdir().unwrap();
        let (_kid, tagged) = running_with(&[("LEADHAND_RUN_DIR", tmp.path().as_os_str())]);
        let at = |floor: Option<&str>| {
            let alive = look_on(tmp.path(), &[], &[], floor, &LookTable::live()).unwrap();
            alive.iter().map(|p| p.pid).collect::<Vec<i32>>()
        };
        assert_eq!(at(None), [tagged.pid]);
        assert_eq!(at(Some(&long_ago())), [tagged.pid]);
        assert_eq!(at(Some(&a_start_after(&tagged))), Vec::<i32>::new());
    }

    /// Constraint point 3: the second look never concludes nothing is alive without reading
    /// the process table; one it can't read is the error.
    #[test]
    fn a_table_the_second_look_cant_read_is_the_error_never_a_look_that_found_nothing() {
        let (_kid, p) = running();
        let unknown = |_: &ProcRecord| Presence::Unknown;
        let no_table = || None;
        let no_chain = || None;
        let no_session = |_: i32| None;
        let no_sweep = |_: &[u8]| Err(NoSweep::Table);
        let tables = [
            LookTable {
                presence: &unknown,
                ..LookTable::live()
            },
            LookTable {
                all: &no_table,
                ..LookTable::live()
            },
            LookTable {
                session: &no_session,
                ..LookTable::live()
            },
            LookTable {
                tagged: &no_sweep,
                ..LookTable::live()
            },
            LookTable {
                chain: &no_chain,
                ..LookTable::live()
            },
        ];
        for (n, table) in tables.iter().enumerate() {
            let e =
                look_on(Path::new("/r"), std::slice::from_ref(&p), &[], None, table).unwrap_err();
            assert_eq!(e.message, unreadable_table().message, "table {n}");
        }
    }

    /// A mechanism made up for the second look: what it says of its vouching and holdings.
    struct Says {
        vouched: std::result::Result<(), Gap>,
        held: std::result::Result<Vec<ProcRecord>, Gap>,
    }

    impl Coverage for Says {
        fn reach(&self, _when: When) -> std::result::Result<Reach, Gap> {
            Ok(Reach::Session)
        }

        fn vouched(&self) -> std::result::Result<(), Gap> {
            self.vouched.clone()
        }

        fn held(&self, _recorded: &[ProcRecord]) -> std::result::Result<Vec<ProcRecord>, Gap> {
            self.held.clone()
        }
    }

    fn scanned(pid: i32) -> ProcRecord {
        ProcRecord {
            pid,
            start: "1.000000".into(),
            ppid: 1,
            pgid: pid,
            sid: pid,
        }
    }

    fn census_member() -> ProcRecord {
        ProcRecord {
            pgid: 900_001,
            ..scanned(900_002)
        }
    }

    // A census member with its own child, also found by the sweep. The group leader is
    // independently recorded: even if it can be stopped, its group must not be signalled.
    fn proposed_stops(
        member: &ProcRecord,
        floor: Option<&str>,
        coverage: &dyn Coverage,
    ) -> (Vec<i32>, Option<i32>, Vec<Gap>) {
        let tmp = run_dir();
        let paths = run_paths(tmp.path());
        let leader = ProcRecord {
            start: "3.000000".into(),
            ..scanned(member.pgid)
        };
        let child = ProcInfo {
            pid: 900_003,
            ppid: member.pid,
            pgid: 900_003,
            start: "4.000000".into(),
            zombie: false,
            uid: 1,
        };
        let descendants = |pid| {
            Some(if pid == member.pid {
                vec![child.clone()]
            } else {
                vec![]
            })
        };
        let swept = |_: &[u8]| {
            Ok((
                vec![ProcInfo {
                    pid: member.pid,
                    ppid: member.ppid,
                    pgid: member.pgid,
                    start: member.start.clone(),
                    zombie: false,
                    uid: 1,
                }],
                vec![],
            ))
        };
        let table = Table {
            presence: &|_| Presence::Alive,
            descendants: &descendants,
            runs_leadhand: &|_| Some(false),
            tagged: &swept,
        };
        let mut stop = Stop {
            paths: &paths,
            coverage,
            reach: coverage.reach(When::Handback).ok(),
            mode: GuardMode::On,
            floor,
            table: &table,
            recorded: &[leader, member.clone()],
            calls: Some(vec![]),
            never: None,
            targets: vec![],
            gaps: vec![],
            unreadable: false,
        };
        let never = Never {
            pids: vec![],
            groups: vec![],
        };
        let targets = stop.collect_on(never, None).unwrap_or_default();
        let group = stop.never.as_ref().and_then(|n| n.group(member.pgid));
        if stop.unreadable {
            stop.gaps.push(Gap::TableUnreadable);
        }
        (targets.iter().map(|p| p.pid).collect(), group, stop.gaps)
    }

    #[test]
    fn census_ownership_a_recorded_member_before_the_floor_cannot_authorize_a_stop() {
        let member = census_member();
        let profile = Double {
            reach: Ok(Reach::Session),
            held: Box::new(|records| Ok(records.to_vec())),
        };
        let (targets, group, gaps) = proposed_stops(&member, Some("2.000000"), &profile);
        assert!(
            !targets.contains(&member.pid) && !targets.contains(&900_003),
            "{targets:?}"
        );
        assert_eq!(group, None);
        assert!(gaps.iter().any(|g| names(g, &member)), "{gaps:?}");
    }

    #[test]
    fn census_ownership_a_contrary_profile_prevents_signals_even_through_the_group_or_sweep() {
        let member = census_member();
        let profile = Says {
            vouched: Ok(()),
            held: Err(Gap::Unclassified(member.clone())),
        };
        let (targets, group, gaps) = proposed_stops(&member, Some("1.000000"), &profile);
        assert!(
            !targets.contains(&member.pid) && !targets.contains(&900_003),
            "{targets:?}"
        );
        assert_eq!(group, None);
        assert_eq!(gaps, vec![Gap::Unclassified(member)]);
    }

    #[test]
    fn census_ownership_a_session_scan_without_a_floor_is_no_dispatch_proof() {
        let member = census_member();
        for reach in [Reach::Recorded, Reach::Session] {
            let profile = Double {
                reach: Ok(reach),
                held: Box::new(|records| Ok(records.to_vec())),
            };
            let (targets, group, gaps) = proposed_stops(&member, None, &profile);
            if reach == Reach::Recorded {
                assert_eq!(targets, [900_001, 900_002, 900_003]);
                assert_eq!(group, Some(900_001));
                assert!(gaps.is_empty());
            } else {
                assert!(targets.is_empty(), "{targets:?}");
                assert_eq!(group, None);
                assert!(!gaps.is_empty());
            }
        }
    }

    #[test]
    fn census_ownership_a_malformed_record_cannot_be_signalled_by_group_or_sweep() {
        let mut member = census_member();
        member.start.clear();
        let (targets, group, gaps) = proposed_stops(&member, Some("1.000000"), &holds_nothing());
        assert!(!targets.contains(&member.pid), "{targets:?}");
        assert_eq!(group, None);
        assert_eq!(gaps, [Gap::Unclassified(member)]);
    }

    #[test]
    fn census_ownership_a_live_process_absent_from_the_profile_stays_unclassified() {
        let member = census_member();
        let profile = Double {
            reach: Ok(Reach::Session),
            held: Box::new(|records| Ok(vec![records[0].clone()])),
        };
        let (targets, group, gaps) = proposed_stops(&member, Some("1.000000"), &profile);
        assert!(
            !targets.contains(&member.pid) && !targets.contains(&900_003),
            "{targets:?}"
        );
        assert_eq!(group, None);
        assert_eq!(gaps, [Gap::Unclassified(member)]);
    }

    #[test]
    fn census_ownership_the_floor_still_applies_without_launch_proof() {
        let member = census_member();
        let missing = Mechanism::SandboxProfile;
        let (targets, group, gaps) = proposed_stops(&member, Some("2.000000"), &missing);
        assert!(targets.is_empty() && group.is_none());
        assert_eq!(gaps, [Gap::Unclassified(member.clone())]);
        let (targets, _, _) = proposed_stops(&member, Some("1.000000"), &missing);
        assert_eq!(targets, [900_001, 900_002, 900_003]);
        let unreadable = Says {
            vouched: Ok(()),
            held: Err(Gap::TableUnreadable),
        };
        let (targets, group, gaps) = proposed_stops(&member, Some("1.000000"), &unreadable);
        assert!(targets.is_empty() && group.is_none());
        assert_eq!(gaps, [Gap::TableUnreadable]);
    }

    #[test]
    fn census_ownership_missing_launch_proof_and_no_floor_cannot_place_a_session_snapshot() {
        let member = census_member();
        let (targets, _, _) = proposed_stops(&member, None, &Mechanism::None);
        assert_eq!(targets, [900_001, 900_002, 900_003]);
        let (targets, group, gaps) = proposed_stops(&member, None, &Mechanism::SandboxProfile);
        assert!(targets.is_empty(), "{targets:?}");
        assert_eq!(group, None);
        assert!(!gaps.is_empty());
    }

    #[test]
    fn the_second_look_refuses_a_current_scan_that_cant_classify_a_running_process() {
        let mechanism = Says {
            vouched: Ok(()),
            held: Err(Gap::Unclassified(scanned(900_001))),
        };
        let mut uncovered = Vec::new();
        let error = held_now(&mechanism, &[], &mut uncovered).unwrap_err();
        assert!(error.message.contains("pid 900001"), "{error:?}");
        assert!(uncovered.is_empty());
    }

    #[test]
    fn the_second_look_refuses_a_current_scan_with_a_missing_start_time() {
        let mut p = scanned(900_001);
        p.start.clear();
        let mechanism = Says {
            vouched: Ok(()),
            held: Ok(vec![p]),
        };
        let mut uncovered = Vec::new();
        assert!(held_now(&mechanism, &[], &mut uncovered).is_err());
        assert!(uncovered.is_empty());
    }

    /// A writer outside every recorded group and session can start another after the scan.
    /// By the time the parent is checked it is gone. Only the next scan sees its child.
    #[test]
    fn the_second_look_refuses_a_current_scan_whose_writer_has_since_exited() {
        let first = Cell::new(true);
        let mechanism = Double {
            reach: Ok(Reach::Session),
            held: Box::new(move |_| {
                let pid = if first.replace(false) {
                    900_001
                } else {
                    900_002
                };
                Ok(vec![scanned(pid)])
            }),
        };
        let child = scanned(900_002);
        let table = LookTable {
            presence: &|p| match (p.pid, p.start.as_str()) {
                (900_002, "1.000000") => Presence::Alive,
                _ => Presence::Gone,
            },
            all: &|| {
                Some(vec![ProcInfo {
                    pid: child.pid,
                    start: child.start.clone(),
                    ppid: child.ppid,
                    pgid: child.pgid,
                    zombie: false,
                    uid: 0,
                }])
            },
            session: &|_| Some(Vec::new()),
            tagged: &|_| Ok((Vec::new(), Vec::new())),
            chain: &|| Some(Vec::new()),
        };
        let look = || {
            let held = held_now(&mechanism, &[], &mut Vec::new())?;
            look_on(Path::new("/r"), &[], &held, None, &table)
        };
        let error = look().unwrap_err();
        assert!(error.message.contains("pid 900001"), "{error:?}");
        assert_eq!(look().unwrap().as_slice(), std::slice::from_ref(&child));

        // With only a historical record, a different process under that pid is no writer.
        let mut reused = child.clone();
        reused.start = "0.000001".into();
        let mut uncovered = Vec::new();
        let recorded = [reused];
        let held = held_now(&Mechanism::None, &recorded, &mut uncovered).unwrap();
        let alive = look_on(Path::new("/r"), &recorded, &held, None, &table).unwrap();
        assert!(alive.is_empty());
        assert_eq!(uncovered, [Gap::NoMechanism]);
    }

    /// Round 2, C: a mechanism that can't vouch for what it says (its launch's sandbox
    /// folders gone, say, which never come back) is a gap in what the second look covers,
    /// named, so the operator's word can cover it; one that answers nothing is too. A table
    /// it can't read stays the error, vouched for or not.
    #[test]
    fn the_second_look_names_a_mechanism_it_cant_vouch_for_and_errs_on_a_table_it_cant_read() {
        let (_kid, p) = running();
        let unvouched = Gap::Unvouched("its folders are not as they were made".into());
        let says = |vouched, held| Says { vouched, held };
        let mut uncovered = Vec::new();
        let mechanism = says(Err(unvouched.clone()), Ok(vec![p.clone()]));
        let none: Vec<ProcRecord> = Vec::new();
        assert_eq!(held_now(&mechanism, &[], &mut uncovered).unwrap(), none);
        assert_eq!(uncovered, [unvouched]);
        let mut uncovered = Vec::new();
        let mechanism = says(Ok(()), Err(Gap::NoMechanism));
        assert_eq!(held_now(&mechanism, &[], &mut uncovered).unwrap(), none);
        assert_eq!(uncovered, [Gap::NoMechanism]);
        for vouched in [Ok(()), Err(Gap::TableUnreadable)] {
            let mut uncovered = Vec::new();
            let mechanism = says(vouched.clone(), Err(Gap::TableUnreadable));
            let e = held_now(&mechanism, &[], &mut uncovered).unwrap_err();
            assert_eq!(e.message, unreadable_table().message, "{vouched:?}");
            assert_eq!(uncovered, Vec::<Gap>::new(), "{vouched:?}");
        }
        let mut uncovered = Vec::new();
        let mechanism = says(Ok(()), Ok(vec![p.clone()]));
        assert_eq!(held_now(&mechanism, &[], &mut uncovered).unwrap(), [p]);
        assert_eq!(uncovered, Vec::<Gap>::new());
    }

    /// The whole second look on macOS, where a guarded launch's mechanism is its sandbox:
    /// once that launch's folders are recorded and then changed (here made writable), it
    /// names them among what it could not cover, and looks at the rest.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_second_look_names_a_launchs_sandbox_folders_that_are_not_as_they_were_made() {
        use std::os::unix::fs::PermissionsExt;

        use super::coverage::record_folders;
        use super::coverage::tests::{NONCE, a_launch, proven};

        let brief = format!("\"{}\"", handback_brief());
        let (tmp, paths) = events(&brief, &started(4, &format!("\"{AGENT}\"")));
        loadable(tmp.path());
        let text = std::fs::read_to_string(&paths.events).unwrap();
        let launched = text.replace(r#""launch":"n2""#, &format!(r#""launch":"{NONCE}""#));
        std::fs::write(&paths.events, launched).unwrap();
        let made = a_launch();
        record_folders(&paths, NONCE, proven(&made.folders)).unwrap();
        std::fs::set_permissions(
            made.folders.granted().parent().unwrap(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let run = Run::load(tmp.path()).unwrap();
        let log = Log::read(&paths).unwrap();
        let d = log.dispatch(Some(ID)).unwrap();
        let look = look_again(&run, &d);
        // In a sandbox (this test run inside one), that is told before the folders are
        // looked at: the look can't be made at all (Task 12's carry).
        let me = rustix::process::getpid().as_raw_pid();
        if matches!(crate::sys::sandboxed(me), Ok(true)) {
            let e = look.unwrap_err();
            assert!(
                e.message.starts_with("leadhand runs in a sandbox itself"),
                "{}",
                e.message
            );
            return;
        }
        let look = look.unwrap();
        let root = made.folders.granted().parent().unwrap().to_path_buf();
        assert_eq!(
            look,
            SecondLook {
                alive: Vec::new(),
                uncovered: vec![Gap::Unvouched(format!(
                    "its folders are not as they were made: {} can be written, so what is in \
                     it could be replaced",
                    root.display()
                ))],
            }
        );
    }

    /// The brief's "unless the mechanism accounts for it", in recovery: a call with no result
    /// is a gap under a mechanism that needs the census's records, and none under one that
    /// holds the whole session.
    #[test]
    fn in_recovery_a_call_with_no_result_is_accounted_only_by_a_mechanism_that_holds_the_session() {
        let w = world_of("worker-killed", &handback_brief());
        w.record_whole(&[2]);
        w.record(3, CensusEvent::Start, vec![]);
        assert_eq!(
            w.account(&covers(), GuardMode::On, When::Recovery),
            unaccounted(&[Gap::NoResult {
                tool_use_id: call(3)
            }])
        );
        assert_eq!(
            w.account(&session(vec![]), GuardMode::On, When::Recovery),
            accounted(&[])
        );
    }

    /// C-I1: a Claude dispatch whose `record started` never landed has the start recovery made
    /// up for it (`<id>:unrecorded`, `reconciled`), after the relaunch's `launched`. Its second
    /// look asks what covers the launch it was issued under, in that launch's own mode,
    /// whatever the relaunch's or the run's; and with no worker recorded, every census line of
    /// that launch, any agent's, is one that may be its. So a process that launch's mechanism
    /// holds and one its census records are named alive; one a line of the relaunch's records
    /// is not.
    #[test]
    fn the_second_look_at_a_dispatch_no_worker_was_recorded_for_asks_the_launch_that_issued_it() {
        let (_held_kid, issued_held) = running();
        let (_recorded_kid, recorded) = running();
        let (_others_kid, others) = running();
        for relaunch in ["on", "off"] {
            let synthesized = format!(
                r#"{{"seq":4,"ts":"t","kind":"worker_started","dispatch_id":"{ID}","worker_id":"{ID}:unrecorded","card":1,"deadline":"2099-01-01T00:00:00Z","session":null,"reconciled":true}}
"#
            );
            let (_tmp, paths) = events("null", &synthesized);
            let text = std::fs::read_to_string(&paths.events).unwrap();
            let guard = format!(r#""launch":"n2","guard":"{relaunch}""#);
            let relaunched = text.replace(r#""launch":"n2","guard":"on""#, &guard);
            std::fs::write(&paths.events, relaunched).unwrap();
            let lines = [
                ("n1", AGENT, 2, &recorded),
                ("n2", "a0000000000000002", 9, &others),
            ];
            for (launch, agent, n, p) in lines {
                let end = ended(Outcome::Succeeded);
                census::append(&paths, &line(launch, agent, &call(n), end, vec![p.clone()]))
                    .unwrap();
            }
            let asked = std::cell::RefCell::new(Vec::new());
            let mechanism = |mode: GuardMode, launch: Option<&str>| -> Result<Box<dyn Coverage>> {
                asked.borrow_mut().push((mode, launch.map(str::to_string)));
                let held = if (mode, launch) == (GuardMode::On, Some("n1")) {
                    vec![issued_held.clone()]
                } else {
                    Vec::new()
                };
                Ok(Box::new(session(held)))
            };
            let log = Log::read(&paths).unwrap();
            let d = log.dispatch(Some(ID)).unwrap();
            let look = look_again_with(&paths, &d, &mechanism).unwrap();
            let want_asked = [(GuardMode::On, Some("n1".to_string()))];
            assert_eq!(*asked.borrow(), want_asked, "{relaunch}");
            let mut alive: Vec<i32> = look.alive.iter().map(|p| p.pid).collect();
            alive.sort_unstable();
            let mut want = vec![issued_held.pid, recorded.pid];
            want.sort_unstable();
            assert_eq!(alive, want, "{relaunch}");
            assert_eq!(look.uncovered, Vec::<Gap>::new(), "{relaunch}");
        }
    }
}
