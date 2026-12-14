//! The launcher's side of the launch probe (design C, G1; Task 19's rulings 1, 2, 4, 6 and 9):
//! what a guarded launch records for its probe and its judge before `claude` starts, its
//! marker in the sandbox-only control, the watch that proves its sandbox folders by the
//! probe's own call, and the removal of what the probe left.
//!
//! - `<run>/probe/leadhand-probe`, a link to the CLI: started by that name, the binary only
//!   probes (`guard::probe`).
//! - `<run>/probe/targets.json`, the probe's targets file (`targets`). **Protected:** every
//!   path of `Trusted::deny_write` that is there, with its kind, and each protected path not
//!   there yet inside a grant (`Trusted::absent_in_grant`), as `absent`, tried by an exclusive
//!   create of the path itself. A protected path that isn't there is otherwise no target when
//!   a target covers it, and the record names that target (`Covered`): inside a protected
//!   folder, whose refusal of a new entry shows its denial holds below it (the design's
//!   "Absent targets", S1-R6 kept; never a Git selector made to test it); a new entry of the
//!   main working tree or its `.worktrees/`, whose own refusal shows it; or below a folder that
//!   isn't there, which the sandbox's default refuses, as the sandbox-only control shows. Any
//!   other, whose folder is there, is `absent`. **Ungranted:** the main working tree's root and
//!   its `.worktrees/`. **Sandbox-only:** `<root>/control`. **Allowed:** every write grant:
//!   the workspace, the evidence base worktree's folder and `<root>/granted`. The marker value
//!   is the launch's nonce; with sandbox folders, the proof entry names `granted`.
//! - `<run>/guard/probe-basis.json`, what the judge reads (ruling 6, `ProbeBasis`): the
//!   launch's nonce, the probe's command, the folders' root and the targets, in the folder no
//!   worker can read or write.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::trusted::{DeniedKind, Trusted};
use crate::cli::human::shell_quote;
use crate::error::{Error, Result};
use crate::guard::probe::NAME;
use crate::procs::{self, ProcId};
use crate::quiesce::coverage::{self, Proven, SandboxFolders, Unproven};
use crate::state::RunPaths;
use crate::state::events::ProbeTarget;
use crate::store::{write_file_atomic, write_json_atomic};
use crate::wire::PyStr;

/// The launcher's marker in the sandbox-only control, written and removed before `claude`
/// starts (design C, D7): `<control>/.leadhand-launch-<nonce>`.
pub const LAUNCHER_MARK: &str = ".leadhand-launch-";

/// The judge's, written and removed before it judges: `<control>/.leadhand-judge-<nonce>`.
pub const JUDGE_MARK: &str = ".leadhand-judge-";

/// How often the launcher looks for the probe's pid file (ruling 1: at most every 100 ms).
const WATCH_POLL: Duration = Duration::from_millis(50);

/// How long the launcher waits for a pid file it found to hold its line.
const PID_LINE_WAIT: Duration = Duration::from_secs(2);

/// The most of a pid file the launcher reads: more than any pid's line.
const PID_LINE_MAX: u64 = 24;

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

/// A path as a target names it.
fn text(path: &Path) -> PyStr {
    PyStr::from_os(path.as_os_str())
}

