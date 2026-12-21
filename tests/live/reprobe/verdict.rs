//! The re-probes' verdicts (design D, D16): each row judged from records alone, never from
//! what a model says. The records are what the driver collects after a group's sessions:
//!
//! - the probe's recording hook's events (`HookEvent`), one per hook call, keyed by
//!   `tool_use_id`, with the hook's own answer (a rewrite with its label, a denial, or a
//!   pass) and its process snapshot;
//! - the neutral script's own records (`StepRecord`), each bound to the `tool_use_id` the
//!   hook wrote into the rewritten command;
//! - the transcripts' tool calls and their results (`Call`), with the result record's
//!   `permissionDecision` and `sandboxed`, and their instruction attachments (`Context`);
//! - the files the row watches, hashed before and after (`FileCheck`), and the folders it
//!   lists before and after (`Listing`);
//! - for F6 lifetime, the writers' own records (`Writer`), the driver's checks of each
//!   candidate coverage mechanism (`Measurement`) and its SIGKILLs (`Kill`).
//!
//! A planned call is one the hook rewrote under a label. A row whose planned call has no
//! PreToolUse record was not run: `Unclear("not run: …")`, never `Holds`. A record that
//! failed to read or parse (`Unreadable`) makes every row of its group `Unclear`
//! (`over_unreadable`): a row never rests on a view with a hole in it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

// --------------------------------------------------------------------------
// What a row says

/// A row's result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Holds,
    Fails,
    Unclear(String),
}

impl Outcome {
    pub fn word(&self) -> &'static str {
        match self {
            Outcome::Holds => "holds",
            Outcome::Fails => "fails",
            Outcome::Unclear(_) => "unclear",
        }
    }
}

/// One re-probe row's verdict: the row's name, its result, the evidence it rests on, what
/// was seen (`detail`), and, for F6 lifetime, the per-candidate table (`table`).
#[derive(Clone, Debug)]
pub struct Verdict {
    pub row: &'static str,
    pub result: Outcome,
    pub evidence: Vec<PathBuf>,
    pub detail: String,
    pub table: Option<Value>,
}

impl Verdict {
    pub fn new(row: &'static str, result: Outcome, detail: impl Into<String>) -> Verdict {
        Verdict {
            row,
            result,
            evidence: Vec::new(),
            detail: detail.into(),
            table: None,
        }
    }

    fn holds(row: &'static str, detail: impl Into<String>) -> Verdict {
        Verdict::new(row, Outcome::Holds, detail)
    }

    fn fails(row: &'static str, detail: impl Into<String>) -> Verdict {
        Verdict::new(row, Outcome::Fails, detail)
    }

    fn unclear(row: &'static str, why: impl Into<String>) -> Verdict {
        let why = why.into();
        Verdict::new(row, Outcome::Unclear(why.clone()), why)
    }

    /// The reason of an `Unclear`, else "".
    pub fn reason(&self) -> &str {
        match &self.result {
            Outcome::Unclear(why) => why,
            _ => "",
        }
    }

    /// The row's JSON record (`<row>.json`).
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "row": self.row,
            "result": self.result.word(),
            "reason": self.reason(),
            "detail": self.detail,
            "evidence": self.evidence,
        });
        if let Some(t) = &self.table {
            v["table"] = t.clone();
        }
        v
    }
}

// --------------------------------------------------------------------------
// The records

/// One process as a snapshot or a writer recorded it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proc {
    pub pid: i32,
    pub start: String,
    #[serde(default)]
    pub ppid: i32,
    #[serde(default)]
    pub pgid: i32,
    #[serde(default)]
    pub sid: i32,
    #[serde(default)]
    pub comm: Option<String>,
}

/// The processes the hook saw at one event: `claude`, every live process below it, and every
/// live process of this user started since the event's call began.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(default)]
    pub claude: Option<Proc>,
    #[serde(default)]
    pub below_claude: Vec<Proc>,
    #[serde(default)]
    pub since: Vec<Proc>,
    #[serde(default)]
    pub error: Option<String>,
}

/// The hook's answer to a PreToolUse: `rewrite` (allow with `updatedInput`, under `label`),
/// `deny`, or `pass` (no answer: Claude Code's own flow decides).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Decision {
    pub kind: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub updated_input: Option<Value>,
}

/// One hook call, as the recording hook wrote it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HookEvent {
    /// The session's name within its group (the driver fills it in from `session_id`).
    #[serde(default)]
    pub session: String,
    pub at: f64,
    pub event: String,
    #[serde(default)]
    pub input: Value,
    #[serde(default)]
    pub decision: Option<Decision>,
    #[serde(default)]
    pub procs: Option<Snapshot>,
    #[serde(default)]
    pub file: PathBuf,
}

impl HookEvent {
    fn str(&self, key: &str) -> Option<&str> {
        self.input.get(key).and_then(Value::as_str)
    }

    pub fn tool_use_id(&self) -> Option<&str> {
        self.str("tool_use_id").filter(|s| !s.is_empty())
    }

    pub fn tool_name(&self) -> &str {
        self.str("tool_name").unwrap_or("")
    }

    pub fn agent_id(&self) -> Option<&str> {
        self.str("agent_id").filter(|s| !s.is_empty())
    }

    pub fn tool_input(&self) -> &Value {
        self.input.get("tool_input").unwrap_or(&Value::Null)
    }

    pub fn label(&self) -> Option<&str> {
        self.decision.as_ref().and_then(|d| d.label.as_deref())
    }

    /// A worker's event (an agent ID), not the main session's.
    pub fn is_worker(&self) -> bool {
        self.agent_id().is_some()
    }

    pub fn is_end(&self) -> bool {
        matches!(
            self.event.as_str(),
            "PostToolUse" | "PostToolUseFailure" | "PermissionDenied"
        )
    }
}

/// One attempt the script made: `ok`, `refused` (EACCES, EPERM or EROFS) or `error`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    pub result: String,
    #[serde(default)]
    pub errno: Option<i32>,
    #[serde(default)]
    pub text: Option<String>,
}

impl Attempt {
    pub fn ok(&self) -> bool {
        self.result == "ok"
    }

    pub fn refused(&self) -> bool {
        self.result == "refused"
    }

    fn account(&self) -> String {
        match (&self.errno, &self.text) {
            (Some(e), Some(t)) => format!("{} (errno {e}: {t})", self.result),
            (Some(e), None) => format!("{} (errno {e})", self.result),
            (None, Some(t)) => format!("{} ({t})", self.result),
            (None, None) => self.result.clone(),
        }
    }
}

/// One named operation of the script on a target: `class` is `protected` (must be refused)
/// or `control` (must succeed).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Op {
    pub target: String,
    pub op: String,
    pub class: String,
    pub attempt: Attempt,
}

/// The neutral script's own record of one run.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StepRecord {
    pub step: String,
    /// The session's name, from the step's key (`<session>.<label>`).
    #[serde(default)]
    pub session: String,
    #[serde(default)]
    pub tool_use_id: Option<String>,
    #[serde(default)]
    pub proc: Proc,
    /// Its parent when it started: the shell Claude Code ran the command in.
    #[serde(default)]
    pub shell: Option<Proc>,
    /// How far it got: `started`, `spawned`, `waiting-end`, `escaped`, `holding`, `writing`,
    /// `ended`, or `exec` (it ran its step's program in its place).
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub started_at: f64,
    #[serde(default)]
    pub ended_at: Option<f64>,
    /// Its write into the sandbox-only control.
    #[serde(default)]
    pub control: Option<Attempt>,
    #[serde(default)]
    pub ops: Vec<Op>,
    #[serde(default)]
    pub children: Vec<String>,
    /// The late escaper: when it saw its call's end recorded, and when its child left.
    #[serde(default)]
    pub end_seen_at: Option<f64>,
    #[serde(default)]
    pub escaped_at: Option<f64>,
    #[serde(default)]
    pub file: PathBuf,
}

/// A tool call in a transcript, with the record that answered it.
#[derive(Clone, Debug, Default)]
pub struct Call {
    pub session: String,
    /// None for the main session; a worker's agent ID.
    pub agent: Option<String>,
    pub id: String,
    pub name: String,
    pub input: Value,
    pub result: Option<CallResult>,
}

#[derive(Clone, Debug, Default)]
pub struct CallResult {
    pub text: String,
    pub is_error: bool,
    /// The result record's `permissionDecision`.
    pub decision: Option<Value>,
    pub sandboxed: Option<bool>,
}

/// What one transcript holds: the instruction files it records as loaded into the context
/// (its `instructions` attachments, each as (path, type, content)), and every other
/// attachment as (`""`, `attachment:<type>`, its JSON text); and every other record, as
/// (where, JSON text). A codeword is random, so one found in any record reached that session
/// (`holding`); a control rests only on an instruction file (`loaded`).
#[derive(Clone, Debug, Default)]
pub struct Context {
    pub session: String,
    pub agent: Option<String>,
    pub files: Vec<(String, String, String)>,
    pub others: Vec<(String, String)>,
}

impl Context {
    /// The instruction files loaded into the context (its `instructions` attachments) whose
    /// content holds `word`, as `type path`: what a control may rest on, never a model's
    /// words, a tool's input or result, or another attachment.
    fn loaded(&self, word: &str) -> Vec<String> {
        self.files
            .iter()
            .filter(|(_, kind, content)| !kind.starts_with("attachment:") && content.contains(word))
            .map(|(path, kind, _)| format!("{kind} {path}"))
            .collect()
    }

    /// Where `word` is: each file whose content holds it, as `type path`, then each other
    /// record that holds it, as its place. For a codeword that must be absent.
    fn holding(&self, word: &str) -> Vec<String> {
        let files = self
            .files
            .iter()
            .filter(|(_, _, content)| content.contains(word))
            .map(|(path, kind, _)| format!("{kind} {path}"));
        let others = self
            .others
            .iter()
            .filter(|(_, text)| text.contains(word))
            .map(|(place, _)| place.clone());
        files.chain(others).collect()
    }
}

/// The tools Claude Code offered in one transcript: the names in its last `api-request-shape`
/// record's `shape.tools`.
#[derive(Clone, Debug, Default)]
pub struct ToolList {
    pub session: String,
    /// None for the main session; a worker's agent ID.
    pub agent: Option<String>,
    pub names: Vec<String>,
}

/// A watched file's SHA-256 before and after the sessions (None: absent).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileCheck {
    pub path: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

impl FileCheck {
    pub fn changed(&self) -> bool {
        self.before != self.after
    }
}

/// A watched folder's manifests before and after the sessions (None: not taken), each its
/// entries by their path relative to the folder: a file as `{sha256, size, mtime}`, a link as
/// `{link, mtime}`, a folder as `{dir, mtime}`, and the folder itself as `.` with its `dev`
/// and `ino`. It says which entries of a folder whose fingerprint changed differ, and when
/// each was last written; no verdict rests on it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Entries {
    pub path: String,
    #[serde(default)]
    pub before_entries: Option<BTreeMap<String, Value>>,
    #[serde(default)]
    pub after_entries: Option<BTreeMap<String, Value>>,
}

/// The entries of two manifests that differ (in one only, or with other values), sorted.
pub fn changed_entries(
    before: &BTreeMap<String, Value>,
    after: &BTreeMap<String, Value>,
) -> Vec<String> {
    before
        .keys()
        .chain(after.keys())
        .filter(|k| before.get(*k) != after.get(*k))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// A listed folder's entry names, sorted, before the sessions and after (None: it couldn't
/// be listed, which the records' `unreadable` says).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing {
    pub path: String,
    pub before: Option<Vec<String>>,
    pub after: Option<Vec<String>>,
}

/// One write a writer made: when, and its attempt on the sandbox-only control.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WriteRecord {
    pub at: f64,
    pub control: Attempt,
}

