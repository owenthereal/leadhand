//! `next`'s shell (`engine.next_action`): the I/O around `next::decide`. It loads the run,
//! charges the supervisor's session, then loops step after step, as the Python does: read the
//! log, observe what `decide` needs (`gather`), carry out the decision (`execute`), until a
//! step yields the supervisor's action. The card steps it carries out are here too: cutting a
//! card branch, requesting a dispatch (its guard, its brief, `dispatch_requested`), accepting
//! a card, writing a test-only fix's diff, and recording a Codex runner's result. Integration
//! and violations are `integrate`'s and `violations`', which this calls.
//!
//! Every diff, changed-path list, merge base and ancestry test the engine reads of a run's
//! history comes from the run's copy (`git::copy`, C32), each commit taken into it first: a
//! card's tip before its review, the commit an acceptance records, and any other commit read.
//! A commit that can't be taken whole (`OBJECTS_CHANGED`), or a copy that is missing, ends
//! the run `failed` with that one reason.

use std::ffi::OsStr;
use std::path::Path;
use std::process::ExitCode;

use rustix::process::getpid;
use serde::Serialize;
use serde_json::value::RawValue;

use super::cards::{Dispatch, Log, Run, card_branch, current_session, heads, session_env};
use super::finish::{self, copy_failure};
use super::next::guard::{ProbeState::Due, Records, probe_state, verdict};
use super::next::{Decision, DiffCheck, Ending, Need, Observations, Request, RunState, decide};
use super::protocol::{
    Action, CHECK_KINDS, CheckDiffAction, IMPLEMENTER_KINDS, MAX_STEPS, ProbeAction, REPLY_FILE,
    now, tag,
};
use super::record::{cancel_codex, store_result};
use super::recover::{self, Flag};
use super::report_text::read_text;
use super::violations::{self, copy_check, copy_check_before_check, ensure_clean, find_violation};
use super::{gates, integrate};
use crate::briefs_write::{BriefSpec, remove_scratch_file, write_brief};
use crate::cli::caller::Approved;
use crate::config::{Route, limits_key};
use crate::dispatch::{DispatchResult, ExitReason, load_result};
use crate::error::{Error, Result};
use crate::git::cards::{
    branch_ref, card_branch_name, changed_paths, current_branch, cut_card_branch, diff_text,
    fast_forward, is_ancestor, merge_base, operation, ref_sha, ref_snapshot, refuse_symbolic_at,
};
use crate::git::workspace::head;
use crate::git::{Copy, Git, untracked_files};
use crate::launch::probe::{self as launch_probe, ProbeBasis, read_basis};
use crate::paths::shown_absolute;
use crate::procs;
use crate::pytext::path_text;
use crate::state::events::{self, Opt, given};
use crate::state::{Blocked, CardRef, CardStage, Event, append_event, two_phase, two_phase_resume};
use crate::store::{state_lock, write_file_atomic, write_json_atomic};
use crate::usage::{
    ChargeSource, Source, charge, charged_checkpoint, claude_session_transcript, new_claude_usage,
    projects_dir, read_charges,
};
use crate::wire::{PyMap, PyStr};

/// `leadhand next RUN_DIR`: the supervisor's next action, as one line of ASCII JSON.
/// `approved` is the call, when the run guard approved it (a stamped `next`).
pub fn command(run_dir: &OsStr, approved: Option<&Approved>) -> Result<ExitCode> {
    let action = next_action(Path::new(run_dir), approved)?;
    crate::cli::human::print_or_json("", &action, true)?;
    Ok(ExitCode::SUCCESS)
}

/// Performs every mechanical step that is due, then returns the supervisor's next action
/// (`engine.next_action`). `status.json` is rewritten afterwards, whatever happened.
pub fn next_action(run_dir: &Path, approved: Option<&Approved>) -> Result<Action> {
    let out = next_action_steps(run_dir, approved);
    crate::status::checkpoint(run_dir);
    out
}

/// The refusal of a `next` the run guard didn't approve, in a guarded launch with no verdict
/// yet.
pub const BEFORE_THE_VERDICT: &str = "refused: this launch of the run is guarded and has no \
     verdict yet: its probe is the supervisor's to run and judge, so until then only the \
     supervisor's own next, approved by the run guard, acts";

fn next_action_steps(run_dir: &Path, approved: Option<&Approved>) -> Result<Action> {
    let run = Run::load(run_dir)?;
    // A run started before 0.3.0 records no Git paths: refused before anything asks for its
    // tree or its copy (spec 1.9).
    if let Some(text) = crate::runsel::older_run(&run.meta, &crate::testing::self_path()) {
        return Err(Error::printed(text));
    }
    // Every step acts on the workspace, so an in-place run, or a workspace that is not the
    // run's own worktree (S2-R54), is refused before the first.
    run.check_worktree()?;
    // Before a guarded launch's verdict, a `next` the run guard didn't approve decides
    // nothing (design C): the probe is the supervisor's to run and judge.
    if approved.is_none() && matches!(probe_state(&Log::read(&run.paths)?.events), Due { .. }) {
        return Err(Error::msg(BEFORE_THE_VERDICT));
    }
    let deck_problem = run.deck_problem();
    charge_supervisor(&run)?;
    let session = current_session(&run);
    let installed =
        crate::testing::installed_vendors().unwrap_or_else(crate::route::installed_on_path);
    let mut base = Observations {
        minute_seconds: crate::testing::minute_seconds(),
        installed,
        session,
        deck_problem,
        card_loop_only: crate::testing::card_loop_only(),
        cli: crate::testing::self_path(),
        approved: approved.cloned(),
        ..Observations::default()
    };
    for _ in 0..MAX_STEPS {
        let st = RunState::new(&run, Log::read(&run.paths)?);
        let mut obs = Observations {
            now: now(),
            run_tip: run_tip(&run)?,
            cancel_flag: run.paths.cancel_flag.exists(),
            pause_flag: run.paths.pause_flag.exists(),
            ..base.clone()
        };
        match step(&st, &mut obs) {
            Ok(Some(action)) => return Ok(action),
            // A mismatch makes this step rewrite the replay. Carry only the retry
            // across steps, never the comparison, and neither across calls of `next`.
            Ok(None) => base.replay_retried |= obs.replays_held.values().any(|&held| !held),
            Err(e) => match copy_failure(&e).filter(|_| st.log.ended().is_none()) {
                // A commit that can't be taken into the copy whole, or a missing copy, ends
                // the run failed with that one reason (C32).
                Some(reason) => {
                    let ending = Ending {
                        copy_failure: Some(reason),
                        stop_codex: true,
                        ..Ending::default()
                    };
                    finish::end(&st, &ending)?;
                }
                None => return Err(e),
            },
        }
    }
    Err(Error::msg(format!(
        "no action after {MAX_STEPS} steps; the run state does not settle"
    )))
}

/// One step: what `decide` asks for observed, then its decision carried out; the action to
/// return, if it yields one.
fn step(st: &RunState, obs: &mut Observations) -> Result<Option<Action>> {
    let mut asked = 0;
    let decision = loop {
        match decide(st, obs) {
            Decision::Need(need) if asked < 16 => {
                asked += 1;
                gather(st, obs, need)?;
            }
            Decision::Need(need) => {
                return Err(Error::msg(format!(
                    "the engine asked for {need:?} again; the run state does not settle"
                )));
            }
            d => break d,
        }
    };
    execute(st, obs, decision)
}

/// The run branch's commit, `None` when the workspace or the branch is missing.
fn run_tip(run: &Run) -> Result<Option<String>> {
    if !run.ws.is_dir() {
        return Ok(None);
    }
    ref_sha(&run.git()?, &run.run_ref().to_os()?)
}