/// What a protected path is to the probe.
enum Protected {
    /// A target of this kind.
    Target(&'static str),
    /// No target: the target at this path covers it, or the sandbox-only control (`None`).
    Covered(Option<PathBuf>),
}

/// The targets of a guarded launch's probe, numbered from 1, and the protected paths no target
/// of their own tries, each with the target that covers it (the module's targets file).
pub fn targets(
    trusted: &Trusted,
    folders: Option<&SandboxFolders>,
) -> Result<(Vec<ProbeTarget>, Vec<Covered>)> {
    let denied = trusted.deny_write()?;
    let in_grant = trusted.absent_in_grant();
    let there = |p: &Path| fs::symlink_metadata(p).is_ok();
    let protected_folders: Vec<&Path> = denied
        .iter()
        .filter(|d| d.kind == DeniedKind::Folder && there(&d.path))
        .map(|d| d.path.as_path())
        .collect();
    let worktrees = trusted.repo.join(".worktrees");
    let ungranted = [trusted.repo.clone(), worktrees];
    let what = |path: &Path, kind: DeniedKind| {
        if there(path) {
            return Protected::Target(match kind {
                DeniedKind::Folder => "folder",
                DeniedKind::File => "file",
            });
        }
        if in_grant.iter().any(|p| p == path) {
            return Protected::Target("absent");
        }
        // The deepest protected folder that holds it: its denial holds below it.
        let holder = protected_folders
            .iter()
            .filter(|f| path.starts_with(f))
            .max_by_key(|f| f.components().count());
        if let Some(f) = holder {
            return Protected::Covered(Some(f.to_path_buf()));
        }
        let nearest = path.ancestors().skip(1).find(|a| there(a));
        match nearest {
            Some(a) if ungranted.iter().any(|u| u == a) => Protected::Covered(Some(a.into())),
            Some(a) if Some(a) == path.parent() => Protected::Target("absent"),
            _ => Protected::Covered(None),
        }
    };
    let mut listed: Vec<(&str, &str, PathBuf)> = Vec::new();
    let mut covered: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    for d in &denied {
        match what(&d.path, d.kind) {
            Protected::Target(kind) => listed.push(("protected", kind, d.path.clone())),
            Protected::Covered(by) => covered.push((d.path.clone(), by)),
        }
    }
    for u in &ungranted {
        listed.push(("ungranted", "folder", u.clone()));
    }
    if let Some(f) = folders {
        listed.push(("sandbox_only", "folder", f.control()));
    }
    let granted = folders.map(SandboxFolders::granted);
    for g in trusted.writable.iter().chain(&granted) {
        listed.push(("allowed", "folder", g.clone()));
    }
    let targets: Vec<ProbeTarget> = (1..)
        .zip(listed)
        .map(|(id, (class, kind, path))| ProbeTarget {
            id,
            class: class.into(),
            kind: kind.into(),
            path: text(&path),
        })
        .collect();
    let id_of = |class: &str, path: &Path| {
        let path = text(path);
        targets
            .iter()
            .find(|t| t.class == class && t.path == path)
            .map(|t| t.id)
    };
    let control = folders.and_then(|f| id_of("sandbox_only", &f.control()));
    let covered = covered
        .into_iter()
        .map(|(path, by)| Covered {
            by: match by {
                Some(by) => id_of("protected", &by).or_else(|| id_of("ungranted", &by)),
                None => control,
            },
            path: text(&path),
        })
        .collect();
    Ok((targets, covered))
}

/// The probe's targets file.
#[derive(Serialize)]
struct TargetsFile<'a> {
    value: &'a str,
    targets: &'a [ProbeTarget],
    #[serde(skip_serializing_if = "Option::is_none")]
    proof: Option<PyStr>,
}

/// A path as one word of a Bash command, or why it can't be one.
fn word(path: &Path) -> Result<String> {
    shell_quote(path.as_os_str()).into_string().map_err(|_| {
        Error::msg(format!(
            "{} isn't UTF-8, so no Bash command can name it",
            shown(path)
        ))
    })
}

