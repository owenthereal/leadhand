//! `next`'s core (`engine.next_action`): fold the events, then decide the next step.
//!
//! `decide(state, observations)` is pure: it reads the folded log (`RunState`) and what the
//! shell observed of the world (`Observations`: the clock, the run branch's tip, the installed
//! vendors, …) and returns one `Decision`: a mechanical step for the shell to carry out (cut a
//! card branch, request a dispatch, append an event, accept a card), an action for the
//! supervisor, or a request for one more observation (`Decision::Need`: a Codex result, the
//! paths a fix changed, a report's text, whether a worker left what it guards as it found it),
//! which the shell gathers before deciding again. The shell (`engine::shell`) does the I/O: it
//! loops step after step, as the Python does, until a step yields an action.
//!
//! Integration (rebasing a card onto the run tip, the integrate attempt after a conflict, the
//! re-review and the verify of an integrated card) and violations (a check that changed what
//! it guards, an implementer's leftovers) are decided here; their Git work is the shell's, in
//! `integrate` and `violations`. A step that spans I/O and a decision in the Python is two
//! steps here: the I/O first (recording a violation and restoring it, clearing leftovers),
//! then, on the next step, what follows from what it recorded.
//!
//! The end of a run is decided in two child modules: `gates` (the commit-bound end-of-run gates,
//! the fix waves they get, and which outcome the run ends with) and `run_level` (what follows
//! a gate's or a fix wave's result). Carrying out the outcome, the branch release and the
//! report is the shell's (`finish`, `release`). A third, `recovery`, decides the operator's
//! cancel and pause and what follows a worker interrupted with an earlier session; reconciling
//! a relaunched run is the shell's (`recover`), which `decide` asks for before anything else.

mod gates;
pub(crate) mod guard;
mod recovery;
mod run_level;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

pub use gates::is_instruction_path;
pub(super) use gates::waiting_on_decisions;
pub(super) use recovery::{Progress, branch_progress, interrupted_notes};

use super::cards::{
    Dispatch, Log, Run, active, card_branch, heads, is_card, pick, report_copy, short_sha,
    work_branch,
};
use super::protocol::{
    Action, AnswerAction, DispatchAction, IMPLEMENTER_KINDS, REPLY_FILE, REVIEW_KINDS, Resume,
    RouteView, StopWorkerAction, VIOLATION_CAP, WaitAction, budget_seconds, card_dispatch_id,
    format_time, parse_time, tag, voided_notes,
};
use super::report_text::question;
use super::violations::outside_ref_names;
use crate::briefs::{CODEX_AGENT, agent_for, scratch_dir};
use crate::briefs_write::{RESOLUTIONS, dispatch_message};
use crate::cli::human::shell_quote;
use crate::config::Route;
use crate::dispatch::DispatchResult;
use crate::error::Error;
use crate::git::cards::is_test_or_doc_path;
use crate::paths::shown_absolute;
use crate::pytext::path_text;
use crate::route::{RouteError, RouteRequest, resolve};
use crate::state::events::{self, given};
use crate::state::{Blocked, CardRef, CardStage, CardState, Event};
use crate::wire::{PyMap, PyStr};

// --------------------------------------------------------------------------
// The core: state, observations, decisions

/// The run as one step sees it: its records and each card's state, folded from the events.
pub struct RunState<'r> {
    pub run: &'r Run,
    pub log: Log,
    pub cards: BTreeMap<u32, CardState>,
}

impl<'r> RunState<'r> {
    pub fn new(run: &'r Run, log: Log) -> RunState<'r> {
        let cards = log.cards(&run.numbers());
        RunState { run, log, cards }
    }
}

/// What the shell observed of the world for one step. The first fields are read before every
/// step; the maps fill as `decide` asks for them (`Decision::Need`).
#[derive(Clone, Debug, Default)]
pub struct Observations {
    /// The engine's clock (`engine._now`).
    pub now: f64,
    /// The length of a worker-limit minute.
    pub minute_seconds: f64,
    /// The vendors whose CLI is installed.
    pub installed: Vec<String>,
    /// The supervisor session making this call (`engine._current_session`).
    pub session: Option<PyStr>,
    /// The call, when the run guard approved it (a stamped `next`): only such a call issues
    /// and judges a guarded launch's probe (design C).
    pub approved: Option<crate::cli::caller::Approved>,
    /// The run branch's commit; `None` when the workspace or the branch is missing.
    pub run_tip: Option<String>,
    /// Why the source deck no longer matches the run's (`engine._deck_problem`).
    pub deck_problem: Option<String>,
    /// `LEADHAND_TEST_CARD_LOOP_ONLY`: stop where the card loop ends.
    pub card_loop_only: bool,
    /// The operator's `cancel` and `pause` flags.
    pub cancel_flag: bool,
    pub pause_flag: bool,
    /// The path that names this CLI in the dispatch lines it prints.
    pub cli: PathBuf,
    /// A Codex dispatch's `result.json`, by dispatch ID.
    pub codex_results: HashMap<String, Option<DispatchResult>>,
    /// The Git operation left in progress in the workspace, once looked for.
    pub operation: Option<Option<String>>,
    /// The paths changed between two commits.
    pub changed: HashMap<(String, String), Vec<PyStr>>,
    /// A report's text, by its path (`None` when there is none).
    pub texts: HashMap<PyStr, Option<String>>,
    /// A dispatch's guard checked, by dispatch ID: the `found` violation to record when its
    /// worker changed what the dispatch guards, `None` when it left it as it found it.
    pub guards: HashMap<String, Option<events::Violation>>,
    /// Whether the run tip is not in a card branch's history, by the card branch.
    pub needs_integration: HashMap<PyStr, bool>,
    /// Whether a branch's tip has a commit in its history, by (branch, commit).
    pub contains: HashMap<(PyStr, String), bool>,
    /// `git merge-base a b`, by (a, b).
    pub merge_bases: HashMap<(PyStr, PyStr), String>,
    /// A branch's tip, by branch.
    pub tips: HashMap<PyStr, String>,
    /// An evidence dispatch's base worktree checked, by dispatch ID: the `found` violation to
    /// record when its worker changed the base worktree, `None` when it left it as it was.
    pub base_guards: HashMap<String, Option<events::Violation>>,
    /// Whether a ref's tip is in a commit's history, by (ref, commit) (`is_ancestor`).
    pub ancestors: HashMap<(PyStr, String), bool>,
    /// A ref's commit, `None` when there is none (`_ref_sha`), by ref.
    pub ref_shas: HashMap<PyStr, Option<String>>,
    /// Whether a card's checkout is the replay of its open integration as recorded, by card.
    pub replays_held: HashMap<u32, bool>,
    /// Whether this call of `next` already rewrote a replay after a failed comparison.
    pub replay_retried: bool,
}

/// One more thing to observe before deciding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Need {
    /// A Codex dispatch's `result.json`.
    CodexResult(String),
    /// The Git operation left in progress in the workspace.
    Operation,
    /// The paths changed between two commits.
    Changed(String, String),
    /// A report's text.
    Text(PyStr),
    /// Whether a dispatch's worker left what its dispatch guards as it found it: the card tip,
    /// a clean workspace and the run's refs for a check; the run branch for an implementer.
    Guard(String),
    /// Whether the run tip is not in this card branch's history (`needs_integration`).
    NeedsIntegration(PyStr),
    /// Whether this branch's tip has this commit in its history (`_contains`).
    Contains(PyStr, String),
    /// The merge base of two revisions.
    MergeBase(PyStr, PyStr),
    /// This branch's tip.
    Tip(PyStr),
    /// Whether an evidence dispatch's worker left the evidence base worktree at the base
    /// commit with no tracked change (`_base_violation`'s check).
    BaseGuard(String),
    /// Whether this ref's tip is in this commit's history (`is_ancestor(ref, commit)`).
    Ancestor(PyStr, String),
    /// This ref's commit, if it has one (`_ref_sha`).
    RefSha(PyStr),
    /// Whether this card's checkout is the replay of its open integration as recorded
    /// (`integrate::replay_held`, E4).
    ReplayHeld(u32),
}

/// A dispatch to request (`engine._request`): the shell checks out the card branch, takes the
/// dispatch's guard, writes the brief and appends `dispatch_requested`.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub card: u32,
    /// `c<card>-a<attempt>-<kind>-<n>`: deterministic, so a crash before the event requests
    /// the same dispatch again.
    pub dispatch_id: String,
    pub kind: String,
    pub attempt: i64,
    pub role: String,
    pub route: Route,
    /// The kind's brief values; recorded in the event.
    pub extra: PyMap<Option<PyStr>>,
    /// The commit the card's work starts from (`_card_base`).
    pub base: String,
    /// The dispatch whose worker this one resumes.
    pub resume: Option<String>,
    pub notes: PyStr,
    /// The interrupted dispatch a `continue` carries on from.
    pub continues: Option<String>,
}

impl Request {
    fn new(card: u32, kind: &str, attempt: i64, role: &str, route: Route) -> Request {
        Request {
            card,
            dispatch_id: String::new(),
            kind: kind.to_string(),
            attempt,
            role: role.to_string(),
            route,
            extra: PyMap::default(),
            base: String::new(),
            resume: None,
            notes: PyStr::default(),
            continues: None,
        }
    }
}

/// How the run ends (`engine._end`'s arguments); the shell decides the outcome from them and
/// from what Git shows of the run branch (`finish::end`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ending {
    pub blocked: Option<Blocked>,
    pub why: Vec<PyStr>,
    /// A mismatch between the run branch and what the run accepted.
    pub unreconciled: Option<String>,
    /// A review gate failed on the run head for good.
    pub open_findings: bool,
    /// The evidence gaps the run holds (`evidence = "record"`).
    pub holds: Vec<PyStr>,
    /// Every required gate passed on the run head.
    pub gates_current: bool,
    /// The verify gate failed on the run head for good.
    pub verification_failed: bool,
    /// Stop every Codex dispatch without a result first (`_stop_codex_runners`), so no
    /// detached runner commits after the outcome.
    pub stop_codex: bool,
    /// The operator's cancel, once every worker is stopped: the earlier supervisor sessions
    /// are charged first (`_cancel_step`'s end).
    pub cancelled: bool,
    /// Why the run's copy can't serve the run (`finish::copy_failure`): a commit that could not
    /// be taken into it whole (`git::OBJECTS_CHANGED`), or the copy missing. The run fails with
    /// that one reason, whatever else holds, and the outcome reads nothing from the copy (spec
    /// 1.8, "What a difference means").
    pub copy_failure: Option<PyStr>,
}

/// A run-level dispatch to request (`engine._request_run`): a gate, or a fix wave's
/// implementer or review. The shell checks out the run branch (a gate) or the final branch (a
/// wave), takes the dispatch's guard, prepares the evidence base worktree for an evidence
/// gate, records `gate_started` for a gate, writes the brief and appends `dispatch_requested`.
#[derive(Clone, Debug, PartialEq)]
pub struct RunRequest {
    /// `run-<kind>-<n>`, or `run-w<wave>-<kind>-<n>`: deterministic, as a card's.
    pub dispatch_id: String,
    pub kind: String,
    pub gate: Option<String>,
    pub wave: Option<i64>,
    pub attempt: i64,
    pub role: String,
    pub route: Route,
    /// The kind's brief values; recorded in the event.
    pub extra: PyMap<Option<PyStr>>,
    pub notes: PyStr,
    /// The accepted cards, in dependency order: the brief's `cards`.
    pub cards: Vec<u32>,
}

/// A test-only fix's diff check: the shell writes `fix.diff` and returns `check_diff`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffCheck {
    pub card: u32,
    pub dispatch_id: String,
    pub pre: Option<String>,
    pub tip: Option<String>,
    pub changed: Vec<PyStr>,
    pub findings: Option<PyStr>,
}

/// What one step does.
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    /// Observe this, then decide again.
    Need(Need),
    /// Return this action to the supervisor.
    Act(Action),
    /// Cut the card's branch from the run tip (`card_cut`).
    Cut(u32),
    /// Request a dispatch.
    Request(Box<Request>),
    /// Append this event (a park, a verdict, a fix round).
    Append(Box<Event>),
    /// Accept the card at this tip: intent, fast-forward, completion (`_accept`).
    Accept { card: u32, target: Option<String> },
    /// Complete an acceptance whose intent is recorded (`_finish_accept`).
    FinishAccept { card: u32, target: Option<String> },
    /// Write a test-only fix's diff, and ask for its check.
    CheckDiff(DiffCheck),
    /// Record a finished Codex runner's result, then return `then` (or carry on).
    StoreCodex {
        dispatch_id: String,
        then: Option<Action>,
    },
    /// Stop a Codex dispatch past its deadline (runner and Codex confirmed gone), record its
    /// result, then return `then` (or carry on).
    StopCodex {
        dispatch_id: String,
        then: Option<Action>,
    },
    /// Record a worker that died with an earlier supervisor session as interrupted: one
    /// reconciliation started, past its deadline (charging nothing), or one the cancel found
    /// gone (charged unless its start was reconciliation's).
    StoreInterrupted { dispatch_id: String, charge: bool },
    /// Void a check dispatch whose worker changed what it guards (`_void`): record `found`
    /// when given, then keep what the worker changed, put it back and record `restored`,
    /// unless that is recorded.
    Void {
        dispatch_id: String,
        found: Option<Box<events::Violation>>,
    },
    /// An implementer dispatch left a Git operation in progress (`_left_operation`): keep and
    /// clear it as leftovers, which makes the dispatch BLOCKED (environment).
    LeftOperation { dispatch_id: String, branch: PyStr },
    /// Keep and clear every implementer leftovers recorded and not restored yet
    /// (`_finish_leftovers`).
    FinishLeftovers,
    /// Integrate the card with the run tip: `integration_started`, then the rebase (`_accept`).
    Integrate { card: u32 },
    /// Rebase the integrating card again from its latest `integration_started`
    /// (`_integration_step` after a crash).
    Rebase { card: u32 },
    /// Record the integration of a card whose rebase conflicted, before anything changes: the
    /// merge as Git reports it, with its replay set (`integrate::record_integration`, E4).
    RecordIntegration { card: u32 },
    /// Write the replay of the card's open integration into its checkout, the card branch put
    /// at the run tip first (`integrate::write_replay`).
    WriteReplay { card: u32 },
    /// Write the replay of the card's open integration again, its checkout, which nothing was
    /// dispatched to since the replay was written, found not to be the replay as recorded:
    /// what it holds kept and cleared first (`integrate::write_replay_again`, E4).
    ReplayAgain { card: u32 },
    /// Commit the card's open integration at the tree the operator acknowledged, or record it
    /// open with the candidate the checkout gives now (`integrate::commit_acknowledged`, D27).
    CommitIntegration { card: u32 },
    /// End the run: decide its outcome and record it (`_end`).
    End(Ending),
    /// The run has an outcome: release its branch (a terminal outcome), write the handoff, the
    /// report and the `runs.md` line once, then return `done` (`_wrap_up`, `_done_action`).
    WrapUp,
    /// Request a run-level dispatch.
    RunRequest(Box<RunRequest>),
    /// Cut the final branch for fix wave `wave` at the run head `head`, keeping an earlier
    /// wave's unaccepted commits (`_start_wave`'s cut).
    CutFinal { wave: i64, head: String },
    /// Move the final branch back to the run head for the fresh re-run of a voided fix wave
    /// implementer (`_recut_final`, R36).
    RecutFinal { dispatch_id: String },
    /// Record a gate's result (`gate_result`), past the crash point `before_gate_record`.
    RecordGate(Box<Event>),
    /// Fast-forward the run branch to a fix wave's reviewed tip: intent (unless `started`),
    /// move, completion (`_after_run_result`'s acceptance).
    AcceptFix {
        dispatch_id: String,
        wave: Option<i64>,
        target: String,
        started: bool,
    },
    /// After a relaunch, before anything new: settle every step a dead session left in flight
    /// and record `reconciled` (`_reconcile`, the shell's `recover`).
    Reconcile,
    /// The operator's cancel flag: record `cancelled` unless it is recorded, then remove the
    /// flag (`_cancel_requested`). A cancel is never undone.
    RecordCancel,
    /// The operator's pause flag: record `paused` unless one is recorded since the latest
    /// relaunch, then remove the flag (`_pause_requested`).
    RecordPause,
    /// The cancel's step (`_cancel_step`): stop these Codex dispatches that never started a
    /// worker (confirmed, so a late proxy starts nothing), then carry out `then`.
    Cancel {
        codex: Vec<String>,
        then: Box<Decision>,
    },
    /// A guarded launch's probe is due and not issued (design C): append `probe_issued`, then
    /// return the `probe` action with the command the launch recorded.
    IssueProbe { launch: String },
    /// The launch's probe was issued: judge what the hook and the launcher recorded, then
    /// record `guard_checked`, or end the run blocked (environment), naming every reason.
    JudgeProbe { launch: String },
    /// The step cannot be taken.
    Fail(Error),
}

/// One step's way through `decide`: a decision found early is the `Err` side, so `?` returns
/// it (a `Need`, a seam, a failure).
type Step<T> = std::result::Result<T, Box<Decision>>;

impl From<Error> for Box<Decision> {
    fn from(e: Error) -> Box<Decision> {
        Box::new(Decision::Fail(e))
    }
}

fn fail<T>(message: String) -> Step<T> {
    Err(Box::new(Decision::Fail(Error::msg(message))))
}

fn need<T>(need: Need) -> Step<T> {
    Err(Box::new(Decision::Need(need)))
}

/// The next step (the body of `engine._next_action`'s loop, then `_step`). Pure: everything it
/// knows of the world is in `obs`.
pub fn decide(st: &RunState, obs: &Observations) -> Decision {
    decide_step(st, obs).unwrap_or_else(|d| *d)
}

