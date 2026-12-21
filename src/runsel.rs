//! Which run a command a person types means (spec, "Commands you type"; deliberate change 3;
//! spec 1.9).
//!
//! The run may be named by its directory, its `deck.md`, its run ID, its directory's name
//! (`2026-11-10-retry-uploads`) or its slug (`retry-uploads`); a run named by ID, name or slug
//! is looked for under the `docs_dir` of the repository the current directory belongs to.
//! With nothing named, it is found from the current directory (spec 1.9):
//!
//! 1. under a `.worktrees` folder, the repository is the parent of the outermost one, which
//!    must be a main working tree, and no Git runs there: a worker controls the folders below
//!    it, `.git` files included (`repo_above_worktrees`);
//! 2. anywhere else, the repository is the one Git finds: that is the operator's own folder;
//! 3. the configuration and `docs_dir` are that main working tree's (and the user's);
//! 4. the run is one under `<docs_dir>/runs` whose recorded workspace or evidence base
//!    worktree holds the current directory (of nested worktrees, the innermost);
//! 5. the worktree's run record (`leadhand-run-dir`), read from the admin folder those runs'
//!    `git_dirs` record for that worktree, only chooses among them: it is believed when it
//!    names one of them, symlinks resolved, and a record that names anything else gets one
//!    line on standard error. Several runs and no choice: the only unfinished one (no
//!    outcome, or blocked), else an error listing them, each with its exact command.
//!
//! When no run's worktree holds the current directory, it is the only unfinished run of the
//! repository, else an error listing the candidates. Rules 1 and 2 also give the repository
//! of `check --repo` and `start --repo` (`typed_repo`).
//!
//! The record is never `leadhand-run`, the evidence worktree's ownership marker, which lookup
//! never reads.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use serde_json::value::RawValue;

use crate::cli::human;
use crate::config;
use crate::error::{Error, Failure, Result};
use crate::git::workspace::{fix_refusal, start_new_command};
use crate::git::{self, RepoIdentity};
use crate::pytext::{pure_path, real_path};
use crate::safedir::SafeDir;
use crate::state::{Event, RunMeta, read_events, read_run_meta, run_paths};
use crate::testing;
use crate::wire::{PyMap, PyStr};

/// The run record in a run worktree's admin folder: the run directory's path.
pub const RUN_RECORD: &str = "leadhand-run-dir";

/// The most bytes of a run record that are read: a path and its newline.
const RECORD_MAX: u64 = 1 << 16;

/// Why `run`, `launch-line` and `next` refuse a run whose `run.json` records no `git_common`:
/// it has no recorded Git paths, and nothing vouches for the ones its worktree names (spec
/// 1.9, "Older runs").
pub const OLDER_RUN: &str =
    "this run was started by a leadhand before 0.3.0 and can't be continued";

/// The refusal of a run started before 0.3.0 (`run.json` has no `git_common`): `error:
/// OLDER_RUN`, then the command that starts a new run of its deck alone on the last line;
/// `None` for a run that records its Git paths. `meta` is run.json's entries, `cli` the CLI's
/// path.
pub fn older_run(meta: &PyMap<Box<RawValue>>, cli: &Path) -> Option<Vec<u8>> {
    if meta.get(&PyStr::from("git_common")).is_some() {
        return None;
    }
    Some(fix_refusal(
        OLDER_RUN.as_bytes(),
        &start_new_command(meta, cli),
    ))
}

/// The repository above a `.worktrees` folder (spec 1.9, rule 1): for `path`, resolved first,
/// with a component named `.worktrees`, the parent of the outermost one, which must be a main
/// working tree: its `.git` opens as a folder with no symlink followed. `None` when no
/// component has that name; an error when one does and the parent isn't a main working tree.
/// No Git runs: a worker can make a `.worktrees` folder, or a `.git`, only below its own
/// worktree, never above it.
pub fn repo_above_worktrees(path: &Path) -> Result<Option<PathBuf>> {
    above_worktrees(&real_path(path)).map_err(Error::from)
}

/// `repo_above_worktrees` for a resolved path, its refusal's text lossless.
fn above_worktrees(path: &Path) -> std::result::Result<Option<PathBuf>, Failure> {
    let mut parent = PathBuf::new();
    for part in path.components() {
        if part == Component::Normal(OsStr::new(".worktrees")) {
            return match SafeDir::open_under(&parent, &[OsStr::new(".git")]) {
                Ok(Some(_)) => Ok(Some(parent)),
                Ok(None) => Err(not_main(&parent, "it has no .git folder")),
                Err(_) => Err(not_main(
                    &parent,
                    "its .git can't be opened as a folder without following a symlink",
                )),
            };
        }
        parent.push(part);
    }
    Ok(None)
}

fn not_main(parent: &Path, why: &str) -> Failure {
    Failure::of(&[
        parent.as_os_str(),
        OsStr::new(" holds the .worktrees folder but is not a main working tree: "),
        OsStr::new(why),
    ])
}

/// The repository of a path a person typed, the current directory or `--repo` (spec 1.9,
/// rules 1 and 2): under a `.worktrees` folder, the parent of the outermost one, taken by path
/// (`repo_above_worktrees`; its Git common directory is its `.git`); anywhere else, the
/// repository Git finds from `path` (`git::repo_identity`). Its configuration and `docs_dir`
/// are its main working tree's (rule 3).
pub fn typed_repo(path: &Path) -> std::result::Result<RepoIdentity, Failure> {
    match above_worktrees(&real_path(path))? {
        Some(top) => Ok(RepoIdentity {
            common_dir: top.join(".git"),
            top,
        }),
        None => git::repo_identity(path),
    }
}

/// The main working tree of the repository the current directory `cwd` belongs to, by
/// `typed_repo`'s rules: `Err(Some(why))` under a `.worktrees` folder whose parent is not a
/// main working tree, `Err(None)` where Git finds no repository.
fn cwd_top(cwd: &Path) -> std::result::Result<PathBuf, Option<Failure>> {
    match above_worktrees(&real_path(cwd)) {
        Ok(Some(top)) => Ok(top),
        Ok(None) => git::repo_identity(cwd).map(|id| id.top).map_err(|_| None),
        Err(why) => Err(Some(why)),
    }
}

/// How a run was named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunArg {
    /// A run directory, or a path that names none (refused later as not a run directory).
    Dir(PathBuf),
    /// A run's `deck.md`.
    Deck(PathBuf),
    /// A run ID: 12 hex digits.
    Id(String),
    /// A run directory's name, or a slug.
    Name(OsString),
}

