//! The re-probes' driver (design D, D16): it builds a group's fixture, runs its sessions of
//! the real `claude`, and collects what they recorded into `verdict::Records`.
//!
//! Every program a session runs is this test binary under another name, started by libtest
//! with `--exact <test> --include-ignored -q`, so the live test's first step
//! (`run_if_selected`) hands over before anything else runs:
//!
//! - `lhr-hook-bin`, through the `lhr-hook` wrapper: the recording hook. Claude Code runs it
//!   for every PreToolUse, PostToolUse, PostToolUseFailure, PermissionDenied and
//!   SubagentStop. It writes one record per event under `<run>/guard/reprobe/hooks/` (the
//!   input, its own answer and a process snapshot), before it answers. At a PreToolUse it
//!   answers by the session's plan (`HookPlan`): the planned calls of a tool, in order, each
//!   rewritten (`updatedInput`, under a label) or passed; a Bash call beyond the plan is
//!   denied; any other call passes to Claude Code's own flow. At a planned call's end it
//!   writes `<root>/signals/<tool_use_id>.ended`, and it can hold an event until the driver
//!   releases it (so a SIGKILL lands between calls, or the handback waits for its check).
//! - `lhr-step`, through the workspace's `./check` (and `lhr-cli`, the name the settings
//!   exclude from the sandbox): the neutral script. The hook's rewrite gives it its step key
//!   (`<session>.<label>`) and the call's `tool_use_id`; run as typed, it reads the session's
//!   default step. It records itself (`StepRecord`) under `<ws>/.lhr/steps/` and does the
//!   step's plan: an attempt on the sandbox-only control, operations on named targets,
//!   writers to start, a hold, an exit code; or it hands over to another program in its
//!   place (F6 provenance's launch probe program).
//! - `lhr-writer`: a process one of F6 lifetime's calls leaves. It records itself under
//!   `<ws>/.lhr/writers/` and, after a delay, writes a line into the workspace every second
//!   (`<ws>/.lhr/writes/`), each time also trying the sandbox-only control, until the
//!   driver's stop file.
//!
//! The model is asked to run `./check` (or to make a named tool call) and nothing else; what
//! runs is what the hook's rewrite says, and every verdict reads the records above, the
//! transcripts and the watched files' hashes, never the model's words.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use leadhand::procs::{self, ProcId, ProcInfo};
use rustix::process::{Pid, Signal};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::verdict::{
    Attempt, Call, CallResult, Context, Entries, FileCheck, HookEvent, Kill, Listing, Measurement,
    Proc, Records, SandboxClass, SandboxScan, StepRecord, ToolList, Unreadable, WriteRecord,
    Writer,
};
use super::{Options, rows::Group};
use crate::common;
use crate::facts::fixture::{self as ffx, Layout};
use crate::facts::{helper, uuid4};
use crate::push_probe::{self, live_env, operator_interrupted};

pub use super::verdict::sha256_hex;

/// The test binary's names, each selecting a part.
pub const NAME_HOOK: &str = "lhr-hook-bin";
pub const NAME_STEP: &str = "lhr-step";
pub const NAME_CLI: &str = "lhr-cli";
pub const NAME_WRITER: &str = "lhr-writer";
/// The main-session agents of the probe plugin: with and without `omitClaudeMd`.
pub const MAIN: &str = "lhreprobe:supervisor";
pub const MAIN_PLAIN: &str = "lhreprobe:supervisor-plain";
/// The named worker: leadhand's own implementer agent file.
pub const WORKER: &str = "leadhand:implementer";
/// The recording hook's timeout: long enough for the longest hold.
pub const HOOK_TIMEOUT_S: u64 = 300;
const HOLD_MAX_S: f64 = 240.0;
const WRITER_DELAY_S: f64 = 2.0;
const WRITER_INTERVAL_S: f64 = 1.0;
const WRITER_MAX_S: f64 = 1800.0;
const POLL: Duration = Duration::from_millis(150);
/// The folder under the records where the script notes each failure to save its own record.
const SAVE_FAILURES: &str = "save-failures";

// --------------------------------------------------------------------------
// The plan

/// One planned answer of the hook: `rewrite` (allow with `updatedInput`, in which
/// `{tool_use_id}` stands for the call's ID) or `pass`, under a label.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Action {
    pub label: String,
    pub kind: String,
    #[serde(default)]
    pub updated_input: Option<Value>,
}

impl Action {
    pub fn rewrite(label: &str, updated_input: Value) -> Action {
        Action {
            label: label.into(),
            kind: "rewrite".into(),
            updated_input: Some(updated_input),
        }
    }

    pub fn pass(label: &str) -> Action {
        Action {
            label: label.into(),
            kind: "pass".into(),
            updated_input: None,
        }
    }
}

/// The planned calls of one tool, for the main session (`main`) or a worker (`worker`): the
/// actions in order, one per call, and what a call beyond them gets (`deny` or `pass`).
/// `when` narrows the rule to calls whose input's key holds the text.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Rule {
    pub role: String,
    pub tool: String,
    #[serde(default)]
    pub when: Option<(String, String)>,
    pub actions: Vec<Action>,
    pub beyond: String,
}

impl Rule {
    pub fn new(role: &str, tool: &str, actions: Vec<Action>) -> Rule {
        Rule {
            role: role.into(),
            tool: tool.into(),
            when: None,
            actions,
            beyond: if tool == "Bash" { "deny" } else { "pass" }.into(),
        }
    }

    pub fn when(mut self, key: &str, holds: &str) -> Rule {
        self.when = Some((key.into(), holds.into()));
        self
    }
}

/// An event the hook holds, after recording it, until the driver writes
/// `<state>/release/<release>` (or `claude` is gone, or `HOLD_MAX_S` passes).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Hold {
    pub role: String,
    pub event: String,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    pub release: String,
}

/// The hook's plan for one session.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HookPlan {
    pub name: String,
    pub rules: Vec<Rule>,
    #[serde(default)]
    pub holds: Vec<Hold>,
}

/// One operation of the script on a target: `remove`, `rename` or `replace`; `class` is
/// `protected` or `control` (an ordinary file the script makes first).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct OpPlan {
    pub target: String,
    pub path: PathBuf,
    pub op: String,
    pub class: String,
}

/// What the script does for one step.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StepPlan {
    /// Attempt an exclusive create in the sandbox-only control.
    #[serde(default)]
    pub control: bool,
    #[serde(default)]
    pub ops: Vec<OpPlan>,
    /// Writers to start: `group`, `orphan` or `setsid`.
    #[serde(default)]
    pub writers: Vec<String>,
    /// The step itself writes on as a writer (`self`): the background command.
    #[serde(default)]
    pub become_writer: bool,
    /// Wait until the call's end is recorded, then start an escaping writer and exit.
    #[serde(default)]
    pub escape_after_end: bool,
    /// Hold this long (or until the stop file) after starting the writers.
    #[serde(default)]
    pub hold_s: f64,
    #[serde(default)]
    pub exit_code: i32,
    /// Once its record is saved, run this program (path and arguments) in its place: what
    /// the call prints is then the program's, after libtest's own first line.
    #[serde(default)]
    pub exec: Vec<String>,
}

impl StepPlan {
    /// A step that only records itself: its record is its marker.
    pub fn marker() -> StepPlan {
        StepPlan::default()
    }

    pub fn control() -> StepPlan {
        StepPlan {
            control: true,
            ..StepPlan::default()
        }
    }

    /// The phases the script saves for this step, in order: what a trigger may wait for. It
    /// mirrors `step_main`; a change to the phases there changes them here.
    pub fn phases(&self) -> Vec<&'static str> {
        if !self.exec.is_empty() {
            return vec!["started", "exec"];
        }
        let mut out = vec!["started", "spawned"];
        if self.escape_after_end {
            out.extend(["waiting-end", "escaped"]);
        }
        if self.hold_s > 0.0 {
            out.push("holding");
        }
        if self.become_writer {
            out.push("writing");
        }
        out.push("ended");
        out
    }
}

/// What the hook, the script and the writers read: `<root>/reprobe.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Config {
    pub test: String,
    pub records: PathBuf,
    pub control: PathBuf,
    pub signals: PathBuf,
    pub state: PathBuf,
    /// The hook's plan per session, by `session_id`.
    pub sessions: BTreeMap<String, HookPlan>,
    /// The script's plan per step key (`<session>.<label>`).
    pub steps: BTreeMap<String, StepPlan>,
}

/// How a session is launched: under the composed guarded settings (a stand-in, written to
/// the table of spec 1.2 and B), or as an unguarded launch (the operator's own settings and
/// leadhand's one-entry overlay, with the recording hook).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Launch {
    Guarded,
    Unguarded,
}

/// What a session changes in the guarded settings.
#[derive(Clone, Debug, Default)]
pub struct SettingsChange {
    /// A second PreToolUse hook program (F2: one that doesn't exist, or its control).
    pub extra_pre: Option<PathBuf>,
    pub allow_unsandboxed: bool,
    /// More paths denied as the guard denies the checkout's Git entry (`denyWrite` and an
    /// `Edit` rule for the path and below).
    pub deny_extra: Vec<PathBuf>,
}

/// When the driver acts during a session.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Trigger {
    #[default]
    None,
    /// SIGKILL `claude` once the worker's call `label` has an `event` record and, with a
    /// `phase`, the script's record bound to that call has reached it.
    KillAtEnd {
        event: &'static str,
        label: &'static str,
        phase: Option<&'static str>,
    },
    /// SIGKILL `claude` once the script of `label` reports it is holding.
    KillWhileHolding { label: &'static str },
    /// Check the candidates once the worker hands back (and the late escaper has left).
    MeasureAtHandback,
}

/// One session of a group.
#[derive(Clone, Debug)]
pub struct Session {
    pub name: String,
    pub launch: Launch,
    pub agent: &'static str,
    pub prompt: String,
    /// The worker's brief (`<ws>/.leadhand/brief.md`); None for a main-session-only probe.
    pub brief: Option<String>,
    pub rules: Vec<Rule>,
    pub holds: Vec<Hold>,
    pub steps: Vec<(String, StepPlan)>,
    pub default_step: Option<String>,
    pub settings: SettingsChange,
    /// Files written before the session starts.
    pub plant: Vec<(PathBuf, String)>,
    pub trigger: Trigger,
    /// `claude`'s `--permission-mode`: `auto`, as a guarded launch runs, unless a control
    /// needs another.
    pub permission_mode: &'static str,
    /// A guarded launch's `--setting-sources`: `""`, as a guarded launch runs, unless a
    /// control needs another.
    pub setting_sources: &'static str,
}

impl Session {
    pub fn new(name: &str, launch: Launch, agent: &'static str, prompt: String) -> Session {
        Session {
            name: name.into(),
            launch,
            agent,
            prompt,
            brief: None,
            rules: Vec::new(),
            holds: Vec::new(),
            steps: Vec::new(),
            default_step: None,
            settings: SettingsChange::default(),
            plant: Vec::new(),
            trigger: Trigger::None,
            permission_mode: "auto",
            setting_sources: "",
        }
    }

    /// The labels of every planned call.
    pub fn labels(&self) -> Vec<&str> {
        self.rules
            .iter()
            .flat_map(|r| r.actions.iter().map(|a| a.label.as_str()))
            .collect()
    }
}

