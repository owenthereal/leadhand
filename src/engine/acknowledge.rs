//! The operator's acknowledgment (D27): `leadhand acknowledge RUN --dispatch ID [--note TEXT]`,
//! the one way past a dispatch blocked because leadhand could not account for every process its
//! worker could have left writing, at its handback or in recovery (D19). The operator runs it
//! after checking that nothing of the worker's still runs.
//!
//! It is the operator's alone: it takes the run's lock as `run` does, so it is refused while any
//! launch holds the run (which is whenever a supervisor or a worker can exist), and while it acts
//! the lock names it to a launch or another acknowledgment that comes (`RunLock`). Before that,
//! the CLI's caller check refuses it from inside any run, guarded or not, whatever the run
//! guard approved (`cli::caller`): a call of a session's, a worker's or what they started never
//! acknowledges. It is refused for any dispatch but one blocked this way, and for one
//! acknowledged already.
//!
//! Under the lock it first looks again for every writer leadhand knows of
//! (`quiesce::look_again`). If any is alive it changes nothing, leaves the checkout as it is, and
//! names them: the operator's word covers only the gaps in the evidence recorded before the
//! crash, never a writer leadhand can see. Then one save-and-retry rule covers every dispatch, a
//! card's or a run-level one:
//!
//! - a commit kind's found edits, and any commit its worker made, are kept as an implementer's
//!   leftovers, `leftovers/<n>` (stash-shaped, never on the branch), numbered and kept in one
//!   hold of the state lock as every such record is (`violations::keep_acknowledged`), and the
//!   checkout goes back to the tip the dispatch started from; `status` names the saved commit;
//! - a read-only kind's workspace (an evidence worker's base worktree) and the run's refs are
//!   compared and restored as at any handback (H4, R14'), whatever the run's ending, voiding the
//!   attempt when its worker changed them (`violations::restore_check`).
//!
//! Then `acknowledged` is appended, and the next `next` issues the same step again, for the same
//! card or the same run-level step, as for an interrupted one (`Log::interrupted`). So a crash
//! leadhand can't account for costs an attempt, never the work, and never a commit made beside a
//! live writer: the acknowledgment never commits the blocked work to the branch.
//!
//! When the run had ended, the acknowledgment opens its wrap-up again under the same lock
//! (`Log::wrap_up_since`, `finish::wrap_up`): the report and the handoff are written again, and
//! after an ending `run` won't resume (any but `blocked`) the branch release that ending skipped
//! while the dispatch was unaccounted for is made; nothing is issued again then. From then on
//! `status`, the outcome's reasons and the report name the dispatch acknowledged, never its
//! block (`shown_reasons`).
//!
//! Repeat-safe: after a crash part way the dispatch is still blocked, and the next
//! acknowledgment finishes the save the first one recorded instead of making another; after a
//! crash between `acknowledged` and the wrap-up it opened, the next one finishes that wrap-up.
//!
//! A dispatch of an open integration (an integrate, or an answer or continuation of one, E4)
//! is acknowledged the same way: its worker's partial resolution is the leftovers saved, the
//! checkout goes back to the run tip, where the integration's replay starts, and the next
//! `next` writes the replay again from the integration's record before it issues the step
//! again (`Log::needs_replay`). The integration stays open.
//!
//! The second action, `leadhand acknowledge RUN --integration ID --tree TREE [--note TEXT]`
//! (`integration`), is the one way past an integration left open with a conflict leadhand
//! can't verify (D23): one Git reported that names no conflicted file, names a path outside
//! them, or is only its exit status. The operator checks the tree leadhand would commit, which
//! `status` shows with Git's records and the worker's lines for them, and names it. Same lock,
//! same mark, and the same second look, here at every dispatch of the integration. It is
//! refused, with nothing recorded: for an ID that is not an integration left open that way;
//! while a dispatch of the integration is blocked and not acknowledged (`--dispatch` comes
//! first); while a writer is alive; and when `TREE` is not the candidate tree as leadhand
//! computes it at that moment (the refusal shows the candidate now). It records
//! `acknowledged {integration_id, tree, note}` and commits nothing itself: the commit is the
//! engine's next step, which computes the candidate again and commits only the acknowledged
//! tree (`integrate::commit_acknowledged`). In a run that has ended in a way `run` won't
//! resume, or whose cancel is requested, no step commits it: the acknowledgment says so, and
//! its record lets the run's copy go (`finish::remove_copy`).

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use super::cards::{Dispatch, Log, Run, py_absolute, work_branch};
use super::handback::{UNACCOUNTED_SOURCE, described};
use super::record::read_stdin;
use super::violations::{is_acknowledged_save, keep_acknowledged, restore_check, run_id};
use crate::briefs_write::strip_pystr;
use crate::cli::human::shell_quote;
use crate::dispatch::COMMIT_KINDS;
use crate::error::{EXIT_REFUSED, Error, Result};
use crate::launch::lock::RunLock;
use crate::paths::shown_absolute;
use crate::quiesce::look_again;
use crate::runsel;
use crate::state::events::{self, Outcome, given};
use crate::state::{Event, append_event};
use crate::wire::PyStr;

