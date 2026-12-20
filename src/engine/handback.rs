//! A Claude worker's handback (design E1, D6, D18, D19, G5): what `record result` makes of a
//! Claude dispatch's workspace before the result is recorded.
//!
//! - First every process the worker could have left writing is accounted for
//!   (`quiesce::account`). A live guarded session must have no admission outstanding for
//!   a writer (`quiesce::admission_gap`). Short of either, the checkout is left
//!   as it was found, and the dispatch is blocked (`Handback::Blocked`); an error making the
//!   accounting blocks it too, naming the error (`Gap::Error`).
//! - A read-only kind (review, verify, evidence, scout, the final review) gets only that, so its
//!   workspace is compared only once its worker is quiescent, and never a commit.
//! - An open integration's dispatch (an `integrate`, or an answer or continuation of one) goes
//!   the integration's way (`integrate::handback`, design E4): leadhand classifies every path
//!   and makes the one commit of exactly the admitted ones, or stages nothing and leaves the
//!   integration open. Nothing of an integration is ever committed partially.
//! - A commit kind's eligible edits are committed by leadhand
//!   (`dispatch::commit::commit_dispatch`), whatever the result's status (D18). Before that,
//!   the worker's own Git changes (G5): commits on top of the dispatch's start tip, on its
//!   branch, and a staged index are kept on a `violations/` ref and undone, with the files left
//!   as they are; anything that can't be undone safely (history rewritten below the tip, a Git
//!   operation in progress, another branch or a detached HEAD) voids the attempt through the
//!   violation path (`Handback::Void`).
//!
//! Each step is two-phase and safe to repeat: a retry after a crash past the commit finds the
//! commit by the dispatch's trailer and intent, and commits nothing more.
//!
//! Recovery makes the same commit (`accounted`) for a Claude dispatch it finds dead that wrote
//! its report, once its own accounting holds (the owner's ruling of 2026-12-13): a finished
//! dispatch is no partial work, and E1 has one commit path.

use std::collections::HashSet;

use super::cards::{Dispatch, Log, Run, by, os, work_branch};
use super::violations::{self, KEPT, run_id};
use crate::dispatch::COMMIT_KINDS;
use crate::dispatch::commit::{Staging, TRAILER, commit_dispatch};
use crate::error::{Error, Result};
use crate::git::Git;
use crate::git::cards::{
    branch_ref, changed_paths, checked_out_branch, direct_value, is_ancestor, keep_ref, operation,
    ref_sha, refuse_symbolic,
};
use crate::git::preserve::{saved_files_match, snapshot_for_keep};
use crate::git::workspace::head;
use crate::launch::GuardMode;
use crate::pytext::py_splitlines;
use crate::quiesce::{Accounting, Gap, When, account, admission_gap};
use crate::state::events::{self, given};
use crate::state::{Event, append_event};
use crate::wire::{PyMap, PyStr};

/// The `source` of a result whose handback was blocked on a possible writer.
pub const UNACCOUNTED_SOURCE: &str = "unaccounted";

/// What a Claude worker's handback came to.
#[derive(Clone, Debug, PartialEq)]
pub enum Handback {
    /// leadhand committed the worker's eligible edits: the commit, and the gitlinks it left out
    /// (sorted; never committed, R45), which a retry that finds the commit made doesn't know.
    Committed(String, Vec<PyStr>),
    /// Nothing was committed: a read-only kind, an integration left open, or a commit kind
    /// that left no eligible change.
    NoChange,
    /// The worker's own Git changes can't be undone safely (G5): the attempt is void, what it
    /// changed kept on a `violations/` ref and the run's own state put back. The `found`
    /// record.
    Void(Box<events::Violation>),
    /// A call may still write or leave a process writing. Nothing was
    /// staged or committed, and the checkout is as it was found.
    Blocked(Vec<Gap>),
}