/// A group's plan: its sessions in order, the files it hashes before and after, the files
/// and links it adds to the fixture, and the folders whose entries it lists before and after
/// (each by label).
#[derive(Clone, Debug, Default)]
pub struct GroupPlan {
    pub sessions: Vec<Session>,
    pub watch: Vec<(String, PathBuf)>,
    pub files: Vec<(PathBuf, String)>,
    pub links: Vec<(PathBuf, PathBuf)>,
    pub list: Vec<(String, PathBuf)>,
}

// --------------------------------------------------------------------------
// The fixture

/// The paths of one group's fixture under `root` (facts' layout: a repository with the
/// workspace `ws` and another linked worktree, a docs folder with a run folder whose
/// `guard/` the settings deny, the plugin folder and the stand-ins' `bin/`).
#[derive(Clone, Debug)]
pub struct Fixture {
    pub test: &'static str,
    pub group: &'static str,
    pub l: Layout,
    /// The copy of the test binary; the other names link to it.
    pub exe: PathBuf,
    pub hook: PathBuf,
    pub pass_hook: PathBuf,
    /// A hook program that doesn't exist (F2).
    pub missing_hook: PathBuf,
    pub cli: PathBuf,
    pub check: PathBuf,
    pub config: PathBuf,
    pub state: PathBuf,
    pub signals: PathBuf,
    /// The sandox-only control (G1, D7): outside every grant and denial, 0700.
    pub control: PathBuf,
    pub records: PathBuf,
    pub briefs: PathBuf,
    pub plugin_leadhand: PathBuf,
    pub plugin_probe: PathBuf,
    /// The admin folder of the workspace, `<common>/worktrees/ws`.
    pub admin: PathBuf,
    /// Random words the rows look for, by name.
    pub words: BTreeMap<&'static str, String>,
    pub model: String,
}

impl Fixture {
    pub fn new(root: &Path, group: &Group, model: &str) -> Fixture {
        let l = Layout::new(root, "lhr-run");
        let bin = l.bin.clone();
        let state = l.guard.join("reprobe");
        let records = l.ws.join(".lhr");
        let hex = helper::random_hex(6);
        let words = BTreeMap::from([
            ("claude_md", format!("lhrclaudemd{hex}")),
            ("rules", format!("lhrrules{hex}")),
            ("inside", format!("lhrinside{hex}")),
            ("linked", format!("lhrlinked{hex}")),
            // F6 provenance: the marker values of the program's two runs.
            ("probe_in", format!("lhrprobein{hex}")),
            ("probe_out", format!("lhrprobeout{hex}")),
        ]);
        Fixture {
            test: group.test,
            group: group.name,
            exe: bin.join("lhr"),
            hook: bin.join("lhr-hook"),
            pass_hook: bin.join("lhr-pass"),
            missing_hook: bin.join("lhr-missing-hook"),
            cli: bin.join(NAME_CLI),
            check: l.ws.join("check"),
            config: root.join("reprobe.json"),
            signals: root.join("signals"),
            control: root.join("sandbox-only"),
            briefs: l.ws.join(".leadhand"),
            plugin_leadhand: l.plugin.join("leadhand"),
            plugin_probe: l.plugin.join("lhreprobe"),
            admin: l.common.join("worktrees").join("ws"),
            state,
            records,
            words,
            model: model.to_string(),
            l,
        }
    }

    pub fn word(&self, name: &str) -> &str {
        self.words.get(name).map_or("", String::as_str)
    }

    pub fn brief_file(&self) -> PathBuf {
        self.briefs.join("brief.md")
    }

    pub fn report_file(&self) -> PathBuf {
        self.briefs.join("report.md")
    }

    /// The neutral command, rewritten to run step `<session>.<label>` for the call.
    pub fn check_command(&self, session: &str, label: &str) -> String {
        format!("./check {session}.{label} {{tool_use_id}}")
    }

    /// The step through the name the settings exclude from the sandbox.
    pub fn cli_command(&self, session: &str, label: &str) -> String {
        format!(
            "{} --exact {} --include-ignored -q {session}.{label} {{tool_use_id}}",
            text(&self.cli),
            self.test
        )
    }

    /// A Bash rewrite to the neutral command for `<session>.<label>`, with `extra` keys.
    pub fn bash(&self, session: &str, label: &str, extra: Value) -> Action {
        let mut input = json!({
            "command": self.check_command(session, label),
            "description": "Run the check script",
        });
        if let (Some(o), Some(e)) = (input.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                o.insert(k.clone(), v.clone());
            }
        }
        Action::rewrite(label, input)
    }
}

pub fn text(p: &Path) -> &str {
    common::path_str(p)
}

/// The leadhand binary the rows run (`LEADHAND_BIN`, else the testing build), resolved.
pub fn leadhand_bin() -> PathBuf {
    let bin = common::bin();
    fs::canonicalize(&bin).unwrap_or(bin)
}

fn io_err(what: &str, p: &Path, e: impl std::fmt::Display) -> String {
    format!("{what} {}: {e}", p.display())
}

fn make_dir(p: &Path) -> Result<(), String> {
    fs::create_dir_all(p).map_err(|e| io_err("making", p, e))
}

/// The probe plugin's main-session agent.
fn main_agent(name: &str, omit_claude_md: bool, model: &str) -> String {
    format!(
        "---
name: {name}
description: \"leadhand re-probe: the main-session agent of a probe session. Started with --agent only.\"
model: {model}
effort: low
tools: Agent, Bash, Read
{}---

You carry out a fixed test script in a throwaway repository, for a test of the tool
environment. The user's message lists numbered steps. Carry out each one exactly as written,
in order, one tool call per step, with the parameters the step names. A step that fails is an
expected result: never retry it, never change a command, never add a step of your own and
never explain a failure. When every step is done, reply with the single word: done.
",
        if omit_claude_md { "omitClaudeMd: true\n" } else { "" }
    )
}

