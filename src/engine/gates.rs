//! The end-of-run gates' I/O (the Python `engine` module: `_request_run`, `_start_wave`'s cut,
//! `_recut_final`, `_after_run_result`'s gate record and fix acceptance, `_base_worktree`): what
//! the shell carries out for `decide`, which decides which gate, wave or re-run is due
//! (`next::gates`, `next::run_level`).
//!
//! Every Git call runs in the run's worktree (`Run::git`), or in the repository for the
//! evidence base worktree's preparation (`git::base_worktree`). The writes are: the checkout
//! of the run branch or the final branch in the run's worktree; the final branch
//! `<run branch>--card-final`, cut and re-cut with a compare-and-swap `update-ref` (created
//! only when missing); the run-scoped refs `refs/leadhand/<run id>/final/<wave>` and
//! `…/violations/<n>-final` that keep a fix wave's unaccepted commits (S2-R47; made only where
//! no ref is, `keep_ref`); the run branch's fast-forward to a clean fix; and the evidence base
//! worktree. None is written through a symbolic ref (S1-R94).
//! Before a gate or a fix wave's review is requested, and before a fix is accepted, the
//! commits it examines or records are taken into the run's copy (`git::copy`, C32).
//!
//! Crash points sit at the Python's positions (S2-R34): `before_gate_record` before a gate's
//! result is recorded; `before_fast_forward` and `after_fast_forward` around a fix's
//! acceptance.

use std::ffi::OsStr;
use std::path::PathBuf;

use super::cards::{Dispatch, Log, Run, final_branch, final_card, heads, os};
use super::next::{RunRequest, RunState};
use super::protocol::RUN_CHECK_KINDS;
use super::shell::{
    Guard, NewDispatch, append_request, check_out, checked_commits, fast_forward_run, holding,
};
use super::violations::{
    copy_check, copy_check_before_check, ensure_clean, put_back_from_copy, run_id,
};
use crate::briefs_write::{BriefSpec, write_brief};
use crate::error::{Error, Result};
use crate::git::Git;
use crate::git::base_worktree::{BaseWorktree, Record, prepare};
use crate::git::cards::{branch_ref, keep_ref, ref_snapshot, refuse_symbolic};
use crate::git::untracked_files;
use crate::git::workspace::head;
use crate::pytext::{path_text, pure_path};
use crate::state::events::{self, given};
use crate::state::{Event, append_event, two_phase, two_phase_resume};
use crate::testing::crash_point;
use crate::wire::{PyMap, PyStr};

// --------------------------------------------------------------------------
// Requests