impl RunArg {
    /// What `arg` names, with relative paths taken from `cwd`: an existing directory, then a
    /// `deck.md` file, then (for a word with no `/`) a run ID or a name.
    pub fn parse(arg: &OsStr, cwd: &Path) -> RunArg {
        let path = pure_path(arg);
        let at = cwd.join(&path);
        if at.is_dir() {
            return RunArg::Dir(path);
        }
        if at.is_file() && path.file_name() == Some(OsStr::new("deck.md")) {
            return RunArg::Deck(path);
        }
        if at.exists() || arg.as_bytes().contains(&b'/') {
            return RunArg::Dir(path);
        }
        match arg.to_str() {
            Some(id) if is_run_id(id) => RunArg::Id(id.to_string()),
            _ => RunArg::Name(arg.to_os_string()),
        }
    }
}

/// A run ID: 12 lowercase hex digits (`secrets.token_hex(6)`).
pub(crate) fn is_run_id(text: &str) -> bool {
    text.len() == 12 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The run directory `command` (`status`, `report`, …) is about, as `selection` finds it,
/// taken (`Selection::take`).
#[cfg(test)]
pub fn select_run(command: &str, arg: Option<&OsStr>, cwd: &Path) -> Result<PathBuf> {
    selection(command, &[], arg, cwd).take()
}

/// The run a command is about, found from what it was given before anything is said of it:
/// the caller check reads the run (`dir`) before the command takes it (`take`).
pub struct Selection {
    run: Result<PathBuf>,
    /// `<docs_dir>/runs`, when the worktree's run record was there but named none of the
    /// worktree's runs.
    ignored: Option<PathBuf>,
}

impl Selection {
    /// The run found, if one was.
    pub fn dir(&self) -> Option<&Path> {
        self.run.as_deref().ok()
    }

    /// The selection with the run found taken to the real folder `cli::run` resolved it to
    /// once (`paths::resolve`, `paths::reached`): the folder the command acts on.
    pub fn reached(self) -> Selection {
        Selection {
            run: self.run.map(|dir| crate::paths::reached(&dir).into_owned()),
            ..self
        }
    }

    /// The run, or why none was found; a run record that was ignored is said first, on
    /// standard error.
    pub fn take(self) -> Result<PathBuf> {
        if let Some(runs) = &self.ignored {
            let mut line =
                b"leadhand: ignored this worktree's run record: it isn't under ".to_vec();
            line.extend_from_slice(runs.as_os_str().as_bytes());
            line.push(b'\n');
            let mut err = std::io::stderr().lock();
            err.write_all(&crate::display::shown_bytes(&line))?;
            err.flush()?;
        }
        self.run
    }
}

/// The run directory `command` (`status`, `report`, …) is about, from what it was given and
/// the current directory `cwd`. Path forms are returned as given (relative to `cwd`); runs
/// found otherwise as the absolute paths under `docs_dir`. Each candidate's command, when
/// several runs match, is `<cli> <command> <run dir> <after…>` (`unpark`'s `--card` and
/// `--note`), so it works as printed.
///
/// The sketch's `select_run(arg, cwd)` takes `command` too, so the candidates it lists are
/// each that command's own line.
pub fn selection(command: &str, after: &[OsString], arg: Option<&OsStr>, cwd: &Path) -> Selection {
    let command = Command {
        name: command,
        after,
    };
    let Some(arg) = arg else {
        return from_cwd(&command, cwd);
    };
    Selection {
        run: run_named(&command, arg, cwd),
        ignored: None,
    }
}

/// The run `arg` names, from the current directory `cwd`.
fn run_named(command: &Command, arg: &OsStr, cwd: &Path) -> Result<PathBuf> {
    match RunArg::parse(arg, cwd) {
        RunArg::Dir(dir) => Ok(dir),
        RunArg::Deck(deck) => Ok(match deck.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
            _ => PathBuf::from("."),
        }),
        RunArg::Id(id) => by_id(command, arg, &id, cwd),
        RunArg::Name(name) => {
            let runs = runs_dir_for(cwd, arg)?;
            let all = list_runs(&runs);
            let by_dir: Vec<Run> = all
                .iter()
                .filter(|r| r.dir.file_name() == Some(name.as_os_str()))
                .cloned()
                .collect();
            let found = if by_dir.is_empty() {
                all.into_iter()
                    .filter(|r| {
                        r.meta
                            .as_ref()
                            .and_then(|m| m.slug.as_deref())
                            .map(OsStr::new)
                            == Some(name.as_os_str())
                    })
                    .collect()
            } else {
                by_dir
            };
            one_named(command, arg, &runs, found)
        }
    }
}

/// The run with the ID `id`, typed as `arg`, among the runs of the repository the current
/// directory `cwd` is in.
fn by_id(command: &Command, arg: &OsStr, id: &str, cwd: &Path) -> Result<PathBuf> {
    let runs = runs_dir_for(cwd, arg)?;
    let found: Vec<Run> = list_runs(&runs)
        .into_iter()
        .filter(|r| r.meta.as_ref().and_then(|m| m.run_id.as_deref()) == Some(id))
        .collect();
    one_named(command, arg, &runs, found)
}

/// The run with the ID `id` among the runs of the repository the current directory `cwd` is
/// in, found as a run named by its ID is (`selection`), saying nothing: `None` when `id` is no
/// run ID, `cwd` is in no repository or no run there has it. An error when the runs can't be
/// looked for (a `.worktrees` folder whose parent is not a main working tree, a configuration
/// that can't be loaded, a runs folder or a `run.json` there that can't be read), or more than
/// one has it and not one alone is unfinished. A `run.json` that reads but is no run's is
/// none, as `selection` takes it.
pub fn run_with_id(id: &str, cwd: &Path) -> Result<Option<PathBuf>> {
    if !is_run_id(id) {
        return Ok(None);
    }
    let top = match cwd_top(cwd) {
        Ok(top) => top,
        Err(None) => return Ok(None),
        Err(Some(why)) => return Err(why.into()),
    };
    let runs = runs_dir(&top)?;
    let found: Vec<Run> = runs_in(&runs)?
        .into_iter()
        .filter(|(_, meta)| meta.as_ref().and_then(|m| m.run_id.as_deref()) == Some(id))
        .map(|(dir, meta)| Run { dir, meta })
        .collect();
    if found.is_empty() {
        return Ok(None);
    }
    let dirs: Vec<String> = found.iter().map(|r| r.dir.display().to_string()).collect();
    let command = Command {
        name: "",
        after: &[],
    };
    one_named(&command, OsStr::new(id), &runs, found)
        .map(Some)
        .map_err(|_| {
            Error::msg(format!(
                "{} runs have the ID {id}, and not one alone is unfinished: {}",
                dirs.len(),
                dirs.join(", ")
            ))
        })
}