fn decide_step(st: &RunState, obs: &Observations) -> Step<Decision> {
    // A guarded launch decides nothing before its verdict (design C): its supervisor's first
    // stamped `next` issues the probe, and the next one judges it. (The shell refuses any
    // other `next` until then.)
    match guard::probe_state(&st.log.events) {
        guard::ProbeState::Due {
            launch,
            issued: false,
        } => return Ok(Decision::IssueProbe { launch }),
        guard::ProbeState::Due {
            launch,
            issued: true,
        } => return Ok(Decision::JudgeProbe { launch }),
        guard::ProbeState::None | guard::ProbeState::Passed | guard::ProbeState::Ended => {}
    }
    if st.log.ended().is_some() {
        return Ok(Decision::WrapUp);
    }
    if st.log.needs_reconcile() {
        // After a relaunch, nothing else happens before every in-flight step is reconciled
        // (it only records what really happened, so a pending cancel ends on true state).
        return Ok(Decision::Reconcile);
    }
    if st.log.cancelled() || obs.cancel_flag {
        // A cancel comes before anything new, and a relaunch never undoes it.
        if obs.cancel_flag {
            return Ok(Decision::RecordCancel);
        }
        return recovery::cancel_step(st);
    }
    if st.log.paused() || obs.pause_flag {
        if obs.pause_flag {
            return Ok(Decision::RecordPause);
        }
        return recovery::pause_step(st, obs);
    }
    if let Some(problem) = &obs.deck_problem {
        return fail(problem.clone());
    }
    step(st, obs)
}

/// One mechanical step, or an action (`engine._step`).
fn step(st: &RunState, obs: &Observations) -> Step<Decision> {
    if let Some(ending) = unaccounted_handbacks(st) {
        // Nothing more is done in the workspace beside a writer leadhand could not account
        // for: no retry, no leftovers cleared, no other card (D19).
        return Ok(Decision::End(ending));
    }
    if let Some(problem) = run_head_problem(st, obs)
        && !run_ref_guarded(st)
    {
        // The run branch moved with no acceptance and no worker guard to explain it (I4).
        return Ok(Decision::End(Ending {
            unreconciled: Some(problem),
            stop_codex: true,
            ..Ending::default()
        }));
    }
    if !st.log.pending_leftovers().is_empty() {
        return Ok(Decision::FinishLeftovers);
    }
    if let Some(last) = st.log.run_dispatches().last() {
        if last.result.is_none() {
            // A gate or fix wave worker is using the workspace (a card unparked meanwhile
            // waits).
            return in_flight(st, obs, last);
        }
        // Its result is acted on before any card moves the workspace or the run branch, so
        // its guard is checked against what the worker saw.
        if let Some(decision) = run_level::after_run_result(st, obs, last)? {
            return Ok(decision);
        }
    }
    // An integration its last handback left with a conflict leadhand can't verify waits on the
    // operator, whatever its worker reported (D23). Once they have acknowledged its candidate
    // tree, the commit of exactly that tree is the next step (D27), before anything that the
    // worker's status, a park or an unpark brings.
    let waiting = waiting(st);
    if let Some((held, integ, _)) = waiting
        && let Some(id) = integ.id.as_deref()
        && st.log.integration_acknowledged(id).is_some()
    {
        return Ok(Decision::CommitIntegration { card: held.number });
    }
    // An open integration's checkout is not leftovers (E4): while a card's replay is in the
    // workspace nothing else takes it. Its card goes first once the operator unparks it, and
    // while it is parked the run waits for them: for the unpark, and for the acknowledgment
    // too when the integration waits on one.
    let n = match holds_workspace(st) {
        Some((held, id)) if held.state == CardStage::Parked => {
            let mut why = vec![parked_open(st, obs, held, id)];
            if let Some((_, integ, open)) = waiting.filter(|(c, ..)| c.number == held.number) {
                why.extend(super::acknowledge::integration_reasons(
                    &st.run.root,
                    &obs.cli,
                    integ,
                    open,
                ));
            }
            return Ok(Decision::End(Ending {
                blocked: Some(Blocked::DecisionNeeded),
                why,
                ..Ending::default()
            }));
        }
        Some((held, _)) if held.state == CardStage::Cut => held.number,
        _ => match pick(st.run, &st.log, &st.cards)? {
            Some(n) => n,
            None => return gates::end_of_run(st, obs),
        },
    };
    let c = &st.cards[&n];
    match c.state {
        CardStage::Pending => Ok(Decision::Cut(n)),
        CardStage::Cut => match st.log.pending_unpark(n) {
            Some(u) => resume_unparked(st, obs, c, u.note.clone().unwrap_or_default()),
            None => start_attempt(st, obs, c, c.attempt.max(1), None, PyStr::default()),
        },
        CardStage::Accepting => Ok(Decision::FinishAccept {
            card: n,
            target: c.accept_target.clone(),
        }),
        CardStage::Integrating => integration_step(st, obs, c),
        CardStage::Reviewed => after_verdict(st, obs, c),
        CardStage::Fixing if c.dispatch_kind.as_deref() != Some("fix") => request_fix(st, obs, c),
        _ => {
            let Some(d) = st.log.dispatch(c.dispatch_id.as_deref()) else {
                return fail(format!(
                    "card {n} is {} but its dispatch {} is not recorded",
                    c.state.as_str(),
                    c.dispatch_id.as_deref().unwrap_or("None")
                ));
            };
            if d.result.is_none() {
                in_flight(st, obs, &d)
            } else {
                after_result(st, obs, c, &d)
            }
        }
    }
}

/// The card whose open integration holds the workspace (E4): its replay is written and the
/// checkout was not put back since, so what is there is the card's change and its worker's
/// resolution so far, in no commit. With the integration's ID.
fn holds_workspace<'s>(st: &'s RunState) -> Option<(&'s CardState, &'s str)> {
    st.cards.values().find_map(|c| {
        let id = st.log.open_integration(c.number)?.id.as_deref()?;
        (!st.log.needs_replay(id)).then_some((c, id))
    })
}

/// The card whose open integration waits on the operator (D23), with the integration and what
/// its last handback recorded: every path classified, nothing refused, a conflict leadhand
/// can't verify, and the candidate tree (`Log::integration_unverifiable`).
fn waiting<'s>(
    st: &'s RunState,
) -> Option<(
    &'s CardState,
    &'s events::IntegrationRecorded,
    &'s events::IntegrationOpen,
)> {
    st.cards.values().find_map(|c| {
        let integ = st.log.open_integration(c.number)?;
        let open = st.log.integration_unverifiable(integ.id.as_deref()?)?;
        Some((c, integ, open))
    })
}

/// Whether the integration dispatch `d` worked on was committed after `r`, `d`'s result: at
/// the tree the operator acknowledged once `d`'s handback left it waiting on them
/// (`Decision::CommitIntegration`, whose commit names `d`, ruling 5). A handback's own commit
/// is recorded before its result.
fn committed_on_acknowledgment(st: &RunState, d: &Dispatch, r: &events::ResultRecorded) -> bool {
    st.log
        .integration_of(d)
        .and_then(|i| st.log.integration_resolved(i.id.as_deref()?))
        .is_some_and(|done| done.seq > r.seq && done.dispatch_id.as_deref() == Some(d.id()))
}

/// Why the run waits on parked card `c`, whose integration `id` holds the workspace, and the
/// command that resumes it.
fn parked_open(st: &RunState, obs: &Observations, c: &CardState, id: &str) -> PyStr {
    let reason = st.log.events.iter().rev().find_map(|e| match e {
        Event::Parked(p) if is_card(p.card.as_ref(), c.number) => p.reason.clone(),
        _ => None,
    });
    let mut why = PyStr::from(format!("card {} is parked (", c.number));
    why.push(&reason.unwrap_or_else(|| "None".into()));
    why.push_str(&format!(
        ") while its integration {id} is open: its resolution so far is in the workspace, in no \
         commit, so no other card can use the workspace. Resume it with a note for its next \
         worker: "
    ));
    why.push(&PyStr::from_os_parts(&[
        &shell_quote(obs.cli.as_os_str()),
        OsStr::new(" unpark "),
        &shell_quote(shown_absolute(&st.run.root).as_os_str()),
        OsStr::new(&format!(" --card {} --note TEXT", c.number)),
    ]));
    why
}

/// Why the run head is not the last accepted commit (else the base), or `None`
/// (`engine._run_head_problem`). An acceptance whose fast-forward happened but is not
/// recorded yet is not a problem.
fn run_head_problem(st: &RunState, obs: &Observations) -> Option<String> {
    head_problem(st.run, &st.log, obs.run_tip.as_deref())
}

/// `_run_head_problem` for the run tip `run_tip` (`None`: the workspace or the branch is
/// missing).
pub(super) fn head_problem(run: &Run, log: &Log, run_tip: Option<&str>) -> Option<String> {
    let branch = run.branch.shown();
    let Some(now) = run_tip else {
        return Some(format!("the run branch {branch} is missing"));
    };
    let accepted: Vec<&events::Accepted> = log
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Accepted(a) if a.sha.as_deref().is_some_and(|s| !s.is_empty()) => Some(a),
            _ => None,
        })
        .collect();
    let expected = accepted
        .last()
        .and_then(|a| a.sha.clone())
        .unwrap_or_else(|| run.base_sha.clone());
    if now == expected {
        return None;
    }
    let after = accepted.last().map_or(0, |a| a.seq);
    let accepting = log.events.iter().any(|e| {
        matches!(e, Event::AcceptStarted(a) if a.seq > after && a.target.as_deref() == Some(now))
    });
    if accepting {
        return None;
    }
    Some(format!(
        "the run branch {branch} is at {}, not at the last accepted commit {}{}",
        short_sha(now),
        short_sha(&expected),
        if accepted.is_empty() {
            " (the base)"
        } else {
            ""
        }
    ))
}

/// Whether a dispatch that guards the run branch will still check it (`_run_ref_guarded`):
/// one with no result yet, a card's current dispatch whose result is not acted on yet, the
/// latest run-level dispatch whose result is not settled, or a violation not restored yet.
fn run_ref_guarded(st: &RunState) -> bool {
    let key = |v: &events::Violation| (given(&v.dispatch_id).cloned(), v.n);
    let stage = |s: &str| {
        st.log
            .check_violations()
            .filter(|v| v.stage.as_deref() == Some(s))
            .map(key)
            .collect::<HashSet<_>>()
    };
    if !stage("found").is_subset(&stage("restored")) {
        return true;
    }
    let run_ref = st.run.run_ref();
    let current: HashSet<Option<&str>> = st
        .cards
        .values()
        .filter(|c| {
            active(c.state)
                && !matches!(
                    c.state,
                    CardStage::Reviewed | CardStage::Integrating | CardStage::Accepting
                )
                && !(c.state == CardStage::Fixing && c.dispatch_kind.as_deref() != Some("fix"))
        })
        .map(|c| c.dispatch_id.as_deref())
        .collect();
    let runs = st.log.run_dispatches();
    for d in st.log.dispatches() {
        let guards_run = given(&d.req.refs).is_some_and(|refs| refs.get(&run_ref).is_some());
        if !guards_run {
            continue;
        }
        if d.req.card.is_some() {
            if current.contains(&Some(d.id())) {
                return true;
            }
        } else if runs.last().is_some_and(|last| last.id() == d.id()) {
            let settled = st.log.events.iter().any(|e| match e {
                Event::GateResult(g) => g.dispatch_id.as_deref() == Some(d.id()),
                Event::VerdictRecorded(v) => v.dispatch_id.as_deref() == Some(d.id()),
                _ => false,
            });
            if d.result.is_none() || !settled {
                return true;
            }
        }
    }
    false
}

// -- dispatching -------------------------------------------------------------

/// The route for a role, or the card parked on why there is none (`_resolve_or_park`).
fn resolve_or_park(
    st: &RunState,
    obs: &Observations,
    card: u32,
    role: &str,
    attempt: i64,
    last_vendor: Option<&str>,
) -> Step<(String, Route)> {
    let deck_card = st.run.card(card)?;
    let found = resolve(
        &st.run.config,
        &RouteRequest {
            role,
            card: Some(deck_card),
            attempt,
            last_implementer_vendor: last_vendor,
            installed: &obs.installed,
            security: false,
            profile: st.run.deck.profile.as_deref(),
        },
    );
    let reason = match found {
        Ok(res) => return Ok((res.role, res.route)),
        Err(RouteError::LadderExhausted(_)) => "ladder exhausted".to_string(),
        Err(RouteError::PinnedVendorMissing(_)) => "pinned vendor not installed".to_string(),
        Err(RouteError::Invalid(m)) => m,
    };
    Err(Box::new(park(card, reason.into())))
}

/// Append this event.
fn append(event: Event) -> Decision {
    Decision::Append(Box::new(event))
}

/// The `parked` event for a card.
fn park(card: u32, reason: PyStr) -> Decision {
    append(Event::Parked(events::Parked {
        card: Some(CardRef::Number(card.into())),
        reason: Some(reason),
        ..events::Parked::default()
    }))
}

/// `extra` from its pairs.
fn extra(pairs: Vec<(&str, PyStr)>) -> PyMap<Option<PyStr>> {
    PyMap(
        pairs
            .into_iter()
            .map(|(k, v)| (PyStr::from(k), Some(v)))
            .collect(),
    )
}

/// The commit the card's work starts from: its cut base, or, once it has been integrated,
/// where its branch meets the run branch, the run tip it was rebased onto (`_card_base`).
fn card_base(st: &RunState, obs: &Observations, c: &CardState) -> Step<String> {
    if let Some(branch) = c.branch.as_ref().filter(|b| !b.is_empty())
        && integrated(st, c.number)
    {
        let key = (st.run.run_ref(), heads(branch));
        return match obs.merge_bases.get(&key) {
            Some(base) => Ok(base.clone()),
            None => need(Need::MergeBase(key.0, key.1)),
        };
    }
    Ok(c.base.clone().unwrap_or_default())
}

/// Whether the card was ever integrated (an `integration_started` for it).
fn integrated(st: &RunState, card: u32) -> bool {
    st.log
        .events
        .iter()
        .any(|e| matches!(e, Event::IntegrationStarted(i) if is_card(i.card.as_ref(), card)))
}

/// The request, with its deterministic dispatch ID and the card's base.
///
/// An implementer-side step of a card whose integration is open works in its replay (E4): the
/// replay is written first when it has to be (`Log::needs_replay`), and again when nothing was
/// dispatched since it was written and the checkout isn't the replay as recorded
/// (`replay_as_recorded`); an integrate is given the integration's ID, which its brief is
/// written from, and any other step is told what the checkout holds. An integrate with no
/// integration open (a conflict just recorded; one an older leadhand recorded, whose worker
/// rebased) has the integration recorded first. Every such step runs on a Claude route
/// (`request_integrate`, `integrate_attempt`, and an answer or a continuation on the route of
/// the step it follows): one asked for on another route is an error naming the card, the
/// integration and the route, and nothing is dispatched.
fn request(st: &RunState, obs: &Observations, c: &CardState, mut r: Request) -> Step<Decision> {
    if IMPLEMENTER_KINDS.contains(&r.kind.as_str()) {
        let open = st.log.open_integration(c.number);
        match open.and_then(|i| i.id.as_deref().map(|id| (i, id))) {
            Some((_, id)) if r.route.vendor != "claude" => {
                // leadhand commits an integration itself, from its worker's report: a runner
                // that commits by itself has no place in the replay.
                return fail(format!(
                    "card {}: integration {id} is open, and the {} requested is on the route \
                     {}/{}/{}: every step of an open integration runs on a Claude route, so \
                     nothing is dispatched",
                    c.number, r.kind, r.route.vendor, r.route.model, r.route.effort
                ));
            }
            Some((_, id)) if st.log.needs_replay(id) => {
                return Ok(Decision::WriteReplay { card: c.number });
            }
            Some((_, id)) if !replay_as_recorded(st, obs, c.number, id)? => {
                if obs.replay_retried {
                    return fail(format!(
                        "card {}: the checkout still differs from integration {id}'s replay \
                         after writing it again. Nothing was dispatched. Check the workspace \
                         and run next again",
                        c.number
                    ));
                }
                return Ok(Decision::ReplayAgain { card: c.number });
            }
            Some((integ, id)) if r.kind == "integrate" => {
                *r.extra.entry(&PyStr::from("integration"), || None) = Some(id.into());
                *r.extra.entry(&PyStr::from("run_tip"), || None) =
                    integ.onto.as_deref().map(PyStr::from);
            }
            Some((integ, id)) => r.notes = integration_notes(st, c, &r, integ, id),
            None if r.kind == "integrate" => {
                return Ok(Decision::RecordIntegration { card: c.number });
            }
            None => {}
        }
    }
    let n = 1 + st
        .log
        .events
        .iter()
        .filter(|e| {
            matches!(e, Event::DispatchRequested(d)
                if is_card(d.card.as_ref(), c.number)
                    && d.attempt == Some(r.attempt)
                    && d.dispatch_kind.as_deref() == Some(r.kind.as_str()))
        })
        .count();
    r.dispatch_id = card_dispatch_id(c.number, r.attempt, &r.kind, n);
    r.base = card_base(st, obs, c)?;
    Ok(Decision::Request(Box::new(r)))
}

/// Whether the checkout of `card`'s open integration `id`, whose replay is written, can be
/// taken as that replay (spec E4's crash safety). Before anything is dispatched after the
/// replay was written, only when the shell finds it the replay as recorded
/// (`Need::ReplayHeld`). Once something was dispatched since, that dispatch's handback and
/// recovery look at the checkout. A corrective write is itself a replay to check, even
/// after a crash.
fn replay_as_recorded(st: &RunState, obs: &Observations, card: u32, id: &str) -> Step<bool> {
    let dispatched = st.log.events.iter().rev().find_map(|e| match e {
        Event::DispatchRequested(d) if is_card(d.card.as_ref(), card) => Some(e.seq()),
        _ => None,
    });
    let written = st
        .log
        .events
        .iter()
        .filter(|e| matches!(e, Event::ReplayWritten(w) if w.id.as_deref() == Some(id)))
        .any(|e| dispatched.is_none_or(|at| e.seq() > at));
    if !written {
        return Ok(true);
    }
    match obs.replays_held.get(&card) {
        Some(&held) => Ok(held),
        None => need(Need::ReplayHeld(card)),
    }
}