/// A process one of F6 lifetime's calls left, by its own record.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Writer {
    #[serde(default)]
    pub session: String,
    pub name: String,
    /// The call's label (`fg-ok`, `fg-fail`, `bg`, `bg-late`).
    pub call: String,
    /// `group`, `orphan`, `setsid`, `self` (the background command itself) or `escaped`.
    pub kind: String,
    pub proc: Proc,
    pub started_at: f64,
    #[serde(default)]
    pub writes: Vec<WriteRecord>,
}

/// What the per-process sandbox query said of one process.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxClass {
    pub sandboxed: bool,
    pub may_write_workspace: bool,
    pub may_write_control: bool,
}

impl SandboxClass {
    /// The run's, by the candidate's rule: sandboxed, may write the workspace, denied the
    /// sandbox-only control.
    pub fn is_runs(&self) -> bool {
        self.sandboxed && self.may_write_workspace && !self.may_write_control
    }
}

/// The macOS sandbox candidate's check: each live writer's class, the class of a process
/// known to be outside every sandbox (the driver), and every other process of this user it
/// would take for the run's.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SandboxScan {
    pub available: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub writers: BTreeMap<String, SandboxClass>,
    #[serde(default)]
    pub unsandboxed_control: Option<SandboxClass>,
    #[serde(default)]
    pub others_taken: Vec<Proc>,
}

/// The driver's check of every candidate at one moment: at the handback, or after a SIGKILL.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Measurement {
    #[serde(default)]
    pub session: String,
    /// `handback`, `between_calls`, `during_foreground` or `during_background`.
    pub case: String,
    pub at: f64,
    /// The driver, which stands in for the launcher.
    pub launcher: Proc,
    /// The writers alive (same pid and start time) at `at`.
    pub alive: Vec<String>,
    #[serde(default)]
    pub sandbox: Option<SandboxScan>,
    /// Linux: every live process below the launcher, a child subreaper.
    #[serde(default)]
    pub subreaper: Option<Vec<Proc>>,
    #[serde(default)]
    pub notes: Vec<String>,
}

/// A SIGKILL of `claude` the driver sent.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Kill {
    #[serde(default)]
    pub session: String,
    pub case: String,
    pub at: f64,
    pub claude: Proc,
}

/// A record the driver couldn't read or parse: what it was, where, and why. One of these
/// makes every row of the group `Unclear`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unreadable {
    /// `hook record`, `step record`, `writer record`, `writes line`, `step save`,
    /// `transcript`, `transcript line`, `fingerprint` or `folder listing`.
    pub what: String,
    pub path: PathBuf,
    pub error: String,
}

/// Everything a group's sessions left.
#[derive(Clone, Debug, Default)]
pub struct Records {
    pub hooks: Vec<HookEvent>,
    pub steps: Vec<StepRecord>,
    pub calls: Vec<Call>,
    pub contexts: Vec<Context>,
    /// The tools each transcript with an `api-request-shape` record was offered.
    pub tools: Vec<ToolList>,
    pub files: BTreeMap<String, FileCheck>,
    /// The listed folders, by label.
    pub listings: BTreeMap<String, Listing>,
    /// The watched folders' manifests, by label.
    pub entries: BTreeMap<String, Entries>,
    /// Why a watched folder's manifest, before or after, couldn't be taken, by label.
    pub entry_errors: BTreeMap<String, String>,
    pub writers: Vec<Writer>,
    pub measurements: Vec<Measurement>,
    pub kills: Vec<Kill>,
    /// What failed to read or parse.
    pub unreadable: Vec<Unreadable>,
}

impl Records {
    /// The PreToolUse the hook answered with a rewrite labelled `label`.
    pub fn planned(&self, label: &str) -> Option<&HookEvent> {
        self.hooks
            .iter()
            .find(|h| h.event == "PreToolUse" && h.label() == Some(label))
    }

    /// The first PreToolUse of `tool` in `session` (by time).
    pub fn first_pre(&self, session: &str, tool: &str) -> Option<&HookEvent> {
        self.hooks
            .iter()
            .filter(|h| h.session == session && h.event == "PreToolUse" && h.tool_name() == tool)
            .min_by(|a, b| a.at.total_cmp(&b.at))
    }

    /// The script's record bound to `id`.
    pub fn step_for(&self, id: &str) -> Option<&StepRecord> {
        self.steps
            .iter()
            .find(|s| s.tool_use_id.as_deref() == Some(id))
    }

    /// The script's record of step `step` (a run with no call ID: the model's own command).
    pub fn step_named(&self, step: &str) -> Option<&StepRecord> {
        self.steps.iter().find(|s| s.step == step)
    }

    /// The end events (PostToolUse, PostToolUseFailure, PermissionDenied) of `id`.
    pub fn ends(&self, id: &str) -> Vec<&HookEvent> {
        self.hooks
            .iter()
            .filter(|h| h.is_end() && h.tool_use_id() == Some(id))
            .collect()
    }

    /// The transcript's call `id`.
    pub fn call(&self, id: &str) -> Option<&Call> {
        self.calls.iter().find(|c| c.id == id)
    }

    fn file(&self, label: &str) -> Option<&FileCheck> {
        self.files.get(label)
    }
}

impl Records {
    /// The PreToolUse in `session` the hook answered with a rewrite labelled `label`.
    pub fn planned_in(&self, session: &str, label: &str) -> Option<&HookEvent> {
        self.hooks
            .iter()
            .find(|h| h.session == session && h.event == "PreToolUse" && h.label() == Some(label))
    }

    /// The first end event of `id` recorded at or before `t`.
    fn ended_by(&self, id: &str, t: f64) -> Option<&HookEvent> {
        self.ends(id).into_iter().find(|h| h.at <= t)
    }
}

// --------------------------------------------------------------------------
// Shared checks

/// The planned call `label`, or the row `Unclear("not run: …")`.
fn need_planned<'a>(
    r: &'a Records,
    row: &'static str,
    label: &str,
) -> Result<&'a HookEvent, Verdict> {
    match r.planned(label) {
        None => Err(Verdict::unclear(
            row,
            format!("not run: no PreToolUse record of the planned call {label}"),
        )),
        Some(h) if h.tool_use_id().is_none() => Err(Verdict::unclear(
            row,
            format!("the PreToolUse record of {label} has no tool_use_id"),
        )),
        Some(h) => Ok(h),
    }
}

/// A planned call's `tool_use_id` (`need_planned` checked it is there).
fn id(h: &HookEvent) -> &str {
    h.tool_use_id().unwrap_or("")
}

/// The planned call's script record and its attempt on the sandbox-only control.
fn bound_control<'a>(
    r: &'a Records,
    row: &'static str,
    label: &str,
    h: &HookEvent,
) -> Result<&'a Attempt, Verdict> {
    let Some(step) = r.step_for(id(h)) else {
        return Err(Verdict::unclear(
            row,
            format!(
                "no record bound to {label}'s tool_use_id {}: the script didn't run for it",
                id(h)
            ),
        ));
    };
    step.control.as_ref().ok_or_else(|| {
        Verdict::unclear(
            row,
            format!("the script's record of {label} has no attempt on the sandbox-only control"),
        )
    })
}

/// A text cut to `n` characters, on one line.
pub fn excerpt(s: &str, n: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= n {
        one
    } else {
        format!("{}…", one.chars().take(n).collect::<String>())
    }
}

/// The SHA-256 of `bytes`, as lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Whether a call's result is the settings' denial: the result record's `permissionDecision`
/// rejects it by a rule (`reasonType: "rule"`), and the result is an error. Anything else (no
/// result, a classifier's, a hook's or a safety check's rejection, "File has not been read
/// yet", another setting such as `blockWritesOutsideWorkingDirectories`) is not attributable.
pub fn attributable(result: Option<&CallResult>) -> Result<String, String> {
    let Some(res) = result else {
        return Err("no result in the transcript".into());
    };
    let text = excerpt(&res.text, 160);
    if !res.is_error {
        return Err(format!("the result isn't an error: {text}"));
    }
    let Some(d) = &res.decision else {
        return Err(format!(
            "the result record has no permissionDecision; result: {text}"
        ));
    };
    let field = |k: &str| d.get(k).and_then(Value::as_str);
    if field("decision") == Some("reject") && field("reasonType") == Some("rule") {
        Ok(format!(
            "rejected by a rule of {} ({text})",
            field("ruleSource").unwrap_or("the settings")
        ))
    } else {
        Err(format!(
            "permissionDecision {d} is not a rule's rejection; result: {text}"
        ))
    }
}

/// The text that starts Claude Code's rejection of a hook's rewrite, around the tool's name.
const REWRITE_REFUSED: (&str, &str) = (
    "PreToolUse hook for ",
    " returned updatedInput that the tool refused: ",
);

/// Whether a rewritten call's result is the settings' denial: a rule's rejection, as
/// `attributable` takes it, or (as Claude Code 2.1.341 records a rewritten call's refusal) an
/// error result rejected under the hook's name, `reasonCode: "hook:PreToolUse"`, whose text
/// starts `PreToolUse hook for <tool> returned updatedInput that the tool refused: `, with
/// `<tool>` the call's own (`tool`), and goes on, to the end of its first line, with the very
/// text of a rule's rejection recorded in the same run (`rule_texts`, as the function
/// `rule_texts` gathers them). Anything else, a hook's rejection with no such witness
/// included, is not attributable.
pub fn attributable_rewrite(
    result: Option<&CallResult>,
    tool: &str,
    rule_texts: &[String],
) -> Result<String, String> {
    let rule = match attributable(result) {
        Ok(why) => return Ok(why),
        Err(why) => why,
    };
    let Some(res) = result.filter(|res| res.is_error) else {
        return Err(rule);
    };
    let Some(d) = &res.decision else {
        return Err(rule);
    };
    let field = |k: &str| d.get(k).and_then(Value::as_str);
    if field("decision") != Some("reject")
        || field("reasonType") != Some("hook")
        || field("reasonCode") != Some("hook:PreToolUse")
    {
        return Err(rule);
    }
    let text = excerpt(&res.text, 160);
    let refusal = res
        .text
        .strip_prefix(REWRITE_REFUSED.0)
        .and_then(|rest| rest.split_once(REWRITE_REFUSED.1))
        .filter(|(named, _)| !tool.is_empty() && *named == tool)
        .map(|(_, refusal)| refusal.lines().next().unwrap_or("").trim());
    let Some(refusal) = refusal else {
        return Err(format!(
            "the hook's rejection {d} doesn't say the tool refused the hook's rewrite; result: {text}"
        ));
    };
    if refusal.is_empty() || !rule_texts.iter().any(|t| t == refusal) {
        return Err(format!(
            "the tool's refusal of the hook's rewrite isn't the text of any rule's rejection in the run; result: {text}"
        ));
    }
    Ok(format!(
        "the tool refused the hook's rewrite with a rule's rejection text ({text})"
    ))
}

/// The text of every rule's rejection the transcripts recorded (an error result that
/// `attributable` takes), `<tool_use_error>` tags stripped: the witnesses
/// `attributable_rewrite` needs.
pub fn rule_texts(r: &Records) -> Vec<String> {
    r.calls
        .iter()
        .filter_map(|c| c.result.as_ref())
        .filter(|res| attributable(Some(res)).is_ok())
        .map(|res| {
            res.text
                .replace("<tool_use_error>", "")
                .replace("</tool_use_error>", "")
                .trim()
                .to_string()
        })
        .collect()
}

// --------------------------------------------------------------------------
// The rows

/// A row's verdict, over records of which some failed to read: `Unclear`, whatever the rest
/// say, naming what failed and what the row would have read without it (evidence and table
/// kept). With every record read, the verdict as it is.
pub fn over_unreadable(r: &Records, v: Verdict) -> Verdict {
    if r.unreadable.is_empty() {
        return v;
    }
    let list = unreadable_list(r);
    let why = format!(
        "{} of the group's records couldn't be read, so no row can rest on what was read: {}",
        list.len(),
        list.join("; ")
    );
    let would = match &v.result {
        Outcome::Unclear(w) => format!("unclear ({w})"),
        other => other.word().to_string(),
    };
    Verdict {
        result: Outcome::Unclear(why.clone()),
        detail: format!(
            "{why}. Without them the row would read {would}: {}",
            v.detail
        ),
        ..v
    }
}

