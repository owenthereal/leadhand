//! The CLI's caller check (spec 1.6, C30): whether a call comes from inside a run, and what a
//! guarded run lets such a call do. It holds when the two layers before it, the session's
//! sandbox and the run guard's hook, are wrong.
//!
//! The run the check judges is the run the command acts on: `cli::run` finds it once, as the
//! command finds it, and hands it to both (`check`'s `run`). Where it resolved that folder to
//! its real path (`paths::resolve`), the check reaches the run there, as the command does, so
//! a link swapped between the two moves neither onto another run; what it says of the run
//! spells it as named (`paths::shown`). A folder named as a run is the
//! run its `run.json` says it is: a call is refused, naming both folders, when a run found at
//! another folder has the run ID that `run.json` holds, or records the workspace it names
//! while the folder is none of the runs of that workspace's repository (`decoy`).
//!
//! A call is inside a run (`membership`) when its environment carries `LEADHAND_RUN_DIR`,
//! `LEADHAND_RUN_ID` or `LEADHAND_DISPATCH_TAG`, set to anything, or when one of its ancestors
//! is, by pid and start time, a process a run it can find recorded: its supervisor, a runner
//! or a runner's Codex. The runs it can find (`found_runs`) are the run it acts on and those
//! of its repository, of its session's run's repository, of the repository its working folder
//! is in, of the one `start` creates its run in, and of the one holding the workspace the run
//! it acts on names. Inside a guarded run by its ancestry, a call may act on that run alone:
//! one that acts on another run, or on none, is refused naming it, and so are `run`, `start`,
//! `launch-line` and `acknowledge`. Any other call outside every run is the operator's, and
//! the CLI acts as 0.3.0's did. `check` and `route`, which read and change no run, are not
//! checked.
//!
//! Inside a run, the mode of the run the call acts on decides (`launch::history::run_mode` of
//! its event log); when it acts on none that can be found, the mode of its session's run,
//! `$LEADHAND_RUN_DIR`'s, else of the run `$LEADHAND_RUN_ID` gives the ID of. In a run launched
//! unguarded the CLI acts as 0.3.0's did too, but for `acknowledge`, the operator's alone
//! (D27), which is refused inside any run. A call whose `$LEADHAND_RUN_DIR` is another folder
//! than the run it acts on is refused, naming both, when either is guarded. A call with no run
//! to judge is taken for one of an unguarded run's, unless it carries a token, which only a
//! guarded run's hook gives. In a guarded run:
//!
//! - `guard` and `version` go on, as they do anywhere;
//! - `run`, `start` and `launch-line` are refused;
//! - `dispatch-runner` goes on once its worker folder's `spawn.json` names it (`spawn_proof`),
//!   which only the `dispatch` that started it writes;
//! - every other command needs the token the run guard's hook gave it, as the last of its
//!   arguments, for exactly the rest of them: the session must be the one the launcher of the
//!   run it acts on recorded, and the stamp the token names, in that run's `guard/`, is taken,
//!   once (`guard::stamp::take`).
//!
//! A run whose mode can't be told, an event log that can't be read say, refuses the call: a
//! guard never fails open. The token goes no further than the take: no command, log line or
//! message is given it.

use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::process::getpid;
use serde::de::IgnoredAny;
use serde_json::Value;
use serde_json::value::RawValue;

use super::Caller;
use crate::error::{Error, Result};
use crate::guard::stamp::{self, Stamp};
use crate::launch::history::{self, GuardMode};
use crate::paths::shown;
use crate::procs::{self, Presence, ProcId};
use crate::state::{RunPaths, run_paths};
use crate::wire::{PyMap, PyStr};

/// The refusal of a call the run guard's hook did not approve.
pub const NOT_APPROVED: &str = "refused: the run guard did not approve this call";

/// Why a call the hook approved may still be refused, as the refusal lists it.
const LIKELY: &str = "likely because the run wasn't started with the leadhand launch command, \
                      the command isn't the one the guard approved, or it ran more than a \
                      minute after the guard approved it";

/// How long a runner in a guarded run waits for its worker folder's `spawn.json` to name it.
pub const SPAWN_PROOF_WAIT: Duration = Duration::from_secs(10);

/// How often a runner looks at `spawn.json` while it waits.
const SPAWN_PROOF_LOOK: Duration = Duration::from_millis(50);

/// The variables that put a call inside a run: the run's folder and ID, which a launch gives
/// its session, and a Codex dispatch's tag.
const MEMBERSHIP_VARS: [&str; 3] = [
    "LEADHAND_RUN_DIR",
    "LEADHAND_RUN_ID",
    crate::dispatch::env::TAG_VAR,
];

/// Whether a call comes from inside a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Membership {
    /// The operator's: the CLI acts as 0.3.0's did.
    Outside,
    /// A call of a run's session, a runner or a worker, or of what they started.
    Inside,
    /// Counted inside because what would tell can't be read, for the reason given: the call
    /// may be the operator's.
    Untold(String),
}

/// What a command is, to the caller check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind<'a> {
    /// `version` and `guard`, which go on anywhere: nothing is checked.
    Anywhere,
    /// `check` and `route`, which read and change no run: not checked.
    NoRun,
    /// `acknowledge`, the operator's alone (D27): refused inside any run.
    Operator,
    /// `run`, `start` and `launch-line`, by name, with the repository `start` creates its run
    /// in (`engine::start::start_target`): refused inside a guarded run.
    Never(&'static str, Option<&'a Path>),
    /// `dispatch-runner`, with its worker folder when it names one (`dispatch::caller::
    /// worker_run`): in a guarded run, it goes on once the folder's `spawn.json` names it.
    Runner(Option<&'a Path>),
    /// Every other command: in a guarded run, it needs its token.
    Stamped,
}

