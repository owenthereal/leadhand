//! The operator's acknowledgment (D27): `leadhand acknowledge RUN --dispatch ID [--note TEXT]`,
//! the one way past a dispatch blocked because leadhand could not account for every process its
//! worker could have left writing, at its handback or in recovery (D19). The operator runs it
//! after checking that nothing of the worker's still runs.
//!
//! It is the operator's alone: it takes the run's lock as `run` does, so it is refused while any
//! launch holds the run (which is whenever a supervisor or a worker can exist), and while it acts
//! the lock names it to a launch or another acknowledgment that comes (`RunLock`). It is refused
//! for any dispatch but one blocked this way, and for one acknowledged already.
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

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use super::cards::{Log, Run, py_absolute, work_branch};
use super::handback::{UNACCOUNTED_SOURCE, described};
use super::record::read_stdin;
use super::violations::{is_acknowledged_save, keep_acknowledged, restore_check, run_id};
use crate::briefs_write::strip_pystr;
use crate::cli::human::shell_quote;
use crate::dispatch::COMMIT_KINDS;
use crate::error::{EXIT_REFUSED, Error, Result};
use crate::launch::lock::RunLock;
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
    let integration = log.integrate_origin(Some(d)).is_some();
    if integration {
        return Err(Error::msg(format!(
            "dispatch {id} is an integration's, which this acknowledgment does not cover"
        )));
    }
    let look = look_again(&run, &d)
        .map_err(|e| Error::msg(format!("{}; nothing was changed", e.message)))?;
    if !look.alive.is_empty() {
        let names: Vec<String> = look
            .alive
            .iter()
            .map(|p| format!("pid {} (started {})", p.pid, p.start))
            .collect();
        return Err(Error::msg(format!(
            "dispatch {id} may still have a writer: {} still alive; nothing was changed. Stop \
             it, then acknowledge the dispatch again",
            names.join(", ")
        )));
    }
    let mut saved = None;
    if COMMIT_KINDS.contains(&d.kind()) {
        let branch = work_branch(&run, &log.cards(&run.numbers()), &d)?;
        let Some(tip) = given(&d.req.start_tip).filter(|t| !t.is_empty()) else {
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

/// The outcome `ended`'s reasons as they are shown (`status`, the report, the handoff, the
/// `done` action): for each dispatch the operator acknowledged, the reasons naming it blocked
/// (`blocked_reason`) and the command that acknowledges it (`acknowledge_reason`) give way to
/// one line, where the first of them was: that it was acknowledged, where its worker's edits
/// were saved, and what is next, for the run at `root`.
pub fn shown_reasons(events: &[Event], ended: &Outcome, root: &Path) -> Vec<PyStr> {
    let acknowledged = super::cards::acknowledged_dispatches(events);
    let mut out = Vec::new();
    for reason in ended.reasons.iter().flatten() {
        let text = reason.lossy();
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
            &shell_quote(root.as_os_str()),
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
    out.push(shell_quote(root.as_os_str()));
    out.push(" --dispatch ");
    out.push(shell_quote(OsStr::new(id)));
    out
}

/// `leadhand acknowledge RUN --dispatch ID [--note TEXT]`: a note of `-` is read from stdin.
/// Prints what it did, and the command that goes on; the run's lock taken, the line naming its
/// holder alone, exit 3, as `run` prints it.
pub fn command(arg: &OsStr, id: &str, note_arg: Option<&OsStr>) -> Result<ExitCode> {
    let note = match note_arg {
        Some(n) if n == "-" => Some(strip_pystr(&read_stdin()?)),
        Some(n) => Some(strip_pystr(&PyStr::from_os(n))),
        None => None,
    };
    let cwd = std::env::current_dir().map_err(|e| Error::io(Path::new("."), e))?;
    let mut after = vec![OsString::from("--dispatch"), OsString::from(id)];
    if let Some(n) = note_arg {
        after.extend([OsString::from("--note"), n.to_os_string()]);
    }
    let run_dir = runsel::select_run_with("acknowledge", &after, Some(arg), &cwd)?;
    let done = match acknowledge(&run_dir, id, note.as_ref()) {
        // The run's lock taken: printed as `run` prints it, the line alone, exit 3.
        Err(e) if e.exit == EXIT_REFUSED => {
            let mut err = std::io::stderr().lock();
            writeln!(err, "{}", crate::display::shown(&e.message))?;
            err.flush()?;
            return Ok(ExitCode::from(EXIT_REFUSED));
        }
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
            message.push("the same step is issued again. Go on with: ");
            message.push(shell_quote(crate::testing::self_path().as_os_str()));
            message.push(" run ");
            message.push(shell_quote(root.as_os_str()));
        }
    }
    if !done.uncovered.is_empty() {
        message.push(format!(
            " Its second look could not cover what follows, which the operator's word covers: \
             {}.",
            done.uncovered.join("; ")
        ));
    }
    let mut out = std::io::stdout().lock();
    out.write_all(&crate::display::shown_bytes(message.as_encoded_bytes()))?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}