/// One observation `decide` asked for. Every diff, changed-path list, merge base and ancestry
/// test is read from the run's copy (C32), each commit taken into it first; a branch of the
/// run's own stands for the commit the run recorded for it (C5, `recorded`).
fn gather(st: &RunState, obs: &mut Observations, need: Need) -> Result<()> {
    let run = st.run;
    match need {
        Need::CodexResult(id) => {
            let result = load_result(&run.root.join("workers").join(&id))?;
            obs.codex_results.insert(id, result);
        }
        Need::Operation => {
            obs.operation = Some(operation(&run.git()?)?.map(str::to_string));
        }
        Need::Changed(a, b) => {
            let copy = holding(run, &[&a, &b])?;
            let paths = changed_paths(copy.git(), &a, &b)?;
            obs.changed.insert((a, b), paths);
        }
        Need::Text(path) => {
            // The name recorded by a previous call can now be a link to another run.
            // Open only our dispatch's copy, keeping the recorded spelling in the action.
            let text = if path.is_empty() {
                None
            } else {
                let d = st
                    .log
                    .dispatches()
                    .find(|d| super::cards::report_copy(d) == path)
                    .ok_or_else(|| Error::msg("no dispatch recorded that report"))?;
                let file = if d
                    .result
                    .and_then(|r| r.files.as_ref())
                    .and_then(|f| f.get(&PyStr::from("report")))
                    == Some(&path)
                {
                    "report.md"
                } else {
                    "reply.md"
                };
                let copy = run.card_dir(d.req.card.as_ref(), d.id()).join(file);
                read_text(&path_text(&copy))?
            };
            obs.texts.insert(path, text);
        }
        Need::Guard(id) => {
            let d = st
                .log
                .dispatch(Some(&id))
                .ok_or_else(|| Error::msg(format!("no dispatch {id} was requested")))?;
            let found = find_violation(run, &st.log, &d)?;
            obs.guards.insert(id, found);
        }
        Need::NeedsIntegration(branch) => {
            // Whether the run tip is not in the card's history (`gitops.needs_integration`).
            let onto = recorded(st, &run.run_ref())?;
            let tip = recorded(st, &branch)?;
            let copy = holding(run, &[&onto, &tip])?;
            let needs = !is_ancestor(copy.git(), OsStr::new(&onto), OsStr::new(&tip))?;
            obs.needs_integration.insert(branch, needs);
        }
        Need::Contains(branch, sha) => {
            // `_contains`: whether the branch's tip has `sha` in its history.
            let tip = recorded(st, &branch)?;
            let copy = holding(run, &[&sha, &tip])?;
            let yes = is_ancestor(copy.git(), OsStr::new(&sha), OsStr::new(&tip))?;
            obs.contains.insert((branch, sha), yes);
        }
        Need::MergeBase(a, b) => {
            let (x, y) = (recorded(st, &a)?, recorded(st, &b)?);
            let copy = holding(run, &[&x, &y])?;
            let base = merge_base(copy.git(), OsStr::new(&x), OsStr::new(&y))?;
            obs.merge_bases.insert((a, b), base);
        }
        Need::Tip(branch) => {
            let tip = head(&run.git()?, &branch_ref(&branch)?)?;
            obs.tips.insert(branch, tip);
        }
        Need::BaseGuard(id) => {
            let d = dispatch_of(st, &id)?;
            let found = violations::base_violation(run, &st.log, &d)?;
            obs.base_guards.insert(id, found);
        }
        Need::Ancestor(name, sha) => {
            let from = recorded(st, &name)?;
            let copy = holding(run, &[&from, &sha])?;
            let yes = is_ancestor(copy.git(), OsStr::new(&from), OsStr::new(&sha))?;
            obs.ancestors.insert((name, sha), yes);
        }
        Need::RefSha(name) => {
            let sha = ref_sha(&run.git()?, &name.to_os()?)?;
            obs.ref_shas.insert(name, sha);
        }
        Need::ReplayHeld(card) => {
            let held = integrate::replay_held(st, card)?;
            obs.replays_held.insert(card, held);
        }
    }
    Ok(())
}

/// The commit `name` stands for (C5): a commit ID is itself; the run branch is the last commit
/// the run accepted, else its base; a card's branch is the tip the run recorded for the card.
/// Only a name the run recorded no commit for is read from its ref.
fn recorded(st: &RunState, name: &PyStr) -> Result<String> {
    if is_commit_id(name.as_wtf8()) {
        return Ok(name.lossy().into_owned());
    }
    if let Some(tip) = recorded_tip(st, name) {
        return Ok(tip);
    }
    let full = if name.starts_with("refs/") {
        name.to_os()?
    } else {
        branch_ref(name)?
    };
    head(&st.run.git()?, &full)
}

/// The tip the run recorded for branch `name`, short or full (C5): for the run branch, the
/// last commit it accepted, else its base; for a card's branch, the tip it recorded for the
/// card, once there is one. `None` for any other branch.
pub(super) fn recorded_tip(st: &RunState, name: &PyStr) -> Option<String> {
    let run = st.run;
    if *name == run.run_ref() || *name == run.branch {
        return Some(accepted_tip(run, &st.log));
    }
    st.cards.values().find_map(|c| {
        let branch = card_branch(run, c);
        (*name == branch || *name == heads(&branch))
            .then(|| c.tip.clone().filter(|t| !t.is_empty()))
            .flatten()
    })
}

/// The tip the run recorded for the run branch (C5): the last commit it accepted, else its
/// base.
fn accepted_tip(run: &Run, log: &Log) -> String {
    let accepted = log.events.iter().rev().find_map(|e| match e {
        Event::Accepted(a) => a.sha.clone().filter(|s| !s.is_empty()),
        _ => None,
    });
    accepted.unwrap_or_else(|| run.base_sha.clone())
}

/// A full object ID: 40 or 64 lowercase hex digits.
fn is_commit_id(text: &[u8]) -> bool {
    matches!(text.len(), 40 | 64) && text.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The run's copy, once it holds each of `commits` (C32): one it doesn't hold yet is taken
/// from the shared store first. A commit that can't be taken whole is `OBJECTS_CHANGED`; a run
/// with no copy fails with `COPY_MISSING`, never falling back to the shared store.
pub(super) fn holding<S: AsRef<str>>(run: &Run, commits: &[S]) -> Result<Copy> {
    let copy = run.copy()?;
    for sha in commits {
        if !copy.has(sha.as_ref()) {
            copy.take(sha.as_ref())?;
        }
    }
    Ok(copy)
}

/// The commits a check's brief names, taken before it is dispatched (C32): both ends of its
/// `diff_range`, and a verify's `tip`.
pub(super) fn checked_commits(extra: &PyMap<Option<PyStr>>) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["diff_range", "tip"] {
        let Some(Some(value)) = extra.get(&PyStr::from(key)) else {
            continue;
        };
        for part in value.lossy().split("..") {
            if is_commit_id(part.as_bytes()) {
                out.push(part.to_string());
            }
        }
    }
    out
}