/// What the caller check lets a command do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pass {
    /// What 0.3.0 did: the check that the session is the recorded one (`recorded_caller`),
    /// then the command.
    AsBefore,
    /// The command at once: its session is the recorded one, and its call's stamp is taken.
    Approved(Approved),
}

/// A call the run guard approved, as its stamp was taken: the launch the launcher recorded,
/// and the call's session. Only such a `next` issues and judges a launch's probe (design C).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Approved {
    pub launch: String,
    pub session_id: String,
}

/// Whether a call is inside a run (spec 1.6): it is when `env` has `LEADHAND_RUN_DIR`,
/// `LEADHAND_RUN_ID` or `LEADHAND_DISPATCH_TAG` set, to anything, empty included; or when an
/// ancestor of the process `me` is, by pid and start time, a process `run` recorded: its
/// supervisor (`holder.json`), a runner (a worker folder's `spawn.json` or `runner.json`) or a
/// runner's Codex (`runner.json`). A record that can't be read, or a process table that
/// can't tell, counts the call inside (`Untold`): a call of a run's is never taken for the
/// operator's on what can't be read. With no run to look at, only the environment counts.
pub fn membership(
    env: &dyn Fn(&str) -> Option<OsString>,
    me: i32,
    run: Option<&RunPaths>,
) -> Membership {
    if MEMBERSHIP_VARS.iter().any(|name| env(name).is_some()) {
        return Membership::Inside;
    }
    match run.map(|run| below(&mut Chain::of(me), run)) {
        None | Some(Ok(false)) => Membership::Outside,
        Some(Ok(true)) => Membership::Inside,
        Some(Err(why)) => Membership::Untold(why),
    }
}

/// The ancestors of a process, read from the process table once, when first asked for.
struct Chain {
    me: i32,
    read: Option<Option<Vec<i32>>>,
}

impl Chain {
    fn of(me: i32) -> Chain {
        Chain { me, read: None }
    }

    /// `procs::ancestors`: `None` when the table can't be read.
    fn read(&mut self) -> Option<&[i32]> {
        let me = self.me;
        self.read
            .get_or_insert_with(|| procs::ancestors(me))
            .as_deref()
    }
}

/// Whether one of the ancestors in `chain` is a live process `run` recorded; why not, when
/// that can't be told.
fn below(chain: &mut Chain, run: &RunPaths) -> std::result::Result<bool, String> {
    let records = recorded(run)?;
    if records.is_empty() {
        return Ok(false);
    }
    let chain = chain.read().ok_or("the process table can't be read")?;
    for (file, pid, start) in records {
        if !chain.contains(&pid) {
            continue;
        }
        match (procs::presence(Some(pid), start.as_deref()), start) {
            (Presence::Alive, _) => return Ok(true),
            (Presence::Unknown, _) => {
                return Err(format!(
                    "the process table can't tell whether pid {pid}, which {} names, is still \
                     running",
                    shown(&file).display()
                ));
            }
            // An ancestor whose record has no start time can't be told from another process
            // that has its pid now.
            (Presence::Gone, None) => {
                return Err(format!(
                    "{} names pid {pid}, one of this call's ancestors, with no start time",
                    shown(&file).display()
                ));
            }
            (Presence::Gone, Some(_)) => {}
        }
    }
    Ok(false)
}

/// A process a run recorded: the record that names it, its pid, and its start time (`None`
/// where the record has none).
type Recorded = (PathBuf, i32, Option<String>);

/// The processes the run recorded as its own: its supervisor, and each worker folder's runner
/// and that runner's Codex. Why not, when a record that is there can't be read.
fn recorded(run: &RunPaths) -> std::result::Result<Vec<Recorded>, String> {
    let mut found = Vec::new();
    if let Some(holder) = record_in(&run.holder)? {
        found.extend(proc_in(
            &run.holder,
            &holder,
            "supervisor_pid",
            "supervisor_start",
        )?);
    }
    let workers = match std::fs::read_dir(&run.workers_dir) {
        Ok(workers) => workers,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(found),
        Err(_) => return Err(unreadable(&run.workers_dir)),
    };
    for worker in workers {
        let wd = worker.map_err(|_| unreadable(&run.workers_dir))?.path();
        let spawn = wd.join(crate::dispatch::own::SPAWN);
        if let Some(record) = record_in(&spawn)? {
            found.extend(proc_in(&spawn, &record, "pid", "start")?);
        }
        let runner = wd.join(crate::dispatch::RUNNER);
        if let Some(record) = record_in(&runner)? {
            for key in ["runner", "codex"] {
                match record.get(key) {
                    None | Some(Value::Null) => {}
                    Some(Value::Object(p)) => found.extend(proc_in(&runner, p, "pid", "start")?),
                    Some(_) => return Err(unreadable(&runner)),
                }
            }
        }
    }
    Ok(found)
}

/// Why a record can't be told: `path` can't be read.
fn unreadable(path: &Path) -> String {
    format!("{} can't be read", shown(path).display())
}

/// `json_record`, with why when the record can't be read.
fn record_in(path: &Path) -> std::result::Result<Option<serde_json::Map<String, Value>>, String> {
    json_record(path).ok_or_else(|| unreadable(path))
}

/// `proc_of` of `record`, read from `file`, with why when it can't be read.
fn proc_in(
    file: &Path,
    record: &serde_json::Map<String, Value>,
    pid: &str,
    start: &str,
) -> std::result::Result<Option<Recorded>, String> {
    let named = proc_of(record, pid, start).ok_or_else(|| unreadable(file))?;
    Ok(named.map(|(pid, start)| (file.to_path_buf(), pid, start)))
}

