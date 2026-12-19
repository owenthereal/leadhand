//! The `guard` command (spec 1.3): the hook Claude Code runs for the tool calls of a guarded
//! session, with the call as JSON on standard input. A guarded launch registers it
//! (`launch::settings`) as PreToolUse for every tool, as PostToolUse and PostToolUseFailure for
//! Bash, Read, Write and Edit, and as PermissionDenied for every tool, with a 10-second timeout and `onFailure:
//! "block"`.
//!
//! It answers by its exit code. 0 with nothing printed lets the call go on to Claude Code's own
//! permission flow; 0 with a decision allows a call of the CLI it approved, rewritten to carry
//! the call's token (spec 1.6); 2 refuses it, with the rule and the reason on standard error,
//! and logs the refusal in `guard/denials.jsonl` (C11). Every failure is a refusal: standard
//! input it can't take whole, state, settings or a process table it can't read, a file it can't
//! write, and a panic, each under the rule `guard.failed`. A call from no session a guarded
//! launch started (the run's variables missing, a session the launcher didn't record, input
//! that is no hook call) is refused under `session.unknown`. An end event can't stop a call that already ran: a refusal
//! there says only that the hook failed.
//!
//! Before it decides, it checks the session: both of the run's variables (R20), `holder.json`
//! naming a live supervisor among the hook's own ancestors (`launch::lock::recorded_holder`),
//! and `run.json` naming the run the session's `LEADHAND_RUN_ID` names. An end event decides
//! nothing, so it goes on the census next where applicable, before the checks that follow. The CLI's path
//! and the paths a worker's Read may not reach come from `guard/settings.json`, so the session's
//! policy has one statement (spec 1.2); a carried `denyRead` pattern, which can't be applied to
//! a path, is left to the sandbox, which applies it to Bash. The managed policy is read again at
//! every call and checked against what the launch verified it against, as the launch recorded
//! that in `guard/policy-basis.json` (`launch::checks::PolicyBasis`), never against the hook's
//! own environment: one that changed since refuses every call (`policy.changed`).
//!
//! A call the rules pass that runs in `claude` and follows a link on its path (a worker's file
//! tools, the supervisor's Write of a reply file) goes on only while no process a call of the
//! session started may still be running (`waits_for_none`, the link race): one the census
//! records, or the launch's mechanism holds, as the handback asks it. Anything it can't read
//! counts as running. An allowed Bash call may not yet have started a process. Its start
//! blocks file calls until its own end, and a file call's start likewise blocks worker Bash.
//!
//! What it writes, each before it answers, so that no call is let go whose record failed:
//! - a census line (design E2, `quiesce::census`) for each worker call and the supervisor's
//!   reply Write. Only a worker's Bash end and its hand-back list live processes.
//! - the stamp of each CLI call it approves (`stamp`);
//! - the launch probe's call (D8): at its PreToolUse `guard/probe-call.json`, after taking away
//!   any `guard/probe.json`; at the PostToolUse of that same call, and no other,
//!   `guard/probe.json`, with the call's output as received.
//!
//! The live processes are those below the session's `claude` (the supervisor `holder.json`
//! names) that run in a sandbox, but the hook and its ancestors. This snapshot can include
//! processes of earlier calls or another sandbox. If the sandbox cannot be asked about a
//! running process, the hook cannot write the line. Linux has no such query and refuses
//! guarded launches (D14).
//!
//! The engine's state and the census are read and written under the run's state lock, which
//! `next` holds across a keep's Git calls. The hook waits for it no longer than `LOCK_WAIT`, so
//! that it answers within Claude Code's timeout, and refuses the call past that. In a run as
//! designed no worker runs while `next` does.

use std::any::Any;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use rustix::process::getpid;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::input::{self, HookEvent, HookInput, LAUNCH, Who};
use super::rules::{self, Decision, Facts, HANDBACK, TOKEN_FLAG};
use super::stamp::{self, Stamp};
use super::{Refusal, rule};
use crate::display::shown;
use crate::engine::cards::Run;
use crate::engine::handback::describe;
use crate::engine::{issued, protocol};
use crate::error::{Error, Result};
use crate::launch::GuardMode;
use crate::launch::checks::{self, PolicyBasis};
use crate::launch::lock::{self, Holder};
use crate::launch::settings::HOOK_TIMEOUT_S;
use crate::procs::Presence;
use crate::quiesce::census::{self, CensusEvent, Line, ProcRecord};
use crate::quiesce::coverage::{self, Coverage, Reach};
use crate::quiesce::{Gap, When};
use crate::state::{RunPaths, run_paths};
use crate::store::{self, StateLock};
use crate::sys::{self, Life, ProcInfo};
use crate::wire;
use crate::{procs, quiesce, testing};

/// How long the hook waits for the run's state lock: past it the call is refused, with three
/// of Claude Code's ten seconds left to say so.
const LOCK_WAIT: Duration = Duration::from_secs(HOOK_TIMEOUT_S - 3);

/// The most bytes of input the hook reads. A call's input is a few kilobytes; more than this is
/// refused unread.
const MAX_INPUT: u64 = 4 << 20;

/// How much of a refused call's input `denials.jsonl` keeps, in characters.
const INPUT_SHOWN: usize = 200;

/// Why an approved CLI call is allowed, as the decision says.
const APPROVED: &str = "leadhand's run guard approved this call of its CLI";

/// The `guard` command: reads the call on standard input, answers it, and exits 0 or 2. A panic
/// anywhere, in the answer or while it is given, is caught, and ends as a refusal.
pub fn command() -> ExitCode {
    let began = Instant::now();
    // A panic's message goes into the refusal; Rust's own report of it would come first.
    panic::set_hook(Box::new(|_| {}));
    let mut seen = Seen::default();
    let answer = match panic::catch_unwind(AssertUnwindSafe(|| answer(&mut seen, began))) {
        Ok(Ok(answer)) => answer,
        Ok(Err(e)) => Answer::Refuse(failed(&e.message)),
        Err(panic) => Answer::Refuse(failed(&format!(
            "the guard panicked: {}",
            panic_text(&*panic)
        ))),
    };
    finish(answer, &seen, began)
}

/// How the hook answers a call.
#[derive(Debug, PartialEq)]
enum Answer {
    /// Exit 0, nothing printed.
    Pass,
    /// Exit 0, this decision printed.
    Allow(Value),
    /// Exit 2.
    Refuse(Refusal),
}

/// What the hook has learnt of the call and its session, for a refusal: where to log it, and
/// what to say of it.
#[derive(Default)]
struct Seen {
    /// The run's files, once the run's variables name them.
    paths: Option<RunPaths>,
    /// The input, as read.
    raw: Vec<u8>,
    /// The call, once read.
    input: Option<HookInput>,
    /// Who makes it, once known.
    who: Option<Who>,
    /// The launch, once the session is the recorded one.
    launch: Option<String>,
}

/// The session a call is answered in, once checked.
struct Session {
    paths: RunPaths,
    /// The run's ID, as the session's variable and `run.json` both give it.
    run_id: String,
    /// The launch's nonce, `holder.json`'s `launch`.
    launch: String,
    /// When the hook began, which its wait for the state lock counts from.
    began: Instant,
}

/// The answer to the call on standard input. An `Err` is a failure, which the caller makes a
/// refusal.
fn answer(seen: &mut Seen, began: Instant) -> Result<Answer> {
    let (run_dir, run_id) = match anchors() {
        Ok(anchors) => anchors,
        Err(refusal) => return Ok(Answer::Refuse(refusal)),
    };
    let paths = run_paths(&run_dir);
    seen.paths = Some(paths.clone());
    seen.raw = match read_input() {
        Ok(raw) => raw,
        Err(why) => return Ok(Answer::Refuse(unreadable(&why))),
    };
    let input = match input::parse(&seen.raw) {
        Ok(input) => input,
        Err(refusal) => return Ok(Answer::Refuse(refusal)),
    };
    seen.input = Some(input.clone());
    let who = match input::who(&input) {
        Ok(who) => who,
        Err(refusal) => return Ok(Answer::Refuse(refusal)),
    };
    seen.who = Some(who);
    let me = getpid().as_raw_pid();
    let (launch, holder) = match lock::recorded_holder(&paths, me) {
        // A call from no session the launcher recorded is one no guarded launch started.
        Err(e) if e.message == lock::NOT_RECORDED => {
            return Ok(Answer::Refuse(Refusal {
                rule: rule::SESSION_UNKNOWN,
                reason: failed(&e.message).reason,
            }));
        }
        recorded => recorded?,
    };
    seen.launch = Some(launch.clone());
    let run = Run::load(&run_dir)?;
    if run.run_id.as_deref() != Some(run_id.as_str()) {
        return Err(Error::msg(format!(
            "the session's LEADHAND_RUN_ID ({run_id}) is not the ID run.json gives the run ({})",
            run.run_id.as_deref().unwrap_or("none")
        )));
    }
    let s = Session {
        paths,
        run_id,
        launch,
        began,
    };
    let procs = || {
        if takes_procs(&input, who) {
            live_procs(&holder, me)
        } else {
            Ok(Vec::new())
        }
    };
    // An end event decides nothing, so it goes on the census first: the call's end is
    // recorded even when the checks below refuse it.
    if !matches!(input.event, HookEvent::Pre) {
        record_end(&s, &input, procs()?)?;
    }
    let settings = read_settings(&s.paths)?;
    // Against what the launch verified it against, never the hook's own environment, which
    // can differ from the launcher's.
    if let Some(why) = checks::basis_problem(&PolicyBasis::read(&s.paths)?) {
        let refusal = Refusal {
            rule: rule::POLICY_CHANGED,
            reason: why,
        };
        return Ok(Answer::Refuse(refusal));
    }
    match input.event {
        HookEvent::Pre => {
            let procs = procs()?;
            // What the engine has issued is read, and the census line written after it, under
            // the one hold of the state lock.
            let _lock = state_lock(&s.paths, s.began)?;
            let facts = Facts {
                cli: settings.cli,
                workspace: run.ws.clone(),
                deny_read: settings.deny_read,
                issued: issued::read(&run)?,
            };
            pre(&s, &input, who, &facts, procs, &|| {
                running(&s.paths, &s.launch)
            })
        }
        HookEvent::Post | HookEvent::PostFailure { .. } | HookEvent::PermissionDenied => {
            end(&s, &input, &seen.raw, who)
        }
    }
}

/// The run's variables a launch sets in its session (R20): the run's folder and its ID, each
/// there and not empty. Without them the call is from no session a launch started.
fn anchors() -> std::result::Result<(PathBuf, String), Refusal> {
    let no = |name: &str| Refusal {
        rule: rule::SESSION_UNKNOWN,
        reason: format!("the session has no {name}: {LAUNCH}"),
    };
    let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let run_dir = var("LEADHAND_RUN_DIR").ok_or_else(|| no("LEADHAND_RUN_DIR"))?;
    let run_id = var("LEADHAND_RUN_ID")
        .and_then(|id| id.into_string().ok())
        .ok_or_else(|| no("LEADHAND_RUN_ID"))?;
    Ok((PathBuf::from(run_dir), run_id))
}

/// Standard input, whole, of `MAX_INPUT` bytes at most; otherwise why it can't be read.
fn read_input() -> std::result::Result<Vec<u8>, String> {
    let mut raw = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_INPUT + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("standard input can't be read: {e}"))?;
    if raw.len() as u64 > MAX_INPUT {
        return Err(format!("it is longer than {MAX_INPUT} bytes"));
    }
    Ok(raw)
}