/// Carries out one decision; the action to return, if it yields one.
fn execute(st: &RunState, obs: &Observations, decision: Decision) -> Result<Option<Action>> {
    let run = st.run;
    match decision {
        Decision::Act(action) => Ok(Some(action)),
        Decision::Cut(card) => cut_card(st, card).map(|()| None),
        Decision::Request(r) => request_dispatch(st, &r).map(|()| None),
        Decision::Append(event) => append_event(&run.paths, *event).map(|_| None),
        Decision::Accept { card, target } => accept(run, card, target).map(|()| None),
        Decision::FinishAccept { card, target } => finish_accept(run, card, target).map(|()| None),
        Decision::CheckDiff(check) => write_diff_check(st, &check).map(Some),
        Decision::StoreCodex { dispatch_id, then } => {
            let d = dispatch_of(st, &dispatch_id)?;
            let result = obs
                .codex_results
                .get(&dispatch_id)
                .cloned()
                .flatten()
                .ok_or_else(|| Error::msg(format!("no result for {dispatch_id}")))?;
            store_codex(st, &d, &result)?;
            Ok(then)
        }
        Decision::StopCodex { dispatch_id, then } => {
            let d = dispatch_of(st, &dispatch_id)?;
            let result = cancel_codex(run, &st.cards, &d)?;
            store_codex(st, &d, &result)?;
            Ok(then)
        }
        Decision::StoreInterrupted {
            dispatch_id,
            charge,
        } => {
            let d = dispatch_of(st, &dispatch_id)?;
            let worker = d
                .started
                .and_then(|s| s.worker_id.clone())
                .unwrap_or_default();
            store_result(
                run,
                &d,
                &worker,
                &PyStr::default(),
                false,
                true,
                charge,
                None,
            )?;
            Ok(None)
        }
        Decision::Reconcile => recover::reconcile_run(st).map(|_| None),
        Decision::RecordCancel => recover::record_flag(st, Flag::Cancel).map(|()| None),
        Decision::RecordPause => recover::record_flag(st, Flag::Pause).map(|()| None),
        Decision::Cancel { codex, then } => {
            for id in &codex {
                cancel_codex(run, &st.cards, &dispatch_of(st, id)?)?;
            }
            execute(st, obs, *then)
        }
        Decision::Void { dispatch_id, found } => {
            violations::void(run, &dispatch_id, found.map(|f| *f)).map(|()| None)
        }
        Decision::LeftOperation {
            dispatch_id,
            branch,
        } => {
            let why = PyStr::from(format!("{dispatch_id} left an operation in progress"));
            ensure_clean(run, &branch, &why, Some(&dispatch_id), true, false).map(|_| None)
        }
        Decision::FinishLeftovers => {
            violations::finish_leftovers(run, &st.log.pending_leftovers()).map(|()| None)
        }
        Decision::Integrate { card } => {
            // The run tip and the card's tip the run recorded (C5), as `NeedsIntegration` read
            // them.
            let c = st
                .cards
                .get(&card)
                .ok_or_else(|| Error::msg(format!("KeyError: {card}")))?;
            let onto = recorded(st, &run.run_ref())?;
            let tip = recorded(st, &card_branch(run, c))?;
            integrate::integrate(run, card, &onto, &tip).map(|()| None)
        }
        Decision::Rebase { card } => integrate::rebase_again(run, card).map(|()| None),
        Decision::RecordIntegration { card } => {
            integrate::record_integration(st, card).map(|()| None)
        }
        Decision::WriteReplay { card } => integrate::write_replay(st, card).map(|()| None),
        Decision::ReplayAgain { card } => integrate::write_replay_again(st, card).map(|()| None),
        Decision::CommitIntegration { card } => {
            integrate::commit_acknowledged(run, card).map(|()| None)
        }
        Decision::End(ending) => {
            if ending.cancelled {
                // The earlier sessions ended with the crash or the cancel: charged before the
                // outcome (`_cancel_step`).
                recover::charge_earlier_sessions(run)?;
            }
            finish::end(st, &ending).map(|()| None)
        }
        Decision::WrapUp => finish::wrap_up(run).map(Some),
        Decision::RunRequest(r) => gates::request_run(st, &r).map(|()| None),
        Decision::CutFinal { wave, head } => gates::cut_final(st, wave, &head).map(|()| None),
        Decision::RecutFinal { dispatch_id } => gates::recut_final(st, &dispatch_id).map(|()| None),
        Decision::RecordGate(event) => gates::record_gate(run, *event).map(|()| None),
        Decision::AcceptFix {
            dispatch_id,
            wave,
            target,
            started,
        } => gates::accept_fix(run, &dispatch_id, wave, &target, started).map(|()| None),
        Decision::IssueProbe { launch } => issue_probe(st, obs, &launch),
        Decision::JudgeProbe { launch } => judge_probe(st, obs, &launch).map(|()| None),
        Decision::Fail(e) => Err(e),
        Decision::Need(need) => Err(Error::msg(format!("unanswered: {need:?}"))),
    }
}

/// The approved call that issues or judges the probe of launch `launch`: refused when there is
/// none, or when it is another launch's.
fn approved_for<'o>(obs: &'o Observations, launch: &str) -> Result<&'o Approved> {
    match &obs.approved {
        Some(a) if a.launch == launch => Ok(a),
        Some(a) => Err(Error::msg(format!(
            "refused: this call was approved for the launch {}, and the run's latest launch is \
             {launch}",
            a.launch
        ))),
        None => Err(Error::msg(BEFORE_THE_VERDICT)),
    }
}

/// Ends the run blocked (environment), each of `why` a reason (design C).
fn end_blocked_by(st: &RunState, why: Vec<String>) -> Result<()> {
    let ending = Ending {
        blocked: Some(Blocked::Environment),
        why: why.iter().map(|w| PyStr::from(w.as_str())).collect(),
        ..Ending::default()
    };
    finish::end(st, &ending)
}

/// The launch's probe record, when it is launch `launch`'s; else why it can't be used.
fn basis_of(st: &RunState, launch: &str) -> std::result::Result<ProbeBasis, String> {
    match read_basis(&st.run.paths) {
        Ok(Some(basis)) if basis.launch == launch => Ok(basis),
        Ok(Some(basis)) => Err(format!(
            "the launch probe: its record is of the launch {}, not this one ({launch})",
            basis.launch
        )),
        Ok(None) => Err(format!(
            "the launch probe: this launch recorded none ({} is missing)",
            shown_absolute(&st.run.paths.guard_probe_basis).display()
        )),
        Err(e) => Err(format!(
            "the launch probe: its record can't be read: {}",
            e.message
        )),
    }
}

/// Issues launch `launch`'s probe (design C, S1-R47): `probe_issued`, then the `probe` action
/// with the command the launch recorded. A launch whose record can't be used ends the run
/// blocked (environment), naming why.
fn issue_probe(st: &RunState, obs: &Observations, launch: &str) -> Result<Option<Action>> {
    approved_for(obs, launch)?;
    let basis = match basis_of(st, launch) {
        Ok(basis) => basis,
        Err(why) => return end_blocked_by(st, vec![why]).map(|()| None),
    };
    append_event(
        &st.run.paths,
        Event::ProbeIssued(events::ProbeIssued {
            launch: Some(launch.to_string()),
            ..events::ProbeIssued::default()
        }),
    )?;
    Ok(Some(Action::Probe(ProbeAction {
        action: tag::Probe,
        command: basis.command,
    })))
}

