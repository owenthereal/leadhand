//! Integration: rebasing a card branch onto the run tip when other cards were accepted while it
//! waited (the Python `engine` module: `_accept`'s integration, `_rebase`, `_integration_step`'s
//! rebase). The I/O the shell carries out for `decide`; which step is due, the integrate attempt
//! after a conflict, the re-review and the verify that follow are `next`'s.
//!
//! The rebase runs in the run's worktree, on the card branch only: its commits are never signed,
//! it never updates other branches and never autostashes (`git::cards::rebase_onto`). The
//! card's tip before integration is kept first on the integration's `keep` ref
//! (`refs/leadhand/<run id>/integration/<card>-<k>`, made only where no ref is, never through a
//! symbolic one: `git::cards::keep_ref`, S1-R94), and whatever an implementer left in the
//! worktree is kept and cleared before the rebase (R30). In-place runs are gone (deliberate
//! change 1), so nothing here looks for ignored files a rebase could overwrite.
//!
//! Crash points sit at the Python's positions (S2-R34): `before_rebase` after the `keep` ref
//! is written, `after_rebase` before `rebased` or `conflict` is recorded.
//!
//! What is integrated is what the run recorded (C5): the run tip it accepted last and the tip
//! it recorded for the card. The card branch's ref is only checked against that tip, before
//! anything is written and again before the rebase; a branch that is elsewhere is refused,
//! named, and nothing is rebased, as a verify whose card branch moved is refused.
//!
//! A rebase that conflicts is aborted, and no worker rebases (design E4, D22, D23): leadhand
//! integrates the card itself, in steps each recorded before the next.
//!
//! 1. **The record** (`record_integration`): the three-way merge of the run tip and the card's
//!    tip, made in the run's copy with their full IDs as its labels, the replay set (every
//!    path where the merge's tree differs from the run tip) and the scratch name of each
//!    conflict's side, written to `integrations/<id>.json`, then `integration_recorded`.
//! 2. **The replay** (`write_replay`): the card branch is put at the run tip, its commits kept
//!    on the integration's `keep` ref, and the merge's tree written into the checkout, once;
//!    then `replay_written`. It is written again only after the checkout was kept and put back
//!    (a void, the operator's acknowledgment of a blocked dispatch: `Log::needs_replay`), or
//!    when, before anything was dispatched to it, the checkout isn't the replay as recorded
//!    (`replay_held`): what it holds is kept and cleared first (`write_replay_again`).
//! 3. **The dispatch**: an integrate worker, on a Claude route, briefed with each conflict,
//!    the files that hold its sides (`brief_values`) and Git's records, and told to run no Git.
//! 4. **The handback** (`handback`), of the integrate or of an answer or continuation of it,
//!    once its worker is accounted for and stopped: leadhand lists every path where the
//!    checkout differs from the run tip, reads the report's `## Resolutions`, classifies every
//!    path (`replay::classify`) and makes the one commit of exactly the admitted paths
//!    (`dispatch::commit`, `Staging::Exactly`), then `integration_resolved`. Short of that it
//!    stages nothing, leaves the branch and the checkout as they are and records why
//!    (`integration_open`); a worker edit it can't admit voids the attempt through the
//!    violation path. A conflict leadhand can't verify leaves the integration open with the
//!    tree it would commit, until the operator acknowledges exactly that tree
//!    (`acknowledge --integration`, D27); `commit_acknowledged` then commits it, or records
//!    the new candidate when it changed.
//!
//! Crash points, only on a conflict's path: `before_integration_record`, `before_replay`
//! (the card branch is at the run tip, nothing written), `after_replay` (written, not
//! recorded), `after_replay_recorded` (written and recorded, nothing dispatched) and
//! `after_integrate_request` (`shell::request_dispatch`).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use serde::Deserialize;

use super::cards::{Dispatch, Log, Run, card_branch, is_card, os, work_branch};
use super::handback::{Handback, own_changes};
use super::next::RunState;
use super::report_text::read_text;
use super::shell::{check_out, holding};
use super::violations::{self, ensure_clean, run_id};
use crate::briefs_write::write_scratch_bytes;
use crate::dispatch::commit::{
    commit_dispatch_at, exact_commit, sparse_removed_done, sparse_removed_kept, untracked_to_take,
};
use crate::error::{Error, Result};
use crate::git::cards::{
    branch_ref, current_branch, is_ancestor, keep_ref, merge_base, rebase_onto, refuse_symbolic,
};
use crate::git::preserve::hide_again;
use crate::git::replay::{
    self, AllowedPaths, ConflictedEntry, InfoRecord, IntegrationRecord, MergeRecord, Reason, Side,
    Unverifiable,
};
use crate::git::workspace::head;
use crate::git::{GIT_TIMEOUT, Git, split_nul, tree_of_exactly, unhide_index_entries};
use crate::pytext::path_text;
use crate::state::events::{self, IntegrationStarted, given};
use crate::state::{CardRef, Event, append_event};
use crate::testing::crash_point;
use crate::wire::PyStr;

/// The card's branch as the run records it, else the name it is cut under.
fn branch_of(run: &Run, log: &Log, card: u32) -> Result<PyStr> {
    let cards = log.cards(&run.numbers());
    // `fold_cards(events, ctx.numbers)[card]`.
    let c = cards
        .get(&card)
        .ok_or_else(|| Error::msg(format!("KeyError: {card}")))?;
    Ok(card_branch(run, c))
}

/// The refusal of a card branch that isn't at `tip`, the tip the run recorded for the card (C5).
fn at_tip(git: &Git, card: u32, branch: &PyStr, tip: &str) -> Result<()> {
    let now = head(git, &branch_ref(branch)?)?;
    if now == tip {
        return Ok(());
    }
    Err(Error::msg(format!(
        "card {card}: integration refused: the card branch {} is at {now}, not at the tip the \
         run recorded for it, {tip}",
        branch.shown()
    )))
}