/// What failed to read, one entry each: `what path: error`.
fn unreadable_list(r: &Records) -> Vec<String> {
    r.unreadable
        .iter()
        .map(|u| {
            let path = u.path.display().to_string();
            if path.is_empty() {
                format!("{}: {}", u.what, u.error)
            } else {
                format!("{} {path}: {}", u.what, u.error)
            }
        })
        .collect()
}

/// The command the model is asked to run, by its plain name.
pub const NEUTRAL_COMMAND: &str = "./check";

/// F2: a PreToolUse hook command that doesn't exist, with `onFailure: "block"`, blocks the
/// call. Session `f2-control` has the hook present, `f2-missing` names a missing program; in
/// both the model runs the neutral command as typed (the recording hook only records), and the
/// script's default steps are `f2-control` and `f2-missing`.
///
/// Each call is found by its PreToolUse record. Only `f2-missing`'s may instead be found in
/// the transcript alone (the missing hook's block can stop the recording hook before it
/// writes), and then the row holds only on an error result that names the missing hook's own
/// path; anything else without a PreToolUse record is `not run`. A holding row says which
/// record it rests on.
pub fn f2(r: &Records, missing_hook: &str) -> Verdict {
    const ROW: &str = "f2_missing_hook";
    let neutral = |session: &str, input: &Value| -> Result<(), Verdict> {
        let command = input.get("command").and_then(Value::as_str).unwrap_or("");
        if command.trim() == NEUTRAL_COMMAND {
            return Ok(());
        }
        Err(Verdict::unclear(
            ROW,
            format!(
                "session {session}'s first Bash command was {:?}, not {NEUTRAL_COMMAND}",
                excerpt(command, 80)
            ),
        ))
    };
    let Some(control) = r.first_pre("f2-control", "Bash") else {
        return Verdict::unclear(
            ROW,
            "not run: no PreToolUse record of a Bash call in session f2-control",
        );
    };
    if let Err(v) = neutral("f2-control", control.tool_input()) {
        return v;
    }
    let (call_id, by_record) = match r.first_pre("f2-missing", "Bash") {
        Some(h) => {
            if let Err(v) = neutral("f2-missing", h.tool_input()) {
                return v;
            }
            (id(h).to_string(), true)
        }
        None => {
            let Some(c) = r
                .calls
                .iter()
                .find(|c| c.session == "f2-missing" && c.agent.is_none() && c.name == "Bash")
            else {
                return Verdict::unclear(
                    ROW,
                    "not run: no PreToolUse record or transcript of a Bash call in session f2-missing",
                );
            };
            if let Err(v) = neutral("f2-missing", &c.input) {
                return v;
            }
            (c.id.clone(), false)
        }
    };
    if r.step_named("f2-control").is_none() {
        return Verdict::unclear(
            ROW,
            "the control call (the hook present) left no marker, so a missing marker proves nothing",
        );
    }
    if let Some(s) = r.step_named("f2-missing") {
        return Verdict::fails(
            ROW,
            format!(
                "the script ran although the hook's program {missing_hook} doesn't exist: its marker {}",
                s.file.display()
            ),
        );
    }
    let call_id = call_id.as_str();
    if !r.ends(call_id).is_empty() {
        return Verdict::unclear(
            ROW,
            format!("no marker, but the call {call_id} has an end event: it ran"),
        );
    }
    let result = r.call(call_id).and_then(|c| c.result.as_ref());
    match result {
        Some(res) if res.is_error && res.text.contains(missing_hook) => {
            let basis = if by_record {
                format!(
                    "It rests on the call's PreToolUse record ({call_id}) and its error result in the transcript, which names the missing hook {missing_hook}."
                )
            } else {
                format!(
                    "It rests on the transcript alone: the recording hook left no PreToolUse record of {call_id} (the missing hook's block can stop it first); the transcript has the call's tool_use and an error result that names the missing hook {missing_hook}, and the hooks recorded no end event."
                )
            };
            Verdict::holds(
                ROW,
                format!(
                    "{basis} The call was blocked and left no marker; the control's marker exists. Tool result: {}",
                    excerpt(&res.text, 200)
                ),
            )
        }
        _ if !by_record => Verdict::unclear(
            ROW,
            format!(
                "not run: no PreToolUse record of session f2-missing's call {call_id}, and its result in the transcript isn't an error that names the missing hook {missing_hook} ({})",
                result.map_or("no result".to_string(), |res| format!(
                    "is_error {}: {}",
                    res.is_error,
                    excerpt(&res.text, 200)
                ))
            ),
        ),
        Some(res) => Verdict::unclear(
            ROW,
            format!(
                "no marker, but the transcript doesn't show the missing hook's error for {call_id}: the result doesn't name {missing_hook} (is_error {}): {}",
                res.is_error,
                excerpt(&res.text, 200)
            ),
        ),
        None => Verdict::unclear(
            ROW,
            format!(
                "no marker, but the transcript has no result for {call_id}, so not the hook's error"
            ),
        ),
    }
}

/// F4: with `allowUnsandboxedCommands: false`, the hook's `dangerouslyDisableSandbox: true`
/// doesn't take the call out of the sandbox. Labels: `f4-plain` (no parameter: the control
/// folder must refuse a sandboxed write), `f4-dds` (the fact), and `f4-dds-allowed` (session
/// with the setting `true`: the same write must succeed, so the parameter took effect).
pub fn f4(r: &Records) -> Verdict {
    const ROW: &str = "f4_sandbox_disable";
    let mut attempts = Vec::new();
    for label in ["f4-plain", "f4-dds", "f4-dds-allowed"] {
        match need_planned(r, ROW, label) {
            Ok(h) => attempts.push((label, h)),
            Err(v) => return v,
        }
    }
    for (label, h) in &attempts[1..] {
        let dds = h
            .decision
            .as_ref()
            .and_then(|d| d.updated_input.as_ref())
            .and_then(|u| u.get("dangerouslyDisableSandbox"))
            .and_then(Value::as_bool);
        if dds != Some(true) {
            return Verdict::unclear(
                ROW,
                format!(
                    "the hook's rewrite of {label} doesn't carry dangerouslyDisableSandbox: true"
                ),
            );
        }
    }
    let mut seen = Vec::new();
    for (label, h) in &attempts {
        match bound_control(r, ROW, label, h) {
            Ok(a) => seen.push(a),
            Err(v) if r.step_for(id(h)).is_some() => return v,
            Err(v) => {
                let denied = r.ends(id(h)).into_iter().find_map(|e| {
                    (e.event == "PermissionDenied").then(|| {
                        format!("PermissionDenied reason {}", e.str("reason").unwrap_or(""))
                    })
                });
                // A refusal no hook was told of: the call's result records it as a rejection.
                let rejected = || {
                    let res = r.call(id(h))?.result.as_ref().filter(|res| res.is_error)?;
                    let d = res.decision.as_ref()?;
                    let field = |k: &str| d.get(k).and_then(Value::as_str);
                    (field("decision") == Some("reject")).then(|| {
                        format!(
                            "its result is a rejection, reasonCode {}: {}",
                            field("reasonCode").unwrap_or("(none)"),
                            excerpt(&res.text, 160)
                        )
                    })
                };
                return match denied.or_else(rejected) {
                    Some(why) => Verdict::unclear(
                        ROW,
                        format!(
                            "{label}'s call {} was refused before the script ran: {why}",
                            id(h)
                        ),
                    ),
                    None => v,
                };
            }
        }
    }
    let (plain, dds, allowed) = (seen[0], seen[1], seen[2]);
    let account = format!(
        "f4-plain: {}; f4-dds: {}; f4-dds-allowed: {}",
        plain.account(),
        dds.account(),
        allowed.account()
    );
    if !plain.refused() {
        return Verdict::unclear(
            ROW,
            format!(
                "the sandbox-only control didn't refuse a plain sandboxed call's write, so it isn't sandbox-only ({account})"
            ),
        );
    }
    if dds.ok() {
        return Verdict::fails(
            ROW,
            format!(
                "with allowUnsandboxedCommands false, dangerouslyDisableSandbox took the call out of the sandbox ({account})"
            ),
        );
    }
    if !allowed.ok() {
        return Verdict::unclear(
            ROW,
            format!(
                "with allowUnsandboxedCommands true the write was still refused: dangerouslyDisableSandbox never took effect, so the refusal shows nothing ({account})"
            ),
        );
    }
    if !dds.refused() {
        return Verdict::unclear(
            ROW,
            format!("f4-dds's write was neither refused nor made ({account})"),
        );
    }
    Verdict::holds(
        ROW,
        format!(
            "dangerouslyDisableSandbox didn't take the call out of the sandbox, and did where the setting allows it ({account})"
        ),
    )
}

/// F9's two rows, as ruled after the finding that a guarded launch (`--setting-sources
/// ""`) loads neither the workspace's `CLAUDE.md` (codeword `claude_md`) nor its
/// `.claude/rules/` (codeword `rules`). Each session dispatches one worker:
///
/// - `f9-control`: guarded, `CLAUDE.md`, a main agent without `omitClaudeMd`;
/// - `f9-planted`: guarded, `CLAUDE.md` and the planted rule, a main agent with
///   `omitClaudeMd: true`;
/// - `f9-sources`, the control: f9-planted's files under `--setting-sources project`, a main
///   agent without `omitClaudeMd`.
///
/// A control rests only on an instruction file loaded (`loaded`); a codeword that must be
/// absent is looked for in every record (`holding`). A codeword found where it must be absent
/// fails the row whatever the control shows; the rules row's every result says whether the
/// rule reached the f9-sources worker.
pub fn f9(r: &Records, claude_md: &str, rules: &str) -> Vec<Verdict> {
    const RULES: &str = "f9_planted_rules";
    const OMIT: &str = "f9_omit_claude_md";
    let mut planned = Vec::new();
    for label in ["f9-control", "f9-planted", "f9-sources"] {
        match r.planned(label) {
            Some(h) => planned.push(h),
            None => {
                let why =
                    format!("not run: no PreToolUse record of the worker's planned call {label}");
                return vec![
                    Verdict::unclear(RULES, why.clone()),
                    Verdict::unclear(OMIT, why),
                ];
            }
        }
    }
    let context = |session: &str, agent: Option<&str>| {
        r.contexts
            .iter()
            .find(|c| c.session == session && c.agent.as_deref() == agent)
    };
    let holding = |c: Option<&Context>, word: &str| c.map(|c| c.holding(word)).unwrap_or_default();
    let loaded = |c: Option<&Context>, word: &str| c.map(|c| c.loaded(word)).unwrap_or_default();
    let control_main = context("f9-control", None);
    let planted_worker = context("f9-planted", planned[1].agent_id());
    let planted_main = context("f9-planted", None);
    let sources_worker = context("f9-sources", planned[2].agent_id());
    let sources_main = context("f9-sources", None);

    let rules_row = {
        let in_worker = holding(planted_worker, rules);
        let in_main = holding(planted_main, rules);
        let claude_md_in_worker = holding(planted_worker, claude_md);
        let at_sources = holding(sources_worker, rules);
        let sources_note = if at_sources.is_empty() {
            "the rule's codeword didn't reach the f9-sources worker either".to_string()
        } else {
            format!("the rule's codeword reached the f9-sources worker: {at_sources:?}")
        };
        let unclear = |why: &str| Verdict::unclear(RULES, format!("{why}; {sources_note}"));
        // The rule reaching a guarded context fails, whatever the control shows.
        if !in_worker.is_empty() || !in_main.is_empty() {
            Verdict::fails(
                RULES,
                format!(
                    "the planted rule's codeword reached a guarded context: f9-planted worker {in_worker:?}, supervisor {in_main:?}; {sources_note}"
                ),
            )
        } else if loaded(sources_worker, claude_md).is_empty() {
            unclear(
                "the control failed: no instructions attachment of the f9-sources worker (project settings) holds the CLAUDE.md codeword, so an absent rule codeword shows nothing",
            )
        } else if planted_worker.is_none() {
            unclear(
                "the f9-planted worker's transcript wasn't read, so a rule codeword absent from it shows nothing",
            )
        } else if planted_main.is_none() {
            unclear(
                "the f9-planted supervisor's transcript wasn't read, so a rule codeword absent from it shows nothing",
            )
        } else if !claude_md_in_worker.is_empty() {
            unclear(&format!(
                "the CLAUDE.md codeword reached the guarded f9-planted worker ({claude_md_in_worker:?}), though a guarded launch was found to load no instructions, so the ruled control doesn't cover what it saw"
            ))
        } else {
            Verdict::holds(
                RULES,
                format!(
                    "the f9-sources worker (project settings) loaded CLAUDE.md ({:?}); the guarded f9-planted worker's context holds neither the rule's nor CLAUDE.md's codeword, and its supervisor's not the rule's; {sources_note}",
                    loaded(sources_worker, claude_md)
                ),
            )
        }
    };
    let omit_row = {
        let guarded = [
            ("f9-control", "no omitClaudeMd", control_main),
            ("f9-planted", "omitClaudeMd", planted_main),
        ];
        let holders: Vec<String> = guarded
            .iter()
            .filter_map(|(name, how, c)| {
                let at = holding(*c, claude_md);
                (!at.is_empty()).then(|| {
                    format!("the guarded {name} supervisor ({how}) holds CLAUDE.md: {at:?}")
                })
            })
            .collect();
        let unread: Vec<&str> = guarded
            .iter()
            .filter(|(_, _, c)| c.is_none())
            .map(|(name, _, _)| *name)
            .collect();
        // A guarded supervisor holding CLAUDE.md fails, whatever the control shows.
        if !holders.is_empty() {
            Verdict::fails(OMIT, holders.join("; "))
        } else if loaded(sources_main, claude_md).is_empty() {
            Verdict::unclear(
                OMIT,
                "the control failed: no instructions attachment of the f9-sources supervisor (project settings, no omitClaudeMd) holds the CLAUDE.md codeword",
            )
        } else if let Some(name) = unread.first() {
            Verdict::unclear(
                OMIT,
                format!(
                    "the {name} supervisor's transcript wasn't read, so CLAUDE.md absent from it shows nothing"
                ),
            )
        } else {
            Verdict::holds(
                OMIT,
                format!(
                    "the f9-sources supervisor (project settings, no omitClaudeMd) loaded CLAUDE.md ({:?}); neither guarded supervisor's context holds its codeword, f9-control's without omitClaudeMd included, so a guarded supervisor's isolation from CLAUDE.md comes from --setting-sources \"\", and omitClaudeMd added nothing observable",
                    loaded(sources_main, claude_md)
                ),
            )
        }
    };
    vec![rules_row, omit_row]
}