/// Judges launch `launch`'s probe (design C): the judge's own marker in the sandbox-only
/// control first, then what the launch, the hook and the launcher recorded
/// (`next::guard::verdict`); `guard_checked` when it passes, else the run's end, blocked
/// (environment), naming every reason. A record that can't be read is a reason, never no
/// record. Then what the probe left of this launch's is removed (ruling 9).
fn judge_probe(st: &RunState, obs: &Observations, launch: &str) -> Result<()> {
    let approved = approved_for(obs, launch)?;
    let paths = &st.run.paths;
    let basis = match basis_of(st, launch) {
        Ok(basis) => basis,
        Err(why) => return end_blocked_by(st, vec![why]),
    };
    let judge_wrote = match basis.root() {
        Ok(Some(root)) => {
            launch_probe::mark(&root.join("control"), launch_probe::JUDGE_MARK, launch)
        }
        // The verdict names the folders' absence, or why they can't be read.
        Ok(None) | Err(_) => Ok(()),
    };
    let mut unreadable = Vec::new();
    let mut read = |path: &Path| match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            unreadable.push(format!(
                "the launch probe: {} can't be read: {e}",
                shown_absolute(path).display()
            ));
            None
        }
    };
    let call = read(&paths.guard_probe_call);
    let output = read(&paths.guard_probe);
    let recorded = match crate::quiesce::coverage::folders_of(paths, launch) {
        Ok(folders) => folders.map(|f| f.root().to_path_buf()),
        Err(e) => {
            unreadable.push(format!(
                "the launch probe: the record of its folders can't be read: {}",
                e.message
            ));
            None
        }
    };
    let unproven = launch_probe::read_unproven(paths, launch).unwrap_or_else(|e| {
        unreadable.push(format!(
            "the launch probe: why the launcher could not prove its call can't be read: {}",
            e.message
        ));
        None
    });
    let verdict = if unreadable.is_empty() {
        verdict(&Records {
            launch,
            session: &approved.session_id,
            basis: &basis,
            call: call.as_deref(),
            output: output.as_deref(),
            recorded_root: recorded.as_deref(),
            unproven: unproven.as_deref(),
            judge_wrote,
        })
    } else {
        Err(unreadable.iter().map(|w| PyStr::from(w.as_str())).collect())
    };
    launch_probe::clean(&basis);
    match verdict {
        Ok(targets) => append_event(
            paths,
            Event::GuardChecked(events::GuardChecked {
                launch: Some(launch.to_string()),
                targets: Some(targets),
                ..events::GuardChecked::default()
            }),
        )
        .map(drop),
        Err(why) => finish::end(
            st,
            &Ending {
                blocked: Some(Blocked::Environment),
                why,
                ..Ending::default()
            },
        ),
    }
}

/// Ends the run in `run_dir` blocked (environment) with the reason `why`, then wraps it up, as
/// a `next` that blocks does: for a launcher whose launch can't go on before its session
/// starts (design C's control, ruling 2). Returns the `done` action.
pub fn end_blocked(run_dir: &Path, why: &str) -> Result<Action> {
    let run = Run::load(run_dir)?;
    let st = RunState::new(&run, Log::read(&run.paths)?);
    end_blocked_by(&st, vec![why.to_string()])?;
    let done = finish::wrap_up(&run);
    crate::status::checkpoint(run_dir);
    done
}

fn dispatch_of<'l>(st: &'l RunState, id: &str) -> Result<Dispatch<'l>> {
    st.log
        .dispatch(Some(id))
        .ok_or_else(|| Error::msg(format!("no dispatch {id} was requested")))
}

// --------------------------------------------------------------------------
// The card steps

/// Records a Codex runner's result (`_store_result` with the runner's reply lines).
fn store_codex(st: &RunState, d: &Dispatch, result: &DispatchResult) -> Result<()> {
    let started = d
        .started
        .ok_or_else(|| Error::msg(format!("dispatch {} has no started worker", d.id())))?;
    let worker = started.worker_id.clone().unwrap_or_default();
    let reply = PyStr::from(crate::dispatch::cmd::reply_lines(result).join("\n"));
    let reconciled = given(&started.reconciled).copied().unwrap_or(false);
    store_result(
        st.run,
        d,
        &worker,
        &reply,
        result.exit_reason == ExitReason::Cancelled,
        false,
        !reconciled,
        None,
    )?;
    Ok(())
}

