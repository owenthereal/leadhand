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
//! - a read-only kind's workspace is left to the next `next`, which compares and restores it as
//!   at any handback (H4); the evidence base worktree is reset before its next use, as always.
//!
//! Then `acknowledged` is appended, and the next `next` issues the same step again, for the same
//! card or the same run-level step, as for an interrupted one (`Log::interrupted`). So a crash
//! leadhand can't account for costs an attempt, never the work, and never a commit made beside a
//! live writer: the acknowledgment never commits the blocked work to the branch.
//!
//! Repeat-safe: after a crash part way the dispatch is still blocked, and the next
//! acknowledgment finishes the save the first one recorded instead of making another.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use super::cards::{Log, Run, by, py_absolute, work_branch};
use super::handback::UNACCOUNTED_SOURCE;
use super::record::read_stdin;
use super::violations::{keep_acknowledged, run_id};
use crate::briefs_write::strip_pystr;
use crate::cli::human::shell_quote;
use crate::dispatch::COMMIT_KINDS;
use crate::error::{EXIT_REFUSED, Error, Result};
use crate::launch::lock::RunLock;
use crate::quiesce::look_again;
use crate::runsel;
use crate::state::events::{self, given};
use crate::state::{Event, append_event};
use crate::wire::PyStr;

/// The `why` of the leftovers record an acknowledgment keeps.
pub const WHY: &str = "the operator acknowledged the dispatch after its block: leadhand could \
                       not account for every process its worker could have left writing";

/// Acknowledges dispatch `id` of the run at `run_dir`, with the operator's `note` (see the
/// module's doc). An error changes nothing it hasn't recorded: a refusal (the run's lock taken,
/// exit 3; a dispatch that isn't blocked this way, or a writer still alive, exit 1) changes
/// nothing at all.
pub fn dispatch(run_dir: &Path, id: &str, note: Option<&PyStr>) -> Result<()> {
    let run = Run::load(run_dir)?;
    let mut lock = RunLock::acquire(&run.paths, &PyStr::from(run_id(&run)?))?;
    lock.mark_acknowledging()?;
    crate::testing::run_point("acknowledge_holds_the_run");
    let log = Log::read(&run.paths)?;
    let Some(d) = log.dispatch(Some(id)) else {
        return Err(Error::msg(format!("this run has no dispatch {id}")));
    };
    if log.acknowledged(id) {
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
    let alive = look_again(&run, &d)?;
    if !alive.is_empty() {
        let names: Vec<String> = alive
            .iter()
            .map(|p| format!("pid {} (started {})", p.pid, p.start))
            .collect();
        return Err(Error::msg(format!(
            "dispatch {id} may still have a writer: {} still alive; nothing was changed. Stop \
             it, then acknowledge the dispatch again",
            names.join(", ")
        )));
    }
    if COMMIT_KINDS.contains(&d.kind()) {
        let branch = work_branch(&run, &log.cards(&run.numbers()), &d)?;
        let Some(tip) = given(&d.req.start_tip).filter(|t| !t.is_empty()) else {
            return Err(Error::msg(format!(
                "dispatch {id} recorded no tip it started from, so there is none to put its \
                 checkout back on"
            )));
        };
        keep_acknowledged(&run, &d, &branch, tip, &PyStr::from(WHY))?;
    }
    append_event(
        &run.paths,
        Event::Acknowledged(events::Acknowledged {
            dispatch_id: Some(Some(id.to_string())),
            note: note.cloned(),
            ..events::Acknowledged::default()
        }),
    )?;
    drop(lock);
    Ok(())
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
    match dispatch(&run_dir, id, note.as_ref()) {
        // The run's lock taken: printed as `run` prints it, the line alone, exit 3.
        Err(e) if e.exit == EXIT_REFUSED => {
            let mut err = std::io::stderr().lock();
            writeln!(err, "{}", crate::display::shown(&e.message))?;
            err.flush()?;
            return Ok(ExitCode::from(EXIT_REFUSED));
        }
        done => done?,
    }
    let root = py_absolute(&run_dir)?;
    // The save this acknowledgment made, as `keep_acknowledged` recorded it.
    let log = Log::read(&crate::state::run_paths(&root))?;
    let saved = log.violations().find_map(|v| {
        (by(v) == "implementer"
            && v.stage.as_deref() == Some("found")
            && given(&v.dispatch_id).map(String::as_str) == Some(id)
            && v.why.as_ref().and_then(Option::as_ref).map(PyStr::lossy) == Some(WHY.into()))
        .then(|| v.r#ref.clone())
        .flatten()
    });
    let mut message = OsString::from(format!("dispatch {id} acknowledged: "));
    match saved {
        Some(saved) => {
            message.push("its worker's edits are saved at ");
            message.push(saved.to_os()?);
            message.push(", never committed, and its checkout is back where it started; ");
        }
        None => message.push("nothing of its worker's is committed; "),
    }
    message.push("the same step is issued again. Go on with: ");
    message.push(shell_quote(crate::testing::self_path().as_os_str()));
    message.push(" run ");
    message.push(shell_quote(root.as_os_str()));
    let mut out = std::io::stdout().lock();
    out.write_all(&crate::display::shown_bytes(message.as_encoded_bytes()))?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}