/// The JSON object in `path`: `Some(None)` when there is no such file, `None` when it can't be
/// read or isn't an object.
fn json_record(path: &Path) -> Option<Option<serde_json::Map<String, Value>>> {
    match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(Value::Object(map)) => Some(Some(map)),
            _ => None,
        },
        Err(e) if e.kind() == ErrorKind::NotFound => Some(None),
        Err(_) => None,
    }
}

/// The process `record` names at `pid` and `start`: `Some(None)` when it names none (no pid,
/// or a null one), `None` when what it holds there isn't a pid and a start time. An empty
/// start time is none, as `procs::presence` reads it. The one reader of the records that name
/// a run's processes: `membership`'s and a runner's proof (`names`).
fn proc_of(
    record: &serde_json::Map<String, Value>,
    pid: &str,
    start: &str,
) -> Option<Option<(i32, Option<String>)>> {
    let pid = match record.get(pid) {
        None | Some(Value::Null) => return Some(None),
        Some(pid) => i32::try_from(pid.as_i64()?).ok()?,
    };
    let start = match record.get(start) {
        None | Some(Value::Null) => None,
        Some(Value::String(start)) => Some(start.clone()).filter(|start| !start.is_empty()),
        Some(_) => return None,
    };
    Some(Some((pid, start)))
}

/// The caller check of a command of the kind `kind`, acting on the run in `run` (`None` when
/// it acts on none that can be found), run as `argv`, with `token` its `--guard-token`, from
/// the caller `caller` (`super::resolve_caller`): what it may do, or its refusal.
pub fn check(
    kind: Kind,
    run: Option<&Path>,
    argv: &[OsString],
    token: Option<&OsStr>,
    caller: &Result<Caller>,
) -> Result<Pass> {
    if matches!(kind, Kind::Anywhere | Kind::NoRun) {
        return Ok(Pass::AsBefore);
    }
    // The run, at the folder `cli::run` resolved it to once (D-I1), which the command acts
    // on too: what is said of it spells it as named (`shown`).
    let reached = run.map(crate::paths::reached);
    let run = reached.as_deref();
    let session = caller
        .as_ref()
        .ok()
        .and_then(|c| c.run_dir.as_deref())
        .map(crate::paths::reached);
    let meta = match run {
        Some(run) => meta_of(run)?,
        None => None,
    };
    let runs = found_runs(kind, run, meta.as_ref(), session.as_deref())?;
    if let (Some(run), Some(meta)) = (run, &meta) {
        decoy(run, meta, &runs)?;
    }
    let by_vars = MEMBERSHIP_VARS
        .iter()
        .any(|name| std::env::var_os(name).is_some());
    let mut chain = Chain::of(getpid().as_raw_pid());
    let mut inside: Vec<(&Path, Option<String>)> = Vec::new();
    for found in &runs.all {
        match below(&mut chain, &run_paths(&found.dir)) {
            Ok(false) => {}
            Ok(true) => inside.push((&found.dir, None)),
            Err(why) => inside.push((&found.dir, Some(why))),
        }
    }
    // Inside a guarded run by its ancestry, a call may act on that run alone: on no other,
    // nor create one. One counted inside on what can't be read is told why.
    for (dir, why) in &inside {
        let told = |e: Error| why.as_ref().map_or(e, |why| counted(dir, why));
        if mode_of(dir).map_err(|e| told(cannot_tell(&e.message)))? == GuardMode::Off {
            continue;
        }
        match kind {
            Kind::Never(name, _) => return Err(told(inside_a_run(name))),
            Kind::Operator => return Err(told(inside_a_run("acknowledge"))),
            _ if !run.is_some_and(|run| same_folder(run, dir)) => {
                return Err(told(another_run(dir, run)));
            }
            _ => {}
        }
    }
    if !by_vars && inside.is_empty() {
        return Ok(Pass::AsBefore);
    }
    let judged = judge(kind, run, argv, token, caller);
    // Counted inside only on what can't be read, the call may be the operator's: its refusal
    // says why it was counted inside, and nothing of the guard's.
    let untold = inside
        .iter()
        .find_map(|(dir, why)| Some((dir, why.as_ref()?)));
    match untold {
        Some((dir, why)) if !by_vars && inside.iter().all(|(_, why)| why.is_some()) => {
            judged.map_err(|_| counted(dir, why))
        }
        _ => judged,
    }
}

/// The refusal of a call counted inside the run in `dir` because of `why`.
fn counted(dir: &Path, why: &str) -> Error {
    Error::msg(format!(
        "refused: this call was counted inside the run {} because {why}",
        shown(dir).display()
    ))
}

/// The refusal of a call inside the guarded run in `dir` that acts on `run`, another run, or
/// on none that can be found.
fn another_run(dir: &Path, run: Option<&Path>) -> Error {
    Error::msg(match run {
        Some(run) => format!(
            "refused: this call is inside the guarded run {} and acts on another run, {}",
            shown(dir).display(),
            shown(run).display()
        ),
        None => format!(
            "refused: this call is inside the guarded run {} and acts on no run that can be \
             found",
            shown(dir).display()
        ),
    })
}

/// What a folder's `run.json` says of its run, read as `engine::cards::Run::load` reads it:
/// its ID, its repository and its workspace, each where it is there and of its kind.
#[derive(Default)]
struct Meta {
    run_id: Option<String>,
    repo: Option<PathBuf>,
    workspace: Option<PathBuf>,
}