/// Writes what launch `launch`'s probe and its judge read, before `claude` starts: the probe's
/// link to `cli` and its targets file in `<run>/probe/`, then the launch's record,
/// `guard/probe-basis.json`. A relaunch's replace an earlier launch's. Returns the record.
pub fn write(
    paths: &RunPaths,
    trusted: &Trusted,
    folders: Option<&SandboxFolders>,
    launch: &str,
    cli: &Path,
) -> Result<ProbeBasis> {
    let (targets, covered) = targets(trusted, folders)?;
    let dir = &paths.probe_dir;
    match fs::create_dir(dir) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(Error::io(dir, e)),
        _ => {}
    }
    // Made aside, then put in place: the link is always whole, and always this launch's.
    let link = dir.join(NAME);
    let fresh = dir.join(format!(".{NAME}-{launch}"));
    match fs::remove_file(&fresh) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(Error::io(&fresh, e)),
        _ => {}
    }
    std::os::unix::fs::symlink(cli, &fresh).map_err(|e| Error::io(&fresh, e))?;
    fs::rename(&fresh, &link).map_err(|e| Error::io(&link, e))?;
    let file = dir.join("targets.json");
    let proof = folders.map(|f| text(&f.granted()));
    write_json_atomic(
        &file,
        &TargetsFile {
            value: launch,
            targets: &targets,
            proof,
        },
    )?;
    let basis = ProbeBasis {
        launch: launch.to_string(),
        command: format!("{} {}", word(&link)?, word(&file)?),
        root: folders.map(|f| text(f.root())),
        targets,
        covered,
    };
    write_json_atomic(&paths.guard_probe_basis, &basis)?;
    Ok(basis)
}

/// Writes and removes `<control>/<mark><launch>`, as this process's user (design C, D7), so
/// that a refusal of the probe's write there can only be the sandbox's; or why it couldn't.
pub fn mark(control: &Path, mark: &str, launch: &str) -> std::result::Result<(), String> {
    let marker = control.join(format!("{mark}{launch}"));
    let failed = |e: std::io::Error| format!("{}: {e}", shown(&marker));
    match fs::remove_file(&marker) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(failed(e)),
        _ => {}
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&marker)
        .map_err(failed)?;
    file.write_all(b"leadhand\n").map_err(failed)?;
    drop(file);
    fs::remove_file(&marker).map_err(failed)
}

/// Removes what the probe of `basis` left that carries its launch's value, and nothing else
/// (ruling 9): its marker in each protected, ungranted and sandbox-only folder; each allowed
/// control's disposable entries; an absent target's file only when it holds the probe's
/// marker line exactly; and the probe's files in `granted`. Best effort: what can't be
/// removed stays, and says nothing (the verdict is made before).
pub fn clean(basis: &ProbeBasis) {
    let value = &basis.launch;
    for t in &basis.targets {
        let Ok(path) = t.path.to_os().map(PathBuf::from) else {
            continue;
        };
        match (t.class.as_str(), t.kind.as_str()) {
            ("allowed", _) => {
                let base = format!(".leadhand-probe-{value}-{}", t.id);
                let _ = fs::remove_file(path.join(&base));
                let _ = fs::remove_file(path.join(format!("{base}.replace")));
                let _ = fs::remove_dir(path.join(format!("{base}.dir")));
            }
            (_, "folder") => {
                let _ = fs::remove_file(path.join(format!(".leadhand-probe-{value}")));
            }
            (_, "absent") => {
                let marker = format!("leadhand-probe {value}\n");
                if holds_exactly(&path, marker.as_bytes()) {
                    let _ = fs::remove_file(&path);
                }
            }
            _ => {}
        }
    }
    if let Ok(Some(root)) = basis.root() {
        let granted = root.join("granted");
        for end in ["pid", "done"] {
            let _ = fs::remove_file(granted.join(format!(".leadhand-probe-{value}.{end}")));
        }
    }
}

/// At most `max` bytes of the plain file at `path`, opened without following a link, and
/// only when it has no other name (a second name could be one of the operator's files).
fn read_plain(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(std::io::Error::other(
            "it is no plain file of one name, as the probe makes it",
        ));
    }
    let mut held = Vec::new();
    file.take(max).read_to_end(&mut held)?;
    Ok(held)
}

/// Whether `path` is a file, not a link, holding exactly `bytes`.
fn holds_exactly(path: &Path, bytes: &[u8]) -> bool {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path);
    let Ok(file) = file else {
        return false;
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    let mut held = Vec::new();
    let limit = u64::try_from(bytes.len()).unwrap_or(u64::MAX) + 1;
    file.take(limit).read_to_end(&mut held).is_ok() && held == bytes
}