/// Integrates a card whose branch does not contain the run tip (`_accept`'s first branch):
/// records `integration_started` with `onto`, the run tip to rebase onto, `tip`, the card's
/// tip, both as the run recorded them, and the ref that keeps the tip, then rebases. A card
/// branch that isn't at `tip` is refused first, with nothing written.
pub(super) fn integrate(run: &Run, card: u32, onto: &str, tip: &str) -> Result<()> {
    let log = Log::read(&run.paths)?;
    let branch = branch_of(run, &log, card)?;
    let git = run.git()?;
    at_tip(&git, card, &branch, tip)?;
    let k = 1 + log
        .events
        .iter()
        .filter(|e| matches!(e, Event::IntegrationStarted(i) if is_card(i.card.as_ref(), card)))
        .count();
    let keep = format!("refs/leadhand/{}/integration/{card}-{k}", run_id(run)?);
    let (integ, _) = append_event(
        &run.paths,
        Event::IntegrationStarted(IntegrationStarted {
            card: Some(CardRef::Number(card.into())),
            onto: Some(onto.to_string()),
            tip: Some(tip.to_string()),
            keep: Some(keep.into()),
            ..IntegrationStarted::default()
        }),
    )?;
    let Event::IntegrationStarted(integ) = integ else {
        unreachable!("append_event returns the event it appended");
    };
    rebase(run, card, &branch, &integ)
}

/// Rebases an integrating card again, from its latest `integration_started` (`_integration_step`
/// after a crash between the intent and its outcome).
pub(super) fn rebase_again(run: &Run, card: u32) -> Result<()> {
    let log = Log::read(&run.paths)?;
    let branch = branch_of(run, &log, card)?;
    let integ = log
        .events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::IntegrationStarted(i) if is_card(i.card.as_ref(), card) => Some(i.clone()),
            _ => None,
        })
        .ok_or_else(|| Error::msg("list index out of range"))?;
    rebase(run, card, &branch, &integ)
}

/// Rebases the card branch onto the run tip `integ` recorded, then records `rebased` or
/// `conflict` (`_rebase`). Repeat-safe: a card branch that already contains the run tip counts
/// as rebased; on a conflict `rebase_onto` has aborted the rebase. Any other card branch must
/// be at the tip `integ` recorded, else it is refused and nothing is rebased (C5). The card's
/// tip before integration is kept on `integ`'s `keep` ref first; anything left in the
/// workspace (an implementer's leftovers, or a rebase a dead process left in progress) is kept
/// and cleared, which puts the card branch back where it was.
fn rebase(run: &Run, card: u32, branch: &PyStr, integ: &IntegrationStarted) -> Result<()> {
    let git = run.git()?;
    let tip = integ
        .tip
        .clone()
        .ok_or_else(|| Error::msg("KeyError: 'tip'"))?;
    if let Some(keep) = integ.keep.as_ref().filter(|k| !k.is_empty()) {
        // Made only where no ref is; on a retry one already holding the tip is left (S1-R94).
        keep_ref(&git, keep, &tip, "leadhand: card tip before integration")?;
    }
    crash_point("before_rebase");
    let why = PyStr::from(format!("before rebasing card {card}"));
    ensure_clean(run, branch, &why, None, false, true)?;
    let onto = integ
        .onto
        .clone()
        .ok_or_else(|| Error::msg("KeyError: 'onto'"))?;
    let card_ref = branch_ref(branch)?;
    let conflicts = if is_ancestor(&git, os(&onto), &card_ref)? {
        None
    } else {
        at_tip(&git, card, branch, &tip)?;
        rebase_onto(&git, branch, &onto)?
    };
    crash_point("after_rebase");
    let card_ref_event = Some(CardRef::Number(card.into()));
    let event = match conflicts {
        None => Event::Rebased(events::Rebased {
            card: card_ref_event,
            onto: Some(onto),
            tip: Some(head(&git, &card_ref)?),
            ..events::Rebased::default()
        }),
        // A conflict, its list empty when Git names no file for it (a directory rename).
        Some(paths) => Event::Conflict(events::Conflict {
            card: card_ref_event,
            onto: Some(onto),
            paths: Some(paths),
            ..events::Conflict::default()
        }),
    };
    append_event(&run.paths, event)?;
    Ok(())
}

// --------------------------------------------------------------------------
// The integration of a conflicting card (design E4)

/// What `LEADHAND_TEST_MERGE_RECORD` puts in place of what Git's merge reported.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HookedMerge {
    exit: Option<i32>,
    conflicted: Option<Vec<ConflictedEntry>>,
    messages: Option<Vec<InfoRecord>>,
}

/// The merge's report with the testing hook's fields in place of Git's, when the hook is set.
fn hooked(mut merged: MergeRecord) -> Result<MergeRecord> {
    let Some(file) = crate::testing::merge_record() else {
        return Ok(merged);
    };
    let text = std::fs::read(&file).map_err(|e| Error::io(&file, e))?;
    let hook: HookedMerge = serde_json::from_slice(&text)
        .map_err(|e| Error::msg(format!("{}: {e}", file.display())))?;
    if let Some(exit) = hook.exit {
        merged.exit = exit;
    }
    if let Some(conflicted) = hook.conflicted {
        merged.conflicted = conflicted;
    }
    if let Some(messages) = hook.messages {
        merged.messages = messages;
    }
    Ok(merged)
}