/// Refuses to touch the workspace for `card` (`None`: for the run) while another card's
/// worker, or for a card a run-level worker, may be using it (`_no_open_dispatch`).
pub(super) fn no_open_dispatch(st: &RunState, card: Option<u32>) -> Result<()> {
    let shown = card.map_or_else(|| "None".to_string(), |c| c.to_string());
    for d in st.log.dispatches() {
        if d.result.is_some() {
            continue;
        }
        match &d.req.card {
            Some(CardRef::Number(other)) if card.is_none_or(|c| *other != i64::from(c)) => {
                let open = u32::try_from(*other)
                    .ok()
                    .and_then(|o| st.cards.get(&o))
                    .is_some_and(|c| {
                        !matches!(c.state, CardStage::Parked | CardStage::Accepted)
                            && c.dispatch_id.as_deref() == Some(d.id())
                    });
                if open {
                    return Err(Error::msg(format!(
                        "card {other} has dispatch {} open; card {shown} must wait for it",
                        d.id()
                    )));
                }
            }
            None if card.is_some() => {
                return Err(Error::msg(format!(
                    "the run's dispatch {} is open; card {shown} must wait for it",
                    d.id()
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Puts the workspace on `branch` (the card's, or for the run the run or final branch) when
/// HEAD is on another one (`_check_out`): never while another card has a dispatch open;
/// leftovers in the way are kept and cleared first (R30). Never creates the branch, and never
/// checks out one that is a symbolic ref: that is an error naming it (S1-R94), with the command
/// that makes it a branch again at the tip the run recorded for it, where there is one
/// (S1-R99).
pub(super) fn check_out(st: &RunState, card: Option<u32>, branch: &PyStr) -> Result<()> {
    let git = st.run.git()?;
    let current = current_branch(&git)?;
    if current.as_ref() == Some(branch) {
        return Ok(());
    }
    no_open_dispatch(st, card)?;
    let mut why = PyStr::from("before switching to ");
    why.push(branch);
    ensure_clean(
        st.run,
        current.as_ref().unwrap_or(branch),
        &why,
        None,
        false,
        true,
    )?;
    if current_branch(&git)?.as_ref() != Some(branch) {
        // HEAD on a symbolic ref would have later writes through HEAD follow it (S1-R94).
        let tip = recorded_tip(st, branch);
        refuse_symbolic_at(&git, &heads(branch).to_os()?, tip.as_deref())?;
        git.run(&[
            OsStr::new("checkout"),
            OsStr::new("--quiet"),
            &branch.to_os()?,
            OsStr::new("--"),
        ])?;
    }
    Ok(())
}

/// Cuts a pending card's branch from the run tip (`_step`'s pending branch). Leftovers found
/// in the workspace are kept and cleared instead, and the cut is the next step's.
fn cut_card(st: &RunState, n: u32) -> Result<()> {
    let run = st.run;
    no_open_dispatch(st, Some(n))?;
    let git = run.git()?;
    let current = current_branch(&git)?;
    let why = PyStr::from(format!("before cutting card {n}"));
    if ensure_clean(
        run,
        current.as_ref().unwrap_or(&run.branch),
        &why,
        None,
        false,
        true,
    )? {
        return Ok(());
    }
    let name = card_branch_name(&run.branch, &n.to_string());
    let recorded = st
        .log
        .events
        .iter()
        .any(|e| matches!(e, Event::CardCut(c) if c.branch.as_ref() == Some(&name)));
    let (branch, base) = cut_card_branch(&git, &run.branch, &n.to_string(), recorded)?;
    append_event(
        &run.paths,
        Event::CardCut(events::CardCut {
            card: Some(CardRef::Number(n.into())),
            branch: Some(branch),
            base: Some(base),
            ..events::CardCut::default()
        }),
    )?;
    Ok(())
}

/// The guard a dispatch records: what its worker must leave as it found it.
#[derive(Default)]
pub(super) struct Guard {
    pub expected_branch: Opt<PyStr>,
    pub expected_head: Opt<String>,
    pub refs: Opt<PyMap<Option<String>>>,
    pub ref_scope: Opt<Vec<PyStr>>,
    pub start_tip: Opt<String>,
    pub untracked: Opt<Vec<PyStr>>,
    pub continues: Opt<String>,
}

/// What `dispatch_requested` records of a dispatch, beside its guard: a card's, or a
/// run-level one's (`card` `None`, with its `gate` and `wave`).
pub(super) struct NewDispatch<'a> {
    pub dispatch_id: &'a str,
    pub card: Option<u32>,
    pub attempt: i64,
    pub kind: &'a str,
    pub role: &'a str,
    pub route: &'a Route,
    pub extra: &'a PyMap<Option<PyStr>>,
    pub notes: &'a PyStr,
    /// The dispatch whose worker this one resumes.
    pub resume: Option<&'a str>,
    pub gate: Opt<String>,
    pub wave: Opt<i64>,
}

/// Writes the brief and appends `dispatch_requested` (`_request`, `_append_request`).
/// Deterministic: after a crash before the event, the next call computes the same dispatch ID
/// and rewrites the same brief.
fn request_dispatch(st: &RunState, r: &Request) -> Result<()> {
    let run = st.run;
    let c = st.cards.get(&r.card).ok_or_else(|| key_error(r.card))?;
    if CHECK_KINDS.contains(&r.kind.as_str()) {
        // A card's tip is taken before its review (C32).
        holding(run, &checked_commits(&r.extra))?;
    }
    let mut full = PyMap(vec![
        (PyStr::from("base"), Some(PyStr::from(r.base.as_str()))),
        (
            PyStr::from("branch"),
            Some(c.branch.clone().unwrap_or_default()),
        ),
        (
            PyStr::from("test_first"),
            Some(PyStr::from(run.config.run.test_first.as_str())),
        ),
    ]);
    for (k, v) in &r.extra.0 {
        *full.entry(k, || None) = v.clone();
    }
    let mut guard = Guard::default();
    let branch = c.branch.as_ref().filter(|b| !b.is_empty());
    if let Some(branch) = branch {
        check_out(st, Some(r.card), branch)?;
    }
    let git = run.git()?;
    crate::git::stage::refuse_tracked_scratch(&git)?;
    if let Some(branch) = branch {
        let card_ref = branch_ref(branch)?;
        if CHECK_KINDS.contains(&r.kind.as_str()) {
            // Implementer leftovers are preserved and cleared first (R30), so they are not
            // blamed on the check.
            let why = PyStr::from(format!("before {} {}", r.kind, r.dispatch_id));
            ensure_clean(run, branch, &why, None, false, false)?;
            // What the worker must leave as it found it (R14'): the card tip on the card
            // branch, and every ref of the run.
            let expected_head = head(&git, &card_ref)?;
            // H4: the workspace the check is given is that head's checkout.
            crate::testing::run_point("before_card_check_compare");
            copy_check_before_check(run, &run.ws, &expected_head, false, &why)?;
            if r.kind == "verify" {
                let tip = r.extra.get(&PyStr::from("tip")).cloned().flatten();
                if tip.as_ref() != Some(&PyStr::from(expected_head.as_str())) {
                    return Err(Error::msg(format!(
                        "card {}: verify of {} requested, but the card branch is at {expected_head}",
                        r.card,
                        tip.map_or_else(|| "None".to_string(), |t| t.shown())
                    )));
                }
            }
            let snap = ref_snapshot(&git, &run.branch, run.run_id.as_deref().unwrap_or_default())?;
            guard.expected_branch = Some(Some(branch.clone()));
            guard.expected_head = Some(Some(expected_head));
            guard.refs = Some(Some(PyMap(
                snap.0.into_iter().map(|(k, v)| (k, Some(v))).collect(),
            )));
        } else if IMPLEMENTER_KINDS.contains(&r.kind.as_str()) {
            // An implementer-side worker commits on the card branch, but must leave the run
            // branch alone: moving it is a violation (I4).
            let run_ref = run.run_ref();
            let run_tip = head(&git, &run_ref.to_os()?)?;
            guard.refs = Some(Some(PyMap(vec![(run_ref.clone(), Some(run_tip))])));
            guard.ref_scope = Some(Some(vec![run_ref]));
        }
        if IMPLEMENTER_KINDS.contains(&r.kind.as_str()) {
            guard.start_tip = Some(Some(head(&git, &card_ref)?));
            // What is untracked already is not this dispatch's (I3).
            guard.untracked = Some(Some(untracked_files(&git).map_err(Error::from)?));
        }
    }
    if let Some(continues) = &r.continues {
        guard.continues = Some(Some(continues.clone()));
    }
    // An integrate's brief names each conflict of its integration with the files that hold its
    // sides, written into the dispatch's scratch folder here, and each of Git's records (E4).
    let integration = Some(r.kind.as_str())
        .filter(|kind| *kind == "integrate")
        .and_then(|_| r.extra.get(&PyStr::from("integration")).cloned().flatten());
    if let Some(id) = &integration {
        let (conflicts, records) =
            integrate::brief_values(run, r.card, &r.dispatch_id, &id.lossy())?;
        *full.entry(&PyStr::from("conflicts"), || None) = Some(conflicts);
        *full.entry(&PyStr::from("records"), || None) = Some(records);
    }
    let card = run.card(r.card)?;
    let (brief, report) = write_brief(&BriefSpec {
        kind: &r.kind,
        ws: &run.ws,
        git_common: &run.tree(&run.ws)?.common,
        deck: &run.deck,
        card: Some(card),
        attempt: r.attempt,
        dispatch_id: &r.dispatch_id,
        extra: &full,
        notes: &r.notes,
    })?;
    let new = NewDispatch {
        dispatch_id: &r.dispatch_id,
        card: Some(r.card),
        attempt: r.attempt,
        kind: &r.kind,
        role: &r.role,
        route: &r.route,
        extra: &r.extra,
        notes: &r.notes,
        resume: r.resume.as_deref(),
        gate: None,
        wave: None,
    };
    append_request(st, &new, &brief, &report, guard)?;
    if integration.is_some() {
        crate::testing::crash_point("after_integrate_request");
    }
    Ok(())
}

/// Appends `dispatch_requested` for a brief already written (`_append_request`).
pub(super) fn append_request(
    st: &RunState,
    r: &NewDispatch,
    brief: &Path,
    report: &Path,
    guard: Guard,
) -> Result<()> {
    let run = st.run;
    // No worker can have written this dispatch's report yet, nor the supervisor its reply
    // file: one already there is left over from an earlier run that used the same workspace.
    let report_name = report
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for name in [report_name.as_str(), REPLY_FILE] {
        remove_scratch_file(&run.ws, r.card.map(i64::from), r.dispatch_id, name)?;
    }
    // What its handback compares the refs outside the run with (D21).
    violations::snapshot_shared_refs(run, r.dispatch_id)?;
    let resume = r.resume.and_then(|id| st.log.dispatch(Some(id)));
    let (mut resume_worker, mut resume_session) = (None, None);
    if let Some(resume) = &resume {
        if r.route.vendor == "claude" {
            // A Claude worker dies with its supervisor session (P9): one started before the
            // latest relaunch cannot be resumed, so a fresh worker gets the brief instead.
            resume_worker = resume
                .started
                .filter(|_| !st.log.gone(resume))
                .and_then(|s| s.worker_id.clone());
        } else {
            resume_session = resume.result.and_then(|res| res.session_id.clone());
        }
    }
    let key = limits_key(r.role);
    let Some(limits) = run.config.limits_for(key) else {
        return Err(Error::msg(format!(
            "limits.{key}: not configured (role {})",
            r.role
        )));
    };
    append_event(
        &run.paths,
        Event::DispatchRequested(events::DispatchRequested {
            dispatch_id: Some(r.dispatch_id.to_string()),
            card: r.card.map(|c| CardRef::Number(c.into())),
            attempt: Some(r.attempt),
            dispatch_kind: Some(r.kind.to_string()),
            role: Some(r.role.to_string()),
            vendor: Some(r.route.vendor.clone()),
            model: Some(r.route.model.clone()),
            effort: Some(r.route.effort.clone()),
            brief: Some(path_text(brief)),
            report: Some(path_text(report)),
            extra: Some(r.extra.clone()),
            notes: Some(r.notes.clone()),
            resumes: resume.map(|d| d.id().to_string()),
            resume_worker,
            resume_session,
            minutes: Some(limits.minutes),
            gate: r.gate.clone(),
            wave: r.wave,
            expected_branch: guard.expected_branch,
            expected_head: guard.expected_head,
            refs: guard.refs,
            ref_scope: guard.ref_scope,
            start_tip: guard.start_tip,
            untracked: guard.untracked,
            continues: guard.continues,
            // The time floor of the dispatch's processes (`quiesce::account`): this call's
            // own start. Left out when the process table can't give it.
            issuer_start: procs::identify(getpid().as_raw_pid()).map(|me| Some(me.start)),
            ..events::DispatchRequested::default()
        }),
    )?;
    Ok(())
}

/// The Python's `KeyError` on a card the fold does not have, as its uncaught exception names
/// it (`KeyError: 3`), printed as an error line (S2-R43).
fn key_error(card: u32) -> Error {
    Error::msg(format!("KeyError: {card}"))
}

/// Accepts a card: fast-forwards the run branch to its tip, as intent, move and completion
/// (`_accept`'s last part). `decide` has seen that the card branch contains the run tip, and
/// that an integrated card's tip passed a verify.
fn accept(run: &Run, card: u32, target: Option<String>) -> Result<()> {
    let Some(target) = target.filter(|t| !t.is_empty()) else {
        return Err(Error::msg(format!("card {card}: no tip to accept")));
    };
    let log = Log::read(&run.paths)?;
    let cards = log.cards(&run.numbers());
    // `fold_cards(events, ctx.numbers)[card]`.
    cards.get(&card).ok_or_else(|| key_error(card))?;
    // The commit the acceptance records is taken first (C32).
    holding(run, &[&target])?;
    // H4: the tip accepted is its checkout in the workspace.
    let why = PyStr::from(format!("accepting card {card} at {target}"));
    copy_check(run, &run.ws, &target, false, &why)?;
    let git = run.git()?;
    let intent = Event::AcceptStarted(events::AcceptStarted {
        card: Some(CardRef::Number(card.into())),
        target: Some(target.clone()),
        ..events::AcceptStarted::default()
    });
    two_phase(
        &run.paths,
        intent,
        "before_fast_forward",
        || fast_forward_run(run, &git, &target),
        "after_fast_forward",
        |_| accepted(card, &target),
    )?;
    Ok(())
}

fn accepted(card: u32, target: &str) -> Event {
    Event::Accepted(events::Accepted {
        card: Some(CardRef::Number(card.into())),
        sha: Some(target.to_string()),
        ..events::Accepted::default()
    })
}

/// Completes an acceptance whose intent is recorded (`_finish_accept`). Idempotent: a run
/// branch that already contains the target is left where it is.
pub(super) fn finish_accept(run: &Run, card: u32, target: Option<String>) -> Result<()> {
    if let Some(target) = &target {
        // The commit the acceptance records is taken first (C32).
        holding(run, &[target])?;
    }
    let target = target.unwrap_or_else(|| "None".to_string());
    let git = run.git()?;
    two_phase_resume(
        &run.paths,
        || fast_forward_run(run, &git, &target),
        "after_fast_forward",
        |_| accepted(card, &target),
    )?;
    Ok(())
}

/// Moves the run branch forward to `target` and returns the run tip (`fast_forward`). A run
/// branch that is a symbolic ref is refused first with the command that makes it a branch
/// again at the tip the run recorded for it (S1-R99): removing it would leave the run with no
/// run branch.
pub(super) fn fast_forward_run(run: &Run, git: &Git, target: &str) -> Result<String> {
    let tip = accepted_tip(run, &Log::read(&run.paths)?);
    refuse_symbolic_at(git, &run.run_ref().to_os()?, Some(&tip))?;
    fast_forward(git, &run.branch, target)
}

/// Writes a test-only fix's diff (`fix.diff` in the card folder) and returns `check_diff`
/// (`_after_fix`'s end).
fn write_diff_check(st: &RunState, check: &DiffCheck) -> Result<Action> {
    let run = st.run;
    let d = dispatch_of(st, &check.dispatch_id)?;
    let diff = run.card_dir(d.req.card.as_ref(), d.id()).join("fix.diff");
    let folder = diff.parent().expect("a card folder has a parent");
    std::fs::create_dir_all(folder).map_err(|e| Error::io(folder, e))?;
    let mut data = Vec::new();
    if let (false, Some(pre), Some(tip)) = (check.changed.is_empty(), &check.pre, &check.tip) {
        let copy = holding(run, &[pre, tip])?;
        data = diff_text(copy.git(), pre, tip)?;
    }
    if !data.is_empty() {
        data.push(b'\n');
    }
    write_file_atomic(&diff, &data)?;
    Ok(Action::CheckDiff(CheckDiffAction {
        action: tag::CheckDiff,
        card: check.card,
        dispatch_id: check.dispatch_id.clone(),
        diff: path_text(&shown_absolute(&diff)),
        findings: check.findings.clone(),
        paths: check.changed.clone(),
    }))
}

// --------------------------------------------------------------------------
// The supervisor's session

/// `run.json`, rewritten with one entry's value replaced: every other entry kept as read.
enum MetaValue<'a> {
    Raw(&'a RawValue),
    Sessions(&'a [PyStr]),
}

impl Serialize for MetaValue<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            MetaValue::Raw(raw) => raw.serialize(s),
            MetaValue::Sessions(sessions) => sessions.serialize(s),
        }
    }
}

/// Records the supervisor's session in `run.json` and charges its new usage, once
/// (`_charge_supervisor`).
fn charge_supervisor(run: &Run) -> Result<()> {
    let Some(sid) = session_env() else {
        return Ok(());
    };
    let _lock = state_lock(&run.root)?;
    let text = std::fs::read(&run.paths.run_json).map_err(|e| Error::io(&run.paths.run_json, e))?;
    let text = String::from_utf8(text).map_err(|e| Error::msg(e.to_string()))?;
    let meta: PyMap<Box<RawValue>> =
        serde_json::from_str(&text).map_err(|e| Error::msg(format!("run.json: {e}")))?;
    let key = PyStr::from("supervisor_sessions");
    let mut sessions: Vec<PyStr> = match meta.get(&key) {
        Some(raw) => serde_json::from_str(raw.get())
            .map_err(|e| Error::msg(format!("run.json: supervisor_sessions: {e}")))?,
        None => Vec::new(),
    };
    if !sessions.contains(&sid) {
        sessions.push(sid.clone());
        let mut out: Vec<(PyStr, MetaValue)> = meta
            .0
            .iter()
            .map(|(k, v)| {
                let value = if *k == key {
                    MetaValue::Sessions(&sessions)
                } else {
                    MetaValue::Raw(v)
                };
                (k.clone(), value)
            })
            .collect();
        if meta.get(&key).is_none() {
            out.push((key.clone(), MetaValue::Sessions(&sessions)));
        }
        write_json_atomic(&run.paths.run_json, &PyMap(out))?;
    }
    charge_session(run, &sid)
}

/// Charges a supervisor session's transcript from its checkpoint; the caller holds the state
/// lock (`_charge_session`).
pub(crate) fn charge_session(run: &Run, sid: &PyStr) -> Result<()> {
    let Some(path) = claude_session_transcript(sid, &projects_dir()) else {
        return Ok(());
    };
    let charges = read_charges(&run.paths)?;
    let prior = charged_checkpoint(&charges, Source::Claude, sid);
    let (_, reached) = new_claude_usage(Some(&path), &prior.messages.unwrap_or_default());
    if reached.is_empty() {
        return Ok(());
    }
    let mut prefix = PyStr::from("supervisor:");
    prefix.push(sid);
    prefix.push_str(":");
    let n = 1 + charges
        .iter()
        .filter(|c| c.charge_id.as_wtf8().starts_with(prefix.as_wtf8()))
        .count();
    let mut charge_id = prefix;
    charge_id.push_str(&n.to_string());
    charge(
        &run.paths,
        &charge_id,
        sid,
        "supervisor",
        "supervisor",
        ChargeSource::ClaudeTranscript(Some(&path)),
        false,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::git::fixture::Fixture;

    #[test]
    fn a_recorded_report_is_read_in_this_run_even_if_its_original_link_has_moved() {
        use super::super::next::tests::{log, world};

        let w = world("");
        let link = w.run.repo.join("old name");
        std::os::unix::fs::symlink(&w.run.root, &link).unwrap();
        let recorded = path_text(&link.join("cards/1/d1/report.md"));
        let result = format!(
            r#""dispatch_id":"d1","card":1,"files":{{"report":{}}}"#,
            crate::wire::ascii_json(&recorded)
        );
        let st = RunState::new(
            &w.run,
            log(&[
                ("dispatch_requested", r#""dispatch_id":"d1","card":1"#),
                ("result_recorded", &result),
            ]),
        );
        std::fs::remove_file(&link).unwrap();
        let other = w.run.repo.join("other");
        std::os::unix::fs::symlink(&other, &link).unwrap();
        for (root, text) in [(&w.run.root, "own question"), (&other, "another question")] {
            let folder = root.join("cards/1/d1");
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("report.md"), text).unwrap();
        }
        let mut obs = Observations::default();
        gather(&st, &mut obs, Need::Text(recorded.clone())).unwrap();
        assert_eq!(obs.texts[&recorded].as_deref(), Some("own question"));
    }

    const DECK: &str = "# Deck: Demo deck\nSource: docs/plan.md\nBase: main @ BASE\n\
        Branch: leadhand/demo\nBuild: true\nTest: true\n\n\
        ## Card 1: Card number 1\n- Role: implementer\n- Hard: no\n- Risk: low\n\
        - Depends on: none\n- Allowed paths: src/, tests/\n\
        - Done when: the card's file exists and the tests pass\n- Stop if: the design has to change\n";

    /// A run directory of `DECK` with the configuration snapshotted from an empty user file,
    /// and no events: its workspace a worktree of the fixture repository on the run branch,
    /// or with `in_place` the repository's checkout itself. The run folder, the repository
    /// and the workspace.
    fn run_dir(f: &Fixture, in_place: bool) -> (PathBuf, PathBuf, PathBuf) {
        run_dir_with(f, |repo| {
            if in_place {
                repo.to_path_buf()
            } else {
                f.root().join("work space")
            }
        })
    }

    /// As `run_dir`, the workspace at `ws(repo)`: a worktree added there on the run branch,
    /// unless it is the repository's checkout itself.
    fn run_dir_with(f: &Fixture, ws: impl FnOnce(&Path) -> PathBuf) -> (PathBuf, PathBuf, PathBuf) {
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
        write_json_atomic(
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
        (root, repo, ws)
    }

    #[test]
    fn tracked_scratch_refuses_dispatch_before_the_brief_is_written() {
        let f = Fixture::new();
        let (root, _, ws) = run_dir(&f, false);
        let run = Run::load(&root).unwrap();
        let state = || RunState::new(&run, Log::read(&run.paths).unwrap());
        cut_card(&state(), 1).unwrap();
        let id = "c1-a1-implement-1";
        let brief = format!(".leadhand/1/{id}/brief.md");
        f.commit(&ws, &[(&brief, "tracked\n")], "collision");
        let request = Request {
            card: 1,
            dispatch_id: id.into(),
            kind: "implement".into(),
            attempt: 1,
            role: "implementer".into(),
            route: Route {
                vendor: "claude".into(),
                model: "sonnet".into(),
                effort: "medium".into(),
            },
            extra: PyMap::default(),
            base: run.base_sha.clone(),
            resume: None,
            notes: PyStr::default(),
            continues: None,
        };
        let err = request_dispatch(&state(), &request).unwrap_err();
        assert!(err.message.contains(".leadhand"), "{err:?}");
        assert_eq!(std::fs::read(ws.join(&brief)).unwrap(), b"tracked\n");
        assert!(state().log.dispatch(Some(id)).is_none());
    }

    #[test]
    fn tracked_scratch_case_alias_in_head_is_checked_even_after_removing_the_folder() {
        let f = Fixture::new();
        let (root, _, ws) = run_dir(&f, false);
        let run = Run::load(&root).unwrap();
        let state = || RunState::new(&run, Log::read(&run.paths).unwrap());
        cut_card(&state(), 1).unwrap();
        let id = "c1-a1-implement-1";
        let tracked = format!(".LEADHAND/1/{id}/brief.md");
        let brief = ws.join(format!(".leadhand/1/{id}/brief.md"));
        f.commit(&ws, &[(&tracked, "tracked\n")], "collision");
        let alias = brief.exists();
        f.git(&ws, &["rm", "--", &tracked]);
        assert!(!ws.join(".LEADHAND").exists());
        let request = Request {
            card: 1,
            dispatch_id: id.into(),
            kind: "implement".into(),
            attempt: 1,
            role: "implementer".into(),
            route: Route {
                vendor: "claude".into(),
                model: "sonnet".into(),
                effort: "medium".into(),
            },
            extra: PyMap::default(),
            base: run.base_sha.clone(),
            resume: None,
            notes: PyStr::default(),
            continues: None,
        };
        let result = request_dispatch(&state(), &request);
        assert_eq!(brief.exists(), !alias);
        assert_eq!(state().log.dispatch(Some(id)).is_some(), !alias);
        if alias {
            let err = result.unwrap_err();
            assert!(err.message.contains(".leadhand"), "{err:?}");
        } else {
            result.unwrap();
        }
    }

    // S2-R44: `next` refuses an in-place run as `run` does (S2-R41), with the same text, before
    // its first step: nothing is charged, cut or appended.
    #[test]
    fn next_refuses_an_in_place_run_before_any_step() {
        let f = Fixture::new();
        let (root, repo, _) = run_dir(&f, true);
        // `next_action`'s body, without its status.json checkpoint (which reads the Codex meter
        // from the operator's home).
        let e = next_action_steps(&root, None).unwrap_err();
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
        assert!(!paths.events.exists());
        assert!(!paths.charges.exists());
        assert_eq!(f.git(&repo, &["branch", "--list", "leadhand/*"]), "");
        // A worktree run of the same deck is not refused.
        let f = Fixture::new();
        let (root, _, _) = run_dir(&f, false);
        let run = Run::load(&root).unwrap();
        assert_eq!(run.check_worktree(), Ok(()));
    }

    // S2-R54, bug classes 1 and 4: the run worktree `<repo>/.worktrees/demo` lies inside the
    // operator's checkout, so once its `.git` file is gone Git run there finds the operator's
    // repository. `next` refuses before its first step, naming the folder and Git's top there:
    // nothing is charged or appended, and nothing is checked out, staged, committed or moved in
    // the operator's checkout, whose own edits stay. While the repository still lists the
    // worktree a fresh run is required; replacing its pointer cannot re-authorize the
    // registered inode, even when its admin entry is still present.
    #[test]
    fn next_refuses_a_run_worktree_whose_git_file_is_gone() {
        let f = Fixture::new();
        let (root, repo, ws) = run_dir_with(&f, |repo| repo.join(".worktrees").join("demo"));
        std::fs::write(repo.join(".git/info/exclude"), ".worktrees/\n").unwrap();
        // The operator's own work: an edit to a tracked file, and a new file staged.
        f.write(&repo, &[("README.md", "the operator's edit\n")]);
        f.write(&repo, &[("notes.txt", "staged\n")]);
        f.git(&repo, &["add", "notes.txt"]);
        std::fs::remove_file(ws.join(".git")).unwrap();
        let before = f.checkout_state(&repo);
        let paths = crate::state::run_paths(&root);
        let refusal = |intro: &str, fix: &OsStr| {
            let mut text = format!(
                "error: the run worktree {} is not a worktree top (Git's top there is {}); \
                 leadhand will not run Git there. {intro}\n",
                ws.display(),
                repo.display()
            )
            .into_bytes();
            text.extend_from_slice(fix.as_encoded_bytes());
            text.push(b'\n');
            text
        };
        let start = crate::cli::human::command_line(&[
            crate::testing::self_path().into_os_string(),
            "start".into(),
            root.join("deck.md").into_os_string(),
            "--repo".into(),
            repo.clone().into_os_string(),
            "--new".into(),
        ]);
        let e = next_action_steps(&root, None).unwrap_err();
        assert_eq!(
            String::from_utf8_lossy(e.printed.as_deref().unwrap_or_default()),
            String::from_utf8_lossy(&refusal("Start a new run of the deck with:", &start))
        );
        assert_eq!(e.exit, 1);
        assert!(!paths.events.exists());
        assert!(!paths.charges.exists());
        assert_eq!(f.checkout_state(&repo), before);
        // With the worktree's record pruned too, a fresh run is still the valid remedy.
        f.git(&repo, &["worktree", "prune"]);
        let before = f.checkout_state(&repo);
        let e = next_action_steps(&root, None).unwrap_err();
        assert_eq!(
            String::from_utf8_lossy(e.printed.as_deref().unwrap_or_default()),
            String::from_utf8_lossy(&refusal("Start a new run of the deck with:", &start))
        );
        assert!(!paths.events.exists());
        assert_eq!(f.checkout_state(&repo), before);
    }

    // S2-R54: a genuine run worktree passes the identity check however run.json spells it, here
    // through a symlink to the repository, and its Git is handed out.
    #[test]
    fn a_run_worktree_reached_through_a_symlink_passes_the_identity_check() {
        let f = Fixture::new();
        let (root, repo, _) = run_dir_with(&f, |repo| repo.join(".worktrees").join("demo"));
        let link = f.root().join("repo link");
        std::os::unix::fs::symlink(&repo, &link).unwrap();
        let path = root.join("run.json");
        let mut meta: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        meta.insert("repo".into(), link.to_str().unwrap().into());
        meta.insert(
            "workspace".into(),
            link.join(".worktrees/demo").to_str().unwrap().into(),
        );
        std::fs::write(&path, serde_json::Value::Object(meta).to_string()).unwrap();
        let run = Run::load(&root).unwrap();
        assert_eq!(run.ws, link.join(".worktrees/demo"));
        assert_eq!(run.check_worktree(), Ok(()));
        assert_eq!(run.git().unwrap().cwd(), link.join(".worktrees/demo"));
    }

    // `_find_violation`'s `if req.get("expected_head")`: an empty expected head is none to
    // check, so only the refs decide; a given one is checked.
    #[test]
    fn an_empty_expected_head_is_no_head_to_check() {
        let f = Fixture::new();
        let (root, repo, ws) = run_dir(&f, false);
        let sha = f.git(&ws, &["rev-parse", "HEAD"]);
        let paths = crate::state::run_paths(&root);
        // The run's copy, which a check whose HEAD is the expected head compares the tree with
        // (H4), and the snapshot of the refs outside the run its issue takes (D21).
        let common = repo.join(".git");
        let mut meta: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("run.json")).unwrap()).unwrap();
        meta["git_common"] = serde_json::json!(common);
        std::fs::write(root.join("run.json"), meta.to_string()).unwrap();
        Copy::create(&common, "abc123abc123", &sha).unwrap();
        let run = Run::load(&root).unwrap();
        violations::snapshot_shared_refs(&run, "c1-a1-review-1").unwrap();
        let guarded = |expected_head: &str| {
            let line = format!(
                r#"{{"seq":1,"ts":"2026-11-14T00:00:00.000Z","kind":"dispatch_requested","dispatch_id":"c1-a1-review-1","card":1,"attempt":1,"dispatch_kind":"review","role":"reviewer","vendor":"claude","model":"sonnet","effort":"medium","brief":"/b","report":"/r","extra":{{}},"notes":"","resumes":null,"resume_worker":null,"resume_session":null,"minutes":60,"expected_branch":"leadhand/demo","expected_head":"{expected_head}","refs":{{"refs/heads/leadhand/demo":"{sha}"}},"ref_scope":["refs/heads/leadhand/demo"]}}
"#
            );
            std::fs::write(&paths.events, line).unwrap();
            let st = RunState::new(&run, Log::read(&paths).unwrap());
            let d = st.log.dispatch(Some("c1-a1-review-1")).unwrap();
            find_violation(&run, &st.log, &d).unwrap()
        };
        assert_eq!(guarded(""), None);
        assert_eq!(guarded(&sha), None);
        let found = guarded(&"0".repeat(40)).expect("a moved head is a violation");
        assert_eq!(
            (found.head_moved, found.r#ref.as_ref().map(PyStr::lossy)),
            (
                Some(Some(true)),
                Some("refs/leadhand/abc123abc123/violations/1".into())
            )
        );
    }

    // `fold_cards(events, ctx.numbers)[card]`: a card the fold does not have is the Python's
    // `KeyError`, an error line (S2-R43), not a panic.
    #[test]
    fn a_card_the_fold_does_not_have_is_a_key_error() {
        let f = Fixture::new();
        let (root, _, _) = run_dir(&f, false);
        let run = Run::load(&root).unwrap();
        let e = accept(&run, 9, Some("a".repeat(40))).unwrap_err();
        assert_eq!((e.message.as_str(), e.exit), ("KeyError: 9", 1));
        let st = RunState::new(&run, Log::read(&run.paths).unwrap());
        let request = Request {
            card: 9,
            dispatch_id: "c9-a1-implement-1".into(),
            kind: "implement".into(),
            attempt: 1,
            role: "implementer".into(),
            route: crate::config::Route {
                vendor: "claude".into(),
                model: "sonnet".into(),
                effort: "medium".into(),
            },
            extra: PyMap::default(),
            base: "b".repeat(40),
            resume: None,
            notes: PyStr::default(),
            continues: None,
        };
        let e = request_dispatch(&st, &request).unwrap_err();
        assert_eq!((e.message.as_str(), e.exit), ("KeyError: 9", 1));
        assert!(!run.paths.events.exists());
    }
}