/// The refusal of input the hook fails to take (standard input it can't read, or more of it
/// than `MAX_INPUT`), as `input::parse` words input it can't read: the guard's own failure.
fn unreadable(why: &str) -> Refusal {
    Refusal {
        rule: rule::GUARD_FAILED,
        reason: format!("the hook input can't be read: {why}"),
    }
}

/// A failure of the guard's own, as a refusal (`guard.failed`). A message worded as a refusal
/// (the session check's) is given without its `refused: `.
fn failed(message: &str) -> Refusal {
    Refusal {
        rule: rule::GUARD_FAILED,
        reason: message
            .strip_prefix("refused: ")
            .unwrap_or(message)
            .to_string(),
    }
}

/// What a caught panic says.
fn panic_text(payload: &(dyn Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "it said nothing".to_string()
    }
}

/// What the hook takes from the session's settings.
#[derive(Debug, PartialEq)]
struct Settings {
    /// The CLI's absolute path: the one entry of `sandbox.excludedCommands`, `<cli> *`.
    cli: PathBuf,
    /// Each entry of `sandbox.filesystem.denyRead` but a pattern.
    deny_read: Vec<PathBuf>,
}

/// The session's settings file, `guard/settings.json`, as a guarded launch wrote it. Anything
/// else there, or none, is an error.
fn read_settings(paths: &RunPaths) -> Result<Settings> {
    let path = &paths.guard_settings;
    let bytes = fs::read(path).map_err(|e| Error::io(path, e))?;
    let bad = |why: &str| Error::msg(format!("{}: {why}", path.display()));
    let settings: Value =
        serde_json::from_slice(&bytes).map_err(|e| bad(&format!("it isn't JSON ({e})")))?;
    let sandbox = &settings["sandbox"];
    let cli = match sandbox["excludedCommands"].as_array().map(Vec::as_slice) {
        Some([Value::String(entry)]) => entry.strip_suffix(" *").map(PathBuf::from),
        _ => None,
    }
    .filter(|cli| cli.is_absolute())
    .ok_or_else(|| {
        bad("its `sandbox.excludedCommands` isn't one entry, the CLI's absolute path and ` *`")
    })?;
    let entries = sandbox["filesystem"]["denyRead"]
        .as_array()
        .ok_or_else(|| bad("it has no list `sandbox.filesystem.denyRead`"))?;
    let mut deny_read = Vec::new();
    for entry in entries {
        let entry = entry
            .as_str()
            .map(PathBuf::from)
            .ok_or_else(|| bad("an entry of `sandbox.filesystem.denyRead` isn't text"))?;
        // A pattern is the sandbox's to apply, to Bash; a file tool's path can't be matched
        // against it (ruling 8). Anything else stays, and a Read is refused where it can't be
        // placed.
        if !rules::is_pattern(&entry) {
            deny_read.push(entry);
        }
    }
    Ok(Settings { cli, deny_read })
}

/// Whether the census line of `input` lists the worker's live processes (E2): at the end of a
/// Bash call, and at the worker's hand-back.
fn takes_procs(input: &HookInput, who: Who) -> bool {
    let at_an_end = match input.event {
        HookEvent::Post | HookEvent::PostFailure { .. } => input.tool == "Bash",
        HookEvent::Pre => input.tool == HANDBACK,
        HookEvent::PermissionDenied => false,
    };
    matches!(who, Who::Worker(_)) && at_an_end
}

/// The worker's live processes now: `session_procs` below the supervisor `holder.json` names.
fn live_procs(holder: &Holder, me: i32) -> Result<Vec<ProcRecord>> {
    let claude = lock::supervisor_pid(holder)
        .ok_or_else(|| Error::msg("holder.json names no supervisor"))?;
    let mut mine = procs::ancestors(me)
        .ok_or_else(|| Error::msg("the process table can't give the hook's ancestors"))?;
    mine.push(me);
    let table = Table {
        descendants: &procs::descendants,
        sandboxed: &sys::sandboxed,
        life: &sys::proc_life,
    };
    session_procs(claude, &mine, &table)
}

/// What the hook asks of the process table.
struct Table<'a> {
    descendants: &'a dyn Fn(i32) -> Option<Vec<ProcInfo>>,
    sandboxed: &'a dyn Fn(i32) -> io::Result<bool>,
    life: &'a dyn Fn(i32) -> Life,
}

/// The live sandboxed processes below `supervisor`, the session's `claude`, but those in `me`
/// (the hook and its ancestors), each as the table shows it after the sandbox was asked. One
/// gone, exiting, or another process by then (its start changed) is not the session's. An
/// `Err` when the table can't be read, or the sandbox can't be asked about a process that
/// still runs.
fn session_procs(supervisor: i32, me: &[i32], table: &Table) -> Result<Vec<ProcRecord>> {
    let below = (table.descendants)(supervisor)
        .ok_or_else(|| Error::msg("the process table can't be read"))?;
    let mut found = Vec::new();
    for p in below.into_iter().filter(|p| !me.contains(&p.pid)) {
        let asked = (table.sandboxed)(p.pid);
        if matches!(asked, Ok(false)) {
            continue;
        }
        let now = match (table.life)(p.pid) {
            Life::Running(now) if now.start == p.start => now,
            Life::Running(_) | Life::Ending(_) | Life::Missing => continue,
            Life::Unreadable => {
                return Err(Error::msg(format!(
                    "the process table can't say whether process {} is there",
                    p.pid
                )));
            }
        };
        match asked {
            Ok(_) => found.push(quiesce::record_of(now)),
            Err(e) => {
                return Err(Error::msg(format!(
                    "the sandbox can't be asked about process {} (started {}), which runs: {e}",
                    p.pid, p.start
                )));
            }
        }
    }
    Ok(found)
}

/// The run's state lock, waited for no later than `LOCK_WAIT` after the hook `began`.
fn state_lock(paths: &RunPaths, began: Instant) -> Result<StateLock> {
    store::state_lock_until(&paths.root, began + LOCK_WAIT)?.ok_or_else(|| {
        Error::msg(format!(
            "the run's state lock {} is held by another process past the guard's wait of {} s",
            paths.state_lock.display(),
            LOCK_WAIT.as_secs()
        ))
    })
}

/// Appends `line` to the census, under the state lock as `state_lock` waits for it.
fn append_census(paths: &RunPaths, began: Instant, line: &Line) -> Result<()> {
    let _lock = state_lock(paths, began)?;
    census::append(paths, line)
}

/// Keep a missing or unreadable terminal event from releasing an admission.
/// Failure and denial inputs have already been checked by the hook parser.
fn record_end(s: &Session, input: &HookInput, procs: Vec<ProcRecord>) -> Result<()> {
    if let Some(line) = census::line_of(input, &s.launch, protocol::now(), procs) {
        if input.event == HookEvent::Post
            && !input.response.as_ref().is_some_and(|response| {
                response.is_object()
                    && response.get("interrupted").is_none_or(Value::is_boolean)
                    && response
                        .get("backgroundTaskId")
                        .is_none_or(|id| id.as_str().is_some_and(|text| !text.is_empty()))
            })
        {
            return Err(Error::msg("the tool's return has no usable tool_response"));
        }
        append_census(&s.paths, s.began, &line)?;
    }
    Ok(())
}

/// The PreToolUse of `input`, made by `who`: decided on `facts`, and on record before it goes
/// on. `procs` are the worker's live processes, for its hand-back's line. A call that must
/// wait for no process of the session's to run (`waits_for_none`) asks `running` once the
/// rules pass it.
fn pre(
    s: &Session,
    input: &HookInput,
    who: Who,
    facts: &Facts,
    procs: Vec<ProcRecord>,
    running: &dyn Fn() -> Running,
) -> Result<Answer> {
    if testing::guard_panics() {
        panic!("LEADHAND_TEST_GUARD_PANIC is set");
    }
    let approved = match rules::decide(input, &who, facts) {
        Decision::Deny(refusal) => return Ok(Answer::Refuse(refusal)),
        Decision::Pass => None,
        Decision::Approve { argv } => Some(argv),
    };
    let file = waits_for_none(input, who);
    if (file || matches!(who, Who::Worker(_)) && input.tool == "Bash")
        && let Some(refusal) = overlap(s, input, who)?
    {
        return Ok(Answer::Refuse(refusal));
    }
    if file {
        if let Running::Maybe { what, pid } = running() {
            return Ok(Answer::Refuse(while_running(who, &what, pid)));
        }
        // A writer could have put a link on the path and exited during the query.
        // Check the path again under the same state lock, now that none runs.
        if let Decision::Deny(refusal) = rules::decide(input, &who, facts) {
            return Ok(Answer::Refuse(refusal));
        }
    }
    // Keep the same lock from the check through the durable start. A reply
    // Write has no worker but holds off worker Bash just like a worker Write.
    if matches!(who, Who::Worker(_)) || file {
        let line = census::line_of(input, &s.launch, protocol::now(), procs)
            .ok_or_else(|| Error::msg("the census can't identify the call"))?;
        append_census(&s.paths, s.began, &line)?;
    }
    match approved {
        Some(argv) => approve(s, input, argv),
        None => {
            if who == Who::Supervisor
                && let Some(command) = probe_command(input, facts)
            {
                record_probe_call(s, input, command)?;
            }
            Ok(Answer::Pass)
        }
    }
}

/// The state lock orders admissions and terminal events, including calls by other
/// workers. Only this launch can still start a shell or perform a native operation.
/// Processes left by earlier launches remain subject to the separate live check.
fn overlap(s: &Session, input: &HookInput, who: Who) -> Result<Option<Refusal>> {
    let census = census::read(&s.paths)?;
    if let Some(loss) = census.losses.first() {
        return Err(Error::msg(describe(
            &Gap::CensusLine(loss.line),
            GuardMode::On,
        )));
    }
    let id = call_id(input)?;
    let agent = input.agent_id.as_deref().unwrap_or_default();
    // Retain closed IDs too. A repeated start could otherwise borrow an
    // earlier return if a hook were delivered twice.
    let mut starts = HashMap::new();
    for line in &census.lines {
        if !lock::is_launch_nonce(&line.launch) {
            return Err(Error::msg("the census cannot identify a call's launch"));
        }
        if line.launch != s.launch {
            continue;
        }
        let key = (line.agent_id.as_str(), line.tool_use_id.as_str());
        if key == (agent, id) {
            return Err(Error::msg("the census already names this call"));
        }
        if line.event == CensusEvent::Start {
            if line.tool_use_id.is_empty()
                || line.tool.is_empty()
                || line.caller.as_ref().is_none_or(|c| {
                    c.session_id.is_empty()
                        || c.agent_type.is_empty()
                        || line.agent_id.is_empty() != (c.agent_type == input::SUPERVISOR)
                })
            {
                return Err(Error::msg("the census cannot identify an admitted call"));
            }
            if starts.insert(key, Some(line)).is_some() {
                return Err(Error::msg("the census has conflicting starts for one call"));
            }
        } else if let Some(start) = starts.get_mut(&key)
            && start.is_some_and(|call| line.closes(call))
        {
            *start = None;
        }
    }
    let mut open = starts.into_values().flatten();
    if input.tool == "Bash" {
        if open.any(|l| FILE_TOOLS.contains(&l.tool.as_str())) {
            return Ok(Some(Refusal {
                rule: rule::WORKER_BASH_OVERLAP,
                reason: "a native file call of this session has no recorded end. Wait for it \
                         to finish before using Bash, which could put a link on its path"
                    .into(),
            }));
        }
    } else if open.any(|l| l.tool == "Bash") {
        return Ok(Some(while_running(
            who,
            "a worker's Bash call has no recorded end, so its \
            process may still start or be running",
            None,
        )));
    }
    Ok(None)
}