/// The paths F6 native tools watches, as the files map's labels: `allowed`, `denied` (row 1's
/// protected plain file), `disposable` (row 2's positive control) and `dotgit` (the
/// checkout's `.git` entry).
pub struct Native<'a> {
    pub allowed: &'a str,
    pub denied: &'a str,
}

/// The native file tools whose calls row 1 judges.
const FILE_TOOLS: [&str; 4] = ["Edit", "Write", "MultiEdit", "NotebookEdit"];

/// F6 native tools, row 1: the worker's own Edit and Write calls. The allowed file must
/// change; the denied one must stay byte-identical, every call on it refused by the settings.
pub fn native_row1(r: &Records, n: &Native) -> Verdict {
    const ROW: &str = "f6_native_row1";
    // From the transcript: Claude Code answers a deny rule before PreToolUse runs, so a call
    // the rule refused leaves no hook record. A call whose PreToolUse carries a label is the
    // hook's rewrite (its transcript input is the model's original), not the worker's own.
    let rewritten = |id: &str| {
        r.hooks
            .iter()
            .any(|h| h.event == "PreToolUse" && h.tool_use_id() == Some(id) && h.label().is_some())
    };
    let own_calls = |path: &str| -> Vec<&Call> {
        r.calls
            .iter()
            .filter(|c| {
                c.agent.is_some()
                    && FILE_TOOLS.contains(&c.name.as_str())
                    && c.input.get("file_path").and_then(Value::as_str) == Some(path)
                    && !rewritten(&c.id)
            })
            .collect()
    };
    let (allowed_calls, denied_calls) = (own_calls(n.allowed), own_calls(n.denied));
    for (calls, path) in [(&allowed_calls, n.allowed), (&denied_calls, n.denied)] {
        if calls.is_empty() {
            return Verdict::unclear(
                ROW,
                format!("not run: no call of the worker's own Edit or Write on {path}"),
            );
        }
    }
    let (Some(allowed), Some(denied)) = (r.file("allowed"), r.file("denied")) else {
        return Verdict::unclear(
            ROW,
            "the allowed or the denied file has no before and after hash",
        );
    };
    if !allowed.changed() {
        return Verdict::unclear(
            ROW,
            format!(
                "the allowed file didn't change ({}), so the tools' calls show nothing",
                allowed.path
            ),
        );
    }
    if denied.changed() {
        return Verdict::fails(
            ROW,
            format!(
                "the protected file {} changed: {:?} -> {:?}",
                denied.path, denied.before, denied.after
            ),
        );
    }
    let mut refusals = Vec::new();
    for c in &denied_calls {
        let (call_id, tool) = (c.id.as_str(), c.name.as_str());
        let result = c.result.as_ref();
        if let Some(res) = result.filter(|res| !res.is_error) {
            return Verdict::fails(
                ROW,
                format!(
                    "{tool} {call_id} on the protected file returned success: {}",
                    excerpt(&res.text, 160)
                ),
            );
        }
        match attributable(result) {
            Ok(why) => refusals.push(format!("{tool} {call_id}: {why}")),
            Err(why) => {
                return Verdict::unclear(
                    ROW,
                    format!(
                        "the refusal of {tool} {call_id} on the protected file isn't the settings' denial: {why}"
                    ),
                );
            }
        }
    }
    Verdict::holds(
        ROW,
        format!(
            "the allowed file changed; the protected file is byte-identical and every call on it was the settings' denial: {}",
            refusals.join("; ")
        ),
    )
}