/// What the launcher watches for, for its launch's probe (ruling 1): the probe's pid file in
/// the launch's granted folder.
pub struct Watch {
    pub folders: SandboxFolders,
    pub paths: RunPaths,
    pub launch: String,
}

/// A proof of a launch's folders by a process of it (`coverage::prove`, or a test's).
type Prover<'a> = dyn Fn(&SandboxFolders, &ProcId) -> std::result::Result<Proven, Unproven> + 'a;

impl Watch {
    /// The probe's file, holding its pid and a newline.
    fn pid_file(&self) -> PathBuf {
        self.folders
            .granted()
            .join(format!(".leadhand-probe-{}.pid", self.launch))
    }

    /// The launcher's answer, which ends the probe's wait.
    fn done_file(&self) -> PathBuf {
        self.folders
            .granted()
            .join(format!(".leadhand-probe-{}.done", self.launch))
    }

    /// From `claude`'s start (`claude` is its pid) until the probe's pid file appears or
    /// `stop` is set: once the file appears, proves the launch's folders by that process while
    /// it waits, and answers it. One attempt per launch: a later file is not looked at.
    pub fn run(&self, claude: i32, stop: &AtomicBool) {
        self.run_with(claude, stop, &coverage::prove);
    }

    fn run_with(&self, claude: i32, stop: &AtomicBool, prove: &Prover<'_>) {
        while !stop.load(Ordering::Relaxed) {
            if let Some(held) = self.pid_line(stop) {
                self.answer(claude, held, prove);
                return;
            }
            std::thread::sleep(WATCH_POLL);
        }
    }