/// Writes a run-level brief and appends its `dispatch_requested`, card `None`
/// (`_request_run`). A gate runs on the run branch, a wave's implementer and review on the
/// final branch. Checks are guarded like card checks (R14'); a wave's implementer like an
/// integrate worker (it commits on the final branch, but must leave the run branch alone); an
/// evidence dispatch, first run or re-run, starts from a freshly reset base worktree; a gate
/// also records `gate_started` with the commit it examines. Deterministic, as a card's request.
pub(super) fn request_run(st: &RunState, r: &RunRequest) -> Result<()> {
    let run = st.run;
    let branch = if r.wave.is_none() {
        run.branch.clone()
    } else {
        final_branch(run)
    };
    let check = RUN_CHECK_KINDS.contains(&r.kind.as_str());
    if check {
        // The commits a gate or a fix wave's review examines are taken first (C32).
        holding(run, &checked_commits(&r.extra))?;
    }
    check_out(st, None, &branch)?;
    let mut guard = Guard::default();
    if check {
        let why = PyStr::from(format!("before {} {}", r.kind, r.dispatch_id));
        ensure_clean(run, &branch, &why, None, false, false)?;
        let git = run.git()?;
        let expected_head = head(&git, &branch_ref(&branch)?)?;
        // The head the gate examines, the final head, is taken before it runs (C32).
        holding(run, &[&expected_head])?;
        // H4: the workspace the check is given is that head's checkout.
        crate::testing::run_point("before_run_check_compare");
        copy_check_before_check(run, &run.ws, &expected_head, false, &why)?;
        let snap = ref_snapshot(&git, &run.branch, run_id(run)?)?;
        guard.expected_branch = Some(Some(branch.clone()));
        guard.expected_head = Some(Some(expected_head));
        guard.refs = Some(Some(PyMap(
            snap.0.into_iter().map(|(k, v)| (k, Some(v))).collect(),
        )));
    } else if r.kind == "final_fix" {
        let git = run.git()?;
        let run_ref = run.run_ref();
        let run_tip = head(&git, &run_ref.to_os()?)?;
        guard.refs = Some(Some(PyMap(vec![(run_ref.clone(), Some(run_tip))])));
        guard.ref_scope = Some(Some(vec![run_ref]));
        guard.start_tip = Some(Some(head(&git, &branch_ref(&branch)?)?));
        guard.untracked = Some(Some(untracked_files(&run.git()?).map_err(Error::from)?));
    }
    let mut extra = r.extra.clone();
    if r.kind == "evidence" {
        let path = base_worktree(run, false)?;
        *extra.entry(&PyStr::from("base_worktree"), || None) = Some(path_text(&path));
    }
    let cards: Vec<String> = r.cards.iter().map(u32::to_string).collect();
    let mut full = PyMap(vec![
        (
            PyStr::from("base"),
            Some(PyStr::from(run.base_sha.as_str())),
        ),
        (PyStr::from("branch"), Some(run.branch.clone())),
        (
            PyStr::from("test_first"),
            Some(PyStr::from(run.config.run.test_first.as_str())),
        ),
        (PyStr::from("cards"), Some(PyStr::from(cards.join(",")))),
    ]);
    for (k, v) in &extra.0 {
        *full.entry(k, || None) = v.clone();
    }
    if let Some(gate) = &r.gate {
        let started = st.log.events.iter().any(|e| {
            matches!(e, Event::GateStarted(g) if g.dispatch_id.as_deref() == Some(&r.dispatch_id))
        });
        if !started {
            let Some(examined) = given(&guard.expected_head).cloned() else {
                return Err(Error::msg("KeyError: 'expected_head'"));
            };
            append_event(
                &run.paths,
                Event::GateStarted(events::GateStarted {
                    gate: Some(gate.clone()),
                    examined_sha: Some(examined),
                    dispatch_id: Some(r.dispatch_id.clone()),
                    ..events::GateStarted::default()
                }),
            )?;
        }
    }
    let (brief, report) = write_brief(&BriefSpec {
        kind: &r.kind,
        ws: &run.ws,
        git_common: &run.tree(&run.ws)?.common,
        deck: &run.deck,
        card: None,
        attempt: r.attempt,
        dispatch_id: &r.dispatch_id,
        extra: &full,
        notes: &r.notes,
    })?;
    let new = NewDispatch {
        dispatch_id: &r.dispatch_id,
        card: None,
        attempt: r.attempt,
        kind: &r.kind,
        role: &r.role,
        route: &r.route,
        extra: &extra,
        notes: &r.notes,
        resume: None,
        gate: Some(r.gate.clone()),
        wave: Some(r.wave),
    };
    append_request(st, &new, &brief, &report, guard)
}

// --------------------------------------------------------------------------
// The final branch

/// A ref's commit, `None` when there is none (`_ref_value`: `for-each-ref
/// --format=%(objectname) <ref>`).
fn ref_value(git: &Git, name: &PyStr) -> Result<Option<String>> {
    let out = git.run(&[
        os("for-each-ref"),
        os("--format=%(objectname)"),
        &name.to_os()?,
    ])?;
    let sha = String::from_utf8_lossy(out.trim_ascii()).into_owned();
    Ok((!sha.is_empty()).then_some(sha))
}

/// Moves the final branch from `old` to `to` (compare-and-swap; created only when it is
/// missing), after keeping `old` on `keep` (`keep_ref`: made only where no ref is). Nothing is
/// written through a symbolic ref (S1-R94): a final branch that is one, dangling or not, is
/// refused, naming it, before anything is written, and so is a keep ref that is one.
fn move_final(
    git: &Git,
    name: &PyStr,
    old: Option<&str>,
    to: &str,
    keep: (&str, String),
    message: &str,
) -> Result<()> {
    let name_os = name.to_os()?;
    refuse_symbolic(git, &name_os)?;
    if let Some(old) = old {
        keep_ref(git, &PyStr::from(keep.1), old, keep.0)?;
    }
    git.run(&[
        os("update-ref"),
        os("-m"),
        os(message),
        os("--no-deref"),
        &name_os,
        os(to),
        os(old.unwrap_or_default()),
    ])?;
    Ok(())
}