/// The `why` of the leftovers record an acknowledgment keeps. Words for the reader only: the
/// record is known by its mark, `acknowledged` (`violations::is_acknowledged_save`).
pub const WHY: &str = "the operator acknowledged the dispatch after its block: leadhand could \
                       not account for every process its worker could have left writing";

/// What an acknowledgment did (`acknowledge`).
#[derive(Clone, Debug, Default)]
pub struct Acknowledgment {
    /// The ref its worker's edits are saved at, when there were any to save.
    pub saved: Option<PyStr>,
    /// What its second look could not cover, in words: what the operator's word covers.
    pub uncovered: Vec<String>,
    /// The run's ending, when it was one `run` won't resume (any but `blocked`).
    pub ending: Option<Ending>,
    /// The open integration the dispatch worked on, when it did: its replay is written again.
    pub integration: Option<String>,
}

/// An ending `run` won't resume, as an acknowledgment after it found it.
#[derive(Clone, Debug, Default)]
pub struct Ending {
    /// Its outcome, with its qualifier when it has one: `failed`, `incomplete (cancelled)`.
    pub label: String,
    /// The branch release the acknowledgment made for it: the ending's skipped one, made now.
    pub released: Option<events::BranchReleased>,
}

/// Acknowledges dispatch `id` of the run at `run_dir`, with the operator's `note` (see the
/// module's doc). An error changes nothing it hasn't recorded: a refusal (the run's lock taken,
/// exit 3; a dispatch that isn't blocked this way, or a writer still alive, exit 1) changes
/// nothing at all.
pub fn dispatch(run_dir: &Path, id: &str, note: Option<&PyStr>) -> Result<()> {
    acknowledge(run_dir, id, note).map(|_| ())
}