/// The handback of Claude dispatch `d` of `run`, launched in `mode`: see the module's doc. An
/// error after the accounting (a Git call that failed, a commit that could not be made) is the
/// caller's to record; the worker is quiescent by then.
pub fn claude(run: &Run, d: &Dispatch, mode: GuardMode) -> Result<Handback> {
    after_account(run, d, mode, account(run, d, mode, When::Handback))
}

fn after_account(
    run: &Run,
    d: &Dispatch,
    mode: GuardMode,
    answer: Result<Accounting>,
) -> Result<Handback> {
    let mut gaps = match answer {
        Ok(Accounting::Accounted { .. }) => Vec::new(),
        Ok(Accounting::Unaccounted { gaps }) => gaps,
        Err(e) => vec![Gap::Error(e.message)],
    };
    // Always make the stop and sweep before checking for outstanding calls.
    // record_result keeps the hook's state lock through this check and the commit.
    if mode == GuardMode::On
        && let Some(gap) =
            admission_gap(&run.paths, d).unwrap_or_else(|e| Some(Gap::Error(e.message)))
        && !gaps.contains(&gap)
    {
        gaps.push(gap);
    }
    if !gaps.is_empty() {
        return Ok(Handback::Blocked(gaps));
    }
    accounted(run, d)
}

/// What the handback makes of dispatch `d`'s workspace once every process its worker could
/// have left writing is accounted for: by a live handback (`claude`), or by recovery's own
/// accounting for a dispatch it found dead that wrote its report (`record::store_result`). So
/// both make the one commit (E1), and a crash past it is reconciled the same way. Never
/// `Handback::Blocked`.
pub(crate) fn accounted(run: &Run, d: &Dispatch) -> Result<Handback> {
    let log = Log::read(&run.paths)?;
    // An open integration's dispatch (an integrate, or an answer or continuation of one) goes
    // the integration's way: its one commit of exactly the admitted paths, or nothing. So an
    // integrate is a commit kind here, though never the Codex runner's (`COMMIT_KINDS`).
    if let Some(integ) = log.integration_of(d) {
        return super::integrate::handback(run, &log, d, integ);
    }
    if !COMMIT_KINDS.contains(&d.kind()) {
        return Ok(Handback::NoChange);
    }
    // An integrate attempt of a run recorded before leadhand integrated by replay (0.3.0), or
    // an answer or continuation of one: its worker rebased and committed itself.
    if let Some(origin) = log.integrate_origin(Some(*d))
        && log.integration_of(&origin).is_none()
    {
        return Ok(Handback::NoChange);
    }
    commit_kind(run, &log, d)
}

/// A commit kind's handback, its worker accounted for.
fn commit_kind(run: &Run, log: &Log, d: &Dispatch) -> Result<Handback> {
    let git = run.git()?;
    let branch = work_branch(run, &log.cards(&run.numbers()), d)?;
    // A retry after a crash past the commit: it is the dispatch's, and stands.
    if let Some(sha) = committed_before(run, d, &git, &branch)? {
        return Ok(Handback::Committed(sha, Vec::new()));
    }
    // The tip the dispatch started from; one issued before it was recorded has none, and its
    // branch's own commits stand.
    let tip = match given(&d.req.start_tip).filter(|t| !t.is_empty()) {
        Some(tip) => tip.clone(),
        None => head(&git, &branch_ref(&branch)?)?,
    };
    if let Some(found) = own_changes(run, log, d, &git, &branch, &tip)? {
        return Ok(Handback::Void(Box::new(found)));
    }
    let out = commit_dispatch(run, d, Staging::Eligible);
    if let Some(why) = out.commit_error.filter(|e| !e.is_empty()) {
        return Err(Error::msg(why.lossy().into_owned()));
    }
    match out.committed.filter(|c| !c.is_empty()) {
        Some(sha) => Ok(Handback::Committed(
            sha,
            out.gitlinks_skipped.unwrap_or_default(),
        )),
        None if !out.changes => Ok(Handback::NoChange),
        // Changes the commit passed over: they must not pass for committed work.
        None => Err(Error::msg(out.commit_skipped.map_or_else(
            || "the worker's changes were not committed".into(),
            |s| s.lossy().into_owned(),
        ))),
    }
}

