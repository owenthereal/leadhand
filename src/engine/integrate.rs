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

use super::cards::{Log, Run, card_branch, is_card, os};
use super::violations::{ensure_clean, run_id};
use crate::error::{Error, Result};
use crate::git::Git;
use crate::git::cards::{branch_ref, is_ancestor, keep_ref, rebase_onto};
use crate::git::workspace::head;
use crate::state::events::{self, IntegrationStarted};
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
        Vec::new()
    } else {
        at_tip(&git, card, branch, &tip)?;
        rebase_onto(&git, branch, &onto)?
    };
    crash_point("after_rebase");
    let card_ref_event = Some(CardRef::Number(card.into()));
    let event = if conflicts.is_empty() {
        Event::Rebased(events::Rebased {
            card: card_ref_event,
            onto: Some(onto),
            tip: Some(head(&git, &card_ref)?),
            ..events::Rebased::default()
        })
    } else {
        Event::Conflict(events::Conflict {
            card: card_ref_event,
            onto: Some(onto),
            paths: Some(conflicts),
            ..events::Conflict::default()
        })
    };
    append_event(&run.paths, event)?;
    Ok(())
}