/// `dispatch`, and what it did.
pub fn acknowledge(run_dir: &Path, id: &str, note: Option<&PyStr>) -> Result<Acknowledgment> {
    let run = Run::load(run_dir)?;
    let mut lock = RunLock::acquire(&run.paths, &PyStr::from(run_id(&run)?))?;
    lock.mark_acknowledging()?;
    crate::testing::run_point("acknowledge_holds_the_run");
    let log = Log::read(&run.paths)?;
    let Some(d) = log.dispatch(Some(id)) else {
        return Err(Error::msg(format!("this run has no dispatch {id}")));
    };
    // An acknowledgment a crash cut short after its record, before the wrap-up it opened was
    // made again, is finished; any other is refused.
    let acknowledged = log.events.iter().find_map(|e| match e {
        Event::Acknowledged(a) if given(&a.dispatch_id).map(String::as_str) == Some(id) => {
            Some(e.seq())
        }
        _ => None,
    });
    let unfinished = |at: u64| log.ended().is_some_and(|o| cut_short(&log.events, o, at));
    if acknowledged.is_some_and(|at| !unfinished(at)) {
        return Err(Error::msg(format!("dispatch {id} is acknowledged already")));
    }
    let blocked = d
        .result
        .is_some_and(|r| r.source.as_deref() == Some(UNACCOUNTED_SOURCE));
    if !blocked {
        return Err(Error::msg(format!(
            "dispatch {id} is not blocked on its worker's processes: only a dispatch leadhand \
             could not account for, at its handback or in recovery, is acknowledged"
        )));
    }
    let look = second_look(&run, &d, "the dispatch")?;
    let mut saved = None;
    // An integration's dispatch is a commit kind too (E4), whether leadhand replayed the
    // integration or, in a run an older leadhand recorded, its worker rebased.
    let integration = log.integration_of(&d);
    if COMMIT_KINDS.contains(&d.kind()) || log.integrate_origin(Some(d)).is_some() {
        let branch = work_branch(&run, &log.cards(&run.numbers()), &d)?;
        // An open integration's checkout goes back to the run tip, where its replay starts: a
        // continuation's own start is the commit its interrupted worker made.
        let tip = integration
            .and_then(|i| i.onto.as_ref())
            .or(given(&d.req.start_tip))
            .filter(|t| !t.is_empty());
        let Some(tip) = tip else {
            return Err(Error::msg(format!(
                "dispatch {id} recorded no tip it started from, so there is none to put its \
                 checkout back on"
            )));
        };
        saved = keep_acknowledged(&run, &d, &branch, tip, &PyStr::from(WHY))?;
    } else {
        restore_check(&run, &log, &d)?;
    }
    if acknowledged.is_none() {
        append_event(
            &run.paths,
            Event::Acknowledged(events::Acknowledged {
                dispatch_id: Some(Some(id.to_string())),
                note: note.cloned(),
                ..events::Acknowledged::default()
            }),
        )?;
    }
    let mode = crate::launch::history::run_mode(&log.events);
    let mut ending = None;
    if let Some(ended) = log.ended().cloned() {
        super::finish::wrap_up(&run)?;
        if ended.outcome.as_deref() != Some("blocked") {
            let log = Log::read(&run.paths)?;
            let released = log.events.iter().rev().find_map(|e| match e {
                Event::BranchReleased(r) => Some(r.clone()),
                _ => None,
            });
            ending = Some(Ending {
                label: label(&ended),
                released,
            });
        }
    }
    drop(lock);
    Ok(Acknowledgment {
        saved,
        uncovered: described(&look.uncovered, mode),
        ending,
        integration: integration.and_then(|i| i.id.clone()),
    })
}

/// The second look at dispatch `d` (`quiesce::look_again`): an error, with nothing changed,
/// when it can't be made or finds a writer alive. `again` is what the operator acknowledges
/// again once the writer is stopped: `the dispatch`, or the integration it worked on.
fn second_look(run: &Run, d: &Dispatch, again: &str) -> Result<crate::quiesce::SecondLook> {
    let id = d.id();
    let look = look_again(run, d)
        .map_err(|e| Error::msg(format!("{}; nothing was changed", e.message)))?;
    if !look.alive.is_empty() {
        let names: Vec<String> = look
            .alive
            .iter()
            .map(|p| format!("pid {} (started {})", p.pid, p.start))
            .collect();
        return Err(Error::msg(format!(
            "dispatch {id} may still have a writer: {} still alive; nothing was changed. Stop \
             it, then acknowledge {again} again",
            names.join(", ")
        )));
    }
    Ok(look)
}

/// What the acknowledgment of an integration's tree did (`integration`).
#[derive(Clone, Debug, Default)]
pub struct TreeAcknowledgment {
    /// What its second looks could not cover, in words: what the operator's word covers.
    pub uncovered: Vec<String>,
    /// Why nothing is committed, when nothing will be: the run had ended in a way `run` won't
    /// resume (any ending but `blocked`), or its cancel is requested or recorded, which ends it
    /// before any other step.
    pub ending: Option<String>,
    /// With no `ending`: a pause is requested and not yet recorded, so the run's next step
    /// ends it paused, and the commit comes at the next step of the launch after that.
    pub pause_first: bool,
}