/// What an answer or a continuation is told of the open integration `id` it works in: its
/// notes, with a section that names the integrate brief and forbids Git.
fn integration_notes(
    st: &RunState,
    c: &CardState,
    r: &Request,
    integ: &events::IntegrationRecorded,
    id: &str,
) -> PyStr {
    const HEAD: &str = "## The integration";
    if r.notes.lossy().contains(HEAD) {
        return r.notes.clone();
    }
    let brief = st
        .log
        .card_dispatches(c.number, None, Some(&["integrate"]))
        .into_iter()
        .filter(|d| {
            d.extra()
                .get(&PyStr::from("integration"))
                .cloned()
                .flatten()
                == Some(id.into())
        })
        .max_by_key(Dispatch::seq)
        .and_then(|d| d.req.brief.clone())
        .unwrap_or_default();
    let mut notes = r.notes.strip_ascii(b"\n", false);
    if !notes.is_empty() {
        notes.push_str("\n\n");
    }
    notes.push_str(&format!(
        "{HEAD}\n\nThis card is being integrated with the run tip {} (integration {id}). \
         leadhand wrote the merge of the two into the workspace, and nothing of it is committed \
         yet: the card branch is at the run tip, and the workspace holds the card's change with \
         its conflicts. The integrate brief names each conflict, the files that hold its sides \
         and Git's records of the merge: ",
        integ.onto.as_deref().unwrap_or("None"),
    ));
    notes.push(&brief);
    notes.push_str(
        "\n\nWhere this brief says to read the branch's commits since the base, skip that: the \
         card branch is at the run tip, so those commits are the run's, and reading them takes \
         Git. Read the checkout and the integrate brief instead.\n\nYour report needs a \
         `## Resolutions` section again, complete: leadhand reads only the report of the worker \
         that hands back.\n\n",
    );
    // The integrate brief's own text, from the same source (E4).
    notes.push_str(RESOLUTIONS.trim_end_matches('\n'));
    notes
}

/// A fresh implementer on the card's attempt, or the card parked (`_start_attempt`). While the
/// card's integration is open the fresh worker is an integrate worker (`integrate_attempt`).
fn start_attempt(
    st: &RunState,
    obs: &Observations,
    c: &CardState,
    attempt: i64,
    last_vendor: Option<&str>,
    notes: PyStr,
) -> Step<Decision> {
    let (role, route) = resolve_or_park(st, obs, c.number, "implementer", attempt, last_vendor)?;
    if let Some(integ) = st.log.open_integration(c.number) {
        return integrate_attempt(st, obs, c, integ, attempt, &role, route, notes);
    }
    let mut r = Request::new(c.number, "implement", attempt, &role, route);
    r.notes = notes;
    request(st, obs, c, r)
}

/// The next attempt at the card's open integration (E4): a fresh integrate worker on the
/// attempt's rung, briefed with the same record and the checkout as it stands. On a Claude
/// route, as every integrate is (`claude_route`); with none the card is parked.
#[allow(clippy::too_many_arguments)]
fn integrate_attempt(
    st: &RunState,
    obs: &Observations,
    c: &CardState,
    integ: &events::IntegrationRecorded,
    attempt: i64,
    role: &str,
    mut route: Route,
    notes: PyStr,
) -> Step<Decision> {
    if route.vendor != "claude" {
        match claude_route(st, obs, c.number, role, attempt)? {
            Some(found) => route = found,
            None => return Ok(park(c.number, "integration needs a Claude worker".into())),
        }
    }
    let mut r = Request::new(c.number, "integrate", attempt, role, route);
    r.extra = integrate_extra(st, c, integ.onto.as_deref(), &[])?;
    r.notes = notes;
    request(st, obs, c, r)
}

/// A fresh worker on the next rung of the ladder, with the previous report in its brief
/// (`_escalate`).
fn escalate(
    st: &RunState,
    obs: &Observations,
    c: &CardState,
    why: PyStr,
    review: Option<&Dispatch>,
    label: &str,
) -> Step<Decision> {
    let implementers = st
        .log
        .card_dispatches(c.number, None, Some(&IMPLEMENTER_KINDS));
    let Some(last) = implementers.iter().max_by_key(|d| d.seq()) else {
        return fail("max() arg is an empty sequence".into());
    };
    let attempt = last.attempt();
    let mut lines: Vec<PyStr> = vec!["## Previous attempt".into(), "".into()];
    let mut said = PyStr::from(format!("Attempt {attempt} on this card "));
    said.push(&why);
    said.push_str(if st.log.open_integration(c.number).is_some() {
        // Nothing of an open integration is committed: what the attempt did is in the checkout.
        ". Read what it reported before you start; the workspace is as it left it, with \
         nothing committed. Keep what is sound and resolve what is left."
    } else {
        ". Read what it reported before you start; the card branch holds its commits. Keep \
         what is sound and fix or replace the rest."
    });
    lines.extend([said, "".into()]);
    for (name, d) in [("Its report", Some(last)), (label, review)] {
        if let Some(d) = d.filter(|d| d.result.is_some()) {
            let mut line = PyStr::from(format!("- {name}: "));
            line.push(&report_copy(d));
            lines.push(line);
        }
    }
    let notes = PyStr::join(&lines, "\n");
    start_attempt(st, obs, c, attempt + 1, Some(last.vendor()), notes)
}

/// The attempt's latest implementer-side dispatch with a worker, requested before
/// `before_seq` (`_last_implementer`).
fn last_implementer<'l>(
    st: &'l RunState,
    card: u32,
    attempt: i64,
    before_seq: u64,
) -> Step<Dispatch<'l>> {
    st.log
        .card_dispatches(card, Some(attempt), Some(&IMPLEMENTER_KINDS))
        .into_iter()
        .filter(|d| d.started.is_some() && d.seq() < before_seq)
        .max_by_key(Dispatch::seq)
        .ok_or_else(|| {
            Box::new(Decision::Fail(Error::msg(format!(
                "card {card}: no implementer worker in attempt {attempt}"
            ))))
        })
}

/// A review of the implementer's work (`_request_review`).
fn request_review(
    st: &RunState,
    obs: &Observations,
    c: &CardState,
    implementer: &Dispatch,
) -> Step<Decision> {
    let (role, route) =
        resolve_or_park(st, obs, c.number, "reviewer", 1, Some(implementer.vendor()))?;
    let tip = implementer
        .result
        .and_then(|r| r.tip.clone())
        .filter(|t| !t.is_empty())
        .or_else(|| c.tip.clone());
    let base = card_base(st, obs, c)?;
    let mut r = Request::new(c.number, "review", implementer.attempt(), &role, route);
    r.extra = extra(vec![
        (
            "diff_range",
            format!("{base}..{}", tip.as_deref().unwrap_or("None")).into(),
        ),
        ("implementer_report", report_copy(implementer)),
    ]);
    request(st, obs, c, r)
}

/// The fix round's implementer, resumed with the findings (`_request_fix`).
fn request_fix(st: &RunState, obs: &Observations, c: &CardState) -> Step<Decision> {
    let rounds: Vec<&events::FixRound> = st
        .log
        .events
        .iter()
        .filter_map(|e| match e {
            Event::FixRound(f) if is_card(f.card.as_ref(), c.number) => Some(f),
            _ => None,
        })
        .collect();
    let Some(fix) = rounds.last() else {
        return fail("list index out of range".into());
    };
    let attempt = fix.attempt.unwrap_or_default();
    let implementer = last_implementer(st, c.number, attempt, fix.seq)?;
    let mut r = Request::new(
        c.number,
        "fix",
        attempt,
        implementer.role(),
        implementer.route(),
    );
    let round = fix.n.map_or_else(|| "None".to_string(), |n| n.to_string());
    r.extra = PyMap(vec![
        ("findings".into(), fix.findings.clone()),
        ("round".into(), Some(round.into())),
    ]);
    r.resume = Some(implementer.id().to_string());
    request(st, obs, c, r)
}

/// A dispatch whose worker has not reported (`_in_flight`): the dispatch action until a worker
/// is known to exist, then `wait` until its deadline, then `stop_worker`. A Codex dispatch's
/// result is the runner's `result.json`, recorded as soon as it is there.
fn in_flight(st: &RunState, obs: &Observations, d: &Dispatch) -> Step<Decision> {
    let Some(started) = d.started else {
        let action = dispatch_action(st, obs, d)?;
        return Ok(Decision::Act(Action::Dispatch(Box::new(action))));
    };
    let codex = d.vendor() == "codex";
    let orphan = codex && st.log.gone(d);
    let reconciled = given(&started.reconciled).copied().unwrap_or(false);
    let deadline = started.deadline.clone().unwrap_or_default();
    let stop_codex = || {
        Action::StopWorker(StopWorkerAction {
            action: tag::StopWorker,
            dispatch_id: d.id().to_string(),
            worker_id: started.worker_id.clone(),
            vendor: "codex",
            record_result: false,
            reason: None,
        })
    };
    if codex {
        let Some(result) = obs.codex_results.get(d.id()) else {
            return need(Need::CodexResult(d.id().to_string()));
        };
        if result.is_some() {
            let then = if orphan || reconciled || obs.now < parse_time(&deadline)? {
                None
            } else {
                // The runner finished, but this session's proxy is still out past the
                // deadline: stop it.
                Some(stop_codex())
            };
            return Ok(Decision::StoreCodex {
                dispatch_id: d.id().to_string(),
                then,
            });
        }
    }
    if obs.now < parse_time(&deadline)? {
        let whose = d.whose();
        let reason = if orphan {
            format!(
                "the Codex worker for {whose} outlived an earlier supervisor session; no \
                 completion notice comes for it, and the timer reports its result"
            )
        } else {
            format!("{} worker for {whose} is running", d.kind())
        };
        return Ok(Decision::Act(Action::Wait(WaitAction {
            action: tag::Wait,
            dispatch_id: d.id().to_string(),
            worker_id: started.worker_id.clone(),
            deadline: started.deadline.clone(),
            reply_file: reply_file(st, d)?,
            reason,
        })));
    }
    if codex {
        // A runner that finished before the cancel keeps its own status (the proxy only hung);
        // no agent of this session runs a reconciled one, so there is nothing to stop.
        return Ok(Decision::StopCodex {
            dispatch_id: d.id().to_string(),
            then: (!reconciled).then(stop_codex),
        });
    }
    if reconciled {
        return Ok(Decision::StoreInterrupted {
            dispatch_id: d.id().to_string(),
            charge: false,
        });
    }
    Ok(Decision::Act(Action::StopWorker(StopWorkerAction {
        action: tag::StopWorker,
        dispatch_id: d.id().to_string(),
        worker_id: started.worker_id.clone(),
        vendor: "claude",
        record_result: true,
        reason: None,
    })))
}

/// The scratch folder's card component of a dispatch.
fn scratch_card(d: &Dispatch) -> Option<i64> {
    d.req.card.as_ref().and_then(CardRef::number)
}

/// Where the supervisor writes the worker's reply (`_reply_file`, R38).
fn reply_file(st: &RunState, d: &Dispatch) -> Step<PyStr> {
    let folder = scratch_dir(&st.run.ws, scratch_card(d), d.id())?;
    Ok(path_text(&folder.join(REPLY_FILE)))
}

/// The dispatch line the Codex proxy runs (`_codex_command`).
fn codex_command(st: &RunState, obs: &Observations, d: &Dispatch) -> Step<Vec<OsString>> {
    let req = d.req;
    let os = |s: &str| OsString::from(s);
    let text = |s: &Option<PyStr>| s.clone().unwrap_or_default().to_os();
    let mut cmd = vec![
        obs.cli.clone().into_os_string(),
        os("dispatch"),
        os("--run"),
        shown_absolute(&st.run.root).into_owned().into_os_string(),
        os("--dispatch-id"),
        os(d.id()),
    ];
    if let Some(card) = &req.card {
        cmd.extend([os("--card"), card.text().to_os()?]);
    }
    cmd.extend([
        os("--attempt"),
        os(&req.attempt.map_or_else(|| "None".into(), |a| a.to_string())),
        os("--role"),
        os(d.role()),
        os("--model"),
        os(req.model.as_deref().unwrap_or_default()),
        os("--effort"),
        os(req.effort.as_deref().unwrap_or_default()),
        os("--brief"),
        text(&req.brief)?,
        os("--report"),
        text(&req.report)?,
        os("--cwd"),
        crate::pytext::pure_path(st.run.ws.as_os_str()).into_os_string(),
        os("--kind"),
        os(d.kind()),
        os("--branch"),
        work_branch(st.run, &st.cards, d)?.to_os()?,
    ]);
    if let Some(session) = req.resume_session.as_ref().filter(|s| !s.is_empty()) {
        cmd.extend([os("--resume"), session.to_os()?]);
    }
    Ok(cmd)
}

/// The dispatch action for a requested dispatch (`_dispatch_action`).
fn dispatch_action(st: &RunState, obs: &Observations, d: &Dispatch) -> Step<DispatchAction> {
    let req = d.req;
    let brief = req.brief.clone().unwrap_or_default();
    let report = req.report.clone().unwrap_or_default();
    let (agent, agent_model, agent_effort, resume, message) = if d.vendor() == "codex" {
        let line = codex_command(st, obs, d)?;
        let message = dispatch_message(CODEX_AGENT, &brief, &report, Some(&line))?;
        (CODEX_AGENT.to_string(), None, None, None, message)
    } else {
        let agent = agent_for(d.role(), "claude")?;
        let resume = req
            .resume_worker
            .clone()
            .filter(|w| !w.is_empty())
            .map(|worker_id| Resume { worker_id });
        let message = dispatch_message(agent, &brief, &report, None)?;
        (
            agent.to_string(),
            req.model.clone(),
            req.effort.clone(),
            resume,
            message,
        )
    };
    let run_level = req.card.is_none();
    Ok(DispatchAction {
        action: tag::Dispatch,
        dispatch_id: d.id().to_string(),
        kind: req.dispatch_kind.clone(),
        card: req.card.clone(),
        attempt: req.attempt,
        role: req.role.clone(),
        agent,
        agent_model,
        agent_effort,
        route: RouteView {
            vendor: req.vendor.clone(),
            model: req.model.clone(),
            effort: req.effort.clone(),
        },
        message,
        brief: req.brief.clone(),
        report: req.report.clone(),
        resume,
        reply_file: reply_file(st, d)?,
        deadline: format_time(obs.now + budget_seconds(req, obs.minute_seconds)),
        gate: run_level.then(|| given(&req.gate).cloned()),
        wave: run_level.then(|| given(&req.wave).copied()),
    })
}

/// The dispatch action `next` prints for `d` (`dispatch_action`), for the guard's list of what
/// the engine has issued (`engine::issued`), so that the two are the same code.
pub(super) fn issued_action(
    st: &RunState,
    obs: &Observations,
    d: &Dispatch,
) -> crate::error::Result<DispatchAction> {
    dispatch_action(st, obs, d).map_err(|decision| match *decision {
        Decision::Fail(e) => e,
        other => Error::msg(format!(
            "the dispatch action for {} can't be composed: {other:?}",
            d.id()
        )),
    })
}

// -- after a result ------------------------------------------------------------

/// A dispatch's result, acted on (`_after_result`).
fn after_result(st: &RunState, obs: &Observations, c: &CardState, d: &Dispatch) -> Step<Decision> {
    let r = d.result.expect("after_result is called with a result");
    if d.req.refs.is_some() && !workspace_kept(st, obs, d)? {
        // The result is void: what the worker changed was kept and undone, and the same kind
        // is requested again (or the card parked).
        return after_void(st, obs, c, d);
    }
    if IMPLEMENTER_KINDS.contains(&d.kind()) {
        // A rebase, merge or cherry-pick left in progress is the worker's failure: its state
        // is kept and cleared, and the dispatch counts as BLOCKED (environment).
        if st.log.broken_dispatches().contains(d.id()) {
            return worker_failed(st, obs, c, d);
        }
        if let Some(branch) = c.branch.as_ref().filter(|b| !b.is_empty()) {
            match &obs.operation {
                None => return need(Need::Operation),
                Some(Some(_)) => {
                    return Ok(Decision::LeftOperation {
                        dispatch_id: d.id().to_string(),
                        branch: branch.clone(),
                    });
                }
                Some(None) => {}
            }
        }
    }
    // D23: the handback left the card's integration with a conflict leadhand can't verify, so
    // it waits on the operator, whatever the worker reported: the step is not issued again,
    // nothing escalates and the ladder doesn't move. Once the tree the operator acknowledged
    // is committed (D27, `step`), their word has settled the integration, and the card goes
    // on from that commit as after any integration (`after_integrate`), whatever the worker
    // reported. Only a question still goes its way (below): its answer is the other way on,
    // and the answer's dispatch ends the wait.
    if r.status.as_deref() != Some("QUESTION") {
        if let Some((_, integ, open)) = waiting(st).filter(|(held, ..)| held.number == c.number) {
            return Ok(Decision::End(Ending {
                blocked: Some(Blocked::DecisionNeeded),
                why: super::acknowledge::integration_reasons(&st.run.root, &obs.cli, integ, open),
                ..Ending::default()
            }));
        }
        if committed_on_acknowledgment(st, d, r) {
            return after_integrate(st, obs, c, d);
        }
    }
    // An interruption, or a block the operator acknowledged (D27): the same step again.
    if st.log.interrupted(d) {
        return recovery::after_interrupted(st, obs, c, d);
    }
    if d.kind() == "verify" {
        return match r.result.as_deref() {
            Some("pass") => {
                // `d.req["extra"]["tip"]`.
                let Some(tip) = d.extra().get(&PyStr::from("tip")).cloned() else {
                    return fail("KeyError: 'tip'".into());
                };
                accept(st, obs, c.number, tip.map(|t| t.lossy().into_owned()))
            }
            Some("fail") => escalate(
                st,
                obs,
                c,
                "failed the deck's checks after integration".into(),
                Some(d),
                "The verifier's report",
            ),
            _ => worker_failed(st, obs, c, d),
        };
    }
    if REVIEW_KINDS.contains(&d.kind()) {
        if let Some(verdict) = r
            .verdict
            .as_deref()
            .filter(|v| matches!(*v, "clean" | "defects"))
        {
            return Ok(append(Event::VerdictRecorded(events::VerdictRecorded {
                card: Some(CardRef::Number(c.number.into())),
                verdict: Some(verdict.to_string()),
                findings: Some(report_copy(d)),
                dispatch_id: Some(d.id().to_string()),
                ..events::VerdictRecorded::default()
            })));
        }
        return worker_failed(st, obs, c, d);
    }
    match r.status.as_deref() {
        Some("READY") => {
            if integrate_origin(st, Some(*d)).is_some() {
                return after_integrate(st, obs, c, d);
            }
            if let Some(fix) = st.log.fix_round(c.number, d.attempt(), Some(d.seq())) {
                return after_fix(st, obs, c, d, fix);
            }
            let card = st.run.card(c.number)?;
            let tip = r
                .tip
                .clone()
                .filter(|t| !t.is_empty())
                .or_else(|| c.tip.clone());
            if st.run.config.run.card_review == "by-risk"
                && card.risk == "low"
                && !card.hard
                && tip != attempt_start_tip(st, c, d.attempt())
            {
                return accept(st, obs, c.number, tip);
            }
            request_review(st, obs, c, d)
        }
        Some("QUESTION") => {
            let ruling = st.log.events.iter().find_map(|e| match e {
                Event::Ruling(r) if r.dispatch_id.as_deref() == Some(d.id()) => Some(r),
                _ => None,
            });
            let Some(ruling) = ruling else {
                let report = report_copy(d);
                let Some(text) = obs.texts.get(&report) else {
                    return need(Need::Text(report));
                };
                return Ok(Decision::Act(Action::Answer(AnswerAction {
                    action: tag::Answer,
                    card: c.number,
                    dispatch_id: d.id().to_string(),
                    worker_id: d.started.and_then(|s| s.worker_id.clone()),
                    report,
                    question: question(text.as_deref().unwrap_or_default()).into(),
                })));
            };
            let mut r = Request::new(c.number, "answer", d.attempt(), d.role(), d.route());
            r.extra = PyMap(vec![("ruling".into(), ruling.text.clone())]);
            r.resume = Some(d.id().to_string());
            request(st, obs, c, r)
        }
        Some("SPENT") => escalate(
            st,
            obs,
            c,
            "ended SPENT".into(),
            None,
            "The review findings",
        ),
        _ => worker_failed(st, obs, c, d),
    }
}

