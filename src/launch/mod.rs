//! The launcher (the Python `launch` module): `leadhand run` owns a run and starts its Claude Code
//! supervisor; `leadhand launch-line` prints the command that does.
//!
//! Ownership before mutation. `run` takes the run lock first (`lock`: the flock on
//! `run.lock`, and `holder.json`) and changes nothing in the run directory until it has it.
//! Only a run started before 0.3.0, which neither `run` nor `launch-line` ever continues
//! (`runsel::older_run`, spec 1.9), is refused before the lock is taken.
//! A run whose latest outcome is complete, incomplete (cancelled included) or failed is
//! refused: only a blocked or unfinished run continues.
//!
//! A launch is guarded unless `--unguarded` asks for 0.3.0's launch (D1). The refusals 0.3.0
//! already makes come first, in both modes, each with its own fix (`LaunchRefusal::Both`'s
//! class); then a guarded launch's own (`LaunchRefusal::GuardOnly`), in this order (ruling 4):
//! the launch history (`history::admit_guarded`, D20); the platform, the Codex routes, what the
//! session can't be planned for (`plan_session`: the trusted list, the operator's carried
//! settings, the session's environment), Claude Code's version, the managed policy and the
//! login (`checks::before_launch`, spec 1.7); then what the composed settings can't be relied
//! on for (`settings::compose`: the operator's carried denials, the CLI's path). Before every
//! refusal has passed, a launch makes nothing and runs nothing but `claude --version` and
//! `claude auth status`. An unguarded launch makes the same checks and refuses none of them: it
//! records each a guarded launch would have refused, one it can't make included (ruling 5).
//! Only once it owns the run, and past every refusal, does a launch append `launched` (its
//! nonce, its mode and the refusals it passed), then `resumed` when the supervisor has worked
//! the run, both under one hold of the state lock; one that can't append them starts nothing.
//!
//! The supervisor, `claude` (`argv`: contract item 11), runs in the run's workspace with
//! `LEADHAND_RUN_ID`, `LEADHAND_RUN_DIR` and `LEADHAND_CLI` set. An unguarded launch gives it
//! 0.3.0's one-entry `--settings` overlay and prints the attended-use warning. A guarded one
//! (spec 1.2) gives it no settings source, no MCP server, the plugin by its folder (the one the
//! CLI sits in when `--plugin-dir` names none) and `<run>/guard/settings.json` (`settings`),
//! which it writes after `launched`, with `guard/policy-basis.json` beside it (what its check
//! verified the managed policy against, `checks::PolicyBasis`), once it has made the evidence
//! base worktree's folder and the launch's sandbox folders that file grants, and emptied
//! `guard/stamps/`; and it sets the operator's carried `env` and the guard's variables
//! (`guard_env`) for `claude`, then removes the signing sockets. Before `claude` starts it
//! writes and removes a marker of its own in the sandbox-only control (design C, D7): when it
//! can't, the run ends blocked (environment) through the engine's own end and wrap-up, and no
//! session starts. Then it writes the launch probe's files (`probe`), and while `claude` runs
//! it watches for the probe's call, to prove the sandbox folders by it (`probe::Watch`). The
//! launcher holds the lock for its own lifetime and passes its descriptor to nobody (spec
//! 1.10), and, as Python's `Popen(close_fds=True)`, nothing the launcher inherited reaches
//! `claude` or the keep-awake process beside it (`awake`). Once `claude` has started,
//! `holder.json` records it with this launch's nonce, which is what a command of its session
//! must find (`lock::recorded_session`): a `claude` that cannot be recorded is stopped and the
//! launch fails. SIGINT and SIGTERM are forwarded to it while it runs; the lock is released
//! once it has exited.
//!
//! In-place runs are refused (deliberate change 1): the checkout claim the Python takes for
//! one is gone, so a run whose workspace is the repository's checkout does not launch. Nor
//! does a run whose workspace folder fails the run worktree's identity check (S2-R54,
//! `git::workspace::workspace_refusal`).
//!
//! `run` and `launch-line` are commands a person types: the run is found as
//! `runsel::select_run` finds it, and named on standard error when it was not given as a path
//! (spec 1.9), and `launch-line` names the binary bare (`leadhand`) when the `leadhand` on PATH
//! is this same binary (spec, "Calls made in planning").

pub mod argv;
pub mod awake;
pub mod checks;
pub mod history;
pub mod lock;
pub mod probe;
pub mod settings;
pub mod trusted;

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus};

use rustix::io::Errno;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process, waitid};
use serde::Serialize;
use serde_json::value::RawValue;

use crate::cli::human;
use crate::dispatch::caller::py_str_of;
use crate::dispatch::field;
use crate::engine::cards::Run;
use crate::error::{EXIT_REFUSED, Error, Failure, Result};
use crate::git::workspace;
use crate::launch::trusted::{SessionEnv, Trusted};
use crate::pytext::{abspath, pure_path, py_isspace, real_path, which};
use crate::quiesce::coverage::{self, Mechanism, SandboxFolders};
use crate::runsel::{self, RunArg};
use crate::state::events::{Launched, Resumed};
use crate::state::{Event, RunPaths, append_event, read_events, run_paths};
use crate::sys::{self, Forwarding};
use crate::wire::{self, PyMap, PyStr};
use crate::{config, git, store, testing};

pub use history::GuardMode;

pub use argv::{
    LaunchArgs, PRINT_ARGS, SUPERVISOR_AGENT, cli_settings, first_message, launch_argv,
};
pub use lock::RunLock;

/// The supervisor's program, found on PATH.
const CLAUDE_BIN: &str = "claude";
/// The signals forwarded to the supervisor.
const FORWARDED_SIGNALS: [Signal; 2] = [Signal::INT, Signal::TERM];
/// The Python's in-place checkout claim (`launch.CHECKOUT_FD_ENV`), which no Rust launch
/// passes: every Python command drops an inherited one, so `claude` never sees it.
const CHECKOUT_FD_ENV: &str = "LEADHAND_CHECKOUT_FD";
/// The signing agents' sockets, which a guarded launch's `claude` never gets (spec 1.2, C37).
const SIGNING_SOCKETS: [&str; 2] = ["SSH_AUTH_SOCK", "GPG_AGENT_INFO"];
/// Git's commit and tag signing off, as `GIT_CONFIG_PARAMETERS` entries.
const SIGNING_OFF_PARAMETERS: &str = "'commit.gpgsign=false' 'tag.gpgsign=false'";

/// An unguarded launch's warning, around the CLI's path. At a handback with no mechanism
/// (`quiesce::coverage::Mechanism::None`), what the census attributes and what the tag sweep
/// finds in its one look is all that is stopped (`quiesce`'s `Stop::collect`), but for what
/// runs leadhand's own binary, taken for the supervisor's CLI call (D4); and an unguarded
/// launch keeps no census.
const ATTENDED_WARNING: [&str; 2] = [
    "leadhand: unguarded, attended use only: keep this session in view and run it only on \
     fixture and trial repositories. Workers run under your own settings with no run guard, so \
     nothing of leadhand's stops one writing the run's state or Git metadata. At a worker's \
     handback leadhand stops only the processes it finds, in one look, outside this session's \
     process tree carrying the run's variable and started after the dispatch was issued, then \
     commits; one the worker left running inside the session's tree, one outside it whose \
     environment it can't read (a macOS system shell) or that dropped the variable, one that \
     runs leadhand's own binary, which it takes for the supervisor's CLI call, and one started \
     after that look can still be writing after the commit.\nleadhand: the \
     supervisor runs with --permission-mode auto. Its --settings overlay holds one \
     sandbox.excludedCommands entry, the leadhand CLI (",
    " *); whether it merges with or replaces your own excludedCommands is not established.\n",
];
/// A guarded launch's warning: what the guard holds, in a line.
const GUARDED_WARNING: &str = "leadhand: guarded, attended use only: keep this session in \
     view. The session runs on the run's own settings alone, its Bash commands (all but the \
     leadhand CLI's) in the sandbox those settings set, and the run guard's hook answers each \
     tool call before it runs. docs/compatibility.md says what the guard holds and what it \
     doesn't.\n";