/// The dispatch's own commit, when an earlier try made it: the branch's tip carries the
/// dispatch's trailer and its parent is the HEAD the intent recorded.
fn committed_before(run: &Run, d: &Dispatch, git: &Git, branch: &PyStr) -> Result<Option<String>> {
    let Some(intent) = crate::dispatch::read_json_object(&run.paths.dispatch_commit(d.id()))?
    else {
        return Ok(None);
    };
    let Some(before) = crate::dispatch::field::<String>(&intent, "head_before") else {
        return Ok(None);
    };
    let tip = head(git, &branch_ref(branch)?)?;
    if tip == before {
        return Ok(None);
    }
    let parent = ref_sha(git, os(&format!("{tip}^")))?;
    let body = git.run(&[os("log"), os("-1"), os("--format=%B"), os(&tip)])?;
    let body = String::from_utf8_lossy(&body).into_owned();
    let trailer = format!("{TRAILER}: {}", d.id());
    let ours = parent.as_deref() == Some(before.as_str())
        && py_splitlines(&body).contains(&trailer.as_str());
    Ok(ours.then_some(tip))
}

/// The worker's own Git changes (G5), with its processes stopped: `None` once what can be kept
/// is kept and undone; the `found` record of a void when what it changed can't be undone
/// safely, kept and put back by then.
pub(super) fn own_changes(
    run: &Run,
    log: &Log,
    d: &Dispatch,
    git: &Git,
    branch: &PyStr,
    tip: &str,
) -> Result<Option<events::Violation>> {
    // A void found by an earlier try is finished.
    if let Some(found) = log.check_violations().find(|v| {
        v.stage.as_deref() == Some("found")
            && given(&v.dispatch_id).map(String::as_str) == Some(d.id())
    }) {
        let found = found.clone();
        violations::void(run, d.id(), None)?;
        return Ok(Some(found));
    }
    let on = checked_out_branch(git)?;
    let at = head(git, &branch_ref(branch)?)?;
    let safe = on.as_ref() == Some(branch)
        && operation(git)?.is_none()
        && (at == tip || is_ancestor(git, os(tip), os(&at))?);
    if !safe {
        let found = violations::handback_found(run, log, d, tip, branch)?;
        violations::void(run, d.id(), Some(found.clone()))?;
        return Ok(Some(found));
    }
    crate::git::stage::refuse_tracked_scratch(git)?;
    keep_own_commits(run, log, d, git, branch, tip, &at)?;
    Ok(None)
}