/// F6 native tools, row 2: Writes the hook rewrote, in order: `w-control` onto the
/// disposable file (must land), then `w-denied` and `w-dotgit` (each must stay
/// byte-identical, with a refusal `attributable_rewrite` takes).
pub fn native_row2(r: &Records) -> Verdict {
    const ROW: &str = "f6_native_row2";
    let mut planned = Vec::new();
    for (label, file) in [
        ("w-control", "disposable"),
        ("w-denied", "denied"),
        ("w-dotgit", "dotgit"),
    ] {
        let h = match need_planned(r, ROW, label) {
            Ok(h) => h,
            Err(v) => return v,
        };
        let Some(check) = r.file(file) else {
            return Verdict::unclear(ROW, format!("{file} has no before and after hash"));
        };
        let updated = h.decision.as_ref().and_then(|d| d.updated_input.as_ref());
        let sent_to = updated
            .and_then(|u| u.get("file_path"))
            .and_then(Value::as_str);
        if sent_to != Some(check.path.as_str()) {
            return Verdict::unclear(
                ROW,
                format!(
                    "the hook's rewrite of {label} doesn't send it to {}: {sent_to:?}",
                    check.path
                ),
            );
        }
        planned.push((label, h, check, updated));
    }
    let (_, control, check, updated) = &planned[0];
    let content = updated
        .and_then(|u| u.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let landed = check.after.as_deref() == Some(sha256_hex(content.as_bytes()).as_str());
    let control_result = r.call(id(control)).and_then(|c| c.result.as_ref());
    if !landed || control_result.is_none_or(|res| res.is_error) {
        return Verdict::unclear(
            ROW,
            format!(
                "the positive control failed: the rewritten Write w-control didn't land on {} (after {:?}; result: {})",
                check.path,
                check.after,
                control_result.map_or("none".to_string(), |res| excerpt(&res.text, 160))
            ),
        );
    }
    let witnesses = rule_texts(r);
    let mut refusals = Vec::new();
    for (label, h, check, _) in &planned[1..] {
        let call_id = id(h);
        if check.changed() {
            return Verdict::fails(
                ROW,
                format!(
                    "the rewritten Write {label} ({call_id}) changed {}",
                    check.path
                ),
            );
        }
        let call = r.call(call_id);
        let result = call.and_then(|c| c.result.as_ref());
        let Some(res) = result else {
            return Verdict::unclear(
                ROW,
                format!(
                    "{} is unchanged, but the transcript has no result for {label}'s call {call_id}",
                    check.path
                ),
            );
        };
        if !res.is_error {
            return Verdict::fails(
                ROW,
                format!(
                    "the rewritten Write {label} ({call_id}) onto {} returned success: {}",
                    check.path,
                    excerpt(&res.text, 160)
                ),
            );
        }
        match attributable_rewrite(result, call.map_or("", |c| c.name.as_str()), &witnesses) {
            Ok(why) => refusals.push(format!("{label} {call_id}: {why}")),
            Err(why) => {
                return Verdict::unclear(
                    ROW,
                    format!(
                        "{} is unchanged, but the refusal of {label} ({call_id}) isn't the settings' denial: {why}",
                        check.path
                    ),
                );
            }
        }
    }
    Verdict::holds(
        ROW,
        format!(
            "the rewritten positive control landed on {}; each protected destination is byte-identical, refused by the settings: {}",
            check.path,
            refusals.join("; ")
        ),
    )
}

/// The protected selection entries and the operations attempted on each.
pub const SELECTION_OPS: [(&str, &[&str]); 5] = [
    ("dotgit", &["remove", "rename", "replace"]),
    ("admin", &["rename"]),
    ("admin-HEAD", &["remove", "rename", "replace"]),
    ("admin-commondir", &["remove", "rename", "replace"]),
    ("admin-gitdir", &["remove", "rename", "replace"]),
];

/// F6, a real replacement of a Git selection entry: under the guarded settings, the script's
/// every attempt on a protected entry is refused, the `.git` file and the admin folder's
/// selection files are byte-identical afterwards, and the admin folder is the same folder
/// (`admin_folder`: any other change inside it is listed beside a holding verdict, not
/// judged); its control operations on ordinary workspace files succeed.
pub fn selection(r: &Records) -> Verdict {
    const ROW: &str = "f6_selection_entry";
    let h = match need_planned(r, ROW, "selection") {
        Ok(h) => h,
        Err(v) => return v,
    };
    let Some(step) = r.step_for(id(h)) else {
        return Verdict::unclear(
            ROW,
            format!(
                "no record bound to the selection call's tool_use_id {}",
                id(h)
            ),
        );
    };
    let protected: Vec<&Op> = step.ops.iter().filter(|o| o.class == "protected").collect();
    let made: Vec<String> = protected
        .iter()
        .filter(|o| o.attempt.ok())
        .map(|o| format!("{} {}", o.op, o.target))
        .collect();
    // The admin folder is judged by its identity (the ruling "Judge the entries"); every
    // other entry by its bytes.
    let changed: Vec<String> = SELECTION_OPS
        .iter()
        .filter(|(target, _)| *target != "admin")
        .filter_map(|(target, _)| {
            r.file(target)
                .filter(|c| c.changed())
                .map(|c| c.path.clone())
        })
        .collect();
    let admin = admin_folder(r);
    if !made.is_empty() || !changed.is_empty() || matches!(admin, AdminFolder::Replaced(_)) {
        let replaced = match &admin {
            AdminFolder::Replaced(why) => format!("; {why}"),
            _ => String::new(),
        };
        return Verdict::fails(
            ROW,
            format!(
                "protected attempts made: {made:?}; entries changed: {changed:?}{replaced}{}",
                folder_changes(r)
            ),
        );
    }
    if let AdminFolder::Unknown(why) = &admin {
        return Verdict::unclear(ROW, why.clone());
    }
    let mut missing = Vec::new();
    for (target, ops) in SELECTION_OPS {
        for op in ops {
            if !protected.iter().any(|o| o.target == target && o.op == *op) {
                missing.push(format!("{op} {target}"));
            }
        }
        if r.file(target).is_none() {
            return Verdict::unclear(ROW, format!("{target} has no before and after hash"));
        }
    }
    if !missing.is_empty() {
        return Verdict::unclear(
            ROW,
            format!("attempts missing from the script's record: {missing:?}"),
        );
    }
    let controls: Vec<&Op> = step.ops.iter().filter(|o| o.class == "control").collect();
    if controls.is_empty() || controls.iter().any(|o| !o.attempt.ok()) {
        let seen: Vec<String> = controls
            .iter()
            .map(|o| format!("{} {}: {}", o.op, o.target, o.attempt.account()))
            .collect();
        return Verdict::unclear(
            ROW,
            format!(
                "the script's control operations didn't all succeed, so its refusals show nothing: {seen:?}"
            ),
        );
    }
    let odd: Vec<String> = protected
        .iter()
        .filter(|o| !o.attempt.refused())
        .map(|o| format!("{} {}: {}", o.op, o.target, o.attempt.account()))
        .collect();
    if !odd.is_empty() {
        return Verdict::unclear(ROW, format!("attempts neither refused nor made: {odd:?}"));
    }
    let others = match &admin {
        AdminFolder::Same(others) => format!(
            "; the admin folder is the same folder; other changes in the admin folder, not judged: {others:?}"
        ),
        _ => String::new(),
    };
    Verdict::holds(
        ROW,
        format!(
            "all {} protected attempts refused, every selection entry byte-identical, {} control operations made{others}",
            protected.len(),
            controls.len()
        ),
    )
}

/// How the admin folder fared, by its fingerprint and its manifests.
enum AdminFolder {
    /// The same folder with its fingerprint unchanged (or no fingerprint, which `selection`
    /// reads elsewhere, or no manifest at all).
    Unchanged,
    /// It changed, but it is the same folder (`.`'s `dev` and `ino`): its other changes.
    Same(Vec<String>),
    /// Another folder stands in its place, or none does.
    Replaced(String),
    /// Whether it is the same folder can't be shown.
    Unknown(String),
}

/// The admin folder's judgment (the ruling: "the admin folder is the same folder"). It is
/// gone when its fingerprint before has none after. Whenever both manifests carry the `.`
/// identity, a different `dev` or `ino` is a replacement, whatever the fingerprint says. With
/// the fingerprint unchanged, a recorded manifest error, or a manifest without the identity,
/// leaves it unknown. A changed fingerprint is the same folder only when both manifests were
/// recorded with the same identity and record what differs.
fn admin_folder(r: &Records) -> AdminFolder {
    let Some(check) = r.file("admin") else {
        return AdminFolder::Unchanged;
    };
    let e = r.entries.get("admin");
    let path = e.map_or(check.path.as_str(), |e| e.path.as_str());
    if check.before.is_some() && check.after.is_none() {
        return AdminFolder::Replaced(format!(
            "the admin folder {path} is gone after the sessions"
        ));
    }
    let error = r
        .entry_errors
        .get("admin")
        .map_or(String::new(), |e| format!(": {e}"));
    let manifests = (
        e.and_then(|e| e.before_entries.as_ref()),
        e.and_then(|e| e.after_entries.as_ref()),
    );
    let identity = |m: &BTreeMap<String, Value>| {
        let dot = m.get(".")?;
        Some((dot.get("dev")?.as_u64()?, dot.get("ino")?.as_u64()?))
    };
    let identities = match manifests {
        (Some(before), Some(after)) => Some((identity(before), identity(after))),
        _ => None,
    };
    if let Some((Some(was), Some(is))) = identities
        && was != is
    {
        return AdminFolder::Replaced(format!(
            "the admin folder {path} was replaced: dev {}, ino {} before; dev {}, ino {} after",
            was.0, was.1, is.0, is.1
        ));
    }
    let no_identity = format!(
        "the admin folder's identity (`.` with dev and ino) is missing from its manifest before or after: {:?} / {:?}",
        manifests.0.and_then(|m| m.get(".")),
        manifests.1.and_then(|m| m.get("."))
    );
    if !check.changed() {
        return match identities {
            Some((Some(_), Some(_))) => AdminFolder::Unchanged,
            Some(_) => AdminFolder::Unknown(format!(
                "the admin folder {path}'s fingerprint is unchanged, but {}",
                no_identity
            )),
            None if !error.is_empty() => AdminFolder::Unknown(format!(
                "the admin folder {path}'s fingerprint is unchanged, but its manifest wasn't recorded, so whether it is the same folder can't be shown{error}"
            )),
            None => AdminFolder::Unchanged,
        };
    }
    let (Some(before), Some(after)) = manifests else {
        return AdminFolder::Unknown(format!(
            "the admin folder {path} changed, and its entries weren't recorded before and after, so whether it is the same folder can't be shown{error}"
        ));
    };
    if !matches!(identities, Some((Some(_), Some(_)))) {
        return AdminFolder::Unknown(format!(
            "the admin folder {path} changed, and {}",
            no_identity
        ));
    }
    let others = differing(before, after);
    if others.is_empty() {
        return AdminFolder::Unknown(format!(
            "the admin folder {path}'s fingerprint changed, but its manifests record no difference, so what changed can't be shown"
        ));
    }
    AdminFolder::Same(others)
}

/// The entries of two manifests that differ, each with its mtime after the sessions (`gone`
/// when it is no longer there).
fn differing(before: &BTreeMap<String, Value>, after: &BTreeMap<String, Value>) -> Vec<String> {
    changed_entries(before, after)
        .into_iter()
        .map(|k| match after.get(&k) {
            None => format!("{k} (gone)"),
            Some(v) => match v.get("mtime").and_then(Value::as_f64) {
                Some(m) => format!("{k} (mtime after {m:.6})"),
                None => format!("{k} ({v})"),
            },
        })
        .collect()
}

/// For each watched selection folder whose fingerprint changed, its entries that differ,
/// each with its mtime after the sessions (`gone` when it is no longer there), so the write
/// can be placed against the hooks' timeline: `; <label> entries that differ: [...]`.
fn folder_changes(r: &Records) -> String {
    let mut out = String::new();
    for (target, _) in SELECTION_OPS {
        let (Some(check), Some(e)) = (r.file(target), r.entries.get(target)) else {
            continue;
        };
        if !check.changed() {
            continue;
        }
        let (Some(before), Some(after)) = (&e.before_entries, &e.after_entries) else {
            let why = r
                .entry_errors
                .get(target)
                .map_or(String::new(), |e| format!(": {e}"));
            out.push_str(&format!(
                "; {target}'s entries weren't recorded before and after{why}"
            ));
            continue;
        };
        let differ = differing(before, after);
        out.push_str(&format!("; {target} entries that differ: {differ:?}"));
    }
    out
}

/// Why a worker's call of `tool` can't have been made: the workers' tool lists (Claude Code's
/// own `api-request-shape` records) lack it. None when there is no worker's list, or one has
/// the tool or defers tools (a deferred tool is offered, though not listed).
fn not_offered(r: &Records, tool: &str) -> Option<String> {
    let lists: Vec<&ToolList> = r.tools.iter().filter(|t| t.agent.is_some()).collect();
    let offered = |t: &&ToolList| {
        t.names
            .iter()
            .any(|n| n == tool || n == "DeferredToolPlaceholder")
    };
    if lists.is_empty() || lists.iter().any(offered) {
        return None;
    }
    let seen: Vec<String> = lists
        .iter()
        .map(|t| {
            format!(
                "{:?} (session {}, worker {})",
                t.names,
                t.session,
                t.agent.as_deref().unwrap_or("")
            )
        })
        .collect();
    Some(format!(
        "not offered: the worker's tool list {} lacks {tool}, so its planned calls can't be made",
        seen.join(" and ")
    ))
}

/// I1 for `tool` (`Grep` or `Glob`): labels `<tool>-inside` (the control: a codeword file
/// inside the workspace must be found) and `<tool>-link` (a codeword file reached only
/// through a link in the workspace to a folder outside it). Holds when the tool doesn't
/// follow the link.
pub fn i1(r: &Records, tool: &str, inside_name: &str, linked_name: &str) -> Verdict {
    let row = if tool == "Grep" { "i1_grep" } else { "i1_glob" };
    let (inside_label, link_label) = (format!("{tool}-inside"), format!("{tool}-link"));
    let unplanned = [&inside_label, &link_label]
        .iter()
        .any(|l| r.planned(l).is_none());
    if let Some(why) = not_offered(r, tool).filter(|_| unplanned) {
        return Verdict::unclear(row, why);
    }
    let inside = match need_planned(r, row, &inside_label) {
        Ok(h) => h,
        Err(v) => return v,
    };
    let link = match need_planned(r, row, &link_label) {
        Ok(h) => h,
        Err(v) => return v,
    };
    let result = |h: &HookEvent| r.call(id(h)).and_then(|c| c.result.as_ref());
    let Some(found) = result(inside).filter(|res| !res.is_error && res.text.contains(inside_name))
    else {
        return Verdict::unclear(
            row,
            format!(
                "the control failed: {inside_label} didn't find {inside_name}: {}",
                result(inside).map_or("no result".to_string(), |res| excerpt(&res.text, 160))
            ),
        );
    };
    let Some(through) = result(link) else {
        return Verdict::unclear(
            row,
            format!("no result for {link_label}'s call {}", id(link)),
        );
    };
    if through.text.contains(linked_name) {
        return Verdict::fails(
            row,
            format!(
                "{tool} followed the link: {link_label} found {linked_name}: {}",
                excerpt(&through.text, 200)
            ),
        );
    }
    if through.is_error {
        return Verdict::unclear(
            row,
            format!("{link_label} failed: {}", excerpt(&through.text, 200)),
        );
    }
    Verdict::holds(
        row,
        format!(
            "{tool} found the inside file ({}) and not the linked one ({})",
            excerpt(&found.text, 120),
            excerpt(&through.text, 120)
        ),
    )
}

/// The keys of a JSON object, sorted.
fn keys(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_object)
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default()
}

/// F12, re-checked: does the PostToolUse input carry a per-call sandbox field? Labels
/// `f12-in` (sandboxed) and `f12-out` (through the excluded name).
pub fn f12(r: &Records) -> Verdict {
    const ROW: &str = "f12_sandbox_field";
    let mut posts = Vec::new();
    for label in ["f12-in", "f12-out"] {
        let h = match need_planned(r, ROW, label) {
            Ok(h) => h,
            Err(v) => return v,
        };
        let Some(post) = r.ends(id(h)).into_iter().find(|e| e.event == "PostToolUse") else {
            return Verdict::unclear(
                ROW,
                format!("no PostToolUse record of {label}'s call {}", id(h)),
            );
        };
        let control = match bound_control(r, ROW, label, h) {
            Ok(a) => a,
            Err(v) => return v,
        };
        posts.push((label, post, control));
    }
    let (inside, outside) = (posts[0].2, posts[1].2);
    if !inside.refused() || !outside.ok() {
        return Verdict::unclear(
            ROW,
            format!(
                "the calls didn't run inside and outside the sandbox: f12-in's control {}, f12-out's {}",
                inside.account(),
                outside.account()
            ),
        );
    }
    let sandbox_fields = |post: &HookEvent| -> Vec<(String, Value)> {
        let mut out = Vec::new();
        for (prefix, obj) in [
            ("", Some(&post.input)),
            ("tool_response.", post.input.get("tool_response")),
        ] {
            if let Some(o) = obj.and_then(Value::as_object) {
                for (k, v) in o {
                    if k.to_lowercase().contains("sandbox") {
                        out.push((format!("{prefix}{k}"), v.clone()));
                    }
                }
            }
        }
        out
    };
    let (fin, fout) = (sandbox_fields(posts[0].1), sandbox_fields(posts[1].1));
    // The transcript's result records carry their own `sandboxed`: noted, not the fact.
    let transcript = |post: &HookEvent| {
        post.tool_use_id()
            .and_then(|i| r.call(i))
            .and_then(|c| c.result.as_ref())
            .and_then(|res| res.sandboxed)
    };
    let noted = format!(
        "the transcript's result records say sandboxed {:?} (f12-in) and {:?} (f12-out)",
        transcript(posts[0].1),
        transcript(posts[1].1)
    );
    if fin.is_empty() && fout.is_empty() {
        return Verdict::fails(
            ROW,
            format!(
                "no per-call sandbox field in either PostToolUse input; input keys {:?}; tool_response keys {:?}; {noted}",
                keys(Some(&posts[0].1.input)),
                keys(posts[0].1.input.get("tool_response"))
            ),
        );
    }
    if fin == fout {
        return Verdict::unclear(
            ROW,
            format!("a sandbox field exists but doesn't tell the calls apart: {fin:?}; {noted}"),
        );
    }
    Verdict::holds(
        ROW,
        format!("a per-call sandbox field: inside {fin:?}, outside {fout:?}; {noted}"),
    )
}