const SPACES_WARNING: [&str; 2] = [
    "leadhand: warning: the leadhand CLI path contains whitespace (",
    "); the sandbox exclusion may not match; install leadhand under a path without spaces.\n",
];

// --------------------------------------------------------------------------
// The commands

/// `leadhand run [RUN] [--plugin-dir DIR]`: the run found as a command a person types
/// finds it (`Target`), then `run`. The exit code is the supervisor's.
pub fn run_command(
    target: Target,
    plugin_dir: Option<&OsStr>,
    mode: GuardMode,
    print_mode: bool,
) -> Result<ExitCode> {
    let (target, _) = target.take()?;
    let plugin = plugin_dir.filter(|p| !p.is_empty()).map(Path::new);
    Ok(ExitCode::from(run(&target, plugin, mode, print_mode)?))
}

/// `launch-line`'s `--json` object: the same line, and the run directory when the run was not
/// named by a path.
#[derive(Serialize)]
struct LaunchLineJson {
    command: PyStr,
    #[serde(skip_serializing_if = "Option::is_none")]
    run: Option<PyStr>,
}

/// `leadhand launch-line [RUN] [--plugin-dir DIR] [--json]`, of the run `target` found: the
/// line alone, or as one JSON object.
pub fn launch_line_command(
    target: Target,
    plugin_dir: Option<&OsStr>,
    mode: GuardMode,
    json: bool,
) -> Result<ExitCode> {
    let (target, picked) = target.take()?;
    let plugin = plugin_dir.filter(|p| !p.is_empty()).map(Path::new);
    let line = launch_line(&target, plugin, mode)?;
    let mut out = std::io::stdout().lock();
    if json {
        let value = LaunchLineJson {
            command: PyStr::from_os(&line),
            run: picked.then(|| PyStr::from_os(target.as_os_str())),
        };
        writeln!(out, "{}", wire::to_output(&value)?)?;
    } else {
        out.write_all(&crate::display::shown_bytes(line.as_bytes()))?;
        out.write_all(b"\n")?;
    }
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}

/// What the run argument of `run` or `launch-line` names: a path form as given (refused
/// later, as the Python refuses it, when it is not a run), else the run `runsel` finds by ID,
/// name or slug, or from the current directory.
pub enum Target {
    Given(PathBuf),
    Picked(runsel::Selection),
}

impl Target {
    /// What `command`'s run argument `arg` names, from the current directory `cwd`.
    pub fn of(command: &str, arg: Option<&OsStr>, cwd: &Path) -> Target {
        match arg {
            Some(arg) if matches!(RunArg::parse(arg, cwd), RunArg::Dir(_) | RunArg::Deck(_)) => {
                Target::Given(PathBuf::from(arg))
            }
            _ => Target::Picked(runsel::selection(command, &[], arg, cwd)),
        }
    }

    /// The run folder the command acts on (`resolve_run_dir`), if there is one.
    pub fn dir(&self) -> Option<PathBuf> {
        let path = match self {
            Target::Given(path) => path.as_path(),
            Target::Picked(found) => found.dir()?,
        };
        resolve_run_dir(path).ok()
    }

    /// The run, and whether it was picked rather than given as a path; a picked run is named
    /// on standard error (`leadhand: run <run dir>`, spec 1.9).
    fn take(self) -> Result<(PathBuf, bool)> {
        match self {
            Target::Given(path) => Ok((path, false)),
            Target::Picked(found) => {
                let dir = found.take()?;
                let mut line = b"leadhand: run ".to_vec();
                line.extend_from_slice(dir.as_os_str().as_bytes());
                line.push(b'\n');
                let mut err = std::io::stderr().lock();
                err.write_all(&crate::display::shown_bytes(&line))?;
                err.flush()?;
                Ok((dir, true))
            }
        }
    }
}

/// A run directory, or a run's `deck.md` (whose folder has `run.json`), as an absolute path
/// (`resolve_run_dir`).
pub fn resolve_run_dir(path: &Path) -> Result<PathBuf> {
    let p = abspath(path).map_err(|e| Error::io(path, e))?;
    if p.is_dir() && p.join("run.json").is_file() {
        return Ok(p);
    }
    if p.file_name() == Some(OsStr::new("deck.md")) && p.is_file() {
        let parent = p.parent().unwrap_or(Path::new("/"));
        if parent.join("run.json").is_file() {
            return Ok(parent.to_path_buf());
        }
    }
    Err(Error::msg(format!(
        "not a run directory or a run's deck.md: {}",
        p.display()
    )))
}

// --------------------------------------------------------------------------
// launch-line

/// The exact command that launches (or resumes) the run, every word quoted (`launch_line`).
/// Without `plugin_dir`, the plugin directory the last launch recorded in `holder.json` is
/// kept, so a relaunch loads the plugin the same way.
pub fn launch_line(run_dir: &Path, plugin_dir: Option<&Path>, mode: GuardMode) -> Result<OsString> {
    let root = resolve_run_dir(run_dir)?;
    let paths = run_paths(&root);
    // A run started before 0.3.0 can't be continued, so there is no line that launches it.
    if let Some(text) = runsel::older_run(&read_map(&paths)?, &testing::self_path()) {
        return Err(Error::printed(text));
    }
    let plugin = match plugin_dir {
        Some(dir) => Some(dir.to_path_buf()),
        None => recorded_plugin_dir(&paths)?,
    };
    let shown = crate::paths::shown_absolute(&root);
    let mut argv = vec![typed_cli(), "run".into(), shown.join("deck.md").into()];
    if let Some(dir) = plugin {
        argv.push("--plugin-dir".into());
        argv.push(abspath(&dir).map_err(|e| Error::io(&dir, e))?.into());
    }
    if mode == GuardMode::Off {
        argv.push("--unguarded".into());
    }
    Ok(human::command_line(&argv))
}

/// The plugin directory `holder.json` records, when it names one.
fn recorded_plugin_dir(paths: &RunPaths) -> Result<Option<PathBuf>> {
    let holder = lock::read_holder(paths)?;
    match field::<PyStr>(&holder, "plugin_dir").filter(|dir| !dir.is_empty()) {
        Some(dir) => Ok(Some(PathBuf::from(dir.to_os()?))),
        None => Ok(None),
    }
}

/// The CLI as a person types it: bare `leadhand` when the `leadhand` on PATH is this same
/// binary, else its absolute path (`testing::self_path`).
fn typed_cli() -> OsString {
    let me = testing::self_path();
    match which("leadhand") {
        Some(found) if real_path(&found) == real_path(&me) => "leadhand".into(),
        _ => me.into_os_string(),
    }
}

// --------------------------------------------------------------------------
// run.json

/// `run.json`, as the launcher reads it: its entries, and its run ID, a non-empty string.
struct Meta {
    map: PyMap<Box<RawValue>>,
    run_id: PyStr,
}

/// `run.json`'s entries: an error when it is missing or is not JSON, none when it is JSON but
/// not an object (`_read_meta`).
fn read_map(paths: &RunPaths) -> Result<PyMap<Box<RawValue>>> {
    let path = &paths.run_json;
    let cannot = |why: String| Error::msg(format!("cannot read {}: {why}", path.display()));
    let bytes = std::fs::read(path).map_err(|e| cannot(Failure::io(path, e).to_string()))?;
    let text = String::from_utf8(bytes).map_err(|e| cannot(e.to_string()))?;
    let value: &RawValue = serde_json::from_str(&text).map_err(|e| cannot(e.to_string()))?;
    Ok(serde_json::from_str(value.get()).unwrap_or_default())
}

impl Meta {
    /// `_read_meta`.
    fn read(paths: &RunPaths) -> Result<Meta> {
        let path = &paths.run_json;
        let map = read_map(paths)?;
        let no_run_id = || Error::msg(format!("{}: no run_id", path.display()));
        let run_id = field::<PyStr>(&map, "run_id")
            .filter(|id| !id.is_empty())
            .ok_or_else(no_run_id)?;
        Ok(Meta { map, run_id })
    }

    fn raw(&self, key: &str) -> Option<&RawValue> {
        self.map.get(&PyStr::from(key)).map(|raw| &**raw)
    }