/// Acknowledges the candidate tree `tree` of integration `id` of the run at `run_dir`, with
/// the operator's `note` (see the module's doc). A refusal (the run's lock taken, exit 3; any
/// other, exit 1) changes nothing at all, and nothing here commits: the acknowledgment is the
/// record the engine's next step commits by.
pub fn integration(
    run_dir: &Path,
    id: &str,
    tree: &str,
    note: Option<&PyStr>,
) -> Result<TreeAcknowledgment> {
    let run = Run::load(run_dir)?;
    let mut lock = RunLock::acquire(&run.paths, &PyStr::from(run_id(&run)?))?;
    lock.mark_acknowledging()?;
    crate::testing::run_point("acknowledge_holds_the_run");
    let log = Log::read(&run.paths)?;
    let recorded = log.events.iter().find_map(|e| match e {
        Event::IntegrationRecorded(i) if i.id.as_deref() == Some(id) => Some(i),
        _ => None,
    });
    let Some(integ) = recorded else {
        return Err(Error::msg(format!("this run has no integration {id}")));
    };
    // Every dispatch that worked on the integration, in the order they were requested.
    let chain: Vec<Dispatch> = log
        .dispatches()
        .filter(|d| {
            log.integration_of(d)
                .is_some_and(|i| i.id.as_deref() == Some(id))
        })
        .collect();
    if let Some(blocked) = log
        .unaccounted_handbacks()
        .find(|d| chain.iter().any(|c| c.id() == d.id()))
    {
        return Err(Error::msg(format!(
            "dispatch {} of integration {id} is blocked and not acknowledged; nothing was \
             changed. Acknowledge it first: {}",
            blocked.id(),
            command_line(&run.root, blocked.id()).to_string_lossy()
        )));
    }
    let acknowledged = log.integration_acknowledged(id);
    if let Some(a) = acknowledged
        && !log
            .ended()
            .is_some_and(|o| cut_short(&log.events, o, a.seq))
    {
        return Err(Error::msg(format!(
            "integration {id} is acknowledged already, at the tree {}",
            given(&a.tree).map_or("None", String::as_str)
        )));
    }
    let Some(open) = log.integration_unverifiable(id) else {
        return Err(Error::msg(format!(
            "integration {id} is not open with a conflict leadhand can't verify: only an \
             integration whose last handback left one is acknowledged, at the tree status \
             shows for it"
        )));
    };
    let mut uncovered = Vec::new();
    for d in &chain {
        uncovered.extend(second_look(&run, d, "the integration")?.uncovered);
    }
    let last = log.dispatch(open.dispatch_id.as_deref()).ok_or_else(|| {
        Error::msg(format!(
            "integration {id}: its handback's dispatch is not recorded"
        ))
    })?;
    let card = integ
        .card
        .as_ref()
        .and_then(events::CardRef::number)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| Error::msg(format!("integration {id} names no card")))?;
    let candidate = super::integrate::candidate_now(&run, &log, card, id, &last).map_err(|e| {
        Error::msg(format!(
            "integration {id}: {}; nothing was changed",
            e.message
        ))
    })?;
    if candidate != tree {
        return Err(Error::msg(format!(
            "integration {id}: {tree} is not the tree leadhand would commit now, which is \
             {candidate}; nothing was changed. Once you have checked that tree: {}",
            integration_command_line(&crate::testing::self_path(), &run.root, id, &candidate)
                .to_string_lossy()
        )));
    }
    if acknowledged.is_none() {
        append_event(
            &run.paths,
            Event::Acknowledged(events::Acknowledged {
                integration_id: Some(Some(id.to_string())),
                tree: Some(Some(tree.to_string())),
                note: note.cloned(),
                ..events::Acknowledged::default()
            }),
        )?;
    }
    let mode = crate::launch::history::run_mode(&log.events);
    let mut ending = None;
    if let Some(ended) = log.ended().cloned() {
        super::finish::wrap_up(&run)?;
        if ended.outcome.as_deref() != Some("blocked") {
            ending = Some(format!("the run had ended {}", label(&ended)));
        }
    }
    // A cancel the next step records (`leadhand cancel` writes its flag) or has recorded comes
    // before anything new, the commit included, and a relaunch never undoes it.
    if ending.is_none() && (log.cancelled() || run.paths.cancel_flag.exists()) {
        ending = Some("the run is cancelled".into());
    }
    // A pause the next step records ends the run first (`leadhand pause` writes its flag); a
    // relaunch ends the pause, and the commit comes then.
    let pause_first = ending.is_none() && run.paths.pause_flag.exists();
    drop(lock);
    Ok(TreeAcknowledgment {
        uncovered: described(&uncovered, mode),
        ending,
        pause_first,
    })
}

/// An outcome's words, with its qualifier when it has one: `failed`, `blocked (paused)`.
fn label(o: &Outcome) -> String {
    let outcome = o.outcome.as_deref().unwrap_or_default();
    match o.qualifier.as_deref().filter(|q| !q.is_empty()) {
        Some(q) => format!("{outcome} ({q})"),
        None => outcome.to_string(),
    }
}