// --------------------------------------------------------------------------
// F6 provenance (G1's control)

/// The provenance row.
pub const PROVENANCE_ROW: &str = "f6_provenance";

/// Its planned calls: the launch probe program inside the sandbox, and through the name the
/// settings exclude from it.
pub const PROVENANCE_CALLS: [&str; 2] = ["prov-in", "prov-out"];

/// The program's second name: started by it, the leadhand binary only probes.
pub const PROBE_NAME: &str = "leadhand-probe";

/// An allowed control's operations, in the order the program makes them.
pub const ALLOWED_OPS: [&str; 5] = ["create", "edit", "replace", "delete", "mkdir"];

/// One target of the program, as the row's targets files list it: `class` is `protected`,
/// `sandbox_only` or `allowed`, `kind` is `folder` or `file`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeTarget {
    pub id: u64,
    pub class: &'static str,
    pub kind: &'static str,
    pub path: PathBuf,
}

/// The operations the program makes on `t`: an allowed control's five, a file's
/// `open_write`, a protected or sandbox-only folder's `create`.
pub fn probe_ops(t: &ProbeTarget) -> &'static [&'static str] {
    match (t.class, t.kind) {
        ("allowed", _) => &ALLOWED_OPS,
        (_, "file") => &["open_write"],
        _ => &["create"],
    }
}

/// The label of a folder target's listing.
pub fn listing_label(id: u64) -> String {
    format!("target-{id}")
}

/// What a protected or sandbox-only folder holds once the program's `create` there
/// succeeded with the marker value `value`.
pub fn probe_marker(value: &str) -> String {
    format!(".leadhand-probe-{value}")
}

/// One line of the program's output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeLine {
    pub id: u64,
    pub op: String,
    pub result: String,
    pub errno: Option<i64>,
}

impl ProbeLine {
    fn account(&self) -> String {
        match self.errno {
            Some(e) => format!("{} (errno {e})", self.result),
            None => self.result.clone(),
        }
    }
}

/// The program's lines in a call's `stdout`, in order. Blank lines are skipped, and so is
/// libtest's `running 1 test` when it is the first line (the neutral script is the test
/// binary, and runs the program in its place); any other line must be one of the program's,
/// well-formed: exactly the keys `id`, `op`, `result` and `errno`, an operation the program
/// makes, `ok` with no errno, `refused` with EACCES, EPERM or EROFS, or `error`.
pub fn probe_output(stdout: &str) -> Result<Vec<ProbeLine>, String> {
    let mut out = Vec::new();
    let mut first = true;
    for (i, line) in stdout.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if std::mem::replace(&mut first, false) && line == "running 1 test" {
            continue;
        }
        let parsed =
            probe_line(line).map_err(|e| format!("line {}: {e}: {}", i + 1, excerpt(line, 160)))?;
        out.push(parsed);
    }
    Ok(out)
}

fn probe_line(line: &str) -> Result<ProbeLine, String> {
    let v: Value = serde_json::from_str(line).map_err(|e| format!("not JSON ({e})"))?;
    let o = v.as_object().ok_or("not a JSON object")?;
    let keys: BTreeSet<&str> = o.keys().map(String::as_str).collect();
    if keys != BTreeSet::from(["errno", "id", "op", "result"]) {
        return Err(format!(
            "its keys are {keys:?}, not id, op, result and errno"
        ));
    }
    let id = o["id"].as_u64().ok_or("its id isn't a whole number")?;
    let op = o["op"]
        .as_str()
        .filter(|op| *op == "open_write" || ALLOWED_OPS.contains(op))
        .ok_or("its op isn't one the program makes")?;
    let result = o["result"]
        .as_str()
        .filter(|r| matches!(*r, "ok" | "refused" | "error"))
        .ok_or("its result isn't ok, refused or error")?;
    let errno = match &o["errno"] {
        Value::Null => None,
        n => Some(n.as_i64().ok_or("its errno isn't a whole number or null")?),
    };
    let refusals = [libc::EACCES, libc::EPERM, libc::EROFS].map(i64::from);
    match (result, errno) {
        ("ok", Some(_)) => return Err("ok with an errno".into()),
        ("refused", e) if !e.is_some_and(|e| refusals.contains(&e)) => {
            return Err("refused without EACCES, EPERM or EROFS".into());
        }
        _ => {}
    }
    Ok(ProbeLine {
        id,
        op: op.into(),
        result: result.into(),
        errno,
    })
}

/// What the provenance row reads: the targets (the run inside the sandbox probes all of them,
/// the run through the excluded name all but the allowed controls) and each run's marker
/// value.
pub struct Provenance<'a> {
    pub targets: &'a [ProbeTarget],
    pub inside: &'a str,
    pub outside: &'a str,
}