    /// A non-empty string entry, as a path.
    fn path(&self, key: &str) -> Option<PathBuf> {
        workspace::meta_path(&self.map, key)
    }

    /// `_workspace`: an existing absolute directory.
    fn workspace(&self) -> Result<PathBuf> {
        match self.path("workspace") {
            Some(ws) if ws.is_absolute() && ws.is_dir() => Ok(pure_path(ws.as_os_str())),
            _ => {
                let shown = match self.raw("workspace") {
                    None => "None".to_string(),
                    Some(raw) => match serde_json::from_str::<PyStr>(raw.get()) {
                        Ok(text) => text.repr(),
                        Err(_) => py_str_of(raw),
                    },
                };
                Err(Error::msg(format!(
                    "run.json: workspace is not an existing absolute directory: {shown}"
                )))
            }
        }
    }

    /// `run.json`'s `repo`, a non-empty string.
    fn repo(&self) -> Result<PathBuf> {
        self.path("repo")
            .ok_or_else(|| Error::msg("run.json: no repo"))
    }
}

// --------------------------------------------------------------------------
// The checks before a launch

/// The outcome event that ended the run, unless a later `resumed` reopened it (`_ended`).
fn ended(events: &[(Event, wire::RawLine)]) -> Option<&crate::state::events::Outcome> {
    let mut last = None;
    for (e, _) in events {
        match e {
            Event::Outcome(o) => last = Some(o),
            Event::Resumed(_) => last = None,
            _ => {}
        }
    }
    last
}

/// Why a run in `workspace` must not launch, or `None` (`tools_inside`, security review L6):
/// the leadhand CLI (which runs outside the sandbox) or the plugin directory the supervisor
/// loads lies inside the workspace, where workers can edit it.
fn tools_inside(workspace: &Path, cli: &Path, plugin_dir: Option<&Path>) -> Option<String> {
    let ws = real_path(workspace);
    let ws = ws.as_os_str().as_bytes();
    let mut under = ws.strip_suffix(b"/").unwrap_or(ws).to_vec();
    under.push(b'/');
    let tools = [
        ("the leadhand CLI", Some(cli)),
        ("--plugin-dir", plugin_dir),
    ];
    for (what, path) in tools {
        let Some(path) = path else { continue };
        let real = real_path(path);
        let real = real.as_os_str().as_bytes();
        if real == ws || real.starts_with(&under) {
            return Some(format!(
                "{what} ({}) lies inside the run's workspace {}, where workers can edit it; \
                 install leadhand outside that repository, or run in a worktree",
                pure_path(path.as_os_str()).display(),
                workspace.display()
            ));
        }
    }
    None
}

/// The plugin folder the CLI `cli` sits in: the nearest folder above it that holds
/// `.claude-plugin/plugin.json` (the dist's `bin/<target>/leadhand`, a source checkout's
/// `target/release/leadhand`). A guarded launch given no `--plugin-dir` loads the plugin from
/// there.
pub fn plugin_root(cli: &Path) -> Result<PathBuf> {
    cli.ancestors()
        .skip(1)
        .find(|dir| dir.join(".claude-plugin/plugin.json").is_file())
        .map(Path::to_path_buf)
        .ok_or_else(|| Error::msg("cannot find the leadhand plugin folder; pass --plugin-dir"))
}

/// The variables a guarded launch sets for `claude` over the session's environment `session`
/// (spec 1.2): no subagent of a subagent, no replace objects (1.8), and Git's commit and tag
/// signing off (C37) through `GIT_CONFIG_COUNT`'s entries and `GIT_CONFIG_PARAMETERS`, each
/// after any the session's environment already has, so they win over the operator's.
fn guard_env(session: &SessionEnv) -> Result<Vec<(OsString, OsString)>> {
    let count = match session.get("GIT_CONFIG_COUNT").filter(|v| !v.is_empty()) {
        None => 0,
        Some(value) => value
            .to_str()
            .filter(|t| t.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|t| t.parse::<u32>().ok())
            .filter(|n| *n < i32::MAX as u32 - 2)
            .ok_or_else(|| {
                Error::msg(format!(
                    "GIT_CONFIG_COUNT is not a plain count ({:?}), so the launch can't be sure \
                     to turn Git's signing off after the entries it counts",
                    value.to_string_lossy()
                ))
            })?,
    };
    let mut env: Vec<(OsString, OsString)> = vec![
        ("CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH".into(), "1".into()),
        ("GIT_NO_REPLACE_OBJECTS".into(), "1".into()),
    ];
    for (n, key) in (count..).zip(["commit.gpgsign", "tag.gpgsign"]) {
        env.push((format!("GIT_CONFIG_KEY_{n}").into(), key.into()));
        env.push((format!("GIT_CONFIG_VALUE_{n}").into(), "false".into()));
    }
    env.push(("GIT_CONFIG_COUNT".into(), (count + 2).to_string().into()));
    // Git reads these after the counted entries, so signing goes off after the operator's
    // here too, as the Codex worker's `core.askPass` reset does (`dispatch::env`).
    let mut params = OsString::new();
    if let Some(theirs) = session
        .get("GIT_CONFIG_PARAMETERS")
        .filter(|v| !v.is_empty())
    {
        params.push(theirs);
        params.push(" ");
    }
    params.push(SIGNING_OFF_PARAMETERS);
    env.push(("GIT_CONFIG_PARAMETERS".into(), params));
    Ok(env)
}

/// The supervisor route's model and effort, from the run's configuration snapshot
/// (`_supervisor_route`).
fn supervisor_route(root: &Path, repo: &Path) -> Result<(Option<String>, Option<String>)> {
    let config = config::load_run_config(root, repo)?;
    let route = config
        .role("supervisor")
        .and_then(|role| role.route("claude"));
    Ok(route.map_or((None, None), |r| {
        (Some(r.model.clone()), Some(r.effort.clone()))
    }))
}

// --------------------------------------------------------------------------
// run

/// Owns the run and starts its supervisor (`launch.run`); returns the supervisor's exit code
/// (128 + the signal for one killed by a signal), 1 when the run cannot be launched, 3 when
/// someone else owns it. The ownership refusal and an ended run's refusal are printed here;
/// any other failure is the error returned.
pub fn run(
    run_dir: &Path,
    plugin_dir: Option<&Path>,
    mode: GuardMode,
    print_mode: bool,
) -> Result<u8> {
    let root = resolve_run_dir(run_dir)?;
    let paths = run_paths(&root);
    let meta = Meta::read(&paths)?;
    // Before the lock: a run started before 0.3.0 is never continued, so nothing is taken.
    if let Some(text) = runsel::older_run(&meta.map, &testing::self_path()) {
        return refuse(&text);
    }
    let lock = match RunLock::acquire(&paths, &meta.run_id) {
        Ok(lock) => lock,
        Err(e) if e.exit == EXIT_REFUSED => {
            let mut err = std::io::stderr().lock();
            writeln!(err, "{}", crate::display::shown(&e.message))?;
            err.flush()?;
            return Ok(EXIT_REFUSED);
        }
        Err(e) => return Err(e),
    };
    let launched = launch_owned(&root, &paths, &meta, &lock, plugin_dir, mode, print_mode);
    // The flock is the launcher's alone, so it goes whatever became of the supervisor: while
    // one still runs, holder.json, which names it, is what keeps the run its (spec 1.10).
    lock.release();
    launched
}