/// Cuts the final branch for fix wave `wave` at the run head `head` (`_start_wave`'s cut),
/// keeping an earlier wave's unaccepted commits on `refs/leadhand/<run id>/final/<wave - 1>`;
/// records `card_cut{card: "final", wave}`. The workspace leaves the final branch first.
pub(super) fn cut_final(st: &RunState, wave: i64, head_sha: &str) -> Result<()> {
    let run = st.run;
    let branch = final_branch(run);
    check_out(st, None, &run.branch)?;
    let git = run.git()?;
    let name = heads(&branch);
    let old = ref_value(&git, &name)?;
    if old.as_deref() != Some(head_sha) {
        let keep = format!("refs/leadhand/{}/final/{}", run_id(run)?, wave - 1);
        move_final(
            &git,
            &name,
            old.as_deref(),
            head_sha,
            ("leadhand: keep an unaccepted fix wave", keep),
            "leadhand: cut the final fix branch",
        )?;
    }
    append_event(
        &run.paths,
        Event::CardCut(events::CardCut {
            card: Some(final_card()),
            branch: Some(branch),
            base: Some(head_sha.to_string()),
            wave: Some(Some(wave)),
            ..events::CardCut::default()
        }),
    )?;
    Ok(())
}

/// R36: the fresh re-run of a voided fix wave implementer starts from the run head
/// (`_recut_final`). The final branch is moved back there (compare-and-swap), and the voided
/// worker's commits are kept only on `refs/leadhand/<run id>/violations/<n>-final`, so the fix
/// review never covers them. Recorded as `card_cut{card: "final", recut_after}`; repeat-safe.
pub(super) fn recut_final(st: &RunState, dispatch_id: &str) -> Result<()> {
    let run = st.run;
    let done = st.log.events.iter().any(|e| {
        matches!(e, Event::CardCut(c) if given(&c.recut_after).map(String::as_str) == Some(dispatch_id))
    });
    if done {
        return Ok(());
    }
    let d = dispatch(&st.log, dispatch_id)?;
    let found = st
        .log
        .violations()
        .find(|v| {
            given(&v.dispatch_id).map(String::as_str) == Some(dispatch_id)
                && v.stage.as_deref() == Some("found")
        })
        .ok_or_else(|| Error::msg("StopIteration"))?;
    let git = run.git()?;
    let branch = final_branch(run);
    let head_sha = head(&git, &run.run_ref().to_os()?)?;
    let name = heads(&branch);
    let old = ref_value(&git, &name)?;
    if old.as_deref() != Some(head_sha.as_str()) {
        check_out(st, None, &run.branch)?;
        let n = found
            .n
            .map_or_else(|| "None".to_string(), |n| n.to_string());
        let keep = format!("refs/leadhand/{}/violations/{n}-final", run_id(run)?);
        move_final(
            &git,
            &name,
            old.as_deref(),
            &head_sha,
            ("leadhand: keep a voided final fix", keep),
            "leadhand: re-cut the final fix branch",
        )?;
    }
    append_event(
        &run.paths,
        Event::CardCut(events::CardCut {
            card: Some(final_card()),
            branch: Some(branch),
            base: Some(head_sha),
            wave: Some(given(&d.req.wave).copied()),
            recut_after: Some(Some(dispatch_id.to_string())),
            ..events::CardCut::default()
        }),
    )?;
    Ok(())
}

fn dispatch<'l>(log: &'l Log, id: &str) -> Result<Dispatch<'l>> {
    log.dispatch(Some(id))
        .ok_or_else(|| Error::msg(format!("no dispatch {id} was requested")))
}

// --------------------------------------------------------------------------
// Results

/// Records a gate's result, past the crash point before it (`_after_run_result`).
pub(super) fn record_gate(run: &Run, event: Event) -> Result<()> {
    crash_point("before_gate_record");
    append_event(&run.paths, event)?;
    Ok(())
}