/// Where the card branch stood when the attempt's first implementer-side dispatch was
/// requested, else the card's base (`_attempt_start_tip`). A READY at that tip changed
/// nothing: with `card_review = "by-risk"` it still goes to review (I8).
fn attempt_start_tip(st: &RunState, c: &CardState, attempt: i64) -> Option<String> {
    let first = st
        .log
        .card_dispatches(c.number, Some(attempt), Some(&IMPLEMENTER_KINDS))
        .into_iter()
        .min_by_key(Dispatch::seq);
    first
        .and_then(|d| given(&d.req.start_tip).cloned())
        .filter(|t| !t.is_empty())
        .or_else(|| c.base.clone())
}

/// BLOCKED from any worker, or a reviewer that ended without a verdict (`_worker_failed`): a
/// usage limit ends the run blocked; the same step is dispatched again once; a second such
/// ending ends the run blocked (environment), or for a missing verdict parks the card.
fn worker_failed(st: &RunState, obs: &Observations, c: &CardState, d: &Dispatch) -> Step<Decision> {
    let r = d.result.expect("worker_failed is called with a result");
    let broken = st.log.broken_dispatches();
    let head_of = |x: &Dispatch| -> (String, String) {
        if broken.contains(x.id()) {
            return ("BLOCKED".into(), "environment".into());
        }
        let r = x.result.expect("only results are judged");
        (
            r.status.clone().unwrap_or_default(),
            r.blocked_by.clone().unwrap_or_default(),
        )
    };
    let (status, blocked_by) = head_of(d);
    let ended_after = st
        .log
        .events
        .iter()
        .any(|e| matches!(e, Event::Outcome(o) if o.seq > r.seq));
    if !ended_after {
        if status == "BLOCKED" && blocked_by == "usage limit" {
            return Ok(Decision::End(Ending {
                blocked: Some(Blocked::ProviderCapacity),
                ..Ending::default()
            }));
        }
        // The budget restarts only after an ending the run was resumed from.
        let since = st.log.reopened_since();
        let voided = st.log.voided();
        let same: Vec<Dispatch> = st
            .log
            .card_dispatches(c.number, Some(d.attempt()), Some(&[d.kind()]))
            .into_iter()
            .filter(|x| {
                x.result.is_some_and(|xr| xr.seq > since)
                    && !st.log.interrupted(x)
                    && !voided.contains(x.id())
            })
            .collect();
        if status == "BLOCKED" {
            let failures = same
                .iter()
                .filter(|x| {
                    let h = head_of(x);
                    h != ("BLOCKED".into(), "usage limit".into()) && h.0 == "BLOCKED"
                })
                .count();
            if failures >= 2 {
                return Ok(Decision::End(Ending {
                    blocked: Some(Blocked::Environment),
                    ..Ending::default()
                }));
            }
        } else {
            let failures = same
                .iter()
                .filter(|x| {
                    let xr = x.result.expect("filtered on results");
                    head_of(x).0 != "BLOCKED" && xr.verdict.is_none() && xr.result.is_none()
                })
                .count();
            if failures >= 2 {
                let what = if d.kind() == "verify" {
                    "a result"
                } else {
                    "a verdict"
                };
                let reason = format!("{} ended {status} twice without {what}", d.kind());
                return Ok(park(c.number, reason.into()));
            }
        }
    }
    let mut again = Request::new(c.number, d.kind(), d.attempt(), d.role(), d.route());
    again.extra = d.extra();
    again.notes = d.notes();
    again.resume = st
        .log
        .dispatch(d.req.resumes.as_deref())
        .map(|x| x.id().to_string());
    request(st, obs, c, again)
}

/// After a review's verdict (`_after_verdict`): clean is accepted; defects get one fix round,
/// then a fresh worker on the next rung.
fn after_verdict(st: &RunState, obs: &Observations, c: &CardState) -> Step<Decision> {
    let verdict = st.log.events.iter().rev().find_map(|e| match e {
        Event::VerdictRecorded(v) if is_card(v.card.as_ref(), c.number) => Some(v),
        _ => None,
    });
    let Some(verdict) = verdict else {
        return fail("list index out of range".into());
    };
    let Some(review) = st.log.dispatch(verdict.dispatch_id.as_deref()) else {
        return fail(format!(
            "card {}: the review {} of its verdict is not recorded",
            c.number,
            verdict.dispatch_id.as_deref().unwrap_or("None")
        ));
    };
    let attempt = review.attempt();
    if c.verdict.as_deref() == Some("clean") {
        return accept(st, obs, c.number, c.tip.clone());
    }
    if st.log.fix_round(c.number, attempt, None).is_none() {
        return Ok(append(Event::FixRound(events::FixRound {
            card: Some(CardRef::Number(c.number.into())),
            n: Some(c.fix_rounds + 1),
            attempt: Some(attempt),
            pre_tip: c.tip.clone(),
            findings: c.findings.clone(),
            review: Some(review.id().to_string()),
            ..events::FixRound::default()
        })));
    }
    escalate(
        st,
        obs,
        c,
        "still had review defects after its fix round".into(),
        Some(&review),
        "The review findings",
    )
}

/// A READY in the fix round (`_after_fix`): production changes get a narrow re-review; a fix
/// that only touched tests and docs gets the supervisor's diff check.
fn after_fix(
    st: &RunState,
    obs: &Observations,
    c: &CardState,
    d: &Dispatch,
    fix: &events::FixRound,
) -> Step<Decision> {
    let pre = fix.pre_tip.clone().filter(|p| !p.is_empty());
    let tip = d
        .result
        .and_then(|r| r.tip.clone())
        .filter(|t| !t.is_empty())
        .or_else(|| c.tip.clone());
    let changed = match (&pre, &tip) {
        (Some(pre), Some(tip)) if pre != tip && !tip.is_empty() => {
            let key = (pre.clone(), tip.clone());
            match obs.changed.get(&key) {
                Some(paths) => paths.clone(),
                None => return need(Need::Changed(key.0, key.1)),
            }
        }
        _ => Vec::new(),
    };
    if changed.iter().any(|p| !is_test_or_doc_path(p)) {
        let Some(review) = st.log.dispatch(fix.review.as_deref()) else {
            return fail(format!(
                "card {}: the review {} of its fix round is not recorded",
                c.number,
                fix.review.as_deref().unwrap_or("None")
            ));
        };
        let base = card_base(st, obs, c)?;
        let mut r = Request::new(
            c.number,
            "rereview",
            d.attempt(),
            review.role(),
            review.route(),
        );
        r.resume = Some(review.id().to_string());
        r.extra = PyMap(vec![
            (
                "diff_range".into(),
                Some(format!("{base}..{}", tip.as_deref().unwrap_or("None")).into()),
            ),
            ("findings".into(), fix.findings.clone()),
            ("implementer_report".into(), Some(report_copy(d))),
        ]);
        return request(st, obs, c, r);
    }
    let check = st.log.events.iter().find_map(|e| match e {
        Event::DiffChecked(k) if k.dispatch_id.as_deref() == Some(d.id()) => Some(k),
        _ => None,
    });
    if let Some(check) = check {
        if check.ok == Some(true) {
            return accept(st, obs, c.number, tip);
        }
        let mut why = PyStr::from("had its fix rejected by the diff check: ");
        why.push(&check.note.clone().unwrap_or_default());
        return escalate(st, obs, c, why, None, "The review findings");
    }
    Ok(Decision::CheckDiff(DiffCheck {
        card: c.number,
        dispatch_id: d.id().to_string(),
        pre,
        tip,
        changed,
        findings: fix.findings.clone(),
    }))
}

/// The run's ending while a Claude handback stays blocked (`Log::unaccounted_handbacks`,
/// design D19): blocked (environment), naming each such dispatch with what its result records
/// was not accounted for. `None` when there is none.
fn unaccounted_handbacks(st: &RunState) -> Option<Ending> {
    let why: Vec<PyStr> = st
        .log
        .unaccounted_handbacks()
        .map(|d| {
            let recorded = d.result.and_then(|r| given(&r.commit_error));
            super::acknowledge::blocked_reason(d.id(), recorded)
        })
        .collect();
    (!why.is_empty()).then(|| Ending {
        blocked: Some(Blocked::Environment),
        why,
        ..Ending::default()
    })
}

/// The integrate dispatch `d` is, or that `d` answers or continues, through any chain
/// (`_integrate_origin`, `Log::integrate_origin`).
fn integrate_origin<'l>(st: &'l RunState, d: Option<Dispatch<'l>>) -> Option<Dispatch<'l>> {
    st.log.integrate_origin(d)
}

// -- violations ------------------------------------------------------------------

/// Whether the worker left what its dispatch guards as it found it (`_workspace_kept`'s
/// `_void`): for a reviewer or verifier the card tip, a clean workspace and the run's refs; for
/// an implementer-side worker the run branch. A change found now, or one recorded and not
/// restored yet (a crash between the two phases), is recorded, kept and undone first
/// (`Decision::Void`); then the result is void, `false`.
fn workspace_kept(st: &RunState, obs: &Observations, d: &Dispatch) -> Step<bool> {
    let mine: Vec<&events::Violation> = st
        .log
        .check_violations()
        .filter(|v| given(&v.dispatch_id).map(String::as_str) == Some(d.id()))
        .collect();
    let stage = |s: &str| mine.iter().any(|v| v.stage.as_deref() == Some(s));
    if mine.is_empty() {
        return match obs.guards.get(d.id()) {
            None => need(Need::Guard(d.id().to_string())),
            Some(None) => Ok(true),
            Some(Some(found)) => Err(Box::new(Decision::Void {
                dispatch_id: d.id().to_string(),
                found: Some(Box::new(found.clone())),
            })),
        };
    }
    if !stage("found") {
        // `next(e for e in mine if e.get("stage") == "found")`.
        return fail("StopIteration".into());
    }
    if !stage("restored") {
        return Err(Box::new(Decision::Void {
            dispatch_id: d.id().to_string(),
            found: None,
        }));
    }
    Ok(false)
}

/// What follows a voided result (`_workspace_kept`): the same kind again on the same route,
/// with a fresh worker for a check (R33) and the voided dispatch's resume chain for an
/// implementer-side step, the warning added to its brief. After `VIOLATION_CAP` voided runs of
/// the kind since the card was last unparked, the card is parked instead, and unparking it
/// re-runs the kind (R32).
fn after_void(st: &RunState, obs: &Observations, c: &CardState, d: &Dispatch) -> Step<Decision> {
    let since = st
        .log
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Unparked(u) if is_card(u.card.as_ref(), c.number) => Some(u.seq),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let count: Vec<&events::Violation> = st
        .log
        .check_violations()
        .filter(|v| {
            v.stage.as_deref() == Some("found")
                && is_card(given(&v.card), c.number)
                && given(&v.dispatch_kind).map(String::as_str) == Some(d.kind())
                && v.seq > since
        })
        .collect();
    if count.len() > VIOLATION_CAP {
        // `sorted({...})`: WTF-8 order is code point order.
        let mut paths: Vec<PyStr> = count
            .iter()
            .flat_map(|v| given(&v.paths).into_iter().flatten())
            .cloned()
            .collect();
        paths.sort();
        paths.dedup();
        // The refs outside the run a worker moved are named with the run's own it moved.
        let mut refs: Vec<PyStr> = count
            .iter()
            .flat_map(|v| given(&v.refs).into_iter().flat_map(|r| r.0.iter()))
            .map(|(name, _)| name.clone())
            .chain(count.iter().flat_map(|v| outside_ref_names(v)))
            .collect();
        refs.sort();
        refs.dedup();
        let mut reason = if paths.is_empty() {
            PyStr::from(format!("{} workers move refs: ", d.kind()))
        } else {
            PyStr::from("checks change tracked files: ")
        };
        reason.push(&PyStr::join(
            if paths.is_empty() { &refs } else { &paths },
            ", ",
        ));
        return Ok(append(Event::Parked(events::Parked {
            card: Some(CardRef::Number(c.number.into())),
            reason: Some(reason),
            cap_dispatch: Some(Some(d.id().to_string())),
            cap_kind: Some(Some(d.kind().to_string())),
            ..events::Parked::default()
        })));
    }
    let mut r = Request::new(c.number, d.kind(), d.attempt(), d.role(), d.route());
    r.extra = d.extra();
    r.notes = voided_notes(&d.notes());
    if IMPLEMENTER_KINDS.contains(&d.kind()) {
        r.resume = st
            .log
            .dispatch(d.req.resumes.as_deref())
            .map(|x| x.id().to_string());
    }
    request(st, obs, c, r)
}

// -- acceptance and integration --------------------------------------------------------

/// Accepts a card at `target` (`_accept`): a card branch that does not contain the run tip is
/// integrated first, and a card that was integrated is accepted only at a tip a verify passed
/// on (a verify of it is requested otherwise). Then the run branch is fast-forwarded to it.
fn accept(st: &RunState, obs: &Observations, card: u32, target: Option<String>) -> Step<Decision> {
    let Some(target) = target.filter(|t| !t.is_empty()) else {
        return fail(format!("card {card}: no tip to accept"));
    };
    // `fold_cards(events, ctx.numbers)[card]`.
    let Some(c) = st.cards.get(&card) else {
        return fail(format!("KeyError: {card}"));
    };
    let branch = card_branch(st.run, c);
    match obs.needs_integration.get(&branch) {
        None => return need(Need::NeedsIntegration(branch)),
        Some(true) => return Ok(Decision::Integrate { card }),
        Some(false) => {}
    }
    if integrated(st, card) && !verified(st, card, &target) {
        return request_verify(st, obs, c, target);
    }
    Ok(Decision::Accept {
        card,
        target: Some(target),
    })
}

/// Whether a verify of exactly `target` passed, and was not voided (`_verified`).
fn verified(st: &RunState, card: u32, target: &str) -> bool {
    let voided = st.log.voided();
    let target = PyStr::from(target);
    st.log.dispatches().any(|d| {
        d.kind() == "verify"
            && d.is_card(card)
            && d.extra().get(&PyStr::from("tip")).cloned().flatten() == Some(target.clone())
            && d.result
                .is_some_and(|r| r.result.as_deref() == Some("pass"))
            && !voided.contains(d.id())
    })
}

/// A verifier on the integrated card's tip, which must pass before it is accepted
/// (`_request_verify`).
fn request_verify(
    st: &RunState,
    obs: &Observations,
    c: &CardState,
    target: String,
) -> Step<Decision> {
    let (role, route) = resolve_or_park(st, obs, c.number, "verifier", 1, None)?;
    let mut r = Request::new(c.number, "verify", c.attempt.max(1), &role, route);
    r.extra = extra(vec![("tip", target.into())]);
    request(st, obs, c, r)
}

/// The card is integrating and nothing is dispatched for the step (`_integration_step`):
/// rebase (again, after a crash), dispatch an integrate attempt for a conflict, or re-review a
/// rebased card.
fn integration_step(st: &RunState, obs: &Observations, c: &CardState) -> Step<Decision> {
    let steps: Vec<&Event> = st
        .log
        .events
        .iter()
        .filter(|e| {
            matches!(
                e,
                Event::IntegrationStarted(_) | Event::Rebased(_) | Event::Conflict(_)
            ) && is_card(e.card(), c.number)
        })
        .collect();
    if !steps
        .iter()
        .any(|e| matches!(e, Event::IntegrationStarted(_)))
    {
        return fail("list index out of range".into());
    }
    match steps.last() {
        Some(Event::Conflict(conflict)) => request_integrate(st, obs, c, conflict),
        Some(Event::Rebased(rebased)) => request_integration_review(st, obs, c, rebased),
        _ => Ok(Decision::Rebase { card: c.number }),
    }
}

/// After a conflict, an integrate attempt on the route of the card's last implementer attempt
/// (not escalated) (`_request_integrate`). No worker rebases: leadhand records the integration
/// and writes its replay first (`request`), and the worker resolves it in the workspace (E4).
/// An integrate runs on a Claude route, whose handback leadhand commits itself: a Codex route
/// integrates on the role's Claude route, a card's pin set aside (`claude_route`); with no
/// Claude worker the card is parked, before anything is recorded or written.
fn request_integrate(
    st: &RunState,
    obs: &Observations,
    c: &CardState,
    conflict: &events::Conflict,
) -> Step<Decision> {
    let empty = || fail("max() arg is an empty sequence".into());
    let Some(last) = st
        .log
        .card_dispatches(c.number, None, Some(&IMPLEMENTER_KINDS))
        .into_iter()
        .max_by_key(Dispatch::seq)
    else {
        return empty();
    };
    let Some(top) = st
        .log
        .card_dispatches(c.number, None, None)
        .iter()
        .map(Dispatch::attempt)
        .max()
    else {
        return empty();
    };
    let extra = integrate_extra(
        st,
        c,
        conflict.onto.as_deref(),
        conflict.paths.as_deref().unwrap_or_default(),
    )?;
    let mut route = last.route();
    if route.vendor != "claude" {
        match claude_route(st, obs, c.number, last.role(), 1)? {
            Some(found) => route = found,
            None => return Ok(park(c.number, "integration needs a Claude worker".into())),
        }
    }
    let mut r = Request::new(c.number, "integrate", top + 1, last.role(), route);
    r.extra = extra;
    request(st, obs, c, r)
}

