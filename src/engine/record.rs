//! `record` (`engine.record`): what the supervisor saw or decided, appended to the event log:
//! a worker's start, its result, a ruling on its question, a park, or a test-only fix's diff
//! check.
//!
//! A result is recorded exactly once (`_store_result`): the dispatch's brief, report and reply
//! are copied into the run folder (never through a symlink), the report's head is read, the
//! worker is charged under its own charge ID, the attempt record is written, then
//! `result_recorded`, each repeat-safe, with the crash points between them. A repeated
//! `started` for the same worker, or a `result` for a dispatch already recorded, prints the
//! event already there, as it was read.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use super::cards::{Dispatch, Log, Run, card_state, current_session, work_branch};
use super::handback::{self, Handback, UNACCOUNTED_SOURCE, described, gap_records};
use super::protocol::{
    Action, IMPLEMENTER_KINDS, REPLY_FILE, RecordOutput, WaitAction, budget_seconds, format_time,
    now, tag,
};
use super::recover::{Partial, commit_partial, record_blocked, recovery_accounted};
use super::report_text::{Head, head_of, read_text};
use crate::briefs::{CODEX_AGENT, agent_for, scratch_dir};
use crate::briefs_write::{ScratchError, read_scratch_file, strip_pystr};
use crate::cli::{RecordArgs, RecordKind, YesNo};
use crate::dispatch::cmd::{Worker, write_dispatch_request};
use crate::dispatch::{DispatchResult, ExitReason, cancel, load_result, request_for, runner_alive};
use crate::error::{Error, Result};
use crate::git::cards::{branch_ref, card_branch_name};
use crate::git::workspace::{head, resolves_in_place};
use crate::launch::GuardMode;
use crate::launch::history::run_mode;
use crate::paths::shown_absolute;
use crate::pytext::{abspath, path_text, pure_path};
use crate::quiesce::Gap;
use crate::state::events;
use crate::state::{
    AttemptRecord, CardRef, CardStage, CardState, Event, append_attempt, append_event,
    read_attempts, utc_now,
};
use crate::store::{state_lock, write_file_atomic};
use crate::testing::crash_point;
use crate::usage::{ChargeSource, charge, claude_subagent_transcript, estimate_cost, projects_dir};
use crate::wire::{PyMap, PyStr};

/// What `record` was given (its flags). A `-` for `--reply` or `--text` has been read from
/// stdin already.
#[derive(Clone, Debug, Default)]
pub struct RecordFields {
    pub dispatch: Option<PyStr>,
    pub worker: Option<PyStr>,
    pub reply: Option<PyStr>,
    pub reply_file: Option<PyStr>,
    pub stopped: bool,
    pub card: Option<i64>,
    pub text: Option<PyStr>,
    pub reason: Option<PyStr>,
    pub ok: Option<bool>,
    pub note: PyStr,
}

/// `leadhand record RUN_DIR KIND …`: the event recorded (or already there), as one line of
/// ASCII JSON.
pub fn command(args: RecordArgs) -> Result<ExitCode> {
    let from_stdin = |value: Option<&OsStr>| -> Result<Option<PyStr>> {
        match value {
            Some(v) if v == "-" => read_stdin().map(Some),
            Some(v) => Ok(Some(PyStr::from_os(v))),
            None => Ok(None),
        }
    };
    let reply = match args.kind {
        RecordKind::Result => Some(from_stdin(args.reply.as_deref())?.unwrap_or_default()),
        _ => None,
    };
    let text = match args.kind {
        RecordKind::Ruling => from_stdin(args.text.as_deref())?,
        _ => args.text.as_deref().map(PyStr::from_os),
    };
    let fields = RecordFields {
        dispatch: args.dispatch.as_deref().map(PyStr::from_os),
        worker: args.worker.as_deref().map(PyStr::from_os),
        reply,
        reply_file: args.reply_file.as_deref().map(PyStr::from_os),
        stopped: args.stopped,
        card: args.card,
        text,
        reason: args.reason.as_deref().map(PyStr::from_os),
        ok: args.ok.map(|ok| ok == YesNo::Yes),
        note: PyStr::from_os(&args.note),
    };
    let out = record(Path::new(&args.run_dir), args.kind, fields)?;
    let mut line = out.to_output()?;
    line.push('\n');
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(line.as_bytes())?;
    stdout.flush()?;
    Ok(ExitCode::SUCCESS)
}

/// `sys.stdin.read()`: UTF-8, strictly, as the Python's text stdin decodes it.
pub(crate) fn read_stdin() -> Result<PyStr> {
    let mut data = Vec::new();
    std::io::stdin().read_to_end(&mut data)?;
    match String::from_utf8(data) {
        Ok(text) => Ok(PyStr::from(text)),
        Err(e) => {
            let err = e.utf8_error();
            let at = err.valid_up_to();
            let byte = e.as_bytes()[at];
            let why = match err.error_len() {
                None => "unexpected end of data",
                Some(_) if (0xC2..=0xF4).contains(&byte) => "invalid continuation byte",
                Some(_) => "invalid start byte",
            };
            Err(Error::msg(format!(
                "'utf-8' codec can't decode byte 0x{byte:02x} in position {at}: {why}"
            )))
        }
    }
}

/// Records what the supervisor saw or decided (`engine.record`); `status.json` is rewritten
/// afterwards, whatever happened.
pub fn record(run_dir: &Path, kind: RecordKind, fields: RecordFields) -> Result<RecordOutput> {
    let out = Run::load(run_dir).and_then(|run| match kind {
        RecordKind::Started => record_started(&run, &fields),
        RecordKind::Result => record_result(&run, &fields),
        RecordKind::Ruling => record_ruling(&run, &fields),
        RecordKind::Park => record_park(&run, &fields),
        RecordKind::DiffCheck => record_diff_check(&run, &fields),
    });
    crate::status::checkpoint(run_dir);
    out
}

fn repr(id: Option<&PyStr>) -> String {
    id.map_or_else(|| "None".to_string(), PyStr::repr)
}

/// The dispatch `id` names (`_known_dispatch`).
fn known_dispatch<'l>(log: &'l Log, id: Option<&PyStr>) -> Result<Dispatch<'l>> {
    let found = id
        .and_then(|id| std::str::from_utf8(id.as_wtf8()).ok())
        .and_then(|id| log.dispatch(Some(id)));
    found.ok_or_else(|| Error::msg(format!("no dispatch {} was requested", repr(id))))
}