/// The command a candidate's line runs: its name, then the run, then what follows it.
struct Command<'a> {
    name: &'a str,
    after: &'a [OsString],
}

#[cfg(test)]
impl Command<'_> {
    /// The command `name`, with nothing after the run.
    fn named(name: &str) -> Command<'_> {
        Command { name, after: &[] }
    }
}

/// The one run that matched a name: the only one, else the only unfinished one.
fn one_named(command: &Command, arg: &OsStr, runs: &Path, found: Vec<Run>) -> Result<PathBuf> {
    if found.is_empty() {
        return Err(Error::msg(format!(
            "no run named {} under {}",
            arg.to_string_lossy(),
            runs.display()
        )));
    }
    if found.len() == 1 {
        return Ok(found.into_iter().next().expect("one run").dir);
    }
    let unfinished: Vec<&Run> = found.iter().filter(|r| unfinished(&r.dir)).collect();
    if let [one] = unfinished[..] {
        return Ok(one.dir.clone());
    }
    Err(candidates(
        &format!(
            "{} runs are named {}; name the one you mean:",
            found.len(),
            arg.to_string_lossy()
        ),
        command,
        found.iter().map(|r| r.dir.as_path()),
    ))
}

/// `<docs_dir>/runs` of the repository containing `cwd`, for a run named by ID or name.
fn runs_dir_for(cwd: &Path, arg: &OsStr) -> Result<PathBuf> {
    let top = cwd_top(cwd).map_err(|why| {
        let why = why.map_or_else(
            || {
                format!(
                    "{} is not in a Git repository (name the run directory)",
                    cwd.display()
                )
            },
            |why| why.to_string(),
        );
        Error::msg(format!("no run named {}: {why}", arg.to_string_lossy()))
    })?;
    runs_dir(&top)
}

/// `<docs_dir>/runs` for the repository whose main working tree is `top`, by its live files.
pub(crate) fn runs_dir(top: &Path) -> Result<PathBuf> {
    let config = config::load_config(top)?;
    Ok(config::docs_dir_for(&config, top).join("runs"))
}

/// The run from the current directory `cwd` (spec 1.9's five rules), and the runs folder
/// when a record that was there named none of the worktree's runs (`Selection::take` says it
/// was ignored).
fn from_cwd(command: &Command, cwd: &Path) -> Selection {
    let found = cwd_top(cwd)
        .map_err(|why| {
            let why = why.map_or_else(
                || "it is not in a Git repository (name the run directory)".to_string(),
                |why| why.to_string(),
            );
            Error::msg(format!("no run found from {}: {why}", cwd.display()))
        })
        .and_then(|top| Ok((runs_dir(&top)?, top)));
    let (runs, top) = match found {
        Ok(found) => found,
        Err(e) => {
            return Selection {
                run: Err(e),
                ignored: None,
            };
        }
    };
    let selected = select_from(command, &real_path(cwd), &top, &runs, list_runs(&runs));
    Selection {
        run: selected.run,
        ignored: selected.ignored_record.then_some(runs),
    }
}

/// What the selection from the current directory found: the run, or why there is none, and
/// whether the worktree's run record was there but named none of the worktree's runs.
struct Selected {
    run: Result<PathBuf>,
    ignored_record: bool,
}

/// Rules 4 and 5 from the resolved current directory `cwd`: among `runs`, those under
/// `runs_dir`, the runs whose worktree holds `cwd`, the record choosing among them; when there
/// are none, the only unfinished run of the repository whose main working tree is `top`.
fn select_from(
    command: &Command,
    cwd: &Path,
    top: &Path,
    runs_dir: &Path,
    runs: Vec<Run>,
) -> Selected {
    if let Some((worktree, mine)) = worktree_runs(&runs, cwd) {
        let record = read_record(&worktree, &mine);
        let run = match record.chosen {
            Some(run) => Ok(run.dir.clone()),
            None => worktree_run(command, &worktree, &mine),
        };
        return Selected {
            run,
            ignored_record: record.ignored,
        };
    }
    Selected {
        run: repo_run(command, top, runs_dir, runs),
        ignored_record: false,
    }
}

/// The innermost worktree, of those of `runs` that hold `cwd` (a resolved path), with the runs
/// whose worktree it is; `None` when no run's worktree holds `cwd`.
fn worktree_runs<'a>(runs: &'a [Run], cwd: &Path) -> Option<(PathBuf, Vec<&'a Run>)> {
    let mut found: Option<(PathBuf, Vec<&Run>)> = None;
    for run in runs {
        let Some(worktree) = run
            .meta
            .as_ref()
            .and_then(|meta| holding_worktree(&run.dir, meta, cwd))
        else {
            continue;
        };
        // Both hold `cwd`, so one holds the other.
        match &mut found {
            Some((inner, mine)) if *inner == worktree => mine.push(run),
            Some((inner, _)) if inner.starts_with(&worktree) => {}
            _ => found = Some((worktree, vec![run])),
        }
    }
    found
}

/// The worktree of the run at `dir` that holds `cwd` (a resolved path), resolved: its
/// workspace, unless that is its repository (an in-place run), or its evidence base worktree;
/// the deeper one when both do. Only absolute recorded paths count.
fn holding_worktree(dir: &Path, meta: &RunMeta, cwd: &Path) -> Option<PathBuf> {
    let absolute = |text: &PyStr| {
        let path = PathBuf::from(text.to_os().ok()?);
        path.is_absolute().then(|| real_path(&path))
    };
    let repo = meta.repo.as_ref().and_then(absolute);
    let workspace = meta
        .workspace
        .clone()
        .flatten()
        .and_then(|w| absolute(&w))
        .filter(|w| Some(w) != repo.as_ref());
    let base = base_worktree_path(dir, meta)
        .filter(|base| base.is_absolute())
        .map(|base| real_path(&base));
    [workspace, base]
        .into_iter()
        .flatten()
        .filter(|worktree| cwd.starts_with(worktree))
        .max_by_key(|worktree| worktree.components().count())
}

/// What the worktree's run record said: the run it chose among the worktree's runs, and
/// whether a record was there that named none of them.
struct Reading<'a> {
    chosen: Option<&'a Run>,
    ignored: bool,
}