/// The scratch name of each side of each conflicted path: `side-<k>-base`, `-run` or `-card`,
/// `<k>` the path's place among the conflicted paths, from 1, in Git's order.
fn sides_of(merged: &MergeRecord) -> Vec<Side> {
    let mut order: Vec<&PyStr> = Vec::new();
    for e in &merged.conflicted {
        if !order.contains(&&e.path) {
            order.push(&e.path);
        }
    }
    merged
        .conflicted
        .iter()
        .map(|e| {
            let k = 1 + order.iter().position(|p| **p == e.path).unwrap_or_default();
            let side = match e.stage {
                1 => "base",
                2 => "run",
                _ => "card",
            };
            Side {
                path: e.path.clone(),
                stage: e.stage,
                scratch: PyStr::from(format!("side-{k}-{side}")),
            }
        })
        .collect()
}

/// Records the integration of `card`, whose rebase conflicted, before anything changes (step 1
/// of the module's doc): the merge of the run tip its latest `integration_started` names and
/// the tip the run records for the card now (C5: the tip that integration started from; or,
/// for a conflict taken up again, where the card branch was left), as Git reports it, with its
/// replay set. Its ID is `c<card>-i<k>`. Nothing in the workspace is touched. Repeat-safe: a
/// crash before the event writes the same record again.
pub(super) fn record_integration(st: &RunState, card: u32) -> Result<()> {
    let run = st.run;
    if st.log.open_integration(card).is_some() {
        return Ok(());
    }
    crash_point("before_integration_record");
    let integ = st
        .log
        .events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::IntegrationStarted(i) if is_card(i.card.as_ref(), card) => Some(i),
            _ => None,
        })
        .ok_or_else(|| Error::msg(format!("card {card}: no integration was started")))?;
    let c = st
        .cards
        .get(&card)
        .ok_or_else(|| Error::msg(format!("KeyError: {card}")))?;
    let onto = integ
        .onto
        .clone()
        .ok_or_else(|| Error::msg("KeyError: 'onto'"))?;
    let tip = c
        .tip
        .clone()
        .filter(|t| !t.is_empty())
        .or_else(|| integ.tip.clone())
        .ok_or_else(|| Error::msg("KeyError: 'tip'"))?;
    let branch = card_branch(run, c);
    at_tip(&run.git()?, card, &branch, &tip)?;
    let copy = holding(run, &[&onto, &tip])?;
    let base = merge_base(copy.git(), os(&onto), os(&tip))?;
    let merged = hooked(replay::merge(&copy, &base, &onto, &tip)?)?;
    let replay = replay::replay_set(&copy, &onto, &merged)?;
    let k = 1 + st
        .log
        .events
        .iter()
        .filter(|e| matches!(e, Event::IntegrationRecorded(i) if is_card(i.card.as_ref(), card)))
        .count();
    let id = format!("c{card}-i{k}");
    // The ref that keeps the card's commits: the one its rebase made, unless the branch has
    // moved since.
    let keep = match &integ.keep {
        Some(keep) if integ.tip.as_deref() == Some(tip.as_str()) && !keep.is_empty() => {
            keep.clone()
        }
        _ => PyStr::from(format!("refs/leadhand/{}/integration/{id}", run_id(run)?)),
    };
    let tree = merged.tree.clone();
    let record = IntegrationRecord {
        base: base.clone(),
        run_tip: onto.clone(),
        card_tip: tip.clone(),
        sides: sides_of(&merged),
        merge: merged,
        replay,
    };
    replay::write_record(&run.paths, &id, &record)?;
    append_event(
        &run.paths,
        Event::IntegrationRecorded(events::IntegrationRecorded {
            card: Some(CardRef::Number(card.into())),
            id: Some(id),
            onto: Some(onto),
            tip: Some(tip),
            base: Some(base),
            keep: Some(keep),
            tree: Some(tree),
            ..events::IntegrationRecorded::default()
        }),
    )?;
    Ok(())
}

/// The open integration of `card`, its ID and its record.
fn open_record<'l>(
    run: &Run,
    log: &'l Log,
    card: u32,
) -> Result<(&'l events::IntegrationRecorded, &'l str, IntegrationRecord)> {
    let integ = log
        .open_integration(card)
        .ok_or_else(|| Error::msg(format!("card {card} has no integration open")))?;
    let id = integ
        .id
        .as_deref()
        .ok_or_else(|| Error::msg("KeyError: 'id'"))?;
    Ok((integ, id, replay::read_record(&run.paths, id)?))
}

/// A replay that moves the card branch writes ORIG_HEAD. Check it before switching branches
/// or keeping and clearing any leftovers, including when the replay resumes (S1-R94).
fn check_out_for_replay(st: &RunState, card: u32, branch: &PyStr, onto: &str) -> Result<()> {
    let git = st.run.git()?;
    if head(&git, &branch_ref(branch)?)? != onto {
        refuse_symbolic(&git, os("ORIG_HEAD"))?;
    }
    check_out(st, Some(card), branch)
}