/// Refuses once the run has ended (`_not_ended`).
fn not_ended(log: &Log) -> Result<()> {
    match log.ended() {
        Some(o) => Err(Error::msg(format!(
            "the run has ended ({})",
            o.outcome.as_deref().unwrap_or("None")
        ))),
        None => Ok(()),
    }
}

/// The card a command names (`--card`), by number.
fn named_card(cards: &BTreeMap<u32, CardState>, card: Option<i64>) -> Result<&CardState> {
    card_state(cards, card.map(CardRef::Number).as_ref())
}

/// `record started`: the worker the supervisor launched for a dispatch, with its deadline
/// (`_record_started`).
fn record_started(run: &Run, f: &RecordFields) -> Result<RecordOutput> {
    let log = Log::read(&run.paths)?;
    let d = known_dispatch(&log, f.dispatch.as_ref())?;
    let worker = f
        .worker
        .clone()
        .filter(|w| !strip_pystr(w).is_empty())
        .ok_or_else(|| Error::msg("record started needs the worker's agent ID"))?;
    if let Some(started) = d.started {
        if started.worker_id.as_ref() == Some(&worker) {
            let raw = d.started_raw.expect("a start has its line");
            return Ok(RecordOutput::Existing(raw.clone()));
        }
        return Err(Error::msg(format!(
            "dispatch {} already started worker {}",
            d.id(),
            started
                .worker_id
                .as_ref()
                .map_or_else(|| "None".into(), PyStr::shown)
        )));
    }
    not_ended(&log)?;
    if d.req.card.is_none() {
        let runs = log.run_dispatches();
        if runs.last().map(Dispatch::id) != Some(d.id()) {
            return Err(Error::msg(format!(
                "dispatch {} is not the run's current dispatch",
                d.id()
            )));
        }
    } else {
        let cards = log.cards(&run.numbers());
        let c = card_state(&cards, d.req.card.as_ref())?;
        if c.dispatch_id.as_deref() != Some(d.id()) {
            return Err(Error::msg(format!(
                "dispatch {} is not card {}'s current dispatch",
                d.id(),
                c.number
            )));
        }
    }
    let deadline = format_time(now() + budget_seconds(d.req, crate::testing::minute_seconds()));
    // The supervisor session the worker runs under: a Claude worker dies with it.
    let (event, _) = append_event(
        &run.paths,
        Event::WorkerStarted(events::WorkerStarted {
            dispatch_id: Some(d.id().to_string()),
            worker_id: Some(worker),
            card: d.req.card.clone(),
            deadline: Some(deadline),
            session: current_session(run),
            ..events::WorkerStarted::default()
        }),
    )?;
    Ok(RecordOutput::Event(Box::new(event)))
}

/// `record result`: the worker's reply, or for a Codex route the runner's result
/// (`_record_result`).
fn record_result(run: &Run, f: &RecordFields) -> Result<RecordOutput> {
    // A result is read from the workspace's scratch files, and a Codex one may stop its
    // runner there, so an in-place run, or a workspace that is not the run's own worktree
    // (S2-R54), is refused first. The other kinds only append events.
    run.check_worktree()?;
    let reply = f.reply.clone().unwrap_or_default();
    if f.reply_file.is_some() && !reply.is_empty() {
        return Err(Error::msg(
            "record result takes a reply or a reply file, not both",
        ));
    }
    // A guarded handback and the hook's decision to admit a writer must be
    // ordered. Read the dispatch under the same lock we keep through the
    // reply read, process scan, commit and result_recorded. Release it before
    // waiting for a Codex runner, which takes this lock itself.
    let lock = state_lock(&run.root)?;
    let log = Log::read(&run.paths)?;
    let d = known_dispatch(&log, f.dispatch.as_ref())?;
    let mode = run_mode(&log.events);
    let _admissions = (mode == GuardMode::On && d.vendor() != "codex").then_some(lock);
    if let Some(path) = &f.reply_file {
        check_reply_file(run, &d, path)?;
    }
    if d.result.is_some() {
        let raw = d.result_raw.expect("a result has its line");
        return Ok(RecordOutput::Existing(raw.clone()));
    }
    let Some(started) = d.started else {
        return Err(Error::msg(format!(
            "dispatch {} has no started worker; record started first",
            d.id()
        )));
    };
    if started.worker_id != f.worker {
        return Err(Error::msg(format!(
            "dispatch {} started worker {}, not {}",
            d.id(),
            started
                .worker_id
                .as_ref()
                .map_or_else(|| "None".into(), PyStr::shown),
            f.worker
                .as_ref()
                .map_or_else(|| "None".into(), PyStr::shown)
        )));
    }
    let worker = f.worker.clone().unwrap_or_default();
    if d.vendor() == "codex" {
        return record_codex_result(run, &log, &d, &worker, f.stopped);
    }
    let reply = match &f.reply_file {
        Some(path) => read_reply_file(run, &d, path)?,
        None => reply,
    };
    // A Claude worker's handback: its processes accounted for, then its work committed by
    // leadhand (design E1).
    store_result(run, &d, &worker, &reply, f.stopped, false, true, Some(mode))
}

/// The dispatch's own reply file (`_reply_file`).
fn reply_file_of(run: &Run, d: &Dispatch) -> Result<PathBuf> {
    let card = d.req.card.as_ref().and_then(CardRef::number);
    Ok(scratch_dir(&run.ws, card, d.id())?.join(REPLY_FILE))
}

/// Only the dispatch's own reply file is read (security review L1): the CLI runs outside the
/// sandbox, so any other path would copy a file the worker cannot read into the run
/// (`_check_reply_file`).
fn check_reply_file(run: &Run, d: &Dispatch, path: &PyStr) -> Result<()> {
    let expected = reply_file_of(run, d)?;
    let given_path = PathBuf::from(path.to_os()?);
    let same = matches!((abspath(&given_path), abspath(&expected)), (Ok(a), Ok(b)) if a == b);
    if !same {
        return Err(Error::msg(format!(
            "refused: --reply-file must be dispatch {}'s reply file {}",
            d.id(),
            expected.display()
        )));
    }
    if expected.is_symlink() || !resolves_in_place(&run.ws, &expected) {
        return Err(Error::msg(format!(
            "refused: the reply file {} is a symlink or lies behind one",
            expected.display()
        )));
    }
    Ok(())
}