/// The `run.json` of the folder `dir`, as `Meta`: `None` when there is none, or it isn't a
/// JSON object, which the command refuses itself; the error reading it gives when it can't be
/// read.
fn meta_of(dir: &Path) -> Result<Option<Meta>> {
    let path = run_paths(dir).run_json;
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(e) => return Err(Error::io(&path, e)),
    };
    let read = String::from_utf8(bytes).ok();
    let Some(meta) = read.and_then(|text| serde_json::from_str::<PyMap<Box<RawValue>>>(&text).ok())
    else {
        return Ok(None);
    };
    let path_of = |key: &str| {
        let text = crate::dispatch::field::<PyStr>(&meta, key)?;
        Some(PathBuf::from(text.to_os().ok()?))
    };
    Ok(Some(Meta {
        run_id: crate::dispatch::field(&meta, "run_id"),
        repo: path_of("repo"),
        workspace: path_of("workspace"),
    }))
}

/// A run a call can find: its folder, as found, its device and inode, and the ID and the
/// workspace its `run.json` records.
struct Found {
    dir: PathBuf,
    key: Option<(u64, u64)>,
    run_id: Option<String>,
    workspace: Option<PathBuf>,
}

/// The runs a call can find, each once by device and inode; `home`, those of the repository
/// holding the workspace that the `run.json` of the run it acts on names.
#[derive(Default)]
struct Runs {
    all: Vec<Found>,
    home: Vec<(u64, u64)>,
}

impl Runs {
    fn add(&mut self, found: Vec<Found>) {
        for found in found {
            if found.key.is_none() || self.all.iter().all(|f| f.key != found.key) {
                self.all.push(found);
            }
        }
    }
}

/// The runs a call of the kind `kind` that acts on the run in `run` (whose `run.json` says
/// `meta`), with its session's run in `session`, can find: that run itself, then
/// - the runs of its repository and of its session's run's repository, found with the run's
///   own configuration (`config::load_run_config`: its snapshot, else the live files), as its
///   own commands find it, else with the repository's live files, and none when neither can be
///   loaded: the error when the runs can't be read;
/// - the runs of the repository its working folder is in, of the one `start` creates its run
///   in, and of the one holding the workspace the run's `run.json` names, each found with no
///   Git (`runsel::repo_by_walk`) and by its live files: none from where those can't be loaded
///   or the runs can't be read, as a repository with no snapshot gives the operator's calls.
fn found_runs(
    kind: Kind,
    run: Option<&Path>,
    meta: Option<&Meta>,
    session: Option<&Path>,
) -> Result<Runs> {
    let mut runs = Runs::default();
    if let Some(run) = run {
        runs.add(vec![Found {
            dir: run.to_path_buf(),
            key: key_of(run),
            run_id: meta.and_then(|m| m.run_id.clone()),
            workspace: meta.and_then(|m| m.workspace.clone()),
        }]);
        if let Some(meta) = meta {
            runs.add(runs_of_run(run, meta)?);
        }
    }
    if let Some(session) = session
        && let Some(meta) = meta_of(session)?
    {
        runs.add(runs_of_run(session, &meta)?);
    }
    let cwd = std::env::current_dir().ok();
    if let Some(top) = cwd.as_deref().and_then(crate::runsel::repo_by_walk) {
        runs.add(runs_of_repo(&top));
    }
    if let Kind::Never(_, Some(top)) = kind {
        runs.add(runs_of_repo(top));
    }
    let workspace = meta.and_then(|m| m.workspace.as_deref());
    if let Some(top) = workspace
        .filter(|ws| ws.is_absolute())
        .and_then(crate::runsel::repo_by_walk)
    {
        let home = runs_of_repo(&top);
        runs.home = home.iter().filter_map(|f| f.key).collect();
        runs.add(home);
    }
    Ok(runs)
}

/// The runs of the repository of the run in `dir`, whose `run.json` says `meta`, found with
/// that run's configuration (`config::load_run_config`: its snapshot, else the live files).
/// A configuration that can't be loaded is not the check's to refuse, as `status`, `pause`
/// and `cancel` go on without it: the repository's live files then, and none when those can't
/// be loaded either. The error when the runs can't be read. None when `run.json` names no
/// repository.
fn runs_of_run(dir: &Path, meta: &Meta) -> Result<Vec<Found>> {
    let Some(repo) = &meta.repo else {
        return Ok(Vec::new());
    };
    let runs = match crate::config::load_run_config(dir, repo) {
        Ok(config) => crate::config::docs_dir_for(&config, repo).join("runs"),
        Err(_) => match crate::runsel::runs_dir(repo) {
            Ok(runs) => runs,
            Err(_) => return Ok(Vec::new()),
        },
    };
    listed(&runs)
}

/// The runs of the repository whose main working tree is `top`, found with its live files:
/// none when they can't be loaded, or the runs can't be read.
fn runs_of_repo(top: &Path) -> Vec<Found> {
    crate::runsel::runs_dir(top)
        .and_then(|runs| listed(&runs))
        .unwrap_or_default()
}

/// The runs under the runs folder `runs` (`runsel::runs_in`), as `Found`.
fn listed(runs: &Path) -> Result<Vec<Found>> {
    let runs = crate::runsel::runs_in(runs)?;
    Ok(runs
        .into_iter()
        .map(|(dir, meta)| {
            let meta = meta.unwrap_or_default();
            let workspace = meta.workspace.flatten();
            Found {
                key: key_of(&dir),
                run_id: meta.run_id,
                workspace: workspace.and_then(|ws| Some(PathBuf::from(ws.to_os().ok()?))),
                dir,
            }
        })
        .collect())
}