/// Writes the replay of `card`'s open integration (step 2 of the module's doc): the card
/// branch checked out and put at the run tip, its tip kept on the integration's `keep` ref
/// first and what an implementer left in the workspace kept and cleared (R30); then the
/// merge's tree written into the checkout (`replay::write_tree`) and `replay_written`
/// recorded. A card branch already at the run tip (a crash after the move; a checkout kept and
/// put back since the last replay) gets only the tree written again; one that is at neither
/// tip is refused, named, with nothing written (C5). Repeat-safe.
pub(super) fn write_replay(st: &RunState, card: u32) -> Result<()> {
    let run = st.run;
    let (integ, id, record) = open_record(run, &st.log, card)?;
    let c = st
        .cards
        .get(&card)
        .ok_or_else(|| Error::msg(format!("KeyError: {card}")))?;
    let branch = card_branch(run, c);
    check_out_for_replay(st, card, &branch, &record.run_tip)?;
    let git = run.git()?;
    if head(&git, &branch_ref(&branch)?)? != record.run_tip {
        at_tip(&git, card, &branch, &record.card_tip)?;
        if let Some(keep) = integ.keep.as_ref().filter(|k| !k.is_empty()) {
            keep_ref(
                &git,
                keep,
                &record.card_tip,
                "leadhand: card tip before integration",
            )?;
        }
        let why = PyStr::from(format!("before replaying card {card}'s integration"));
        ensure_clean(run, &branch, &why, None, false, true)?;
        git.run(&[
            os("reset"),
            os("--quiet"),
            os("--hard"),
            os(&record.run_tip),
        ])?;
    }
    crash_point("before_replay");
    let copy = holding(run, &[&record.run_tip, &record.card_tip])?;
    replay::write_tree(&copy, &record, &run.ws)?;
    crash_point("after_replay");
    append_event(
        &run.paths,
        Event::ReplayWritten(events::ReplayWritten {
            card: Some(CardRef::Number(card.into())),
            id: Some(id.to_string()),
            tip: Some(record.run_tip),
            ..events::ReplayWritten::default()
        }),
    )?;
    crash_point("after_replay_recorded");
    Ok(())
}

/// Whether the checkout is the replay of `card`'s open integration as recorded (spec E4's
/// crash safety, before anything is dispatched to it): the workspace on the card's branch, at
/// the run tip, and every path the replay wrote, that conflicted or that differs from the run
/// tip holding what the replay wrote (`replay::not_as_written`).
pub(super) fn replay_held(st: &RunState, card: u32) -> Result<bool> {
    let run = st.run;
    let (_, _, record) = open_record(run, &st.log, card)?;
    let c = st
        .cards
        .get(&card)
        .ok_or_else(|| Error::msg(format!("KeyError: {card}")))?;
    let branch = card_branch(run, c);
    let git = run.git()?;
    if current_branch(&git)?.as_ref() != Some(&branch)
        || head(&git, &branch_ref(&branch)?)? != record.run_tip
    {
        return Ok(false);
    }
    let changed = changed_paths(run, &git, &record, &[])?;
    let copy = holding(run, &[&record.run_tip, &record.card_tip])?;
    Ok(replay::not_as_written(&copy, &record, &run.ws, &changed)?.is_empty())
}

/// Writes the replay of `card`'s open integration again when the checkout, which nothing was
/// dispatched to since the replay was written, isn't the replay as recorded (`replay_held`):
/// whatever it holds is kept and cleared first, as an implementer's leftovers are (R30,
/// `ensure_clean`), so an edit made before the dispatch is kept on its own ref, never taken
/// for the integrator's; then the replay is written from the record (`write_replay`).
pub(super) fn write_replay_again(st: &RunState, card: u32) -> Result<()> {
    let run = st.run;
    let (_, id, record) = open_record(run, &st.log, card)?;
    let c = st
        .cards
        .get(&card)
        .ok_or_else(|| Error::msg(format!("KeyError: {card}")))?;
    let branch = card_branch(run, c);
    check_out_for_replay(st, card, &branch, &record.run_tip)?;
    let why = PyStr::from(format!(
        "before writing card {card}'s replay again: the checkout wasn't the replay of \
         integration {id} as recorded"
    ));
    ensure_clean(run, &branch, &why, None, false, true)?;
    write_replay(st, card)
}

/// What an integrate brief says of integration `id` (step 3 of the module's doc), for the
/// dispatch `dispatch_id` of `card`: its `conflicts`, each conflicted path as a resolution
/// line names it with the file that holds each of its sides, written here into the dispatch's
/// scratch folder (the bytes of that stage; a side that isn't there, or is a gitlink, has no
/// file and is said so); and its `records`, every informational record of Git's with its
/// number, `Auto-merging` included (ruling 7).
pub(super) fn brief_values(
    run: &Run,
    card: u32,
    dispatch_id: &str,
    id: &str,
) -> Result<(PyStr, PyStr)> {
    let record = replay::read_record(&run.paths, id)?;
    let copy = run.copy()?;
    let mut paths: Vec<&PyStr> = Vec::new();
    for e in &record.merge.conflicted {
        if !paths.contains(&&e.path) {
            paths.push(&e.path);
        }
    }
    let mut conflicts: Vec<PyStr> = Vec::new();
    for path in &paths {
        conflicts.push(PyStr::from(format!("- {}", replay::quoted(path))));
        for (stage, name) in [(1, "the merge base"), (2, "the run tip"), (3, "the card")] {
            let entry = record
                .merge
                .conflicted
                .iter()
                .find(|e| e.path == **path && e.stage == stage);
            let side = record
                .sides
                .iter()
                .find(|s| s.path == **path && s.stage == stage);
            let mut line = PyStr::from(format!("  - {name}: "));
            match (entry, side) {
                (Some(entry), Some(side)) => match replay::side(&copy, entry)? {
                    Some(bytes) => {
                        let file = write_scratch_bytes(
                            &run.ws,
                            Some(i64::from(card)),
                            dispatch_id,
                            &side.scratch.lossy(),
                            &bytes,
                        )?;
                        line.push(&path_text(&file));
                    }
                    None => line.push_str(&format!(
                        "(a gitlink, at commit {}: only `kept run` can be taken at this path)",
                        entry.object
                    )),
                },
                _ => line.push_str("(the path is not there)"),
            }
            conflicts.push(line);
        }
    }
    if conflicts.is_empty() {
        conflicts.push("(Git names no conflicting path: see its records below)".into());
    }
    let mut records: Vec<PyStr> = Vec::new();
    for (i, m) in record.merge.messages.iter().enumerate() {
        let mut line = PyStr::from(format!("{}. ", i + 1));
        line.push(&one_line(&m.message));
        if !m.paths.is_empty() {
            let named: Vec<String> = m.paths.iter().map(replay::quoted).collect();
            line.push_str(&format!(" (paths: {})", named.join(", ")));
        }
        records.push(line);
    }
    if records.is_empty() {
        records.push(if record.merge.exit == 0 {
            "(none: Git merged the two tips without a conflict; check the result)".into()
        } else {
            "(none, though Git reported a conflict: say in your report what you found)".into()
        });
    }
    Ok((PyStr::join(&conflicts, "\n"), PyStr::join(&records, "\n")))
}