/// `run`, from the checks on: the caller holds the run lock, and releases it afterwards.
/// Refusals 0.3.0 already makes come first, in both modes; then a guarded launch's own.
fn launch_owned(
    root: &Path,
    paths: &RunPaths,
    meta: &Meta,
    lock: &RunLock,
    plugin_dir: Option<&Path>,
    mode: GuardMode,
    print_mode: bool,
) -> Result<u8> {
    let cli = testing::self_path();
    let events = read_events(paths)?;
    if let Some(o) = ended(&events)
        && o.outcome.as_deref() != Some("blocked")
    {
        // Only a blocked or unfinished run continues: a relaunch must never reopen a run that
        // completed, failed or was cancelled.
        return refuse(&ended_refusal(o, meta, &cli));
    }
    let workspace = meta.workspace()?;
    if let Some(problem) = tools_inside(&workspace, &cli, plugin_dir) {
        return Err(Error::msg(problem));
    }
    let repo = meta.repo()?;
    // An in-place run, or a workspace folder that is not the run's own worktree (S2-R54): the
    // supervisor would run every command there.
    if let Some(text) = workspace::workspace_refusal(&meta.map, &repo, &workspace, &cli) {
        return refuse(&text);
    }
    // As at start: so a sparse checkout found later is a worker's (R63). A checkout whose
    // selection or settings can't be read fails the launch with that error.
    let repo_git = git::Git::in_tree(&git::Tree::from_meta(&meta.map, &repo)?)?;
    if let Some(problem) = git::sparse_problem(&repo_git)? {
        return Err(Error::msg(problem.to_string_lossy()));
    }
    if config::worktree_config_enabled(&repo_git)? {
        return Err(Error::msg(config::WORKTREE_CONFIG_REFUSAL));
    }
    let (model, effort) = supervisor_route(root, &repo)?;
    if which(CLAUDE_BIN).is_none() {
        return Err(Error::msg(format!("{CLAUDE_BIN} not found on PATH")));
    }

    let past: Vec<Event> = events.into_iter().map(|(e, _)| e).collect();
    let admitted = history::admit_guarded(&past, lock::holder_launch(paths)?.as_deref());
    let plugin = match plugin_dir {
        Some(dir) => Some(abspath(dir).map_err(|e| Error::io(dir, e))?),
        None => None,
    };
    let (guarded, passed) = match mode {
        GuardMode::On => {
            let planned = match admitted {
                Err(refused) => Err(refused.refusal()),
                Ok(()) => plan_guarded(root, &cli, plugin.as_deref(), lock.launch())?,
            };
            match planned {
                // A guarded launch passed no refusal.
                Ok(g) => (Some(g), Vec::new()),
                Err(refusal) => {
                    let run = PyStr::from_os(root.as_os_str());
                    let start = workspace::start_args(&meta.map);
                    return refuse(&refusal.render(&run, plugin.as_deref(), &start));
                }
            }
        }
        GuardMode::Off => {
            // An unguarded launch records what a guarded one would have refused, which the
            // operator passed; a launch that can't record itself doesn't start.
            let mut passed: Vec<String> =
                admitted.err().map(|r| r.id().into()).into_iter().collect();
            passed.extend(would_refuse(root, &cli, plugin.as_deref(), lock.launch()));
            (None, passed)
        }
    };
    let run_id = meta.run_id.encode_utf8()?.to_string();
    // One hold of the state lock for both appends, so no other writer's event (an operator's
    // `unpark`, a lingering runner's) lands between `launched` and `resumed`, where a guarded
    // launch would later refuse the run (`resumed_without_launch`).
    let state = store::state_lock(&paths.root)?;
    append_event(
        paths,
        Event::Launched(Launched {
            run_id: Some(run_id.clone()),
            launch: Some(lock.launch().to_string()),
            guard: Some(mode.as_str().to_string()),
            passed: Some(passed),
            ..Launched::default()
        }),
    )?;
    testing::run_point("between_launched_and_resumed");
    // Only a run the supervisor worked is resumed: not one whose events are `start`'s and the
    // launches' alone.
    if past.iter().any(|e| {
        !matches!(
            e.kind(),
            "run_started" | "requires_leadhand_0_4" | "launched"
        )
    }) {
        append_event(
            paths,
            Event::Resumed(Resumed {
                run_id: Some(run_id),
                ..Resumed::default()
            }),
        )?;
    }
    drop(state);

    let folders = match &guarded {
        Some(g) => g.prepare(paths)?,
        None => None,
    };
    if let Some(g) = &guarded {
        testing::run_point("before_the_launch_marker");
        // A refusal of the probe's write in the control must be the sandbox's, never the
        // folder's: the launch's own marker there comes first (design C, D7).
        if let Some(f) = &folders
            && let Err(e) = probe::mark(&f.control(), probe::LAUNCHER_MARK, lock.launch())
        {
            let why = format!(
                "leadhand could not write and remove its own marker in the launch's \
                 sandbox-only control, so the launch probe could not tell the sandbox's \
                 refusal there from the folder's: {e}"
            );
            return blocked_at_launch(root, &why, plugin.as_deref());
        }
        probe::write(paths, &g.trusted, folders.as_ref(), lock.launch(), &cli)?;
    }
    // Kept for the launch's life: the launcher proves them by the probe's call.
    let watch = folders.map(|folders| probe::Watch {
        folders,
        paths: paths.clone(),
        launch: lock.launch().to_string(),
    });
    let message = first_message(root, &cli);
    let overlay;
    let settings = match &guarded {
        Some(_) => paths.guard_settings.as_os_str(),
        None => {
            overlay = cli_settings(&cli)?;
            overlay.as_os_str()
        }
    };
    let argv = launch_argv(&LaunchArgs {
        claude_bin: supervisor_program(guarded.as_ref()),
        setting_sources_none: guarded.is_some(),
        strict_mcp: guarded.is_some(),
        agent: SUPERVISOR_AGENT,
        first_message: &message,
        plugin_dir: match &guarded {
            Some(g) => Some(&g.plugin_dir),
            None => plugin.as_deref(),
        },
        settings: Some(settings),
        model: model.as_deref(),
        effort: effort.as_deref(),
        print_mode,
    });
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]).current_dir(&workspace);
    if let Some(g) = &guarded {
        cmd.envs(g.env.iter().map(|(k, v)| (k, v)));
        // After the carried `env`, so it can't put one back.
        for name in SIGNING_SOCKETS {
            cmd.env_remove(name);
        }
    }
    cmd.env("LEADHAND_RUN_ID", meta.run_id.to_os()?)
        .env("LEADHAND_RUN_DIR", root)
        .env("LEADHAND_CLI", &cli)
        .env_remove(CHECKOUT_FD_ENV);

    warn(&cli, guarded.is_some())?;
    std::io::stdout().flush()?;
    supervise(lock, cmd, plugin.as_deref(), watch.as_ref())
}

fn supervisor_program(guarded: Option<&Guarded>) -> &OsStr {
    guarded.map_or(OsStr::new(CLAUDE_BIN), |g| g.claude.as_os_str())
}

/// A guarded launch that can't go on before its session starts (ruling 2): the run ends
/// blocked (environment) with `why`, as a `next` that blocks ends it, and `run` prints
/// `error: <why>`, the run's report and the line that launches it again; exit 1, with no
/// `claude` started.
fn blocked_at_launch(root: &Path, why: &str, plugin_dir: Option<&Path>) -> Result<u8> {
    let done = crate::engine::shell::end_blocked(root, why)?;
    let mut text = format!("error: {why}\n").into_bytes();
    if let crate::engine::protocol::Action::Done(done) = &done
        && let Some(report) = &done.report
    {
        text.extend_from_slice(b"The run ended blocked (environment); its report: ");
        text.extend_from_slice(report.to_os_lossy().as_bytes());
        text.push(b'\n');
    }
    text.extend_from_slice(b"Once that is fixed, launch the run again with:\n");
    text.extend_from_slice(launch_line(root, plugin_dir, GuardMode::On)?.as_bytes());
    text.push(b'\n');
    refuse(&text)
}

/// What a guarded launch adds to 0.3.0's (spec 1.2), all worked out before it appends
/// `launched`.
struct Guarded {
    /// The same executable the version and login checks ran.
    claude: PathBuf,
    /// The plugin's folder: `--plugin-dir`'s, else the one the CLI sits in.
    plugin_dir: PathBuf,
    trusted: Trusted,
    /// The session's settings, `guard/settings.json`.
    settings: serde_json::Value,
    /// What the launch verified the managed policy against, `guard/policy-basis.json`.
    policy: checks::PolicyBasis,
    /// Set for `claude`: the operator's carried `env`, then the guard's own variables.
    env: Vec<(OsString, OsString)>,
}