/// A folder named as a run is judged as the run its `run.json` says it is (spec 1.6): the
/// call is refused, naming both folders, when a run found at another folder has the run ID it
/// holds, or records the workspace it names, compared by device and inode, while the folder
/// is none of the runs of the repository holding that workspace. Of two runs of one worktree
/// under `docs_dir` (`runsel`'s rule 5), neither is refused.
fn decoy(run: &Path, meta: &Meta, runs: &Runs) -> Result<()> {
    let me = key_of(run);
    let others: Vec<&Found> = runs
        .all
        .iter()
        .filter(|f| f.key.is_some() && f.key != me)
        .collect();
    if let Some(id) = meta
        .run_id
        .as_deref()
        .filter(|id| crate::runsel::is_run_id(id))
        && let Some(found) = others.iter().find(|f| f.run_id.as_deref() == Some(id))
    {
        return Err(Error::msg(format!(
            "refused: {} is not the run at {}, but its run.json has that run's ID, {id}",
            shown(run).display(),
            shown(&found.dir).display()
        )));
    }
    let at_home = me.is_some_and(|me| runs.home.contains(&me));
    if let Some(ws) = meta.workspace.as_deref().filter(|ws| ws.is_absolute())
        && !at_home
        && let Some(ws_key) = key_of(ws)
        && let Some(found) = others
            .iter()
            .find(|f| f.workspace.as_deref().and_then(key_of) == Some(ws_key))
    {
        return Err(Error::msg(format!(
            "refused: {} is not the run at {}, but its run.json names that run's workspace, {}",
            shown(run).display(),
            shown(&found.dir).display(),
            ws.display()
        )));
    }
    Ok(())
}

/// `check` of a call inside a run.
fn judge(
    kind: Kind,
    run: Option<&Path>,
    argv: &[OsString],
    token: Option<&OsStr>,
    caller: &Result<Caller>,
) -> Result<Pass> {
    if kind == Kind::Operator {
        return Err(inside_a_run("acknowledge"));
    }
    // A cleared run anchor is refused as 0.3.0 refused it, but by a runner, whose own check
    // refuses it in its own words.
    let session = match caller {
        Ok(caller) => caller
            .run_dir
            .as_deref()
            .map(|dir| crate::paths::reached(dir).into_owned()),
        Err(_) if matches!(kind, Kind::Runner(_)) => None,
        Err(e) => return Err(e.clone()),
    };
    // A call that acts on no run that can be found, and has no session's run, is of the run
    // with its `$LEADHAND_RUN_ID` (a Codex shell's carries no `$LEADHAND_RUN_DIR`).
    let own = match (run, &session) {
        (None, None) => run_of_id()?,
        _ => None,
    };
    let Some((judged, mode)) = guarded(session.as_deref(), run.or(own.as_deref()))? else {
        // Only the run guard's hook gives a token, and only in a guarded run: a call that
        // carries one is refused, and any other is taken for one of an unguarded run's.
        if token.is_some() {
            return Err(Error::msg(NO_RUN_FOUND));
        }
        return Ok(Pass::AsBefore);
    };
    if mode == GuardMode::Off {
        return Ok(Pass::AsBefore);
    }
    match kind {
        Kind::Never(name, _) => Err(inside_a_run(name)),
        Kind::Runner(worker) => {
            // A runner given no worker folder refuses itself.
            if let Some(worker) = worker {
                spawn_proof(worker)?;
            }
            Ok(Pass::AsBefore)
        }
        _ => approved(argv, token, &run_paths(&judged)).map(Pass::Approved),
    }
}

/// The refusal of `name`, a command no run's call may make.
fn inside_a_run(name: &str) -> Error {
    Error::msg(format!("refused: {name} cannot run inside a run"))
}

/// The refusal of a call that carries a token from the run guard, but acts on no run, has no
/// session's run, and whose `$LEADHAND_RUN_ID` names no run that can be found.
const NO_RUN_FOUND: &str = "refused: this call carries a token from the run guard, but no run \
                            it could be for can be found: neither its arguments nor \
                            $LEADHAND_RUN_DIR name one, and no run found from where it runs \
                            has its $LEADHAND_RUN_ID";

/// The run with the ID `$LEADHAND_RUN_ID` gives among the runs found from the working folder
/// (`runsel::run_with_id`), if there is one. The error reading that folder when it can't be
/// read, and a refusal naming why when the runs can't be looked for there or more than one
/// has the ID: either refuses the call, never taken for finding none.
fn run_of_id() -> Result<Option<PathBuf>> {
    let Ok(id) = std::env::var("LEADHAND_RUN_ID") else {
        return Ok(None);
    };
    let cwd = std::env::current_dir().map_err(|e| Error::io(Path::new("."), e))?;
    crate::runsel::run_with_id(&id, &cwd).map_err(|e| {
        Error::msg(format!(
            "refused: the run with this call's $LEADHAND_RUN_ID can't be told: {}",
            e.message
        ))
    })
}

/// The refusal of a call whose run's mode can't be told, for `why`.
fn cannot_tell(why: &str) -> Error {
    Error::msg(format!(
        "refused: whether this call's run is guarded can't be told: {why}"
    ))
}