/// Git's message on one line: its line ends as spaces, none at its end.
fn one_line(message: &PyStr) -> PyStr {
    let bytes: Vec<u8> = message
        .as_wtf8()
        .iter()
        .map(|b| if matches!(b, b'\n' | b'\r') { b' ' } else { *b })
        .collect();
    let end = bytes.iter().rposition(|b| *b != b' ').map_or(0, |i| i + 1);
    PyStr::from_wtf8(bytes[..end].to_vec()).unwrap_or_default()
}

/// Why `classify` refused a path or a line, in words.
fn reason_text(reason: &Reason) -> String {
    match reason {
        Reason::Unresolved => "no resolution line".into(),
        Reason::Ambiguous => "two different resolution lines".into(),
        Reason::Disagrees => "the checkout doesn't hold what its resolution line says".into(),
        Reason::SameAsReplay => "edited, but still as the replay wrote it".into(),
        Reason::MarkerLeft => "edited, but a conflict marker is left".into(),
        Reason::NoLine => "a worker edit with no line".into(),
        Reason::OutsideAllowed => "a worker edit outside the card's allowed paths".into(),
        Reason::NotConflicted => "a resolution line for a path that didn't conflict".into(),
        Reason::NotAWorkerEdit => "a `worker edit` line for a path that isn't a worker edit".into(),
        Reason::NoSuchRecord(n) => {
            format!("a `record {}` line, and Git wrote no such record", n + 1)
        }
        Reason::Gitlink => {
            "a gitlink, which leadhand never stages: only `kept run` can be taken there".into()
        }
    }
}

/// What a look at an open integration's checkout came to (`settle`).
enum Settled {
    /// The report's `## Resolutions` can't be read, or there is no report: why.
    Unreadable(PyStr),
    /// Something is refused: each path or line with its reason; and, when a worker edit is
    /// among them that leadhand can't admit, the words that void the attempt.
    Refused {
        refused: Vec<events::RefusedRecord>,
        void: Option<PyStr>,
    },
    /// The tree Git would stage isn't the tree leadhand computed: why.
    Differs(PyStr),
    /// Every path is classified and admitted: the paths to stage, the candidate tree, and
    /// the reported conflicts leadhand can't verify.
    Admitted {
        paths: Vec<PyStr>,
        tree: String,
        unverifiable: Vec<events::UnverifiableRecord>,
    },
}

/// Every path where the checkout differs from the run tip, which the card branch is at
/// (ruling 1): tracked changes, deletions and untracked files, the ones untracked when the
/// dispatch started included. Left out is what every commit leaves out (ignored files and
/// scratch, files untracked when the run started, nested repositories, the run's own folders)
/// and a path the worker's sparse checkout took out of the worktree (`removed`) that the
/// replay didn't write.
fn changed_paths(
    run: &Run,
    git: &Git,
    record: &IntegrationRecord,
    removed: &[Vec<u8>],
) -> Result<Vec<PyStr>> {
    let out = git.run(&[
        os("status"),
        os("--porcelain=v1"),
        os("-z"),
        os("--untracked-files=all"),
        os("--no-renames"),
    ])?;
    let text = |bytes: &[u8]| PyStr::from_os(OsStr::from_bytes(bytes));
    let replay: BTreeSet<&PyStr> = record.replay.iter().map(|e| &e.path).collect();
    let (mut changed, mut loose) = (Vec::new(), Vec::new());
    for entry in split_nul(&out) {
        if let Some(path) = entry.strip_prefix(b"?? ") {
            loose.push(text(path));
        } else if let Some(path) = entry.get(3..).filter(|p| !p.is_empty()) {
            let hidden = removed.iter().any(|r| r.as_slice() == path);
            let path = text(path);
            if !hidden || replay.contains(&path) {
                changed.push(path);
            }
        }
    }
    changed.extend(untracked_to_take(&run.root, git, &loose, GIT_TIMEOUT)?);
    Ok(changed)
}

/// What dispatch `d`'s worker's sparse checkout took out of the worktree, with the index's
/// marks cleared (`Hidden::clear`): the one preparation of every look at an integration's
/// checkout (`settle`), at the handback, for the operator's acknowledgment and at the commit
/// of the tree they acknowledged, so that each computes the same tree. What the sparse
/// checkout removed is no deletion of the worker's, and an edit it hid is its work.
struct Hidden {
    /// Beside the commit's intent: the paths removed, kept before the marks are cleared, so
    /// that a retry after a crash in between still leaves them out (`sparse_removed_kept`).
    record: std::path::PathBuf,
    removed: Vec<Vec<u8>>,
}

impl Hidden {
    /// Keeps what `d`'s worker's sparse checkout removed beside its commit's intent, then
    /// clears the index's marks (`unhide_index_entries`).
    fn clear(run: &Run, git: &Git, d: &Dispatch) -> Result<Hidden> {
        let record = run.paths.dispatch_sparse_removed(d.id());
        let removed = sparse_removed_kept(git, &record)?;
        unhide_index_entries(git)?;
        Ok(Hidden { record, removed })
    }