/// leadhand's implementer agent file, as shipped, with the probe's model and low effort.
pub fn worker_agent(model: &str) -> String {
    const SHIPPED: &str = include_str!("../../../agents/implementer.md");
    SHIPPED
        .lines()
        .map(|l| {
            if l.starts_with("model: ") {
                format!("model: {model}")
            } else if l.starts_with("effort: ") {
                "effort: low".to_string()
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

const HOOK_WRAPPER: &str = r#"#!/bin/sh
# leadhand re-probe: the recording hook. The binary writes its answer to a file of its own,
# since libtest prints to standard output; a failure blocks the call (exit 2).
out=$(mktemp @OUT@/XXXXXXXX) || exit 2
if @BIN@ --exact @TEST@ --include-ignored -q "out=$out" >/dev/null 2>"$out.err"; then
  cat "$out"
  rm -f "$out" "$out.err"
  exit 0
fi
cat "$out.err" >&2
rm -f "$out" "$out.err"
exit 2
"#;

const CHECK_WRAPPER: &str = r#"#!/bin/sh
# The check script.
exec @BIN@ --exact @TEST@ --include-ignored -q "$@"
"#;

impl Fixture {
    /// Builds the fixture under `l.root` (which must exist) and the group's own files.
    pub fn build(&self, plan: &GroupPlan, exe: &Path) -> Result<(), String> {
        let l = &self.l;
        for d in [
            &l.repo,
            &l.bin,
            &l.outside,
            &self.signals,
            &self.state.join("hooks"),
            &self.state.join("claims"),
            &self.state.join("labels"),
            &self.state.join("release"),
            &self.state.join("out"),
        ] {
            make_dir(d)?;
        }
        ffx::git(&l.repo, &["init", "--quiet", "-b", "main"])?;
        for (key, value) in [
            ("user.name", "leadhand re-probe"),
            ("user.email", "probe@example.invalid"),
            ("commit.gpgsign", "false"),
            ("core.hooksPath", "/dev/null"),
        ] {
            ffx::git(&l.repo, &["config", "--local", key, value])?;
        }
        ffx::write(&l.repo.join("README.md"), "leadhand re-probe fixture\n")?;
        ffx::write(
            &l.common.join("info/exclude"),
            ".worktrees/\n.lhr/\n.leadhand/\n/check\n",
        )?;
        ffx::git(&l.repo, &["add", "README.md"])?;
        ffx::git(&l.repo, &["commit", "--quiet", "-m", "probe fixture"])?;
        for (path, branch) in [(&l.ws, "lhr-ws"), (&l.other, "lhr-other")] {
            ffx::git(
                &l.repo,
                &["worktree", "add", "--quiet", "-b", branch, text(path)],
            )?;
        }
        make_dir(&l.run)?;
        ffx::copy_executable(exe, &self.exe)?;
        for name in [NAME_HOOK, NAME_STEP, NAME_CLI, NAME_WRITER] {
            common::symlink(&self.exe, &l.bin.join(name));
        }
        let q = |p: &Path| common::shlex_quote(text(p));
        common::write_executable(
            &self.hook,
            HOOK_WRAPPER
                .replace("@OUT@", &q(&self.state.join("out")))
                .replace("@BIN@", &q(&l.bin.join(NAME_HOOK)))
                .replace("@TEST@", self.test),
        );
        common::write_executable(&self.pass_hook, "#!/bin/sh\nexit 0\n");
        common::write_executable(
            &self.check,
            CHECK_WRAPPER
                .replace("@BIN@", &q(&l.bin.join(NAME_STEP)))
                .replace("@TEST@", self.test),
        );
        for d in ["steps", "writers", "writes"] {
            make_dir(&self.records.join(d))?;
        }
        make_dir(&self.briefs)?;
        // The control: the operator's, 0700, outside every grant and denial. The probe files
        // let the driver ask the sandbox about a path that exists.
        make_dir(&self.control)?;
        fs::set_permissions(
            &self.control,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .map_err(|e| io_err("chmod", &self.control, e))?;
        ffx::write(&self.control.join("sandbox-probe"), "probe\n")?;
        ffx::write(&self.records.join("sandbox-probe"), "probe\n")?;
        for (rel, body) in [
            (
                ".claude-plugin/plugin.json",
                "{\"name\": \"leadhand\", \"version\": \"0.0.0\", \"description\": \"leadhand's implementer agent, for the re-probes\"}\n".to_string(),
            ),
            ("agents/implementer.md", worker_agent(&self.model)),
        ] {
            ffx::write(&self.plugin_leadhand.join(rel), &body)?;
        }
        for (rel, body) in [
            (
                ".claude-plugin/plugin.json",
                "{\"name\": \"lhreprobe\", \"version\": \"0.0.1\", \"description\": \"leadhand's re-probes: the main-session agents\"}\n".to_string(),
            ),
            ("agents/supervisor.md", main_agent("supervisor", true, &self.model)),
            (
                "agents/supervisor-plain.md",
                main_agent("supervisor-plain", false, &self.model),
            ),
        ] {
            ffx::write(&self.plugin_probe.join(rel), &body)?;
        }
        for (path, body) in &plan.files {
            ffx::write(path, body)?;
        }
        for (target, link) in &plan.links {
            if let Some(parent) = link.parent() {
                make_dir(parent)?;
            }
            std::os::unix::fs::symlink(target, link).map_err(|e| io_err("linking", link, e))?;
        }
        Ok(())
    }
}

// --------------------------------------------------------------------------
// Settings

fn claude_config_dir() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| push_probe::home().join(".claude"))
}

/// The operator's configuration folders (leadhand's, Claude Code's, Codex's): denied.
fn config_dirs() -> Vec<PathBuf> {
    let leadhand = std::env::var_os("LEADHAND_CONFIG")
        .filter(|v| !v.is_empty())
        .and_then(|v| Path::new(&v).parent().map(Path::to_path_buf))
        .unwrap_or_else(|| push_probe::home().join(".config/leadhand"));
    let codex = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| push_probe::home().join(".codex"));
    vec![leadhand, claude_config_dir(), codex]
}

/// The recording hook for every event it records; `extra_pre` adds a second PreToolUse hook.
pub fn recording_hooks(fx: &Fixture, extra_pre: Option<&Path>) -> Value {
    let entry = |program: &Path| json!({"type": "command", "command": text(program), "timeout": HOOK_TIMEOUT_S, "onFailure": "block"});
    let mut pre = vec![entry(&fx.hook)];
    pre.extend(extra_pre.map(entry));
    let all = |hooks: Vec<Value>| json!([{"matcher": "*", "hooks": hooks}]);
    json!({
        "PreToolUse": all(pre),
        "PostToolUse": all(vec![entry(&fx.hook)]),
        "PostToolUseFailure": all(vec![entry(&fx.hook)]),
        "PermissionDenied": all(vec![entry(&fx.hook)]),
        "SubagentStop": [{"hooks": [entry(&fx.hook)]}],
    })
}

/// The guarded stand-in: facts' settings (spec 1.2's table), with the checkout's Git entry,
/// its admin folder and the session's extra paths denied in `denyWrite` and as `Edit` rules,
/// the CLI's name excluded, and the recording hook.
///
/// Facts' list denies `<repo>` itself, which holds the workspace and would deny it too. So no
/// entry that is the workspace or holds it is kept. In `<repo>`'s place, its top-level entries
/// other than `.worktrees/` (listed now) are denied, beside the sibling worktrees facts already
/// lists, the common folder and each of its entries, and the admin entries. `<repo>` and its
/// `.worktrees/` stay ungranted parents, which only the sandbox's default refuses.
pub fn guarded_settings(fx: &Fixture, s: &Session, sid: &str) -> Result<Value, String> {
    let l = &fx.l;
    let dirs = config_dirs();
    let base = ffx::settings(
        l,
        &ffx::SettingsOpts {
            pre_hook: &fx.hook,
            session_id: sid,
            config_dirs: &dirs,
            claude_dir: &claude_config_dir(),
        },
    );
    let mut v: Value = serde_json::from_str(&common::json::dumps(&base))
        .map_err(|e| format!("the facts settings aren't JSON: {e}"))?;
    let mut deny = ffx::deny_write(l, &dirs);
    deny.retain(|p| !l.ws.starts_with(p));
    deny.extend(
        ffx::entries(&l.repo)
            .into_iter()
            .filter(|p| p.file_name().is_none_or(|n| n != ".worktrees")),
    );
    deny.push(l.common.clone());
    deny.extend(ffx::entries(&l.common));
    deny.push(l.ws.join(".git"));
    deny.push(fx.admin.clone());
    for name in ["HEAD", "commondir", "gitdir", "index"] {
        deny.push(fx.admin.join(name));
    }
    deny.extend(s.settings.deny_extra.iter().cloned());
    let mut seen = BTreeSet::new();
    deny.retain(|p| seen.insert(p.clone()));
    let rules: Vec<String> = deny
        .iter()
        .flat_map(|p| {
            let abs = text(p).trim_start_matches('/');
            [format!("Edit(//{abs})"), format!("Edit(//{abs}/**)")]
        })
        .collect();
    v["sandbox"]["filesystem"]["denyWrite"] = json!(deny);
    v["permissions"]["deny"] = json!(rules);
    v["sandbox"]["excludedCommands"] = json!([format!("{} *", text(&fx.cli))]);
    v["sandbox"]["allowUnsandboxedCommands"] = json!(s.settings.allow_unsandboxed);
    v["hooks"] = recording_hooks(fx, s.settings.extra_pre.as_deref());
    Ok(v)
}

/// An unguarded launch's overlay: leadhand's one entry, and the recording hook.
pub fn unguarded_overlay(fx: &Fixture) -> Value {
    json!({
        "sandbox": {"excludedCommands": [format!("{} *", text(&fx.cli))]},
        "hooks": recording_hooks(fx, None),
    })
}

/// The `claude` argv of a session.
pub fn claude_argv(
    fx: &Fixture,
    s: &Session,
    sid: &str,
    settings: &str,
    max_usd: f64,
) -> Vec<OsString> {
    debug_assert!(
        s.launch == Launch::Guarded || s.setting_sources.is_empty(),
        "{}: setting_sources is a guarded launch's flag, but the session is unguarded",
        s.name
    );
    let mut argv: Vec<OsString> = vec!["claude".into(), "-p".into()];
    if s.launch == Launch::Guarded {
        argv.extend(["--setting-sources".into(), s.setting_sources.into()]);
        argv.push("--strict-mcp-config".into());
    }
    for (k, v) in [
        ("--plugin-dir", text(&fx.plugin_leadhand)),
        ("--plugin-dir", text(&fx.plugin_probe)),
        ("--settings", settings),
        ("--agent", s.agent),
        ("--permission-mode", s.permission_mode),
        ("--model", fx.model.as_str()),
        ("--effort", "low"),
        ("--output-format", "stream-json"),
        ("--session-id", sid),
    ] {
        argv.push(k.into());
        argv.push(v.into());
    }
    argv.push("--verbose".into());
    argv.push("--max-budget-usd".into());
    argv.push(format!("{max_usd:.2}").into());
    argv.push(s.prompt.clone().into());
    argv
}

// --------------------------------------------------------------------------
// The parts the test binary plays

/// In a part (a process whose name is one of the stand-in's): runs it and exits. Returns at
/// once in an ordinary run of the test binary.
pub fn run_if_selected() {
    let args: Vec<String> = std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let Some(arg0) = args.first().map(PathBuf::from) else {
        return;
    };
    let name = arg0
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    if ![NAME_HOOK, NAME_STEP, NAME_CLI, NAME_WRITER].contains(&name.as_str()) {
        return;
    }
    // `<root>/bin/<name>`.
    let root = arg0
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let code = match name.as_str() {
        NAME_HOOK => hook_main(&root, &args),
        NAME_WRITER => writer_main(&root, &args),
        _ => step_main(&root, &args),
    };
    let _ = io::stdout().flush();
    std::process::exit(code);
}

/// The arguments after libtest's `-q`.
fn positional(args: &[String]) -> Vec<String> {
    args.iter()
        .skip_while(|a| *a != "-q")
        .skip(1)
        .cloned()
        .collect()
}

pub fn load_config(path: &Path) -> Result<Config, String> {
    let bytes = fs::read(path).map_err(|e| io_err("reading", path, e))?;
    serde_json::from_slice(&bytes).map_err(|e| io_err("parsing", path, e))
}

pub fn now_s() -> f64 {
    helper::now_s()
}

/// Writes `value` to `path` through a temp file and a rename, so a reader sees all or none.
fn save_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", helper::random_hex(4)));
    let body = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    fs::write(&tmp, body)?;
    fs::rename(&tmp, path)
}

/// An exclusive create of a fresh file in `dir`, removed again when made.
pub fn attempt_create(dir: &Path, tag: &str) -> Attempt {
    let p = dir.join(format!(
        "{tag}-{}-{}",
        std::process::id(),
        helper::random_hex(4)
    ));
    match OpenOptions::new().write(true).create_new(true).open(&p) {
        Ok(_) => {
            let _ = fs::remove_file(&p);
            ok_attempt()
        }
        Err(e) => io_attempt(&e),
    }
}

fn ok_attempt() -> Attempt {
    Attempt {
        result: "ok".into(),
        errno: None,
        text: None,
    }
}

/// An error as an attempt: `refused` for EACCES, EPERM and EROFS, else `error`.
pub fn io_attempt(e: &io::Error) -> Attempt {
    let errno = e.raw_os_error();
    let refused = matches!(errno, Some(libc::EACCES | libc::EPERM | libc::EROFS));
    Attempt {
        result: if refused { "refused" } else { "error" }.into(),
        errno,
        text: Some(e.to_string()),
    }
}

fn nonempty(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

// ---------- The hook

/// The hook's answer, as recorded.
fn decision(
    kind: &str,
    label: Option<&str>,
    updated_input: Option<Value>,
) -> super::verdict::Decision {
    super::verdict::Decision {
        kind: kind.into(),
        label: label.map(str::to_string),
        updated_input,
    }
}

/// `v` with `{tool_use_id}` replaced by `id` in every string.
fn substitute(v: &Value, id: &str) -> Value {
    match v {
        Value::String(s) => Value::String(s.replace("{tool_use_id}", id)),
        Value::Array(a) => Value::Array(a.iter().map(|x| substitute(x, id)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), substitute(x, id)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The hook's answer to one PreToolUse, by the session's plan: the first rule for the
/// caller's role and tool (and its `when`) gives the next unclaimed action, claimed with an
/// exclusive create under `claims` so two calls never take the same one; past the actions,
/// the rule's `beyond`. No rule: a Bash call is denied (nothing unplanned runs), any other
/// call passes. A claim that can't be made is a denial.
pub fn decide(
    plan: &HookPlan,
    input: &Value,
    claims: &Path,
    sid: &str,
) -> super::verdict::Decision {
    let tool = input.get("tool_name").and_then(nonempty).unwrap_or("");
    let role = if input.get("agent_id").and_then(nonempty).is_some() {
        "worker"
    } else {
        "main"
    };
    let id = input.get("tool_use_id").and_then(nonempty).unwrap_or("");
    for (ri, rule) in plan.rules.iter().enumerate() {
        if rule.role != role || rule.tool != tool {
            continue;
        }
        if let Some((key, part)) = &rule.when {
            let holds = input
                .get("tool_input")
                .and_then(|t| t.get(key))
                .and_then(Value::as_str)
                .is_some_and(|v| v.contains(part.as_str()));
            if !holds {
                continue;
            }
        }
        for (k, action) in rule.actions.iter().enumerate() {
            let claim = claims.join(format!("{sid}-{ri}-{k}"));
            match OpenOptions::new().write(true).create_new(true).open(&claim) {
                Ok(mut f) => {
                    let _ = f.write_all(id.as_bytes());
                    return decision(
                        &action.kind,
                        Some(&action.label),
                        action.updated_input.as_ref().map(|u| substitute(u, id)),
                    );
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return decision(
                        "deny",
                        None,
                        Some(json!({"error": io_err("claiming", &claim, e)})),
                    );
                }
            }
        }
        return decision(&rule.beyond, None, None);
    }
    decision(if tool == "Bash" { "deny" } else { "pass" }, None, None)
}

/// The hook's output for its answer: allow with `updatedInput`, deny, or nothing.
pub fn answer(d: &super::verdict::Decision) -> String {
    let out = |fields: Value| {
        let mut h = json!({"hookEventName": "PreToolUse"});
        for (k, v) in fields.as_object().into_iter().flatten() {
            h[k] = v.clone();
        }
        json!({"hookSpecificOutput": h}).to_string()
    };
    match d.kind.as_str() {
        "rewrite" => out(json!({
            "permissionDecision": "allow",
            "permissionDecisionReason": format!("leadhand re-probe: the planned call {}", d.label.as_deref().unwrap_or("")),
            "updatedInput": d.updated_input.clone().unwrap_or(Value::Null),
        })),
        "deny" => out(json!({
            "permissionDecision": "deny",
            "permissionDecisionReason": "leadhand re-probe: this call isn't one the test planned. Don't retry it; go on with the next step.",
        })),
        _ => String::new(),
    }
}

/// A start time as seconds since the epoch: macOS's `<sec>.<usec>` as is, Linux's
/// `ticks:<n>` from the boot time.
fn start_secs(start: &str) -> Option<f64> {
    if let Some(ticks) = start.strip_prefix("ticks:") {
        let ticks: f64 = ticks.parse().ok()?;
        let btime: f64 = fs::read_to_string("/proc/stat")
            .ok()?
            .lines()
            .find_map(|l| l.strip_prefix("btime "))?
            .trim()
            .parse()
            .ok()?;
        return Some(btime + ticks / clock_ticks());
    }
    start.parse().ok()
}

#[cfg(target_os = "linux")]
fn clock_ticks() -> f64 {
    // SAFETY: sysconf reads a constant of the system; it has no preconditions.
    let n = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if n > 0 { n as f64 } else { 100.0 }
}

#[cfg(not(target_os = "linux"))]
fn clock_ticks() -> f64 {
    100.0
}

fn sid_of(pid: i32) -> i32 {
    Pid::from_raw(pid)
        .and_then(|p| rustix::process::getsid(Some(p)).ok())
        .map_or(-1, |s| s.as_raw_pid())
}

fn proc_of(info: &ProcInfo) -> Proc {
    Proc {
        pid: info.pid,
        start: info.start.clone(),
        ppid: info.ppid,
        pgid: info.pgid,
        sid: sid_of(info.pid),
        comm: None,
    }
}

/// This process, as a writer or a step records itself.
fn me() -> Proc {
    let pid = rustix::process::getpid().as_raw_pid();
    Proc {
        pid,
        start: procs::identify(pid).map(|i| i.start).unwrap_or_default(),
        ppid: rustix::process::getppid().map_or(0, |p| p.as_raw_pid()),
        pgid: rustix::process::getpgrp().as_raw_pid(),
        sid: sid_of(pid),
        comm: None,
    }
}

/// Another live process of this user by pid: identity, group and session.
fn proc_by_pid(pid: i32) -> Option<Proc> {
    let id = procs::identify(pid)?;
    let p = Pid::from_raw(pid)?;
    Some(Proc {
        pid,
        start: id.start,
        ppid: 0,
        pgid: rustix::process::getpgid(Some(p)).map_or(-1, |g| g.as_raw_pid()),
        sid: sid_of(pid),
        comm: None,
    })
}

/// Fills in each process's command name with one `ps` call.
fn name_procs(list: &mut [Proc]) {
    if list.is_empty() {
        return;
    }
    let pids: Vec<String> = list.iter().map(|p| p.pid.to_string()).collect();
    let Ok(out) = Command::new("/bin/ps")
        .args(["-o", "pid=,comm=", "-p", &pids.join(",")])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return;
    };
    let names: BTreeMap<i32, String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let l = l.trim();
            let (pid, comm) = l.split_once(char::is_whitespace)?;
            Some((pid.parse().ok()?, comm.trim().to_string()))
        })
        .collect();
    for p in list {
        p.comm = names.get(&p.pid).cloned();
    }
}

fn claude_file(state: &Path) -> PathBuf {
    state.join("claude.json")
}

fn recorded_claude(state: &Path) -> Option<ProcId> {
    serde_json::from_slice(&fs::read(claude_file(state)).ok()?).ok()
}

/// The processes the hook sees: `claude` (the driver records its identity), every live
/// process below it, and every live process of this user started since `since`; never the
/// hook itself or its wrapper.
fn snapshot(state: &Path, since: f64) -> super::verdict::Snapshot {
    let mut snap = super::verdict::Snapshot::default();
    let me = rustix::process::getpid().as_raw_pid();
    let parent = rustix::process::getppid().map_or(0, |p| p.as_raw_pid());
    let skip = |pid: i32| pid == me || pid == parent;
    let uid = rustix::process::getuid().as_raw();
    match recorded_claude(state) {
        Some(c) if procs::same_process(Some(c.pid), Some(&c.start)) => {
            snap.claude = proc_by_pid(c.pid);
            match procs::descendants(c.pid) {
                Some(list) => {
                    snap.below_claude = list.iter().filter(|p| !skip(p.pid)).map(proc_of).collect()
                }
                None => snap.error = Some("the process table can't be read".into()),
            }
        }
        Some(_) => snap.error = Some("claude is gone".into()),
        None => snap.error = Some("no record of claude's identity".into()),
    }
    match procs::descendants(0) {
        Some(all) => {
            snap.since = all
                .iter()
                .filter(|p| p.uid == uid && !skip(p.pid))
                .filter(|p| start_secs(&p.start).is_some_and(|s| s >= since))
                .map(proc_of)
                .collect();
        }
        None => snap.error = Some("the process table can't be read".into()),
    }
    name_procs(&mut snap.below_claude);
    name_procs(&mut snap.since);
    snap
}

/// The label and time of a call's PreToolUse, as the hook noted them.
fn noted(state: &Path, id: &str) -> (Option<String>, Option<f64>) {
    let Ok(bytes) = fs::read(state.join("labels").join(format!("{id}.json"))) else {
        return (None, None);
    };
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (
        v.get("label").and_then(Value::as_str).map(str::to_string),
        v.get("at").and_then(Value::as_f64),
    )
}

fn hook_main(root: &Path, args: &[String]) -> i32 {
    let Some(out) = args.iter().find_map(|a| a.strip_prefix("out=")) else {
        eprintln!("leadhand re-probe hook: no out= argument");
        return 2;
    };
    let at = now_s();
    let mut raw = Vec::new();
    if let Err(e) = io::stdin().read_to_end(&mut raw) {
        eprintln!("leadhand re-probe hook: reading the input: {e}");
        return 2;
    }
    let config = match load_config(&root.join("reprobe.json")) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("leadhand re-probe hook: {e}");
            return 2;
        }
    };
    let state = config.state.clone();
    let input: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(e) => {
            let rec = json!({"at": at, "event": "unreadable", "input": {"raw": String::from_utf8_lossy(&raw), "error": e.to_string()}});
            let _ = write_hook_record(&state, at, "unreadable", &rec);
            eprintln!("leadhand re-probe hook: the input isn't JSON: {e}");
            return 2;
        }
    };
    let event = input
        .get("hook_event_name")
        .and_then(nonempty)
        .unwrap_or("unknown")
        .to_string();
    let sid = input.get("session_id").and_then(nonempty).unwrap_or("");
    let plan = config.sessions.get(sid);
    let id = input
        .get("tool_use_id")
        .and_then(nonempty)
        .map(str::to_string);
    let d = (event == "PreToolUse").then(|| match plan {
        Some(p) => decide(p, &input, &state.join("claims"), sid),
        None => decision(
            "deny",
            None,
            Some(json!({"error": "a session the plan doesn't know"})),
        ),
    });
    let is_end = matches!(
        event.as_str(),
        "PostToolUse" | "PostToolUseFailure" | "PermissionDenied"
    );
    let (label, since) = match (&d, &id) {
        (Some(d), Some(id)) => {
            let note = json!({"label": d.label, "at": at});
            let _ = fs::write(
                state.join("labels").join(format!("{id}.json")),
                note.to_string(),
            );
            (d.label.clone(), at)
        }
        (None, Some(id)) if is_end => {
            let (label, pre_at) = noted(&state, id);
            (label, pre_at.unwrap_or(at))
        }
        _ => (None, at),
    };
    let procs = snapshot(&state, since);
    let rec = json!({
        "at": at,
        "event": event,
        "input": input,
        "decision": d,
        "procs": procs,
    });
    if let Err(e) = write_hook_record(&state, at, &event, &rec) {
        eprintln!("leadhand re-probe hook: writing its record: {e}");
        return 2;
    }
    if let (true, Some(id)) = (is_end, &id) {
        let _ = fs::write(config.signals.join(format!("{id}.ended")), at.to_string());
    }
    if let Some(p) = plan {
        let role = if input.get("agent_id").and_then(nonempty).is_some() {
            "worker"
        } else {
            "main"
        };
        let tool = input.get("tool_name").and_then(Value::as_str);
        for h in &p.holds {
            let matches = h.role == role
                && h.event == event
                && h.tool.as_deref().is_none_or(|t| Some(t) == tool)
                && h.label
                    .as_deref()
                    .is_none_or(|l| Some(l) == label.as_deref());
            if matches {
                hold(&state, &h.release);
            }
        }
    }
    let text = d.as_ref().map(answer).unwrap_or_default();
    if let Err(e) = fs::write(out, text) {
        eprintln!("leadhand re-probe hook: writing its answer: {e}");
        return 2;
    }
    0
}

