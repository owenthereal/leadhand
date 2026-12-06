//! The run guard's rules (Plan 2, spec 1.3 to 1.5): what a tool call of a guarded run is, who
//! makes it, and whether it may go on.
//!
//! [`parse`] reads the JSON Claude Code gives a PreToolUse or PostToolUse hook, and [`who`]
//! tells the supervisor from a worker.
//!
//! Nothing here fails open: input that can't be read and a caller the guard doesn't know are
//! refusals, each under a rule's name.
//!
//! Nothing calls this module yet: the hook that will is a later task.

pub mod input;

pub use input::{Agent, HookEvent, HookInput, Who, parse, who};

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
}