    /// Marks again what the sparse checkout removed, and ends the record's span: the look is
    /// over and nothing was committed. (A commit marks them again itself.)
    fn restore(&self, git: &Git) -> Result<()> {
        hide_again(git, &self.removed)?;
        sparse_removed_done(&self.record)
    }
}

/// Looks at the checkout of the open integration `record` (of `card`) as its worker left it,
/// with what `report` says (the handing-back dispatch's, `None` when it wrote none): step 4 of
/// the module's doc, up to the commit. Nothing is staged, moved or recorded here; only the
/// candidate tree's objects are written, in the run's copy. `removed` is what the worker's
/// sparse checkout took out of the worktree, the index's marks cleared by the caller
/// (`Hidden::clear`).
fn settle(
    run: &Run,
    git: &Git,
    card: u32,
    record: &IntegrationRecord,
    report: Option<&str>,
    removed: &[Vec<u8>],
) -> Result<Settled> {
    let Some(report) = report else {
        return Ok(Settled::Unreadable("the worker wrote no report".into()));
    };
    let lines = match replay::parse_resolutions(report) {
        Ok(lines) => lines,
        Err(e) => return Ok(Settled::Unreadable(PyStr::from(e.message))),
    };
    let changed = changed_paths(run, git, record, removed)?;
    let copy = holding(run, &[&record.run_tip, &record.card_tip])?;
    let allowed = AllowedPaths::new(&run.card(card)?.allowed_paths);
    let classified = replay::classify(&copy, record, &run.ws, &changed, &lines, &allowed)?;
    if !classified.refused.is_empty() {
        let shown = |r: &replay::Refused| match &r.path {
            Some(path) => format!("{}: {}", path.shown(), reason_text(&r.reason)),
            None => reason_text(&r.reason),
        };
        let voids: Vec<String> = classified
            .refused
            .iter()
            .filter(|r| matches!(r.reason, Reason::NoLine | Reason::OutsideAllowed))
            .map(shown)
            .collect();
        let void = (!voids.is_empty()).then(|| {
            PyStr::from(format!(
                "the worker changed what its integration can't take: {}",
                voids.join("; ")
            ))
        });
        let refused = classified
            .refused
            .iter()
            .map(|r| events::RefusedRecord {
                path: r.path.clone(),
                reason: reason_text(&r.reason),
            })
            .collect();
        return Ok(Settled::Refused { refused, void });
    }
    let tree = replay::candidate_tree(&copy, &record.run_tip, &classified, &run.ws)?;
    // The commit stages exactly the paths the classification admitted (ruling 9), listed by
    // Git's status or not. Git's own staging knows the checkout's filters and line-ending
    // conversions; the candidate tree knows neither: the commit is made only where the two
    // agree.
    let admitted = classified.admitted();
    let staged = tree_of_exactly(git, &admitted)?;
    if staged != tree {
        return Ok(Settled::Differs(PyStr::from(format!(
            "Git would stage the tree {staged} for the admitted paths, not the tree leadhand \
             computed from the checkout's bytes, {tree}: a filter or a line-ending conversion \
             of the workspace changes what is committed"
        ))));
    }
    let said = replay::record_lines(report);
    let conflicted: BTreeSet<&PyStr> = record.merge.conflicted.iter().map(|e| &e.path).collect();
    let unverifiable = replay::unverifiable(record, &classified)
        .into_iter()
        .map(|u| match u {
            Unverifiable::Record(i) => {
                let m = &record.merge.messages[i];
                // A conflicted path was resolved, or the classification would have refused it.
                let unchecked: Vec<PyStr> = m
                    .paths
                    .iter()
                    .filter(|p| !conflicted.contains(p))
                    .cloned()
                    .collect();
                events::UnverifiableRecord {
                    record: Some(i as u64 + 1),
                    kind: Some(m.kind.clone()),
                    message: Some(one_line(&m.message)),
                    paths: Some(m.paths.clone()),
                    unchecked: (!unchecked.is_empty()).then_some(unchecked),
                    line: said.get(&i).map(|l| PyStr::from(l.as_str())),
                }
            }
            Unverifiable::ExitOnly => events::UnverifiableRecord::default(),
        })
        .collect();
    Ok(Settled::Admitted {
        paths: admitted,
        tree,
        unverifiable,
    })
}

/// The report dispatch `d` wrote, as its result's files keep it; `None` when it wrote none.
fn report_of(run: &Run, d: &Dispatch) -> Result<Option<String>> {
    let copy = run.card_dir(d.req.card.as_ref(), d.id()).join("report.md");
    read_text(&path_text(&copy))
}

/// `integration_open` for integration `id` of `card`, left so by dispatch `d`'s handback.
fn left_open(
    run: &Run,
    card: u32,
    id: &str,
    d: &Dispatch,
    fill: impl FnOnce(&mut events::IntegrationOpen),
) -> Result<()> {
    let mut open = events::IntegrationOpen {
        card: Some(CardRef::Number(card.into())),
        id: Some(id.to_string()),
        dispatch_id: Some(d.id().to_string()),
        unverifiable: Some(Vec::new()),
        refused: Some(Vec::new()),
        ..events::IntegrationOpen::default()
    };
    fill(&mut open);
    append_event(&run.paths, Event::IntegrationOpen(open))?;
    Ok(())
}

