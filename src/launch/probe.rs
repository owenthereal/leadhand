//! The launcher's side of the launch probe (design C, G1; Task 19's rulings 1, 2, 4 and 6):
//! what a guarded launch records for its probe and its judge, before `claude` starts.
//!
//! - `<run>/probe/leadhand-probe`, a link to the CLI: started by that name, the binary only
//!   probes (`guard::probe`).
//! - `<run>/probe/targets.json`, the probe's targets file: every protected path of the launch
//!   (`Trusted::deny_write`) that is there, one target each, with its kind; each protected
//!   path not there yet inside a grant (`Trusted::absent_in_grant`), as an `absent` target; the
//!   main working tree's root and its `.worktrees/` (`ungranted`); the launch's sandbox-only
//!   control, `<root>/control`; and every write grant (`allowed`): the workspace, the evidence
//!   base worktree's folder and `<root>/granted`. A protected path that isn't there, outside
//!   every grant, is no target: its parent's refusal of a new entry covers it (the design's
//!   "Absent targets", S1-R6 kept), and the record names it with the target that shows it.
//!   With sandbox folders, the file's proof entry names `granted`.
//! - `<run>/guard/probe-basis.json`, what the judge reads (ruling 6): the launch's nonce, the
//!   probe's command, the folders' root and the targets, in the folder no worker can read or
//!   write.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::state::RunPaths;
use crate::state::events::ProbeTarget;
use crate::wire::PyStr;

/// A protected path that isn't there at launch and lies in no grant: no target of its own. Its
/// parent's refusal of a new entry covers it, and `by` is the target that tries that parent
/// (`None` when its nearest parent that is there is no target: the sandbox's default refuses
/// the new entry, which the sandbox-only control shows).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Covered {
    pub path: PyStr,
    pub by: Option<u64>,
}

/// What a guarded launch recorded for its probe's judge (`guard/probe-basis.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeBasis {
    /// The launch's nonce: also the probe's marker value.
    pub launch: String,
    /// The probe's command, as `next` issues it and the hook passes it, byte for byte.
    pub command: String,
    /// The launch's sandbox folders' root; `None` for a launch with none, which no verdict
    /// passes.
    pub root: Option<PyStr>,
    /// The targets, as the probe's targets file lists them.
    pub targets: Vec<ProbeTarget>,
    /// The protected paths that are no target (`Covered`).
    pub covered: Vec<Covered>,
}

impl ProbeBasis {
    /// The folders' root, as a path.
    pub fn root(&self) -> Result<Option<PathBuf>> {
        self.root
            .as_ref()
            .map(|r| r.to_os().map(PathBuf::from))
            .transpose()
    }
}

/// The launch's probe record, `None` when there is none. One that can't be read is an error,
/// never no record.
pub fn read_basis(paths: &RunPaths) -> Result<Option<ProbeBasis>> {
    let file = &paths.guard_probe_basis;
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io(file, e)),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| Error::msg(format!("{} can't be read: {e}", shown(file))))
}

fn shown(path: &Path) -> String {
    path.display().to_string()
}