/// The reply file's text (`_read_reply_file`): read through the scratch folder's checked
/// descriptor, so never through a symlink, and only a regular file. A missing or unreadable
/// file gives a note instead; the status then comes from the report head.
fn read_reply_file(run: &Run, d: &Dispatch, path: &PyStr) -> Result<PyStr> {
    let card = d.req.card.as_ref().and_then(CardRef::number);
    let reason = match read_scratch_file(&run.ws, card, d.id(), REPLY_FILE) {
        Ok(Some(data)) => return Ok(PyStr::from(String::from_utf8_lossy(&data).into_owned())),
        Ok(None) => PyStr::from("No such file or directory"),
        Err(e @ ScratchError::Refused(_)) => return Err(e.into()),
        Err(e) => e.reason(),
    };
    let mut note = PyStr::from("(leadhand: the reply file ");
    note.push(path);
    note.push_str(" could not be read: ");
    note.push(&reason);
    note.push_str("; the status comes from the report)\n");
    Ok(note)
}

/// A Codex route's result comes only from the runner's `result.json`, never from the proxy's
/// reply (`_record_codex_result`): while the runner runs nothing is recorded and `wait` is
/// returned; with no live runner and no result, or for `--stopped`, the runner is stopped and
/// the dispatch finalized first.
fn record_codex_result(
    run: &Run,
    log: &Log,
    d: &Dispatch,
    worker: &PyStr,
    stopped: bool,
) -> Result<RecordOutput> {
    let wd = run.root.join("workers").join(d.id());
    let mut result = load_result(&wd)?;
    if result.is_none() && !stopped && runner_alive(&wd)? {
        return Ok(RecordOutput::Action(Action::Wait(WaitAction {
            action: tag::Wait,
            dispatch_id: d.id().to_string(),
            worker_id: Some(worker.clone()),
            deadline: d.started.and_then(|s| s.deadline.clone()),
            reply_file: path_text(&reply_file_of(run, d)?),
            reason: format!(
                "the Codex worker for {} is still running; its result is recorded from \
                 the runner when it finishes (the timer reports it)",
                d.whose()
            ),
        })));
    }
    if result.is_none() {
        let cards = log.cards(&run.numbers());
        result = Some(cancel_codex(run, &cards, d)?);
    }
    let result = result.expect("a result was loaded or made");
    // A runner that finished before the cancel keeps its own status.
    let reply = PyStr::from(crate::dispatch::cmd::reply_lines(&result).join("\n"));
    store_result(
        run,
        d,
        worker,
        &reply,
        result.exit_reason == ExitReason::Cancelled,
        false,
        true,
        None,
    )
}

/// Copies a worker's file into the run folder once (`_copy_if_missing`): `text`, or the
/// dispatch's scratch file `src`, read through the scratch folder's checked descriptor (never
/// through a symlink, and only a regular file); anything else is noted. Whether the copy is
/// there.
fn copy_if_missing(
    d: &Dispatch,
    src: Option<&PyStr>,
    dest: &Path,
    text: Option<&PyStr>,
    notes: &mut Vec<PyStr>,
) -> Result<bool> {
    if dest.exists() {
        return Ok(true);
    }
    let data = match text {
        Some(text) => text.to_os()?.into_encoded_bytes(),
        None => {
            let Some(src) = src else {
                return Ok(false);
            };
            match read_scratch(d, src) {
                Ok(Some(data)) => data,
                Ok(None) => return Ok(false),
                Err(reason) => {
                    let mut note = src.clone();
                    note.push_str(
                        " not copied: it is a symlink, lies behind one, is not a regular file or \
                         cannot be opened (",
                    );
                    note.push(&reason);
                    note.push_str(")");
                    notes.push(note);
                    return Ok(false);
                }
            }
        }
    };
    write_file_atomic(dest, &data)?;
    Ok(true)
}

/// `path` (`<ws>/.leadhand/<card or run>/<dispatch id>/<name>`, as the request names it) read
/// through the scratch folder's checked descriptor; `None` when missing; the reason it could
/// not be read (`_read_scratch`).
fn read_scratch(d: &Dispatch, path: &PyStr) -> std::result::Result<Option<Vec<u8>>, PyStr> {
    let not_scratch = || PyStr::from("not in the dispatch's scratch folder");
    let path = pure_path(&path.to_os().map_err(|_| not_scratch())?);
    let ws: PathBuf = match path.ancestors().nth(4) {
        Some(ws) => ws.to_path_buf(),
        None => return Err(not_scratch()),
    };
    let card = d.req.card.as_ref().and_then(CardRef::number);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let folder = scratch_dir(&ws, card, d.id()).map_err(|e| PyStr::from(e.message))?;
    if folder.join(&name) != path {
        return Err(not_scratch());
    }
    read_scratch_file(&ws, card, d.id(), &name).map_err(|e| e.reason())
}