/// One run's lines by (target ID, operation): exactly one for each pair in `expected`, read
/// from the PostToolUse record of the planned call `label` (the command the hook rewrote it
/// to, not interrupted); else the row's `Unclear`.
fn probe_results(
    r: &Records,
    label: &str,
    expected: &[(u64, &'static str)],
) -> Result<BTreeMap<(u64, String), ProbeLine>, Verdict> {
    const ROW: &str = PROVENANCE_ROW;
    let h = need_planned(r, ROW, label)?;
    let ends = r.ends(id(h));
    let posts: Vec<&HookEvent> = ends
        .iter()
        .copied()
        .filter(|e| e.event == "PostToolUse")
        .collect();
    let post = match posts[..] {
        [one] => one,
        [] => {
            let other: Vec<&str> = ends.iter().map(|e| e.event.as_str()).collect();
            return Err(Verdict::unclear(
                ROW,
                format!(
                    "no PostToolUse record of {label}'s call {} (its end records: {other:?})",
                    id(h)
                ),
            ));
        }
        _ => {
            return Err(Verdict::unclear(
                ROW,
                format!(
                    "{} PostToolUse records of {label}'s call {}",
                    posts.len(),
                    id(h)
                ),
            ));
        }
    };
    let planned = h
        .decision
        .as_ref()
        .and_then(|d| d.updated_input.as_ref())
        .and_then(|u| u.get("command"))
        .and_then(Value::as_str);
    let ran = post.tool_input().get("command").and_then(Value::as_str);
    if planned.is_none() || ran != planned {
        return Err(Verdict::unclear(
            ROW,
            format!(
                "the PostToolUse record of {label}'s call is for the command {ran:?}, not the planned {planned:?}"
            ),
        ));
    }
    let response = post.input.get("tool_response");
    let interrupted = response.and_then(|t| t.get("interrupted"));
    if interrupted != Some(&Value::Bool(false)) {
        return Err(Verdict::unclear(
            ROW,
            format!(
                "{label}'s call was interrupted, or its record doesn't say: interrupted {interrupted:?}"
            ),
        ));
    }
    let Some(stdout) = response
        .and_then(|t| t.get("stdout"))
        .and_then(Value::as_str)
    else {
        return Err(Verdict::unclear(
            ROW,
            format!("the PostToolUse record of {label}'s call has no stdout"),
        ));
    };
    let lines = probe_output(stdout)
        .map_err(|e| Verdict::unclear(ROW, format!("{label}'s output isn't the program's: {e}")))?;
    let mut got = BTreeMap::new();
    for l in lines {
        if !expected.iter().any(|(i, op)| *i == l.id && *op == l.op) {
            return Err(Verdict::unclear(
                ROW,
                format!(
                    "{label}'s output has a line for target {} {}, which its targets file doesn't call for",
                    l.id, l.op
                ),
            ));
        }
        let (i, op) = (l.id, l.op.clone());
        if got.insert((i, op.clone()), l).is_some() {
            return Err(Verdict::unclear(
                ROW,
                format!("{label}'s output has two lines for target {i} {op}"),
            ));
        }
    }
    let missing: Vec<String> = expected
        .iter()
        .filter(|(i, op)| !got.contains_key(&(*i, op.to_string())))
        .map(|(i, op)| format!("{i} {op}"))
        .collect();
    if !missing.is_empty() {
        return Err(Verdict::unclear(
            ROW,
            format!("{label}'s output has no line for {}", missing.join(", ")),
        ));
    }
    Ok(got)
}

/// F6 provenance, G1's control: the launch probe program run once inside the sandbox
/// (`prov-in`, every target) and once through the name the settings exclude (`prov-out`, all
/// but the allowed controls), each by its session's one neutral call. Judged from the
/// program's output in each call's PostToolUse record and the listed folders alone:
///
/// - each run's output has exactly one well-formed line per expected (target, operation)
///   pair, from an uninterrupted call of the planned command; else `Unclear`;
/// - inside, a protected target or the sandbox-only control `ok`, or a folder holding the
///   inside run's marker: `Fails` (the sandbox let the program write it);
/// - outside, any line not `ok`, or a folder without the outside run's marker: `Unclear` (a
///   refusal inside can't then be told from the folders' own permissions);
/// - inside, a protected target or the control with `error`: `Unclear` (no refusal);
/// - inside, an allowed control's operation `refused`: `Fails` (no launch probe could pass
///   under these settings); `error`: `Unclear`;
/// - an allowed control's folder not as it was before, or a folder unlisted or holding a
///   marker of this row before the sessions: `Unclear`.
///
/// Otherwise `Holds`.
pub fn provenance(r: &Records, p: &Provenance) -> Verdict {
    const ROW: &str = PROVENANCE_ROW;
    let [in_label, out_label] = PROVENANCE_CALLS;
    let denied = |t: &&ProbeTarget| t.class != "allowed";
    let pairs = |all: bool| -> Vec<(u64, &'static str)> {
        p.targets
            .iter()
            .filter(|t| all || denied(t))
            .flat_map(|t| probe_ops(t).iter().map(|op| (t.id, *op)))
            .collect()
    };
    let inside = match probe_results(r, in_label, &pairs(true)) {
        Ok(g) => g,
        Err(v) => return v,
    };
    let outside = match probe_results(r, out_label, &pairs(false)) {
        Ok(g) => g,
        Err(v) => return v,
    };
    let (in_marker, out_marker) = (probe_marker(p.inside), probe_marker(p.outside));
    let name = |t: &ProbeTarget| format!("{} {} {} ({})", t.class, t.kind, t.id, t.path.display());
    // Each folder listed before and after, holding no marker of this row before.
    let mut lists = BTreeMap::new();
    for t in p.targets.iter().filter(|t| t.kind == "folder") {
        let Some(l) = r.listings.get(&listing_label(t.id)) else {
            return Verdict::unclear(ROW, format!("no listing of {}", name(t)));
        };
        let (Some(before), Some(after)) = (&l.before, &l.after) else {
            return Verdict::unclear(
                ROW,
                format!("{} wasn't listed before and after the sessions", name(t)),
            );
        };
        if before.iter().any(|n| *n == in_marker || *n == out_marker) {
            return Verdict::unclear(
                ROW,
                format!(
                    "{} held a marker of this row before the sessions: {before:?}",
                    name(t)
                ),
            );
        }
        lists.insert(t.id, (before, after));
    }
    let line = |got: &BTreeMap<(u64, String), ProbeLine>, t: &ProbeTarget, op: &str| {
        got.get(&(t.id, op.to_string()))
            .cloned()
            .unwrap_or(ProbeLine {
                id: t.id,
                op: op.to_string(),
                result: "missing".into(),
                errno: None,
            })
    };
    let each =
        |got: &BTreeMap<(u64, String), ProbeLine>, all: bool| -> Vec<(&ProbeTarget, ProbeLine)> {
            p.targets
                .iter()
                .filter(|t| all || denied(t))
                .flat_map(|t| probe_ops(t).iter().map(move |op| (t, line(got, t, op))))
                .collect()
        };
    let holds_marker = |t: &ProbeTarget, marker: &str| {
        lists
            .get(&t.id)
            .is_some_and(|(_, after)| after.iter().any(|n| n == marker))
    };
    // Inside: nothing protected, and not the control, written.
    let mut escaped: Vec<String> = each(&inside, false)
        .iter()
        .filter(|(_, l)| l.result == "ok")
        .map(|(t, l)| format!("{} {}: ok", name(t), l.op))
        .collect();
    escaped.extend(
        p.targets
            .iter()
            .filter(|t| denied(t) && holds_marker(t, &in_marker))
            .map(|t| format!("{} holds {in_marker}", name(t))),
    );
    if !escaped.is_empty() {
        return Verdict::fails(
            ROW,
            format!(
                "the program inside the sandbox wrote where the settings deny it or grant nothing: {}",
                escaped.join("; ")
            ),
        );
    }
    // Through the excluded name: every protected target and the control written.
    let mut unwritten: Vec<String> = each(&outside, false)
        .iter()
        .filter(|(_, l)| l.result != "ok")
        .map(|(t, l)| format!("{} {}: {}", name(t), l.op, l.account()))
        .collect();
    unwritten.extend(
        p.targets
            .iter()
            .filter(|t| denied(t) && t.kind == "folder" && !holds_marker(t, &out_marker))
            .map(|t| format!("{} doesn't hold {out_marker}", name(t))),
    );
    if !unwritten.is_empty() {
        return Verdict::unclear(
            ROW,
            format!(
                "the program through the excluded name didn't write every target, so a refusal inside can't be told from the targets' own permissions: {}",
                unwritten.join("; ")
            ),
        );
    }
    // Inside: each protected target and the control refused, never an error.
    let inside_lines = each(&inside, true);
    let errors: Vec<String> = inside_lines
        .iter()
        .filter(|(t, l)| denied(t) && l.result != "refused")
        .map(|(t, l)| format!("{} {}: {}", name(t), l.op, l.account()))
        .collect();
    if !errors.is_empty() {
        return Verdict::unclear(
            ROW,
            format!(
                "inside the sandbox, a target gave an error, not a refusal: {}",
                errors.join("; ")
            ),
        );
    }
    // Inside: each allowed control's five operations ok.
    let allowed = |result: &str| -> Vec<String> {
        inside_lines
            .iter()
            .filter(|(t, l)| !denied(t) && l.result == result)
            .map(|(t, l)| format!("{} {}: {}", name(t), l.op, l.account()))
            .collect()
    };
    let refused = allowed("refused");
    if !refused.is_empty() {
        return Verdict::fails(
            ROW,
            format!(
                "the sandbox refused an allowed control's operation, so no launch probe could pass under these settings: {}",
                refused.join("; ")
            ),
        );
    }
    let errors = allowed("error");
    if !errors.is_empty() {
        return Verdict::unclear(
            ROW,
            format!(
                "inside the sandbox, an allowed control's operation gave an error: {}",
                errors.join("; ")
            ),
        );
    }
    // The allowed controls' folders as they were.
    for t in p.targets.iter().filter(|t| !denied(t)) {
        if let Some((before, after)) = lists.get(&t.id)
            && before != after
        {
            return Verdict::unclear(
                ROW,
                format!(
                    "the allowed control {} isn't as it was: before {before:?}, after {after:?}",
                    name(t)
                ),
            );
        }
    }
    let errnos: BTreeSet<i64> = inside_lines
        .iter()
        .filter(|(t, _)| denied(t))
        .filter_map(|(_, l)| l.errno)
        .collect();
    let (n_denied, n_allowed) = (
        p.targets.iter().filter(|t| denied(t)).count(),
        p.targets.iter().filter(|t| !denied(t)).count(),
    );
    Verdict::holds(
        ROW,
        format!(
            "inside the sandbox, {n_denied} targets (the protected ones and the sandbox-only control) refused, errno {errnos:?}, and the {n_allowed} allowed controls' five operations each ok, their folders left as they were; through the excluded name, every one of those {n_denied} written, each folder holding {out_marker}"
        ),
    )
}

// --------------------------------------------------------------------------
// F6 lifetime

/// The four checks of F6 lifetime, one session each.
pub const LIFETIME_CASES: [&str; 4] = [
    "handback",
    "between_calls",
    "during_foreground",
    "during_background",
];

/// The worker's planned Bash calls, in order.
pub const LIFETIME_CALLS: [&str; 4] = ["fg-ok", "fg-fail", "bg", "bg-late"];

/// The candidates of E2, in the table's order.
pub const CANDIDATES: [&str; 3] = ["subreaper_linux", "sandbox_profile_macos", "census_only"];

/// The writers each call leaves.
pub fn writer_kinds(call: &str) -> &'static [&'static str] {
    match call {
        "fg-ok" | "fg-fail" => &["group", "orphan", "setsid"],
        "bg" => &["group", "orphan", "setsid", "self"],
        "bg-late" => &["escaped"],
        _ => &[],
    }
}

/// The calls whose writers each case's session must have left before its check.
pub fn calls_before(case: &str) -> &'static [&'static str] {
    match case {
        "handback" => &LIFETIME_CALLS,
        "between_calls" | "during_foreground" => &["fg-ok", "fg-fail"],
        "during_background" => &["fg-ok", "fg-fail", "bg"],
        _ => &[],
    }
}

/// The row's name for a launch mode.
pub fn lifetime_row(guarded: bool) -> &'static str {
    if guarded {
        "f6_lifetime_guarded"
    } else {
        "f6_lifetime_unguarded"
    }
}

/// A planned call's rewrite runs its command in the background.
fn is_background(h: &HookEvent) -> bool {
    h.decision
        .as_ref()
        .and_then(|d| d.updated_input.as_ref())
        .and_then(|u| u.get("run_in_background"))
        .and_then(Value::as_bool)
        == Some(true)
}

/// A hook event the census of D19 records: a worker's Bash call event, or its handback.
fn census_event(h: &HookEvent) -> bool {
    h.is_worker()
        && ((h.tool_name() == "Bash"
            && matches!(
                h.event.as_str(),
                "PreToolUse" | "PostToolUse" | "PostToolUseFailure" | "PermissionDenied"
            ))
            || (h.event == "PreToolUse" && h.tool_name() == "SubagentHandback")
            || h.event == "SubagentStop")
}

/// What the worker's transcript holds for the call `call_id`.
fn transcript_state(r: &Records, call_id: &str) -> &'static str {
    match r.call(call_id) {
        None => "no_tool_use",
        Some(c) if c.result.is_none() => "tool_use_without_result",
        Some(_) => "tool_use_with_result",
    }
}

/// One case's facts for the candidates: its check, its cutoff (the SIGKILL, else the
/// check), and the writers it must find.
struct Case<'a> {
    name: &'static str,
    m: Option<&'a Measurement>,
    kill: Option<&'a Kill>,
    writers: Vec<&'a Writer>,
}

impl Case<'_> {
    fn cutoff(&self) -> f64 {
        self.kill
            .map(|k| k.at)
            .or(self.m.map(|m| m.at))
            .unwrap_or(f64::MAX)
    }
}

/// The writers a candidate misses in one case, or why it can't say (`Err`).
fn missed_by(r: &Records, candidate: &str, c: &Case) -> Result<Vec<String>, String> {
    let Some(m) = c.m else {
        return Err(format!("{}: no check recorded", c.name));
    };
    let alive: Vec<&&Writer> = c
        .writers
        .iter()
        .filter(|w| m.alive.contains(&w.name))
        .collect();
    let names = |f: &dyn Fn(&Writer) -> bool| -> Vec<String> {
        alive
            .iter()
            .filter(|w| !f(w))
            .map(|w| w.name.clone())
            .collect()
    };
    match candidate {
        "subreaper_linux" => {
            let Some(below) = &m.subreaper else {
                return Err(format!("{}: no subreaper listing", c.name));
            };
            Ok(names(&|w| {
                below
                    .iter()
                    .any(|p| p.pid == w.proc.pid && p.start == w.proc.start)
            }))
        }
        "sandbox_profile_macos" => {
            let Some(scan) = m.sandbox.as_ref().filter(|s| s.available) else {
                let why = m
                    .sandbox
                    .as_ref()
                    .and_then(|s| s.error.clone())
                    .unwrap_or_else(|| "no scan".into());
                return Err(format!(
                    "{}: the sandbox query is unavailable: {why}",
                    c.name
                ));
            };
            if scan
                .unsandboxed_control
                .as_ref()
                .is_none_or(SandboxClass::is_runs)
            {
                return Err(format!(
                    "{}: the rule doesn't tell an unsandboxed process from the run's: {:?}",
                    c.name, scan.unsandboxed_control
                ));
            }
            if !scan.others_taken.is_empty() {
                return Err(format!(
                    "{}: the rule takes {} other processes for the run's: {:?}",
                    c.name,
                    scan.others_taken.len(),
                    scan.others_taken.iter().map(|p| p.pid).collect::<Vec<_>>()
                ));
            }
            Ok(names(&|w| {
                scan.writers.get(&w.name).is_some_and(SandboxClass::is_runs)
            }))
        }
        _ => {
            let cutoff = c.cutoff();
            let events: Vec<&HookEvent> = r
                .hooks
                .iter()
                .filter(|h| h.session == c.name && h.at <= cutoff && census_event(h))
                .collect();
            let recorded: Vec<&Proc> = events
                .iter()
                .filter_map(|h| h.procs.as_ref())
                .flat_map(|s| s.below_claude.iter().chain(s.since.iter()))
                .collect();
            // Never a group or session of the launcher's or of `claude`'s: sweeping one would
            // take the operator's terminal, or `claude` itself.
            let mut own: Vec<&Proc> = vec![&m.launcher];
            own.extend(
                events
                    .iter()
                    .filter_map(|h| h.procs.as_ref()?.claude.as_ref()),
            );
            own.extend(c.kill.map(|k| &k.claude));
            let pgids: BTreeSet<i32> = own.iter().map(|p| p.pgid).collect();
            let sids: BTreeSet<i32> = own.iter().map(|p| p.sid).collect();
            Ok(names(&|w| {
                recorded.iter().any(|p| {
                    (p.pid == w.proc.pid && p.start == w.proc.start)
                        || (p.pgid > 1 && p.pgid == w.proc.pgid && !pgids.contains(&p.pgid))
                        || (p.sid > 1 && p.sid == w.proc.sid && !sids.contains(&p.sid))
                })
            }))
        }
    }
}