/// `role`'s Claude route for an integration of `card`, on `attempt`'s rung, a card's pin set
/// aside: a card pinned to Codex still integrates on Claude. `None` when Claude is not
/// installed or the role has no Claude route there.
fn claude_route(
    st: &RunState,
    obs: &Observations,
    card: u32,
    role: &str,
    attempt: i64,
) -> Step<Option<Route>> {
    if !obs.installed.iter().any(|v| v == "claude") {
        return Ok(None);
    }
    let mut pinless = st.run.card(card)?.clone();
    pinless.route_pin = None;
    let only = ["claude".to_string()];
    let found = resolve(
        &st.run.config,
        &RouteRequest {
            role,
            card: Some(&pinless),
            attempt,
            last_implementer_vendor: None,
            installed: &only,
            security: false,
            profile: st.run.deck.profile.as_deref(),
        },
    );
    Ok(found
        .ok()
        .map(|res| res.route)
        .filter(|route| route.vendor == "claude"))
}

/// What an integrate's request records of its integration: the run tip, the conflicting paths
/// Git's rebase named (the brief's own list is written from the integration's record, with
/// the files of each side: `integrate::brief_values`), and what the card and the cards
/// accepted since it was cut are for.
fn integrate_extra(
    st: &RunState,
    c: &CardState,
    onto: Option<&str>,
    paths: &[PyStr],
) -> Step<PyMap<Option<PyStr>>> {
    let card = st.run.card(c.number)?;
    let Some(cut) = st
        .log
        .events
        .iter()
        .filter_map(|e| match e {
            Event::CardCut(k) if is_card(k.card.as_ref(), c.number) => Some(k.seq),
            _ => None,
        })
        .max()
    else {
        return fail("max() arg is an empty sequence".into());
    };
    let numbers = st.run.numbers();
    let mut landed = Vec::new();
    for e in &st.log.events {
        if let Event::Accepted(a) = e
            && a.seq > cut
            && let Some(CardRef::Number(n)) = a.card
            && n != i64::from(c.number)
            && let Some(n) = u32::try_from(n).ok().filter(|n| numbers.contains(n))
        {
            let x = st.run.card(n)?;
            landed.push(format!("card {} ({}): {}", x.number, x.title, x.done_when));
        }
    }
    let run_intent = if landed.is_empty() {
        "(no card was accepted since this card was cut)".to_string()
    } else {
        landed.join("; ")
    };
    let conflicts = if paths.is_empty() {
        PyStr::from("(Git named no conflicting path)")
    } else {
        PyStr::join(paths, ", ")
    };
    Ok(PyMap(vec![
        ("run_tip".into(), onto.map(PyStr::from)),
        ("conflicts".into(), Some(conflicts)),
        (
            "card_intent".into(),
            Some(format!("card {} ({}): {}", card.number, card.title, card.done_when).into()),
        ),
        ("run_intent".into(), Some(run_intent.into())),
    ]))
}

/// Re-reviews the integrated diff with a fresh reviewer (`_request_integration_review`). Every
/// integrated card gets it, a low-risk card that `card_review = "by-risk"` let through without
/// a review included.
fn request_integration_review(
    st: &RunState,
    obs: &Observations,
    c: &CardState,
    rebased: &events::Rebased,
) -> Step<Decision> {
    let last = st
        .log
        .card_dispatches(c.number, None, Some(&IMPLEMENTER_KINDS))
        .into_iter()
        .filter(|d| d.result.is_some())
        .max_by_key(Dispatch::seq);
    let (role, route) = resolve_or_park(
        st,
        obs,
        c.number,
        "reviewer",
        1,
        last.as_ref().map(Dispatch::vendor),
    )?;
    let findings = st
        .log
        .events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::VerdictRecorded(v) if is_card(v.card.as_ref(), c.number) => Some(v),
            _ => None,
        })
        .and_then(|v| v.findings.clone())
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| "(none: no review findings before integration)".into());
    let onto = rebased.onto.as_deref().unwrap_or("None");
    let tip = rebased.tip.as_deref().unwrap_or("None");
    let notes = format!(
        "## Integration\n\nOther cards were accepted while this card waited, so its branch was \
         rebased onto the run tip {onto}. Review the integrated diff {onto}..{tip} as a whole. \
         The findings above are from the card's review before integration, if any; check that \
         the card still does what it should on top of the run tip."
    );
    let report = last
        .as_ref()
        .map(report_copy)
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "(none recorded)".into());
    let mut r = Request::new(c.number, "rereview", c.attempt.max(1), &role, route);
    r.extra = extra(vec![
        ("diff_range", format!("{onto}..{tip}").into()),
        ("findings", findings),
        ("implementer_report", report),
    ]);
    r.notes = notes.into();
    request(st, obs, c, r)
}

/// An integrate attempt (or an answer or continuation of one) reported READY: what its
/// handback did with the integration decides (E4, `integrate::handback`).
///
/// - Resolved, by leadhand's one commit: the card is `rebased` at that commit, which its
///   re-review follows; unless none of the card's changes is left on top of the run tip, when
///   a fresh worker on the next rung gets the card.
/// - Left open (a conflict unresolved, a report whose resolutions can't be read, a tree Git
///   would stage otherwise): the next integrate attempt, on the next rung, with the checkout
///   as it stands.
///
/// One left open with a conflict leadhand can't verify (D23) waits on the operator whatever
/// its worker reported (`after_result`), and the commit of the tree they acknowledge is
/// decided before any card's step (`step`). Once that commit is made, the dispatch comes here
/// whatever it reported but a question, its integration resolved.
///
/// An integrate an older leadhand dispatched, whose worker rebased, is judged as it was
/// (`after_rebasing_integrate`).
fn after_integrate(
    st: &RunState,
    obs: &Observations,
    c: &CardState,
    d: &Dispatch,
) -> Step<Decision> {
    let origin = integrate_origin(st, Some(*d));
    let Some(integ) = origin.as_ref().and_then(|o| st.log.integration_of(o)) else {
        return after_rebasing_integrate(st, obs, c, d);
    };
    let Some(id) = integ.id.as_deref() else {
        return fail("KeyError: 'id'".into());
    };
    let onto = integ.onto.clone().unwrap_or_default();
    if st.log.integration_resolved(id).is_some() {
        // The card branch is the run tip with the integration's commit on it, and whatever an
        // answer committed since: the tip the run recorded for the card (C5).
        let Some(tip) = c.tip.clone().filter(|t| !t.is_empty()) else {
            return fail(format!(
                "card {}: no tip recorded after its integration",
                c.number
            ));
        };
        let integ_tip = integ.tip.clone().unwrap_or_default();
        let old_base = integ.base.clone().unwrap_or_default();
        if !changed(obs, &old_base, &integ_tip)?.is_empty() && changed(obs, &onto, &tip)?.is_empty()
        {
            // Every conflict was settled for the run's side and nothing else of the card was
            // left: SPENT, not integrated.
            let mut why = PyStr::from(
                "ended SPENT: its integration left none of the card's changes on top of the run \
                 tip.",
            );
            why.push(&kept_on(integ.keep.as_ref()));
            return escalate(st, obs, c, why, None, "The review findings");
        }
        return Ok(append(Event::Rebased(events::Rebased {
            card: Some(CardRef::Number(c.number.into())),
            onto: Some(onto),
            tip: Some(tip),
            dispatch_id: Some(Some(d.id().to_string())),
            ..events::Rebased::default()
        })));
    }
    let mut why = PyStr::from("reported READY with the card's integration unresolved");
    match st.log.integration_left_open(id) {
        Some(open) => {
            let refused: Vec<PyStr> = open
                .refused
                .iter()
                .flatten()
                .map(|r| {
                    let mut item = r.path.clone().unwrap_or_default();
                    if !item.is_empty() {
                        item.push_str(": ");
                    }
                    item.push_str(&r.reason);
                    item
                })
                .collect();
            if let Some(error) = given(&open.error) {
                // No report, a `## Resolutions` that can't be read, or a tree Git would
                // stage otherwise: the handback's own words.
                why.push_str(": ");
                why.push(error);
            } else if !refused.is_empty() {
                why.push_str(" (");
                why.push(&PyStr::join(&refused, "; "));
                why.push_str(")");
            }
        }
        None => why.push_str(": its handback recorded no resolution"),
    }
    escalate(st, obs, c, why, None, "The review findings")
}

/// Where the card's commits before its integration are kept, as a sentence for the next
/// worker; empty with no keep ref.
fn kept_on(keep: Option<&PyStr>) -> PyStr {
    let mut kept = PyStr::default();
    if let Some(keep) = keep.filter(|k| !k.is_empty()) {
        kept.push_str(" The card's commits before integration are kept on ");
        kept.push(keep);
        kept.push_str(".");
    }
    kept
}

/// An integrate an older leadhand (0.3.0) dispatched, or an answer or continuation of one,
/// reported READY (`_after_integrate`): its worker rebased the card branch itself, so the
/// branch must now contain the run tip and still hold the card's changes. Then the card is
/// `rebased`, which its re-review follows; otherwise a fresh worker on the next rung gets the
/// card, told where its commits before integration are kept.
fn after_rebasing_integrate(
    st: &RunState,
    obs: &Observations,
    c: &CardState,
    d: &Dispatch,
) -> Step<Decision> {
    let Some(integ) = st.log.events.iter().rev().find_map(|e| match e {
        Event::IntegrationStarted(i) if is_card(i.card.as_ref(), c.number) => Some(i),
        _ => None,
    }) else {
        return fail("list index out of range".into());
    };
    let branch = card_branch(st.run, c);
    let onto = integ.onto.clone().unwrap_or_default();
    let kept = kept_on(integ.keep.as_ref());
    let why = |text: &str| {
        let mut why = PyStr::from(text);
        why.push(&kept);
        why
    };
    let key = (branch.clone(), onto.clone());
    match obs.contains.get(&key) {
        None => return need(Need::Contains(key.0, key.1)),
        Some(false) => {
            let why = why("reported READY without rebasing the card branch onto the run tip.");
            return escalate(st, obs, c, why, None, "The review findings");
        }
        Some(true) => {}
    }
    let tip = match d
        .result
        .and_then(|r| r.tip.clone())
        .filter(|t| !t.is_empty())
    {
        Some(tip) => tip,
        None => match obs.tips.get(&branch) {
            Some(tip) => tip.clone(),
            None => return need(Need::Tip(branch)),
        },
    };
    let integ_tip = integ.tip.clone().unwrap_or_default();
    let base_key = (PyStr::from(onto.as_str()), PyStr::from(integ_tip.as_str()));
    let Some(old_base) = obs.merge_bases.get(&base_key).cloned() else {
        return need(Need::MergeBase(base_key.0, base_key.1));
    };
    if !changed(obs, &old_base, &integ_tip)?.is_empty() && changed(obs, &onto, &tip)?.is_empty() {
        // The card's work vanished (`rebase --skip`, a reset to the run tip): SPENT, not
        // integrated.
        let why = why(
            "ended SPENT: its integration left none of the card's changes on top of the run tip.",
        );
        return escalate(st, obs, c, why, None, "The review findings");
    }
    Ok(append(Event::Rebased(events::Rebased {
        card: Some(CardRef::Number(c.number.into())),
        onto: Some(onto),
        tip: Some(tip),
        dispatch_id: Some(Some(d.id().to_string())),
        ..events::Rebased::default()
    })))
}

/// The paths changed between two commits, once observed.
fn changed(obs: &Observations, a: &str, b: &str) -> Step<Vec<PyStr>> {
    match obs.changed.get(&(a.to_string(), b.to_string())) {
        Some(paths) => Ok(paths.clone()),
        None => need(Need::Changed(a.to_string(), b.to_string())),
    }
}