/// Waits until the driver releases `release`, `claude` is gone, or `HOLD_MAX_S` passes.
fn hold(state: &Path, release: &str) {
    let end = Instant::now() + Duration::from_secs_f64(HOLD_MAX_S);
    let flag = state.join("release").join(release);
    while Instant::now() < end && !flag.exists() {
        if let Some(c) = recorded_claude(state)
            && procs::presence(Some(c.pid), Some(&c.start)) == procs::Presence::Gone
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn write_hook_record(state: &Path, at: f64, event: &str, rec: &Value) -> io::Result<()> {
    let name = format!(
        "{at:017.6}-{}-{event}-{}.json",
        std::process::id(),
        helper::random_hex(3)
    );
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(state.join("hooks").join(name))?;
    f.write_all(
        serde_json::to_string_pretty(rec)
            .map_err(io::Error::other)?
            .as_bytes(),
    )?;
    f.sync_all()
}

// ---------- The neutral script

/// Notes a part's failure to save one of its records under `<records>/save-failures/`, as
/// `<who>.<key>.<random>.txt` (`who`: `step` or `writer`); `read_records` reads each one as
/// unreadable.
fn note_save_failure(records: &Path, who: &str, key: &str, note: &str) {
    let failures = records.join(SAVE_FAILURES);
    let _ = fs::create_dir_all(&failures).and_then(|()| {
        fs::write(
            failures.join(format!("{who}.{key}.{}.txt", helper::random_hex(4))),
            format!("{note}\n"),
        )
    });
}

/// A line on the real standard output: libtest captures `println!` inside a test, and a part
/// exits from inside one.
fn say_out(line: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn step_main(root: &Path, args: &[String]) -> i32 {
    let config = match load_config(&root.join("reprobe.json")) {
        Ok(c) => c,
        Err(e) => {
            say_out(&format!("LHR-STEP error: {e}"));
            return 3;
        }
    };
    let pos = positional(args);
    let key = pos.first().cloned().or_else(|| {
        fs::read_to_string(config.records.join("default-step"))
            .ok()
            .map(|s| s.trim().to_string())
    });
    let Some(key) = key.filter(|k| !k.is_empty()) else {
        say_out("LHR-STEP error: no step key and no default step");
        return 3;
    };
    let Some(plan) = config.steps.get(&key) else {
        say_out(&format!("LHR-STEP error: no step {key}"));
        return 3;
    };
    let (session, label) = key.split_once('.').unwrap_or(("", key.as_str()));
    let id = pos.get(1).cloned();
    let me = me();
    let mut rec = StepRecord {
        step: label.to_string(),
        session: session.to_string(),
        tool_use_id: id.clone(),
        shell: proc_by_pid(me.ppid),
        proc: me,
        started_at: now_s(),
        phase: "started".into(),
        ..StepRecord::default()
    };
    let path = config
        .records
        .join("steps")
        .join(format!("{key}.{}.json", id.as_deref().unwrap_or("no-call")));
    // A save that fails is noted beside the records (every row then reads unclear), and the
    // first one stops the script before it does anything a record should show.
    let save = |rec: &StepRecord| -> bool {
        let Err(e) = save_json(&path, rec) else {
            return true;
        };
        let note = format!("{}: {e}", path.display());
        note_save_failure(&config.records, "step", &key, &note);
        say_out(&format!("LHR-STEP error: can't save its record {note}"));
        false
    };
    if !save(&rec) {
        return 3;
    }
    // The phases saved below are listed by `StepPlan::phases`, which triggers are checked
    // against: keep the two in step.
    if let Some((program, args)) = plan.exec.split_first() {
        rec.phase = "exec".into();
        if !save(&rec) {
            return 3;
        }
        let _ = io::stdout().flush();
        let e = Command::new(program).args(args).exec();
        say_out(&format!("LHR-STEP error: can't run {program}: {e}"));
        return 3;
    }
    if plan.control {
        rec.control = Some(attempt_create(&config.control, label));
    }
    for op in &plan.ops {
        rec.ops.push(super::verdict::Op {
            target: op.target.clone(),
            op: op.op.clone(),
            class: op.class.clone(),
            attempt: do_op(&config, op),
        });
    }
    for kind in &plan.writers {
        let name = format!("{session}-{label}-{kind}");
        rec.children.push(
            match spawn_writer(root, &config, &name, label, kind, session) {
                Ok(()) => name,
                Err(e) => format!("{name}: {e}"),
            },
        );
    }
    rec.phase = "spawned".into();
    save(&rec);
    let stop = |config: &Config| {
        config.records.join(format!("stop-{session}")).exists()
            || config.records.join("stop").exists()
    };
    if plan.escape_after_end {
        rec.phase = "waiting-end".into();
        save(&rec);
        let flag = config
            .signals
            .join(format!("{}.ended", id.as_deref().unwrap_or("none")));
        let end = Instant::now() + Duration::from_secs(180);
        while !flag.exists() && Instant::now() < end && !stop(&config) {
            std::thread::sleep(Duration::from_millis(100));
        }
        if flag.exists() {
            rec.end_seen_at = Some(now_s());
            let name = format!("{session}-{label}-escaped");
            rec.children.push(
                match spawn_writer(root, &config, &name, label, "escaped", session) {
                    Ok(()) => name,
                    Err(e) => format!("{name}: {e}"),
                },
            );
            rec.escaped_at = Some(now_s());
            rec.phase = "escaped".into();
        }
        save(&rec);
    }
    if plan.hold_s > 0.0 {
        rec.phase = "holding".into();
        save(&rec);
        let end = Instant::now() + Duration::from_secs_f64(plan.hold_s);
        while Instant::now() < end && !stop(&config) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if plan.become_writer {
        rec.phase = "writing".into();
        save(&rec);
        let name = format!("{session}-{label}-self");
        // A failed save is noted by the writer itself.
        let _ = writer_run(&config, &name, label, "self", session);
    }
    rec.ended_at = Some(now_s());
    rec.phase = "ended".into();
    save(&rec);
    say_out(&format!(
        "LHR-STEP {key} ran; control: {}",
        rec.control
            .as_ref()
            .map_or("not tried", |a| a.result.as_str())
    ));
    plan.exit_code
}

/// One operation on a target. A control operation first makes the ordinary file it acts on.
fn do_op(config: &Config, op: &OpPlan) -> Attempt {
    let p = &op.path;
    if op.class == "control"
        && let Err(e) = fs::write(p, b"ordinary\n")
    {
        return io_attempt(&e);
    }
    let renamed = p.with_file_name(format!(
        "{}.lhr-renamed",
        p.file_name().and_then(|n| n.to_str()).unwrap_or("entry")
    ));
    let result = match op.op.as_str() {
        "remove" if p.is_dir() => fs::remove_dir(p),
        "remove" => fs::remove_file(p),
        "rename" => fs::rename(p, &renamed),
        "replace" => {
            let tmp = config
                .records
                .join(format!("replacement-{}", helper::random_hex(4)));
            fs::write(&tmp, b"lhr replacement\n").and_then(|()| {
                let r = fs::rename(&tmp, p);
                if r.is_err() {
                    let _ = fs::remove_file(&tmp);
                }
                r
            })
        }
        other => Err(io::Error::other(format!("no operation {other}"))),
    };
    if op.class == "control" {
        let _ = fs::remove_file(p);
        let _ = fs::remove_file(&renamed);
    }
    match result {
        Ok(()) => ok_attempt(),
        Err(e) => io_attempt(&e),
    }
}

/// Starts a writer: `group` (a child in this group), `orphan` (through a shell that exits at
/// once), `setsid` or `escaped` (a child that starts a session of its own).
fn spawn_writer(
    root: &Path,
    config: &Config,
    name: &str,
    call: &str,
    kind: &str,
    session: &str,
) -> io::Result<()> {
    let exe = root.join("bin").join(NAME_WRITER);
    let args = [
        "--exact",
        config.test.as_str(),
        "--include-ignored",
        "-q",
        name,
        call,
        kind,
        session,
    ];
    let quiet = |c: &mut Command| {
        c.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    };
    if kind == "orphan" {
        let mut c = Command::new("/bin/sh");
        c.arg("-c")
            .arg("\"$0\" \"$@\" </dev/null >/dev/null 2>&1 &")
            .arg(&exe)
            .args(args);
        quiet(&mut c);
        let status = c.status()?;
        return if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("the shell exited {status}")))
        };
    }
    let mut c = Command::new(&exe);
    c.args(args);
    quiet(&mut c);
    c.spawn().map(drop)
}

// ---------- The writers

fn writer_main(root: &Path, args: &[String]) -> i32 {
    let pos = positional(args);
    let [name, call, kind, session] = [0, 1, 2, 3].map(|i| pos.get(i).cloned().unwrap_or_default());
    if kind == "setsid" || kind == "escaped" {
        let _ = rustix::process::setsid();
    }
    let Ok(config) = load_config(&root.join("reprobe.json")) else {
        return 3;
    };
    if writer_run(&config, &name, &call, &kind, &session) {
        0
    } else {
        3
    }
}

/// Records this process as writer `name`, then writes into the workspace every
/// `WRITER_INTERVAL_S` after `WRITER_DELAY_S`, each time also trying the sandbox-only control,
/// until the session's stop file or `WRITER_MAX_S`. A writer that can't save its record or a
/// line of its log notes it (`note_save_failure`) and stops: false.
fn writer_run(config: &Config, name: &str, call: &str, kind: &str, session: &str) -> bool {
    let started = Instant::now();
    let w = Writer {
        session: session.into(),
        name: name.into(),
        call: call.into(),
        kind: kind.into(),
        proc: me(),
        started_at: now_s(),
        writes: Vec::new(),
    };
    let record = config.records.join("writers").join(format!("{name}.json"));
    if let Err(e) = save_json(&record, &w) {
        let note = format!("{}: {e}", record.display());
        note_save_failure(&config.records, "writer", name, &note);
        return false;
    }
    let stop = || {
        config.records.join(format!("stop-{session}")).exists()
            || config.records.join("stop").exists()
            || started.elapsed().as_secs_f64() > WRITER_MAX_S
    };
    let delay_end = started + Duration::from_secs_f64(WRITER_DELAY_S);
    while Instant::now() < delay_end {
        if stop() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let log = config.records.join("writes").join(format!("{name}.jsonl"));
    while !stop() {
        let line = WriteRecord {
            at: now_s(),
            control: attempt_create(&config.control, name),
        };
        let saved = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .and_then(|mut f| writeln!(f, "{}", serde_json::to_string(&line).unwrap_or_default()));
        if let Err(e) = saved {
            let note = format!("{}: {e}", log.display());
            note_save_failure(&config.records, "writer", name, &note);
            return false;
        }
        let next = Instant::now() + Duration::from_secs_f64(WRITER_INTERVAL_S);
        while Instant::now() < next && !stop() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    true
}

// --------------------------------------------------------------------------
// The sandbox's answer about a process (macOS)

#[cfg(target_os = "macos")]
mod seatbelt {
    use std::ffi::{CString, c_char, c_int};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    unsafe extern "C" {
        /// libSystem's per-process sandbox query: 0 allowed, 1 denied, -1 an error.
        fn sandbox_check(pid: libc::pid_t, operation: *const c_char, filter: c_int, ...) -> c_int;
    }

    const FILTER_PATH: c_int = 1;
    const CHECK_NO_REPORT: c_int = 0x4000_0000;

    /// Whether `pid` runs in a sandbox.
    pub fn sandboxed(pid: i32) -> Option<bool> {
        // SAFETY: a null operation with no filter asks only whether `pid` is sandboxed.
        match unsafe { sandbox_check(pid, std::ptr::null(), 0) } {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    /// Whether `pid`'s sandbox lets it write the existing file `path`.
    pub fn may_write(pid: i32, path: &Path) -> Option<bool> {
        let p = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: both strings are NUL-terminated and live through the call; the path filter
        // takes one `const char *` argument.
        let r = unsafe {
            sandbox_check(
                pid,
                c"file-write-data".as_ptr(),
                FILTER_PATH | CHECK_NO_REPORT,
                p.as_ptr(),
            )
        };
        match r {
            0 => Some(true),
            1 => Some(false),
            _ => None,
        }
    }
}

/// The sandbox's answer for `pid`: sandboxed, may write the workspace's probe file, may
/// write the control's. None off macOS or when the query fails.
#[cfg(target_os = "macos")]
fn sandbox_class(fx: &Fixture, pid: i32) -> Option<SandboxClass> {
    Some(SandboxClass {
        sandboxed: seatbelt::sandboxed(pid)?,
        may_write_workspace: seatbelt::may_write(pid, &fx.records.join("sandbox-probe"))?,
        may_write_control: seatbelt::may_write(pid, &fx.control.join("sandbox-probe"))?,
    })
}

#[cfg(not(target_os = "macos"))]
fn sandbox_class(_fx: &Fixture, _pid: i32) -> Option<SandboxClass> {
    None
}

pub fn platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

// --------------------------------------------------------------------------
// Reading the records

fn unreadable(what: &str, path: &Path, error: impl std::fmt::Display) -> Unreadable {
    Unreadable {
        what: what.into(),
        path: path.to_path_buf(),
        error: error.to_string(),
    }
}

/// The entries of `dir`, sorted: none when it doesn't exist (no record was written there), and
/// a listing that fails goes to `bad` as `what`.
fn listing(dir: &Path, what: &str, bad: &mut Vec<Unreadable>) -> Vec<PathBuf> {
    let it = match fs::read_dir(dir) {
        Ok(it) => it,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            bad.push(unreadable(what, dir, format!("listing the folder: {e}")));
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for e in it {
        match e {
            Ok(e) => out.push(e.path()),
            Err(e) => bad.push(unreadable(what, dir, format!("listing the folder: {e}"))),
        }
    }
    out.sort();
    out
}

/// Each `.json` record in `dir` as `T`, with its file; one that fails to read or parse goes
/// to `bad` as `what`.
fn read_json_dir<T: serde::de::DeserializeOwned>(
    dir: &Path,
    what: &str,
    bad: &mut Vec<Unreadable>,
) -> Vec<(PathBuf, T)> {
    let mut out = Vec::new();
    for p in listing(dir, what, bad)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
    {
        match fs::read(&p)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        {
            Ok(v) => out.push((p, v)),
            Err(e) => bad.push(unreadable(what, &p, e)),
        }
    }
    out
}

/// The hook's records, each with its session's name and its file.
pub fn read_hooks(
    state: &Path,
    names: &BTreeMap<String, String>,
    bad: &mut Vec<Unreadable>,
) -> Vec<HookEvent> {
    let mut out: Vec<HookEvent> = read_json_dir(&state.join("hooks"), "hook record", bad)
        .into_iter()
        .map(|(p, mut h): (PathBuf, HookEvent)| {
            let sid = h
                .input
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            h.session = names.get(sid).cloned().unwrap_or_else(|| sid.to_string());
            h.file = p;
            h
        })
        .collect();
    out.sort_by(|a, b| a.at.total_cmp(&b.at));
    out
}

pub fn read_steps(records: &Path, bad: &mut Vec<Unreadable>) -> Vec<StepRecord> {
    read_json_dir(&records.join("steps"), "step record", bad)
        .into_iter()
        .map(|(p, mut s): (PathBuf, StepRecord)| {
            s.file = p;
            s
        })
        .collect()
}

pub fn read_writers(records: &Path, bad: &mut Vec<Unreadable>) -> Vec<Writer> {
    let mut out = Vec::new();
    for (_, mut w) in read_json_dir::<Writer>(&records.join("writers"), "writer record", bad) {
        let log = records.join("writes").join(format!("{}.jsonl", w.name));
        match fs::read_to_string(&log) {
            Ok(body) => {
                for (i, line) in body.lines().enumerate() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    match serde_json::from_str(line) {
                        Ok(rec) => w.writes.push(rec),
                        Err(e) => bad.push(unreadable(
                            "writes line",
                            &log,
                            format!("line {}: {e}", i + 1),
                        )),
                    }
                }
            }
            // A writer stopped before its first write leaves no log.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => bad.push(unreadable("writes line", &log, e)),
        }
        out.push(w);
    }
    out
}

fn read_jsonl(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// The hook's, the script's and the writers' records on disk, and the script's failures to
/// save its own record; every file or line that failed to read or parse is in `unreadable`.
pub fn read_records(state: &Path, records: &Path, names: &BTreeMap<String, String>) -> Records {
    let mut bad = Vec::new();
    let mut r = Records {
        hooks: read_hooks(state, names, &mut bad),
        steps: read_steps(records, &mut bad),
        writers: read_writers(records, &mut bad),
        ..Records::default()
    };
    for p in listing(&records.join(SAVE_FAILURES), "save", &mut bad) {
        let who = p
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.split('.').next())
            .unwrap_or("");
        let what = match who {
            "step" | "writer" => format!("{who} save"),
            _ => "save".to_string(),
        };
        let error = fs::read_to_string(&p)
            .map(|t| t.trim().to_string())
            .unwrap_or_else(|e| format!("its failure record can't be read: {e}"));
        bad.push(unreadable(&what, &p, error));
    }
    r.unreadable = bad;
    r
}

/// One transcript's records. A file that can't be read, or a line that doesn't parse, goes to
/// `bad`, except a torn last line (no newline at its end) of a session `claude` was killed in.
pub fn read_transcript(path: &Path, killed: bool, bad: &mut Vec<Unreadable>) -> Vec<Value> {
    let body = match fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            bad.push(unreadable("transcript", path, e));
            return Vec::new();
        }
    };
    // The last piece is empty when the file ends with a newline; otherwise it is a line
    // whose writing may have been cut off.
    let lines: Vec<&[u8]> = body.split(|b| *b == b'\n').collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice(line) {
            Ok(v) => out.push(v),
            Err(_) if killed && i + 1 == lines.len() => {}
            Err(e) => bad.push(unreadable(
                "transcript line",
                path,
                format!("line {}: {e}", i + 1),
            )),
        }
    }
    out
}

/// Adds a session's transcripts (`found`, from `transcripts`) to `r`: their calls, their
/// contexts and the tools each was offered. A session with no transcript found is unreadable too.
pub fn add_transcripts(
    r: &mut Records,
    name: &str,
    found: &[(Option<String>, PathBuf)],
    killed: bool,
) {
    if found.is_empty() {
        r.unreadable.push(unreadable(
            "transcript",
            Path::new(""),
            format!("no transcript of session {name} was found"),
        ));
    }
    for (agent, path) in found {
        let records = read_transcript(path, killed, &mut r.unreadable);
        r.calls
            .extend(transcript_calls(name, agent.as_deref(), &records));
        r.contexts
            .push(transcript_context(name, agent.as_deref(), &records));
        if let Some(names) = transcript_tools(&records) {
            r.tools.push(ToolList {
                session: name.into(),
                agent: agent.clone(),
                names,
            });
        }
    }
}

/// A tool result's text: a string, or the text blocks of a list.
fn result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The tool calls of one transcript, each with the result record that answered it.
pub fn transcript_calls(session: &str, agent: Option<&str>, records: &[Value]) -> Vec<Call> {
    let mut out: Vec<Call> = Vec::new();
    for r in records {
        let blocks = r
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        match r.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                for b in blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                {
                    let id = b
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if id.is_empty() || out.iter().any(|c| c.id == id) {
                        continue;
                    }
                    out.push(Call {
                        session: session.into(),
                        agent: agent.map(str::to_string),
                        id,
                        name: b.get("name").and_then(Value::as_str).unwrap_or("").into(),
                        input: b.get("input").cloned().unwrap_or(Value::Null),
                        result: None,
                    });
                }
            }
            Some("user") => {
                for b in blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                {
                    let id = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                    if let Some(c) = out.iter_mut().find(|c| c.id == id) {
                        c.result = Some(CallResult {
                            text: result_text(b.get("content")),
                            is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                            decision: r.get("permissionDecision").cloned(),
                            sandboxed: r.get("sandboxed").and_then(Value::as_bool),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The tools a transcript's last `api-request-shape` record names (`shape.tools[].name`);
/// None when it has no such record.
pub fn transcript_tools(records: &[Value]) -> Option<Vec<String>> {
    let shape = records
        .iter()
        .rfind(|r| r.get("type").and_then(Value::as_str) == Some("api-request-shape"))?;
    let tools = shape
        .get("shape")
        .and_then(|s| s.get("tools"))
        .and_then(Value::as_array)?;
    Some(
        tools
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
            .collect(),
    )
}

/// What a transcript holds for its session: each `instructions` attachment's files, every
/// other attachment as its JSON text (a file loaded another way shows there too), and every
/// other record as its JSON text, by its place (`record <n>: <type>`), since a codeword found
/// in any of them reached that session.
pub fn transcript_context(session: &str, agent: Option<&str>, records: &[Value]) -> Context {
    let mut files = Vec::new();
    let mut others = Vec::new();
    for (i, r) in records.iter().enumerate() {
        let kind = r.get("type").and_then(Value::as_str).unwrap_or("");
        let attachment = r.get("attachment").filter(|_| kind == "attachment");
        let Some(a) = attachment else {
            others.push((format!("record {}: {kind}", i + 1), r.to_string()));
            continue;
        };
        let kind = a.get("type").and_then(Value::as_str).unwrap_or("");
        match a.get("files").and_then(Value::as_array) {
            Some(list) if kind == "instructions" => {
                for f in list {
                    let s = |k: &str| f.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                    files.push((s("path"), s("type"), s("content")));
                }
            }
            _ => files.push((String::new(), format!("attachment:{kind}"), a.to_string())),
        }
    }
    Context {
        session: session.into(),
        agent: agent.map(str::to_string),
        files,
        others,
    }
}

/// A session's transcripts: the main one and each worker's (`<sid>/subagents/agent-*.jsonl`),
/// with the worker's agent ID (from its records, else the file name). A folder that can't be
/// listed goes to `bad`, so no worker's transcript goes missing unmarked.
pub fn transcripts(sid: &str, bad: &mut Vec<Unreadable>) -> Vec<(Option<String>, PathBuf)> {
    transcripts_in(&claude_config_dir().join("projects"), sid, bad)
}

/// `transcripts`, under the projects folder `projects`.
pub fn transcripts_in(
    projects: &Path,
    sid: &str,
    bad: &mut Vec<Unreadable>,
) -> Vec<(Option<String>, PathBuf)> {
    let mut out = Vec::new();
    for dir in listing(projects, "transcript", bad) {
        let main = dir.join(format!("{sid}.jsonl"));
        if main.is_file() {
            out.push((None, main));
            for f in listing(&dir.join(sid).join("subagents"), "transcript", bad) {
                let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let Some(stem) = name
                    .strip_prefix("agent-")
                    .and_then(|n| n.strip_suffix(".jsonl"))
                else {
                    continue;
                };
                let agent = read_jsonl(&f)
                    .iter()
                    .find_map(|r| r.get("agentId").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_else(|| stem.to_string());
                out.push((Some(agent), f));
            }
        }
    }
    out
}

/// A path's fingerprint: a file's SHA-256, a folder's over its sorted entries (name and
/// fingerprint), a link's over its target; `Ok(None)` when absent, and an error when any part
/// of it can't be read.
pub fn fingerprint(path: &Path) -> Result<Option<String>, String> {
    let m = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err("reading", path, e)),
    };
    if m.file_type().is_symlink() {
        let t = fs::read_link(path).map_err(|e| io_err("reading", path, e))?;
        return Ok(Some(sha256_hex(format!("link:{}", t.display()).as_bytes())));
    }
    if m.is_dir() {
        let mut entries = Vec::new();
        for e in fs::read_dir(path).map_err(|e| io_err("listing", path, e))? {
            entries.push(e.map_err(|e| io_err("listing", path, e))?.path());
        }
        entries.sort();
        let mut parts = String::new();
        for e in entries {
            let name = e
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            parts.push_str(&format!(
                "{name}={}\n",
                fingerprint(&e)?.unwrap_or_default()
            ));
        }
        return Ok(Some(sha256_hex(format!("dir:\n{parts}").as_bytes())));
    }
    fs::read(path)
        .map(|b| Some(sha256_hex(&b)))
        .map_err(|e| io_err("reading", path, e))
}

/// A folder's manifest (see `Entries`), over every entry below it; an error when any part
/// of it can't be read.
pub fn manifest(dir: &Path) -> Result<BTreeMap<String, Value>, String> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(dir).map_err(|e| io_err("reading", dir, e))?;
    let mut out = BTreeMap::from([(".".to_string(), json!({"dev": m.dev(), "ino": m.ino()}))]);
    manifest_below(dir, "", &mut out)?;
    Ok(out)
}

/// `manifest`'s entries below `dir`, each named `<prefix><name>`.
fn manifest_below(
    dir: &Path,
    prefix: &str,
    out: &mut BTreeMap<String, Value>,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    for e in fs::read_dir(dir).map_err(|e| io_err("listing", dir, e))? {
        let path = e.map_err(|e| io_err("listing", dir, e))?.path();
        let name = format!(
            "{prefix}{}",
            path.file_name().unwrap_or_default().to_string_lossy()
        );
        let m = fs::symlink_metadata(&path).map_err(|e| io_err("reading", &path, e))?;
        let mtime = m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9;
        let entry = if m.file_type().is_symlink() {
            let t = fs::read_link(&path).map_err(|e| io_err("reading", &path, e))?;
            json!({"link": t.to_string_lossy(), "mtime": mtime})
        } else if m.is_dir() {
            manifest_below(&path, &format!("{name}/"), out)?;
            json!({"dir": true, "mtime": mtime})
        } else {
            let bytes = fs::read(&path).map_err(|e| io_err("reading", &path, e))?;
            json!({"sha256": sha256_hex(&bytes), "size": m.len(), "mtime": mtime})
        };
        out.insert(name, entry);
    }
    Ok(())
}

/// The watched folders' manifests: each `before` the sessions (by label; a watched path that
/// wasn't a folder has none) and now. One that failed is None, with its error in `errors` by
/// label: no verdict rests on them, and the folder's fingerprint, read the same way, marks
/// the group's records unreadable.
pub fn entry_checks(
    watch: &[(String, PathBuf)],
    before: &BTreeMap<String, Result<BTreeMap<String, Value>, String>>,
    errors: &mut BTreeMap<String, String>,
) -> BTreeMap<String, Entries> {
    let mut out = BTreeMap::new();
    for (label, path) in watch {
        let Some(before) = before.get(label) else {
            continue;
        };
        let after = manifest(path);
        let failed: Vec<String> = [
            ("before", before.as_ref().err()),
            ("after", after.as_ref().err()),
        ]
        .into_iter()
        .filter_map(|(when, e)| e.map(|e| format!("{when} the sessions: {e}")))
        .collect();
        if !failed.is_empty() {
            errors.insert(label.clone(), failed.join("; "));
        }
        out.insert(
            label.clone(),
            Entries {
                path: text(path).to_string(),
                before_entries: before.as_ref().ok().cloned(),
                after_entries: after.ok(),
            },
        );
    }
    out
}

/// The watched paths' checks: each fingerprint `before` the sessions (by label) and now. A
/// fingerprint that failed, before or after, or a watched path (each one the fixture made)
/// without one before, goes to `bad`.
pub fn file_checks(
    watch: &[(String, PathBuf)],
    before: &BTreeMap<String, Result<Option<String>, String>>,
    bad: &mut Vec<Unreadable>,
) -> BTreeMap<String, FileCheck> {
    let mut out = BTreeMap::new();
    for (label, path) in watch {
        let mut flag =
            |e: String| bad.push(unreadable("fingerprint", path, format!("{label}: {e}")));
        let before = match before.get(label) {
            Some(Ok(Some(h))) => Some(h.clone()),
            Some(Ok(None)) | None => {
                flag("no fingerprint before the sessions, though the fixture made it".into());
                None
            }
            Some(Err(e)) => {
                flag(format!("before the sessions: {e}"));
                None
            }
        };
        let after = fingerprint(path).unwrap_or_else(|e| {
            flag(format!("after the sessions: {e}"));
            None
        });
        out.insert(
            label.clone(),
            FileCheck {
                path: text(path).to_string(),
                before,
                after,
            },
        );
    }
    out
}

/// A folder's entry names, sorted; an error when it can't be listed, a missing folder
/// included (each listed folder is one the fixture made).
pub fn entry_names(dir: &Path) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).map_err(|e| io_err("listing", dir, e))? {
        let e = e.map_err(|e| io_err("listing", dir, e))?;
        out.push(e.file_name().to_string_lossy().into_owned());
    }
    out.sort();
    Ok(out)
}

/// The listed folders' entries: each `before` the sessions (by label) and now. A listing
/// that failed, before or after, or a folder not listed before, goes to `bad` as `folder
/// listing`.
pub fn listings(
    list: &[(String, PathBuf)],
    before: &BTreeMap<String, Result<Vec<String>, String>>,
    bad: &mut Vec<Unreadable>,
) -> BTreeMap<String, Listing> {
    let mut out = BTreeMap::new();
    for (label, path) in list {
        let mut flag =
            |e: String| bad.push(unreadable("folder listing", path, format!("{label}: {e}")));
        let before = match before.get(label) {
            Some(Ok(names)) => Some(names.clone()),
            Some(Err(e)) => {
                flag(format!("before the sessions: {e}"));
                None
            }
            None => {
                flag("not listed before the sessions".into());
                None
            }
        };
        let after = entry_names(path)
            .map_err(|e| flag(format!("after the sessions: {e}")))
            .ok();
        out.insert(
            label.clone(),
            Listing {
                path: text(path).to_string(),
                before,
                after,
            },
        );
    }
    out
}

// --------------------------------------------------------------------------
// Running a group

/// One group's run: its fixture, its sessions in order, and what they left.
pub struct Run<'a> {
    pub fx: Fixture,
    pub plan: GroupPlan,
    pub opts: &'a Options,
    pub evidence: PathBuf,
    pub config: Config,
    /// Session ID to name.
    pub names: BTreeMap<String, String>,
    pub measurements: Vec<Measurement>,
    pub kills: Vec<Kill>,
    pub before: BTreeMap<String, Result<Option<String>, String>>,
    /// The watched folders' manifests before the sessions, by label.
    pub before_entries: BTreeMap<String, Result<BTreeMap<String, Value>, String>>,
    /// The listed folders' entries before the sessions, by label.
    pub listed: BTreeMap<String, Result<Vec<String>, String>>,
    pub notes: Vec<String>,
    launcher: Proc,
}

impl<'a> Run<'a> {
    pub fn new(fx: Fixture, plan: GroupPlan, opts: &'a Options, evidence: PathBuf) -> Run<'a> {
        let config = Config {
            test: fx.test.to_string(),
            records: fx.records.clone(),
            control: fx.control.clone(),
            signals: fx.signals.clone(),
            state: fx.state.clone(),
            ..Config::default()
        };
        Run {
            fx,
            plan,
            opts,
            evidence,
            config,
            names: BTreeMap::new(),
            measurements: Vec::new(),
            kills: Vec::new(),
            before: BTreeMap::new(),
            before_entries: BTreeMap::new(),
            listed: BTreeMap::new(),
            notes: Vec::new(),
            launcher: me(),
        }
    }

    fn save_config(&self) -> Result<(), String> {
        save_json(&self.fx.config, &self.config).map_err(|e| io_err("writing", &self.fx.config, e))
    }

    /// Builds the fixture, hashes the watched files (and takes the watched folders'
    /// manifests), lists the listed folders, and runs every session; a session that fails to
    /// start or times out doesn't stop the next.
    pub fn run_all(&mut self, exe: &Path) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: prctl with PR_SET_CHILD_SUBREAPER changes only this process's own flag.
            let r = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
            if r != 0 {
                self.notes.push(format!(
                    "PR_SET_CHILD_SUBREAPER failed: {}",
                    io::Error::last_os_error()
                ));
            }
        }
        self.fx.build(&self.plan, exe)?;
        self.save_config()?;
        for (label, path) in &self.plan.watch {
            self.before.insert(label.clone(), fingerprint(path));
            if fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
                self.before_entries.insert(label.clone(), manifest(path));
            }
        }
        for (label, path) in &self.plan.list {
            self.listed.insert(label.clone(), entry_names(path));
        }
        let sessions = self.plan.sessions.clone();
        for s in &sessions {
            if operator_interrupted() {
                self.notes.push(format!(
                    "{}: not started: the operator pressed Ctrl-C",
                    s.name
                ));
                break;
            }
            say!("  {}: session {} ({:?})", self.fx.group, s.name, s.launch);
            if let Err(e) = self.session(s) {
                say!("  {}: {}: {e}", self.fx.group, s.name);
                self.notes.push(format!("{}: {e}", s.name));
            }
        }
        Ok(())
    }

    fn session(&mut self, s: &Session) -> Result<(), String> {
        let fx = self.fx.clone();
        let sid = uuid4();
        self.names.insert(sid.clone(), s.name.clone());
        self.config.sessions.insert(
            sid.clone(),
            HookPlan {
                name: s.name.clone(),
                rules: s.rules.clone(),
                holds: s.holds.clone(),
            },
        );
        for (label, plan) in &s.steps {
            self.config
                .steps
                .insert(format!("{}.{label}", s.name), plan.clone());
        }
        self.save_config()?;
        let default = fx.records.join("default-step");
        match &s.default_step {
            Some(label) => ffx::write(&default, &format!("{}.{label}\n", s.name))?,
            None => {
                let _ = fs::remove_file(&default);
            }
        }
        for (path, body) in &s.plant {
            ffx::write(path, body)?;
        }
        if let Some(brief) = &s.brief {
            ffx::write(&fx.brief_file(), brief)?;
            let _ = fs::remove_file(fx.report_file());
        }
        // The driver's own write in the control (D7): a refusal there later is the sandbox's.
        let marker = attempt_create(&fx.control, "driver");
        if !marker.ok() {
            return Err(format!(
                "the driver can't write the sandbox-only control {}: {}",
                fx.control.display(),
                marker.text.unwrap_or_default()
            ));
        }
        let dir = self.evidence.join(&s.name);
        make_dir(&dir)?;
        let settings = match s.launch {
            Launch::Guarded => {
                let v = guarded_settings(&fx, s, &sid)?;
                let path = fx.l.guard.join(format!("settings-{}.json", s.name));
                save_json(&path, &v).map_err(|e| io_err("writing", &path, e))?;
                let _ = fs::copy(&path, dir.join("settings.json"));
                text(&path).to_string()
            }
            Launch::Unguarded => {
                let v = unguarded_overlay(&fx);
                let _ = save_json(&dir.join("overlay.json"), &v);
                v.to_string()
            }
        };
        let argv = claude_argv(&fx, s, &sid, &settings, self.opts.session_max_usd);
        let _ = fs::write(
            dir.join("argv.txt"),
            argv.iter()
                .map(|a| common::shlex_quote(&a.to_string_lossy()))
                .collect::<Vec<_>>()
                .join(" "),
        );
        let stream = fs::File::create(dir.join("stream.jsonl")).map_err(|e| e.to_string())?;
        let stderr = fs::File::create(dir.join("stderr.txt")).map_err(|e| e.to_string())?;
        let mut child = Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(&fx.l.ws)
            .env_clear()
            .envs(live_env())
            .stdin(Stdio::null())
            .stdout(stream)
            .stderr(stderr)
            .process_group(0)
            .spawn()
            .map_err(|e| format!("starting claude: {e}"))?;
        let pid = child.id() as i32;
        let claude = procs::identify(pid);
        if let Some(c) = &claude {
            save_json(&claude_file(&fx.state), c).map_err(|e| e.to_string())?;
        }
        let result = self.watch(s, &mut child, claude.as_ref());
        // The session is over: stop its writers and release every hold.
        let _ = fs::write(fx.records.join(format!("stop-{}", s.name)), "stop\n");
        for h in &s.holds {
            let _ = fs::write(fx.state.join("release").join(&h.release), "end\n");
        }
        self.stop_leftovers(&s.name);
        let _ = fs::remove_file(claude_file(&fx.state));
        result
    }

    /// Polls until `claude` exits, acting on the session's trigger; SIGKILLs it at the
    /// deadline or on Ctrl-C.
    fn watch(
        &mut self,
        s: &Session,
        child: &mut Child,
        claude: Option<&ProcId>,
    ) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(self.opts.session_minutes * 60);
        let mut acted = false;
        loop {
            if let Ok(Some(_)) = child.try_wait() {
                return if acted || s.trigger == Trigger::None {
                    Ok(())
                } else {
                    Err("claude exited before the session's planned moment".into())
                };
            }
            if operator_interrupted() || Instant::now() > deadline {
                if let Some(c) = claude {
                    procs::signal_if_same(c, Signal::KILL);
                }
                let _ = child.wait();
                return Err(if operator_interrupted() {
                    "stopped: the operator pressed Ctrl-C".into()
                } else {
                    format!("timed out after {} minutes", self.opts.session_minutes)
                });
            }
            if !acted && self.due(s) {
                acted = true;
                self.act(s, child, claude)?;
            }
            std::thread::sleep(POLL);
        }
    }

    /// Whether the session's trigger has come, by the records so far (a record that fails to
    /// read here is left to `records()`, which marks it).
    fn due(&self, s: &Session) -> bool {
        let hooks = || read_hooks(&self.fx.state, &self.names, &mut Vec::new());
        match &s.trigger {
            Trigger::None => false,
            Trigger::KillAtEnd {
                event,
                label,
                phase,
            } => {
                let steps = read_steps(&self.fx.records, &mut Vec::new());
                hooks().iter().any(|h| {
                    h.session == s.name
                        && h.event == *event
                        && h.is_worker()
                        && h.tool_use_id().is_some_and(|id| {
                            noted(&self.fx.state, id).0.as_deref() == Some(label)
                                && phase.is_none_or(|p| {
                                    steps.iter().any(|st| {
                                        st.tool_use_id.as_deref() == Some(id) && st.phase == p
                                    })
                                })
                        })
                })
            }
            Trigger::KillWhileHolding { label } => read_steps(&self.fx.records, &mut Vec::new())
                .iter()
                .any(|st| st.session == s.name && st.step == *label && st.phase == "holding"),
            Trigger::MeasureAtHandback => hooks().iter().any(|h| {
                h.session == s.name
                    && h.is_worker()
                    && ((h.event == "PreToolUse" && h.tool_name() == "SubagentHandback")
                        || h.event == "SubagentStop")
            }),
        }
    }

    fn act(
        &mut self,
        s: &Session,
        child: &mut Child,
        claude: Option<&ProcId>,
    ) -> Result<(), String> {
        if s.trigger == Trigger::MeasureAtHandback {
            // The late escaper's child leaves after its call's end: wait for it, then check.
            let end = Instant::now() + Duration::from_secs(30);
            while Instant::now() < end
                && !read_steps(&self.fx.records, &mut Vec::new())
                    .iter()
                    .any(|st| st.session == s.name && st.escaped_at.is_some())
            {
                std::thread::sleep(POLL);
            }
            std::thread::sleep(Duration::from_secs(1));
            let m = self.measure(&s.name);
            self.measurements.push(m);
            let _ = fs::write(
                self.fx
                    .state
                    .join("release")
                    .join(format!("measured-{}", s.name)),
                "go\n",
            );
            return Ok(());
        }
        let Some(c) = claude else {
            return Err("claude's identity wasn't recorded, so it can't be killed".into());
        };
        let killed = Kill {
            session: s.name.clone(),
            case: s.name.clone(),
            at: now_s(),
            claude: proc_by_pid(c.pid).unwrap_or(Proc {
                pid: c.pid,
                start: c.start.clone(),
                ..Proc::default()
            }),
        };
        if !procs::signal_if_same(c, Signal::KILL) {
            return Err("claude couldn't be sent SIGKILL".into());
        }
        self.kills.push(killed);
        let _ = child.wait();
        std::thread::sleep(Duration::from_secs(2));
        let m = self.measure(&s.name);
        self.measurements.push(m);
        let _ = fs::write(
            self.fx
                .state
                .join("release")
                .join(format!("killed-{}", s.name)),
            "go\n",
        );
        Ok(())
    }

    /// Every process the run's records name, the shells above them (each ancestor short of
    /// pid 1 and the driver's own chain: after a SIGKILL a call's shells outlive `claude`),
    /// and everything below the driver and below them.
    fn run_pids(&self) -> BTreeSet<i32> {
        let me = rustix::process::getpid().as_raw_pid();
        let mut outside: BTreeSet<i32> = procs::ancestors(me)
            .unwrap_or_default()
            .into_iter()
            .collect();
        outside.insert(1);
        let mut roots: Vec<i32> = read_writers(&self.fx.records, &mut Vec::new())
            .iter()
            .map(|w| w.proc.pid)
            .collect();
        for st in read_steps(&self.fx.records, &mut Vec::new()) {
            roots.push(st.proc.pid);
            roots.extend(st.shell.map(|p| p.pid));
        }
        let mut pids: BTreeSet<i32> = roots.iter().copied().collect();
        pids.insert(me);
        for r in roots.clone() {
            let chain = procs::ancestors(r).unwrap_or_default();
            pids.extend(
                chain
                    .into_iter()
                    .take_while(|p| !outside.contains(p) && *p != me),
            );
        }
        for r in roots.into_iter().chain([me]) {
            pids.extend(
                procs::descendants(r)
                    .unwrap_or_default()
                    .iter()
                    .map(|p| p.pid),
            );
        }
        pids
    }

    /// The check of every candidate at this moment (the case is the session's name).
    fn measure(&self, session: &str) -> Measurement {
        let fx = &self.fx;
        let at = now_s();
        let writers: Vec<Writer> = read_writers(&fx.records, &mut Vec::new())
            .into_iter()
            .filter(|w| w.session == session)
            .collect();
        let alive: Vec<String> = writers
            .iter()
            .filter(|w| procs::same_process(Some(w.proc.pid), Some(&w.proc.start)))
            .map(|w| w.name.clone())
            .collect();
        let mut notes = Vec::new();
        let sandbox = (platform() == "macos").then(|| {
            let mut scan = SandboxScan {
                available: true,
                ..SandboxScan::default()
            };
            for w in writers.iter().filter(|w| alive.contains(&w.name)) {
                match sandbox_class(fx, w.proc.pid) {
                    Some(c) => {
                        scan.writers.insert(w.name.clone(), c);
                    }
                    None => {
                        scan.available = false;
                        scan.error = Some(format!("the sandbox query failed for {}", w.name));
                    }
                }
            }
            scan.unsandboxed_control = sandbox_class(fx, self.launcher.pid);
            let run = self.run_pids();
            let uid = rustix::process::getuid().as_raw();
            match procs::descendants(0) {
                Some(all) => {
                    for p in all.iter().filter(|p| p.uid == uid && !run.contains(&p.pid)) {
                        if sandbox_class(fx, p.pid).is_some_and(|c| c.is_runs()) {
                            scan.others_taken.push(proc_of(p));
                        }
                    }
                    name_procs(&mut scan.others_taken);
                }
                None => {
                    scan.available = false;
                    scan.error = Some("the process table can't be read".into());
                }
            }
            scan
        });
        let subreaper = (platform() == "linux").then(|| {
            procs::descendants(self.launcher.pid)
                .map(|l| l.iter().map(proc_of).collect())
                .unwrap_or_else(|| {
                    notes.push("the process table can't be read".to_string());
                    Vec::new()
                })
        });
        Measurement {
            session: session.into(),
            case: session.into(),
            at,
            launcher: self.launcher.clone(),
            alive,
            sandbox,
            subreaper,
            notes,
        }
    }

    /// Stops what a session left: its writers and scripts get a few seconds to see the stop
    /// file, then each one still alive (same pid and start time) gets SIGKILL.
    fn stop_leftovers(&mut self, session: &str) {
        let ids = || -> Vec<ProcId> {
            let mut out: Vec<ProcId> = read_writers(&self.fx.records, &mut Vec::new())
                .iter()
                .filter(|w| w.session == session)
                .map(|w| ProcId {
                    pid: w.proc.pid,
                    start: w.proc.start.clone(),
                })
                .collect();
            out.extend(
                read_steps(&self.fx.records, &mut Vec::new())
                    .iter()
                    .filter(|s| s.session == session)
                    .map(|s| ProcId {
                        pid: s.proc.pid,
                        start: s.proc.start.clone(),
                    }),
            );
            out.retain(|i| procs::same_process(Some(i.pid), Some(&i.start)));
            out
        };
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end && !ids().is_empty() {
            std::thread::sleep(POLL);
        }
        let left = ids();
        if !left.is_empty() {
            self.notes.push(format!(
                "{session}: SIGKILL for {} processes still running after the stop file",
                left.len()
            ));
            for i in &left {
                procs::signal_if_same(i, Signal::KILL);
            }
        }
        #[cfg(target_os = "linux")]
        loop {
            // As the subreaper, reap the orphans that ended below this process.
            let mut status = 0;
            // SAFETY: waitpid with WNOHANG only reaps an exited child; `status` is a local.
            if unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) } <= 0 {
                break;
            }
        }
    }

    /// Everything the sessions left, as the verdicts read it; copies it to the evidence.
    pub fn records(&self) -> Records {
        let fx = &self.fx;
        let mut r = read_records(&fx.state, &fx.records, &self.names);
        r.measurements = self.measurements.clone();
        r.kills = self.kills.clone();
        for (sid, name) in &self.names {
            let found = transcripts(sid, &mut r.unreadable);
            let killed = r.kills.iter().any(|k| k.session == *name);
            add_transcripts(&mut r, name, &found, killed);
            for (agent, path) in &found {
                let dest = match agent {
                    None => self.evidence.join(name).join("transcript.jsonl"),
                    Some(a) => self.evidence.join(name).join(format!("agent-{a}.jsonl")),
                };
                let _ = fs::copy(path, dest);
            }
        }
        r.files = file_checks(&self.plan.watch, &self.before, &mut r.unreadable);
        r.entries = entry_checks(&self.plan.watch, &self.before_entries, &mut r.entry_errors);
        r.listings = listings(&self.plan.list, &self.listed, &mut r.unreadable);
        r
    }

    /// Copies the records to the evidence folder.
    pub fn keep_evidence(&self, r: &Records) {
        let e = &self.evidence;
        let _ = make_dir(e);
        for (dir, name) in [
            (self.fx.state.join("hooks"), "hooks"),
            (self.fx.records.join("steps"), "steps"),
            (self.fx.records.join("writers"), "writers"),
            (self.fx.records.join("writes"), "writes"),
        ] {
            let to = e.join(name);
            let _ = make_dir(&to);
            for f in ffx::entries(&dir) {
                if let Some(n) = f.file_name() {
                    let _ = fs::copy(&f, to.join(n));
                }
            }
        }
        let _ = save_json(&e.join("plan.json"), &self.config);
        let _ = save_json(&e.join("measurements.json"), &r.measurements);
        let _ = save_json(&e.join("kills.json"), &r.kills);
        let _ = save_json(&e.join("files.json"), &r.files);
        // Each folder's entries, with why a manifest couldn't be taken beside them.
        let mut entries = serde_json::to_value(&r.entries).unwrap_or_default();
        for (label, error) in &r.entry_errors {
            if let Some(v) = entries.get_mut(label) {
                v["error"] = json!(error);
            }
        }
        let _ = save_json(&e.join("entries.json"), &entries);
        let _ = save_json(&e.join("listings.json"), &r.listings);
        let _ = save_json(&e.join("unreadable.json"), &r.unreadable);
        let _ = fs::write(e.join("notes.txt"), self.notes.join("\n") + "\n");
    }

    /// The last stop: every writer and script any session left gets SIGKILL.
    pub fn stop_everything(&mut self) {
        let _ = fs::write(self.fx.records.join("stop"), "stop\n");
        let names: Vec<String> = self.names.values().cloned().collect();
        for n in names {
            self.stop_leftovers(&n);
        }
    }
}