/// The integration's one commit, of exactly `paths`, its trailer naming `d`; then
/// `integration_resolved`. It is made only at `tree`, the tree leadhand compared before it
/// (the one the operator acknowledged, at their commit): when Git stages another (the checkout
/// changed since the comparison), the paths are unstaged again, nothing is committed, and the
/// integration stays open with `error` naming both trees (`Handback::NoChange`). A resolution
/// that changes nothing from the run tip (every conflict kept the run's side, and the card
/// changed nothing else) is resolved at the run tip, with no commit: the step after it finds
/// none of the card's changes left.
#[allow(clippy::too_many_arguments)]
fn commit(
    run: &Run,
    git: &Git,
    card: u32,
    id: &str,
    d: &Dispatch,
    branch: &PyStr,
    run_tip: &str,
    paths: Vec<PyStr>,
    tree: &str,
) -> Result<Handback> {
    // A test's way to change the checkout between the comparison and the staging.
    crate::testing::run_point("before_integration_staged");
    at_tip(git, card, branch, run_tip)?;
    let out = commit_dispatch_at(run, d, paths, run_tip, tree);
    if let Some(why) = out.commit_error.filter(|e| !e.is_empty()) {
        return Err(Error::msg(why.lossy().into_owned()));
    }
    if let Some(staged) = out.staged_tree {
        left_open(run, card, id, d, |open| {
            open.error = Some(Some(PyStr::from(format!(
                "Git staged the tree {staged} for the integration's commit, not {tree}, the \
                 tree leadhand compared: the checkout changed while the commit was made, so \
                 nothing is committed"
            ))));
        })?;
        return Ok(Handback::NoChange);
    }
    let made = match out.committed.filter(|c| !c.is_empty()) {
        Some(sha) => Handback::Committed(sha, out.gitlinks_skipped.unwrap_or_default()),
        None if !out.changes => Handback::NoChange,
        None => {
            return Err(Error::msg(out.commit_skipped.map_or_else(
                || "the integration's paths were not committed".into(),
                |s| s.lossy().into_owned(),
            )));
        }
    };
    let at = match &made {
        Handback::Committed(sha, _) => sha.as_str(),
        _ => run_tip,
    };
    resolved(run, card, id, d, at)?;
    Ok(made)
}

/// Records `integration_resolved` for integration `id`, committed as `commit` by dispatch `d`'s
/// handback, unless it is recorded.
fn resolved(run: &Run, card: u32, id: &str, d: &Dispatch, commit: &str) -> Result<()> {
    if Log::read(&run.paths)?.integration_resolved(id).is_some() {
        return Ok(());
    }
    append_event(
        &run.paths,
        Event::IntegrationResolved(events::IntegrationResolved {
            card: Some(CardRef::Number(card.into())),
            id: Some(id.to_string()),
            dispatch_id: Some(d.id().to_string()),
            commit: Some(commit.to_string()),
            ..events::IntegrationResolved::default()
        }),
    )?;
    Ok(())
}

/// The card `integ` is of.
fn card_of(integ: &events::IntegrationRecorded) -> Result<u32> {
    integ
        .card
        .as_ref()
        .and_then(CardRef::number)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| Error::msg("an integration names no card"))
}

/// The handback of dispatch `d`, an integrate or an answer or continuation of one, whose
/// integration `integ` was open when it was requested (step 4 of the module's doc), its worker
/// accounted for and stopped (ruling 9; `handback::accounted`). Nothing of an integration is
/// committed partially: either its one commit (`Handback::Committed`), or nothing staged and
/// the branch unmoved, with `integration_open` saying why (`Handback::NoChange`), or, for a
/// worker edit leadhand can't admit, the attempt void through the violation path, what the
/// worker left kept and the checkout put back (`Handback::Void`). The worker's own commits and
/// staged changes are kept and undone first, the files left as they are (G5). Repeat-safe: a
/// retry after a crash past the commit finds it by the dispatch's trailer and intent.
pub(super) fn handback(
    run: &Run,
    log: &Log,
    d: &Dispatch,
    integ: &events::IntegrationRecorded,
) -> Result<Handback> {
    let card = card_of(integ)?;
    let id = integ
        .id
        .as_deref()
        .ok_or_else(|| Error::msg("KeyError: 'id'"))?;
    let git = run.git()?;
    let branch = work_branch(run, &log.cards(&run.numbers()), d)?;
    if let Some(done) = log.integration_resolved(id) {
        // Resolved already: by this dispatch's handback, tried again, or by an earlier one.
        return Ok(match &done.commit {
            Some(sha) if done.dispatch_id.as_deref() == Some(d.id()) => {
                Handback::Committed(sha.clone(), Vec::new())
            }
            _ => Handback::NoChange,
        });
    }
    let record = replay::read_record(&run.paths, id)?;
    if let Some(sha) = exact_commit(
        &git,
        &run.paths.dispatch_commit(d.id()),
        &branch,
        d.id(),
        &record.run_tip,
        None,
    )? {
        resolved(run, card, id, d, &sha)?;
        return Ok(Handback::Committed(sha, Vec::new()));
    }
    if let Some(found) = own_changes(run, log, d, &git, &branch, &record.run_tip)? {
        return Ok(Handback::Void(Box::new(found)));
    }
    let report = report_of(run, d)?;
    let hidden = Hidden::clear(run, &git, d)?;
    let settled = settle(run, &git, card, &record, report.as_deref(), &hidden.removed)?;
    if let Settled::Admitted {
        paths,
        tree,
        unverifiable,
    } = &settled
        && unverifiable.is_empty()
    {
        // The commit marks what it leaves out again itself.
        return commit(
            run,
            &git,
            card,
            id,
            d,
            &branch,
            &record.run_tip,
            paths.clone(),
            tree,
        );
    }
    hidden.restore(&git)?;
    match settled {
        Settled::Refused {
            void: Some(why), ..
        } => {
            let mut found = violations::handback_found(run, log, d, &record.run_tip, &branch)?;
            found.why = Some(Some(why));
            violations::void(run, d.id(), Some(found.clone()))?;
            Ok(Handback::Void(Box::new(found)))
        }
        Settled::Refused { refused, .. } => {
            left_open(run, card, id, d, |open| open.refused = Some(refused))?;
            Ok(Handback::NoChange)
        }
        Settled::Unreadable(why) | Settled::Differs(why) => {
            left_open(run, card, id, d, |open| open.error = Some(Some(why)))?;
            Ok(Handback::NoChange)
        }
        Settled::Admitted {
            tree, unverifiable, ..
        } => {
            left_open(run, card, id, d, |open| {
                open.tree = Some(tree);
                open.unverifiable = Some(unverifiable);
            })?;
            Ok(Handback::NoChange)
        }
    }
}