/// Resumes a parked card the operator unparked (`_resume_unparked`): its last implementer
/// worker with the note as the answer when that worker can still be reached, else a fresh
/// worker on the card's attempt. A card the violation cap parked re-runs the kind it was
/// parked on, on the same route (R32).
fn resume_unparked(
    st: &RunState,
    obs: &Observations,
    c: &CardState,
    note: PyStr,
) -> Step<Decision> {
    let parks: Vec<&events::Parked> = st
        .log
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Parked(p) if is_card(p.card.as_ref(), c.number) => Some(p),
            _ => None,
        })
        .collect();
    let capped = parks
        .last()
        .and_then(|p| st.log.dispatch(given(&p.cap_dispatch).map(String::as_str)));
    if let (Some(capped), Some(last_park)) = (capped, parks.last()) {
        let earlier = capped.notes().strip_ascii(b"\n", false);
        let mut notes = earlier.clone();
        if !earlier.is_empty() {
            notes.push_str("\n\n");
        }
        notes.push_str("## The operator's note\n\nThis card was parked because ");
        notes.push(&last_park.reason.clone().unwrap_or_else(|| "None".into()));
        notes.push_str(". The operator resumed it with:\n\n");
        notes.push(&note);
        let mut r = Request::new(
            c.number,
            capped.kind(),
            capped.attempt(),
            capped.role(),
            capped.route(),
        );
        r.extra = capped.extra();
        r.notes = notes;
        if IMPLEMENTER_KINDS.contains(&capped.kind()) {
            r.resume = st
                .log
                .dispatch(capped.req.resumes.as_deref())
                .map(|x| x.id().to_string());
        }
        return request(st, obs, c, r);
    }
    let last = st
        .log
        .card_dispatches(c.number, None, Some(&IMPLEMENTER_KINDS))
        .into_iter()
        .filter(|d| d.started.is_some())
        .max_by_key(Dispatch::seq);
    if let Some(last) = last {
        let reachable = if last.vendor() == "claude" {
            let session = last
                .started
                .and_then(|s| s.session.clone())
                .filter(|s| !s.is_empty());
            session.is_some() && session == obs.session
        } else {
            last.result
                .and_then(|r| r.session_id.clone())
                .is_some_and(|s| !s.is_empty())
        };
        if reachable {
            let mut r = Request::new(
                c.number,
                "answer",
                last.attempt(),
                last.role(),
                last.route(),
            );
            r.extra = PyMap(vec![("ruling".into(), Some(note))]);
            r.resume = Some(last.id().to_string());
            return request(st, obs, c, r);
        }
    }
    let mut notes = PyStr::from(
        "## The operator's note\n\nThis card was parked; the operator resumed it with:\n\n",
    );
    notes.push(&note);
    start_attempt(st, obs, c, c.attempt.max(1), None, notes)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::config::load_config_from;
    use crate::state::decode_event;

    const DECK: &str = "# Deck: Demo deck\nSource: docs/plan.md\nBase: main @ BASE\n\
        Branch: leadhand/demo\nBuild: true\nTest: true\n\n\
        ## Card 1: Card number 1\n- Role: implementer\n- Hard: no\n- Risk: low\n\
        - Depends on: none\n- Allowed paths: src/, tests/\n\
        - Done when: the card's file exists and the tests pass\n- Stop if: the design has to change\n";

    /// A run of `DECK` with the given configuration, built without Git: the pure core never
    /// reaches the workspace.
    pub(in crate::engine) struct World {
        _dir: tempfile::TempDir,
        pub(in crate::engine) run: Run,
    }

    pub(in crate::engine) fn world(config_text: &str) -> World {
        let dir = tempfile::Builder::new()
            .prefix("lh core ")
            .tempdir()
            .unwrap();
        let root = dir.path().join("run");
        std::fs::create_dir_all(&root).unwrap();
        let base = "b".repeat(40);
        std::fs::write(root.join("deck.md"), DECK.replace("BASE", &base)).unwrap();
        let user = dir.path().join("user.toml");
        std::fs::write(&user, config_text).unwrap();
        let config = load_config_from(dir.path(), &user).unwrap();
        let paths = crate::state::run_paths(&root);
        let deck = crate::deck::parse_deck(&paths.deck).unwrap();
        let run = Run {
            root: root.clone(),
            paths,
            meta: PyMap::default(),
            run_id: Some("abc123abc123".into()),
            repo: dir.path().to_path_buf(),
            ws: dir.path().join("ws"),
            branch: "leadhand/demo".into(),
            base_sha: base,
            deck,
            config,
            worktree: Default::default(),
        };
        World { _dir: dir, run }
    }

    /// The events, each from `(kind, fields)`, numbered from 1.
    pub(in crate::engine) fn log(lines: &[(&str, &str)]) -> Log {
        let lines = lines
            .iter()
            .enumerate()
            .map(|(i, (kind, fields))| {
                let comma = if fields.is_empty() { "" } else { "," };
                let line = format!(
                    r#"{{"seq":{},"ts":"2026-11-14T00:00:00.000Z","kind":"{kind}"{comma}{fields}}}"#,
                    i + 1
                );
                decode_event(serde_json::from_str(&line).unwrap()).unwrap()
            })
            .collect();
        Log::new(lines)
    }

    pub(in crate::engine) fn obs(installed: &[&str]) -> Observations {
        Observations {
            now: 1_794_268_800.0,
            minute_seconds: 60.0,
            installed: installed.iter().map(|v| v.to_string()).collect(),
            run_tip: Some("b".repeat(40)),
            card_loop_only: true,
            cli: "/bin/leadhand".into(),
            operation: Some(None),
            ..Observations::default()
        }
    }

    pub(in crate::engine) const CUT: (&str, &str) = (
        "card_cut",
        r#""card":1,"branch":"leadhand/demo--card-1","base":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb""#,
    );

    pub(in crate::engine) fn requested(
        id: &str,
        kind: &str,
        attempt: i64,
        route: (&str, &str, &str),
    ) -> String {
        format!(
            r#""dispatch_id":"{id}","card":1,"attempt":{attempt},"dispatch_kind":"{kind}","role":"implementer","vendor":"{}","model":"{}","effort":"{}","brief":"/ws/.leadhand/1/{id}/brief.md","report":"/ws/.leadhand/1/{id}/report.md","extra":{{}},"notes":"","resumes":null,"resume_worker":null,"resume_session":null,"minutes":60,"refs":{{"refs/heads/leadhand/demo":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},"ref_scope":["refs/heads/leadhand/demo"],"start_tip":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","untracked":[]"#,
            route.0, route.1, route.2
        )
    }

    pub(in crate::engine) fn started(id: &str, worker: &str) -> String {
        format!(
            r#""dispatch_id":"{id}","worker_id":"{worker}","card":1,"deadline":"2026-11-14T01:00:00Z","session":null"#
        )
    }

    pub(in crate::engine) fn result(id: &str, kind: &str, status: &str, extra: &str) -> String {
        format!(
            r#""dispatch_id":"{id}","card":1,"attempt":1,"dispatch_kind":"{kind}","worker_id":"w","tip":"cccccccccccccccccccccccccccccccccccccccc","session_id":null,"files":{{"report":"/run/cards/1/{id}/report.md","reply":"/run/cards/1/{id}/reply.md"}},"stopped":false,"charge_ids":[],"status":"{status}","blocked_by":"","head":"Status","verdict":null,"result":null,"source":"report","raw_kept":false{extra}"#
        )
    }

    /// Decides with every guard observed clean, every card branch holding the run tip and
    /// every replay's checkout as recorded.
    fn decide_clean(st: &RunState, obs: &mut Observations) -> Decision {
        loop {
            match decide(st, obs) {
                Decision::Need(Need::Guard(id)) => {
                    obs.guards.insert(id, None);
                }
                Decision::Need(Need::NeedsIntegration(branch)) => {
                    obs.needs_integration.insert(branch, false);
                }
                Decision::Need(Need::ReplayHeld(card)) => {
                    obs.replays_held.insert(card, true);
                }
                d => return d,
            }
        }
    }

    pub(in crate::engine) const SONNET: (&str, &str, &str) = ("claude", "sonnet", "medium");

    #[test]
    fn decide_requests_review_after_ready() {
        let w = world("");
        let impl_req = requested("c1-a1-implement-1", "implement", 1, SONNET);
        let impl_start = started("c1-a1-implement-1", "agent0001");
        let impl_result = result("c1-a1-implement-1", "implement", "READY", "");
        let st = RunState::new(
            &w.run,
            log(&[
                ("run_started", ""),
                CUT,
                ("dispatch_requested", &impl_req),
                ("worker_started", &impl_start),
                ("result_recorded", &impl_result),
            ]),
        );
        let mut o = obs(&["claude"]);
        let Decision::Request(r) = decide_clean(&st, &mut o) else {
            panic!("{:?}", decide_clean(&st, &mut o));
        };
        assert_eq!(
            (
                r.dispatch_id.as_str(),
                r.kind.as_str(),
                r.attempt,
                r.role.as_str()
            ),
            ("c1-a1-review-1", "review", 1, "reviewer")
        );
        assert_eq!(r.route.vendor, "claude");
        let base = "b".repeat(40);
        let tip = "c".repeat(40);
        assert_eq!(
            r.extra.get(&"diff_range".into()).cloned().flatten(),
            Some(PyStr::from(format!("{base}..{tip}")))
        );
        assert_eq!(
            r.extra.get(&"implementer_report".into()).cloned().flatten(),
            Some(PyStr::from("/run/cards/1/c1-a1-implement-1/report.md"))
        );
        // The implementer's guard is checked first, and its operation looked for.
        let mut fresh = obs(&["claude"]);
        assert_eq!(
            decide(&st, &fresh),
            Decision::Need(Need::Guard("c1-a1-implement-1".into()))
        );
        fresh.guards.insert("c1-a1-implement-1".into(), None);
        fresh.operation = None;
        assert_eq!(decide(&st, &fresh), Decision::Need(Need::Operation));
        // A worker that moved what it guards: its violation is recorded and undone.
        let found = events::Violation {
            stage: Some("found".into()),
            ..events::Violation::default()
        };
        fresh
            .guards
            .insert("c1-a1-implement-1".into(), Some(found.clone()));
        assert_eq!(
            decide(&st, &fresh),
            Decision::Void {
                dispatch_id: "c1-a1-implement-1".into(),
                found: Some(Box::new(found)),
            }
        );
    }

    #[test]
    fn decide_escalates_after_defects_post_fix_round() {
        let w = world("");
        let review_req = requested("c1-a1-review-1", "review", 1, SONNET)
            .replace(r#""role":"implementer""#, r#""role":"reviewer""#);
        let fix_req = requested("c1-a1-fix-1", "fix", 1, SONNET);
        let rereview_req = requested("c1-a1-rereview-1", "rereview", 1, SONNET)
            .replace(r#""role":"implementer""#, r#""role":"reviewer""#);
        let defects = |id: &str| {
            result(id, "review", "READY", "").replace(
                r#""head":"Status","verdict":null"#,
                r#""head":"Verdict","verdict":"defects""#,
            )
        };
        let verdict = |id: &str| {
            format!(
                r#""card":1,"verdict":"defects","findings":"/run/cards/1/{id}/report.md","dispatch_id":"{id}""#
            )
        };
        let lines = [
            CUT,
            (
                "dispatch_requested",
                &requested("c1-a1-implement-1", "implement", 1, SONNET),
            ),
            ("worker_started", &started("c1-a1-implement-1", "w1")),
            (
                "result_recorded",
                &result("c1-a1-implement-1", "implement", "READY", ""),
            ),
            ("dispatch_requested", &review_req),
            ("worker_started", &started("c1-a1-review-1", "w2")),
            ("result_recorded", &defects("c1-a1-review-1")),
            ("verdict_recorded", &verdict("c1-a1-review-1")),
            (
                "fix_round",
                r#""card":1,"n":1,"attempt":1,"pre_tip":"cccccccccccccccccccccccccccccccccccccccc","findings":"/run/cards/1/c1-a1-review-1/report.md","review":"c1-a1-review-1""#,
            ),
            ("dispatch_requested", &fix_req),
            ("worker_started", &started("c1-a1-fix-1", "w1")),
            (
                "result_recorded",
                &result("c1-a1-fix-1", "fix", "READY", ""),
            ),
            ("dispatch_requested", &rereview_req),
            ("worker_started", &started("c1-a1-rereview-1", "w2")),
            ("result_recorded", &defects("c1-a1-rereview-1")),
            ("verdict_recorded", &verdict("c1-a1-rereview-1")),
        ];
        let st = RunState::new(&w.run, log(&lines));
        assert_eq!(st.cards[&1].state, CardStage::Reviewed);
        let Decision::Request(r) = decide_clean(&st, &mut obs(&["claude"])) else {
            panic!("no request");
        };
        assert_eq!(
            (
                r.dispatch_id.as_str(),
                r.kind.as_str(),
                r.attempt,
                r.resume.as_deref()
            ),
            ("c1-a2-implement-1", "implement", 2, None)
        );
        assert_eq!(
            (
                r.route.vendor.as_str(),
                r.route.model.as_str(),
                r.route.effort.as_str()
            ),
            ("claude", "sonnet", "high")
        );
        let notes = r.notes.lossy().into_owned();
        assert!(notes.starts_with("## Previous attempt\n\nAttempt 1 on this card still had review defects after its fix round. "), "{notes}");
        assert!(
            notes.contains("- Its report: /run/cards/1/c1-a1-fix-1/report.md"),
            "{notes}"
        );
        assert!(
            notes.contains("- The review findings: /run/cards/1/c1-a1-rereview-1/report.md"),
            "{notes}"
        );
    }

    #[test]
    fn decide_parks_on_exhausted_ladder() {
        let w = world("");
        let mut owned: Vec<(&str, String)> = vec![(CUT.0, CUT.1.to_string())];
        for attempt in 1..=4 {
            let id = format!("c1-a{attempt}-implement-1");
            owned.push((
                "dispatch_requested",
                requested(&id, "implement", attempt, SONNET),
            ));
            owned.push(("worker_started", started(&id, &format!("w{attempt}"))));
            let spent = result(&id, "implement", "SPENT", "")
                .replace(r#""attempt":1"#, &format!(r#""attempt":{attempt}"#));
            owned.push(("result_recorded", spent));
        }
        let lines: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let st = RunState::new(&w.run, log(&lines));
        // Attempt 4 ended SPENT: attempt 5 exhausts the ladder.
        let decision = decide_clean(&st, &mut obs(&["claude", "codex"]));
        let Decision::Append(event) = decision else {
            panic!("{decision:?}");
        };
        let Event::Parked(p) = *event else {
            panic!("not a park: {event:?}");
        };
        assert_eq!(
            (p.card, p.reason),
            (
                Some(CardRef::Number(1)),
                Some(PyStr::from("ladder exhausted"))
            )
        );
        assert_eq!(p.decision, None);
    }

    #[test]
    fn decide_blocks_on_usage_limit_without_switching_vendor() {
        let w = world("[roles.implementer]\nprefer = \"claude\"\n");
        let id = "c1-a1-implement-1";
        let st = RunState::new(
            &w.run,
            log(&[
                CUT,
                ("dispatch_requested", &requested(id, "implement", 1, SONNET)),
                ("worker_started", &started(id, "w1")),
                (
                    "result_recorded",
                    &result(id, "implement", "BLOCKED", "")
                        .replace(r#""blocked_by":"""#, r#""blocked_by":"usage limit""#),
                ),
            ]),
        );
        let decision = decide_clean(&st, &mut obs(&["claude", "codex"]));
        assert_eq!(
            decision,
            Decision::End(Ending {
                blocked: Some(Blocked::ProviderCapacity),
                ..Ending::default()
            })
        );
        // A second BLOCKED for another reason is retried once on the same route, the same
        // attempt.
        let st = RunState::new(
            &w.run,
            log(&[
                CUT,
                ("dispatch_requested", &requested(id, "implement", 1, SONNET)),
                ("worker_started", &started(id, "w1")),
                (
                    "result_recorded",
                    &result(id, "implement", "BLOCKED", "")
                        .replace(r#""blocked_by":"""#, r#""blocked_by":"environment""#),
                ),
            ]),
        );
        let Decision::Request(r) = decide_clean(&st, &mut obs(&["claude", "codex"])) else {
            panic!("no retry");
        };
        assert_eq!(
            (r.dispatch_id.as_str(), r.attempt, r.route.vendor.as_str()),
            ("c1-a1-implement-2", 1, "claude")
        );
    }

    #[test]
    fn decide_dispatches_waits_and_stops_on_the_clock() {
        let w = world("");
        let id = "c1-a1-implement-1";
        let req = requested(id, "implement", 1, SONNET);
        let st = RunState::new(&w.run, log(&[CUT, ("dispatch_requested", &req)]));
        let o = obs(&["claude"]);
        let Decision::Act(Action::Dispatch(a)) = decide(&st, &o) else {
            panic!("no dispatch");
        };
        assert_eq!(
            (
                a.agent.as_str(),
                a.agent_model.as_deref(),
                a.deadline.as_str()
            ),
            (
                "leadhand:implementer",
                Some("sonnet"),
                "2026-11-10T01:00:00Z"
            )
        );
        assert!(
            a.message
                .lossy()
                .starts_with("Brief: /ws/.leadhand/1/c1-a1-implement-1/brief.md\n")
        );
        let start = started(id, "agent0001");
        let st = RunState::new(
            &w.run,
            log(&[
                CUT,
                ("dispatch_requested", &req),
                ("worker_started", &start),
            ]),
        );
        let mut o = obs(&["claude"]);
        o.now = parse_time("2026-11-14T00:59:59Z").unwrap();
        assert!(matches!(decide(&st, &o), Decision::Act(Action::Wait(_))));
        o.now += 2.0;
        let Decision::Act(Action::StopWorker(stop)) = decide(&st, &o) else {
            panic!("no stop");
        };
        assert_eq!((stop.vendor, stop.record_result), ("claude", true));
    }

    #[test]
    fn decide_asks_the_supervisor_a_workers_question() {
        let w = world("");
        let id = "c1-a1-implement-1";
        let req = requested(id, "implement", 1, SONNET);
        let start = started(id, "agent0001");
        let asked = result(id, "implement", "QUESTION", "");
        let lines = [
            CUT,
            ("dispatch_requested", req.as_str()),
            ("worker_started", start.as_str()),
            ("result_recorded", asked.as_str()),
        ];
        let st = RunState::new(&w.run, log(&lines));
        let mut o = obs(&["claude"]);
        let report = PyStr::from(format!("/run/cards/1/{id}/report.md"));
        assert_eq!(
            decide_clean(&st, &mut o),
            Decision::Need(Need::Text(report.clone()))
        );
        o.texts.insert(
            report.clone(),
            Some("Status: QUESTION\n## Question\nJSON or SQLite?\n## Concerns\nNone\n".into()),
        );
        let Decision::Act(Action::Answer(a)) = decide_clean(&st, &mut o) else {
            panic!("no answer");
        };
        assert_eq!(
            (a.card, a.dispatch_id.as_str(), a.question.lossy().as_ref()),
            (1, id, "JSON or SQLite?")
        );
        // The ruling resumes the worker that asked.
        let ruling = format!(r#""card":1,"dispatch_id":"{id}","text":"Use JSON.""#);
        let lines = [
            CUT,
            ("dispatch_requested", req.as_str()),
            ("worker_started", start.as_str()),
            ("result_recorded", asked.as_str()),
            ("ruling", ruling.as_str()),
        ];
        let st = RunState::new(&w.run, log(&lines));
        let Decision::Request(r) = decide_clean(&st, &mut obs(&["claude"])) else {
            panic!("no answer request");
        };
        assert_eq!(
            (r.dispatch_id.as_str(), r.resume.as_deref()),
            ("c1-a1-answer-1", Some(id))
        );
        assert_eq!(
            r.extra.get(&"ruling".into()).cloned().flatten(),
            Some(PyStr::from("Use JSON."))
        );
    }

    #[test]
    fn decide_checks_a_test_only_fix_and_rereviews_a_production_one() {
        let w = world("");
        let fix_round = r#""card":1,"n":1,"attempt":1,"pre_tip":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","findings":"/run/cards/1/c1-a1-review-1/report.md","review":"c1-a1-review-1""#;
        let review_req = requested("c1-a1-review-1", "review", 1, SONNET)
            .replace(r#""role":"implementer""#, r#""role":"reviewer""#);
        let lines = [
            CUT,
            (
                "dispatch_requested",
                &requested("c1-a1-implement-1", "implement", 1, SONNET),
            ),
            ("worker_started", &started("c1-a1-implement-1", "w1")),
            (
                "result_recorded",
                &result("c1-a1-implement-1", "implement", "READY", ""),
            ),
            ("dispatch_requested", &review_req),
            ("worker_started", &started("c1-a1-review-1", "w2")),
            ("fix_round", fix_round),
            (
                "dispatch_requested",
                &requested("c1-a1-fix-1", "fix", 1, SONNET),
            ),
            ("worker_started", &started("c1-a1-fix-1", "w1")),
            (
                "result_recorded",
                &result("c1-a1-fix-1", "fix", "READY", ""),
            ),
        ];
        let st = RunState::new(&w.run, log(&lines));
        let mut o = obs(&["claude"]);
        let key = ("a".repeat(40), "c".repeat(40));
        assert_eq!(
            decide_clean(&st, &mut o),
            Decision::Need(Need::Changed(key.0.clone(), key.1.clone()))
        );
        let paths = vec![PyStr::from("tests/test_x.py"), PyStr::from("docs/n.md")];
        o.changed.insert(key.clone(), paths.clone());
        let Decision::CheckDiff(check) = decide_clean(&st, &mut o) else {
            panic!("no diff check");
        };
        assert_eq!(
            (check.dispatch_id.as_str(), check.changed),
            ("c1-a1-fix-1", paths)
        );
        // A production path gets the reviewer back, resumed, on the fix's diff.
        o.changed.insert(key, vec![PyStr::from("src/main.py")]);
        let Decision::Request(r) = decide_clean(&st, &mut o) else {
            panic!("no rereview");
        };
        assert_eq!(
            (r.dispatch_id.as_str(), r.role.as_str(), r.resume.as_deref()),
            ("c1-a1-rereview-1", "reviewer", Some("c1-a1-review-1"))
        );
    }

    #[test]
    fn decide_accepts_a_low_risk_card_by_risk_only_when_it_changed_something() {
        let w = world("[run]\ncard_review = \"by-risk\"\n");
        let id = "c1-a1-implement-1";
        let req = requested(id, "implement", 1, SONNET);
        let start = started(id, "w1");
        let ready = result(id, "implement", "READY", "");
        let lines = [
            CUT,
            ("dispatch_requested", req.as_str()),
            ("worker_started", start.as_str()),
            ("result_recorded", ready.as_str()),
        ];
        let st = RunState::new(&w.run, log(&lines));
        assert_eq!(
            decide_clean(&st, &mut obs(&["claude"])),
            Decision::Accept {
                card: 1,
                target: Some("c".repeat(40))
            }
        );
        // READY at the attempt's start tip changed nothing: it goes to review (I8).
        let unchanged = ready.replace(&"c".repeat(40), &"b".repeat(40));
        let lines = [
            CUT,
            ("dispatch_requested", req.as_str()),
            ("worker_started", start.as_str()),
            ("result_recorded", unchanged.as_str()),
        ];
        let st = RunState::new(&w.run, log(&lines));
        let Decision::Request(r) = decide_clean(&st, &mut obs(&["claude"])) else {
            panic!("no review");
        };
        assert_eq!(r.kind, "review");
    }

    /// A review of card 1's implementer work (`c1-a1-review-<n>`), started and reported with
    /// `verdict`.
    fn review(n: u32, verdict: &str) -> [(&'static str, String); 3] {
        let id = format!("c1-a1-review-{n}");
        let req = requested(&id, "review", 1, SONNET)
            .replace(r#""role":"implementer""#, r#""role":"reviewer""#);
        let reported = result(&id, "review", "READY", "").replace(
            r#""head":"Status","verdict":null"#,
            &format!(r#""head":"Verdict","verdict":"{verdict}""#),
        );
        [
            ("dispatch_requested", req),
            ("worker_started", started(&id, &format!("w{}", n + 1))),
            ("result_recorded", reported),
        ]
    }

    /// Card 1 cut, implemented and reported READY at `cccc…`.
    fn implemented() -> Vec<(&'static str, String)> {
        let id = "c1-a1-implement-1";
        vec![
            (CUT.0, CUT.1.to_string()),
            ("dispatch_requested", requested(id, "implement", 1, SONNET)),
            ("worker_started", started(id, "w1")),
            ("result_recorded", result(id, "implement", "READY", "")),
        ]
    }

    fn check_violation(n: u32, stage: &str) -> (&'static str, String) {
        let fields = if stage == "found" {
            format!(
                r#""stage":"found","by":"check","dispatch_id":"c1-a1-review-{n}","card":1,"dispatch_kind":"review","n":{n},"ref":"refs/leadhand/abc123abc123/violations/{n}","paths":["README.md"],"head_moved":false,"index_dirty":false,"expected_head":"cccccccccccccccccccccccccccccccccccccccc","expected_branch":"leadhand/demo--card-1","refs":{{}},"preserved":{{}}"#
            )
        } else {
            format!(
                r#""stage":"restored","by":"check","dispatch_id":"c1-a1-review-{n}","card":1,"n":{n},"ref":"refs/leadhand/abc123abc123/violations/{n}","saved":"dddddddddddddddddddddddddddddddddddddddd","siblings":[],"preserved":{{}}"#
            )
        };
        ("violation", fields)
    }

    fn lines<'a>(owned: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
        owned.iter().map(|(k, v)| (*k, v.as_str())).collect()
    }

    // `_void` then `_workspace_kept` (R33): a recorded violation not restored yet is restored
    // first; then the review is requested again, fresh, with the warning in its brief.
    #[test]
    fn decide_voids_a_changed_check_then_reruns_it_with_a_fresh_worker() {
        let w = world("");
        let mut owned = implemented();
        owned.extend(review(1, "defects"));
        owned.push(check_violation(1, "found"));
        let st = RunState::new(&w.run, log(&lines(&owned)));
        assert_eq!(
            decide_clean(&st, &mut obs(&["claude"])),
            Decision::Void {
                dispatch_id: "c1-a1-review-1".into(),
                found: None
            }
        );
        owned.push(check_violation(1, "restored"));
        let st = RunState::new(&w.run, log(&lines(&owned)));
        let Decision::Request(r) = decide_clean(&st, &mut obs(&["claude"])) else {
            panic!("no re-run");
        };
        assert_eq!(
            (
                r.dispatch_id.as_str(),
                r.kind.as_str(),
                r.role.as_str(),
                r.resume.as_deref()
            ),
            ("c1-a1-review-2", "review", "reviewer", None)
        );
        assert_eq!(r.notes, voided_notes(&PyStr::default()));
        // The voided defects verdict never counted: no verdict was recorded for it.
        assert!(!st.log.events.iter().any(|e| e.kind() == "verdict_recorded"));
    }

    // R31's violation cap: a third voided review parks the card, naming the paths, and the
    // park names the kind to re-run (R32).
    #[test]
    fn decide_parks_the_card_at_the_violation_cap() {
        let w = world("");
        let mut owned = implemented();
        for n in 1..=3 {
            owned.extend(review(n, "clean"));
            owned.push(check_violation(n, "found"));
            owned.push(check_violation(n, "restored"));
        }
        let st = RunState::new(&w.run, log(&lines(&owned)));
        let Decision::Append(event) = decide_clean(&st, &mut obs(&["claude"])) else {
            panic!("no park");
        };
        let Event::Parked(p) = *event else {
            panic!("not a park: {event:?}");
        };
        assert_eq!(
            (p.reason, p.cap_dispatch, p.cap_kind, p.decision),
            (
                Some(PyStr::from("checks change tracked files: README.md")),
                Some(Some("c1-a1-review-3".into())),
                Some(Some("review".into())),
                None
            )
        );
    }

    // `_accept`: a card branch without the run tip is integrated first; an integrated card is
    // accepted only at a tip a verify passed on, so a verify of it is requested.
    #[test]
    fn decide_integrates_a_card_behind_the_run_tip_and_verifies_it_before_accepting() {
        let w = world("");
        let mut owned = implemented();
        owned.extend(review(1, "clean"));
        owned.push((
            "verdict_recorded",
            r#""card":1,"verdict":"clean","findings":"/run/cards/1/c1-a1-review-1/report.md","dispatch_id":"c1-a1-review-1""#.into(),
        ));
        let st = RunState::new(&w.run, log(&lines(&owned)));
        let branch = PyStr::from("leadhand/demo--card-1");
        let mut o = obs(&["claude"]);
        assert_eq!(
            decide(&st, &o),
            Decision::Need(Need::NeedsIntegration(branch.clone()))
        );
        o.needs_integration.insert(branch.clone(), true);
        assert_eq!(decide(&st, &o), Decision::Integrate { card: 1 });
        o.needs_integration.insert(branch.clone(), false);
        let tip = "c".repeat(40);
        assert_eq!(
            decide(&st, &o),
            Decision::Accept {
                card: 1,
                target: Some(tip.clone())
            }
        );
        // Integrated: rebased, re-reviewed clean, then a verify of the tip before acceptance.
        let mut owned = implemented();
        owned.push((
            "integration_started",
            format!(r#""card":1,"onto":"{}","tip":"{tip}","keep":"refs/leadhand/abc123abc123/integration/1-1""#, "e".repeat(40)),
        ));
        owned.push((
            "rebased",
            format!(r#""card":1,"onto":"{}","tip":"{tip}""#, "e".repeat(40)),
        ));
        owned.extend(review(1, "clean"));
        owned.push((
            "verdict_recorded",
            r#""card":1,"verdict":"clean","findings":"/f","dispatch_id":"c1-a1-review-1""#.into(),
        ));
        let st = RunState::new(&w.run, log(&lines(&owned)));
        let mut o = obs(&["claude"]);
        o.needs_integration.insert(branch.clone(), false);
        let key = (
            PyStr::from("refs/heads/leadhand/demo"),
            PyStr::from("refs/heads/leadhand/demo--card-1"),
        );
        assert_eq!(
            decide(&st, &o),
            Decision::Need(Need::MergeBase(key.0.clone(), key.1.clone()))
        );
        o.merge_bases.insert(key, "e".repeat(40));
        let Decision::Request(r) = decide(&st, &o) else {
            panic!("no verify");
        };
        assert_eq!(
            (r.dispatch_id.as_str(), r.role.as_str(), r.base.as_str()),
            ("c1-a1-verify-1", "verifier", "e".repeat(40).as_str())
        );
        assert_eq!(
            r.extra,
            PyMap(vec![("tip".into(), Some(PyStr::from(tip.as_str())))])
        );
    }

    /// The integration `c1-i1` of card 1 recorded onto `onto`, and its replay written.
    fn replayed(onto: &str) -> [(&'static str, String); 2] {
        let (b, c, t) = ("b".repeat(40), "c".repeat(40), "7".repeat(40));
        [
            (
                "integration_recorded",
                format!(
                    r#""card":1,"id":"c1-i1","onto":"{onto}","tip":"{c}","base":"{b}","keep":"refs/leadhand/abc123abc123/integration/1-1","tree":"{t}""#
                ),
            ),
            (
                "replay_written",
                format!(r#""card":1,"id":"c1-i1","tip":"{onto}""#),
            ),
        ]
    }

    // `_integration_step` and `_request_integrate`: an integration still at its intent is
    // rebased again; after a conflict, once leadhand has recorded the integration and written
    // its replay (E4), a new attempt on the last implementer's route is asked to resolve it.
    #[test]
    fn decide_rebases_again_or_requests_an_integrate_attempt_after_a_conflict() {
        let w = world("");
        let onto = "e".repeat(40);
        let mut owned = implemented();
        owned.push((
            "integration_started",
            format!(r#""card":1,"onto":"{onto}","tip":"{}","keep":"refs/leadhand/abc123abc123/integration/1-1""#, "c".repeat(40)),
        ));
        let st = RunState::new(&w.run, log(&lines(&owned)));
        assert_eq!(st.cards[&1].state, CardStage::Integrating);
        assert_eq!(
            decide_clean(&st, &mut obs(&["claude"])),
            Decision::Rebase { card: 1 }
        );
        owned.push((
            "conflict",
            format!(r#""card":1,"onto":"{onto}","paths":["src/a.txt","src/b.txt"]"#),
        ));
        owned.extend(replayed(&onto));
        let st = RunState::new(&w.run, log(&lines(&owned)));
        let mut o = obs(&["claude"]);
        let key = (
            PyStr::from("refs/heads/leadhand/demo"),
            PyStr::from("refs/heads/leadhand/demo--card-1"),
        );
        o.merge_bases.insert(key, "b".repeat(40));
        let Decision::Request(r) = decide_clean(&st, &mut o) else {
            panic!("no integrate attempt");
        };
        assert_eq!(
            (
                r.dispatch_id.as_str(),
                r.attempt,
                r.role.as_str(),
                r.route.vendor.as_str(),
                r.resume.as_deref()
            ),
            ("c1-a2-integrate-1", 2, "implementer", "claude", None)
        );
        let get = |k: &str| {
            r.extra
                .get(&PyStr::from(k))
                .cloned()
                .flatten()
                .map(|v| v.lossy().into_owned())
        };
        assert_eq!(get("run_tip"), Some(onto.clone()));
        assert_eq!(get("conflicts").as_deref(), Some("src/a.txt, src/b.txt"));
        assert_eq!(
            get("card_intent").as_deref(),
            Some("card 1 (Card number 1): the card's file exists and the tests pass")
        );
        assert_eq!(
            get("run_intent").as_deref(),
            Some("(no card was accepted since this card was cut)")
        );
        // With no Claude worker installed, a Codex implementer's card is parked instead.
        let codex = requested(
            "c1-a1-implement-1",
            "implement",
            1,
            ("codex", "gpt-5", "high"),
        );
        owned[1] = ("dispatch_requested", codex);
        let st = RunState::new(&w.run, log(&lines(&owned)));
        let Decision::Append(event) = decide_clean(&st, &mut obs(&["codex"])) else {
            panic!("no park");
        };
        let Event::Parked(p) = *event else {
            panic!("not a park: {event:?}");
        };
        assert_eq!(
            p.reason,
            Some(PyStr::from("integration needs a Claude worker"))
        );
    }

    // E4: after a conflict leadhand integrates the card itself, each step recorded before the
    // next: the integration's record, then its replay, then the integrate attempt, which is
    // given the integration's ID. A checkout kept and put back since the replay (a void) has
    // the replay written again before the step is issued again.
    #[test]
    fn decide_records_the_integration_and_writes_its_replay_before_the_integrate_attempt() {
        let w = world("");
        let onto = "e".repeat(40);
        let mut owned = implemented();
        owned.push((
            "integration_started",
            format!(r#""card":1,"onto":"{onto}","tip":"{}","keep":"refs/leadhand/abc123abc123/integration/1-1""#, "c".repeat(40)),
        ));
        owned.push((
            "conflict",
            format!(r#""card":1,"onto":"{onto}","paths":[]"#),
        ));
        let decide_now = |owned: &[(&'static str, String)]| {
            let st = RunState::new(&w.run, log(&lines(owned)));
            let mut o = obs(&["claude"]);
            let key = (
                PyStr::from("refs/heads/leadhand/demo"),
                PyStr::from("refs/heads/leadhand/demo--card-1"),
            );
            o.merge_bases.insert(key, "b".repeat(40));
            decide_clean(&st, &mut o)
        };
        assert_eq!(decide_now(&owned), Decision::RecordIntegration { card: 1 });
        let [recorded, written] = replayed(&onto);
        owned.push(recorded);
        assert_eq!(decide_now(&owned), Decision::WriteReplay { card: 1 });
        owned.push(written);
        let Decision::Request(r) = decide_now(&owned) else {
            panic!("no integrate attempt");
        };
        let get = |k: &str| {
            r.extra
                .get(&PyStr::from(k))
                .cloned()
                .flatten()
                .map(|v| v.lossy().into_owned())
        };
        assert_eq!(r.dispatch_id, "c1-a2-integrate-1");
        assert_eq!(get("integration").as_deref(), Some("c1-i1"));
        assert_eq!(get("run_tip"), Some(onto.clone()));
        // A conflict that names no path still fills the brief's field.
        assert_eq!(
            get("conflicts").as_deref(),
            Some("(Git named no conflicting path)")
        );
        owned.push(check_violation(1, "restored"));
        assert_eq!(decide_now(&owned), Decision::WriteReplay { card: 1 });
    }

    // E4: the replay is due again only once the card's own checkout was kept and put back: by
    // a violation that names the card, one of its dispatches or its branch, or by the
    // operator's acknowledgment of one of the integration's dispatches (ruling 4), whether or
    // not that saved anything. Another card's violation, or another branch's leftovers, leave
    // it as it is.
    #[test]
    fn decide_writes_the_replay_again_only_after_the_cards_own_checkout_was_put_back() {
        let w = world("");
        let onto = "e".repeat(40);
        let mut owned = implemented();
        owned.push((
            "integration_started",
            format!(r#""card":1,"onto":"{onto}","tip":"{}","keep":"refs/leadhand/abc123abc123/integration/1-1""#, "c".repeat(40)),
        ));
        owned.push((
            "conflict",
            format!(r#""card":1,"onto":"{onto}","paths":[]"#),
        ));
        owned.extend(replayed(&onto));
        let decide_now = |owned: &[(&'static str, String)]| {
            let st = RunState::new(&w.run, log(&lines(owned)));
            let mut o = obs(&["claude"]);
            let key = (
                PyStr::from("refs/heads/leadhand/demo"),
                PyStr::from("refs/heads/leadhand/demo--card-1"),
            );
            o.merge_bases.insert(key, "b".repeat(40));
            // the card branch is where every dispatch here started
            o.ref_shas.insert(
                PyStr::from("refs/heads/leadhand/demo--card-1"),
                Some("b".repeat(40)),
            );
            decide_clean(&st, &mut o)
        };
        let after = |more: &[(&'static str, String)]| {
            let mut owned = owned.clone();
            owned.extend(more.iter().cloned());
            decide_now(&owned)
        };
        let leftovers = |branch: &str| {
            [
                (
                    "violation",
                    format!(
                        r#""stage":"found","by":"implementer","n":1,"ref":"refs/leadhand/abc123abc123/leftovers/1","paths":["src/a.txt"],"operation":null,"head_moved":false,"index_dirty":false,"expected_head":"{onto}","expected_branch":"{branch}","after_dispatch":null,"why":"before switching""#
                    ),
                ),
                (
                    "violation",
                    r#""stage":"restored","by":"implementer","n":1,"ref":"refs/leadhand/abc123abc123/leftovers/1","saved":"dddddddddddddddddddddddddddddddddddddddd","after_dispatch":null,"siblings":[]"#.to_string(),
                ),
            ]
        };
        let replays = Decision::WriteReplay { card: 1 };
        let is_request =
            |d: Decision| matches!(d, Decision::Request(r) if r.dispatch_id == "c1-a2-integrate-1");

        assert!(is_request(after(&[])));
        // a check of the card's voided, its checkout put back
        assert_eq!(after(&[check_violation(1, "restored")]), replays);
        // another card's
        let other = check_violation(1, "restored")
            .1
            .replace(r#""card":1"#, r#""card":2"#);
        assert!(is_request(after(&[("violation", other)])));
        // leftovers kept and cleared on the card's branch, and on another
        assert_eq!(after(&leftovers("leadhand/demo--card-1")), replays);
        assert!(is_request(after(&leftovers("leadhand/demo--card-2"))));
        // a worker's own commits kept at its handback leave the files as they are (G5)
        let kept = r#""stage":"restored","by":"kept","dispatch_id":"c1-a1-implement-1","card":1,"n":1,"ref":"refs/leadhand/abc123abc123/violations/kept-1""#;
        assert!(is_request(after(&[("violation", kept.to_string())])));

        // the operator's acknowledgment of a blocked dispatch of the integration, which left
        // nothing to save: the checkout is the run tip's, so the replay is written again
        let id = "c1-a2-integrate-1";
        let request = requested(id, "integrate", 2, SONNET)
            .replace(r#""extra":{}"#, r#""extra":{"integration":"c1-i1"}"#);
        let blocked = result(id, "integrate", "BLOCKED", "")
            .replace(r#""attempt":1"#, r#""attempt":2"#)
            .replace(r#""source":"report""#, r#""source":"unaccounted""#);
        let dead = [
            ("dispatch_requested", request),
            ("worker_started", started(id, "w2")),
            ("result_recorded", blocked),
            (
                "acknowledged",
                format!(r#""dispatch_id":"{id}","note":null"#),
            ),
        ];
        assert_eq!(after(&dead), replays);
    }

    // E4's crash safety (B-M1): before anything is dispatched after the replay was written,
    // each relaunch checks again, even after a corrective write. Once dispatched, the
    // checkout belongs to the worker.
    #[test]
    fn decide_checks_the_replay_before_its_first_dispatch_on_each_relaunch() {
        let w = world("");
        let onto = "e".repeat(40);
        let mut owned = implemented();
        owned.push((
            "integration_started",
            format!(r#""card":1,"onto":"{onto}","tip":"{}","keep":"refs/leadhand/abc123abc123/integration/1-1""#, "c".repeat(40)),
        ));
        owned.push((
            "conflict",
            format!(r#""card":1,"onto":"{onto}","paths":[]"#),
        ));
        let [recorded, written] = replayed(&onto);
        owned.push(recorded);
        owned.push(written.clone());
        let decide_now = |owned: &[(&'static str, String)], held: bool, retried: bool| {
            let st = RunState::new(&w.run, log(&lines(owned)));
            let mut o = obs(&["claude"]);
            let key = (
                PyStr::from("refs/heads/leadhand/demo"),
                PyStr::from("refs/heads/leadhand/demo--card-1"),
            );
            o.merge_bases.insert(key, "b".repeat(40));
            o.replays_held.insert(1, held);
            o.replay_retried = retried;
            decide_clean(&st, &mut o)
        };
        let is_request =
            |d: Decision| matches!(d, Decision::Request(r) if r.dispatch_id == "c1-a2-integrate-1");
        assert!(is_request(decide_now(&owned, true, false)));
        assert_eq!(
            decide_now(&owned, false, false),
            Decision::ReplayAgain { card: 1 }
        );
        // Unobserved, it is asked for.
        let st = RunState::new(&w.run, log(&lines(&owned)));
        let mut o = obs(&["claude"]);
        let key = (
            PyStr::from("refs/heads/leadhand/demo"),
            PyStr::from("refs/heads/leadhand/demo--card-1"),
        );
        o.merge_bases.insert(key, "b".repeat(40));
        o.guards.insert("c1-a1-implement-1".into(), None);
        assert_eq!(decide(&st, &o), Decision::Need(Need::ReplayHeld(1)));
        let mut again = owned.clone();
        again.push(written);
        // Within one call, a second mismatch must stop without dispatching or looping.
        let Decision::Fail(error) = decide_now(&again, false, true) else {
            panic!("a second mismatch in the same call did not stop next");
        };
        assert!(error.message.contains("integration c1-i1"), "{error}");
        assert!(is_request(decide_now(&again, true, true)));
        // A crash after writing again still leaves the checkout to check on relaunch.
        assert_eq!(
            decide_now(&again, false, false),
            Decision::ReplayAgain { card: 1 }
        );
        assert!(is_request(decide_now(&again, true, false)));
        // Dispatched since: its handback and recovery look at the checkout.
        let id = "c1-a2-integrate-1";
        let mut dispatched = owned.clone();
        dispatched.push((
            "dispatch_requested",
            requested(id, "integrate", 2, SONNET)
                .replace(r#""extra":{}"#, r#""extra":{"integration":"c1-i1"}"#),
        ));
        assert_ne!(
            decide_now(&dispatched, false, false),
            Decision::ReplayAgain { card: 1 }
        );
    }

    // E4, D23, D27: what an integrate's READY leads to is what its handback recorded of the
    // integration. Resolved: the card is rebased at the commit the run recorded for it. Left
    // open with a conflict leadhand can't verify: the run ends blocked (decision needed),
    // naming the tree and the command, until the operator acknowledges a tree; then the
    // commit. Left open with a conflict unresolved: the next integrate attempt, a rung up.
    #[test]
    fn decide_follows_what_the_handback_recorded_of_the_integration() {
        let w = world("");
        let [b, c, e, f, t] = ["b", "c", "e", "f", "7"].map(|h| h.repeat(40));
        let id = "c1-a2-integrate-1";
        let mut owned = implemented();
        owned.push((
            "integration_started",
            format!(r#""card":1,"onto":"{e}","tip":"{c}","keep":"refs/leadhand/abc123abc123/integration/1-1""#),
        ));
        owned.push((
            "conflict",
            format!(r#""card":1,"onto":"{e}","paths":["src/card1/x"]"#),
        ));
        owned.extend(replayed(&e));
        let request = requested(id, "integrate", 2, SONNET)
            .replace(r#""extra":{}"#, r#""extra":{"integration":"c1-i1"}"#);
        owned.push(("dispatch_requested", request));
        owned.push(("worker_started", started(id, "w2")));
        let ready = |tip: &str| {
            (
                "result_recorded",
                result(id, "integrate", "READY", "")
                    .replace(r#""attempt":1"#, r#""attempt":2"#)
                    .replace(&c, tip),
            )
        };
        let decide_now = |owned: &[(&'static str, String)]| {
            let st = RunState::new(&w.run, log(&lines(owned)));
            let mut o = obs(&["claude"]);
            let key = (
                PyStr::from("refs/heads/leadhand/demo"),
                PyStr::from("refs/heads/leadhand/demo--card-1"),
            );
            o.merge_bases.insert(key, e.clone());
            o.changed
                .insert((b.clone(), c.clone()), vec![PyStr::from("src/card1/x")]);
            o.changed
                .insert((e.clone(), f.clone()), vec![PyStr::from("src/card1/x")]);
            decide_clean(&st, &mut o)
        };

        // resolved by the handback's commit
        let mut resolved = owned.clone();
        resolved.push((
            "integration_resolved",
            format!(r#""card":1,"id":"c1-i1","dispatch_id":"{id}","commit":"{f}""#),
        ));
        resolved.push(ready(&f));
        assert_eq!(
            decide_now(&resolved),
            Decision::Append(Box::new(Event::Rebased(events::Rebased {
                card: Some(CardRef::Number(1)),
                onto: Some(e.clone()),
                tip: Some(f.clone()),
                dispatch_id: Some(Some(id.to_string())),
                ..events::Rebased::default()
            })))
        );

        // left open with a conflict leadhand can't verify
        let mut waiting = owned.clone();
        waiting.push((
            "integration_open",
            format!(
                r#""card":1,"id":"c1-i1","dispatch_id":"{id}","tree":"{t}","unverifiable":[{{"record":null}}],"refused":[]"#
            ),
        ));
        waiting.push(ready(&e));
        let Decision::End(ending) = decide_now(&waiting) else {
            panic!("no ending");
        };
        assert_eq!(ending.blocked, Some(Blocked::DecisionNeeded));
        let why: Vec<String> = ending.why.iter().map(|l| l.lossy().into_owned()).collect();
        assert!(
            why[0].starts_with("integration c1-i1 of card 1 is blocked (decision needed)"),
            "{why:?}"
        );
        assert!(
            why.last()
                .is_some_and(|l| l.ends_with(&format!("--integration c1-i1 --tree {t}"))),
            "{why:?}"
        );
        // the operator's acknowledgment lets the commit be tried, whatever tree it names
        waiting.push((
            "acknowledged",
            format!(r#""integration_id":"c1-i1","tree":"{t}","note":null"#),
        ));
        assert_eq!(
            decide_now(&waiting),
            Decision::CommitIntegration { card: 1 }
        );
        // a new candidate recorded since: that acknowledgment no longer counts
        waiting.push((
            "integration_open",
            format!(
                r#""card":1,"id":"c1-i1","dispatch_id":"{id}","tree":"{b}","unverifiable":[{{"record":null}}],"refused":[]"#
            ),
        ));
        assert!(matches!(decide_now(&waiting), Decision::End(_)));

        // left open with a conflict unresolved: the next attempt, with the same record
        let mut refused = owned.clone();
        refused.push((
            "integration_open",
            format!(
                r#""card":1,"id":"c1-i1","dispatch_id":"{id}","unverifiable":[],"refused":[{{"path":"src/card1/x","reason":"no resolution line"}}]"#
            ),
        ));
        refused.push(ready(&e));
        let Decision::Request(r) = decide_now(&refused) else {
            panic!("no next attempt");
        };
        assert_eq!(
            (r.dispatch_id.as_str(), r.kind.as_str(), r.attempt),
            ("c1-a3-integrate-1", "integrate", 3)
        );
        assert_eq!(
            r.extra.get(&PyStr::from("integration")).cloned().flatten(),
            Some(PyStr::from("c1-i1"))
        );
        assert!(
            r.notes.lossy().contains("src/card1/x: no resolution line"),
            "{:?}",
            r.notes
        );
    }

    // D23, D27: an integration its handback left with a conflict leadhand can't verify waits
    // on the operator whatever its worker reported. The run ends blocked (decision needed)
    // with the integration's reasons, and nothing is issued again, escalated or parked. A
    // question is still put, and its answer is the other way on. Once the operator has
    // acknowledged a tree, the commit is the next step in every state the card can be in.
    // Once it is made, the operator's word has settled the integration: the card goes on from
    // that commit as after any integration, whatever the worker reported, and a question is
    // still put.
    #[test]
    fn decide_waits_on_the_operator_whatever_the_integrator_reported() {
        let w = world("");
        let [b, c, e, f, t] = ["b", "c", "e", "f", "7"].map(|h| h.repeat(40));
        let id = "c1-a2-integrate-1";
        let mut owned = implemented();
        owned.push((
            "integration_started",
            format!(r#""card":1,"onto":"{e}","tip":"{c}","keep":"refs/leadhand/abc123abc123/integration/1-1""#),
        ));
        owned.push(("conflict", format!(r#""card":1,"onto":"{e}","paths":[]"#)));
        owned.extend(replayed(&e));
        let request = requested(id, "integrate", 2, SONNET)
            .replace(r#""extra":{}"#, r#""extra":{"integration":"c1-i1"}"#);
        owned.push(("dispatch_requested", request));
        owned.push(("worker_started", started(id, "w2")));
        owned.push((
            "integration_open",
            format!(
                r#""card":1,"id":"c1-i1","dispatch_id":"{id}","tree":"{t}","unverifiable":[{{"record":null}}],"refused":[]"#
            ),
        ));
        let reported = |status: &str| {
            (
                "result_recorded",
                result(id, "integrate", status, "")
                    .replace(r#""attempt":1"#, r#""attempt":2"#)
                    .replace(&c, &e),
            )
        };
        let acknowledged = (
            "acknowledged",
            format!(r#""integration_id":"c1-i1","tree":"{t}","note":null"#),
        );
        let decide_now = |owned: &[(&'static str, String)]| {
            let st = RunState::new(&w.run, log(&lines(owned)));
            let mut o = obs(&["claude"]);
            let key = (
                PyStr::from("refs/heads/leadhand/demo"),
                PyStr::from("refs/heads/leadhand/demo--card-1"),
            );
            o.merge_bases.insert(key, e.clone());
            o.texts.insert(
                PyStr::from(format!("/run/cards/1/{id}/report.md")),
                Some("Status: QUESTION\n## Question\nWhich side?\n## Concerns\nNone\n".into()),
            );
            o.changed
                .insert((b.clone(), c.clone()), vec![PyStr::from("src/card1/x")]);
            o.changed
                .insert((e.clone(), f.clone()), vec![PyStr::from("src/card1/x")]);
            decide_clean(&st, &mut o)
        };
        let command = format!("--integration c1-i1 --tree {t}");
        let waits = |owned: &[(&'static str, String)], what: &str| {
            let Decision::End(ending) = decide_now(owned) else {
                panic!("{what}: no ending");
            };
            assert_eq!(ending.blocked, Some(Blocked::DecisionNeeded), "{what}");
            let why: Vec<String> = ending.why.iter().map(|l| l.lossy().into_owned()).collect();
            assert!(why.last().is_some_and(|l| l.ends_with(&command)), "{why:?}");
            why
        };
        let commits = |owned: &[(&'static str, String)], what: &str| {
            let mut owned = owned.to_vec();
            owned.push(acknowledged.clone());
            assert_eq!(
                decide_now(&owned),
                Decision::CommitIntegration { card: 1 },
                "{what}"
            );
        };
        // the commit of the acknowledged tree made, naming the dispatch that handed back
        let committed = |owned: &[(&'static str, String)]| {
            let mut owned = owned.to_vec();
            owned.push(acknowledged.clone());
            owned.push((
                "integration_resolved",
                format!(r#""card":1,"id":"c1-i1","dispatch_id":"{id}","commit":"{f}""#),
            ));
            decide_now(&owned)
        };
        let rebased = Decision::Append(Box::new(Event::Rebased(events::Rebased {
            card: Some(CardRef::Number(1)),
            onto: Some(e.clone()),
            tip: Some(f.clone()),
            dispatch_id: Some(Some(id.to_string())),
            ..events::Rebased::default()
        })));

        for status in ["READY", "BLOCKED", "SPENT"] {
            let mut owned = owned.clone();
            owned.push(reported(status));
            let why = waits(&owned, status);
            assert!(
                why[0].starts_with("integration c1-i1 of card 1 is blocked (decision needed)"),
                "{status}: {why:?}"
            );
            commits(&owned, status);
            // nothing is issued again or escalated for the worker's status
            assert_eq!(committed(&owned), rebased, "{status}");
        }

        // a question is still put to the supervisor, and its ruling's answer goes on
        let mut asked = owned.clone();
        asked.push(reported("QUESTION"));
        let Decision::Act(Action::Answer(a)) = decide_now(&asked) else {
            panic!("the question was not put");
        };
        assert_eq!(
            (a.dispatch_id.as_str(), a.question.lossy().as_ref()),
            (id, "Which side?")
        );
        commits(&asked, "a question");
        let Decision::Act(Action::Answer(a)) = committed(&asked) else {
            panic!("the question was not put after the commit");
        };
        assert_eq!(a.dispatch_id, id);
        let mut ruled = asked.clone();
        ruled.push((
            "ruling",
            format!(r#""card":1,"dispatch_id":"{id}","text":"The card's.""#),
        ));
        let Decision::Request(r) = decide_now(&ruled) else {
            panic!("no answer");
        };
        assert_eq!(
            (r.dispatch_id.as_str(), r.resume.as_deref()),
            ("c1-a2-answer-1", Some(id))
        );

        // parked on the question: the run waits, naming the unpark and the acknowledgment
        let mut parked = asked.clone();
        parked.push(("parked", r#""card":1,"reason":"which side""#.to_string()));
        let why = waits(&parked, "parked");
        assert!(
            why[0].starts_with("card 1 is parked (which side) while its integration c1-i1 is open"),
            "{why:?}"
        );
        assert!(
            why[1].starts_with("integration c1-i1 of card 1 is blocked (decision needed)"),
            "{why:?}"
        );
        commits(&parked, "parked");

        // unparked: the operator's note goes on, to a fresh integrate worker here, unless they
        // acknowledged the tree as well, which is committed first
        let mut unparked = parked.clone();
        unparked.push(("unparked", r#""card":1,"note":"The card's.""#.to_string()));
        commits(&unparked, "unparked");
        let Decision::Request(r) = decide_now(&unparked) else {
            panic!("the unpark was not followed");
        };
        assert_eq!(r.dispatch_id, "c1-a2-integrate-2");
    }

    // The command a card parked while its integration is open names to resume it is one the
    // CLI takes as it is printed: `unpark` of the run, the card by `--card`, and the note.
    #[test]
    fn the_unpark_a_parked_card_with_an_open_integration_names_parses_as_printed() {
        let w = world("");
        let st = RunState::new(
            &w.run,
            log(&[("parked", r#""card":1,"reason":"which side""#)]),
        );
        let parked = CardState {
            state: CardStage::Parked,
            ..CardState::blank(1)
        };
        let why = parked_open(&st, &obs(&["claude"]), &parked, "c1-i1");
        let why = why.lossy();
        let (_, line) = why
            .split_once("Resume it with a note for its next worker: ")
            .unwrap_or_else(|| panic!("{why}"));
        let words = crate::guard::words::split(line).unwrap_or_else(|e| panic!("{line}: {e:?}"));
        assert!(words.plain, "{line}");
        let cli = <crate::cli::Cli as clap::Parser>::try_parse_from(&words.commands[0])
            .unwrap_or_else(|e| panic!("{line}: {e}"));
        assert_eq!(
            line,
            format!(
                "/bin/leadhand unpark {} --card 1 --note TEXT",
                shell_quote(w.run.root.as_os_str()).to_string_lossy()
            )
        );
        match cli.command {
            crate::cli::Command::Unpark {
                run_dir: Some(run),
                card: 1,
                note,
                json: false,
            } => assert_eq!(
                (std::path::Path::new(&run), note.as_os_str()),
                (w.run.root.as_path(), OsStr::new("TEXT")),
                "{line}"
            ),
            other => panic!("{line}: {other:?}"),
        }
    }

    // E4: every step of an open integration runs on a Claude route, whose handback leadhand
    // commits itself; a Codex runner would commit by itself inside the replay. No path is
    // known to request one elsewhere, and one that did is an error, with nothing dispatched.
    // Here: an unpark whose note would go to the card's Codex implementer, its session known.
    #[test]
    fn decide_refuses_a_step_of_an_open_integration_on_a_route_that_is_not_claudes() {
        let w = world("");
        let e = "e".repeat(40);
        let id = "c1-a1-implement-1";
        let mut owned = vec![
            (CUT.0, CUT.1.to_string()),
            (
                "dispatch_requested",
                requested(id, "implement", 1, ("codex", "gpt-5", "high")),
            ),
            ("worker_started", started(id, "w1")),
            (
                "result_recorded",
                result(id, "implement", "READY", "")
                    .replace(r#""session_id":null"#, r#""session_id":"codex-session-1""#),
            ),
            (
                "integration_started",
                format!(
                    r#""card":1,"onto":"{e}","tip":"{}","keep":"refs/leadhand/abc123abc123/integration/1-1""#,
                    "c".repeat(40)
                ),
            ),
            (
                "conflict",
                format!(r#""card":1,"onto":"{e}","paths":["src/a.txt"]"#),
            ),
        ];
        owned.extend(replayed(&e));
        owned.push(("parked", r#""card":1,"reason":"which side""#.to_string()));
        owned.push(("unparked", r#""card":1,"note":"The card's.""#.to_string()));
        let st = RunState::new(&w.run, log(&lines(&owned)));
        let mut o = obs(&["claude", "codex"]);
        let key = (
            PyStr::from("refs/heads/leadhand/demo"),
            PyStr::from("refs/heads/leadhand/demo--card-1"),
        );
        o.merge_bases.insert(key, e.clone());
        let Decision::Fail(error) = decide_clean(&st, &mut o) else {
            panic!("a step of the open integration was decided on a Codex route");
        };
        assert_eq!(
            error.message,
            "card 1: integration c1-i1 is open, and the answer requested is on the route \
             codex/gpt-5/high: every step of an open integration runs on a Claude route, so \
             nothing is dispatched"
        );
    }

    // `_after_integrate`, for an integrate an older leadhand dispatched, whose worker rebased:
    // its READY is judged against the card's own integration, never a later one of another
    // card onto another run tip.
    #[test]
    fn decide_reads_the_cards_own_integration_after_an_integrate_ready() {
        let w = world("");
        let [b, c, d, e, f, x] = ["b", "c", "d", "e", "f", "9"].map(|h| h.repeat(40));
        let id = "c1-a2-integrate-1";
        let mut owned = implemented();
        owned.push((
            "integration_started",
            format!(r#""card":1,"onto":"{e}","tip":"{c}","keep":"refs/leadhand/abc123abc123/integration/1-1""#),
        ));
        owned.push((
            "conflict",
            format!(r#""card":1,"onto":"{e}","paths":["src/card1/x"]"#),
        ));
        owned.push((
            "integration_started",
            format!(r#""card":2,"onto":"{d}","tip":"{x}","keep":"refs/leadhand/abc123abc123/integration/2-1""#),
        ));
        owned.push(("dispatch_requested", requested(id, "integrate", 2, SONNET)));
        owned.push(("worker_started", started(id, "w2")));
        owned.push((
            "result_recorded",
            result(id, "integrate", "READY", "")
                .replace(r#""attempt":1"#, r#""attempt":2"#)
                .replace(&c, &f),
        ));
        let st = RunState::new(&w.run, log(&lines(&owned)));
        let mut o = obs(&["claude"]);
        o.contains
            .insert((PyStr::from("leadhand/demo--card-1"), e.clone()), true);
        o.merge_bases.insert(
            (PyStr::from(e.as_str()), PyStr::from(c.as_str())),
            b.clone(),
        );
        o.changed.insert((b, c), vec![PyStr::from("src/card1/x")]);
        o.changed
            .insert((e.clone(), f.clone()), vec![PyStr::from("src/card1/x")]);
        assert_eq!(
            decide_clean(&st, &mut o),
            Decision::Append(Box::new(Event::Rebased(events::Rebased {
                card: Some(CardRef::Number(1)),
                onto: Some(e),
                tip: Some(f),
                dispatch_id: Some(Some(id.into())),
                ..events::Rebased::default()
            }))),
            "card 1's integrate READY was not judged against card 1's integration"
        );
    }
}