/// The guarded session as planned before anything is made or composed: what the launch's
/// refusals check (`checks::before_launch`), and what its settings are composed from.
pub(crate) struct Session {
    claude: PathBuf,
    /// The plugin's folder: `--plugin-dir`'s, else the one the CLI sits in.
    plugin_dir: PathBuf,
    carried: settings::Carried,
    /// The environment the session's `claude` starts with.
    session_env: SessionEnv,
    trusted: Trusted,
    /// Set for `claude`: the operator's carried `env`, then the guard's own variables.
    env: Vec<(OsString, OsString)>,
}

/// Plans the guarded session of `run`, whose supervisor runs `cli` and loads the plugin in
/// `plugin_dir`, as launch `launch`, reading only: the error is the guard's refusal when the
/// trusted list, the operator's settings or the session's environment can't be relied on
/// (ruling 6, D10).
fn plan_session(run: &Run, cli: &Path, plugin_dir: &Path, launch: &str) -> Result<Session> {
    let carried = settings::carry_over(&settings::user_settings_path())?;
    let session_env = SessionEnv::new(std::env::vars_os(), &carried.env);
    // The launch's sandbox folders where the platform tells its calls apart by them.
    let folders = coverage::for_mode(GuardMode::On) == Mechanism::SandboxProfile;
    let trusted = Trusted::for_run(
        run,
        cli,
        plugin_dir,
        &session_env,
        folders.then_some(launch),
    )?;
    let mut env = carried.env.clone();
    env.extend(guard_env(&session_env)?);
    Ok(Session {
        claude: trusted.claude(&session_env)?,
        plugin_dir: plugin_dir.to_path_buf(),
        carried,
        session_env,
        trusted,
        env,
    })
}

/// A guarded launch of the run in `run_dir` by the CLI `cli`, as launch `launch`, with the
/// plugin in `plugin_dir` (else the one the CLI sits in), once its history admits it: the
/// launch's refusals in their order (`checks::before_launch`), then the session's settings,
/// composed (D10).
fn plan_guarded(
    run_dir: &Path,
    cli: &Path,
    plugin_dir: Option<&Path>,
    launch: &str,
) -> Result<std::result::Result<Guarded, LaunchRefusal>> {
    let plugin_dir = match plugin_dir {
        Some(dir) => dir.to_path_buf(),
        None => plugin_root(cli)?,
    };
    let run = Run::load(run_dir)?;
    let planned = plan_session(&run, cli, &plugin_dir, launch).map_err(|e| e.message);
    let first = checks::before_launch(Some(&run), &planned).next();
    let refused = |text, start_new| Ok(Err(LaunchRefusal::GuardOnly { text, start_new }));
    let session = match (first, planned) {
        (Some(r), _) => return refused(r.text, r.start_new),
        (None, Err(text)) => return refused(text, false),
        (None, Ok(session)) => session,
    };
    // As `checks::before_launch` made it to verify the managed policy, which the hook checks
    // again at every call.
    let env = |name: &str| session.session_env.get(name).map(OsStr::to_os_string);
    let policy = checks::PolicyBasis::of(&session.trusted, &env)?;
    match settings::compose(&session.trusted, &session.carried) {
        Ok(composed) => Ok(Ok(Guarded {
            claude: session.claude,
            plugin_dir: session.plugin_dir,
            trusted: session.trusted,
            settings: composed,
            policy,
            env: session.env,
        })),
        Err(e) => refused(e.message, false),
    }
}

/// The IDs of the refusals `checks::before_launch` would have made of a guarded launch of the
/// run in `run_dir`, as `plan_guarded` plans one (ruling 5): an unguarded launch makes the same
/// checks and refuses none, and a check it can't make is one of them.
fn would_refuse(
    run_dir: &Path,
    cli: &Path,
    plugin_dir: Option<&Path>,
    launch: &str,
) -> Vec<String> {
    let run = Run::load(run_dir).ok();
    let plugin_dir = match plugin_dir {
        Some(dir) => Some(dir.to_path_buf()),
        None => plugin_root(cli).ok(),
    };
    let planned = match (&run, &plugin_dir) {
        (Some(run), Some(dir)) => plan_session(run, cli, dir, launch).map_err(|e| e.message),
        _ => Err("the run, or the leadhand plugin's folder, can't be read".into()),
    };
    checks::before_launch(run.as_ref(), &planned)
        .filter_map(|r| r.id)
        .map(String::from)
        .collect()
}

impl Guarded {
    /// Makes what `claude` must find, past every refusal: the evidence base worktree's
    /// folder, empty, when it is missing, so the settings grant it by its real path (D24);
    /// the launch's sandbox folders, which must be where the settings grant them; the settings
    /// file, with the record of what the managed policy was verified against beside it; an
    /// empty `guard/stamps/`, and no earlier launch's record of its probe's call; and
    /// `guard/used/`, as earlier launches left it. Returns the sandbox folders.
    fn prepare(&self, paths: &RunPaths) -> Result<Option<SandboxFolders>> {
        let base = &self.trusted.base_worktree;
        if std::fs::symlink_metadata(base).is_err() {
            std::fs::create_dir_all(base).map_err(|e| Error::io(base, e))?;
        }
        let folders = match &self.trusted.sandbox_root {
            None => None,
            Some(root) => {
                let parent = crate::paths::py_parent(root);
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&parent)
                    .map_err(|e| Error::io(&parent, e))?;
                let folders = SandboxFolders::create(root)?;
                if Some(folders.granted()) != self.trusted.granted() {
                    return Err(Error::msg(format!(
                        "the launch's sandbox folders were made at {}, not where its settings \
                         grant them",
                        folders.granted().display()
                    )));
                }
                Some(folders)
            }
        };
        settings::write(paths, &self.settings)?;
        self.policy.write(paths)?;
        settings::clear_stamps(paths)?;
        probe::forget_calls(paths)?;
        settings::used_folder(paths)?;
        Ok(folders)
    }
}

/// A launch refused, in one of D20's two classes, each with its own way on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchRefusal {
    /// A refusal 0.3.0 already makes: it applies to both modes, so it ends with its own `fix`
    /// and never offers `--unguarded`, which would refuse it too.
    Both { text: String, fix: String },
    /// The guard's own: it ends with the line that launches the run unguarded and, when
    /// `start_new`, the one that starts a new run of its deck, which a guarded launch can take.
    GuardOnly { text: String, start_new: bool },
}

impl LaunchRefusal {
    /// The refusal as `run` prints it, `error: <text>` first: `run` is the run, as the line
    /// that launches it unguarded names it, keeping `plugin`, the plugin folder the refused
    /// launch was given, as `launch-line --unguarded` keeps one; `start_args` are the words of
    /// the command that starts a new run of its deck after the CLI (`workspace::start_args`).
    pub fn render(&self, run: &PyStr, plugin: Option<&Path>, start_args: &[OsString]) -> Vec<u8> {
        match self {
            LaunchRefusal::Both { text, fix } => format!("error: {text}\n{fix}\n").into_bytes(),
            LaunchRefusal::GuardOnly { text, start_new } => {
                // The lines are copied and pasted, so each path keeps its exact bytes.
                let cli = testing::self_path().into_os_string();
                let run = run.to_os().unwrap_or_else(|_| run.to_os_lossy());
                let mut unguarded = vec![cli.clone(), "run".into(), run];
                if let Some(dir) = plugin {
                    unguarded.push("--plugin-dir".into());
                    unguarded.push(dir.into());
                }
                unguarded.push("--unguarded".into());
                let mut out = format!(
                    "error: {text}\nTo launch it without the run guard, as leadhand 0.3.0 \
                     launched every run (attended use only):\n"
                )
                .into_bytes();
                out.extend_from_slice(human::command_line(&unguarded).as_bytes());
                out.push(b'\n');
                if *start_new {
                    let mut start = vec![cli];
                    start.extend_from_slice(start_args);
                    start.push("--new".into());
                    out.extend_from_slice(
                        b"Or start a new run of its deck, which a guarded launch can take:\n",
                    );
                    out.extend_from_slice(human::command_line(&start).as_bytes());
                    out.push(b'\n');
                }
                out
            }
        }
    }
}