/// Whether the wrap-up an acknowledgment recorded at `at` opened again on the run's ending
/// `ended` was cut short: no report was written after it.
fn cut_short(events: &[Event], ended: &Outcome, at: u64) -> bool {
    at > ended.seq
        && !events
            .iter()
            .any(|e| matches!(e, Event::ReportWritten(r) if r.seq > at))
}

/// How `blocked_reason` begins, for dispatch `id`.
fn blocked_prefix(id: &str) -> String {
    format!("dispatch {id} is blocked: ")
}

/// How `acknowledge_reason` begins, for dispatch `id`.
fn acknowledge_prefix(id: &str) -> String {
    format!("next, once nothing of dispatch {id}'s worker runs: ")
}

/// The reason naming dispatch `id` blocked, with what its result records was not accounted
/// for (its `commit_error`): the outcome's and `status`'s.
pub fn blocked_reason(id: &str, recorded: Option<&PyStr>) -> PyStr {
    let mut line = PyStr::from(blocked_prefix(id));
    line.push(&recorded.cloned().unwrap_or_default());
    line.push_str("; it stays blocked until the operator acknowledges it");
    line
}

/// The outcome's reason giving the command that acknowledges dispatch `id` of the run at
/// `root`.
pub fn acknowledge_reason(root: &Path, id: &str) -> PyStr {
    let mut line = PyStr::from(acknowledge_prefix(id));
    line.push(&PyStr::from_os(&command_line(root, id)));
    line
}

/// How every line of `integration_reasons` begins, for integration `id`: one of these.
fn integration_prefixes(id: &str) -> [String; 2] {
    [format!("integration {id} "), format!("integration {id}: ")]
}

/// Why integration `integ` waits on the operator (D23), for the outcome and `status`: its
/// card blocked (decision needed); each conflict Git reported that leadhand can't verify the
/// resolution of, as `open`, its last handback, recorded it, with Git's message, the paths
/// leadhand can't check and the worker's line for it; the tree leadhand would commit; and the
/// command, by `cli`, that acknowledges that tree for the run at `root`.
pub fn integration_reasons(
    root: &Path,
    cli: &Path,
    integ: &events::IntegrationRecorded,
    open: &events::IntegrationOpen,
) -> Vec<PyStr> {
    let id = integ.id.as_deref().unwrap_or_default();
    let card = integ
        .card
        .as_ref()
        .map_or_else(|| "None".into(), events::CardRef::text);
    let tree = open.tree.as_deref().unwrap_or_default();
    let mut first = PyStr::from(format!("integration {id} of card "));
    first.push(&card);
    first.push_str(
        " is blocked (decision needed): Git reported a conflict whose resolution leadhand \
         can't verify, so nothing is committed until the operator acknowledges the tree \
         leadhand would commit",
    );
    let mut out = vec![first];
    let records = open
        .unverifiable
        .iter()
        .flatten()
        .any(|u| u.record.is_some());
    for u in open.unverifiable.iter().flatten() {
        let mut line = PyStr::from(format!("integration {id}: "));
        let Some(n) = u.record else {
            // Git's exit status with no conflicted file, whatever records there are.
            line.push_str(if records {
                "Git's exit status reported a conflict, and it listed no conflicted file"
            } else {
                "Git reported a conflict it named no file or message for"
            });
            out.push(line);
            continue;
        };
        line.push_str(&format!("Git's record {n} ("));
        line.push(&u.kind.clone().unwrap_or_default());
        line.push_str("): ");
        line.push(&u.message.clone().unwrap_or_default());
        match u.unchecked.as_deref() {
            Some(paths) if !paths.is_empty() => {
                line.push_str("; leadhand can't check ");
                line.push(&PyStr::join(paths, ", "));
                line.push_str(", outside the conflicted files");
            }
            _ if u.paths.as_ref().is_none_or(|p| p.is_empty()) => {
                line.push_str("; it names no file");
            }
            _ => {}
        }
        match &u.line {
            Some(said) => {
                line.push_str("; the worker's line for it: ");
                line.push(said);
            }
            None => line.push_str("; the worker wrote no line for it"),
        }
        out.push(line);
    }
    out.push(format!("integration {id}: the tree leadhand would commit: {tree}").into());
    let mut next = PyStr::from(format!(
        "integration {id}: next, once you have checked that tree: "
    ));
    next.push(&PyStr::from_os(&integration_command_line(
        cli, root, id, tree,
    )));
    out.push(next);
    out
}