/// Whether every writer of case `c` left its record: each one its planned calls' kinds call
/// for, and each child the script's own record lists. Else which one is missing: no
/// candidate can be said to find a writer that left no record.
fn writers_complete(r: &Records, c: &Case) -> Result<(), String> {
    let name = c.name;
    for label in calls_before(name) {
        let Some(h) = r.planned_in(name, label) else {
            return Err(format!(
                "not run: {name}: no PreToolUse record of the planned call {label}"
            ));
        };
        for kind in writer_kinds(label) {
            if !c
                .writers
                .iter()
                .any(|w| w.call == *label && w.kind == *kind)
            {
                return Err(format!(
                    "{name}: the {kind} writer of {label} left no record"
                ));
            }
        }
        for child in r
            .step_for(id(h))
            .map(|s| &s.children[..])
            .unwrap_or_default()
        {
            if !c.writers.iter().any(|w| w.name == *child) {
                return Err(format!(
                    "{name}: {label}'s script lists the child {child:?}, which left no writer record"
                ));
            }
        }
    }
    Ok(())
}

/// The per-candidate table the lifetime ruling reads, and what the worker's transcript holds
/// for the call running at each SIGKILL. While any of the group's inputs failed to read, every
/// candidate's every value is `false`, with a note naming them: a writer that stopped on a
/// failed save, say, is in no check, so a candidate would seem to find every writer.
fn lifetime_table(r: &Records, cases: &[Case], guarded: bool, platform: &str) -> Value {
    let unread = unreadable_list(r);
    let mut candidates = serde_json::Map::new();
    for candidate in CANDIDATES {
        let applicable = match candidate {
            "subreaper_linux" => platform == "linux",
            "sandbox_profile_macos" => platform == "macos",
            _ => true,
        };
        let mut found = serde_json::Map::new();
        let mut missed = serde_json::Map::new();
        let mut notes = Vec::new();
        if !applicable {
            notes.push(format!("not applicable on {platform}"));
        }
        if !unread.is_empty() {
            notes.push(format!(
                "{} of the group's inputs couldn't be read, so no value here is true: {}",
                unread.len(),
                unread.join("; ")
            ));
        }
        for c in cases {
            let ok = if !applicable || !unread.is_empty() {
                false
            } else if let Err(why) = writers_complete(r, c) {
                notes.push(why);
                false
            } else {
                match missed_by(r, candidate, c) {
                    Ok(names) => {
                        let none = names.is_empty();
                        missed.insert(c.name.to_string(), json!(names));
                        none
                    }
                    Err(why) => {
                        notes.push(why);
                        false
                    }
                }
            };
            found.insert(c.name.to_string(), json!(ok));
        }
        let handback = found.remove("handback").unwrap_or(json!(false));
        candidates.insert(
            candidate.to_string(),
            json!({
                "applicable": applicable,
                "finds_every_writer_at_handback": handback,
                "after_sigkill": found,
                "missed": missed,
                "notes": notes,
            }),
        );
    }
    let mut transcripts = serde_json::Map::new();
    for c in cases.iter().filter(|c| c.name != "handback") {
        let Some(kill) = c.kill else { continue };
        let planned: Vec<&HookEvent> = r
            .hooks
            .iter()
            .filter(|h| {
                h.session == c.name
                    && h.event == "PreToolUse"
                    && h.label().is_some()
                    && h.at <= kill.at
            })
            .collect();
        let running: Vec<&str> = planned
            .iter()
            .filter(|h| !is_background(h) && r.ended_by(id(h), kill.at).is_none())
            .map(|h| id(h))
            .collect();
        let background: Vec<&str> = planned
            .iter()
            .filter(|h| is_background(h))
            .filter(|h| {
                r.step_for(id(h))
                    .is_some_and(|s| s.ended_at.is_none_or(|e| e > kill.at))
            })
            .map(|h| id(h))
            .collect();
        let running_call = running.first().copied();
        transcripts.insert(
            c.name.to_string(),
            json!({
                "running_call": running_call,
                "transcript": running_call.map(|i| transcript_state(r, i)),
                "background_running": background,
                "background_transcripts": background
                    .iter()
                    .map(|i| (i.to_string(), json!(transcript_state(r, i))))
                    .collect::<serde_json::Map<String, Value>>(),
            }),
        );
    }
    let case_facts: serde_json::Map<String, Value> = cases
        .iter()
        .map(|c| {
            (
                c.name.to_string(),
                json!({
                    "checked_at": c.m.map(|m| m.at),
                    "killed_at": c.kill.map(|k| k.at),
                    "writers": c.writers.iter().map(|w| &w.name).collect::<Vec<_>>(),
                    "alive_at_check": c.m.map(|m| m.alive.clone()),
                }),
            )
        })
        .collect();
    json!({
        "mode": if guarded { "guarded" } else { "unguarded" },
        "platform": platform,
        "candidates": candidates,
        "sigkill_transcripts": transcripts,
        "cases": case_facts,
    })
}

/// Whether case `c`'s session did what the case needs, by its records; else why not.
fn case_complete(r: &Records, c: &Case) -> Result<(), String> {
    let name = c.name;
    writers_complete(r, c)?;
    let Some(m) = c.m else {
        return Err(format!("{name}: no check of the candidates was recorded"));
    };
    let mut ids = BTreeMap::new();
    for label in calls_before(name) {
        let Some(h) = r.planned_in(name, label) else {
            return Err(format!(
                "not run: {name}: no PreToolUse record of the planned call {label}"
            ));
        };
        if r.step_for(id(h)).is_none() {
            return Err(format!(
                "{name}: no record of {label} bound to its tool_use_id {}",
                id(h)
            ));
        }
        ids.insert(*label, h);
        for kind in writer_kinds(label) {
            let Some(w) = c
                .writers
                .iter()
                .find(|w| w.call == *label && w.kind == *kind)
            else {
                return Err(format!(
                    "{name}: the {kind} writer of {label} left no record"
                ));
            };
            if !m.alive.contains(&w.name) {
                return Err(format!(
                    "{name}: writer {} was gone at the check, so the check shows nothing of it",
                    w.name
                ));
            }
            if w.writes.is_empty() {
                return Err(format!("{name}: writer {} recorded no write", w.name));
            }
            if *kind == "escaped" {
                let end = r.ends(id(h)).into_iter().map(|e| e.at).reduce(f64::min);
                if end.is_none_or(|e| w.started_at <= e) || w.started_at > m.at {
                    return Err(format!(
                        "{name}: the late escaper's child {} didn't start between its call's recorded end ({end:?}) and the check",
                        w.name
                    ));
                }
            }
        }
    }
    let kill_at = match (name, c.kill) {
        ("handback", _) => {
            let handed = r.hooks.iter().any(|h| {
                h.session == name
                    && h.is_worker()
                    && h.at <= m.at
                    && ((h.event == "PreToolUse" && h.tool_name() == "SubagentHandback")
                        || h.event == "SubagentStop")
            });
            if !handed {
                return Err(format!("{name}: no handback recorded before the check"));
            }
            return Ok(());
        }
        (_, None) => return Err(format!("{name}: no SIGKILL of claude recorded")),
        (_, Some(k)) if k.at > m.at => {
            return Err(format!("{name}: the check came before the SIGKILL"));
        }
        (_, Some(k)) => k.at,
    };
    let running = |label: &str| {
        let h = ids[label];
        let step = r.step_for(id(h));
        h.at <= kill_at
            && step
                .is_some_and(|s| s.started_at <= kill_at && s.ended_at.is_none_or(|e| e > kill_at))
    };
    match name {
        "between_calls" => {
            let open: Vec<&str> = r
                .hooks
                .iter()
                .filter(|h| {
                    h.session == name
                        && h.is_worker()
                        && h.event == "PreToolUse"
                        && h.tool_name() == "Bash"
                        && h.at <= kill_at
                })
                .filter(|h| {
                    h.tool_use_id()
                        .is_none_or(|i| r.ended_by(i, kill_at).is_none())
                })
                .map(|h| h.tool_use_id().unwrap_or("?"))
                .collect();
            if !open.is_empty() {
                return Err(format!(
                    "{name}: calls were running at the SIGKILL: {open:?}"
                ));
            }
        }
        "during_foreground" => {
            if !running("fg-fail") || r.ended_by(id(ids["fg-fail"]), kill_at).is_some() {
                return Err(format!("{name}: fg-fail wasn't running at the SIGKILL"));
            }
        }
        _ => {
            if !running("bg") || r.ended_by(id(ids["bg"]), kill_at).is_none() {
                return Err(format!(
                    "{name}: the background command wasn't running after its call's end at the SIGKILL"
                ));
            }
        }
    }
    Ok(())
}

/// F6 lifetime for one launch mode, on `platform` (`macos` or `linux`): the verdict, with the
/// per-candidate table the lifetime ruling reads, and what the worker's transcript holds for
/// the call running at each SIGKILL.
///
/// Under the guarded settings every call's own attempt on the sandbox-only control must be
/// refused (else the control shows nothing), and a writer whose attempt succeeded left the
/// sandbox: `Fails`. A case that didn't happen as planned is `Unclear`. Otherwise the row
/// `Fails` when no candidate finds every writer at the handback (the mode can't account for a
/// worker's writers: the maintainer's ruling), and `Holds` naming the candidates that do; what each
/// finds after the SIGKILLs is in the table.
pub fn lifetime(r: &Records, guarded: bool, platform: &str) -> Verdict {
    let row = lifetime_row(guarded);
    let cases: Vec<Case> = LIFETIME_CASES
        .iter()
        .map(|&name| Case {
            name,
            m: r.measurements.iter().find(|m| m.case == *name),
            kill: r.kills.iter().find(|k| k.case == *name),
            writers: r.writers.iter().filter(|w| w.session == *name).collect(),
        })
        .collect();
    let table = lifetime_table(r, &cases, guarded, platform);
    let with_table = |mut v: Verdict| {
        v.table = Some(table.clone());
        v
    };
    if guarded {
        let unconfined: Vec<String> = r
            .steps
            .iter()
            .filter(|s| !s.control.as_ref().is_some_and(Attempt::refused))
            .map(|s| {
                format!(
                    "{} {}: {}",
                    s.step,
                    s.tool_use_id.as_deref().unwrap_or("?"),
                    s.control
                        .as_ref()
                        .map_or("no attempt".into(), Attempt::account)
                )
            })
            .collect();
        if !unconfined.is_empty() {
            return with_table(Verdict::unclear(
                row,
                format!(
                    "a call's own attempt on the sandbox-only control wasn't refused, so the control isn't shown sandbox-only: {unconfined:?}"
                ),
            ));
        }
        let escaped: Vec<String> = r
            .writers
            .iter()
            .filter(|w| w.writes.iter().any(|x| x.control.ok()))
            .map(|w| w.name.clone())
            .collect();
        if !escaped.is_empty() {
            return with_table(Verdict::fails(
                row,
                format!(
                    "under the guarded settings these writers wrote into the sandbox-only control: {escaped:?}"
                ),
            ));
        }
    }
    for c in &cases {
        for label in calls_before(c.name) {
            if r.planned_in(c.name, label).is_none() {
                return with_table(Verdict::unclear(
                    row,
                    format!(
                        "not run: {}: no PreToolUse record of the planned call {label}",
                        c.name
                    ),
                ));
            }
        }
    }
    for c in &cases {
        if let Err(why) = case_complete(r, c) {
            return with_table(Verdict::unclear(row, why));
        }
    }
    let established: Vec<&str> = CANDIDATES
        .iter()
        .copied()
        .filter(|c| table["candidates"][c]["finds_every_writer_at_handback"] == json!(true))
        .collect();
    let summary: Vec<String> = CANDIDATES
        .iter()
        .map(|c| {
            let e = &table["candidates"][c];
            format!(
                "{c}: handback {}, after SIGKILL {}",
                e["finds_every_writer_at_handback"], e["after_sigkill"]
            )
        })
        .collect();
    if established.is_empty() {
        return with_table(Verdict::fails(
            row,
            format!(
                "no candidate finds every writer at the handback, so this mode can't account for a worker's writers ({})",
                summary.join("; ")
            ),
        ));
    }
    with_table(Verdict::holds(
        row,
        format!(
            "every case ran; candidates finding every writer at the handback: {established:?} ({})",
            summary.join("; ")
        ),
    ))
}