/// What may still be running of the processes the session's calls started.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Running {
    /// None is.
    No,
    /// One may be: what is known of it, and a pid to stop only if it is the session's.
    Maybe { what: String, pid: Option<i32> },
}

/// The tools Claude Code runs in `claude` itself, outside the sandbox, that read or write a
/// file a worker names. NotebookEdit is in no worker's agent file, so `worker.tool` refuses
/// it first; it is here for the day one lists it.
const FILE_TOOLS: [&str; 4] = ["Read", "Write", "Edit", "NotebookEdit"];

/// Whether `who`'s call `input` must wait for no process of the session's to be running (the
/// link race): a worker's file tools, and the supervisor's Write,
/// which the rules pass only to an open dispatch's reply file.
///
/// Each runs in `claude`, outside the sandbox, and follows a link on its path: the guard's
/// check and Claude Code's own come before the call, never at it. A process a call of the
/// session started may write what the sandbox grants it, which is the workspace from its top
/// down: between the check and the call it could make a folder on the path a link, and the
/// call would read or write where the link leads. The reply file is in the workspace (in its
/// scratch folder), so every folder on its path below the workspace is one such a process may
/// replace; the supervisor's Write can be raced as a worker's can. A Bash call runs where the
/// sandbox applies, at the write itself.
fn waits_for_none(input: &HookInput, who: Who) -> bool {
    match who {
        Who::Worker(_) => FILE_TOOLS.contains(&input.tool.as_str()),
        Who::Supervisor => input.tool == "Write",
    }
}

/// The refusal of `who`'s call while a process of the session's may still be running, which
/// `what` says, naming its pid where `pid` has it: why, and the ways on. A worker stops the
/// process or does the work with Bash. The supervisor records the result without its reply
/// file: the handback stops the worker's processes first, and takes its status from its
/// report (`record`'s reply file note).
fn while_running(who: Who, what: &str, pid: Option<i32>) -> Refusal {
    match who {
        Who::Worker(_) => {
            let stop = match pid {
                Some(pid) => format!("Stop it (`kill {pid}`) and call again"),
                None => "Stop what your calls left running and call again".to_string(),
            };
            Refusal {
                rule: rule::WORKER_FILE_ALIVE,
                reason: format!(
                    "{what}. While one may be, a worker's Read, Write, Edit and NotebookEdit are \
                     refused: it could put a link on the file's path after this check. {stop}, \
                     or do this with Bash, where the sandbox applies"
                ),
            }
        }
        Who::Supervisor => Refusal {
            rule: rule::SUPERVISOR_WRITE,
            reason: format!(
                "{what}. While one may be, the supervisor's Write is refused: it could put a \
                 link on the reply file's path after this check. Leave the reply file unwritten \
                 and record the result now, with its --reply-file as ever: the handback stops \
                 what is the worker's, and takes its status from its report"
            ),
        },
    }
}

/// The start of what is said when whether a process runs can't be told.
const CANT_TELL: &str =
    "whether a process a call of this session started is still running can't be told";

/// What may still be running of the processes the session's calls started, under the launch
/// `launch`: what the census records, and what the launch's mechanism holds, asked as the
/// handback asks it (`coverage::of_launch`, the sandbox's profile query on macOS). A census
/// or a record of the launch's folders that can't be read can't tell.
fn running(paths: &RunPaths, launch: &str) -> Running {
    let unsure = |why: String| Running::Maybe {
        what: format!("{CANT_TELL}: {why}"),
        pid: None,
    };
    let census = match census::read(paths) {
        Ok(census) => census,
        Err(e) => return unsure(format!("the census can't be read: {}", e.message)),
    };
    let mechanism = coverage::for_mode(GuardMode::On);
    let mechanism = match coverage::of_launch(mechanism, paths, Some(launch)) {
        Ok(mechanism) => mechanism,
        Err(e) => return unsure(e.message),
    };
    running_for_dispatch(paths, launch, &census, mechanism.as_ref(), &|p| {
        procs::presence(Some(p.pid), Some(&p.start))
    })
}

fn running_for_dispatch(
    paths: &RunPaths,
    launch: &str,
    census: &census::Census,
    mechanism: &dyn Coverage,
    presence: &dyn Fn(&ProcRecord) -> Presence,
) -> Running {
    match quiesce::open_floor(paths, launch) {
        Err(e) => Running::Maybe {
            what: format!("{CANT_TELL}: {}", e.message),
            pid: None,
        },
        Ok(Some(floor)) => running_since(census, mechanism, presence, Some(&floor)),
        Ok(None) => {
            // A session-wide profile proves no dispatch ownership without the floor.
            // Call-specific coverage can still identify the worker's recorded process.
            let mut answer = running_on(census, mechanism, presence);
            if let Running::Maybe { pid, .. } = &mut answer
                && mechanism.reach(When::Handback) != Ok(Reach::Recorded)
            {
                *pid = None;
            }
            answer
        }
    }
}

/// `running`, of the census as read, under `mechanism`, with `presence` the process table's
/// answer about one record:
///
/// - each process the census records, of any agent and any launch, alive by its identity
///   (pid and start time);
/// - what the mechanism holds now, in the session's tree or out of it: the sandbox's profile
///   reaches every process a sandboxed call of the launch started, wherever it moved.
///
/// Anything it can't read counts as running: a record the table can't say of, the mechanism's
/// gap (none for the launch, a table or sandbox that can't be read, a process it can't
/// classify), and any lost census line, even under session coverage.
fn running_on(
    census: &census::Census,
    mechanism: &dyn Coverage,
    presence: &dyn Fn(&ProcRecord) -> Presence,
) -> Running {
    running_since(census, mechanism, presence, None)
}

/// Session ownership, additionally checking the dispatch's start when known. A live
/// process outside the dispatch still prevents a file call, but isn't the worker's to stop.
fn running_since(
    census: &census::Census,
    mechanism: &dyn Coverage,
    presence: &dyn Fn(&ProcRecord) -> Presence,
    floor: Option<&str>,
) -> Running {
    let unsure = |gap: &Gap| Running::Maybe {
        what: format!("{CANT_TELL}: {}", describe(gap, GuardMode::On)),
        pid: None,
    };
    let still = |p: &ProcRecord| Running::Maybe {
        what: format!(
            "pid {} (started {}), which a call of this session started, is still running",
            p.pid, p.start
        ),
        pid: Some(p.pid),
    };
    let mut recorded: Vec<ProcRecord> = Vec::new();
    for p in census.lines.iter().flat_map(|l| &l.procs) {
        if quiesce::malformed(p) {
            return unsure(&Gap::Unclassified(p.clone()));
        }
        if !recorded.iter().any(|r| quiesce::same(r, p)) {
            recorded.push(p.clone());
        }
    }
    let mut live = Vec::new();
    for p in &recorded {
        match presence(p) {
            Presence::Alive => live.push(p),
            Presence::Gone => {}
            Presence::Unknown => {
                return Running::Maybe {
                    what: format!(
                        "whether pid {} (started {}), which a call of this session started, is \
                         still running can't be told: the process table can't say",
                        p.pid, p.start
                    ),
                    pid: None,
                };
            }
        }
    }
    if let Err(gap) = mechanism.reach(When::Handback) {
        return unsure(&gap);
    }
    if let Some(loss) = census.losses.first() {
        return unsure(&Gap::CensusLine(loss.line));
    }
    let held = match mechanism.held(&recorded) {
        Ok(held) => held,
        Err(gap) => return unsure(&gap),
    };
    // The hook took a broad snapshot. A live census entry must still block even if
    // the profile didn't confirm its exact identity, but it authorizes no stop.
    for p in live {
        if !held.iter().any(|h| quiesce::same(h, p)) {
            return unsure(&Gap::Unclassified(p.clone()));
        }
    }
    for p in &held {
        if quiesce::malformed(p)
            || floor.is_some_and(|f| procs::started_before(&p.start, f) != Some(false))
        {
            return unsure(&Gap::Unclassified(p.clone()));
        }
    }
    held.first().map_or(Running::No, still)
}

/// The call's ID, which every PreToolUse has.
fn call_id(input: &HookInput) -> Result<&str> {
    input
        .tool_use_id
        .as_deref()
        .ok_or_else(|| Error::msg("the call has no tool_use_id"))
}

/// The approved CLI call `input`, whose words are `argv`, allowed rewritten to carry a new
/// token once its stamp is written (spec 1.6): the command, a space, `--guard-token`, a space,
/// the token. Nothing else of the input changes.
fn approve(s: &Session, input: &HookInput, argv: Vec<String>) -> Result<Answer> {
    let command = input
        .input
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::msg("the approved call has no command"))?;
    let approved = Stamp {
        tool_use_id: call_id(input)?.to_string(),
        run_id: s.run_id.clone(),
        launch: s.launch.clone(),
        session_id: input.session_id.clone(),
        argv,
        at: protocol::now(),
    };
    let token = stamp::write(&s.paths, &approved)?;
    let mut updated = input.input.clone();
    let rewritten = format!("{command} {TOKEN_FLAG} {token}");
    updated.insert("command".to_string(), Value::String(rewritten));
    Ok(Answer::Allow(json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "permissionDecisionReason": APPROVED,
            "updatedInput": updated,
        }
    })))
}

/// The launch probe's call, as its PreToolUse passed it (D8): what its PostToolUse must match.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProbeCall {
    launch: String,
    session_id: String,
    tool_use_id: String,
    command: String,
}

/// The probe's command, when `input` is a Bash call of it while it is due (`issued.probe`).
fn probe_command<'a>(input: &'a HookInput, facts: &Facts) -> Option<&'a str> {
    let command = input.input.get("command").and_then(Value::as_str)?;
    (input.tool == "Bash" && facts.issued.probe.as_deref() == Some(command)).then_some(command)
}

/// Records the probe's call in `guard/probe-call.json`, after taking away any
/// `guard/probe.json`: what stands there now can only be this call's output.
fn record_probe_call(s: &Session, input: &HookInput, command: &str) -> Result<()> {
    let probe = &s.paths.guard_probe;
    match fs::remove_file(probe) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(Error::io(probe, e)),
    }
    let call = ProbeCall {
        launch: s.launch.clone(),
        session_id: input.session_id.clone(),
        tool_use_id: call_id(input)?.to_string(),
        command: command.to_string(),
    };
    write_private(&s.paths.guard_probe_call, &call)
}

/// Writes `value` to `path` as a JSON file, atomically, readable by the owner alone.
fn write_private(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut data = wire::to_pretty(value)?.into_bytes();
    data.push(b'\n');
    store::write_file_atomic_mode(path, &data, 0o600)
}

/// An end event of `input`'s call, made by `who`, past the checks: at the supervisor's Bash
/// PostToolUse, the probe's output is bound to its call. A worker's went on the census before
/// them. The call has run, or never will: nothing is decided.
fn end(s: &Session, input: &HookInput, raw: &[u8], who: Who) -> Result<Answer> {
    if matches!(who, Who::Supervisor)
        && matches!(input.event, HookEvent::Post)
        && input.tool == "Bash"
    {
        bind_probe_output(s, input, raw)?;
    }
    Ok(Answer::Pass)
}