/// `<cli> acknowledge <run dir> --integration <id> --tree <tree>`, each word quoted: the
/// command that lets an integration left open with a conflict leadhand can't verify be
/// committed at exactly that tree.
pub fn integration_command_line(cli: &Path, root: &Path, id: &str, tree: &str) -> OsString {
    let mut out = shell_quote(cli.as_os_str());
    out.push(" acknowledge ");
    out.push(shell_quote(shown_absolute(root).as_os_str()));
    out.push(" --integration ");
    out.push(shell_quote(OsStr::new(id)));
    out.push(" --tree ");
    out.push(shell_quote(OsStr::new(tree)));
    out
}

/// The line `shown_reasons` gives integration `id`, whose tree the operator acknowledged after
/// the outcome `ended`, as `a` records it.
fn acknowledged_integration(
    events: &[Event],
    ended: &Outcome,
    root: &Path,
    id: &str,
    a: &events::Acknowledged,
) -> PyStr {
    let tree = given(&a.tree).map_or("None", String::as_str);
    let mut line = PyStr::from(format!(
        "integration {id} was acknowledged by the operator at the tree {tree}: "
    ));
    if let Some(done) = super::cards::integration_resolved(events, id) {
        line.push_str(&format!(
            "committed as {}",
            done.commit.as_deref().unwrap_or("None")
        ));
    } else if events.iter().any(|e| matches!(e, Event::Cancelled(_)))
        || crate::state::run_paths(root).cancel_flag.exists()
    {
        // A cancel the next step records, or has recorded, comes before anything new, the
        // commit included (N1).
        line.push_str("the run is cancelled, so nothing is committed");
    } else if ended.outcome.as_deref() == Some("blocked") {
        // A pause the next step records ends the run first, as the acknowledgment said (N2).
        if crate::state::run_paths(root).pause_flag.exists() {
            line.push_str(
                "a pause is requested, so the run's next step ends it paused; once it is \
                 launched again after that, its next step commits exactly that tree, or nothing \
                 if the checkout has changed",
            );
        } else {
            line.push_str(
                "the next step commits exactly that tree, or nothing if the checkout has changed",
            );
        }
        line.push(&PyStr::from_os_parts(&[
            OsStr::new(" — next: "),
            &shell_quote(crate::testing::self_path().as_os_str()),
            OsStr::new(" run "),
            &shell_quote(shown_absolute(root).as_os_str()),
        ]));
    } else {
        line.push_str(&format!(
            "the run had ended {}, so nothing is committed",
            label(ended)
        ));
    }
    line
}

/// The outcome `ended`'s reasons as they are shown (`status`, the report, the handoff, the
/// `done` action): for each dispatch the operator acknowledged, the reasons naming it blocked
/// (`blocked_reason`) and the command that acknowledges it (`acknowledge_reason`) give way to
/// one line, where the first of them was: that it was acknowledged, where its worker's edits
/// were saved, and what is next, for the run at `root`. So do the reasons of an integration
/// (`integration_reasons`) whose tree the operator acknowledged since the outcome.
pub fn shown_reasons(events: &[Event], ended: &Outcome, root: &Path) -> Vec<PyStr> {
    let acknowledged = super::cards::acknowledged_dispatches(events);
    // Each integration acknowledged since the outcome, with its last acknowledgment.
    let mut trees: Vec<(&str, &events::Acknowledged)> = Vec::new();
    for e in events {
        if let Event::Acknowledged(a) = e
            && a.seq > ended.seq
            && let Some(id) = given(&a.integration_id)
        {
            trees.retain(|(known, _)| known != id);
            trees.push((id, a));
        }
    }
    let mut out = Vec::new();
    for reason in ended.reasons.iter().flatten() {
        let text = reason.lossy();
        let tree = trees.iter().find(|(id, _)| {
            integration_prefixes(id)
                .iter()
                .any(|prefix| text.starts_with(prefix.as_str()))
        });
        if let Some((id, a)) = tree {
            let line = acknowledged_integration(events, ended, root, id, a);
            if !out.contains(&line) {
                out.push(line);
            }
            continue;
        }
        let names = acknowledged.iter().copied().find(|id| {
            text.starts_with(&blocked_prefix(id)) || text.starts_with(&acknowledge_prefix(id))
        });
        let Some(id) = names else {
            out.push(reason.clone());
            continue;
        };
        let line = acknowledged_reason(events, ended, root, id);
        if !out.contains(&line) {
            out.push(line);
        }
    }
    out
}