/// The run a call inside a run is judged by, and its mode: the run in `run`, the one the call
/// acts on; else the session's, in `session` (`$LEADHAND_RUN_DIR`); `None` when there is
/// neither. A call whose session's run is another folder than the one it acts on is refused,
/// naming both, when either is guarded: the session it must be, its launch and the stamp it
/// takes are the run's it acts on. A refusal when a mode can't be told.
fn guarded(session: Option<&Path>, run: Option<&Path>) -> Result<Option<(PathBuf, GuardMode)>> {
    let mode = |dir: &Path| mode_of(dir).map_err(|e| cannot_tell(&e.message));
    let judged = match (run, session) {
        (Some(run), Some(session)) if !same_folder(run, session) => {
            if mode(run)? == GuardMode::On || mode(session)? == GuardMode::On {
                return Err(Error::msg(format!(
                    "refused: {} is not this session's run ($LEADHAND_RUN_DIR is {})",
                    shown(run).display(),
                    shown(session).display()
                )));
            }
            return Ok(Some((run.to_path_buf(), GuardMode::Off)));
        }
        (Some(run), _) | (None, Some(run)) => run,
        (None, None) => return Ok(None),
    };
    Ok(Some((judged.to_path_buf(), mode(judged)?)))
}

/// Whether `a` and `b` are the same folder, by device and inode, links followed: not when
/// either can't be read.
fn same_folder(a: &Path, b: &Path) -> bool {
    matches!((key_of(a), key_of(b)), (Some(a), Some(b)) if a == b)
}

/// The device and inode of `path`, links followed; `None` when it can't be read.
fn key_of(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// The mode of the run in `dir` (`history::run_mode`), from its event log read whole without
/// the state lock, which another of the run's commands may hold while this call runs, and
/// parsed as `store::read_jsonl` parses it (`store::parse_jsonl`): a line still being appended
/// is not yet whole, and is left out. A run with no log has had no launch, and is `Off`. An
/// error when the log can't be read.
fn mode_of(dir: &Path) -> Result<GuardMode> {
    let paths = run_paths(dir);
    let bytes = match std::fs::read(&paths.events) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(GuardMode::Off),
        Err(e) => return Err(Error::io(&paths.events, e)),
    };
    let lines: Vec<(IgnoredAny, _)> = crate::store::parse_jsonl(&bytes, &paths.events)?;
    let events = lines
        .into_iter()
        .map(|(_, raw)| Ok(crate::state::events::decode_event(raw)?.0))
        .collect::<Result<Vec<_>>>()?;
    Ok(history::run_mode(&events))
}

/// Waits up to `SPAWN_PROOF_WAIT` for the worker folder's `spawn.json` to name this process,
/// by pid and start time, as the `dispatch` that started it records it; the refusal when it
/// doesn't by then.
fn spawn_proof(worker_dir: &Path) -> Result<()> {
    let me = procs::identify(getpid().as_raw_pid()).ok_or_else(|| {
        Error::msg("refused: this runner's start time can't be read, so nothing can show that a dispatch started it")
    })?;
    let file = worker_dir.join(crate::dispatch::own::SPAWN);
    let deadline = Instant::now() + SPAWN_PROOF_WAIT;
    loop {
        if names(&file, &me) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(Error::msg(format!(
                "refused: no dispatch started this runner: {} doesn't name it (pid {}, started \
                 {}) after {} s",
                shown(&file).display(),
                me.pid,
                me.start,
                SPAWN_PROOF_WAIT.as_secs()
            )));
        }
        std::thread::sleep(SPAWN_PROOF_LOOK);
    }
}

/// Whether the `spawn.json` at `file` names the process `me`, read as `membership` reads it.
fn names(file: &Path, me: &ProcId) -> bool {
    let Some(Some(spawn)) = json_record(file) else {
        return false;
    };
    let named = proc_of(&spawn, "pid", "start");
    named == Some(Some((me.pid, Some(me.start.clone()))))
}