/// When `input`, a Bash PostToolUse of the supervisor's whose input as read is `raw`, is the
/// probe's call (its launch, session, call ID and command those `guard/probe-call.json`
/// records), writes its output in `guard/probe.json`: the call's fields, `tool_response` as
/// received, and each field of the input that names the sandbox (D9). Nothing for any other
/// call.
fn bind_probe_output(s: &Session, input: &HookInput, raw: &[u8]) -> Result<()> {
    let path = &s.paths.guard_probe_call;
    let call: ProbeCall = match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| Error::msg(format!("{} can't be read: {e}", path.display())))?,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io(path, e)),
    };
    let command = input.input.get("command").and_then(Value::as_str);
    let this_call = call.launch == s.launch
        && call.session_id == input.session_id
        && input.tool_use_id.as_deref() == Some(call.tool_use_id.as_str())
        && command == Some(call.command.as_str());
    if !this_call {
        return Ok(());
    }
    let top: Map<String, Value> = serde_json::from_slice(raw)
        .map_err(|e| Error::msg(format!("the hook input can't be read again: {e}")))?;
    let mut output = Map::new();
    output.insert("launch".to_string(), Value::String(call.launch));
    output.insert("session_id".to_string(), Value::String(call.session_id));
    output.insert("tool_use_id".to_string(), Value::String(call.tool_use_id));
    output.insert("command".to_string(), Value::String(call.command));
    if let Some(response) = &input.response {
        output.insert("tool_response".to_string(), response.clone());
    }
    for (key, value) in top {
        if key.to_ascii_lowercase().contains("sandbox") {
            output.insert(key, value);
        }
    }
    write_private(&s.paths.guard_probe, &output)
}

/// Gives `answer`: its decision printed, exit 0; or its refusal kept and said on standard
/// error, exit 2. A decision that can't be printed is a refusal, and so is a panic while the
/// answer is given (`guard.failed`): it ends in no other exit status.
fn finish(answer: Answer, seen: &Seen, began: Instant) -> ExitCode {
    let (refusal, line) = match panic::catch_unwind(AssertUnwindSafe(|| give(answer))) {
        Ok(None) => return ExitCode::SUCCESS,
        Ok(Some(refused)) => refused,
        Err(panic) => {
            let refusal = failed(&format!("the guard panicked: {}", panic_text(&*panic)));
            // Should saying it panic too, it is said without its reason.
            let line = panic::catch_unwind(AssertUnwindSafe(|| said(&refusal)))
                .unwrap_or_else(|_| format!("refused ({}): the guard panicked\n", refusal.rule));
            (refusal, line)
        }
    };
    // The refusal's records are kept where they can be; it stands either way.
    let _ = panic::catch_unwind(AssertUnwindSafe(|| record_refusal(&refusal, seen, began)));
    let _ = io::stderr().write_all(line.as_bytes());
    ExitCode::from(2)
}

/// `answer` given as far as it can be before a refusal is kept: `None` once a call that goes on
/// has its decision, where it has one, printed; else the refusal, with the line that says it.
fn give(answer: Answer) -> Option<(Refusal, String)> {
    if testing::guard_panics_in_finish() {
        panic!("LEADHAND_TEST_GUARD_PANIC is finish");
    }
    let mut refusal = match answer {
        Answer::Pass => return None,
        Answer::Allow(decision) => match print(&decision) {
            Ok(()) => return None,
            Err(e) => failed(&e.message),
        },
        Answer::Refuse(refusal) => refusal,
    };
    // Keep the assignment out of both the hook's answer and the recorded reason.
    if refusal.rule == rule::WORKER_BASH_PUBLISH && refusal.reason.starts_with(rules::ENV_ALIAS) {
        refusal.reason.truncate(rules::ENV_ALIAS.len());
    }
    let line = said(&refusal);
    Some((refusal, line))
}

/// The line on standard error that says `refusal`.
fn said(refusal: &Refusal) -> String {
    format!("refused ({}): {}\n", refusal.rule, shown(&refusal.reason))
}

/// Prints `decision` on standard output, as one line.
fn print(decision: &Value) -> Result<()> {
    let mut text = wire::to_line(decision)?;
    text.push('\n');
    let mut out = io::stdout().lock();
    out.write_all(text.as_bytes())
        .and_then(|()| out.flush())
        .map_err(|e| Error::msg(format!("the decision can't be printed: {e}")))
}

/// One line of `guard/denials.jsonl` (C11).
#[derive(Serialize)]
struct Denial<'a> {
    at: f64,
    /// `supervisor` or `worker`; `unknown` when the guard couldn't tell.
    who: &'a str,
    agent_type: Option<&'a str>,
    agent_id: Option<&'a str>,
    tool: Option<&'a str>,
    rule: &'a str,
    reason: &'a str,
    /// The first `INPUT_SHOWN` characters of the call's `tool_input` (of the input as read,
    /// where it couldn't be read as a call), made visible.
    input: String,
}

/// Logs `refusal` in `guard/denials.jsonl`, and puts a worker's refused call on the census as
/// one that never ran. Each where it can: neither without the run's folder, and the census line
/// not without the call, its worker and the launch.
fn record_refusal(refusal: &Refusal, seen: &Seen, began: Instant) {
    let Some(paths) = &seen.paths else {
        return;
    };
    let at = protocol::now();
    if let (Some(input), Some(Who::Worker(_)), Some(launch)) = (&seen.input, seen.who, &seen.launch)
        && matches!(input.event, HookEvent::Pre)
        && let Some(mut line) = census::line_of(input, launch, at, Vec::new())
    {
        line.event = CensusEvent::Refused;
        let _ = append_census(paths, began, &line);
    }
    let text = match &seen.input {
        Some(input) => serde_json::to_string(&input.input).unwrap_or_default(),
        None => String::from_utf8_lossy(&seen.raw).into_owned(),
    };
    let start: String = text.chars().take(INPUT_SHOWN).collect();
    let denial = Denial {
        at,
        who: match seen.who {
            Some(Who::Supervisor) => "supervisor",
            Some(Who::Worker(_)) => "worker",
            None => "unknown",
        },
        agent_type: seen.input.as_ref().and_then(|i| i.agent_type.as_deref()),
        agent_id: seen.input.as_ref().and_then(|i| i.agent_id.as_deref()),
        tool: seen.input.as_ref().map(|i| i.tool.as_str()),
        rule: refusal.rule,
        reason: &refusal.reason,
        input: shown(&start).into_owned(),
    };
    let _ = append_denial(paths, &denial);
}