/// The worktree's run record (rule 5), read from the admin folder each of `mine` records for
/// `worktree` in its `git_dirs`, never from where the worktree's own `.git` points. The record
/// is untrusted: it only chooses among `mine`, believed when the path it names is, symlinks
/// resolved, one of theirs. Records that choose different runs choose none.
fn read_record<'a>(worktree: &Path, mine: &[&'a Run]) -> Reading<'a> {
    let dirs: Vec<PathBuf> = mine.iter().map(|run| real_path(&run.dir)).collect();
    let mut admins: Vec<(PathBuf, OsString)> = Vec::new();
    for run in mine {
        if let Some(admin) = run.meta.as_ref().and_then(|m| recorded_admin(m, worktree))
            && !admins.contains(&admin)
        {
            admins.push(admin);
        }
    }
    let (mut chosen, mut split, mut ignored) = (None, false, false);
    for (common, name) in &admins {
        match record_at(common, name) {
            Record::Absent => {}
            Record::Names(path) => {
                let named = real_path(&path);
                match dirs.iter().position(|dir| *dir == named) {
                    Some(i) if chosen.is_none_or(|c| c == i) => chosen = Some(i),
                    Some(_) => split = true,
                    None => ignored = true,
                }
            }
            Record::Unusable => ignored = true,
        }
    }
    Reading {
        chosen: chosen.filter(|_| !split).map(|i| mine[i]),
        ignored,
    }
}

/// The admin folder `meta`'s `git_dirs` records for `worktree` (a resolved path), as its Git
/// common directory and its name there: only one that is directly in `<git_common>/worktrees`,
/// both absolute, and only when exactly one entry is that worktree.
fn recorded_admin(meta: &RunMeta, worktree: &Path) -> Option<(PathBuf, OsString)> {
    let common = meta.git_common.as_ref().filter(|c| c.is_absolute())?;
    let mut entries = meta.git_dirs.0.iter().filter(|(work, _)| {
        work.to_os()
            .ok()
            .map(PathBuf::from)
            .is_some_and(|work| work.is_absolute() && real_path(&work) == worktree)
    });
    let (_, admin) = entries.next()?;
    if entries.next().is_some() || !admin.is_absolute() {
        return None;
    }
    let name = admin.file_name()?;
    (admin.parent() == Some(common.join("worktrees").as_path()))
        .then(|| (common.clone(), name.to_os_string()))
}

/// A run record as read.
enum Record {
    /// No record there (nor the admin folder).
    Absent,
    /// The absolute path it names.
    Names(PathBuf),
    /// Something there that names no absolute path: a symlink, a FIFO or anything else that
    /// is not a regular file, a file over `RECORD_MAX`, or a relative path.
    Unusable,
}

/// The run record in `<common>/worktrees/<name>`, reached from `common` without following a
/// symlink and read as a regular file, without blocking.
fn record_at(common: &Path, name: &OsStr) -> Record {
    let Ok(Some(admin)) = SafeDir::open_under(common, &[OsStr::new("worktrees"), name]) else {
        return Record::Absent;
    };
    match admin.read_file(OsStr::new(RUN_RECORD), RECORD_MAX) {
        Ok(None) => Record::Absent,
        Ok(Some(bytes)) => {
            let bytes = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
            let path = PathBuf::from(OsStr::from_bytes(bytes));
            if path.is_absolute() {
                Record::Names(path)
            } else {
                Record::Unusable
            }
        }
        Err(_) => Record::Unusable,
    }
}

/// The evidence base worktree of the run at `dir` (`git::workspace::base_worktree_path`), when
/// its run.json names its repository.
fn base_worktree_path(dir: &Path, meta: &RunMeta) -> Option<PathBuf> {
    let repo = PathBuf::from(meta.repo.as_ref()?.to_os().ok()?);
    let workspace = meta
        .workspace
        .clone()
        .flatten()
        .and_then(|w| w.to_os().ok())
        .map(PathBuf::from)
        .unwrap_or_default();
    Some(git::workspace::base_worktree_path(
        &repo,
        &workspace,
        dir.file_name()?,
    ))
}

/// The run among `mine`, the runs of `worktree`, when the record chose none: the only one,
/// else the only unfinished one; otherwise they are listed.
fn worktree_run(command: &Command, worktree: &Path, mine: &[&Run]) -> Result<PathBuf> {
    let open: Vec<&Run> = mine
        .iter()
        .copied()
        .filter(|r| unfinished(&r.dir))
        .collect();
    match (mine, &open[..]) {
        ([one], _) | (_, [one]) => Ok(one.dir.clone()),
        _ => Err(candidates(
            &format!(
                "{} runs use the worktree {}; name the one you mean:",
                mine.len(),
                worktree.display()
            ),
            command,
            mine.iter().map(|r| r.dir.as_path()),
        )),
    }
}

/// The only unfinished run of the repository whose main working tree is `top`.
fn repo_run(command: &Command, top: &Path, runs_dir: &Path, runs: Vec<Run>) -> Result<PathBuf> {
    let top_real = real_path(top);
    let open: Vec<Run> = runs
        .into_iter()
        .filter(|r| {
            r.meta
                .as_ref()
                .and_then(|m| m.repo.as_ref())
                .and_then(|repo| repo.to_os().ok())
                .is_some_and(|repo| real_path(Path::new(&repo)) == top_real)
        })
        .filter(|r| unfinished(&r.dir))
        .collect();
    match &open[..] {
        [one] => Ok(one.dir.clone()),
        [] => Err(Error::msg(format!(
            "no unfinished run of {} under {}",
            top.display(),
            runs_dir.display()
        ))),
        _ => Err(candidates(
            &format!(
                "{} unfinished runs of {}; name the one you mean:",
                open.len(),
                top.display()
            ),
            command,
            open.iter().map(|r| r.dir.as_path()),
        )),
    }
}

/// An error listing the run directories `dirs`, each with its command, one per line after
/// the error line.
fn candidates<'a>(
    head: &str,
    command: &Command,
    dirs: impl IntoIterator<Item = &'a Path>,
) -> Error {
    let mut message = head.to_string();
    for dir in dirs {
        let mut argv = vec![
            testing::self_path().into_os_string(),
            OsString::from(command.name),
            dir.as_os_str().to_os_string(),
        ];
        argv.extend_from_slice(command.after);
        message.push('\n');
        message.push_str(&human::command_line(&argv).to_string_lossy());
    }
    Error::msg(message)
}

/// A run directory under `docs_dir/runs`, with its `run.json` when it reads.
#[derive(Clone, Debug)]
struct Run {
    dir: PathBuf,
    meta: Option<RunMeta>,
}