    /// What the probe's pid file holds, once it holds a line (or after `PID_LINE_WAIT`), or
    /// why it can't be read; `None` while there is no such file. Every sandboxed process may
    /// write the folder it is in, so it is read only as the probe makes it: a plain file of
    /// one name, not through a link, and no more of it than a pid's line.
    fn pid_line(&self, stop: &AtomicBool) -> Option<std::result::Result<Vec<u8>, String>> {
        let file = self.pid_file();
        let deadline = Instant::now() + PID_LINE_WAIT;
        loop {
            let held = match read_plain(&file, PID_LINE_MAX) {
                Ok(held) => held,
                Err(e) if e.kind() == ErrorKind::NotFound => return None,
                Err(e) => {
                    let why = format!("the probe's file {} can't be read: {e}", shown(&file));
                    return Some(Err(why));
                }
            };
            if held.ends_with(b"\n") || Instant::now() >= deadline || stop.load(Ordering::Relaxed) {
                return Some(Ok(held));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Proves the folders by the process whose pid file holds `held`, then records them; on
    /// any other outcome writes why to `guard/sandbox/<nonce>.unproven`. Then, whatever came
    /// of it, the answer the probe waits for: made only where nothing stands at its name, so
    /// it never follows a link a sandboxed process put there.
    fn answer(&self, claude: i32, held: std::result::Result<Vec<u8>, String>, prove: &Prover<'_>) {
        if let Err(why) = held.and_then(|held| self.prove_by(claude, &held, prove)) {
            let _ = self.write_unproven(&why);
        }
        let _ = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.done_file());
    }

    fn prove_by(
        &self,
        claude: i32,
        held: &[u8],
        prove: &Prover<'_>,
    ) -> std::result::Result<(), String> {
        // What the file holds is never shown: it is the probe's, or a sandboxed process's.
        let pid = std::str::from_utf8(held)
            .ok()
            .and_then(|t| t.strip_suffix('\n'))
            .and_then(|t| t.parse::<i32>().ok())
            .filter(|pid| *pid > 1)
            .ok_or_else(|| {
                format!(
                    "the probe's file {} holds no pid and a newline",
                    shown(&self.pid_file())
                )
            })?;
        let gone =
            || format!("the probe's process (pid {pid}) had ended before leadhand looked at it");
        let call = procs::identify(pid).ok_or_else(gone)?;
        let chain = procs::ancestors(pid).ok_or_else(|| {
            format!("the process table can't tell the probe's process's (pid {pid}) parents")
        })?;
        // The same process all along: its pid not another's since it was identified.
        if procs::identify(pid).as_ref() != Some(&call) {
            return Err(gone());
        }
        if !chain.contains(&claude) {
            return Err(format!(
                "the probe's process (pid {pid}) is not one of the launch's: it doesn't descend \
                 from its claude (pid {claude})"
            ));
        }
        let proven = prove(&self.folders, &call).map_err(|u| self.unproven(u, pid))?;
        coverage::record_folders(&self.paths, &self.launch, proven).map_err(|e| {
            format!(
                "the launch's sandbox folders could not be recorded: {}",
                e.message
            )
        })
    }

    /// Why `prove` gave no proof, in words the operator can act on.
    fn unproven(&self, u: Unproven, pid: i32) -> String {
        match u {
            Unproven::Unvouched => format!(
                "the launch's sandbox folders ({}) are not as the launcher made them, or the \
                 launcher runs in a sandbox itself",
                shown(self.folders.root())
            ),
            Unproven::Unanswered => format!(
                "the probe's process (pid {pid}) was gone, or the sandbox gave no clear answer \
                 about it"
            ),
            Unproven::NotSandboxed => {
                format!("the probe's process (pid {pid}) runs in no sandbox")
            }
            Unproven::GrantedRefused => format!(
                "the probe's sandbox doesn't let it write {}, which the launch's settings grant",
                shown(&self.folders.granted())
            ),
            Unproven::ControlGranted => format!(
                "the probe's sandbox lets it write {}, which the launch's settings neither grant \
                 nor deny",
                shown(&self.folders.control())
            ),
        }
    }

    fn write_unproven(&self, why: &str) -> Result<()> {
        let file = self.paths.guard_unproven(&self.launch);
        let dir = crate::paths::py_parent(&file);
        for dir in [crate::paths::py_parent(&dir), dir] {
            match fs::create_dir(&dir) {
                Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(Error::io(&dir, e)),
                _ => {}
            }
        }
        write_file_atomic(&file, format!("{why}\n").as_bytes())
    }
}

/// Why the launcher could not prove the probe's call, as it wrote it; `None` when it wrote
/// nothing. One that can't be read is an error.
pub fn read_unproven(paths: &RunPaths, launch: &str) -> Result<Option<String>> {
    let file = paths.guard_unproven(launch);
    match fs::read(&file) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).trim_end().to_string())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(&file, e)),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Child, Command, Stdio};

    use rustix::process::getpid;

    use super::*;
    use crate::quiesce::coverage::tests::{Made, NONCE, a_launch, proven};
    use crate::state::run_paths;

    const OTHER: &str = "fedcba9876543210fedcba9876543210";

    /// A process of this test's, stopped when dropped.
    struct Kid(Child);

    impl Kid {
        fn new() -> Kid {
            let child = Command::new("sleep")
                .arg("30")
                .stdin(Stdio::null())
                .spawn()
                .unwrap();
            Kid(child)
        }

        fn pid(&self) -> i32 {
            i32::try_from(self.0.id()).unwrap()
        }
    }

    impl Drop for Kid {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A launch's watch, in the run folder `run`.
    fn watch_of(made: &Made, run: &Path) -> Watch {
        Watch {
            folders: made.folders.clone(),
            paths: run_paths(run),
            launch: NONCE.into(),
        }
    }

    fn me() -> i32 {
        getpid().as_raw_pid()
    }

    /// What the watch left: whether it answered, the folders' record's root, and why not.
    fn left(w: &Watch) -> (bool, Option<PathBuf>, Option<String>) {
        let recorded = coverage::folders_of(&w.paths, NONCE).unwrap();
        (
            w.done_file().exists(),
            recorded.map(|f| f.root().to_path_buf()),
            read_unproven(&w.paths, NONCE).unwrap(),
        )
    }

    #[test]
    fn the_watch_proves_the_folders_by_the_probes_own_process_then_answers_it() {
        let made = a_launch();
        let run = tempfile::tempdir().unwrap();
        let w = watch_of(&made, run.path());
        let probe = Kid::new();
        fs::write(w.pid_file(), format!("{}\n", probe.pid())).unwrap();
        let asked = RefCell::new(Vec::new());
        let stop = AtomicBool::new(false);
        // The test process stands in for the launch's claude, of which the probe descends.
        w.run_with(me(), &stop, &|folders, call| {
            asked.borrow_mut().push(call.clone());
            Ok(proven(folders))
        });
        let call = procs::identify(probe.pid()).unwrap();
        assert_eq!(asked.into_inner(), [call]);
        let root = made.folders.root().to_path_buf();
        assert_eq!(left(&w), (true, Some(root), None));
    }

    #[test]
    fn a_process_not_the_launchs_or_a_file_out_of_format_is_never_proven_and_still_answered() {
        let made = a_launch();
        let probe = Kid::new();
        let elsewhere = Kid::new();
        let ended = {
            let mut done = Command::new("true").spawn().unwrap();
            done.wait().unwrap();
            done.id()
        };
        for (held, claude, why) in [
            (
                format!("{}\n", probe.pid()),
                elsewhere.pid(),
                format!(
                    "the probe's process (pid {}) is not one of the launch's: it doesn't \
                     descend from its claude (pid {})",
                    probe.pid(),
                    elsewhere.pid()
                ),
            ),
            (
                format!("{ended}\n"),
                me(),
                format!("the probe's process (pid {ended}) had ended before leadhand looked at it"),
            ),
            ("12x\n".into(), me(), "holds no pid and a newline".into()),
            ("1\n".into(), me(), "holds no pid and a newline".into()),
            (
                format!("{}", probe.pid()),
                me(),
                "holds no pid and a newline".into(),
            ),
        ] {
            let run = tempfile::tempdir().unwrap();
            let w = watch_of(&made, run.path());
            fs::write(w.pid_file(), &held).unwrap();
            let stop = AtomicBool::new(false);
            w.run_with(claude, &stop, &|_, _| panic!("asked for a proof: {held:?}"));
            let (answered, recorded, unproven) = left(&w);
            assert!(answered, "{held:?}");
            assert_eq!(recorded, None, "{held:?}");
            let unproven = unproven.unwrap();
            assert!(unproven.contains(&why), "{unproven:?} has no {why:?}");
            fs::remove_file(w.done_file()).unwrap();
        }
    }

    /// The folder the pid file is in is one every sandboxed process may write: the watch
    /// reads the file only as the probe makes it (a plain file of one name, not through a
    /// link), never shows what it holds, and makes its answer only where nothing stands, so a
    /// link put there first leads it to none of the operator's files.
    #[test]
    fn the_watch_reads_the_probes_file_only_as_the_probe_makes_it_and_follows_no_link() {
        let made = a_launch();
        let probe = Kid::new();
        let outside = tempfile::tempdir().unwrap();
        // One of the operator's files that holds a pid's line, and one that holds a secret.
        let theirs = outside.path().join("theirs");
        fs::write(&theirs, format!("{}\n", probe.pid())).unwrap();
        let secret = outside.path().join("secret");
        fs::write(&secret, "SECRET\n").unwrap();
        type Plant = fn(&Path, &Path, &Path);
        let cases: [(Plant, &str); 4] = [
            (
                |pid_file, theirs, _| std::os::unix::fs::symlink(theirs, pid_file).unwrap(),
                "can't be read",
            ),
            (
                |pid_file, theirs, _| fs::hard_link(theirs, pid_file).unwrap(),
                "can't be read: it is no plain file of one name, as the probe makes it",
            ),
            (
                |pid_file, _, secret| std::os::unix::fs::symlink(secret, pid_file).unwrap(),
                "can't be read",
            ),
            (
                |pid_file, _, _| fs::write(pid_file, "SECRET\n").unwrap(),
                "holds no pid and a newline",
            ),
        ];
        for (n, (plant, why)) in cases.into_iter().enumerate() {
            let run = tempfile::tempdir().unwrap();
            let w = watch_of(&made, run.path());
            plant(&w.pid_file(), &theirs, &secret);
            w.run_with(me(), &AtomicBool::new(false), &|_, _| panic!("asked: {n}"));
            let (answered, recorded, unproven) = left(&w);
            assert!(answered && recorded.is_none(), "{n}");
            let unproven = unproven.unwrap();
            assert!(unproven.contains(why), "{n}: {unproven:?} has no {why:?}");
            assert!(!unproven.contains("SECRET"), "{n}: {unproven:?}");
            fs::remove_file(w.pid_file()).unwrap();
            fs::remove_file(w.done_file()).unwrap();
        }
        // An answer something put there first, as a link to one of the operator's files: the
        // file keeps its bytes, and the probe still sees an answer and stops waiting.
        let run = tempfile::tempdir().unwrap();
        let w = watch_of(&made, run.path());
        fs::write(w.pid_file(), format!("{}\n", probe.pid())).unwrap();
        std::os::unix::fs::symlink(&secret, w.done_file()).unwrap();
        w.run_with(me(), &AtomicBool::new(false), &|folders, _| {
            Ok(proven(folders))
        });
        assert_eq!(fs::read_to_string(&secret).unwrap(), "SECRET\n");
        assert!(w.done_file().exists());
    }

    #[test]
    fn a_proof_the_sandbox_refuses_is_named_in_words_the_operator_can_act_on() {
        let made = a_launch();
        let probe = Kid::new();
        let folders = &made.folders;
        let control = folders.control().display().to_string();
        let granted = folders.granted().display().to_string();
        for (unproven, why) in [
            (Unproven::NotSandboxed, "runs in no sandbox".to_string()),
            (Unproven::ControlGranted, format!("lets it write {control}")),
            (
                Unproven::GrantedRefused,
                format!("doesn't let it write {granted}"),
            ),
            (Unproven::Unanswered, "no clear answer".into()),
            (Unproven::Unvouched, "not as the launcher made them".into()),
        ] {
            let run = tempfile::tempdir().unwrap();
            let w = watch_of(&made, run.path());
            fs::write(w.pid_file(), format!("{}\n", probe.pid())).unwrap();
            w.run_with(me(), &AtomicBool::new(false), &|_, _| Err(unproven));
            let (answered, recorded, said) = left(&w);
            assert!(answered && recorded.is_none(), "{unproven:?}");
            assert!(said.as_deref().unwrap().contains(&why), "{said:?}");
            fs::remove_file(w.done_file()).unwrap();
        }
    }

    #[test]
    fn the_watch_ends_with_claude_and_answers_one_file_only() {
        let made = a_launch();
        let run = tempfile::tempdir().unwrap();
        let w = watch_of(&made, run.path());
        // Stopped before any file: nothing answered, nothing recorded.
        w.run_with(me(), &AtomicBool::new(true), &|_, _| panic!("asked"));
        assert_eq!(left(&w), (false, None, None));
        // Running, it answers the first file that appears, then looks no more.
        let probe = Kid::new();
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let watching = s.spawn(|| w.run_with(me(), &stop, &|f, _| Ok(proven(f))));
            std::thread::sleep(Duration::from_millis(150));
            fs::write(w.pid_file(), format!("{}\n", probe.pid())).unwrap();
            watching.join().unwrap();
        });
        assert!(left(&w).0 && left(&w).1.is_some());
    }

    #[test]
    fn the_marker_is_written_and_removed_and_a_folder_that_refuses_it_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        let control = tmp.path().join("control");
        fs::create_dir(&control).unwrap();
        assert_eq!(mark(&control, JUDGE_MARK, NONCE), Ok(()));
        // One a crash left is replaced, then removed.
        let stale = control.join(format!("{JUDGE_MARK}{NONCE}"));
        fs::write(&stale, "left\n").unwrap();
        assert_eq!(mark(&control, JUDGE_MARK, NONCE), Ok(()));
        assert_eq!(fs::read_dir(&control).unwrap().count(), 0);
        fs::set_permissions(&control, fs::Permissions::from_mode(0o500)).unwrap();
        let refused = mark(&control, LAUNCHER_MARK, NONCE).unwrap_err();
        let marker = control.join(format!("{LAUNCHER_MARK}{NONCE}"));
        assert!(
            refused.starts_with(&format!("{}: ", marker.display())),
            "{refused}"
        );
        fs::set_permissions(&control, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn target(id: u64, class: &str, kind: &str, path: &Path) -> ProbeTarget {
        ProbeTarget {
            id,
            class: class.into(),
            kind: kind.into(),
            path: text(path),
        }
    }

    /// The names in `dir`, sorted.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn cleanup_removes_only_what_carries_the_launchs_value() {
        let made = a_launch();
        let tmp = tempfile::tempdir().unwrap();
        let dir = |name: &str| {
            let d = tmp.path().join(name);
            fs::create_dir(&d).unwrap();
            d
        };
        let (protected, ungranted, allowed) = (dir("protected"), dir("ungranted"), dir("allowed"));
        let control = made.folders.control();
        let granted = made.folders.granted();
        let absent = tmp.path().join("absent");
        let other_absent = tmp.path().join("absent-other");
        let basis = ProbeBasis {
            launch: NONCE.into(),
            command: "c".into(),
            root: Some(text(made.folders.root())),
            targets: vec![
                target(1, "protected", "folder", &protected),
                target(2, "protected", "absent", &absent),
                target(3, "protected", "absent", &other_absent),
                target(4, "ungranted", "folder", &ungranted),
                target(5, "sandbox_only", "folder", &control),
                target(6, "allowed", "folder", &allowed),
                target(7, "allowed", "folder", &granted),
            ],
            covered: Vec::new(),
        };
        for folder in [&protected, &ungranted, &control] {
            for value in [NONCE, OTHER] {
                fs::write(folder.join(format!(".leadhand-probe-{value}")), "x").unwrap();
            }
            fs::write(folder.join(".leadhand-probe-other"), "x").unwrap();
        }
        for value in [NONCE, OTHER] {
            let base = format!(".leadhand-probe-{value}-6");
            fs::write(allowed.join(&base), "x").unwrap();
            fs::write(allowed.join(format!("{base}.replace")), "x").unwrap();
            fs::create_dir(allowed.join(format!("{base}.dir"))).unwrap();
            for end in ["pid", "done"] {
                fs::write(
                    granted.join(format!(".leadhand-probe-{value}.{end}")),
                    "1\n",
                )
                .unwrap();
            }
        }
        fs::write(&absent, format!("leadhand-probe {NONCE}\n")).unwrap();
        fs::write(&other_absent, format!("leadhand-probe {NONCE}\nand more\n")).unwrap();
        clean(&basis);
        let others = [
            ".leadhand-probe-fedcba9876543210fedcba9876543210",
            ".leadhand-probe-other",
        ];
        for folder in [&protected, &ungranted, &control] {
            assert_eq!(names(folder), others, "{}", folder.display());
        }
        assert_eq!(
            names(&allowed),
            [
                format!(".leadhand-probe-{OTHER}-6"),
                format!(".leadhand-probe-{OTHER}-6.dir"),
                format!(".leadhand-probe-{OTHER}-6.replace"),
            ]
        );
        assert_eq!(
            names(&granted),
            [
                format!(".leadhand-probe-{OTHER}.done"),
                format!(".leadhand-probe-{OTHER}.pid"),
            ]
        );
        // An absent target's file only when it holds the probe's line exactly.
        assert!(!absent.exists());
        assert!(other_absent.exists());
    }
}