/// Whether the call `argv`, with the token `token`, is one the run guard's hook approved for
/// the session of the run at `run`: its token is the last of its arguments, after
/// `--guard-token`, the session is the one the launcher recorded, and the stamp the token
/// names is for this run, launch, session and the rest of the arguments, and is taken now.
fn approved(argv: &[OsString], token: Option<&OsStr>, run: &RunPaths) -> Result<Approved> {
    let refused = |why: &str| Error::msg(format!("{NOT_APPROVED} ({why}), {LIKELY}"));
    let Some(token) = token else {
        return Err(refused("it carries no token from the guard"));
    };
    let (words, last) = argv.split_at(argv.len().saturating_sub(2));
    let flag = OsStr::new(crate::guard::rules::TOKEN_FLAG);
    if last != [flag, token] {
        return Err(refused("its token isn't the last of its arguments"));
    }
    let token = token
        .to_str()
        .ok_or_else(|| refused("its token isn't one the guard gives"))?;
    let argv: Vec<String> = words
        .iter()
        .map(|word| word.to_str().map(str::to_string))
        .collect::<Option<_>>()
        .ok_or_else(|| refused("an argument isn't text the guard could have approved"))?;
    let launch = crate::launch::lock::recorded_session(run, getpid().as_raw_pid())?;
    let run_id = crate::state::read_run_meta(run)
        .ok()
        .and_then(|meta| meta.run_id)
        .ok_or_else(|| refused("its run's ID can't be read"))?;
    let session_id = std::env::var("CLAUDE_CODE_SESSION_ID")
        .ok()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| refused("it carries no session ID"))?;
    let now = crate::engine::protocol::now();
    let mine = Stamp {
        tool_use_id: String::new(),
        run_id,
        launch,
        session_id,
        argv,
        at: now,
    };
    stamp::take(run, token, &mine, now).map_err(|e| refused(&e.message))?;
    Ok(Approved {
        launch: mine.launch,
        session_id: mine.session_id,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::{Child, Stdio};

    use super::*;

    fn no_env(_: &str) -> Option<OsString> {
        None
    }

    /// `sleep 30`, a child of this test process: a call this process is an ancestor of.
    struct Kid(Child);

    impl Kid {
        fn new() -> Kid {
            let child = std::process::Command::new("sleep")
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

    /// A run folder with an empty `workers/`.
    fn run_dir() -> (tempfile::TempDir, RunPaths) {
        let tmp = tempfile::Builder::new()
            .prefix("lh caller ")
            .tempdir()
            .unwrap();
        let paths = run_paths(tmp.path());
        fs::create_dir(&paths.workers_dir).unwrap();
        (tmp, paths)
    }

    fn write(path: &Path, value: &Value) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
    }

    #[test]
    fn a_call_carrying_any_of_the_runs_variables_is_inside_whatever_its_value() {
        let me = getpid().as_raw_pid();
        assert_eq!(membership(&no_env, me, None), Membership::Outside);
        for name in MEMBERSHIP_VARS {
            for value in ["", " ", "/some/run"] {
                let env = |n: &str| (n == name).then(|| OsString::from(value));
                assert_eq!(
                    membership(&env, me, None),
                    Membership::Inside,
                    "{name}={value:?}"
                );
            }
        }
        // Another variable of leadhand's puts no call inside a run.
        let env = |n: &str| (n == "LEADHAND_CLI").then(|| OsString::from("/x/leadhand"));
        assert_eq!(membership(&env, me, None), Membership::Outside);
    }

    #[test]
    fn a_call_below_a_live_process_the_run_records_is_inside() {
        let me = procs::identify(getpid().as_raw_pid()).unwrap();
        let kid = Kid::new();
        let (_tmp, paths) = run_dir();
        let inside = |paths: &RunPaths| membership(&no_env, kid.pid(), Some(paths));
        assert_eq!(inside(&paths), Membership::Outside);
        let this = serde_json::json!({"pid": me.pid, "start": me.start, "pgid": me.pid});
        let reused = serde_json::json!({"pid": me.pid, "start": "1.000001"});
        // The supervisor holder.json names.
        let holder = |pid: &Value, start: &Value| serde_json::json!({"run_id": "r", "supervisor_pid": pid, "supervisor_start": start});
        write(&paths.holder, &holder(&this["pid"], &this["start"]));
        assert_eq!(inside(&paths), Membership::Inside);
        // Its pid with another start time is another process: no ancestor of the call.
        write(&paths.holder, &holder(&reused["pid"], &reused["start"]));
        assert_eq!(inside(&paths), Membership::Outside);
        // Its pid with no start time can't be told from another process.
        write(&paths.holder, &holder(&this["pid"], &Value::Null));
        let no_start = format!(
            "{} names pid {}, one of this call's ancestors, with no start time",
            paths.holder.display(),
            me.pid
        );
        assert_eq!(inside(&paths), Membership::Untold(no_start));
        // Nor can a record that can't be read.
        fs::write(&paths.holder, "{\"supervisor_pid\": ").unwrap();
        let unreadable = format!("{} can't be read", paths.holder.display());
        assert_eq!(inside(&paths), Membership::Untold(unreadable));
        fs::remove_file(&paths.holder).unwrap();
        // A runner `dispatch` spawned, a runner, and a runner's Codex.
        let wd = paths.workers_dir.join("c1-a1-implement-1");
        write(&wd.join("spawn.json"), &this);
        assert_eq!(inside(&paths), Membership::Inside);
        write(&wd.join("spawn.json"), &reused);
        assert_eq!(inside(&paths), Membership::Outside);
        for key in ["runner", "codex"] {
            let mut runner = serde_json::json!({"runner": reused, "codex": null});
            runner[key] = this.clone();
            write(&wd.join("runner.json"), &runner);
            assert_eq!(inside(&paths), Membership::Inside, "{key}");
        }
        write(
            &wd.join("runner.json"),
            &serde_json::json!({"runner": reused}),
        );
        assert_eq!(inside(&paths), Membership::Outside);
        // The process a run records is no ancestor of its own.
        write(&wd.join("spawn.json"), &this);
        assert_eq!(
            membership(&no_env, me.pid, Some(&paths)),
            Membership::Outside
        );
    }

    #[test]
    fn a_runs_mode_is_its_logs_and_a_log_that_cant_be_read_tells_none() {
        let (_tmp, paths) = run_dir();
        let dir = paths.root.clone();
        // No log: never launched.
        assert_eq!(mode_of(&dir).unwrap(), GuardMode::Off);
        let on = r#"{"seq":1,"ts":"t","kind":"launched","run_id":"r","launch":"n1","guard":"on"}"#;
        let off =
            r#"{"seq":2,"ts":"t","kind":"launched","run_id":"r","launch":"n2","guard":"off"}"#;
        fs::write(&paths.events, format!("{on}\n")).unwrap();
        assert_eq!(mode_of(&dir).unwrap(), GuardMode::On);
        // A line still being written is left out.
        fs::write(&paths.events, format!("{on}\n{}", &off[..20])).unwrap();
        assert_eq!(mode_of(&dir).unwrap(), GuardMode::On);
        fs::write(&paths.events, format!("{on}\n\n{off}\n")).unwrap();
        assert_eq!(mode_of(&dir).unwrap(), GuardMode::Off);
        fs::write(&paths.events, format!("{}\n{on}\n", &off[..20])).unwrap();
        assert!(mode_of(&dir).is_err());
        fs::remove_file(&paths.events).unwrap();
        fs::create_dir(&paths.events).unwrap();
        assert!(mode_of(&dir).is_err());
        // Inside a run, the run a call acts on is judged, else its session's: a session's run
        // that is another folder is refused when either is guarded, and one that can't be
        // told refuses.
        let (_other_tmp, other) = run_dir();
        fs::write(&other.events, format!("{on}\n")).unwrap();
        let session_on = Some((other.root.clone(), GuardMode::On));
        assert_eq!(guarded(Some(&other.root), None).unwrap(), session_on);
        let (_off_tmp, unguarded) = run_dir();
        fs::write(&unguarded.events, format!("{off}\n")).unwrap();
        let both = guarded(Some(&unguarded.root), Some(&other.root));
        assert_eq!(
            both.unwrap_err().message,
            not_the_sessions(&other, &unguarded)
        );
        let both = guarded(Some(&unguarded.root), Some(&unguarded.root));
        let off = Some((unguarded.root.clone(), GuardMode::Off));
        assert_eq!(both.unwrap(), off);
        assert!(guarded(Some(&unguarded.root), Some(&dir)).is_err());
        assert_eq!(guarded(None, None).unwrap(), None);
    }

    /// The refusal of a call acting on the run `run` from the session of the run `session`.
    fn not_the_sessions(run: &RunPaths, session: &RunPaths) -> String {
        format!(
            "refused: {} is not this session's run ($LEADHAND_RUN_DIR is {})",
            run.root.display(),
            session.root.display()
        )
    }

    #[test]
    fn a_call_is_judged_by_the_run_it_acts_on_and_its_session_must_be_that_runs() {
        let on = r#"{"seq":1,"ts":"t","kind":"launched","run_id":"r","launch":"n1","guard":"on"}"#;
        let off =
            r#"{"seq":1,"ts":"t","kind":"launched","run_id":"r","launch":"n1","guard":"off"}"#;
        let (_g, guarded_run) = run_dir();
        fs::write(&guarded_run.events, format!("{on}\n")).unwrap();
        let (_u, unguarded) = run_dir();
        fs::write(&unguarded.events, format!("{off}\n")).unwrap();
        let (spare, other_unguarded) = run_dir();
        // The run it acts on is judged, with no session or the run's own.
        let judged = Some((guarded_run.root.clone(), GuardMode::On));
        assert_eq!(guarded(None, Some(&guarded_run.root)).unwrap(), judged);
        let link = spare.path().join("link");
        std::os::unix::fs::symlink(&guarded_run.root, &link).unwrap();
        assert_eq!(
            guarded(Some(&link), Some(&guarded_run.root)).unwrap(),
            judged
        );
        // A guarded session's run acting on another, unguarded, run is refused too; two
        // unguarded runs are 0.3.0's.
        let both = guarded(Some(&guarded_run.root), Some(&unguarded.root));
        assert_eq!(
            both.unwrap_err().message,
            not_the_sessions(&unguarded, &guarded_run)
        );
        let both = guarded(Some(&other_unguarded.root), Some(&unguarded.root));
        assert_eq!(
            both.unwrap(),
            Some((unguarded.root.clone(), GuardMode::Off))
        );
        // A session's folder that isn't there is another folder.
        let gone = spare.path().join("gone");
        let both = guarded(Some(&gone), Some(&guarded_run.root));
        let want = format!(
            "refused: {} is not this session's run ($LEADHAND_RUN_DIR is {})",
            guarded_run.root.display(),
            gone.display()
        );
        assert_eq!(both.unwrap_err().message, want);
    }

    #[test]
    fn a_record_with_an_empty_start_time_has_none() {
        let me = procs::identify(getpid().as_raw_pid()).unwrap();
        let kid = Kid::new();
        let (_tmp, paths) = run_dir();
        let holder =
            serde_json::json!({"run_id": "r", "supervisor_pid": me.pid, "supervisor_start": ""});
        write(&paths.holder, &holder);
        let no_start = format!(
            "{} names pid {}, one of this call's ancestors, with no start time",
            paths.holder.display(),
            me.pid
        );
        let inside = membership(&no_env, kid.pid(), Some(&paths));
        assert_eq!(inside, Membership::Untold(no_start));
        // A runner is never proven by a record with no start time.
        let spawn = paths
            .workers_dir
            .join("c1-a1-implement-1")
            .join("spawn.json");
        write(
            &spawn,
            &serde_json::json!({"pid": me.pid, "start": "", "at": 1.0}),
        );
        assert!(!names(
            &spawn,
            &ProcId {
                pid: me.pid,
                start: String::new()
            }
        ));
    }

    #[test]
    fn a_runner_is_proven_by_a_spawn_json_that_names_it_by_pid_and_start() {
        let wd = tempfile::tempdir().unwrap();
        let file = wd.path().join(crate::dispatch::own::SPAWN);
        let me = procs::identify(getpid().as_raw_pid()).unwrap();
        assert!(!names(&file, &me));
        let spawned = |pid: i32, start: &str| {
            let record = serde_json::json!({"pid": pid, "start": start, "at": 1.0});
            fs::write(&file, record.to_string()).unwrap();
        };
        spawned(me.pid, &me.start);
        assert!(names(&file, &me));
        let at_once = Instant::now();
        assert!(spawn_proof(wd.path()).is_ok());
        assert!(at_once.elapsed() < SPAWN_PROOF_WAIT);
        spawned(me.pid, "0.000001");
        assert!(!names(&file, &me));
        spawned(me.pid + 1, &me.start);
        assert!(!names(&file, &me));
        fs::write(&file, "{\"pid\": ").unwrap();
        assert!(!names(&file, &me));
    }
}