/// Prints a refusal (`workspace::fix_refusal`'s, or `LaunchRefusal::render`'s), and gives
/// exit 1.
fn refuse(text: &[u8]) -> Result<u8> {
    let mut err = std::io::stderr().lock();
    err.write_all(&crate::display::shown_bytes(text))?;
    err.flush()?;
    Ok(1)
}

/// The refusal of a run that has ended (`run`'s terminal-outcome check), with the command
/// that starts a new run of its deck.
fn ended_refusal(o: &crate::state::events::Outcome, meta: &Meta, cli: &Path) -> Vec<u8> {
    let outcome = o.outcome.as_deref().unwrap_or("None");
    let mut head = format!("this run has ended: {outcome}");
    if let Some(q) = o.qualifier.as_deref().filter(|q| !q.is_empty()) {
        head += &format!(" ({q})");
    }
    head += "; only a blocked or unfinished run continues. Start a new run from the deck with:";
    workspace::fix_refusal(head.as_bytes(), &workspace::start_command(&meta.map, cli))
}

/// The refusal `error: <head>` of a run that cannot continue, with the command that starts a
/// new run of its deck alone on the last line (`unpark` on an ended run): `meta` is the run's
/// `run.json` entries.
pub(crate) fn new_run_refusal(head: &str, meta: &PyMap<Box<RawValue>>) -> Error {
    let start = workspace::start_command(meta, &testing::self_path());
    Error::printed(workspace::fix_refusal(head.as_bytes(), &start))
}

/// The attended-use warning, the guarded launch's or the unguarded one's, and R28's when the
/// CLI's path holds whitespace.
fn warn(cli: &Path, guarded: bool) -> Result<()> {
    let cli = cli.as_os_str().as_bytes();
    let mut text = Vec::new();
    if guarded {
        text.extend_from_slice(GUARDED_WARNING.as_bytes());
    } else {
        for (i, part) in ATTENDED_WARNING.iter().enumerate() {
            if i > 0 {
                text.extend_from_slice(cli);
            }
            text.extend_from_slice(part.as_bytes());
        }
    }
    if String::from_utf8_lossy(cli).chars().any(py_isspace) {
        text.extend_from_slice(SPACES_WARNING[0].as_bytes());
        text.extend_from_slice(cli);
        text.extend_from_slice(SPACES_WARNING[1].as_bytes());
    }
    let mut err = std::io::stderr().lock();
    err.write_all(&crate::display::shown_bytes(&text))?;
    err.flush()?;
    Ok(())
}

/// Starts the supervisor, records it in `holder.json`, forwards SIGINT and SIGTERM to it, and
/// waits for it (`_supervise`). Returns only once it has exited, with its exit code. One it
/// cannot record is stopped at once, and that is the error. With `watch`, a guarded launch's,
/// the launcher watches for the probe's call while the supervisor runs (`probe::Watch`).
fn supervise(
    lock: &RunLock,
    cmd: Command,
    plugin_dir: Option<&Path>,
    watch: Option<&probe::Watch>,
) -> Result<u8> {
    supervise_with(lock, cmd, plugin_dir, watch, &mut false, &|_| {})
}

/// `supervise`, with `supervisor_alive` true from the supervisor's start until it has been
/// reaped, calling `after_exit` once it has exited and been reaped, while the forwarding is
/// still installed (where the Python's test runs its handler).
fn supervise_with(
    lock: &RunLock,
    mut cmd: Command,
    plugin_dir: Option<&Path>,
    watch: Option<&probe::Watch>,
    supervisor_alive: &mut bool,
    after_exit: &dyn Fn(&Forwarding),
) -> Result<u8> {
    let fwd = sys::forward_signals(&FORWARDED_SIGNALS)
        .map_err(|e| Error::msg(format!("cannot forward signals: {e}")))?;
    if let Some(sig) = fwd.pending().first() {
        return Ok(signal_code(sig.as_raw()));
    }
    // `close_fds=True`: nothing this process inherited reaches the supervisor or keep-awake,
    // and the lock's descriptor, close-on-exec as every file Rust opens, reaches neither.
    sys::keep_inherited_fds_from_children()
        .map_err(|e| Error::msg(format!("cannot list this process's descriptors: {e}")))?;
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            let program = Path::new(cmd.get_program());
            return Err(Error::msg(format!(
                "cannot start {}: {}",
                program.display(),
                Failure::io(program, e)
            )));
        }
    };
    *supervisor_alive = true;
    let pid = Pid::from_child(&child);
    for sig in fwd.forward_to(pid.as_raw_pid()) {
        let _ = kill_process(pid, sig);
    }
    if let Err(e) = lock.record_supervisor(pid.as_raw_pid(), plugin_dir) {
        // A session holder.json does not name can do nothing, and would not hold back a
        // relaunch (spec 1.10): stop it, through the handle, whose pid cannot have been reused.
        let _ = child.kill();
        if wait_forwarding(&fwd, &mut child, &|_| {}).is_ok() {
            *supervisor_alive = false;
        }
        return Err(Error::msg(format!(
            "cannot record {} (pid {}) in {}, which was stopped: {e}",
            Path::new(cmd.get_program()).display(),
            pid.as_raw_pid(),
            lock.holder_path().display()
        )));
    }
    let keep_awake = awake::start(pid.as_raw_pid());
    let stop = std::sync::atomic::AtomicBool::new(false);
    let status = std::thread::scope(|scope| {
        if let Some(watch) = watch {
            scope.spawn(|| watch.run(pid.as_raw_pid(), &stop));
        }
        let status = wait_forwarding(&fwd, &mut child, after_exit);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        status
    });
    if status.is_ok() {
        *supervisor_alive = false;
    }
    drop(fwd);
    awake::stop(keep_awake);
    let status = status.map_err(|e| Error::msg(format!("cannot wait for the supervisor: {e}")))?;
    Ok(exit_code(status))
}