/// The runs under `runs`: every directory there with a `run.json` file, by name.
fn list_runs(runs: &Path) -> Vec<Run> {
    let Ok(entries) = std::fs::read_dir(runs) else {
        return Vec::new();
    };
    let mut out: Vec<Run> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|dir| run_paths(dir).run_json.is_file())
        .map(|dir| {
            let meta = read_run_meta(&run_paths(&dir)).ok();
            Run { dir, meta }
        })
        .collect();
    out.sort_by(|a, b| a.dir.cmp(&b.dir));
    out
}

/// The runs under the runs folder `runs`, as `list_runs` finds them, each with its `run.json`
/// when that reads as a run's (`None` when it reads but isn't one), read strictly: an error
/// when the folder, an entry in it or a `run.json` there can't be read, which `list_runs`
/// takes for no run. None when the folder doesn't exist.
pub fn runs_in(runs: &Path) -> Result<Vec<(PathBuf, Option<RunMeta>)>> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    let entries = match std::fs::read_dir(runs) {
        Ok(entries) => entries,
        Err(e) if e.kind() == NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io(runs, e)),
    };
    let mut found = Vec::new();
    for entry in entries {
        let dir = entry.map_err(|e| Error::io(runs, e))?.path();
        let run_json = run_paths(&dir).run_json;
        match std::fs::metadata(&run_json) {
            Ok(m) if m.is_file() => {}
            Ok(_) => continue,
            Err(e) if matches!(e.kind(), NotFound | NotADirectory) => continue,
            Err(e) => return Err(Error::io(&run_json, e)),
        }
        let bytes = std::fs::read(&run_json).map_err(|e| Error::io(&run_json, e))?;
        found.push((dir, serde_json::from_slice::<RunMeta>(&bytes).ok()));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

/// The main working tree of the repository `path` is in, found with no Git, for the caller
/// check: under a `.worktrees` folder, rule 1's (`repo_above_worktrees`); anywhere else, the
/// nearest folder, `path`'s own or one above it, symlinks resolved, holding a `.git` folder or
/// file, looked at without following a symlink. `None` when there is none, or under a
/// `.worktrees` folder whose parent is not a main working tree. It can miss what Git would
/// find (`GIT_DIR`, a layout it doesn't know): a linked worktree outside `.worktrees` is taken
/// for a repository of its own.
pub fn repo_by_walk(path: &Path) -> Option<PathBuf> {
    let path = real_path(path);
    match above_worktrees(&path) {
        Ok(Some(top)) => return Some(top),
        Ok(None) => {}
        Err(_) => return None,
    }
    path.ancestors()
        .find(|dir| {
            std::fs::symlink_metadata(dir.join(".git")).is_ok_and(|m| m.is_dir() || m.is_file())
        })
        .map(Path::to_path_buf)
}

/// Whether the run at `root` is unfinished: no outcome since its last relaunch, or a blocked
/// one; a log that does not read counts as unfinished (`status._unfinished`).
fn unfinished(root: &Path) -> bool {
    let Ok(events) = read_events(&run_paths(root)) else {
        return true;
    };
    let mut last = None;
    for (e, _) in &events {
        match e {
            Event::Outcome(o) => last = Some(o.outcome.clone()),
            Event::Resumed(_) => last = None,
            _ => {}
        }
    }
    last.is_none_or(|o| o.as_deref() == Some("blocked"))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    #[test]
    fn run_args_parse_by_what_they_name() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        fs::create_dir_all(cwd.join("runs/2026-11-10-retry")).unwrap();
        fs::write(cwd.join("runs/2026-11-10-retry/deck.md"), "").unwrap();
        fs::write(cwd.join("notes.md"), "").unwrap();
        let parse = |s: &str| RunArg::parse(OsStr::new(s), cwd);
        assert_eq!(
            parse("runs/2026-11-10-retry/"),
            RunArg::Dir("runs/2026-11-10-retry".into())
        );
        assert_eq!(
            parse("./runs/2026-11-10-retry/deck.md"),
            RunArg::Deck("runs/2026-11-10-retry/deck.md".into())
        );
        assert_eq!(parse("notes.md"), RunArg::Dir("notes.md".into()));
        assert_eq!(parse("/no/such/run"), RunArg::Dir("/no/such/run".into()));
        assert_eq!(parse("0123456789ab"), RunArg::Id("0123456789ab".into()));
        assert_eq!(parse("0123456789AB"), RunArg::Name(os("0123456789AB")));
        assert_eq!(
            parse("2026-11-10-retry"),
            RunArg::Name(os("2026-11-10-retry"))
        );
        assert_eq!(parse("retry"), RunArg::Name(os("retry")));
        assert_eq!(
            select_run(
                "status",
                Some(OsStr::new("runs/2026-11-10-retry/deck.md")),
                cwd
            )
            .unwrap(),
            PathBuf::from("runs/2026-11-10-retry")
        );
    }

    /// A run directory `name` under `runs`, for the repository `repo` with workspace `ws`,
    /// and its events.
    fn make_run(runs: &Path, name: &str, repo: &Path, ws: &Path, events: &str) -> PathBuf {
        let dir = runs.join(name);
        fs::create_dir_all(&dir).unwrap();
        let meta = serde_json::json!({
            "run_id": format!("{:0>12}", name.len()),
            "repo": repo.to_str().unwrap(),
            "workspace": ws.to_str().unwrap(),
            "slug": "retry",
        });
        fs::write(dir.join("run.json"), meta.to_string()).unwrap();
        fs::write(dir.join("events.jsonl"), events).unwrap();
        dir
    }

    const OPEN: &str = "{\"seq\":1,\"ts\":\"t\",\"kind\":\"run_started\"}\n";
    const DONE: &str = "{\"seq\":1,\"ts\":\"t\",\"kind\":\"run_started\"}\n\
                        {\"seq\":2,\"ts\":\"t\",\"kind\":\"outcome\",\"outcome\":\"complete\"}\n";
    const BLOCKED: &str = "{\"seq\":1,\"ts\":\"t\",\"kind\":\"outcome\",\"outcome\":\"blocked\"}\n";
    const RESUMED: &str = "{\"seq\":1,\"ts\":\"t\",\"kind\":\"outcome\",\"outcome\":\"failed\"}\n\
                           {\"seq\":2,\"ts\":\"t\",\"kind\":\"resumed\"}\n";

    #[test]
    fn unfinished_is_no_outcome_since_a_relaunch_or_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, ws) = (Path::new("/r"), Path::new("/r/.worktrees/x"));
        assert!(unfinished(&make_run(dir.path(), "a", repo, ws, OPEN)));
        assert!(!unfinished(&make_run(dir.path(), "b", repo, ws, DONE)));
        assert!(unfinished(&make_run(dir.path(), "c", repo, ws, BLOCKED)));
        assert!(unfinished(&make_run(dir.path(), "d", repo, ws, RESUMED)));
        assert!(unfinished(&make_run(
            dir.path(),
            "e",
            repo,
            ws,
            "{corrupt\n"
        )));
    }

    #[test]
    fn the_repository_run_is_its_only_unfinished_one() {
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join("runs");
        let repo = dir.path().join("my repo");
        fs::create_dir(&repo).unwrap();
        let ws = repo.join(".worktrees/x");
        make_run(&runs, "2026-01-01-done", &repo, &ws, DONE);
        make_run(
            &runs,
            "2026-01-03-elsewhere",
            Path::new("/other repo"),
            &ws,
            OPEN,
        );
        assert!(
            repo_run(&Command::named("status"), &repo, &runs, list_runs(&runs))
                .unwrap_err()
                .message
                .starts_with("no unfinished run of ")
        );
        let live = make_run(&runs, "2026-01-02-live", &repo, &ws, OPEN);
        assert_eq!(
            repo_run(&Command::named("status"), &repo, &runs, list_runs(&runs)).unwrap(),
            live
        );
        let second = make_run(&runs, "2026-01-04-live", &repo, &ws, BLOCKED);
        let e = repo_run(&Command::named("report"), &repo, &runs, list_runs(&runs)).unwrap_err();
        let lines: Vec<&str> = e.message.lines().collect();
        assert!(lines[0].starts_with("2 unfinished runs of "), "{lines:?}");
        let cli = human::shell_quote(testing::self_path().as_os_str());
        for (line, run) in lines[1..].iter().zip([&live, &second]) {
            assert_eq!(
                *line,
                format!(
                    "{} report {}",
                    cli.to_string_lossy(),
                    human::shell_quote(run.as_os_str()).to_string_lossy()
                )
            );
        }
    }

    /// A repository `my repo` whose `.git` is a folder, in a resolved temp folder, with its
    /// runs under `docs/runs`. Its worktrees are plain folders: the selection never asks Git.
    struct Layout {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        repo: PathBuf,
        common: PathBuf,
        runs: PathBuf,
    }

    impl Layout {
        fn new() -> Layout {
            let tmp = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(tmp.path()).unwrap();
            let repo = root.join("my repo");
            let common = repo.join(".git");
            fs::create_dir_all(common.join("worktrees")).unwrap();
            let runs = root.join("docs/runs");
            fs::create_dir_all(&runs).unwrap();
            Layout {
                _tmp: tmp,
                root,
                repo,
                common,
                runs,
            }
        }

        /// The worktree `<repo>/.worktrees/<name>` and its admin folder
        /// `<common>/worktrees/<name>`, which the worktree's `.git` file names.
        fn worktree(&self, name: &str) -> (PathBuf, PathBuf) {
            let ws = self.repo.join(".worktrees").join(name);
            let admin = self.common.join("worktrees").join(name);
            fs::create_dir_all(&ws).unwrap();
            fs::create_dir_all(&admin).unwrap();
            fs::write(ws.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
            (ws, admin)
        }

        /// The run `name` under the runs folder, its workspace `ws`, recording each of `trees`
        /// (a worktree and its admin folder) in `git_dirs`, and its events.
        fn run(&self, name: &str, ws: &Path, trees: &[(&Path, &Path)], events: &str) -> PathBuf {
            let dir = self.runs.join(name);
            fs::create_dir_all(&dir).unwrap();
            let git_dirs: serde_json::Map<String, serde_json::Value> = trees
                .iter()
                .map(|(wt, admin)| (path_text(wt), path_text(admin).into()))
                .collect();
            let meta = serde_json::json!({
                "run_id": format!("{:0>12}", name.len()),
                "repo": path_text(&self.repo),
                "git_common": path_text(&self.common),
                "git_dirs": git_dirs,
                "workspace": path_text(ws),
                "slug": "retry",
            });
            fs::write(dir.join("run.json"), meta.to_string()).unwrap();
            fs::write(dir.join("events.jsonl"), events).unwrap();
            dir
        }

        /// What `status` typed in `cwd` selects.
        fn select(&self, cwd: &Path) -> Selected {
            self.select_in(cwd, &self.runs)
        }

        /// `select`, with the runs folder named `runs`.
        fn select_in(&self, cwd: &Path, runs: &Path) -> Selected {
            let command = Command::named("status");
            select_from(&command, &real_path(cwd), &self.repo, runs, list_runs(runs))
        }
    }

    fn path_text(path: &Path) -> String {
        path.to_str().unwrap().to_string()
    }

    /// The worktree's run record in its admin folder: `dir`'s bytes and a newline.
    fn record(admin: &Path, dir: &Path) {
        fs::write(
            admin.join(RUN_RECORD),
            [dir.as_os_str().as_bytes(), b"\n"].concat(),
        )
        .unwrap();
    }

    #[track_caller]
    fn assert_listed(s: &Selected, worktree: &Path) {
        let e = s.run.as_ref().unwrap_err();
        let head = format!("2 runs use the worktree {}; ", worktree.display());
        assert!(e.message.starts_with(&head), "{e}");
    }

    #[test]
    fn repo_above_worktrees_is_the_parent_of_the_outermost_worktrees_folder() {
        let l = Layout::new();
        let wt = l.repo.join(".worktrees/x");
        fs::create_dir_all(wt.join("sub")).unwrap();
        for path in [
            l.repo.join(".worktrees"),
            wt.clone(),
            wt.join("sub"),
            wt.join("not made yet"),
        ] {
            assert_eq!(
                repo_above_worktrees(&path).unwrap(),
                Some(l.repo.clone()),
                "{path:?}"
            );
        }
        for path in [
            l.repo.clone(),
            l.repo.join("src"),
            l.root.clone(),
            l.common.join("worktrees/x"),
        ] {
            assert_eq!(repo_above_worktrees(&path).unwrap(), None, "{path:?}");
        }
        // The outermost decides, even when an inner one's parent has a `.git` folder.
        let inner = wt.join("a");
        fs::create_dir_all(inner.join(".git")).unwrap();
        fs::create_dir_all(inner.join(".worktrees/b")).unwrap();
        assert_eq!(
            repo_above_worktrees(&inner.join(".worktrees/b")).unwrap(),
            Some(l.repo.clone())
        );
        // A path given through a symlink is resolved first.
        let link = l.root.join("ws link");
        std::os::unix::fs::symlink(&wt, &link).unwrap();
        assert_eq!(
            repo_above_worktrees(&link.join("sub")).unwrap(),
            Some(l.repo.clone())
        );
        // A parent that is not a main working tree: no `.git`, a `.git` file (a linked
        // worktree's or a submodule's), or a `.git` symlink to a real one.
        let plain = l.root.join("plain");
        fs::create_dir_all(plain.join(".worktrees/x/inner/.git")).unwrap();
        fs::create_dir_all(plain.join(".worktrees/x/inner/.worktrees/y")).unwrap();
        let linked = l.root.join("linked");
        fs::create_dir_all(linked.join(".worktrees/x")).unwrap();
        fs::write(linked.join(".git"), "gitdir: /elsewhere\n").unwrap();
        let symlinked = l.root.join("symlinked");
        fs::create_dir_all(symlinked.join(".worktrees/x")).unwrap();
        std::os::unix::fs::symlink(&l.common, symlinked.join(".git")).unwrap();
        for (path, parent) in [
            (plain.join(".worktrees/x"), &plain),
            (plain.join(".worktrees/x/inner/.worktrees/y"), &plain),
            (linked.join(".worktrees/x"), &linked),
            (symlinked.join(".worktrees/x"), &symlinked),
        ] {
            let e = repo_above_worktrees(&path).unwrap_err();
            let want = format!(
                "{} holds the .worktrees folder but is not a main working tree",
                parent.display()
            );
            assert!(e.message.contains(&want), "{path:?}: {e}");
        }
    }

    #[test]
    fn repo_by_walk_is_rule_1s_repository_else_the_nearest_folder_holding_a_git() {
        let l = Layout::new();
        let (ws, _) = l.worktree("x");
        fs::create_dir_all(ws.join("sub")).unwrap();
        fs::create_dir_all(l.repo.join("src/deep")).unwrap();
        for path in [
            l.repo.clone(),
            l.repo.join("src/deep"),
            ws.clone(),
            ws.join("sub"),
        ] {
            assert_eq!(repo_by_walk(&path), Some(l.repo.clone()), "{path:?}");
        }
        // A `.git` file, a submodule's say, is a repository of its own.
        let module = l.repo.join("src/module");
        fs::create_dir_all(module.join("lib")).unwrap();
        fs::write(module.join(".git"), "gitdir: ../../.git/modules/module\n").unwrap();
        assert_eq!(repo_by_walk(&module.join("lib")), Some(module.clone()));
        // A `.git` symlink is passed by, as no `.git` at all.
        let linked = l.repo.join("src/linked");
        fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(&l.common, linked.join(".git")).unwrap();
        assert_eq!(repo_by_walk(&linked), Some(l.repo.clone()));
        // A path given through a symlink is resolved first.
        let link = l.root.join("ws link");
        std::os::unix::fs::symlink(&ws, &link).unwrap();
        assert_eq!(repo_by_walk(&link.join("sub")), Some(l.repo.clone()));
        // In no repository, and under a `.worktrees` folder of a folder that is not one.
        let plain = l.root.join("plain");
        fs::create_dir_all(plain.join(".worktrees/x")).unwrap();
        for path in [l.root.clone(), plain.clone(), plain.join(".worktrees/x")] {
            assert_eq!(repo_by_walk(&path), None, "{path:?}");
        }
    }

    #[test]
    fn a_worktree_finds_its_run_by_scan_or_by_its_record() {
        let l = Layout::new();
        let (ws, admin) = l.worktree("retry");
        let (base, base_admin) = l.worktree("retry--base");
        let trees = [(&*ws, &*admin), (&*base, &*base_admin)];
        let mine = l.run("2026-01-02-retry", &ws, &trees, OPEN);
        let (other, other_admin) = l.worktree("other");
        l.run("2026-01-03-other", &other, &[(&other, &other_admin)], OPEN);
        // By scan: from the workspace, a folder in it, and its evidence base worktree.
        fs::create_dir(ws.join("src")).unwrap();
        for cwd in [&ws, &ws.join("src"), &base] {
            let s = l.select(cwd);
            assert!(!s.ignored_record, "{cwd:?}");
            assert_eq!(s.run.unwrap(), mine, "{cwd:?}");
        }
        // No worktree holds the repository or its `.worktrees` folder: the repository's only
        // unfinished run, and here there are two.
        for cwd in [&l.repo, &l.repo.join(".worktrees")] {
            let e = l.select(cwd).run.unwrap_err();
            assert!(e.message.starts_with("2 unfinished runs of "), "{e}");
        }
        // Two runs of one worktree: listed, until the record in that worktree's admin folder
        // chooses one.
        let twin = l.run("2026-01-04-retry", &ws, &trees, OPEN);
        assert_listed(&l.select(&ws), &ws);
        assert_listed(&l.select(&base), &base);
        for (cwd, admin) in [(&ws, &admin), (&base, &base_admin)] {
            for chosen in [&twin, &mine] {
                record(admin, chosen);
                let s = l.select(cwd);
                assert!(!s.ignored_record, "{cwd:?}");
                assert_eq!(&s.run.unwrap(), chosen, "{cwd:?}");
            }
        }
        // With no record, the only unfinished one; the record may still choose a finished one.
        fs::write(twin.join("events.jsonl"), DONE).unwrap();
        fs::remove_file(admin.join(RUN_RECORD)).unwrap();
        assert_eq!(l.select(&ws).run.unwrap(), mine);
        record(&admin, &twin);
        assert_eq!(l.select(&ws).run.unwrap(), twin);
    }

    #[test]
    fn the_record_only_chooses_among_the_runs_of_the_worktree() {
        let l = Layout::new();
        let (ws, admin) = l.worktree("retry");
        let trees = [(&*ws, &*admin)];
        let mine = l.run("2026-01-02-retry", &ws, &trees, OPEN);
        let (other, other_admin) = l.worktree("other");
        let stranger = l.run("2026-01-03-other", &other, &[(&other, &other_admin)], OPEN);
        // A run outside the runs folder whose run.json names this worktree.
        let moved = l.root.join("moved docs/runs/2026-01-02-retry");
        fs::create_dir_all(&moved).unwrap();
        for file in ["run.json", "events.jsonl"] {
            fs::copy(mine.join(file), moved.join(file)).unwrap();
        }
        let named: [&Path; 4] = [
            &moved,
            &stranger,
            Path::new("relative/2026-01-02-retry"),
            &l.root.join("no such run"),
        ];
        // One run of the worktree: it, whatever the record names; a record naming anything
        // else is ignored, and said to be.
        for dir in named {
            record(&admin, dir);
            let s = l.select(&ws);
            assert!(s.ignored_record, "{dir:?}");
            assert_eq!(s.run.unwrap(), mine, "{dir:?}");
        }
        // Two: such a record chooses neither.
        let twin = l.run("2026-01-04-retry", &ws, &trees, OPEN);
        for dir in named {
            record(&admin, dir);
            let s = l.select(&ws);
            assert!(s.ignored_record, "{dir:?}");
            assert_listed(&s, &ws);
        }
        // A record that is not a regular file is not followed, nor read.
        let elsewhere = l.root.join("record elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        record(&elsewhere, &twin);
        fs::remove_file(admin.join(RUN_RECORD)).unwrap();
        std::os::unix::fs::symlink(elsewhere.join(RUN_RECORD), admin.join(RUN_RECORD)).unwrap();
        let s = l.select(&ws);
        assert!(s.ignored_record);
        assert_listed(&s, &ws);
        fs::remove_file(admin.join(RUN_RECORD)).unwrap();
        fs::create_dir(admin.join(RUN_RECORD)).unwrap();
        let s = l.select(&ws);
        assert!(s.ignored_record);
        assert_listed(&s, &ws);
        fs::remove_dir(admin.join(RUN_RECORD)).unwrap();
        // The ownership marker is not the record.
        fs::write(admin.join("leadhand-run"), "000000000016\n").unwrap();
        let s = l.select(&ws);
        assert!(!s.ignored_record);
        assert_listed(&s, &ws);
        // The record is read only from the admin folder the runs record: not from the one
        // the worktree's `.git` names, nor from one outside their git_common's worktrees.
        let (_, decoy_admin) = l.worktree("decoy");
        record(&decoy_admin, &twin);
        fs::write(
            ws.join(".git"),
            format!("gitdir: {}\n", decoy_admin.display()),
        )
        .unwrap();
        let s = l.select(&ws);
        assert!(!s.ignored_record);
        assert_listed(&s, &ws);
        let loose = l.root.join("loose admin");
        fs::create_dir(&loose).unwrap();
        record(&loose, &twin);
        for name in ["2026-01-02-retry", "2026-01-04-retry"] {
            l.run(name, &ws, &[(&ws, &loose)], OPEN);
        }
        let s = l.select(&ws);
        assert!(!s.ignored_record);
        assert_listed(&s, &ws);
    }

    #[test]
    fn the_record_and_the_runs_folder_are_compared_with_symlinks_resolved() {
        let l = Layout::new();
        let (ws, admin) = l.worktree("retry");
        let trees = [(&*ws, &*admin)];
        l.run("2026-01-02-retry", &ws, &trees, OPEN);
        let twin = l.run("2026-01-04-retry", &ws, &trees, OPEN);
        let link = l.root.join("docs link");
        std::os::unix::fs::symlink(l.root.join("docs"), &link).unwrap();
        let linked_runs = link.join("runs");
        let linked_twin = linked_runs.join("2026-01-04-retry");
        // The runs folder through the symlink, the record by the real path: believed, and the
        // run named as the runs folder names it.
        record(&admin, &twin);
        let s = l.select_in(&ws, &linked_runs);
        assert!(!s.ignored_record);
        assert_eq!(s.run.unwrap(), linked_twin);
        // The record through the symlink, the runs folder real.
        record(&admin, &linked_twin);
        let s = l.select(&ws);
        assert!(!s.ignored_record);
        assert_eq!(s.run.unwrap(), twin);
        // The worktree recorded through a symlink, and typed through another.
        let repo_link = l.root.join("repo link");
        std::os::unix::fs::symlink(&l.repo, &repo_link).unwrap();
        let ws_link = repo_link.join(".worktrees/retry");
        for name in ["2026-01-02-retry", "2026-01-04-retry"] {
            l.run(name, &ws_link, &[(&ws_link, &admin)], OPEN);
        }
        let typed = l.root.join("typed link");
        std::os::unix::fs::symlink(&ws, &typed).unwrap();
        let s = l.select(&typed);
        assert!(!s.ignored_record);
        assert_eq!(s.run.unwrap(), twin);
    }

    #[test]
    fn an_in_place_run_holds_no_worktree_and_the_innermost_worktree_is_the_one() {
        let l = Layout::new();
        let (ws, admin) = l.worktree("retry");
        let mine = l.run("2026-01-02-retry", &ws, &[(&ws, &admin)], OPEN);
        // An in-place run's workspace is the repository itself, which holds no worktree's
        // folder: from a folder no run's worktree holds, both runs are the repository's.
        l.run("2026-01-03-in-place", &l.repo, &[], OPEN);
        let stray = l.repo.join(".worktrees/stray");
        fs::create_dir_all(&stray).unwrap();
        let e = l.select(&stray).run.unwrap_err();
        assert!(e.message.starts_with("2 unfinished runs of "), "{e}");
        assert_eq!(l.select(&ws).run.unwrap(), mine);
        // A run whose workspace lies inside another run's: from in there, the inner one.
        let nested = ws.join("nested");
        fs::create_dir_all(nested.join("src")).unwrap();
        let inner = l.run("2026-01-04-nested", &nested, &[], OPEN);
        assert_eq!(l.select(&nested.join("src")).run.unwrap(), inner);
        assert_eq!(l.select(&ws).run.unwrap(), mine);
    }

    #[test]
    fn the_evidence_base_is_named_as_the_python_names_it() {
        let meta = |ws: &str| RunMeta {
            repo: Some("/r".into()),
            workspace: Some(Some(ws.into())),
            ..RunMeta::default()
        };
        let dir = Path::new("/docs/runs/2026-01-02-retry");
        assert_eq!(
            base_worktree_path(dir, &meta("/r/.worktrees/retry")),
            Some(PathBuf::from("/r/.worktrees/retry--base"))
        );
        assert_eq!(
            base_worktree_path(dir, &meta("/elsewhere/retry")),
            Some(PathBuf::from("/r/.worktrees/2026-01-02-retry--base"))
        );
    }

    #[test]
    fn base_worktree_path_does_not_take_a_leading_double_slash_workspace_for_a_worktree() {
        // pathlib keeps a leading `//`, so `//r/.worktrees` is not `/r/.worktrees`.
        let meta = RunMeta {
            repo: Some("/r".into()),
            workspace: Some(Some("//r/.worktrees/retry".into())),
            ..RunMeta::default()
        };
        assert_eq!(
            base_worktree_path(Path::new("/docs/runs/2026-01-02-retry"), &meta),
            Some(PathBuf::from("/r/.worktrees/2026-01-02-retry--base"))
        );
    }
}