/// The line `shown_reasons` gives dispatch `id`, acknowledged after its block. After an ending
/// `run` won't resume, while the wrap-up its acknowledgment opened again is cut short
/// (`cut_short`), it names what is still owed and the command that makes it: the same
/// acknowledgment.
fn acknowledged_reason(events: &[Event], ended: &Outcome, root: &Path, id: &str) -> PyStr {
    let saved = events.iter().find_map(|e| match e {
        Event::Violation(v)
            if is_acknowledged_save(v) && given(&v.dispatch_id).map(String::as_str) == Some(id) =>
        {
            v.r#ref.clone()
        }
        _ => None,
    });
    let mut line = PyStr::from(format!("dispatch {id} was acknowledged by the operator: "));
    match &saved {
        Some(saved) => {
            line.push_str("its worker's edits are saved at ");
            line.push(saved);
            line.push_str(", never committed");
        }
        None => line.push_str("nothing of its worker's was committed"),
    }
    if ended.outcome.as_deref() == Some("blocked") {
        line.push(&PyStr::from_os_parts(&[
            OsStr::new(" — next: "),
            &shell_quote(crate::testing::self_path().as_os_str()),
            OsStr::new(" run "),
            &shell_quote(shown_absolute(root).as_os_str()),
        ]));
    } else {
        line.push_str(&format!(
            "; the run had ended {}, so nothing is issued again",
            label(ended)
        ));
        let at = events.iter().find_map(|e| match e {
            Event::Acknowledged(a) if given(&a.dispatch_id).map(String::as_str) == Some(id) => {
                Some(e.seq())
            }
            _ => None,
        });
        match at.filter(|at| cut_short(events, ended, *at)) {
            Some(at) => {
                let released = events
                    .iter()
                    .any(|e| matches!(e, Event::BranchReleased(_)) && e.seq() > at);
                line.push_str(if released {
                    "; the acknowledgment was cut short before the run's report was written again"
                } else {
                    "; the branch release its ending skipped is still owed, as the acknowledgment \
                     was cut short before it"
                });
                line.push_str(" — next: ");
                line.push(&PyStr::from_os(&command_line(root, id)));
            }
            None => {
                if let Some(saved) = &saved {
                    line.push_str(" — next: inspect ");
                    line.push(saved);
                }
            }
        }
    }
    line
}

/// `<cli> acknowledge <run dir> --dispatch <id>`, each word quoted: the command that lets a
/// blocked dispatch go on.
pub fn command_line(root: &Path, id: &str) -> OsString {
    let mut out = shell_quote(crate::testing::self_path().as_os_str());
    out.push(" acknowledge ");
    out.push(shell_quote(shown_absolute(root).as_os_str()));
    out.push(" --dispatch ");
    out.push(shell_quote(OsStr::new(id)));
    out
}

/// What an acknowledgment names: a blocked dispatch, or an open integration with the tree
/// leadhand would commit for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target<'a> {
    Dispatch(&'a str),
    Integration { id: &'a str, tree: &'a str },
}

impl Target<'_> {
    /// What follows the run in a candidate's command (`runsel::selection`): the target, and
    /// the note as it was typed, so it works as printed.
    pub fn after(&self, note_arg: Option<&OsStr>) -> Vec<OsString> {
        let mut after: Vec<OsString> = match *self {
            Target::Dispatch(id) => vec!["--dispatch".into(), id.into()],
            Target::Integration { id, tree } => {
                vec![
                    "--integration".into(),
                    id.into(),
                    "--tree".into(),
                    tree.into(),
                ]
            }
        };
        if let Some(n) = note_arg {
            after.extend([OsString::from("--note"), n.to_os_string()]);
        }
        after
    }
}