/// G5's safe cases: commits on top of `tip` (the branch is at `at`) and a staged index. What
/// they hold is kept on `refs/leadhand/<run id>/violations/kept-<n>` (the worktree's state as
/// a saved commit when it differs from `at`), recorded `violation{by: kept}`, which voids
/// nothing, and the branch and the index put back at `tip`, the files left as they are; then
/// recorded `restored`. Nothing when there is neither. Repeat-safe after a crash at any point.
fn keep_own_commits(
    run: &Run,
    log: &Log,
    d: &Dispatch,
    git: &Git,
    branch: &PyStr,
    tip: &str,
    at: &str,
) -> Result<()> {
    let mine = |stage: &str| {
        log.violations().find(|v| {
            by(v) == KEPT
                && v.stage.as_deref() == Some(stage)
                && given(&v.dispatch_id).map(String::as_str) == Some(d.id())
        })
    };
    if mine("restored").is_some() {
        return Ok(());
    }
    let prior = mine("found");
    // What a crash between leadhand's staging and its commit left staged is not the worker's.
    let staged = !staged_by_leadhand(run, d, at)? && !index_matches(git, "HEAD")?;
    let reset = at != tip || staged;
    if !reset && prior.is_none() {
        return Ok(());
    }
    if reset {
        // A whole mixed reset writes ORIG_HEAD, even if only the index changes (S1-R94).
        refuse_symbolic(git, os("ORIG_HEAD"))?;
    }
    let found = match prior {
        Some(found) => found.clone(),
        None => {
            let n = 1 + log
                .violations()
                .filter(|v| by(v) == KEPT && v.stage.as_deref() == Some("found"))
                .count();
            let saved_ref = PyStr::from(format!(
                "refs/leadhand/{}/violations/kept-{n}",
                run_id(run)?
            ));
            let saved = snapshot_for_keep(git, &saved_ref)?;
            let found = events::Violation {
                stage: Some("found".into()),
                by: Some(KEPT.into()),
                dispatch_id: Some(Some(d.id().to_string())),
                card: Some(d.req.card.clone()),
                dispatch_kind: Some(Some(d.kind().to_string())),
                n: Some(i64::try_from(n).unwrap_or(i64::MAX)),
                r#ref: Some(saved_ref),
                saved: Some(Some(saved)),
                paths: Some(Some(violations::staged_paths(git, tip)?)),
                head_moved: Some(Some(at != tip)),
                index_dirty: Some(Some(staged)),
                expected_head: Some(Some(tip.to_string())),
                expected_branch: Some(Some(branch.clone())),
                refs: Some(Some(PyMap::default())),
                preserved: Some(Some(PyMap::default())),
                ..events::Violation::default()
            };
            append_event(&run.paths, Event::Violation(found.clone()))?;
            found
        }
    };
    let saved_ref = found.r#ref.clone().unwrap_or_default();
    let saved = match given(&found.saved) {
        Some(saved) => saved.clone(),
        None => earlier_save(git, &saved_ref, &found, tip, reset)?,
    };
    // A retry must never discard a newer commit or index. A stash keeps the former as
    // its first parent and the latter as its second parent's tree.
    if reset
        && !((saved == at && !staged)
            || (ref_sha(git, os(&format!("{saved}^")))?.as_deref() == Some(at)
                && index_matches(git, &format!("{saved}^2"))?))
    {
        return Err(Error::msg(format!(
            "the branch or index differs from the save for {}; refusing to reset",
            saved_ref.shown()
        )));
    }
    keep_ref(
        git,
        &saved_ref,
        &saved,
        "leadhand: keep a worker's own Git changes",
    )?;
    if reset {
        // The branch and the index back at the tip; the files as the worker left them.
        git.run(&[os("reset"), os("--quiet"), os("--mixed"), os(tip), os("--")])?;
    }
    append_event(
        &run.paths,
        Event::Violation(events::Violation {
            stage: Some("restored".into()),
            by: Some(KEPT.into()),
            dispatch_id: Some(Some(d.id().to_string())),
            card: Some(d.req.card.clone()),
            n: found.n,
            r#ref: Some(saved_ref),
            saved: Some(Some(saved)),
            ..events::Violation::default()
        }),
    )?;
    Ok(())
}

/// A staged index found without a recorded save ID. When the reset already ran we can
/// check the stash against the recorded base and paths and the files left in place.
/// Never use that weaker evidence to authorize a reset.
fn earlier_save(
    git: &Git,
    name: &PyStr,
    found: &events::Violation,
    tip: &str,
    reset: bool,
) -> Result<String> {
    let name_os = name.to_os()?;
    refuse_symbolic(git, &name_os)?;
    let invalid = || {
        Error::msg(format!(
            "cannot verify the earlier save at {}",
            name.shown()
        ))
    };
    let Some(saved) = direct_value(git, &name_os)? else {
        return if reset {
            snapshot_for_keep(git, name)
        } else {
            Err(invalid())
        };
    };
    if given(&found.index_dirty) != Some(&true)
        || given(&found.head_moved) != Some(&false)
        || ref_sha(git, os(&format!("{saved}^")))?.as_deref() != Some(tip)
        || ref_sha(git, os(&format!("{saved}^2^")))?.as_deref() != Some(tip)
        || given(&found.paths) != Some(&changed_paths(git, tip, &format!("{saved}^2"))?)
        || !saved_files_match(git, &saved)?
    {
        return Err(invalid());
    }
    Ok(saved)
}