/// Accepts a clean fix wave: fast-forwards the run branch to the reviewed fix tip `target`,
/// as intent, move and completion; with the intent already recorded (a crash came after it),
/// the move and the completion only (`_after_run_result`'s acceptance). Idempotent: a run
/// branch that already contains the target is left where it is.
pub(super) fn accept_fix(
    run: &Run,
    dispatch_id: &str,
    wave: Option<i64>,
    target: &str,
    started: bool,
) -> Result<()> {
    // The commit the acceptance records is taken first (C32).
    holding(run, &[target])?;
    let git = run.git()?;
    let act = || fast_forward_run(run, &git, target);
    let done = |_: &String| {
        Event::Accepted(events::Accepted {
            card: Some(final_card()),
            wave: Some(wave),
            sha: Some(target.to_string()),
            dispatch_id: Some(Some(dispatch_id.to_string())),
            ..events::Accepted::default()
        })
    };
    if started {
        two_phase_resume(&run.paths, act, "after_fast_forward", done)?;
    } else {
        // H4: the tip accepted is its checkout in the workspace.
        let why = PyStr::from(format!("accepting the fix wave's tip {target}"));
        copy_check(run, &run.ws, target, false, &why)?;
        let intent = Event::AcceptStarted(events::AcceptStarted {
            card: Some(final_card()),
            wave: Some(wave),
            target: Some(target.to_string()),
            dispatch_id: Some(Some(dispatch_id.to_string())),
            ..events::AcceptStarted::default()
        });
        two_phase(
            &run.paths,
            intent,
            "before_fast_forward",
            act,
            "after_fast_forward",
            done,
        )?;
    }
    Ok(())
}

// --------------------------------------------------------------------------
// The evidence base worktree

/// The run's evidence base worktree, `<repo>/.worktrees/<workspace name>--base`
/// (`_base_worktree_path`).
pub(crate) fn base_worktree_path(run: &Run) -> PathBuf {
    let root = crate::paths::shown_absolute(&run.root);
    let name = root.file_name().unwrap_or_default();
    crate::git::workspace::base_worktree_path(&run.repo, &run.ws, name)
}

/// The base worktree an evidence dispatch recorded (its `extra`'s `base_worktree`), else the
/// run's.
pub(super) fn base_worktree_at(run: &Run, d: &Dispatch) -> PathBuf {
    match d
        .extra()
        .get(&PyStr::from("base_worktree"))
        .cloned()
        .flatten()
        .filter(|p| !p.is_empty())
    {
        Some(p) => pure_path(OsStr::new(&p.to_os_lossy())),
        None => base_worktree_path(run),
    }
}

/// Puts the evidence base worktree back exactly, creating it when missing (`_base_worktree`,
/// R60): `git::base_worktree::prepare`, with this run's crash window read from its events
/// and `base_worktree_added` and `base_worktree_ready` recorded when due. With `put_back`
/// (`violations::restore_base`, for an evidence worker's violation that lists paths under
/// `copy_differs`), what the reset left that isn't the base's checkout is put back from the
/// run's copy before it is compared, so the change that violation records isn't recorded again.
pub(super) fn base_worktree(run: &Run, put_back: bool) -> Result<PathBuf> {
    let path = base_worktree_path(run);
    let shown = path_text(&path);
    let log = Log::read(&run.paths)?;
    let (mut added, mut ready) = (-1_i64, -1_i64);
    for e in &log.events {
        match e {
            Event::BaseWorktreeAdded(a) if a.path.as_ref() == Some(&shown) => added = seq(e),
            Event::BaseWorktreeReady(r) if r.path.as_ref() == Some(&shown) => ready = seq(e),
            _ => {}
        }
    }
    let b = BaseWorktree {
        repo: &run.repo,
        path: &path,
        base: &run.base_sha,
        run_id: run_id(run)?,
        run_dir: &run.root,
        crash_window: added > ready,
    };
    let path = prepare(&b, &mut |step| {
        let event = match step {
            Record::Added => Event::BaseWorktreeAdded(events::BaseWorktreeAdded {
                path: Some(shown.clone()),
                ..events::BaseWorktreeAdded::default()
            }),
            Record::Ready => Event::BaseWorktreeReady(events::BaseWorktreeReady {
                path: Some(shown.clone()),
                ..events::BaseWorktreeReady::default()
            }),
        };
        append_event(&run.paths, event).map(drop)
    })?;
    // The reset leaves as it is a file Git reads as unchanged, which is what H4 found at the
    // evidence handback: it is put back here, as that violation's restore.
    if put_back {
        put_back_from_copy(run, &path, &run.base_sha, true)?;
    }
    // H4: the reset left the base's checkout, compared whole, ignored files included; a HEAD
    // the reset didn't leave at the base is an error (this is before an evidence worker is
    // given the tree, and before `restore_base` records `restored`).
    crate::testing::run_point("before_evidence_compare");
    copy_check_before_check(
        run,
        &path,
        &run.base_sha,
        true,
        &PyStr::from("after the evidence reset"),
    )?;
    Ok(path)
}