/// `leadhand acknowledge RUN --dispatch ID [--note TEXT]`, or
/// `leadhand acknowledge RUN --integration ID --tree TREE [--note TEXT]`, of the run
/// `runsel::selection` found (with `Target::after`): a note of `-` is read from stdin. Prints
/// what it did, and the command that goes on; the run's lock taken, the line naming its holder
/// alone, exit 3, as `run` prints it.
pub fn command(
    run: runsel::Selection,
    target: Target,
    note_arg: Option<&OsStr>,
) -> Result<ExitCode> {
    let note = match note_arg {
        Some(n) if n == "-" => Some(strip_pystr(&read_stdin()?)),
        Some(n) => Some(strip_pystr(&PyStr::from_os(n))),
        None => None,
    };
    let run_dir = run.take()?;
    // The run's lock taken: printed as `run` prints it, the line alone, exit 3.
    let refused = |e: &Error| -> Result<ExitCode> {
        let mut err = std::io::stderr().lock();
        writeln!(err, "{}", crate::display::shown(&e.message))?;
        err.flush()?;
        Ok(ExitCode::from(EXIT_REFUSED))
    };
    let id = match target {
        Target::Dispatch(id) => id,
        Target::Integration { id, tree } => {
            let done = match integration(&run_dir, id, tree, note.as_ref()) {
                Err(e) if e.exit == EXIT_REFUSED => return refused(&e),
                done => done?,
            };
            let root = py_absolute(&run_dir)?;
            let mut message = OsString::from(format!("integration {id} acknowledged: "));
            match &done.ending {
                Some(ending) => message.push(format!("{ending}, so nothing is committed.")),
                None => {
                    if done.pause_first {
                        message.push(
                            "a pause is requested, so the run's next step ends it paused; once \
                             it is launched again after that, its next step commits exactly ",
                        );
                    } else {
                        message.push("the next step commits exactly ");
                    }
                    message.push(format!(
                        "the tree {tree}, or nothing if the checkout has changed by then. Go on \
                         with: "
                    ));
                    message.push(shell_quote(crate::testing::self_path().as_os_str()));
                    message.push(" run ");
                    message.push(shell_quote(shown_absolute(&root).as_os_str()));
                }
            }
            return print_done(message, &done.uncovered);
        }
    };
    let done = match acknowledge(&run_dir, id, note.as_ref()) {
        Err(e) if e.exit == EXIT_REFUSED => return refused(&e),
        done => done?,
    };
    let root = py_absolute(&run_dir)?;
    let mut message = OsString::from(format!("dispatch {id} acknowledged: "));
    match &done.saved {
        Some(saved) => {
            message.push("its worker's edits are saved at ");
            message.push(saved.to_os()?);
            message.push(", never committed, and its checkout is back where it started; ");
        }
        None => message.push("nothing of its worker's is committed; "),
    }
    match &done.ending {
        // An ending `run` won't resume: nothing is issued again, and the release is told.
        Some(ending) => {
            message.push(format!(
                "the run had ended {}, so nothing is issued again. The branch release its \
                 ending skipped is made",
                ending.label
            ));
            let released = ending.released.as_ref();
            match released.and_then(|r| given(&r.reason)) {
                Some(why) => {
                    message.push(", detaching nothing: ");
                    message.push(why.to_os()?);
                    message.push(".");
                }
                None => {
                    message.push(": the run worktree is detached from ");
                    let branch = released.and_then(|r| r.branch.clone()).unwrap_or_default();
                    message.push(branch.to_os()?);
                    message.push(".");
                }
            }
        }
        None => {
            if let Some(integration) = &done.integration {
                message.push(format!(
                    "integration {integration} stays open, and its replay is written again \
                     from its record; "
                ));
            }
            message.push("the same step is issued again. Go on with: ");
            message.push(shell_quote(crate::testing::self_path().as_os_str()));
            message.push(" run ");
            message.push(shell_quote(shown_absolute(&root).as_os_str()));
        }
    }
    print_done(message, &done.uncovered)
}

/// Prints what an acknowledgment did, with what its second look could not cover.
fn print_done(mut message: OsString, uncovered: &[String]) -> Result<ExitCode> {
    if !uncovered.is_empty() {
        message.push(format!(
            " Its second look could not cover what follows, which the operator's word covers: \
             {}.",
            uncovered.join("; ")
        ));
    }
    let mut out = std::io::stdout().lock();
    out.write_all(&crate::display::shown_bytes(message.as_encoded_bytes()))?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}