/// Copies the dispatch's files, works out its head, charges the worker and appends the
/// attempt and `result_recorded`, each repeat-safe (`_store_result`). `interrupted`: the
/// worker died with an earlier supervisor session; without a report the result is marked
/// interrupted. `charge` false: no worker is known (its start was never recorded), so nothing
/// is charged and no attempt is written. `handback`: a live Claude worker's handback, in a run
/// launched in that mode (`handback::claude`), made once the head is read and before the tip
/// is: a handback that blocks, or fails after its worker is accounted for, makes the result
/// BLOCKED (environment), naming why. A Claude worker found dead (`interrupted`, no handback)
/// goes through recovery's accounting instead (D19): blocked the same way when it fails, and
/// once it holds, the handback's own commit when the worker wrote its report.
#[allow(clippy::too_many_arguments)]
pub(crate) fn store_result(
    run: &Run,
    d: &Dispatch,
    worker: &PyStr,
    reply: &PyStr,
    stopped: bool,
    interrupted: bool,
    charge_it: bool,
    handback: Option<GuardMode>,
) -> Result<RecordOutput> {
    let did = d.id();
    crash_point("before_result_record");
    let req = d.req;
    let folder = run.card_dir(req.card.as_ref(), did);
    std::fs::create_dir_all(&folder).map_err(|e| Error::io(&folder, e))?;
    let mut files: PyMap<PyStr> = PyMap::default();
    let mut skipped: Vec<PyStr> = Vec::new();
    for (name, src) in [("brief", &req.brief), ("report", &req.report)] {
        let dest = folder.join(format!("{name}.md"));
        if copy_if_missing(d, src.as_ref(), &dest, None, &mut skipped)? {
            files
                .0
                .push((name.into(), path_text(&shown_absolute(&dest))));
        }
    }
    let reply_copy = folder.join("reply.md");
    copy_if_missing(d, None, &reply_copy, Some(reply), &mut skipped)?;
    files
        .0
        .push(("reply".into(), path_text(&shown_absolute(&reply_copy))));
    let codex_vendor = d.vendor() == "codex";
    let codex = if codex_vendor {
        load_result(&run.root.join("workers").join(did))?
    } else {
        None
    };
    let report_text = read_text(&path_text(&folder.join("report.md")))?;
    let mut head = head_of(
        report_text.as_deref(),
        &reply.lossy(),
        codex.as_ref(),
        stopped,
        interrupted,
    )?;
    if let Some(result) = &codex
        && commit_failed(result)
    {
        // The runner could not commit the worker's changes (R39): whatever the report says,
        // the work is not on the branch, so the card must not go on as if it were.
        head.block("runner commit");
    }
    let mut commit = ClaudeCommit::default();
    if let Some(mode) = handback {
        commit.took(handback::claude(run, d, mode), mode, &mut head);
    }
    let implementer_side = IMPLEMENTER_KINDS.contains(&d.kind()) || d.kind() == "final_fix";
    let mut partial = Partial::default();
    if d.vendor() == "claude" && handback.is_none() && interrupted {
        // Recovery (D19; R42 when a cancel finds it): a Claude worker found dead has its work
        // committed (a Codex runner does this itself, R39), and a read-only kind's result
        // stands, only when every process its worker could have left writing is accounted for
        // from what was recorded before (`recovery_accounted`). Then one that wrote its report
        // finished: it gets the commit its handback would have made, with the step's own
        // subject, through the handback's own path (`handback::accounted`, the owner's ruling
        // of 2026-12-13); one that left none has what it left uncommitted committed as partial
        // work (`commit_partial`), unless it worked on an integration. Otherwise the dispatch
        // is blocked (`recovery_blocked`),
        // nothing staged or committed and its checkout as found, until the operator
        // acknowledges it (D27). A live handback commits through `handback::claude`.
        let reported = head.source == "report";
        match recovery_accounted(run, d) {
            Ok(()) if reported => {
                let mode = run_mode(&Log::read(&run.paths)?.events);
                commit.took(handback::accounted(run, d), mode, &mut head);
            }
            // Nothing of an integration is committed partially (E4): a dead integrate
            // worker, or one that answered or continued it, leaves its integration open and
            // the checkout as it is, for the next attempt.
            Ok(())
                if implementer_side
                    && Log::read(&run.paths)?.integrate_origin(Some(*d)).is_none() =>
            {
                partial = commit_partial(run, d)?;
            }
            Ok(()) => {}
            Err(gaps) => {
                // Blocked, and still the interruption it was: reconciliation goes on to
                // compare the branch with where the dispatch started, so a rewritten branch
                // still fails the run.
                let interrupted = head.interrupted;
                let mode = run_mode(&Log::read(&run.paths)?.events);
                head.block(UNACCOUNTED_SOURCE);
                head.interrupted = interrupted;
                commit.commit_error = Some(unaccounted(&gaps, mode));
                let records = gap_records(&gaps, mode);
                record_blocked(run, d, records.clone())?;
                commit.gaps = Some(records);
            }
        }
    }
    if d.vendor() == "claude" {
        let left = handback::kept_only(run, d, commit.committed.as_deref())?;
        commit.kept_only = (!left.is_empty()).then_some(left);
    }
    let tip = if IMPLEMENTER_KINDS.contains(&d.kind()) {
        let log = Log::read(&run.paths)?;
        let cards = log.cards(&run.numbers());
        let c = card_state(&cards, req.card.as_ref())?;
        let branch = c
            .branch
            .clone()
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| card_branch_name(&run.branch, &c.number.to_string()));
        Some(head_sha(run, &branch)?)
    } else if d.kind() == "final_fix" {
        Some(head_sha(run, &card_branch_name(&run.branch, "final"))?)
    } else {
        None
    };
    crash_point("after_result_files");

    let role = if codex_vendor { "proxy" } else { d.role() };
    let mut charge_id = PyStr::from(format!("{did}:claude:"));
    charge_id.push(worker);
    let charged = if charge_it {
        let transcript = claude_subagent_transcript(worker, &projects_dir());
        Some(charge(
            &run.paths,
            &charge_id,
            worker,
            did,
            role,
            ChargeSource::ClaudeTranscript(transcript.as_deref()),
            stopped || head.interrupted,
        )?)
    } else {
        None
    };
    crash_point("after_charge_before_attempt");
    let event = |charge_ids: Vec<PyStr>, reconciled: bool| {
        result_event(
            d,
            worker,
            tip.clone(),
            codex.as_ref(),
            files.clone(),
            stopped,
            charge_ids,
            reconciled,
            &head,
            &skipped,
            &partial,
            &commit,
        )
    };
    let Some(charged) = charged else {
        let _lock = state_lock(&run.root)?;
        let log = Log::read(&run.paths)?;
        if let Some(raw) = log.dispatch(Some(did)).and_then(|again| again.result_raw) {
            return Ok(RecordOutput::Existing(raw.clone()));
        }
        let (written, _) = append_event(&run.paths, event(Vec::new(), true))?;
        return Ok(RecordOutput::Event(Box::new(written)));
    };

    let ended_at = utc_now();
    // The cost is priced with the route's model (two prices per Claude attempt: status.json
    // prices the same charge with the transcript's).
    let (model, effort) = attempt_route(d);
    let known = charged.usage.known;
    let cost = match model.as_ref().filter(|m| !m.is_empty()) {
        Some(m) if known => estimate_cost(&charged.usage, Some(m), &run.config.prices),
        _ => None,
    };
    let agent = if codex_vendor {
        CODEX_AGENT
    } else {
        agent_for(d.role(), "claude")?
    };
    let exit_reason = if stopped {
        "stopped"
    } else if head.interrupted {
        "interrupted"
    } else {
        "completed"
    };
    let attempt = AttemptRecord {
        dispatch: Some(did.to_string()),
        run: run.run_id.clone(),
        card: req.card.clone(),
        attempt: req.attempt,
        role: Some(role.to_string()),
        vendor: Some("claude".into()),
        effort,
        model,
        agent: Some(agent.to_string()),
        worker_id: Some(worker.clone()),
        started_at: d.started.map(|s| s.ts.clone()),
        ended_at: Some(ended_at),
        steps: None,
        charge_ids: vec![charge_id.clone()],
        usage: known.then(|| charged.usage.clone()),
        usage_known: Some(known),
        cost_estimate: cost,
        exit_reason: Some(exit_reason.into()),
        status: Some(head.status.clone()),
        blocked_by: Some(head.blocked_by.clone()),
        recorded_by: Some("engine".into()),
        ..AttemptRecord::default()
    };
    let _lock = state_lock(&run.root)?;
    let written = read_attempts(&run.paths)?
        .iter()
        .any(|a| a.dispatch.as_deref() == Some(did) && a.recorded_by.as_deref() == Some("engine"));
    if !written {
        append_attempt(&run.paths, &attempt)?;
    }
    let log = Log::read(&run.paths)?;
    if let Some(raw) = log.dispatch(Some(did)).and_then(|again| again.result_raw) {
        return Ok(RecordOutput::Existing(raw.clone()));
    }
    let (written, _) = append_event(&run.paths, event(vec![charge_id], interrupted))?;
    Ok(RecordOutput::Event(Box::new(written)))
}

