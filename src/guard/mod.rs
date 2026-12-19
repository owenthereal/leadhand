//! The run guard's rules (Plan 2, spec 1.3 to 1.5): what a tool call of a guarded run is, who
//! makes it, and whether it may go on.
//!
//! [`parse`] reads the JSON Claude Code gives a PreToolUse, PostToolUse, PostToolUseFailure
//! or PermissionDenied hook, and [`who`] tells the supervisor from a worker. [`split`] reads a
//! shell command's words without running a shell. [`decide`] gives the answer for one call:
//! let it go on to Claude Code's own permission flow, refuse it under a rule's name, or
//! approve a call of leadhand's CLI.
//!
//! Nothing here fails open: input that can't be read, a caller the guard doesn't know, a
//! tool or a key it has never heard of and command text it can't split are refusals, each
//! under a rule's name.
//!
//! [`cmd`] is the `guard` command, the hook a guarded launch registers, which answers each tool
//! call of the session by these rules, and [`stamp`] writes the stamp of each CLI call it
//! approves.
//!
//! [`probe`] is the launch probe program (design C): the binary started by its second name,
//! `leadhand-probe`, which only probes.

pub mod cmd;
pub mod input;
pub mod probe;
pub mod rules;
pub mod stamp;
pub mod words;

pub use input::{Agent, HookEvent, HookInput, Who, parse, who};
pub use rules::{Decision, Facts, Issued, IssuedDispatch, IssuedResume, decide};
pub use words::{Words, split};

/// Why a call is refused: the rule's name, which `denials.jsonl` and the docs use, and the
/// reason the caller is shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub rule: &'static str,
    pub reason: String,
}

/// The rules' names.
pub mod rule {
    /// A call from no session a guarded launch started: the run's variables missing, a session
    /// other than the one the launcher recorded, input that is no hook call, or a caller that
    /// is neither the run's supervisor nor one of its workers.
    pub const SESSION_UNKNOWN: &str = "session.unknown";
    /// A worker's call of a tool its agent file doesn't list, or one the guard has no rule
    /// for, a worker's Grep or Glob, and a hand-back with input the guard doesn't know.
    pub const WORKER_TOOL: &str = "worker.tool";
    /// A worker's Bash call with an input key the guard doesn't know.
    pub const WORKER_BASH_KEY: &str = "worker.bash.key";
    /// A worker's command that names leadhand's CLI.
    pub const WORKER_BASH_CLI: &str = "worker.bash.cli";
    /// A worker's command that pushes, or runs `gh`.
    pub const WORKER_BASH_PUBLISH: &str = "worker.bash.publish";
    /// A worker's command that the guard can't split into words.
    pub const WORKER_BASH_SPLIT: &str = "worker.bash.split";
    /// A worker's Bash call while a native file call is outstanding.
    pub const WORKER_BASH_OVERLAP: &str = "worker.bash.overlap";
    /// A worker's Write or Edit outside its workspace, or to the workspace's Git entry.
    pub const WORKER_WRITE_PATH: &str = "worker.write.path";
    /// A worker's Read inside a path the session's settings deny reading.
    pub const WORKER_READ_DENIED: &str = "worker.read.denied";
    /// A worker's Read, Write, Edit or NotebookEdit while a process a call of the session
    /// started may still be running: one that is, or one the guard can't tell isn't.
    pub const WORKER_FILE_ALIVE: &str = "worker.file.alive";
    /// The supervisor's call of a tool the run skill doesn't use.
    pub const SUPERVISOR_TOOL: &str = "supervisor.tool";
    /// The supervisor's Bash call that isn't one plain call of the CLI it may make.
    pub const SUPERVISOR_BASH: &str = "supervisor.bash";
    /// The supervisor's Agent call that isn't a dispatch the engine issued.
    pub const SUPERVISOR_AGENT: &str = "supervisor.agent";
    /// The supervisor's SendMessage call that isn't a resume the engine issued.
    pub const SUPERVISOR_SEND: &str = "supervisor.send";
    /// The supervisor's Write to anything but an open dispatch's reply file, and to one while
    /// a process a call of the session started may still be running.
    pub const SUPERVISOR_WRITE: &str = "supervisor.write";
    /// The supervisor's Skill call for anything but the run skill.
    pub const SUPERVISOR_SKILL: &str = "supervisor.skill";
    /// A managed policy source that has appeared or changed since the launch, so that the
    /// policy can't be verified (spec 1.7, C40): every call is refused.
    pub const POLICY_CHANGED: &str = "policy.changed";
    /// The guard itself failed: its standard input it can't read or that is past its 4 MiB, a
    /// file, the run's state, the census or the process table it can't read or write, the
    /// run's state lock held past its deadline, or a panic.
    pub const GUARD_FAILED: &str = "guard.failed";
}