/// The look at integration `record`'s checkout (of `card`) for the operator's acknowledgment
/// and for the commit of the tree they acknowledged (D27), by the report of `d`, the last
/// dispatch of its chain that handed back: one preparation for both, so that the tree the
/// operator is shown is the tree the commit computes. The card branch, `branch`, must be at
/// the run tip (C5), and what `d`'s worker's sparse checkout hid is left out as at the
/// handback (`Hidden`), the marks cleared; they are set again here when the look fails, and
/// by the caller after it.
fn look_for_acknowledgment(
    run: &Run,
    git: &Git,
    card: u32,
    record: &IntegrationRecord,
    d: &Dispatch,
    branch: &PyStr,
) -> Result<(Hidden, Settled)> {
    at_tip(git, card, branch, &record.run_tip)?;
    let report = report_of(run, d)?;
    let hidden = Hidden::clear(run, git, d)?;
    match settle(run, git, card, record, report.as_deref(), &hidden.removed) {
        Ok(settled) => Ok((hidden, settled)),
        Err(e) => {
            hidden.restore(git)?;
            Err(e)
        }
    }
}

/// The candidate tree of the open integration `id` of `card` as its checkout stands now, for
/// the operator's acknowledgment (D27): the tree leadhand would commit, by the report of
/// `d`, the last dispatch of its chain that handed back (`look_for_acknowledgment`), the
/// index's marks left as they were. An error, naming why, when the checkout no longer gives
/// one (a path refused, the report unreadable).
pub(super) fn candidate_now(
    run: &Run,
    log: &Log,
    card: u32,
    id: &str,
    d: &Dispatch,
) -> Result<String> {
    let git = run.git()?;
    let record = replay::read_record(&run.paths, id)?;
    let branch = work_branch(run, &log.cards(&run.numbers()), d)?;
    let (hidden, settled) = look_for_acknowledgment(run, &git, card, &record, d, &branch)?;
    hidden.restore(&git)?;
    match settled {
        Settled::Admitted { tree, .. } => Ok(tree),
        Settled::Refused { refused, .. } => Err(Error::msg(format!(
            "the checkout no longer gives a tree to commit: {}",
            refused
                .iter()
                .map(|r| match &r.path {
                    Some(path) => format!("{}: {}", path.shown(), r.reason),
                    None => r.reason.clone(),
                })
                .collect::<Vec<_>>()
                .join("; ")
        ))),
        Settled::Unreadable(why) | Settled::Differs(why) => Err(Error::msg(format!(
            "the checkout no longer gives a tree to commit: {}",
            why.lossy()
        ))),
    }
}

/// The commit of `card`'s open integration once the operator has acknowledged its candidate
/// tree (D27, ruling 5): the candidate is computed again, from the report of the last
/// dispatch of the chain that handed back, and only the acknowledged tree is committed, once,
/// its trailer naming that dispatch. A candidate that has changed commits nothing: the
/// integration is recorded open with what the checkout gives now, and the acknowledgment no
/// longer counts. Nothing when the integration isn't waiting on an acknowledged tree.
pub(super) fn commit_acknowledged(run: &Run, card: u32) -> Result<()> {
    let log = Log::read(&run.paths)?;
    let Some(integ) = log.open_integration(card) else {
        return Ok(());
    };
    let id = integ
        .id
        .as_deref()
        .ok_or_else(|| Error::msg("KeyError: 'id'"))?;
    let (Some(open), Some(ack)) = (
        log.integration_unverifiable(id),
        log.integration_acknowledged(id),
    ) else {
        return Ok(());
    };
    let d = log
        .dispatch(open.dispatch_id.as_deref())
        .ok_or_else(|| Error::msg(format!("integration {id}: its handback's dispatch is gone")))?;
    let git = run.git()?;
    let branch = work_branch(run, &log.cards(&run.numbers()), &d)?;
    let record = replay::read_record(&run.paths, id)?;
    let acknowledged = given(&ack.tree)
        .ok_or_else(|| Error::msg(format!("integration {id}: acknowledgment names no tree")))?;
    if let Some(sha) = exact_commit(
        &git,
        &run.paths.dispatch_commit(d.id()),
        &branch,
        d.id(),
        &record.run_tip,
        Some(acknowledged),
    )? {
        return resolved(run, card, id, &d, &sha);
    }
    let (hidden, settled) = look_for_acknowledgment(run, &git, card, &record, &d, &branch)?;
    if let Settled::Admitted { paths, tree, .. } = &settled
        && acknowledged == tree
    {
        return commit(
            run,
            &git,
            card,
            id,
            &d,
            &branch,
            &record.run_tip,
            paths.clone(),
            tree,
        )
        .map(|_| ());
    }
    hidden.restore(&git)?;
    left_open(run, card, id, &d, |open| match settled {
        Settled::Refused { refused, .. } => open.refused = Some(refused),
        Settled::Unreadable(why) | Settled::Differs(why) => open.error = Some(Some(why)),
        Settled::Admitted {
            tree, unverifiable, ..
        } => {
            open.tree = Some(tree);
            open.unverifiable = Some(unverifiable);
        }
    })
}