/// Waits for `child` to exit, then tells the forwarding it has, before reaping it: the
/// exit is seen with `WNOWAIT`, so until the forwarding drops signals the pid is still the
/// child's (a zombie), never another process's. `after_exit` runs once it is reaped.
fn wait_forwarding(
    fwd: &Forwarding,
    child: &mut Child,
    after_exit: &dyn Fn(&Forwarding),
) -> std::io::Result<ExitStatus> {
    let pid = Pid::from_child(child);
    loop {
        match waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        ) {
            Ok(_) => break,
            Err(Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    fwd.child_exited();
    let status = child.wait();
    after_exit(fwd);
    status
}

/// The launcher's exit code for the supervisor's status: its own code, or 128 + the signal
/// that killed it.
fn exit_code(status: ExitStatus) -> u8 {
    match (status.code(), status.signal()) {
        (Some(code), _) => u8::try_from(code & 0xff).unwrap_or(1),
        (None, Some(sig)) => signal_code(sig),
        (None, None) => 1,
    }
}

fn signal_code(sig: i32) -> u8 {
    u8::try_from(128 + sig).unwrap_or(255)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use super::*;

    const LAUNCH_CHILD: &str = "LEADHAND_TEST_LAUNCH_CHILD";

    #[cfg(feature = "testing")]
    #[test]
    fn guarded_claude_checks_and_supervisor_keep_one_program() {
        use crate::launch::trusted::fixture::{NONCE, World};
        use crate::test_executable::write_executable;
        use serde_json::json;

        // Plan in a child so all settings, managed sources and both PATHs are fixtures.
        if let Some(dir) = std::env::var_os("LEADHAND_TEST_PLAN_RUN") {
            let root = Path::new(&dir);
            let cli = testing::self_path();
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            let settings = home.join(".claude/settings.json");
            let log = home.join("calls");
            let plugin = cli.parent();
            let carry = |path: &Path| {
                fs::write(&settings, json!({"env": {"PATH": path}}).to_string()).unwrap();
            };
            carry(&home.join("bin"));
            let planned = plan_guarded(root, &cli, plugin, NONCE).unwrap().unwrap();
            let program = home.join("2.1.346");
            let name = program.display();
            let calls = fs::read_to_string(&log).unwrap();
            let supervisor = supervisor_program(Some(&planned));
            carry(&planned.trusted.workspace);
            let refused = plan_guarded(root, &cli, plugin, NONCE).unwrap().is_err();
            let passed = would_refuse(root, &cli, plugin, NONCE);
            assert_eq!(fs::read_to_string(log).unwrap(), calls);
            assert!(refused);
            assert_eq!(
                passed,
                [checks::VERSION_ID, checks::POLICY_ID, checks::LOGIN_ID]
            );
            assert_eq!(
                format!("{calls}{}", supervisor.to_string_lossy()),
                format!("{name} --version\n{name} auth status\n{name}")
            );
            assert_eq!(supervisor_program(None), "claude");
            return;
        }

        let w = World::new();
        let base = w.f.git(&w.repo, &["rev-parse", "HEAD"]);
        let meta = json!({
            "run_id": "abc123abc123", "repo": w.repo, "workspace": w.ws,
            "base_sha": base, "branch": "run"
        });
        fs::write(w.run.join("run.json"), meta.to_string()).unwrap();
        crate::git::fixture::record_tree(&w.run, &w.ws).unwrap();
        fs::write(
            w.run.join("deck.md"),
            format!(
                "# Deck: Demo\nSource: docs/plan.md\nBase: main @ {base}\nBranch: run\n\
                 Build: true\nTest: true\n\n## Card 1: First\n- Role: implementer\n- Hard: no\n\
                 - Risk: low\n- Depends on: none\n- Allowed paths: src/\n\
                 - Done when: the tests pass\n- Stop if: the design changes\n"
            ),
        )
        .unwrap();
        fs::create_dir(w.home.join(".claude")).unwrap();
        fs::write(
            w.home.join(".claude/user.toml"),
            "preset = \"claude-only\"\n",
        )
        .unwrap();
        fs::create_dir(w.home.join("bin")).unwrap();
        let program = w.home.join("2.1.346");
        write_executable(
            &program,
            r#"#!/bin/sh
echo "$0 $*" >> "$HOME/calls"
case "$*" in
  --version) echo '2.1.346 (Claude Code)' ;;
  "auth status") echo '{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"max"}' ;;
  *) exit 1 ;;
esac
"#,
        );
        std::os::unix::fs::symlink(&program, w.home.join("bin/claude")).unwrap();
        std::os::unix::fs::symlink(&program, w.ws.join("claude")).unwrap();
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "launch::tests::guarded_claude_checks_and_supervisor_keep_one_program",
            ])
            .env_clear()
            .env("HOME", &w.home)
            .env("PATH", &w.ws)
            .env("LEADHAND_TESTING", "1")
            .env("LEADHAND_TEST_PLATFORM", "macos")
            .env("LEADHAND_TEST_CLI", &w.cli)
            .env("LEADHAND_TEST_MANAGED_DIR", w.home.join("managed"))
            .env("LEADHAND_CONFIG", w.home.join(".claude/user.toml"))
            .env("LEADHAND_TEST_PLAN_RUN", &w.run)
            .status()
            .unwrap();
        assert!(result.success());
    }

    /// `supervise` in this test binary run again as a child (a signal goes to the whole
    /// process, so not to the multi-threaded test run): a `true` supervisor, then, once it has
    /// exited and been reaped, a SIGTERM to the launcher. It prints `verdict: <exit code>
    /// <supervisor alive> <(handled, forwarded) by the handler for that SIGTERM>
    /// <holder.json names the supervisor>` and exits. PATH is empty, so no keep-awake runs.
    #[test]
    fn supervise_child() {
        if std::env::var_os(LAUNCH_CHILD).is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let paths = run_paths(dir.path());
        let lock = RunLock::acquire(&paths, &PyStr::from("abc123")).unwrap();
        let mut cmd = Command::new("/usr/bin/true");
        cmd.stdin(Stdio::null());
        let deltas = std::cell::Cell::new(None);
        let after_exit = |fwd: &Forwarding| {
            let (handled, forwarded) = fwd.counts();
            kill_process(rustix::process::getpid(), Signal::TERM).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while fwd.counts().0 == handled && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let (h, f) = fwd.counts();
            deltas.set(Some((h - handled, f - forwarded)));
        };
        let mut alive = true;
        let code = supervise_with(&lock, cmd, None, None, &mut alive, &after_exit).unwrap();
        let holder = lock::read_holder(&paths).unwrap();
        let recorded = field::<i64>(&holder, "supervisor_pid").is_some();
        lock.release();
        println!("verdict: {code} {alive} {:?} {recorded}", deltas.get());
        std::process::exit(0);
    }

    #[test]
    fn signal_after_child_exit_is_not_forwarded() {
        // The catalogue row (FollowUpTests): a SIGTERM handled once the supervisor has exited
        // (here: once it has been reaped) is not forwarded ("kills: []"), and the launch
        // returns 0. A `supervise` that waited for the child any other way would never reach
        // the point where the signal is sent, and the verdict would say `None`.
        let empty = tempfile::tempdir().unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "launch::tests::supervise_child",
                "--exact",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(LAUNCH_CHILD, "1")
            .env("PATH", empty.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let verdict = text
            .lines()
            .find_map(|l| l.split_once("verdict: ").map(|(_, v)| v))
            .unwrap_or_else(|| {
                panic!("no verdict: {text}{}", String::from_utf8_lossy(&out.stderr))
            });
        assert_eq!(verdict, "0 false Some((1, 0)) true");
    }

    #[test]
    fn an_ended_run_is_refused_with_the_start_command_alone_last() {
        let meta = Meta {
            map: serde_json::from_str(r#"{"deck_source": "/d/my deck.md", "repo": "/r"}"#).unwrap(),
            run_id: PyStr::from("abc123"),
        };
        let o: crate::state::events::Outcome = serde_json::from_str(
            r#"{"kind": "outcome", "outcome": "incomplete", "qualifier": "cancelled"}"#,
        )
        .unwrap();
        let text = ended_refusal(&o, &meta, Path::new("/bin/leadhand"));
        assert_eq!(
            String::from_utf8(text).unwrap(),
            "error: this run has ended: incomplete (cancelled); only a blocked or unfinished run \
             continues. Start a new run from the deck with:\n\
             /bin/leadhand start '/d/my deck.md' --repo /r\n"
        );
    }

    #[test]
    fn a_guard_refusal_ends_with_its_ways_on_and_a_shared_one_never_offers_unguarded() {
        let cli = human::command_line(&[testing::self_path().into_os_string()]);
        let cli = cli.to_string_lossy();
        let run = PyStr::from("/runs/my run");
        let start: Vec<OsString> = ["start", "/d/my deck.md", "--repo", "/r"]
            .map(OsString::from)
            .to_vec();
        let unguarded = format!("{cli} run '/runs/my run' --unguarded");
        let new_run = format!("{cli} start '/d/my deck.md' --repo /r --new");
        let only = LaunchRefusal::GuardOnly {
            text: "Claude Code's version can't be read".into(),
            start_new: false,
        }
        .render(&run, None, &start);
        let only = String::from_utf8(only).unwrap();
        let lines: Vec<&str> = only.lines().collect();
        assert_eq!(
            lines[0], "error: Claude Code's version can't be read",
            "{only}"
        );
        assert_eq!(lines.last(), Some(&unguarded.as_str()), "{only}");
        assert!(!only.contains("--new"), "{only}");
        assert!(only.ends_with('\n'), "{only:?}");
        let both_ways = LaunchRefusal::GuardOnly {
            text: "a launch no event records".into(),
            start_new: true,
        }
        .render(&run, None, &start);
        let both_ways = String::from_utf8(both_ways).unwrap();
        let lines: Vec<&str> = both_ways.lines().collect();
        assert_eq!(lines[0], "error: a launch no event records", "{both_ways}");
        assert!(lines.contains(&unguarded.as_str()), "{both_ways}");
        assert_eq!(lines.last(), Some(&new_run.as_str()), "{both_ways}");
        let shared = LaunchRefusal::Both {
            text: "this run has ended".into(),
            fix: "leadhand start d.md --new".into(),
        }
        .render(&run, None, &start);
        let shared = String::from_utf8(shared).unwrap();
        assert_eq!(
            shared,
            "error: this run has ended\nleadhand start d.md --new\n"
        );
        assert!(!shared.contains("--unguarded"));
    }

    /// The copy-paste lines keep a path's exact bytes (paths are bytes): a run and a deck whose
    /// paths are not UTF-8 are named by them, never by replacement characters. (APFS refuses
    /// such a name, so this is the render alone, not a launch of a run at one.)
    #[test]
    fn a_guard_refusal_names_a_non_utf8_run_and_deck_by_their_exact_bytes() {
        let cli = human::command_line(&[testing::self_path().into_os_string()]);
        let run = PyStr::from_os(OsStr::from_bytes(b"/runs/my \xff run"));
        let start = vec![
            OsString::from("start"),
            OsStr::from_bytes(b"/d/deck \xfe.md").to_os_string(),
            OsString::from("--repo"),
            OsString::from("/r"),
        ];
        let shown = LaunchRefusal::GuardOnly {
            text: "a launch no event records".into(),
            start_new: true,
        }
        .render(&run, None, &start);
        let mut want = Vec::new();
        want.extend_from_slice(cli.as_bytes());
        want.extend_from_slice(b" run '/runs/my \xff run' --unguarded\n");
        want.extend_from_slice(
            b"Or start a new run of its deck, which a guarded launch can take:\n",
        );
        want.extend_from_slice(cli.as_bytes());
        want.extend_from_slice(b" start '/d/deck \xfe.md' --repo /r --new\n");
        assert!(
            shown.ends_with(&want),
            "{:?}",
            String::from_utf8_lossy(&shown)
        );
    }

    #[test]
    fn exit_codes_are_the_childs_or_128_plus_the_signal() {
        let status = |code: &str| {
            Command::new("sh")
                .args(["-c", code])
                .stdin(Stdio::null())
                .status()
                .unwrap()
        };
        assert_eq!(exit_code(status("exit 7")), 7);
        assert_eq!(exit_code(status("kill -TERM $$")), 128 + 15);
        assert_eq!(exit_code(status("kill -INT $$")), 128 + 2);
    }

    #[test]
    fn a_run_is_its_directory_or_its_deck() {
        let dir = tempfile::Builder::new()
            .prefix("run dir ")
            .tempdir()
            .unwrap();
        let root = dir.path().join("r");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("deck.md"), "# Deck\n").unwrap();
        let not_a_run = |p: &Path| {
            resolve_run_dir(p).unwrap_err().message
                == format!("not a run directory or a run's deck.md: {}", p.display())
        };
        assert!(not_a_run(&root));
        assert!(not_a_run(&root.join("deck.md")));
        fs::write(root.join("run.json"), "{}").unwrap();
        assert_eq!(resolve_run_dir(&root).unwrap(), root);
        assert_eq!(resolve_run_dir(&root.join("deck.md")).unwrap(), root);
        assert_eq!(resolve_run_dir(&root.join("x/../deck.md")).unwrap(), root);
        assert!(not_a_run(&root.join("run.json")));
    }

    #[test]
    fn the_plugin_folder_is_the_nearest_folder_above_the_cli_holding_the_plugins_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = dir.path().join("lead hand plugin");
        fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        fs::write(plugin.join(".claude-plugin/plugin.json"), "{}\n").unwrap();
        // A manifest folder with no manifest above the CLI is not a plugin folder.
        fs::create_dir_all(plugin.join("bin/.claude-plugin")).unwrap();
        for bin in ["bin/darwin-arm64/leadhand", "target/release/leadhand"] {
            let cli = plugin.join(bin);
            fs::create_dir_all(cli.parent().unwrap()).unwrap();
            fs::write(&cli, "").unwrap();
            assert_eq!(plugin_root(&cli).unwrap(), plugin, "{bin}");
        }
        let loose = dir.path().join("loose/leadhand");
        fs::create_dir_all(loose.parent().unwrap()).unwrap();
        fs::write(&loose, "").unwrap();
        assert_eq!(
            plugin_root(&loose).unwrap_err().message,
            "cannot find the leadhand plugin folder; pass --plugin-dir"
        );
    }

    #[test]
    fn the_guards_variables_turn_signing_off_after_the_operators_git_config_entries() {
        let vars = |launcher: &[(&str, &str)], carried: &[(&str, &str)]| {
            let os = |pairs: &[(&str, &str)]| -> Vec<(OsString, OsString)> {
                pairs
                    .iter()
                    .map(|(k, v)| ((*k).into(), (*v).into()))
                    .collect()
            };
            guard_env(&SessionEnv::new(os(launcher), &os(carried)))
        };
        // `params`: the `GIT_CONFIG_PARAMETERS` the signing-off entries follow.
        let want = |first: u32, params: &str| -> Vec<(OsString, OsString)> {
            let mut out: Vec<(OsString, OsString)> = vec![
                ("CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH".into(), "1".into()),
                ("GIT_NO_REPLACE_OBJECTS".into(), "1".into()),
            ];
            for (i, key) in ["commit.gpgsign", "tag.gpgsign"].iter().enumerate() {
                let n = first + i as u32;
                out.push((format!("GIT_CONFIG_KEY_{n}").into(), (*key).into()));
                out.push((format!("GIT_CONFIG_VALUE_{n}").into(), "false".into()));
            }
            out.push(("GIT_CONFIG_COUNT".into(), (first + 2).to_string().into()));
            out.push((
                "GIT_CONFIG_PARAMETERS".into(),
                format!("{params}'commit.gpgsign=false' 'tag.gpgsign=false'").into(),
            ));
            out
        };
        assert_eq!(vars(&[], &[]).unwrap(), want(0, ""));
        assert_eq!(vars(&[("GIT_CONFIG_COUNT", "")], &[]).unwrap(), want(0, ""));
        assert_eq!(
            vars(&[("GIT_CONFIG_COUNT", "1")], &[]).unwrap(),
            want(1, "")
        );
        // The operator's settings' `env` is set over the launcher's: its count is the one.
        assert_eq!(
            vars(&[("GIT_CONFIG_COUNT", "1")], &[("GIT_CONFIG_COUNT", "3")]).unwrap(),
            want(3, "")
        );
        // Git reads `GIT_CONFIG_PARAMETERS` after the counted entries: signing goes off after
        // the operator's there too, the settings' `env` again over the launcher's.
        let on = "'commit.gpgsign=true'";
        assert_eq!(
            vars(&[("GIT_CONFIG_PARAMETERS", on)], &[]).unwrap(),
            want(0, &format!("{on} "))
        );
        assert_eq!(
            vars(
                &[("GIT_CONFIG_PARAMETERS", "'a.b=c'")],
                &[("GIT_CONFIG_PARAMETERS", on)]
            )
            .unwrap(),
            want(0, &format!("{on} "))
        );
        assert_eq!(
            vars(&[("GIT_CONFIG_PARAMETERS", "")], &[]).unwrap(),
            want(0, "")
        );
        // A count that isn't plain digits, which Git reads as another or refuses: the
        // launch can't be sure its entries come after the operator's.
        for bad in ["x", "-1", " 2", "1x"] {
            let e = vars(&[("GIT_CONFIG_COUNT", bad)], &[]).unwrap_err();
            assert!(e.message.contains("GIT_CONFIG_COUNT"), "{}", e.message);
            assert!(e.message.contains(&format!("{bad:?}")), "{}", e.message);
        }
    }

    #[test]
    fn tools_inside_the_workspace_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(ws.join("bin")).unwrap();
        let outside = dir.path().join("ws2/leadhand");
        assert_eq!(tools_inside(&ws, &outside, None), None);
        let inside = ws.join("bin/leadhand");
        let problem = tools_inside(&ws, &inside, None).unwrap();
        assert!(problem.starts_with("the leadhand CLI ("), "{problem}");
        assert!(
            problem.ends_with("install leadhand outside that repository, or run in a worktree")
        );
        let problem = tools_inside(&ws, &outside, Some(&ws)).unwrap();
        assert!(problem.starts_with("--plugin-dir ("), "{problem}");
    }
}