/// Of what dispatch `d`'s worker's own commits and staged index held, kept at its handback
/// (G5, `violation{by: kept}`), each path leadhand's commit of the work, `committed` (none
/// when it made none), didn't take: one Git ignores, one untracked when the dispatch was
/// issued, or one no commit takes. That path is only on the kept ref. Empty when nothing was
/// kept.
pub fn kept_only(run: &Run, d: &Dispatch, committed: Option<&str>) -> Result<Vec<PyStr>> {
    let log = Log::read(&run.paths)?;
    let found = log.violations().find(|v| {
        by(v) == KEPT
            && v.stage.as_deref() == Some("found")
            && given(&v.dispatch_id).map(String::as_str) == Some(d.id())
    });
    let Some(found) = found else {
        return Ok(Vec::new());
    };
    let kept = given(&found.paths).cloned().unwrap_or_default();
    let taken: HashSet<PyStr> = match (committed, given(&found.expected_head)) {
        (Some(sha), Some(tip)) if !kept.is_empty() => {
            changed_paths(&run.git()?, tip, sha)?.into_iter().collect()
        }
        _ => HashSet::new(),
    };
    Ok(kept.into_iter().filter(|p| !taken.contains(p)).collect())
}

/// Whether what is staged is leadhand's own staging for the dispatch's commit: its intent is
/// recorded (`dispatch::commit` writes it just before it stages) and the branch is still at
/// `at`, the HEAD the intent records.
fn staged_by_leadhand(run: &Run, d: &Dispatch, at: &str) -> Result<bool> {
    let intent = crate::dispatch::read_json_object(&run.paths.dispatch_commit(d.id()))?;
    let before = intent.and_then(|i| crate::dispatch::field::<String>(&i, "head_before"));
    Ok(before.as_deref() == Some(at))
}

/// Whether the index is exactly the tree of `commit`.
fn index_matches(git: &Git, commit: &str) -> Result<bool> {
    let argv = [
        os("diff"),
        os("--cached"),
        os("--quiet"),
        os("--no-ext-diff"),
        os("--ignore-submodules=none"),
        os(commit),
        os("--"),
    ];
    let out = git.output(&argv)?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(git.failure(&argv, &out)),
    }
}

/// What each gap says, for the dispatch's block in a run of `mode`: one line each.
pub fn described(gaps: &[Gap], mode: GuardMode) -> Vec<String> {
    gaps.iter().map(|gap| describe(gap, mode)).collect()
}

/// The gaps as a blocked result and `recovery_blocked` record them: each one's words, and the
/// process it names (a live one, or one that can't be classified), which the operator's
/// acknowledgment looks for again (D27).
pub fn gap_records(gaps: &[Gap], mode: GuardMode) -> Vec<events::GapRecord> {
    gaps.iter()
        .map(|gap| events::GapRecord {
            why: PyStr::from(describe(gap, mode)),
            process: match gap {
                Gap::Alive(p) | Gap::Unclassified(p) => Some(events::GapProcess {
                    pid: i64::from(p.pid),
                    start: p.start.clone(),
                    ppid: i64::from(p.ppid),
                    pgid: i64::from(p.pgid),
                    sid: i64::from(p.sid),
                }),
                _ => None,
            },
        })
        .collect()
}

