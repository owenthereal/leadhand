//! The run guard's rules (Plan 2, spec 1.3 to 1.5): what a tool call of a guarded run is, who
//! makes it, and whether it may go on.
//!
//! [`parse`] reads the JSON Claude Code gives a PreToolUse or PostToolUse hook, and [`who`]
//! tells the supervisor from a worker. [`split`] reads a shell command's words without
//! running a shell.
//!
//! Nothing here fails open: input that can't be read, a caller the guard doesn't know and
//! command text it can't split are refusals, each under a rule's name.
//!
//! Nothing calls this module yet: the hook that will is a later task.

pub mod input;
pub mod words;

pub use input::{Agent, HookEvent, HookInput, Who, parse, who};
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
    /// The caller is neither the run's supervisor nor one of its workers, or the hook's input
    /// can't be read at all.
    pub const SESSION_UNKNOWN: &str = "session.unknown";
    /// A worker's command that the guard can't split into words.
    pub const WORKER_BASH_SPLIT: &str = "worker.bash.split";
}