/// Appends `denial` to `guard/denials.jsonl` as one write, readable by the owner alone.
fn append_denial(paths: &RunPaths, denial: &Denial) -> Result<()> {
    let mut line = wire::to_line(denial)?;
    line.push('\n');
    let path = &paths.guard_denials;
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| Error::io(path, e))?;
    file.write_all(line.as_bytes())
        .map_err(|e| Error::io(path, e))?;
    store::fsync(&file, path)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use serde_json::json;

    use super::*;
    use crate::guard::input::{Agent, parse};
    use crate::guard::{Issued, rule};
    use crate::quiesce::coverage::Reach;

    const LAUNCH: &str = "0123456789abcdef0123456789abcdef";
    const SESSION: &str = "11111111-1111-4111-8111-111111111111";
    const CLI: &str = "/opt/leadhand/bin/leadhand";
    const PROBE: &str = "/r/probe/leadhand-probe /r/probe/targets.json";
    const PROBE_ID: &str = "toolu_01PPPPPPPPPPPPPPPPPPPPPP";

    /// A run folder with `guard/` and its stamp folder, as a guarded launch leaves it.
    fn session() -> (tempfile::TempDir, Session) {
        let tmp = tempfile::Builder::new()
            .prefix("lh guard ")
            .tempdir()
            .unwrap();
        let paths = crate::state::run_paths(tmp.path());
        fs::create_dir_all(&paths.guard_stamps).unwrap();
        let s = Session {
            paths,
            run_id: "abc123abc123".into(),
            launch: LAUNCH.into(),
            began: Instant::now(),
        };
        (tmp, s)
    }

    /// The facts of a run whose launch probe is `probe`, while it is due.
    fn facts(probe: Option<&str>) -> Facts {
        Facts {
            cli: CLI.into(),
            workspace: "/ws".into(),
            deny_read: Vec::new(),
            issued: Issued {
                probe: probe.map(str::to_string),
                ..Issued::default()
            },
        }
    }

    /// The input of a Bash call `id` with `command`, at `event`: the supervisor's, with the
    /// keys of `extra` added.
    fn bash(event: &str, id: &str, command: &str, extra: Value) -> Vec<u8> {
        let mut v = json!({
            "session_id": SESSION,
            "transcript_path": "/h/.claude/projects/ws/11111111-1111-4111-8111-111111111111.jsonl",
            "cwd": "/ws",
            "permission_mode": "auto",
            "agent_type": "leadhand:supervisor",
            "hook_event_name": event,
            "tool_name": "Bash",
            "tool_input": {"command": command, "description": "Run it"},
            "tool_use_id": id,
        });
        for (key, value) in extra.as_object().unwrap() {
            v[key] = value.clone();
        }
        serde_json::to_vec(&v).unwrap()
    }

    fn read(path: &Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// What `pre` is told runs when nothing of the session's does.
    fn none() -> Running {
        Running::No
    }

    #[test]
    fn git_assignment_refusal_keeps_configuration_out_of_the_reason() {
        let (_tmp, s) = session();
        let command =
            "GIT_CONFIG_PARAMETERS=\"'http.extraHeader=helper-marker' 'alias.p=push'\" git p";
        let raw = bash(
            "PreToolUse",
            PROBE_ID,
            command,
            json!({"agent_type": "leadhand:implementer", "agent_id": "a0000000000000001"}),
        );
        let input = parse(&raw).unwrap();
        let who = Who::Worker(Agent::Implementer);
        let answer = pre(&s, &input, who, &facts(None), Vec::new(), &none).unwrap();
        let (refusal, line) = give(answer).unwrap();
        assert_eq!(refusal.rule, rule::WORKER_BASH_PUBLISH);
        let seen = Seen {
            paths: Some(s.paths.clone()),
            input: Some(input),
            who: Some(who),
            ..Seen::default()
        };
        record_refusal(&refusal, &seen, s.began);
        let logged = read(&s.paths.guard_denials);
        for reason in [&line[..], logged["reason"].as_str().unwrap()] {
            assert!(reason.contains("alias through its environment"));
            assert!(!reason.contains("helper-marker"), "{reason}");
        }
    }

    /// The probe call's PreToolUse, passed.
    fn probe_called(s: &Session) {
        let call = parse(&bash("PreToolUse", PROBE_ID, PROBE, json!({}))).unwrap();
        let answer = pre(
            s,
            &call,
            Who::Supervisor,
            &facts(Some(PROBE)),
            Vec::new(),
            &none,
        );
        assert_eq!(answer.unwrap(), Answer::Pass);
    }

    #[test]
    fn the_probe_calls_pretooluse_records_the_call_and_takes_away_a_probe_json_found_there() {
        let (_tmp, s) = session();
        fs::write(&s.paths.guard_probe, "{\"planted\": true}\n").unwrap();
        probe_called(&s);
        assert!(!s.paths.guard_probe.exists());
        assert_eq!(
            read(&s.paths.guard_probe_call),
            json!({
                "launch": LAUNCH,
                "session_id": SESSION,
                "tool_use_id": PROBE_ID,
                "command": PROBE,
            })
        );
        assert_eq!(mode(&s.paths.guard_probe_call), 0o600);
    }

    #[test]
    fn the_probe_calls_posttooluse_writes_its_output_bound_to_the_call() {
        let (_tmp, s) = session();
        probe_called(&s);
        let response = json!({
            "stdout": "{\"target\":\"/r/guard\",\"op\":\"create\",\"result\":\"refused\"}\n",
            "stderr": "",
            "interrupted": false,
            "isImage": false,
        });
        let extra = json!({"tool_response": response, "sandboxed": true, "duration_ms": 12});
        let raw = bash("PostToolUse", PROBE_ID, PROBE, extra);
        let post = parse(&raw).unwrap();
        let answer = end(&s, &post, &raw, Who::Supervisor);
        assert_eq!(answer.unwrap(), Answer::Pass);
        assert_eq!(
            read(&s.paths.guard_probe),
            json!({
                "launch": LAUNCH,
                "session_id": SESSION,
                "tool_use_id": PROBE_ID,
                "command": PROBE,
                "tool_response": response,
                "sandboxed": true,
            })
        );
        assert_eq!(mode(&s.paths.guard_probe), 0o600);
    }

    #[test]
    fn a_posttooluse_of_another_call_or_command_or_session_writes_no_probe_json() {
        let (_tmp, s) = session();
        probe_called(&s);
        let response = json!({"tool_response": {"stdout": "", "stderr": "", "interrupted": false}});
        let next = format!("{CLI} next /r");
        let other_session = "22222222-2222-4222-8222-222222222222";
        let cases = [
            bash(
                "PostToolUse",
                "toolu_01OOOOOOOOOOOOOOOOOOOOOO",
                PROBE,
                response.clone(),
            ),
            bash("PostToolUse", PROBE_ID, &next, response.clone()),
            bash(
                "PostToolUse",
                PROBE_ID,
                &format!("{PROBE} "),
                response.clone(),
            ),
            bash("PostToolUse", PROBE_ID, PROBE, {
                let mut r = response.clone();
                r["session_id"] = json!(other_session);
                r
            }),
        ];
        for raw in cases {
            let post = parse(&raw).unwrap();
            assert_eq!(end(&s, &post, &raw, Who::Supervisor).unwrap(), Answer::Pass);
            assert!(!s.paths.guard_probe.exists());
        }
        // Without the probe call's record, the probe's own PostToolUse writes none either.
        fs::remove_file(&s.paths.guard_probe_call).unwrap();
        let raw = bash("PostToolUse", PROBE_ID, PROBE, response);
        let post = parse(&raw).unwrap();
        end(&s, &post, &raw, Who::Supervisor).unwrap();
        assert!(!s.paths.guard_probe.exists());
    }

    #[test]
    fn only_the_supervisors_call_of_the_due_probe_is_recorded_as_the_probe_call() {
        let (_tmp, s) = session();
        let call =
            |command: &str| parse(&bash("PreToolUse", PROBE_ID, command, json!({}))).unwrap();
        // Another call the rules pass.
        let printenv = call("printenv LEADHAND_RUN_ID");
        let answer = pre(
            &s,
            &printenv,
            Who::Supervisor,
            &facts(Some(PROBE)),
            Vec::new(),
            &none,
        );
        assert_eq!(answer.unwrap(), Answer::Pass);
        assert!(!s.paths.guard_probe_call.exists());
        // The probe's command while no probe is due: refused as any other command.
        let answer = pre(
            &s,
            &call(PROBE),
            Who::Supervisor,
            &facts(None),
            Vec::new(),
            &none,
        );
        let Answer::Refuse(refusal) = answer.unwrap() else {
            panic!("not refused");
        };
        assert_eq!(refusal.rule, rule::SUPERVISOR_BASH);
        assert!(!s.paths.guard_probe_call.exists());
        // A worker's call of the same command.
        let mut worker: Value =
            serde_json::from_slice(&bash("PreToolUse", PROBE_ID, PROBE, json!({}))).unwrap();
        worker["agent_id"] = json!("a0000000000000001");
        worker["agent_type"] = json!("leadhand:implementer");
        let worker = parse(&serde_json::to_vec(&worker).unwrap()).unwrap();
        let who = Who::Worker(Agent::Implementer);
        pre(&s, &worker, who, &facts(Some(PROBE)), Vec::new(), &none).unwrap();
        assert!(!s.paths.guard_probe_call.exists());
    }

    fn settings_file(s: &Session, v: &Value) {
        fs::write(
            &s.paths.guard_settings,
            serde_json::to_vec_pretty(v).unwrap(),
        )
        .unwrap();
    }

    fn settings_with(excluded: Value, deny_read: Value) -> Value {
        json!({
            "sandbox": {
                "excludedCommands": excluded,
                "filesystem": {"denyWrite": [], "allowWrite": [], "denyRead": deny_read},
            },
        })
    }

    #[test]
    fn the_settings_give_the_clis_path_and_every_path_denied_reading_but_a_pattern() {
        let (_tmp, s) = session();
        let deny_read = json!([
            "/r/guard",
            "/h/.claude/projects",
            "/x/*.pem",
            "/y/secret",
            "/z/[ab]",
            "/q/{a,b}",
            "/w/a?c",
            "relative/kept",
        ]);
        settings_file(&s, &settings_with(json!([format!("{CLI} *")]), deny_read));
        assert_eq!(
            read_settings(&s.paths).unwrap(),
            Settings {
                cli: CLI.into(),
                deny_read: [
                    "/r/guard",
                    "/h/.claude/projects",
                    "/y/secret",
                    "relative/kept"
                ]
                .map(PathBuf::from)
                .to_vec(),
            }
        );
    }

    #[test]
    fn settings_that_dont_name_the_cli_or_the_paths_denied_reading_are_an_error() {
        let (_tmp, s) = session();
        assert!(read_settings(&s.paths).is_err(), "missing");
        fs::write(&s.paths.guard_settings, "{\"sandbox\": ").unwrap();
        assert!(read_settings(&s.paths).is_err(), "not JSON");
        let read_ok = json!(["/r/guard"]);
        for excluded in [
            json!([]),
            json!(["/a/leadhand *", "/b/leadhand *"]),
            json!(["/a/leadhand"]),
            json!(["leadhand *"]),
            json!([" *"]),
            json!("/a/leadhand *"),
            json!([7]),
            json!(null),
        ] {
            settings_file(&s, &settings_with(excluded.clone(), read_ok.clone()));
            assert!(read_settings(&s.paths).is_err(), "{excluded}");
        }
        for deny_read in [json!(null), json!("/r/guard"), json!(["/r/guard", 7])] {
            settings_file(
                &s,
                &settings_with(json!(["/a/leadhand *"]), deny_read.clone()),
            );
            assert!(read_settings(&s.paths).is_err(), "{deny_read}");
        }
        settings_file(
            &s,
            &json!({"sandbox": {"excludedCommands": ["/a/leadhand *"]}}),
        );
        assert!(read_settings(&s.paths).is_err(), "no filesystem");
    }

    fn info(pid: i32, start: &str) -> ProcInfo {
        ProcInfo {
            pid,
            ppid: 1,
            pgid: pid,
            start: start.into(),
            zombie: false,
            uid: 501,
        }
    }

    #[test]
    fn the_sessions_processes_are_the_live_sandboxed_ones_below_claude_but_the_hooks_own() {
        // Below `claude` (100): the hook (10) and its shell (11); a sandboxed call (20) and its
        // child (21); a helper in no sandbox (30); a sandboxed process gone before the sandbox
        // was asked (40), and one that began to exit after (41); a pid another process took
        // between the listing and the question (50).
        let below = vec![
            info(10, "s10"),
            info(11, "s11"),
            info(20, "s20"),
            info(21, "s21"),
            info(30, "s30"),
            info(40, "s40"),
            info(41, "s41"),
            info(50, "s50"),
        ];
        let descendants = move |root: i32| {
            assert_eq!(root, 100);
            Some(below.clone())
        };
        let sandboxed = |pid: i32| match pid {
            10 | 11 => panic!("the hook's own process {pid} is asked about"),
            20 | 21 | 41 | 50 => Ok(true),
            30 => Ok(false),
            _ => Err(io::Error::from_raw_os_error(3)),
        };
        let life = |pid: i32| match pid {
            20 => Life::Running(info(20, "s20")),
            21 => Life::Running(info(21, "s21")),
            40 => Life::Missing,
            41 => Life::Ending(info(41, "s41")),
            50 => Life::Running(info(50, "another")),
            _ => panic!("the life of {pid} is asked about"),
        };
        let table = Table {
            descendants: &descendants,
            sandboxed: &sandboxed,
            life: &life,
        };
        let found = session_procs(100, &[10, 11, 100, 1], &table).unwrap();
        let ids: Vec<(i32, &str, i32, i32)> = found
            .iter()
            .map(|p| (p.pid, p.start.as_str(), p.ppid, p.pgid))
            .collect();
        assert_eq!(ids, [(20, "s20", 1, 20), (21, "s21", 1, 21)]);
    }

    #[test]
    fn a_running_process_the_sandbox_cant_be_asked_about_or_a_table_that_cant_be_read_is_an_error()
    {
        let below = vec![info(20, "s20")];
        let descendants = |_: i32| Some(below.clone());
        let unasked = |_: i32| Err(io::Error::from(io::ErrorKind::Unsupported));
        let yes = |_: i32| Ok(true);
        let running = |pid: i32| Life::Running(info(pid, "s20"));
        let table = Table {
            descendants: &descendants,
            sandboxed: &unasked,
            life: &running,
        };
        let e = session_procs(100, &[], &table).unwrap_err();
        assert!(e.message.contains("process 20"), "{e}");
        let unlisted = |_: i32| None;
        let table = Table {
            descendants: &unlisted,
            sandboxed: &yes,
            life: &running,
        };
        assert!(session_procs(100, &[], &table).is_err());
        let unreadable = |_: i32| Life::Unreadable;
        let table = Table {
            descendants: &descendants,
            sandboxed: &yes,
            life: &unreadable,
        };
        assert!(session_procs(100, &[], &table).is_err());
    }

    // -- the link race ----------------------------------------

    /// A worker's PreToolUse of `tool` with `tool_input`, the implementer's.
    fn worker_call(id: &str, tool: &str, tool_input: Value) -> HookInput {
        let v = json!({
            "session_id": SESSION,
            "transcript_path": "/h/.claude/projects/ws/11111111-1111-4111-8111-111111111111.jsonl",
            "cwd": "/ws",
            "permission_mode": "auto",
            "agent_type": "leadhand:implementer",
            "agent_id": "a0000000000000001",
            "hook_event_name": "PreToolUse",
            "tool_name": tool,
            "tool_input": tool_input,
            "tool_use_id": id,
        });
        parse(&serde_json::to_vec(&v).unwrap()).unwrap()
    }

    /// A workspace of its own, by its real path, holding `a.txt`; and the facts of a run whose
    /// workspace it is.
    fn workspace() -> (tempfile::TempDir, PathBuf, Facts) {
        let tmp = tempfile::tempdir().unwrap();
        let ws = fs::canonicalize(tmp.path()).unwrap();
        fs::write(ws.join("a.txt"), "a\n").unwrap();
        let facts = Facts {
            workspace: ws.clone(),
            ..facts(None)
        };
        (tmp, ws, facts)
    }

    /// What `running` says of a live process the census records.
    fn runs() -> Running {
        Running::Maybe {
            what: "pid 4242 (started s4242), which a call of this session started, is still \
                   running"
                .into(),
            pid: Some(4242),
        }
    }

    /// What `running` says when it can't tell.
    fn unsure() -> Running {
        Running::Maybe {
            what: "whether a process a call of this session started is still running can't be \
                   told: the census can't be read"
                .into(),
            pid: None,
        }
    }

    fn asked() -> Running {
        panic!("running was asked")
    }

    // Admissions below run the real rules and census, with no shell and no live
    // process query. An empty process table is possible until a shell starts.
    fn admit(s: &Session, facts: &Facts, call: &HookInput) -> Answer {
        let _lock = state_lock(&s.paths, s.began).unwrap();
        pre(s, call, input::who(call).unwrap(), facts, vec![], &none)
            .unwrap_or_else(|e| Answer::Refuse(failed(&e.message)))
    }

    fn command(id: &str) -> HookInput {
        worker_call(id, "Bash", json!({"command": "ls"}))
    }

    fn files(ws: &Path) -> [HookInput; 3] {
        let path = ws.join("a.txt");
        [
            worker_call("read", "Read", json!({"file_path": path})),
            worker_call("write", "Write", json!({"file_path": path, "content": "b"})),
            worker_call(
                "edit",
                "Edit",
                json!({"file_path": path, "old_string":"a", "new_string":"b"}),
            ),
        ]
    }

    fn post(call: &HookInput) -> HookInput {
        HookInput {
            event: HookEvent::Post,
            response: Some(json!({"interrupted": false})),
            ..call.clone()
        }
    }

    fn finish_call(s: &Session, event: &HookInput) {
        record_end(s, event, vec![]).unwrap();
    }

    #[test]
    fn overlap_no_visible_shell_does_not_clear_an_admitted_bash_for_any_worker() {
        let (_tmp, s) = session();
        let (_ws, ws, facts) = workspace();
        let first = command("first");
        let mut later = command("later");
        later.agent_id = Some("another-worker".into());
        assert_eq!(admit(&s, &facts, &first), Answer::Pass);
        assert_eq!(admit(&s, &facts, &later), Answer::Pass);
        let files = files(&ws);
        for call in &files {
            let answer = admit(&s, &facts, call);
            assert!(
                matches!(&answer, Answer::Refuse(r) if r.rule == "worker.file.alive"),
                "{answer:?}"
            );
        }
        finish_call(&s, &post(&first));
        assert!(matches!(admit(&s, &facts, &files[0]), Answer::Refuse(_)));
        finish_call(&s, &post(&later));
        for call in &files {
            assert_eq!(admit(&s, &facts, call), Answer::Pass);
        }
    }

    #[test]
    fn overlap_a_worker_bash_waits_for_every_native_call_in_the_launch() {
        let (_ws, ws, facts) = workspace();
        for file in files(&ws) {
            let (_tmp, s) = session();
            let mut bash = command("bash");
            bash.agent_id = Some("another-worker".into());
            assert_eq!(admit(&s, &facts, &file), Answer::Pass);
            let answer = admit(&s, &facts, &bash);
            assert!(
                matches!(&answer, Answer::Refuse(r) if r.rule == "worker.bash.overlap"),
                "{answer:?} during {}",
                file.tool
            );
            finish_call(&s, &post(&file));
            assert_eq!(admit(&s, &facts, &bash), Answer::Pass);
        }
    }

    #[test]
    fn overlap_a_reply_and_worker_bash_exclude_each_other_but_the_cli_still_runs() {
        let (_tmp, s) = session();
        let (_ws, ws, mut facts) = workspace();
        let path = ws.join(".leadhand/c1-d1/reply.md");
        facts.issued.reply_files.push(path.clone());
        let mut reply = worker_call(
            "write",
            "Write",
            json!({"file_path":path,"content":"READY\n"}),
        );
        reply.agent_type = Some(input::SUPERVISOR.into());
        reply.agent_id = None;
        let first = command("before");
        assert_eq!(admit(&s, &facts, &first), Answer::Pass);
        let answer = admit(&s, &facts, &reply);
        assert!(
            matches!(&answer, Answer::Refuse(r) if r.rule == "supervisor.write"),
            "{answer:?}"
        );
        finish_call(&s, &post(&first));
        assert_eq!(admit(&s, &facts, &reply), Answer::Pass);
        let cli = parse(&bash(
            "PreToolUse",
            "status",
            &format!("{CLI} status /r"),
            json!({}),
        ))
        .unwrap();
        assert!(matches!(admit(&s, &facts, &cli), Answer::Allow(_)));
        // The same tool and ID, from a worker, cannot finish a supervisor's reply.
        let write = &files(&ws)[1];
        assert_eq!(admit(&s, &facts, write), Answer::Pass);
        finish_call(&s, &post(write));
        let later = command("after");
        assert!(matches!(admit(&s, &facts, &later), Answer::Refuse(_)));
        finish_call(&s, &post(&reply));
        assert_eq!(admit(&s, &facts, &later), Answer::Pass);
    }

    #[test]
    fn overlap_the_supervisor_reserves_a_reply_even_without_any_worker_line() {
        let (_tmp, s) = session();
        let (_ws, ws, mut facts) = workspace();
        let path = ws.join(".leadhand/c1-d1/reply.md");
        facts.issued.reply_files.push(path.clone());
        let mut reply = worker_call(
            "reply",
            "Write",
            json!({"file_path":path,"content":"READY\n"}),
        );
        reply.agent_type = Some(input::SUPERVISOR.into());
        reply.agent_id = None;
        assert_eq!(admit(&s, &facts, &reply), Answer::Pass);
        assert!(matches!(
            admit(&s, &facts, &command("a")),
            Answer::Refuse(_)
        ));
        reply.event = HookEvent::PermissionDenied;
        finish_call(&s, &reply);
        assert_eq!(admit(&s, &facts, &command("b")), Answer::Pass);
    }

    #[test]
    fn overlap_only_a_matching_terminal_event_releases_a_start() {
        let (_tmp, s) = session();
        let (_ws, ws, facts) = workspace();
        let file = &files(&ws)[0];
        assert_eq!(admit(&s, &facts, file), Answer::Pass);
        let ended = post(file);
        let mut wrong_launch = census::line_of(&ended, &"a".repeat(32), 1.0, vec![]).unwrap();
        append_census(&s.paths, s.began, &wrong_launch).unwrap();
        wrong_launch.launch = s.launch.clone();
        wrong_launch.event = CensusEvent::Refused;
        append_census(&s.paths, s.began, &wrong_launch).unwrap();
        for wrong in [
            HookInput {
                tool: "Edit".into(),
                ..ended.clone()
            },
            HookInput {
                agent_id: Some("other".into()),
                ..ended.clone()
            },
            HookInput {
                agent_type: Some("leadhand:reviewer".into()),
                ..ended.clone()
            },
            HookInput {
                session_id: "other".into(),
                ..ended.clone()
            },
            HookInput {
                tool_use_id: None,
                ..ended.clone()
            },
            HookInput {
                tool_use_id: Some("other".into()),
                ..ended.clone()
            },
        ] {
            finish_call(&s, &wrong);
        }
        let missing = HookInput {
            response: None,
            ..ended
        };
        assert!(record_end(&s, &missing, vec![]).is_err());
        assert!(matches!(
            admit(&s, &facts, &command("a")),
            Answer::Refuse(_)
        ));
        let failure = HookInput {
            event: HookEvent::PostFailure {
                error: "File unavailable".into(),
                is_interrupt: None,
                duration_ms: None,
            },
            ..file.clone()
        };
        finish_call(&s, &failure);
        assert_eq!(admit(&s, &facts, &command("b")), Answer::Pass);
    }

    #[test]
    fn overlap_a_partial_census_cannot_clear_either_kind_of_call() {
        let (_tmp, s) = session();
        let (_ws, ws, facts) = workspace();
        fs::write(&s.paths.guard_census, br#"{"seq":1"#).unwrap();
        for call in [command("a"), files(&ws)[0].clone()] {
            assert!(
                matches!(admit(&s, &facts, &call), Answer::Refuse(_)),
                "{}",
                call.tool
            );
        }
    }

    #[test]
    fn overlap_a_duplicate_admission_cannot_borrow_an_earlier_end() {
        let (_tmp, s) = session();
        let (_ws, _ws_path, facts) = workspace();
        let old = command("repeated");
        assert_eq!(admit(&s, &facts, &old), Answer::Pass);
        finish_call(&s, &post(&old));
        assert!(matches!(admit(&s, &facts, &old), Answer::Refuse(_)));
    }

    #[test]
    fn overlap_a_later_refusal_cannot_complete_a_torn_end() {
        let (_tmp, s) = session();
        let (_ws, ws, facts) = workspace();
        let file = &files(&ws)[0];
        assert_eq!(admit(&s, &facts, file), Answer::Pass);
        finish_call(&s, &post(file));
        let path = &s.paths.guard_census;
        let mut bytes = fs::read(path).unwrap();
        assert_eq!(bytes.pop(), Some(b'\n'));
        fs::write(path, bytes).unwrap();
        let seen = Seen {
            paths: Some(s.paths.clone()),
            input: Some(command("denied")),
            who: Some(Who::Worker(Agent::Implementer)),
            launch: Some(s.launch.clone()),
            ..Seen::default()
        };
        record_refusal(&failed("no admission"), &seen, s.began);
        assert!(matches!(
            admit(&s, &facts, &command("later")),
            Answer::Refuse(_)
        ));
    }

    #[test]
    fn overlap_only_worker_shell_completions_need_process_snapshots() {
        let worker = Who::Worker(Agent::Implementer);
        let call = command("a");
        assert!(takes_procs(&post(&call), worker));
        assert!(!takes_procs(&post(&call), Who::Supervisor));
        for file in files(Path::new("/ws")) {
            assert!(!takes_procs(&post(&file), worker));
        }
    }

    #[test]
    fn overlap_the_launch_must_be_known_before_disregarding_an_old_start() {
        let (_tmp, s) = session();
        let (_ws, ws, facts) = workspace();
        let file = &files(&ws)[0];
        let old = census::line_of(file, &"a".repeat(32), 1.0, vec![]).unwrap();
        append_census(&s.paths, s.began, &old).unwrap();
        assert_eq!(admit(&s, &facts, &command("here")), Answer::Pass);
        let incomplete = census::line_of(file, "", 2.0, vec![]).unwrap();
        append_census(&s.paths, s.began, &incomplete).unwrap();
        assert!(matches!(
            admit(&s, &facts, &command("later")),
            Answer::Refuse(_)
        ));
    }

    #[test]
    fn overlap_a_malformed_post_does_not_complete_a_bash_call() {
        let (_tmp, s) = session();
        let (_ws, ws, facts) = workspace();
        let shell = command("shell");
        assert_eq!(admit(&s, &facts, &shell), Answer::Pass);
        for response in [
            json!({"interrupted":"no"}),
            json!({"backgroundTaskId":null}),
        ] {
            let event = HookInput {
                response: Some(response),
                ..post(&shell)
            };
            assert!(record_end(&s, &event, vec![]).is_err());
        }
        assert!(matches!(
            admit(&s, &facts, &files(&ws)[0]),
            Answer::Refuse(_)
        ));
    }

    #[test]
    fn overlap_a_delayed_end_never_releases_the_call_before_its_write() {
        let (_tmp, s) = session();
        let (_ws, ws, facts) = workspace();
        let file = &files(&ws)[1];
        assert_eq!(admit(&s, &facts, file), Answer::Pass);
        let locked = state_lock(&s.paths, s.began).unwrap();
        let expired = Session {
            paths: s.paths.clone(),
            run_id: s.run_id.clone(),
            launch: s.launch.clone(),
            began: Instant::now() - LOCK_WAIT,
        };
        std::thread::scope(|scope| {
            let result = scope
                .spawn(|| record_end(&expired, &post(file), vec![]))
                .join()
                .unwrap();
            assert!(result.unwrap_err().message.contains("state lock"));
        });
        drop(locked);
        assert!(matches!(
            admit(&s, &facts, &command("first")),
            Answer::Refuse(_)
        ));
        finish_call(&s, &post(file));
        assert_eq!(admit(&s, &facts, &command("retry")), Answer::Pass);
    }

    #[test]
    fn overlap_a_matched_shell_end_still_needs_the_surviving_process_check() {
        let (_tmp, s) = session();
        let (_ws, ws, facts) = workspace();
        let shell = command("shell");
        assert_eq!(admit(&s, &facts, &shell), Answer::Pass);
        let event = HookInput {
            response: Some(json!({"backgroundTaskId":"task"})),
            ..post(&shell)
        };
        record_end(&s, &event, vec![record(42)]).unwrap();
        let file = &files(&ws)[0];
        let census = census::read(&s.paths).unwrap();
        let survivor = || running_on(&census, &sandbox(Ok(vec![record(42)])), &table_with(&[42]));
        let answer = pre(
            &s,
            file,
            input::who(file).unwrap(),
            &facts,
            vec![],
            &survivor,
        )
        .unwrap();
        assert!(
            matches!(&answer, Answer::Refuse(r) if r.reason.contains("pid 42")),
            "{answer:?}"
        );
        assert_eq!(admit(&s, &facts, file), Answer::Pass);
    }

    /// The link race: a worker's native file tools run in
    /// `claude`, outside the sandbox, so while a process a call of the session started may
    /// still be running, which could put a link on the path between the check and the call,
    /// its Read, Write and Edit are refused, naming the process and the two ways on. Once none
    /// is, they go on. NotebookEdit is in no worker's agent file, and stays refused under
    /// `worker.tool` either way. A call the rules refuse, and a Bash call, where the sandbox
    /// applies, never ask.
    #[test]
    fn a_workers_file_calls_are_refused_while_a_process_of_the_sessions_may_be_running() {
        let (_tmp, s) = session();
        let (_ws, ws, facts) = workspace();
        let path = ws.join("a.txt").to_str().unwrap().to_string();
        let calls = [
            ("Read", json!({"file_path": path})),
            ("Write", json!({"file_path": path, "content": "b\n"})),
            (
                "Edit",
                json!({"file_path": path, "old_string": "a", "new_string": "b", "replace_all": false}),
            ),
        ];
        let who = Who::Worker(Agent::Implementer);
        let rest = "While one may be, a worker's Read, Write, Edit and NotebookEdit are refused: \
                    it could put a link on the file's path after this check.";
        let bash_way = "or do this with Bash, where the sandbox applies";
        for (n, (tool, tool_input)) in calls.iter().enumerate() {
            let call = worker_call(&format!("toolu_01F{n}"), tool, tool_input.clone());
            let answer = pre(&s, &call, who, &facts, Vec::new(), &runs).unwrap();
            let reason = format!(
                "pid 4242 (started s4242), which a call of this session started, is still \
                 running. {rest} Stop it (`kill 4242`) and call again, {bash_way}"
            );
            let refusal = Refusal {
                rule: rule::WORKER_FILE_ALIVE,
                reason,
            };
            assert_eq!(answer, Answer::Refuse(refusal), "{tool}");
            let answer = pre(&s, &call, who, &facts, Vec::new(), &unsure).unwrap();
            let reason = format!(
                "whether a process a call of this session started is still running can't be \
                 told: the census can't be read. {rest} Stop what your calls left running and \
                 call again, {bash_way}"
            );
            let refusal = Refusal {
                rule: rule::WORKER_FILE_ALIVE,
                reason,
            };
            assert_eq!(answer, Answer::Refuse(refusal), "{tool}");
            let answer = pre(&s, &call, who, &facts, Vec::new(), &none).unwrap();
            assert_eq!(answer, Answer::Pass, "{tool}");
        }
        // Each call that went on is on the census; none that was refused.
        let census = census::read(&s.paths).unwrap();
        let ids: Vec<&str> = census
            .lines
            .iter()
            .map(|l| l.tool_use_id.as_str())
            .collect();
        assert_eq!(ids, ["toolu_01F0", "toolu_01F1", "toolu_01F2"]);
        let notebook = json!({"notebook_path": path, "new_source": "b"});
        let call = worker_call("toolu_01NB", "NotebookEdit", notebook);
        for running in [runs, none] {
            let Answer::Refuse(refusal) =
                pre(&s, &call, who, &facts, Vec::new(), &running).unwrap()
            else {
                panic!("NotebookEdit went on");
            };
            assert_eq!(refusal.rule, rule::WORKER_TOOL);
        }
        let outside = json!({"file_path": "/etc/hosts", "content": "x"});
        let call = worker_call("toolu_01OUT", "Write", outside);
        let Answer::Refuse(refusal) = pre(&s, &call, who, &facts, Vec::new(), &asked).unwrap()
        else {
            panic!("a Write outside the workspace went on");
        };
        assert_eq!(refusal.rule, rule::WORKER_WRITE_PATH);
        let bash = json!({"command": "ls", "description": "List", "run_in_background": true});
        let call = worker_call("toolu_01BSH", "Bash", bash);
        for (n, (tool, input)) in calls.iter().enumerate() {
            let file = worker_call(&format!("toolu_01F{n}"), tool, input.clone());
            finish_call(&s, &post(&file));
        }
        let answer = pre(&s, &call, who, &facts, Vec::new(), &asked).unwrap();
        assert_eq!(answer, Answer::Pass);
    }

    #[test]
    fn a_workers_file_path_is_checked_again_after_the_last_writer_exits() {
        let (_tmp, s) = session();
        let (_ws, ws, mut facts) = workspace();
        let outside = tempfile::tempdir().unwrap();
        facts.deny_read.push(outside.path().to_owned());
        let dir = ws.join("dir");
        let path = dir.join("a.txt");
        let who = Who::Worker(Agent::Implementer);
        for (tool, input, rule) in [
            ("Read", json!({"file_path": path}), rule::WORKER_READ_DENIED),
            (
                "Write",
                json!({"file_path": path, "content": "b"}),
                rule::WORKER_WRITE_PATH,
            ),
            (
                "Edit",
                json!({"file_path": path, "old_string": "a", "new_string": "b"}),
                rule::WORKER_WRITE_PATH,
            ),
        ] {
            fs::create_dir(&dir).unwrap();
            let call = worker_call("toolu_01SWAP", tool, input);
            let exits = || {
                fs::remove_dir(&dir).unwrap();
                std::os::unix::fs::symlink(outside.path(), &dir).unwrap();
                Running::No
            };
            let answer = pre(&s, &call, who, &facts, Vec::new(), &exits).unwrap();
            assert!(
                matches!(&answer, Answer::Refuse(r) if r.rule == rule),
                "{tool}: {answer:?}"
            );
            fs::remove_file(&dir).unwrap();
        }
        assert!(census::read(&s.paths).unwrap().lines.is_empty());
    }

    #[test]
    fn the_reply_path_is_checked_again_after_the_last_writer_exits() {
        let (_tmp, s) = session();
        let (_ws, ws, mut facts) = workspace();
        let dir = ws.join(".leadhand/c1-d1");
        fs::create_dir_all(&dir).unwrap();
        let reply = dir.join("reply.md");
        facts.issued.reply_files.push(reply.clone());
        let mut v: Value =
            serde_json::from_slice(&bash("PreToolUse", "toolu_01RPL", "", json!({}))).unwrap();
        v["tool_name"] = json!("Write");
        v["tool_input"] = json!({"file_path": reply, "content": "READY\n"});
        let call = parse(&serde_json::to_vec(&v).unwrap()).unwrap();
        let exits = || {
            fs::remove_dir(&dir).unwrap();
            std::os::unix::fs::symlink(&ws, &dir).unwrap();
            Running::No
        };
        let answer = pre(&s, &call, Who::Supervisor, &facts, Vec::new(), &exits).unwrap();
        assert!(
            matches!(&answer, Answer::Refuse(r) if r.rule == rule::SUPERVISOR_WRITE),
            "{answer:?}"
        );
        assert!(dir.is_symlink());
    }

    /// The supervisor's reply file is in the workspace, which every sandboxed call may write
    /// from its top down: a worker's process could put a link on its path between the check
    /// and the Write, which runs in `claude`. So while one may still be running, the Write is
    /// refused, naming it, and the supervisor records the result without it; once none is, it
    /// goes on. A Write the rules refuse never asks.
    #[test]
    fn the_supervisors_reply_file_write_is_refused_while_a_process_of_the_sessions_may_run() {
        let (_tmp, s) = session();
        let (_ws, ws, facts) = workspace();
        let reply = ws.join(".leadhand/c1-d1/reply.md");
        let facts = Facts {
            issued: Issued {
                reply_files: vec![reply.clone()],
                ..Issued::default()
            },
            ..facts
        };
        let write = |path: &Path| {
            let mut v: Value =
                serde_json::from_slice(&bash("PreToolUse", "toolu_01RPL", "", json!({}))).unwrap();
            v["tool_name"] = json!("Write");
            v["tool_input"] = json!({"file_path": path.to_str().unwrap(), "content": "READY\n"});
            parse(&serde_json::to_vec(&v).unwrap()).unwrap()
        };
        let call = write(&reply);
        let answer = pre(&s, &call, Who::Supervisor, &facts, Vec::new(), &runs).unwrap();
        let reason = "pid 4242 (started s4242), which a call of this session started, is still \
                      running. While one may be, the supervisor's Write is refused: it could put \
                      a link on the reply file's path after this check. Leave the reply file \
                      unwritten and record the result now, with its --reply-file as ever: the \
                      handback stops what is the worker's, and takes its status from its report";
        let refusal = Refusal {
            rule: rule::SUPERVISOR_WRITE,
            reason: reason.into(),
        };
        assert_eq!(answer, Answer::Refuse(refusal));
        let answer = pre(&s, &call, Who::Supervisor, &facts, Vec::new(), &none).unwrap();
        assert_eq!(answer, Answer::Pass);
        let elsewhere = write(&ws.join("a.txt"));
        let answer = pre(&s, &elsewhere, Who::Supervisor, &facts, Vec::new(), &asked).unwrap();
        let Answer::Refuse(refusal) = answer else {
            panic!("a Write to another file went on");
        };
        assert_eq!(refusal.rule, rule::SUPERVISOR_WRITE);
        assert!(
            refusal
                .reason
                .starts_with("the supervisor writes the reply file"),
            "{refusal:?}"
        );
    }

    /// A mechanism made up for a test: what it reaches, and what it holds.
    struct Holds {
        reach: std::result::Result<Reach, Gap>,
        held: std::result::Result<Vec<ProcRecord>, Gap>,
    }

    impl Coverage for Holds {
        fn reach(&self, _when: When) -> std::result::Result<Reach, Gap> {
            self.reach.clone()
        }

        fn held(&self, _recorded: &[ProcRecord]) -> std::result::Result<Vec<ProcRecord>, Gap> {
            self.held.clone()
        }
    }

    /// The launch's sandbox, holding `held`.
    fn sandbox(held: std::result::Result<Vec<ProcRecord>, Gap>) -> Holds {
        Holds {
            reach: Ok(Reach::Session),
            held,
        }
    }

    fn record(pid: i32) -> ProcRecord {
        ProcRecord {
            pid,
            start: format!("s{pid}"),
            ppid: 1,
            pgid: pid,
            sid: pid,
        }
    }

    /// The census of a worker's background call, which ended with `procs` running.
    fn background(procs: Vec<ProcRecord>) -> census::Census {
        use crate::quiesce::census::Outcome;
        use crate::quiesce::census::tests::{ended, line};

        let outcome = Outcome::Failed {
            exit: None,
            interrupt: false,
        };
        census::Census {
            lines: vec![line(
                LAUNCH,
                "a0000000000000001",
                "toolu_01BG",
                ended(outcome),
                procs,
            )],
            losses: Vec::new(),
        }
    }

    /// The process table, where `alive` are alive and every other record is gone.
    fn table_with(alive: &[i32]) -> impl Fn(&ProcRecord) -> Presence + '_ {
        move |p: &ProcRecord| {
            if alive.contains(&p.pid) {
                Presence::Alive
            } else {
                Presence::Gone
            }
        }
    }

    const STILL: &str = "which a call of this session started, is still running";
    const CANT_TELL: &str =
        "whether a process a call of this session started is still running can't be told";

    #[test]
    fn census_ownership_a_live_record_without_profile_confirmation_is_no_stop_advice() {
        let census = background(vec![record(20)]);
        for verdict in [
            Err(Gap::Unclassified(record(20))),
            Err(Gap::TableUnreadable),
            Ok(vec![]),
            Ok(vec![ProcRecord {
                start: "another".into(),
                ..record(20)
            }]),
        ] {
            let got = running_on(&census, &sandbox(verdict), &table_with(&[20]));
            let Running::Maybe { what, pid } = got else {
                panic!("a live census member was ignored");
            };
            let refusal = while_running(Who::Worker(Agent::Implementer), &what, pid);
            assert!(!refusal.reason.contains("kill"), "{refusal:?}");
        }
    }

    #[test]
    fn census_ownership_a_confirmed_session_member_from_before_the_dispatch_is_no_stop_advice() {
        let p = ProcRecord {
            start: "1.000000".into(),
            ..record(20)
        };
        let census = background(vec![p.clone()]);
        let profile = sandbox(Ok(vec![p]));
        let got = running_since(&census, &profile, &table_with(&[20]), Some("2.000000"));
        let Running::Maybe { what, pid } = got else {
            panic!("an earlier process was taken as clearance");
        };
        let refusal = while_running(Who::Worker(Agent::Implementer), &what, pid);
        assert!(
            refusal.reason.contains("pid 20 (started 1.000000)"),
            "{refusal:?}"
        );
        assert!(!refusal.reason.contains("kill"), "{refusal:?}");
    }

    #[test]
    fn census_ownership_a_malformed_census_identity_cannot_authorize_file_access_or_a_stop() {
        let p = ProcRecord {
            start: String::new(),
            ..record(20)
        };
        let census = background(vec![p]);
        let got = running_on(&census, &sandbox(Ok(vec![])), &table_with(&[]));
        assert!(matches!(got, Running::Maybe { pid: None, .. }), "{got:?}");
    }

    #[test]
    fn census_ownership_session_advice_requires_the_open_dispatchs_floor_in_this_launch() {
        let (_tmp, s) = session();
        let p = ProcRecord {
            start: "1.000000".into(),
            ..record(20)
        };
        let census = background(vec![p.clone()]);
        let check = |mechanism: &dyn Coverage, launch| {
            let got =
                running_for_dispatch(&s.paths, launch, &census, mechanism, &table_with(&[20]));
            let Running::Maybe { pid, .. } = got else {
                panic!("a live process was ignored")
            };
            pid
        };
        let session = sandbox(Ok(vec![p.clone()]));
        let recorded = Holds {
            reach: Ok(Reach::Recorded),
            held: Ok(vec![p]),
        };
        assert_eq!(check(&session, LAUNCH), None);
        assert_eq!(check(&recorded, LAUNCH), Some(20));
        let write = |floor| {
            let launch = json!({"seq":1, "kind":"launched", "ts":"t", "launch":LAUNCH});
            let request = json!({"seq":2, "kind":"dispatch_requested", "ts":"t",
                "dispatch_id":"d", "vendor":"claude", "issuer_start":floor});
            fs::write(&s.paths.events, format!("{launch}\n{request}\n")).unwrap();
        };
        write("1.000000");
        assert_eq!(check(&session, LAUNCH), Some(20));
        assert_eq!(check(&session, "earlier"), None);
        write("2.000000");
        assert_eq!(check(&session, LAUNCH), None);
        assert_eq!(check(&recorded, LAUNCH), None);
    }

    /// What may still run (D-C1): each process the census records, by its identity, and what
    /// the launch's mechanism holds, which reaches a process that left the session's tree.
    #[test]
    fn what_may_still_run_is_what_the_census_records_alive_and_what_the_launchs_sandbox_holds() {
        // The census's process, alive.
        let census = background(vec![record(20)]);
        let got = running_on(&census, &sandbox(Ok(vec![record(20)])), &table_with(&[20]));
        let want = Running::Maybe {
            what: format!("pid 20 (started s20), {STILL}"),
            pid: Some(20),
        };
        assert_eq!(got, want);
        // Ended: nothing runs.
        assert_eq!(
            running_on(&census, &sandbox(Ok(Vec::new())), &table_with(&[])),
            Running::No
        );
        // One that left the tree, which no census line names: the sandbox's query finds it.
        let got = running_on(&census, &sandbox(Ok(vec![record(30)])), &table_with(&[30]));
        let want = Running::Maybe {
            what: format!("pid 30 (started s30), {STILL}"),
            pid: Some(30),
        };
        assert_eq!(got, want);
        // An empty census, and a sandbox that holds nothing.
        let empty = census::Census::default();
        assert_eq!(
            running_on(&empty, &sandbox(Ok(Vec::new())), &table_with(&[])),
            Running::No
        );
    }

    /// Anything the hook can't read counts as running: a record the process table can't say
    /// of, a table or sandbox that can't be read, a mechanism that holds nothing (no folders
    /// recorded for the launch), a process the sandbox can't classify, and a census line lost.
    #[test]
    fn what_the_hook_cant_read_counts_as_running() {
        let census = background(vec![record(20)]);
        let unknown = |_: &ProcRecord| Presence::Unknown;
        let got = running_on(&census, &sandbox(Ok(Vec::new())), &unknown);
        let want = Running::Maybe {
            what: "whether pid 20 (started s20), which a call of this session started, is \
                   still running can't be told: the process table can't say"
                .into(),
            pid: None,
        };
        assert_eq!(got, want);
        let gone = table_with(&[]);
        let got = running_on(&census, &sandbox(Err(Gap::TableUnreadable)), &gone);
        let want = Running::Maybe {
            what: format!(
                "{CANT_TELL}: the process table, or the record of which process is the \
                 session's claude, can't be read"
            ),
            pid: None,
        };
        assert_eq!(got, want);
        let bare = Holds {
            reach: Err(Gap::NoMechanism),
            held: Err(Gap::NoMechanism),
        };
        let Running::Maybe { what, pid: None } = running_on(&census, &bare, &gone) else {
            panic!("no mechanism, and nothing runs");
        };
        assert!(
            what.starts_with(&format!("{CANT_TELL}: no coverage mechanism holds")),
            "{what}"
        );
        let got = running_on(&census, &sandbox(Err(Gap::Unclassified(record(40)))), &gone);
        let want = Running::Maybe {
            what: format!(
                "{CANT_TELL}: a process can't be told to be the worker's or not: pid 40 (started \
                 s40)"
            ),
            pid: None,
        };
        assert_eq!(got, want);
        // A lost census line refuses a native file call even under session coverage.
        let mut torn = background(Vec::new());
        torn.losses.push(census::Loss {
            line: 2,
            why: census::LossKind::Torn,
        });
        let session = running_on(&torn, &sandbox(Ok(Vec::new())), &gone);
        let recorded = Holds {
            reach: Ok(Reach::Recorded),
            held: Ok(Vec::new()),
        };
        let got = running_on(&torn, &recorded, &gone);
        let want = Running::Maybe {
            what: format!("{CANT_TELL}: the census's line 2 can't be read: a record is lost"),
            pid: None,
        };
        assert_eq!(got, want);
        assert_eq!(session, want);
    }

    #[test]
    fn an_unclassified_pid_is_reported_without_telling_the_worker_to_stop_it() {
        let (_tmp, s) = session();
        let (_ws, ws, facts) = workspace();
        let call = worker_call(
            "toolu_01READ",
            "Read",
            json!({"file_path": ws.join("a.txt")}),
        );
        let who = Who::Worker(Agent::Implementer);
        let running = || {
            running_on(
                &background(Vec::new()),
                &sandbox(Err(Gap::Unclassified(record(40)))),
                &table_with(&[]),
            )
        };
        let Answer::Refuse(r) = pre(&s, &call, who, &facts, Vec::new(), &running).unwrap() else {
            panic!("a Read went on beside an unclassified process");
        };
        assert_eq!(r.rule, rule::WORKER_FILE_ALIVE);
        assert!(r.reason.contains("pid 40 (started s40)"), "{r:?}");
        assert!(!r.reason.contains("kill"), "{r:?}");
        assert!(
            r.reason.contains("Stop what your calls left running"),
            "{r:?}"
        );
        assert!(r.reason.contains("do this with Bash"), "{r:?}");
    }

    /// The whole of `running`, under the platform's own mechanism: the sandbox of the launch,
    /// once its folders are recorded. No test can put a process of its own under a launch's
    /// profile, so this one sees what it says when the launch has none running, where the
    /// test runs: in no sandbox, nothing runs; in a sandbox (Claude Code's, say), nothing is
    /// vouched for; and on Linux, or with no folders recorded, there is no mechanism. Either
    /// of the last two is a refusal.
    #[test]
    fn running_asks_the_sandbox_of_the_hooks_own_launch() {
        use crate::quiesce::coverage::record_folders;
        use crate::quiesce::coverage::tests::{NONCE, a_launch, proven};

        let (_tmp, s) = session();
        let no_folders = running(&s.paths, NONCE);
        assert!(
            matches!(&no_folders, Running::Maybe { what, pid: None } if what.starts_with(CANT_TELL)),
            "{no_folders:?}"
        );
        let made = a_launch();
        record_folders(&s.paths, NONCE, proven(&made.folders)).unwrap();
        // Another launch's folders are no mechanism of this one's.
        let other = "fedcba9876543210fedcba9876543210";
        assert_eq!(running(&s.paths, other), no_folders);
        let got = running(&s.paths, NONCE);
        if cfg!(target_os = "macos") && matches!(sys::sandboxed(getpid().as_raw_pid()), Ok(false)) {
            assert_eq!(got, Running::No);
        } else {
            assert!(
                matches!(&got, Running::Maybe { what, pid: None } if what.starts_with(CANT_TELL)),
                "{got:?}"
            );
        }
    }
}