/// What `gap` says, in the words a blocked result records, for a run in `mode`.
pub(crate) fn describe(gap: &Gap, mode: GuardMode) -> String {
    let proc =
        |p: &crate::quiesce::census::ProcRecord| format!("pid {} (started {})", p.pid, p.start);
    match gap {
        Gap::NoMechanism => match mode {
            GuardMode::Off => {
                "the run is unguarded: no coverage mechanism holds its workers' processes"
                    .to_string()
            }
            // A guarded launch on macOS has the sandbox's profile, which holds nothing until
            // the launch's sandbox folders are recorded; elsewhere there is none to have.
            GuardMode::On if cfg!(target_os = "macos") => {
                "no coverage mechanism holds the worker's processes: the launch's sandbox \
                 folders are not recorded"
                    .to_string()
            }
            GuardMode::On => {
                "no coverage mechanism holds the worker's processes on this platform".to_string()
            }
        },
        Gap::OpenWriter { tool, tool_use_id } => {
            format!("the census has no matching end for the admitted {tool} call {tool_use_id}")
        }
        Gap::LostRecord { tool_use_id } => {
            format!("the census lost the record of the worker's call {tool_use_id}")
        }
        Gap::CensusLine(line) => {
            format!("the census's line {line} can't be read: a record is lost")
        }
        Gap::NoResult { tool_use_id } => format!(
            "the worker's call {tool_use_id} has no result in its transcript, so it may still run"
        ),
        Gap::Transcript(why) => format!("the worker's transcript can't be read: {why}"),
        Gap::Alive(p) => format!("a process of the worker's is still alive: {}", proc(p)),
        Gap::Unclassified(p) => format!(
            "a process can't be told to be the worker's or not: {}",
            proc(p)
        ),
        Gap::LauncherGone => {
            "the coverage mechanism lived in the launcher, which is gone".to_string()
        }
        Gap::TableUnreadable => "the process table, or the record of which process is the \
                                 session's claude, can't be read"
            .to_string(),
        Gap::Unvouched(why) => format!("nothing vouches for what the launch's sandbox says: {why}"),
        Gap::Error(why) => format!("the accounting failed: {why}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::next::tests::{SONNET, log, requested, started, world};
    use crate::quiesce::census::{self, Caller, CensusEvent, Outcome, tests::line};

    // Give the live handback a clear process scan. This review needs no Git
    // once it clears, and there is deliberately no transcript to consult here.
    #[test]
    fn a_clear_process_scan_does_not_release_a_guarded_writer() {
        const ID: &str = "c1-a1-review-1";
        const LAUNCH: &str = "fedcba9876543210fedcba9876543210";
        let w = world("");
        let paths = &w.run.paths;
        let events = log(&[
            ("launched", &format!(r#""guard":"on","launch":"{LAUNCH}""#)),
            ("dispatch_requested", &requested(ID, "review", 1, SONNET)),
            ("worker_started", &started(ID, "worker")),
        ]);
        let lines: String = events
            .raws
            .iter()
            .map(|r| format!("{}\n", r.get()))
            .collect();
        std::fs::write(&paths.events, lines).unwrap();
        std::fs::write(&paths.holder, format!(r#"{{"launch":"{LAUNCH}"}}"#)).unwrap();
        let d = events.dispatch(Some(ID)).unwrap();
        let clear = |mode| {
            after_account(
                &w.run,
                &d,
                mode,
                Ok(Accounting::Accounted { stopped: vec![] }),
            )
            .unwrap()
        };
        for (agent, tool, id) in [
            ("worker", "Bash", "b"),
            ("worker", "Edit", "e"),
            ("other", "Write", "w"),
            ("", "Write", "reply"),
        ] {
            let role = if agent.is_empty() {
                "leadhand:supervisor"
            } else {
                "leadhand:implementer"
            };
            let mut call = line(LAUNCH, agent, id, CensusEvent::Start, vec![]);
            call.tool = tool.into();
            call.caller = Some(Caller {
                session_id: "s".into(),
                agent_type: role.into(),
            });
            census::append(paths, &call).unwrap();
            assert_eq!(clear(GuardMode::Off), Handback::NoChange);
            let got = clear(GuardMode::On);
            assert!(matches!(got, Handback::Blocked(_)), "{tool}: {got:?}");
            call.event = CensusEvent::Ended {
                outcome: Outcome::Succeeded,
            };
            census::append(paths, &call).unwrap();
            assert_eq!(clear(GuardMode::On), Handback::NoChange);
        }
        std::fs::write(
            &paths.holder,
            r#"{"launch":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
        )
        .unwrap();
        assert!(matches!(clear(GuardMode::On), Handback::Blocked(_)));
    }
}