/// A Claude worker's model and effort in its attempt record, the route's as requested
/// (`req["model"] if req["vendor"] == "claude" else None`, and `req["effort"] if model`): a
/// Codex proxy has none of its own, and a route's `null` stays `null`.
fn attempt_route(d: &Dispatch) -> (Option<PyStr>, Option<PyStr>) {
    if d.vendor() != "claude" {
        return (None, None);
    }
    let model = d.req.model.clone().map(PyStr::from);
    let effort = model
        .as_ref()
        .filter(|m| !m.is_empty())
        .and_then(|_| d.req.effort.clone().map(PyStr::from));
    (model, effort)
}

/// The commit a branch is at.
fn head_sha(run: &Run, branch: &PyStr) -> Result<String> {
    head(&run.git()?, &branch_ref(branch)?)
}

/// `dispatch.commit_failed`: the worker left changes the runner could not commit.
fn commit_failed(result: &DispatchResult) -> bool {
    if result.committed.as_deref().is_some_and(|c| !c.is_empty()) || !result.changes {
        return false;
    }
    let reason = |r: &Option<PyStr>| r.as_ref().is_some_and(|t| !t.is_empty());
    reason(&result.commit_error) || reason(&result.commit_skipped)
}

/// What a Claude handback recorded on the result, a live one's or the one recovery makes for a
/// dispatch that reported: leadhand's commit of the work, or why the handback blocked or
/// failed. Neither when nothing was committed and nothing went wrong.
#[derive(Default)]
struct ClaudeCommit {
    committed: Option<String>,
    commit_error: Option<PyStr>,
    /// The gitlinks the commit left out, when there are some (R45), as the runner's result
    /// names them.
    gitlinks_skipped: Option<Vec<PyStr>>,
    /// The gaps that blocked it, at its handback or in recovery (D19).
    gaps: Option<Vec<events::GapRecord>>,
    /// Each path of the worker's own commits or staged index, kept at its handback (G5), that
    /// leadhand's commit didn't take (`handback::kept_only`), when there are some.
    kept_only: Option<Vec<PyStr>>,
}

impl ClaudeCommit {
    /// Takes what the handback came to, in a run of `mode`: a handback that blocks, or fails
    /// once its worker is accounted for, makes the result BLOCKED (environment), naming why.
    fn took(&mut self, made: Result<Handback>, mode: GuardMode, head: &mut Head) {
        match made {
            Ok(Handback::Committed(sha, gitlinks)) => {
                self.committed = Some(sha);
                self.gitlinks_skipped = (!gitlinks.is_empty()).then_some(gitlinks);
            }
            Ok(Handback::NoChange | Handback::Void(_)) => {}
            Ok(Handback::Blocked(gaps)) => {
                head.block(UNACCOUNTED_SOURCE);
                self.commit_error = Some(unaccounted(&gaps, mode));
                self.gaps = Some(gap_records(&gaps, mode));
            }
            Err(e) => {
                head.block("leadhand commit");
                self.commit_error = Some(PyStr::from(e.message));
            }
        }
    }
}

/// The `commit_error` of a Claude dispatch blocked because not every process its worker could
/// have left writing is accounted for, at its handback or in recovery: the gaps, named.
fn unaccounted(gaps: &[Gap], mode: GuardMode) -> PyStr {
    let mut why = PyStr::from(
        "leadhand could not account for every process its worker could have left writing: ",
    );
    why.push_str(&described(gaps, mode).join("; "));
    why.push_str("; nothing was staged or committed");
    why
}

/// The `result_recorded` event, in the Python's field order.
#[allow(clippy::too_many_arguments)]
fn result_event(
    d: &Dispatch,
    worker: &PyStr,
    tip: Option<String>,
    codex: Option<&DispatchResult>,
    files: PyMap<PyStr>,
    stopped: bool,
    charge_ids: Vec<PyStr>,
    reconciled: bool,
    head: &Head,
    skipped: &[PyStr],
    partial: &Partial,
    commit: &ClaudeCommit,
) -> Event {
    let flag = |on: bool| on.then_some(Some(true));
    let mut e = events::ResultRecorded {
        dispatch_id: Some(d.id().to_string()),
        card: d.req.card.clone(),
        attempt: d.req.attempt,
        dispatch_kind: d.req.dispatch_kind.clone(),
        worker_id: Some(worker.clone()),
        tip,
        session_id: codex.and_then(|c| c.session_id.clone()).map(PyStr::from),
        files: Some(files),
        stopped: Some(stopped),
        charge_ids: Some(charge_ids),
        reconciled: flag(reconciled),
        status: Some(head.status.clone()),
        blocked_by: Some(head.blocked_by.clone()),
        head: Some(head.head.clone()),
        verdict: head.verdict.clone(),
        result: head.result.clone(),
        source: Some(head.source.to_string()),
        raw_kept: Some(head.raw_kept),
        interrupted: flag(head.interrupted),
        cross_checked: flag(head.cross_checked),
        files_skipped: (!skipped.is_empty()).then(|| Some(skipped.to_vec())),
        // R42's fields, as `_commit_partial` returns them.
        partial_commit: partial.commit.clone().map(Some),
        partial_commit_error: partial.error.clone().map(Some),
        partial_gitlinks_skipped: (!partial.gitlinks.is_empty())
            .then(|| Some(partial.gitlinks.clone())),
        ..events::ResultRecorded::default()
    };
    // A Codex route's result carries the runner's commit outcome (`dsp.load_commit`: each
    // field `null` when `result.json` lacks it); `gitlinks_skipped` only when there are some.
    if d.vendor() == "codex" {
        e.committed = Some(codex.and_then(|c| c.committed.clone()));
        e.commit_error = Some(codex.and_then(|c| c.commit_error.clone()));
        e.commit_skipped = Some(codex.and_then(|c| c.commit_skipped.clone()));
        e.gitlinks_skipped = codex
            .and_then(|c| c.gitlinks_skipped.clone())
            .filter(|g| !g.is_empty())
            .map(Some);
    } else {
        // A Claude worker's: leadhand's commit of its work, or why there is none.
        e.committed = commit.committed.clone().map(Some);
        e.commit_error = commit.commit_error.clone().map(Some);
        e.gitlinks_skipped = commit.gitlinks_skipped.clone().map(Some);
        e.gaps = commit.gaps.clone().map(Some);
        e.kept_only = commit.kept_only.clone().map(Some);
    }
    Event::ResultRecorded(e)
}