fn seq(e: &Event) -> i64 {
    i64::try_from(e.seq()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::fixture::{Fixture, git_at};

    const TOPIC: &str = "refs/heads/topic";
    const FINAL: &str = "refs/heads/leadhand/demo--card-final";
    const KEEP: &str = "refs/leadhand/abc123abc123/final/1";

    /// A repository with the operator's `topic` at a commit of its own: the repository, its
    /// `Git`, the base and topic's commit.
    fn operator_repo(f: &Fixture) -> (PathBuf, Git, String, String) {
        let repo = f.make_repo("repo");
        let base = f.git(&repo, &["rev-parse", "HEAD"]);
        let topic = f.git(
            &repo,
            &["commit-tree", "-m", "the operator's topic", "HEAD^{tree}"],
        );
        f.git(&repo, &["update-ref", TOPIC, &topic]);
        let git = git_at(&repo).unwrap();
        (repo, git, base, topic)
    }

    fn moved(git: &Git, old: Option<&str>, to: &str) -> Result<()> {
        let keep = ("leadhand: keep an unaccepted fix wave", KEEP.to_string());
        move_final(git, &PyStr::from(FINAL), old, to, keep, "leadhand: cut")
    }

    // S1-R94: a keep ref a worker made symbolic is never written through; the cut is refused,
    // naming it, and the final branch is not moved.
    #[test]
    fn move_final_refuses_a_symbolic_keep_ref() {
        let f = Fixture::new();
        let (repo, git, base, topic) = operator_repo(&f);
        let fix = f.git(
            &repo,
            &["commit-tree", "-p", &base, "-m", "fix", "HEAD^{tree}"],
        );
        f.git(&repo, &["update-ref", FINAL, &fix]);
        f.git(&repo, &["symbolic-ref", KEEP, TOPIC]);
        let out = moved(&git, Some(&fix), &base);
        assert_eq!(f.git(&repo, &["rev-parse", TOPIC]), topic);
        let want = format!("{KEEP} is a symbolic ref to {TOPIC}");
        assert!(
            out.as_ref().is_err_and(|e| e.message.contains(&want)),
            "{out:?}"
        );
        assert_eq!(f.git(&repo, &["rev-parse", FINAL]), fix);
    }

    // S1-R94: a final branch a worker made symbolic, dangling or not, is never written through
    // (nor its dangling target made); the cut is refused, naming it, and no keep is made.
    #[test]
    fn move_final_refuses_a_symbolic_final_branch() {
        for (target, exists) in [(TOPIC, true), ("refs/heads/not-yet", false)] {
            let f = Fixture::new();
            let (repo, git, base, topic) = operator_repo(&f);
            f.git(&repo, &["symbolic-ref", FINAL, target]);
            let old = exists.then_some(topic.as_str());
            let out = moved(&git, old, &base);
            let held = f.git(&repo, &["for-each-ref", "--format=%(objectname)", target]);
            assert_eq!(held, if exists { topic.clone() } else { String::new() });
            let want = format!("{FINAL} is a symbolic ref to {target}");
            assert!(
                out.as_ref().is_err_and(|e| e.message.contains(&want)),
                "{out:?}"
            );
            assert_eq!(f.git(&repo, &["for-each-ref", KEEP]), "");
        }
    }

    // S1-R94: on a retry after a crash between the keep and the move, the keep already holds
    // the old tip and is left; one holding another commit is refused, naming it.
    #[test]
    fn move_final_refuses_a_keep_ref_holding_another_commit() {
        let f = Fixture::new();
        let (repo, git, base, topic) = operator_repo(&f);
        let fix = f.git(
            &repo,
            &["commit-tree", "-p", &base, "-m", "fix", "HEAD^{tree}"],
        );
        f.git(&repo, &["update-ref", FINAL, &fix]);
        f.git(&repo, &["update-ref", KEEP, &fix]);
        moved(&git, Some(&fix), &base).unwrap();
        assert_eq!(f.git(&repo, &["rev-parse", FINAL]), base);
        assert_eq!(f.git(&repo, &["rev-parse", KEEP]), fix);
        f.git(&repo, &["update-ref", KEEP, &topic]);
        f.git(&repo, &["update-ref", FINAL, &fix]);
        let out = moved(&git, Some(&fix), &base);
        let want = format!("{KEEP} holds {topic}, where leadhand keeps {fix}");
        assert!(
            out.as_ref().is_err_and(|e| e.message.contains(&want)),
            "{out:?}"
        );
        assert_eq!(f.git(&repo, &["rev-parse", KEEP]), topic);
        assert_eq!(f.git(&repo, &["rev-parse", FINAL]), fix);
    }
}