/// `record ruling`: the supervisor's answer to a worker's question (`_record_ruling`).
fn record_ruling(run: &Run, f: &RecordFields) -> Result<RecordOutput> {
    let log = Log::read(&run.paths)?;
    not_ended(&log)?;
    let cards = log.cards(&run.numbers());
    let c = named_card(&cards, f.card)?;
    let d = log.dispatch(Some(c.dispatch_id.as_deref().unwrap_or_default()));
    let asked = d.filter(|d| asked_question(c, d));
    let Some(d) = asked else {
        return Err(Error::msg(format!(
            "card {} has no question waiting for a ruling",
            c.number
        )));
    };
    if has_ruling(&log, d.id()) {
        return Err(Error::msg(format!(
            "the question from {} already has a ruling",
            d.id()
        )));
    }
    let text = f.text.as_ref().map(strip_pystr).unwrap_or_default();
    if text.is_empty() {
        return Err(Error::msg("a ruling needs text"));
    }
    let (event, _) = append_event(
        &run.paths,
        Event::Ruling(events::Ruling {
            card: Some(CardRef::Number(c.number.into())),
            dispatch_id: Some(d.id().to_string()),
            text: Some(text),
            ..events::Ruling::default()
        }),
    )?;
    Ok(RecordOutput::Event(Box::new(event)))
}

/// Whether the card's current dispatch is an implementer's that asked a question.
fn asked_question(c: &CardState, d: &Dispatch) -> bool {
    c.state == CardStage::Reported
        && IMPLEMENTER_KINDS.contains(&d.kind())
        && d.result
            .is_some_and(|r| r.status.as_deref() == Some("QUESTION"))
}

fn has_ruling(log: &Log, dispatch_id: &str) -> bool {
    log.events
        .iter()
        .any(|e| matches!(e, Event::Ruling(r) if r.dispatch_id.as_deref() == Some(dispatch_id)))
}

/// `record park`: the card set aside (`_record_park`). A card parked on its worker's question
/// waits on the operator's decision (R44).
fn record_park(run: &Run, f: &RecordFields) -> Result<RecordOutput> {
    let log = Log::read(&run.paths)?;
    not_ended(&log)?;
    let cards = log.cards(&run.numbers());
    let c = named_card(&cards, f.card)?;
    if matches!(c.state, CardStage::Accepted | CardStage::Parked) {
        return Err(Error::msg(format!(
            "card {} is already {}",
            c.number,
            c.state.as_str()
        )));
    }
    let reason = f.reason.as_ref().map(strip_pystr).unwrap_or_default();
    if reason.is_empty() {
        return Err(Error::msg("parking a card needs a reason"));
    }
    let d = log.dispatch(Some(c.dispatch_id.as_deref().unwrap_or_default()));
    let decision = d.is_some_and(|d| asked_question(c, &d) && !has_ruling(&log, d.id()));
    let (event, _) = append_event(
        &run.paths,
        Event::Parked(events::Parked {
            card: Some(CardRef::Number(c.number.into())),
            reason: Some(reason),
            decision: decision.then_some(Some(true)),
            ..events::Parked::default()
        }),
    )?;
    Ok(RecordOutput::Event(Box::new(event)))
}

/// `record diff-check`: whether a test-only fix's diff is acceptable (`_record_diff_check`).
fn record_diff_check(run: &Run, f: &RecordFields) -> Result<RecordOutput> {
    let log = Log::read(&run.paths)?;
    not_ended(&log)?;
    let cards = log.cards(&run.numbers());
    let c = named_card(&cards, f.card)?;
    let d = log.dispatch(Some(c.dispatch_id.as_deref().unwrap_or_default()));
    let pending = d.filter(|d| {
        c.state == CardStage::Reported
            && IMPLEMENTER_KINDS.contains(&d.kind())
            && d.result
                .is_some_and(|r| r.status.as_deref() == Some("READY"))
            && log
                .fix_round(c.number, d.attempt(), Some(d.seq()))
                .is_some()
            && run
                .card_dir(d.req.card.as_ref(), d.id())
                .join("fix.diff")
                .exists()
    });
    let Some(d) = pending else {
        return Err(Error::msg(format!(
            "card {} has no diff check waiting",
            c.number
        )));
    };
    let checked = log
        .events
        .iter()
        .any(|e| matches!(e, Event::DiffChecked(k) if k.dispatch_id.as_deref() == Some(d.id())));
    if checked {
        return Err(Error::msg(format!(
            "the diff of {} was already checked",
            d.id()
        )));
    }
    let (event, _) = append_event(
        &run.paths,
        Event::DiffChecked(events::DiffChecked {
            card: Some(CardRef::Number(c.number.into())),
            dispatch_id: Some(d.id().to_string()),
            ok: Some(f.ok.unwrap_or(false)),
            note: Some(strip_pystr(&f.note)),
            ..events::DiffChecked::default()
        }),
    )?;
    Ok(RecordOutput::Event(Box::new(event)))
}

/// Stops the dispatch's runner, and Codex with its tool processes, and finalizes
/// `result.json` (`_cancel_codex`). When the proxy never ran the command, the request is
/// written first, so a late run of the same command finds the cancelled result instead of
/// starting Codex.
pub(crate) fn cancel_codex(
    run: &Run,
    cards: &BTreeMap<u32, CardState>,
    d: &Dispatch,
) -> Result<DispatchResult> {
    // The work branch's own errors are the engine's, as the Python's `_work_branch` raises
    // outside the dispatcher's.
    let branch = work_branch(run, cards, d)?;
    let stopped = || -> Result<DispatchResult> {
        let req = d.req;
        let path = |p: &Option<PyStr>| -> Result<PathBuf> {
            Ok(PathBuf::from(p.clone().unwrap_or_default().to_os()?))
        };
        let worker = Worker {
            card: req.card.as_ref().and_then(CardRef::number),
            attempt: req.attempt.unwrap_or_default(),
            role: d.role().to_string(),
            model: req.model.clone().unwrap_or_default().into(),
            effort: req.effort.clone().unwrap_or_default().into(),
            brief: path(&req.brief)?,
            report: path(&req.report)?,
            cwd: run.ws.clone(),
            resume: req.resume_session.clone(),
            kind: req.dispatch_kind.clone(),
            branch: Some(branch),
        };
        let request = request_for(&run.root, d.id(), worker)?;
        let wd = write_dispatch_request(&request)?;
        cancel(&wd, crate::dispatch::cancel::CANCEL_TIMEOUT)
    };
    stopped().map_err(|e| {
        Error::msg(format!(
            "could not stop Codex dispatch {}: {}",
            d.id(),
            e.message
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::fixture::Fixture;

    const DECK: &str = "# Deck: Demo deck\nSource: docs/plan.md\nBase: main @ BASE\n\
        Branch: leadhand/demo\nBuild: true\nTest: true\n\n\
        ## Card 1: Card number 1\n- Role: implementer\n- Hard: no\n- Risk: low\n\
        - Depends on: none\n- Allowed paths: src/, tests/\n\
        - Done when: the card's file exists and the tests pass\n- Stop if: the design has to change\n";

    /// A run directory whose card 1 has a started review, `c1-a1-review-1`, with the
    /// configuration snapshotted from an empty user file: its workspace `ws` a worktree of the
    /// fixture repository, or with `in_place` the repository's checkout itself. The run folder
    /// and the review's scratch folder.
    fn started_review(f: &Fixture, in_place: bool) -> (PathBuf, PathBuf) {
        started_review_with(f, |repo| {
            if in_place {
                repo.to_path_buf()
            } else {
                f.root().join("work space")
            }
        })
    }

    /// As `started_review`, the workspace at `ws(repo)`: a worktree added there on the run
    /// branch, unless it is the repository's checkout itself.
    fn started_review_with(f: &Fixture, ws: impl FnOnce(&Path) -> PathBuf) -> (PathBuf, PathBuf) {
        let repo = f.make_repo("repo");
        let ws = ws(&repo);
        if ws != repo {
            let ws_arg = ws.to_str().unwrap();
            f.git(
                &repo,
                &["worktree", "add", "-q", "-b", "leadhand/demo", ws_arg],
            );
        }
        let base = f.git(&repo, &["rev-parse", "HEAD"]);
        let root = f.root().join("docs dir/runs/2026-11-14-demo-deck");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("deck.md"), DECK.replace("BASE", &base)).unwrap();
        let user = f.root().join("user.toml");
        std::fs::write(&user, "").unwrap();
        let config = crate::config::load_config_from(&repo, &user).unwrap();
        crate::store::write_json_atomic(
            &root.join(crate::config::SNAPSHOT),
            &crate::config::ConfigSnapshot(&config),
        )
        .unwrap();
        let meta = serde_json::json!({
            "run_id": "abc123abc123", "repo": repo, "deck_source": root.join("deck.md"),
            "deck_digest": "0", "base_ref": "main", "base_sha": base, "branch": "leadhand/demo",
            "branch_requested": "leadhand/demo", "workspace": ws, "slug": "demo-deck",
            "created_at": "2026-11-14T00:00:00.000Z", "supervisor_sessions": [],
        });
        std::fs::write(root.join("run.json"), meta.to_string()).unwrap();
        crate::git::fixture::record_tree(&root, &ws).unwrap();
        let scratch = ws.join(".leadhand/1/c1-a1-review-1");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("brief.md"), "# Brief\n").unwrap();
        let paths = crate::state::run_paths(&root);
        let request = format!(
            r#"{{"seq":1,"ts":"t","kind":"card_cut","card":1,"branch":"leadhand/demo--card-1","base":"{base}"}}
{{"seq":2,"ts":"t","kind":"dispatch_requested","dispatch_id":"c1-a1-review-1","card":1,"attempt":1,"dispatch_kind":"review","role":"reviewer","vendor":"claude","model":"sonnet","effort":"medium","brief":"{b}","report":"{r}","extra":{{}},"notes":"","resumes":null,"resume_worker":null,"resume_session":null,"minutes":60}}
{{"seq":3,"ts":"t","kind":"worker_started","dispatch_id":"c1-a1-review-1","worker_id":"agent0001","card":1,"deadline":"2099-01-01T00:00:00Z","session":null}}
"#,
            b = scratch.join("brief.md").display(),
            r = scratch.join("report.md").display()
        );
        std::fs::write(&paths.events, request).unwrap();
        (root, scratch)
    }

    // S2-R32: the Python's `KeyError` on a crafted head escapes `record` after the report is
    // copied and before the charge, the attempt and `result_recorded`; every retry fails again,
    // because the copy persists.
    #[test]
    fn crafted_report_head_fails_record_as_the_python_does() {
        let f = Fixture::new();
        let (root, scratch) = started_review(&f, false);
        std::fs::write(scratch.join("report.md"), "re\u{17f}ult: pass\n").unwrap();
        let fields = RecordFields {
            dispatch: Some("c1-a1-review-1".into()),
            worker: Some("agent0001".into()),
            reply: Some("Verdict: clean".into()),
            ..RecordFields::default()
        };
        let paths = crate::state::run_paths(&root);
        let copy = root.join("cards/1/c1-a1-review-1/report.md");
        // `record`'s body, without its status.json checkpoint (which reads the Codex meter
        // from the operator's home): the charge, which reads Claude's transcripts there, is
        // never reached.
        for _ in 0..2 {
            let run = Run::load(&root).unwrap();
            let e = record_result(&run, &fields).unwrap_err();
            assert_eq!(
                (e.message.as_str(), e.exit),
                ("KeyError: 'Re\u{17f}ult'", 1)
            );
            assert_eq!(
                std::fs::read_to_string(&copy).unwrap(),
                "re\u{17f}ult: pass\n"
            );
            assert!(root.join("cards/1/c1-a1-review-1/reply.md").is_file());
            assert!(!paths.charges.exists());
            assert!(!paths.attempts.exists());
            let log = Log::read(&paths).unwrap();
            assert!(
                log.dispatch(Some("c1-a1-review-1"))
                    .unwrap()
                    .result
                    .is_none()
            );
        }
    }

    // S2-R44: `record result` refuses an in-place run as `run` does (S2-R41), with the same
    // text, before it reads the workspace: nothing is copied, charged or recorded.
    #[test]
    fn record_result_refuses_an_in_place_run() {
        let f = Fixture::new();
        let (root, scratch) = started_review(&f, true);
        std::fs::write(scratch.join("report.md"), "Verdict: clean\n").unwrap();
        let repo = f.root().join("repo");
        let fields = RecordFields {
            dispatch: Some("c1-a1-review-1".into()),
            worker: Some("agent0001".into()),
            reply: Some("Verdict: clean".into()),
            ..RecordFields::default()
        };
        let run = Run::load(&root).unwrap();
        let e = record_result(&run, &fields).unwrap_err();
        let start = crate::cli::human::command_line(&[
            crate::testing::self_path().into_os_string(),
            "start".into(),
            root.join("deck.md").into_os_string(),
            "--repo".into(),
            repo.clone().into_os_string(),
        ]);
        let mut want = format!(
            "error: not supported in this version: run.worktree = false (this run works in the \
             checkout {} itself); start a new run of the deck, which works in a worktree, with:\n",
            repo.display()
        )
        .into_bytes();
        want.extend_from_slice(start.as_encoded_bytes());
        want.push(b'\n');
        assert_eq!(e.printed.as_deref(), Some(&want[..]));
        assert_eq!(e.exit, 1);
        let paths = crate::state::run_paths(&root);
        assert!(!root.join("cards").exists());
        assert!(!paths.charges.exists());
        assert!(!paths.attempts.exists());
        let log = Log::read(&paths).unwrap();
        assert!(
            log.dispatch(Some("c1-a1-review-1"))
                .unwrap()
                .result
                .is_none()
        );
    }

    // S2-R54, bug classes 1 and 4: `record result` refuses a run worktree whose `.git` file is
    // gone (Git there would act on the operator's checkout, which encloses it) before it reads
    // the workspace, naming the folder and Git's top there: nothing is copied, charged or
    // recorded, and the operator's checkout is as it was.
    #[test]
    fn record_result_refuses_a_run_worktree_whose_git_file_is_gone() {
        let f = Fixture::new();
        let (root, scratch) = started_review_with(&f, |repo| repo.join(".worktrees").join("demo"));
        let repo = f.root().join("repo");
        let ws = repo.join(".worktrees").join("demo");
        std::fs::write(repo.join(".git/info/exclude"), ".worktrees/\n").unwrap();
        std::fs::write(scratch.join("report.md"), "Verdict: clean\n").unwrap();
        f.write(&repo, &[("README.md", "the operator's edit\n")]);
        std::fs::remove_file(ws.join(".git")).unwrap();
        let before = f.checkout_state(&repo);
        let fields = RecordFields {
            dispatch: Some("c1-a1-review-1".into()),
            worker: Some("agent0001".into()),
            reply: Some("Verdict: clean".into()),
            ..RecordFields::default()
        };
        let run = Run::load(&root).unwrap();
        let e = record_result(&run, &fields).unwrap_err();
        let restart = crate::cli::human::command_line(&[
            crate::testing::self_path().into_os_string(),
            "start".into(),
            root.join("deck.md").into_os_string(),
            "--repo".into(),
            repo.clone().into_os_string(),
            "--new".into(),
        ]);
        let mut want = format!(
            "error: the run worktree {} is not a worktree top (Git's top there is {}); leadhand \
             will not run Git there. Start a new run of the deck with:\n",
            ws.display(),
            repo.display()
        )
        .into_bytes();
        want.extend_from_slice(restart.as_encoded_bytes());
        want.push(b'\n');
        assert_eq!(
            String::from_utf8_lossy(e.printed.as_deref().unwrap_or_default()),
            String::from_utf8_lossy(&want)
        );
        assert_eq!(e.exit, 1);
        let paths = crate::state::run_paths(&root);
        assert!(!root.join("cards").exists());
        assert!(!paths.charges.exists());
        assert!(!paths.attempts.exists());
        let log = Log::read(&paths).unwrap();
        assert!(
            log.dispatch(Some("c1-a1-review-1"))
                .unwrap()
                .result
                .is_none()
        );
        assert_eq!(f.checkout_state(&repo), before);
    }

    // `req["model"] if req["vendor"] == "claude" else None`, then `req["effort"] if model`.
    #[test]
    fn an_attempt_keeps_the_routes_null_model_and_effort() {
        let route = |vendor: &str, model: &str, effort: &str| {
            let line = format!(
                r#"{{"seq":1,"ts":"t","kind":"dispatch_requested","dispatch_id":"c1-a1-review-1","card":1,"attempt":1,"dispatch_kind":"review","role":"reviewer","vendor":"{vendor}","model":{model},"effort":{effort}}}"#
            );
            let event = crate::state::decode_event(serde_json::from_str(&line).unwrap()).unwrap();
            let log = Log::new(vec![event]);
            let d = log.dispatch(Some("c1-a1-review-1")).unwrap();
            attempt_route(&d)
        };
        let text = |s: &str| Some(PyStr::from(s));
        assert_eq!(
            route("claude", r#""sonnet""#, r#""medium""#),
            (text("sonnet"), text("medium"))
        );
        assert_eq!(route("claude", "null", r#""medium""#), (None, None));
        assert_eq!(route("claude", r#""""#, r#""medium""#), (text(""), None));
        assert_eq!(
            route("claude", r#""sonnet""#, "null"),
            (text("sonnet"), None)
        );
        assert_eq!(route("codex", r#""gpt-6""#, r#""high""#), (None, None));
    }
}
