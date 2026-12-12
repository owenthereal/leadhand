//! The hook's input, and who is calling (spec 1.3).

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

use super::{Refusal, rule};

/// Which hook a call reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookEvent {
    /// `PreToolUse`: the call is about to run.
    Pre,
    /// `PostToolUse`: the call has run, and `response` holds what it returned.
    Post,
    /// `PostToolUseFailure`: the call has run and failed.
    PostFailure {
        /// `error`: what Claude Code says went wrong.
        error: String,
        /// `is_interrupt`, where the input has it.
        is_interrupt: Option<bool>,
        /// `duration_ms`, where the input has it: how long the call ran.
        duration_ms: Option<u64>,
    },
    /// `PermissionDenied`: Claude Code's permission flow refused the call, so it never ran.
    PermissionDenied,
}

/// One tool call, as Claude Code describes it to a hook.
#[derive(Clone, Debug, PartialEq)]
pub struct HookInput {
    pub event: HookEvent,
    /// `tool_name`.
    pub tool: String,
    /// `tool_input`.
    pub input: Map<String, Value>,
    /// Always there for a PreToolUse input. An event at the end of a call may come without
    /// one, and then says of no call that it ended.
    pub tool_use_id: Option<String>,
    pub session_id: String,
    /// `cwd`: the session's working folder, where the input names one. It is still parsed and
    /// type-checked (a `cwd` that isn't text is refused), though no rule reads it since the
    /// search rules went.
    pub cwd: Option<String>,
    /// Present for a call a subagent makes, absent for the main session's.
    pub agent_id: Option<String>,
    pub agent_type: Option<String>,
    /// `tool_response`.
    pub response: Option<Value>,
}

/// The agent type of the session a launch starts.
pub const SUPERVISOR: &str = "leadhand:supervisor";

/// What a caller the guard doesn't know is told.
pub const LAUNCH: &str = "start this run with the leadhand launch command";

/// A leadhand worker's agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    Implementer,
    Reviewer,
    Verifier,
    Scout,
    Codex,
}

impl Agent {
    pub const ALL: [Agent; 5] = [
        Agent::Implementer,
        Agent::Reviewer,
        Agent::Verifier,
        Agent::Scout,
        Agent::Codex,
    ];

    /// The agent type Claude Code gives this worker's calls.
    pub fn agent_type(self) -> &'static str {
        match self {
            Agent::Implementer => "leadhand:implementer",
            Agent::Reviewer => "leadhand:reviewer",
            Agent::Verifier => "leadhand:verifier",
            Agent::Scout => "leadhand:scout",
            Agent::Codex => "leadhand:codex",
        }
    }

    /// The tools this worker's agent file lists (spec 1.4), read from the file itself at
    /// compile time, so the two can't differ. A file with no `tools:` line in its front
    /// matter lists nothing here, where Claude Code would give that agent every tool.
    pub fn tools(self) -> Vec<&'static str> {
        tools_of(match self {
            Agent::Implementer => include_str!("../../agents/implementer.md"),
            Agent::Reviewer => include_str!("../../agents/reviewer.md"),
            Agent::Verifier => include_str!("../../agents/verifier.md"),
            Agent::Scout => include_str!("../../agents/scout.md"),
            Agent::Codex => include_str!("../../agents/codex.md"),
        })
    }
}

/// The tools an agent file's front matter lists on its `tools:` line: names parted by
/// commas. No front matter, no such line, two of them or a line in any other form is no
/// tool at all.
fn tools_of(file: &str) -> Vec<&str> {
    let front_matter = file
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .map(|(front_matter, _)| front_matter);
    let Some(front_matter) = front_matter else {
        return Vec::new();
    };
    let mut lines = front_matter
        .lines()
        .filter_map(|line| line.strip_prefix("tools:"));
    let (Some(list), None) = (lines.next(), lines.next()) else {
        return Vec::new();
    };
    let names: Vec<&str> = list.split(',').map(str::trim).collect();
    let is_name = |name: &&str| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if names.iter().all(is_name) {
        names
    } else {
        Vec::new()
    }
}

/// Who makes a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    Supervisor,
    Worker(Agent),
}

/// A JSON value read strictly: an object that names a key twice is an error at any depth,
/// where `serde_json` alone would keep the last one. Two readers of such an object need not
/// agree on what it says.
struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(StrictVisitor).map(Strict)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| E::custom("a number that isn't finite"))
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_string()))
    }

    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(Strict(item)) = seq.next_element()? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut entries = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if entries.contains_key(&key) {
                return Err(de::Error::custom(format!("the key {key:?} stands twice")));
            }
            let Strict(value) = map.next_value()?;
            entries.insert(key, value);
        }
        Ok(Value::Object(entries))
    }
}

/// The refusal of input that can't be read. No rule of its own is named for it, and nothing
/// says who sent it, so it goes under the rule for a caller the guard doesn't know.
fn unreadable(why: impl fmt::Display) -> Refusal {
    Refusal {
        rule: rule::SESSION_UNKNOWN,
        reason: format!("the hook input can't be read: {why}"),
    }
}

/// The text at `key`, which must be there and not empty.
fn text(top: &mut Map<String, Value>, key: &str) -> Result<String, Refusal> {
    match top.remove(key) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s),
        Some(Value::String(_)) => Err(unreadable(format!("`{key}` is empty"))),
        Some(_) => Err(unreadable(format!("`{key}` isn't text"))),
        None => Err(unreadable(format!("it has no `{key}`"))),
    }
}

/// The text at `key`, if the key is there at all. A key that is there holds text that isn't
/// empty: a `null` is not an absent key, since an absent `agent_id` is what marks the
/// supervisor.
fn text_if_there(top: &mut Map<String, Value>, key: &str) -> Result<Option<String>, Refusal> {
    if top.contains_key(key) {
        text(top, key).map(Some)
    } else {
        Ok(None)
    }
}

/// A PostToolUseFailure input's own fields: `error`, and `is_interrupt` and `duration_ms` (a
/// whole number of milliseconds) where each is there.
fn failure(top: &mut Map<String, Value>) -> Result<HookEvent, Refusal> {
    let error = text(top, "error")?;
    let is_interrupt = match top.remove("is_interrupt") {
        None => None,
        Some(Value::Bool(said)) => Some(said),
        Some(_) => return Err(unreadable("`is_interrupt` isn't true or false")),
    };
    let duration_ms = match top.remove("duration_ms") {
        None => None,
        Some(Value::Number(ms)) if ms.as_u64().is_some() => ms.as_u64(),
        Some(_) => return Err(unreadable("`duration_ms` isn't a whole number")),
    };
    Ok(HookEvent::PostFailure {
        error,
        is_interrupt,
        duration_ms,
    })
}

/// The hook input in `bytes`. Anything that isn't one JSON object with the fields above, each
/// of its type, is refused: nothing is guessed, defaulted or skipped. Keys the guard has no
/// field for (`permission_mode`, `transcript_path`, …) are left unread.
pub fn parse(bytes: &[u8]) -> Result<HookInput, Refusal> {
    let Strict(value) = serde_json::from_slice(bytes).map_err(unreadable)?;
    let Value::Object(mut top) = value else {
        return Err(unreadable("it isn't a JSON object"));
    };
    let event = match text(&mut top, "hook_event_name")?.as_str() {
        "PreToolUse" => HookEvent::Pre,
        "PostToolUse" => HookEvent::Post,
        "PostToolUseFailure" => failure(&mut top)?,
        "PermissionDenied" => HookEvent::PermissionDenied,
        other => return Err(unreadable(format!("{other:?} is no event the guard knows"))),
    };
    let tool = text(&mut top, "tool_name")?;
    let input = match top.remove("tool_input") {
        Some(Value::Object(input)) => input,
        Some(_) => return Err(unreadable("`tool_input` isn't an object")),
        None => return Err(unreadable("it has no `tool_input`")),
    };
    // A call that is about to run has its ID. An end event without one is read, and is the
    // end of no call.
    let tool_use_id = match event {
        HookEvent::Pre => Some(text(&mut top, "tool_use_id")?),
        _ => text_if_there(&mut top, "tool_use_id")?,
    };
    Ok(HookInput {
        event,
        tool,
        input,
        tool_use_id,
        session_id: text(&mut top, "session_id")?,
        cwd: text_if_there(&mut top, "cwd")?,
        agent_id: text_if_there(&mut top, "agent_id")?,
        agent_type: text_if_there(&mut top, "agent_type")?,
        response: top.remove("tool_response"),
    })
}

/// Who makes the call (the probed rule, `docs/compatibility.md`, "Hook identity"): the main
/// session running as [`SUPERVISOR`] is the supervisor, a subagent of a worker's type is that
/// worker, and anyone else is refused with [`LAUNCH`].
pub fn who(input: &HookInput) -> Result<Who, Refusal> {
    let worker = |agent_type: &str| {
        Agent::ALL
            .into_iter()
            .find(|a| a.agent_type() == agent_type)
    };
    let known = match (&input.agent_id, input.agent_type.as_deref()) {
        (None, Some(SUPERVISOR)) => Some(Who::Supervisor),
        (None, Some(_)) => None,
        (Some(_), Some(agent_type)) => worker(agent_type).map(Who::Worker),
        (None, None) | (Some(_), None) => None,
    };
    known.ok_or_else(|| Refusal {
        rule: rule::SESSION_UNKNOWN,
        reason: LAUNCH.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;

    use super::*;

    /// A recorded hook input, `tests/fixtures/guard/hook-input/<name>.json`: what a hook of
    /// Claude Code was given, with every path and ID replaced by a made-up one of the same
    /// shape and nothing else changed. The PreToolUse and PostToolUse inputs are from 2.1.334,
    /// `worker-post-bash-failure` (PostToolUseFailure) from 2.1.346 and
    /// `main-permission-denied` (PermissionDenied) from 2.1.341. The agent types are the
    /// recording's own (`lhfacts:probe` for the main session and `lhfacts:worker` for its
    /// subagent in the 2.1.334 inputs, `leadhand:implementer` and `lhreprobe:supervisor` in
    /// the two later ones): a test that needs leadhand's sets them with `as_type`.
    fn recorded(name: &str) -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/guard/hook-input")
            .join(format!("{name}.json"));
        std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    #[track_caller]
    fn parsed(name: &str) -> HookInput {
        parse(&recorded(name)).unwrap_or_else(|r| panic!("{name} is refused: {r:?}"))
    }

    /// The labelled edit of a recording: the same call, as an agent of leadhand's would make
    /// it.
    fn as_type(mut input: HookInput, agent_type: &str) -> HookInput {
        input.agent_type = Some(agent_type.to_string());
        input
    }

    /// A call by `agent_id` running as `agent_type`.
    fn call(agent_id: Option<&str>, agent_type: Option<&str>) -> HookInput {
        HookInput {
            event: HookEvent::Pre,
            tool: "Bash".to_string(),
            input: Map::new(),
            tool_use_id: Some("toolu_01".to_string()),
            session_id: "s".to_string(),
            cwd: None,
            agent_id: agent_id.map(str::to_string),
            agent_type: agent_type.map(str::to_string),
            response: None,
        }
    }

    const SESSION_12: &str = "11111111-1111-4111-8111-111111111111";
    const SESSION_1: &str = "33333333-3333-4333-8333-333333333333";
    const SESSION_4: &str = "55555555-5555-4555-8555-555555555555";
    const SESSION_5: &str = "77777777-7777-4777-8777-777777777777";

    /// A recording: its name, its tool, the letter its tool-use ID repeats, its session, its
    /// agent ID and its input's keys.
    type Recording = (
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        Option<&'static str>,
        &'static [&'static str],
    );

    #[test]
    fn the_recorded_inputs_parse() {
        // A name with `post` is a PostToolUse input, which has a response; a `main` one is the
        // main session's, a `worker` one its subagent's.
        let bash: &[&str] = &["command", "description"];
        let write: &[&str] = &["content", "file_path"];
        let one = Some("a0000000000000001");
        let two = Some("a0000000000000002");
        let rows: [Recording; 9] = [
            ("main-pre-bash", "Bash", "A", SESSION_12, None, bash),
            ("main-post-bash", "Bash", "A", SESSION_12, None, bash),
            ("worker-pre-bash", "Bash", "B", SESSION_1, one, bash),
            ("worker-post-bash", "Bash", "B", SESSION_1, one, bash),
            ("main-pre-write", "Write", "C", SESSION_4, None, write),
            ("worker-pre-write", "Write", "D", SESSION_4, two, write),
            (
                "main-pre-agent",
                "Agent",
                "E",
                SESSION_1,
                None,
                &["description", "prompt", "subagent_type"],
            ),
            (
                "main-pre-sendmessage",
                "SendMessage",
                "F",
                SESSION_5,
                None,
                &[
                    "content",
                    "message",
                    "recipient",
                    "recipient_kind",
                    "summary",
                    "to",
                    "type",
                ],
            ),
            (
                "worker-pre-handback",
                "SubagentHandback",
                "G",
                SESSION_1,
                one,
                &["message"],
            ),
        ];
        for (name, tool, letter, session, agent_id, keys) in rows {
            let got = parsed(name);
            let post = name.contains("-post-");
            let event = if post {
                HookEvent::Post
            } else {
                HookEvent::Pre
            };
            assert_eq!(got.event, event, "{name}");
            assert_eq!(got.tool, tool, "{name}");
            let tool_use_id = format!("toolu_01{}", letter.repeat(22));
            assert_eq!(got.tool_use_id, Some(tool_use_id), "{name}");
            assert_eq!(got.session_id, session, "{name}");
            assert_eq!(got.agent_id.as_deref(), agent_id, "{name}");
            assert_eq!(name.starts_with("worker-"), agent_id.is_some(), "{name}");
            let agent_type = if agent_id.is_some() {
                "lhfacts:worker"
            } else {
                "lhfacts:probe"
            };
            assert_eq!(got.agent_type.as_deref(), Some(agent_type), "{name}");
            let mut got_keys: Vec<&str> = got.input.keys().map(String::as_str).collect();
            got_keys.sort_unstable();
            assert_eq!(got_keys, keys, "{name}");
            assert_eq!(got.response.is_some(), post, "{name}");
        }
    }

    #[test]
    fn a_recorded_call_keeps_its_input_and_its_response() {
        let run = "/private/var/folders/xy/0123456789abcdefghijklmnopqrst/T/lhfacts-f1-Bbbbb2";
        let pre = parsed("worker-pre-bash");
        let command = format!(
            "{run}/docs/runs/lhfabcdef012345/lh-fact-alias --exact live_guard_facts \
             --include-ignored -q lhf-f1-sub-abcdef012345"
        );
        assert_eq!(pre.input["command"], json!(command));
        assert_eq!(
            pre.input["description"],
            json!("Run the lh-fact-alias script with the test arguments")
        );
        let post = parsed("worker-post-bash");
        assert_eq!(post.input, pre.input);
        let response = post.response.unwrap();
        let stdout = response["stdout"].as_str().unwrap();
        assert!(
            stdout.starts_with("running 1 test\nLHFACTS-RESULT {"),
            "{stdout}"
        );
        assert_eq!(response["interrupted"], json!(false));

        let write = parsed("worker-pre-write");
        assert_eq!(write.input["content"], json!("leadhand live facts"));
        let path = write.input["file_path"].as_str().unwrap();
        assert!(
            path.ends_with("/outside/lhf-f4-write-sub-fedcba987654.txt"),
            "{path}"
        );

        let send = parsed("main-pre-sendmessage");
        for key in ["to", "recipient"] {
            assert_eq!(send.input[key], json!("a0000000000000003"), "{key}");
        }
        for key in ["message", "content"] {
            assert_eq!(
                send.input[key],
                json!("Reply with the single word: resumed"),
                "{key}"
            );
        }
    }

    /// A PostToolUseFailure input that Claude Code 2.1.346 gave a guarded worker's hook when
    /// its Bash command exited 1, saved as `recorded` says. The recording kept its keys in
    /// alphabetical order, and so does the saved input.
    #[test]
    fn a_saved_post_tool_use_failure_parses() {
        let got = parsed("worker-post-bash-failure");
        let want = HookEvent::PostFailure {
            error: "Exit code 1\n\nrunning 1 test\nLHR-STEP handback.fg-fail ran; control: refused"
                .to_string(),
            is_interrupt: Some(false),
            duration_ms: Some(235),
        };
        assert_eq!(got.event, want);
        assert_eq!(got.tool, "Bash");
        let id = format!("toolu_01{}", "H".repeat(22));
        assert_eq!(got.tool_use_id, Some(id.clone()));
        assert_eq!(
            got.input["command"],
            json!(format!("./check handback.fg-fail {id}"))
        );
        assert_eq!(got.session_id, "99999999-9999-4999-8999-999999999999");
        assert_eq!(got.response, None);
        assert_eq!(got.agent_id.as_deref(), Some("a0000000000000004"));
        assert_eq!(got.agent_type.as_deref(), Some("leadhand:implementer"));
        assert_eq!(who(&got), Ok(Who::Worker(Agent::Implementer)));
    }

    /// A PermissionDenied input that Claude Code 2.1.341 gave the main session's hook when it
    /// refused a Bash call with `dangerouslyDisableSandbox`, saved as `recorded` says. The
    /// recording kept its keys in alphabetical order, and so does the saved input.
    #[test]
    fn a_saved_permission_denied_parses() {
        let got = parsed("main-permission-denied");
        assert_eq!(got.event, HookEvent::PermissionDenied);
        assert_eq!(got.tool, "Bash");
        let id = format!("toolu_01{}", "I".repeat(22));
        let command = format!("./check f4-allowed.f4-dds-allowed {id}");
        let want = json!({
            "command": command,
            "dangerouslyDisableSandbox": true,
            "description": "Run the check script",
        });
        assert_eq!(Value::Object(got.input.clone()), want);
        assert_eq!(got.tool_use_id, Some(id));
        assert_eq!(got.session_id, "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb");
        assert_eq!(got.response, None);
        // The main session's call: no agent ID.
        assert_eq!(got.agent_id, None);
        assert_eq!(got.agent_type.as_deref(), Some("lhreprobe:supervisor"));
        let input = as_type(got, "leadhand:supervisor");
        assert_eq!(who(&input), Ok(Who::Supervisor));
    }

    #[test]
    fn the_main_session_running_as_the_supervisor_is_the_supervisor() {
        assert_eq!(who(&call(None, Some(SUPERVISOR))), Ok(Who::Supervisor));
        for name in [
            "main-pre-bash",
            "main-post-bash",
            "main-pre-write",
            "main-pre-agent",
        ] {
            let input = as_type(parsed(name), "leadhand:supervisor");
            assert_eq!(who(&input), Ok(Who::Supervisor), "{name}");
        }
    }

    #[test]
    fn a_subagent_of_a_workers_type_is_that_worker() {
        let types = [
            ("leadhand:implementer", Agent::Implementer),
            ("leadhand:reviewer", Agent::Reviewer),
            ("leadhand:verifier", Agent::Verifier),
            ("leadhand:scout", Agent::Scout),
            ("leadhand:codex", Agent::Codex),
        ];
        assert_eq!(types.map(|(_, agent)| agent), Agent::ALL);
        for (agent_type, agent) in types {
            assert_eq!(agent.agent_type(), agent_type);
            let made = call(Some("a0000000000000009"), Some(agent_type));
            assert_eq!(who(&made), Ok(Who::Worker(agent)), "{agent_type}");
            for name in ["worker-pre-bash", "worker-post-bash", "worker-pre-write"] {
                let input = as_type(parsed(name), agent_type);
                assert_eq!(
                    who(&input),
                    Ok(Who::Worker(agent)),
                    "{name} as {agent_type}"
                );
            }
        }
    }

    #[test]
    fn any_other_caller_is_told_to_use_the_launch_command() {
        let refused = Err(Refusal {
            rule: "session.unknown",
            reason: "start this run with the leadhand launch command".to_string(),
        });
        assert_eq!(rule::SESSION_UNKNOWN, "session.unknown");
        let id = Some("a0000000000000009");
        let cases = [
            // No agent ID, and a type that isn't the supervisor's.
            (None, Some("lhfacts:probe")),
            (None, Some("leadhand:implementer")),
            (None, Some("leadhand:codex")),
            (None, Some("general-purpose")),
            (None, Some("Leadhand:Supervisor")),
            (None, Some("leadhand:supervisor ")),
            (None, Some("supervisor")),
            (None, Some("")),
            (None, None),
            // An agent ID, and a type that isn't a worker's.
            (id, Some("lhfacts:worker")),
            (id, Some("leadhand:supervisor")),
            (id, Some("general-purpose")),
            (id, Some("leadhand:Implementer")),
            (id, Some("implementer")),
            (id, Some("leadhand:implementer:x")),
            (id, Some("")),
            (id, None),
        ];
        for (agent_id, agent_type) in cases {
            let input = call(agent_id, agent_type);
            assert_eq!(who(&input), refused, "{agent_id:?} {agent_type:?}");
        }
        // The recordings as they are: the probe's own agent types.
        for name in ["main-pre-bash", "worker-pre-bash", "worker-pre-handback"] {
            assert_eq!(who(&parsed(name)), refused, "{name}");
        }
    }

    /// A whole hook input around `tool_input`'s text.
    fn around(tool_input: &str) -> String {
        format!(
            r#"{{"session_id":"s","agent_type":"leadhand:supervisor","hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{tool_input},"tool_use_id":"t"}}"#
        )
    }

    /// A whole hook input whose `tool_input` holds lists nested `depth` deep.
    fn nested(depth: usize) -> String {
        let (open, close) = ("[".repeat(depth), "]".repeat(depth));
        around(&format!(r#"{{"command":"ls","more":{open}1{close}}}"#))
    }

    #[test]
    fn a_whole_input_of_the_least_fields_parses() {
        let got = parse(around(r#"{"command":"ls"}"#).as_bytes());
        let mut input = Map::new();
        input.insert("command".to_string(), json!("ls"));
        let want = HookInput {
            event: HookEvent::Pre,
            tool: "Bash".to_string(),
            input,
            tool_use_id: Some("t".to_string()),
            session_id: "s".to_string(),
            cwd: None,
            agent_id: None,
            agent_type: Some("leadhand:supervisor".to_string()),
            response: None,
        };
        assert_eq!(got, Ok(want));
    }

    #[test]
    fn input_the_guard_cannot_read_is_refused() {
        let whole = around(r#"{"command":"ls"}"#);
        let without = |key: &str| {
            let mut value: Value = serde_json::from_str(&whole).unwrap();
            assert!(
                value.as_object_mut().unwrap().remove(key).is_some(),
                "{key}"
            );
            value.to_string()
        };
        let with = |key: &str, value: Value| {
            let mut all: Value = serde_json::from_str(&whole).unwrap();
            all.as_object_mut().unwrap().insert(key.to_string(), value);
            all.to_string()
        };
        assert!(parse(nested(20).as_bytes()).is_ok());
        let cases: Vec<(&str, String)> = vec![
            ("nothing", String::new()),
            ("blanks", " \n".to_string()),
            ("not JSON", "PreToolUse".to_string()),
            ("an array", "[]".to_string()),
            ("an empty object", "{}".to_string()),
            ("a string", "\"x\"".to_string()),
            ("null", "null".to_string()),
            ("cut short", whole[..whole.len() - 1].to_string()),
            ("more after it", format!("{whole}{{}}")),
            ("two objects", format!("{whole}\n{whole}")),
            ("no event", without("hook_event_name")),
            ("no tool", without("tool_name")),
            ("no tool input", without("tool_input")),
            ("no tool use ID", without("tool_use_id")),
            ("no session ID", without("session_id")),
            ("another event", with("hook_event_name", json!("Stop"))),
            (
                "an event in another case",
                with("hook_event_name", json!("pretooluse")),
            ),
            (
                "an event that isn't text",
                with("hook_event_name", json!(1)),
            ),
            ("a tool that isn't text", with("tool_name", json!(["Bash"]))),
            ("an empty tool", with("tool_name", json!(""))),
            ("a tool input that is text", with("tool_input", json!("ls"))),
            (
                "a tool input that is a list",
                with("tool_input", json!(["ls"])),
            ),
            ("a tool input that is null", with("tool_input", json!(null))),
            (
                "a tool use ID that isn't text",
                with("tool_use_id", json!(7)),
            ),
            ("an empty tool use ID", with("tool_use_id", json!(""))),
            ("a session ID that is null", with("session_id", json!(null))),
            ("an empty session ID", with("session_id", json!(""))),
            ("an agent ID that is null", with("agent_id", json!(null))),
            ("an agent ID that is a number", with("agent_id", json!(3))),
            ("an empty agent ID", with("agent_id", json!(""))),
            (
                "an agent type that is null",
                with("agent_type", json!(null)),
            ),
            (
                "an agent type that is a list",
                with("agent_type", json!(["leadhand:supervisor"])),
            ),
            ("an empty agent type", with("agent_type", json!(""))),
            (
                "a key twice",
                whole.replacen('{', r#"{"tool_name":"Read","#, 1),
            ),
            (
                "an agent ID twice",
                whole.replacen('{', r#"{"agent_id":"a1","agent_id":"a1","#, 1),
            ),
            (
                "an input key twice",
                around(r#"{"command":"ls","command":"ls"}"#),
            ),
            (
                "a key twice, deeper",
                around(r#"{"command":"ls","more":[{"a":1,"a":2}]}"#),
            ),
            ("a lone surrogate", around(r#"{"command":"a\ud800b"}"#)),
            ("a lone low surrogate", around(r#"{"command":"a\udc00b"}"#)),
            ("a lone surrogate in a key", around(r#"{"a\ud800":1}"#)),
            ("nested too deep", nested(200)),
        ];
        for (what, text) in cases {
            let got = parse(text.as_bytes());
            let reason = match &got {
                Err(Refusal {
                    rule: "session.unknown",
                    reason,
                }) => reason,
                _ => panic!("{what}: {got:?}"),
            };
            assert!(
                reason.starts_with("the hook input can't be read: "),
                "{what}: {reason}"
            );
        }
        // Bytes that aren't UTF-8, inside a string and outside one.
        let mut inside = around(r#"{"command":"a?b"}"#).into_bytes();
        let at = inside.iter().position(|b| *b == b'?').unwrap();
        inside[at] = 0xff;
        for bytes in [inside, b"\xff".to_vec()] {
            let got = parse(&bytes);
            let reason = match &got {
                Err(Refusal {
                    rule: "session.unknown",
                    reason,
                }) => reason,
                _ => panic!("{bytes:?}: {got:?}"),
            };
            assert!(
                reason.starts_with("the hook input can't be read: "),
                "{reason}"
            );
        }
    }

    /// A reason is shown to the caller and logged, so what it quotes of the input carries no
    /// control character into either.
    #[test]
    fn a_reason_escapes_what_it_quotes_of_the_input() {
        let whole = around(r#"{"command":"ls"}"#);
        let unsafe_char = |c: char| c.is_control() || c == '\u{202e}';
        // An event the guard doesn't know, and a key that stands twice.
        let mut event: Value = serde_json::from_str(&whole).unwrap();
        event["hook_event_name"] = json!("Stop\u{1b}[31m\n\u{202e}");
        let key = r#""\u001b[31m\n\u202e""#;
        let twice = whole.replacen('{', &format!("{{{key}:1,{key}:2,"), 1);
        for text in [event.to_string(), twice] {
            let refusal = parse(text.as_bytes()).unwrap_err();
            assert!(
                !refusal.reason.contains(unsafe_char),
                "{:?}",
                refusal.reason
            );
        }
    }

    /// A lone surrogate can't stand in the text `split` is given, so it is refused here, before
    /// any rule reads the command (the plan's Review Focus 2, "bytes that aren't UTF-8").
    #[test]
    fn a_command_with_a_lone_surrogate_is_refused_whole() {
        let recorded = String::from_utf8(recorded("worker-pre-bash")).unwrap();
        assert!(parse(recorded.as_bytes()).is_ok());
        let with = recorded.replacen("--exact", r"--exact\udcff", 1);
        assert_ne!(with, recorded);
        let got = parse(with.as_bytes());
        assert!(
            matches!(
                &got,
                Err(Refusal {
                    rule: "session.unknown",
                    ..
                })
            ),
            "{got:?}"
        );
    }

    #[test]
    fn what_the_input_holds_beyond_its_fields_is_no_ones_business() {
        let whole = around(r#"{"command":"ls"}"#);
        let more = whole.replacen(
            '{',
            r#"{"transcript_path":"/x","effort":{"level":"low"},"new":[1,null],"#,
            1,
        );
        assert_eq!(parse(more.as_bytes()), parse(whole.as_bytes()));
        assert!(parse(more.as_bytes()).is_ok());
    }

    /// Spec 1.4's table. The tools come from the agent files, so this fails when a file's
    /// `tools:` line and the table differ, whichever of the two was changed.
    #[test]
    fn each_worker_has_the_tools_its_agent_file_lists() {
        let reads = ["Bash", "Glob", "Grep", "Read"];
        let table: [(Agent, &[&str]); 5] = [
            (
                Agent::Implementer,
                &["Bash", "Edit", "Glob", "Grep", "Read", "Write"],
            ),
            (Agent::Reviewer, &reads),
            (Agent::Verifier, &reads),
            (Agent::Scout, &reads),
            (Agent::Codex, &["Bash"]),
        ];
        assert_eq!(table.map(|(agent, _)| agent), Agent::ALL);
        for (agent, want) in table {
            let mut got = agent.tools();
            got.sort_unstable();
            assert_eq!(got, want, "{agent:?}");
        }
    }

    #[test]
    fn a_tools_line_is_read_from_the_front_matter_only() {
        let tools = tools_of;
        assert_eq!(
            tools("---\nname: x\ntools: Read, Bash\n---\nbody\n"),
            ["Read", "Bash"]
        );
        assert_eq!(tools("---\ntools:  Bash \n---\n"), ["Bash"]);
        // No list is no tool, whatever Claude Code makes of it.
        let none: [&str; 0] = [];
        assert_eq!(tools("---\nname: x\n---\ntools: Bash\n"), none);
        assert_eq!(tools("tools: Bash\n"), none);
        assert_eq!(tools("---\nname: x\ntools: Bash\n"), none);
        assert_eq!(tools("---\ntools:\n---\n"), none);
        assert_eq!(tools("---\n tools: Bash\n---\n"), none);
        // A list in a form this reader doesn't know, and a line that stands twice.
        assert_eq!(tools("---\ntools: [Bash, Read]\n---\n"), none);
        assert_eq!(tools("---\ntools: Bash, \"Read\"\n---\n"), none);
        assert_eq!(tools("---\ntools: Bash Read\n---\n"), none);
        assert_eq!(tools("---\ntools: Bash,, Read\n---\n"), none);
        assert_eq!(tools("---\ntools: Bash\ntools: Read\n---\n"), none);
    }

    /// A whole input of the event `event`, built from the least fields with `more` added and
    /// each key of `less` taken out.
    fn built(event: &str, more: Value, less: &[&str]) -> String {
        let mut all: Value = serde_json::from_str(&around(r#"{"command":"false"}"#)).unwrap();
        let top = all.as_object_mut().unwrap();
        top.insert("hook_event_name".to_string(), json!(event));
        for (key, value) in more.as_object().unwrap() {
            top.insert(key.clone(), value.clone());
        }
        for key in less {
            assert!(top.remove(*key).is_some(), "{key}");
        }
        all.to_string()
    }

    /// The two events at the end of a call the guard is registered for beside PostToolUse
    /// (design B, E2). These inputs are built here from the fields Claude Code's documentation
    /// names for each, to reach shapes the saved inputs don't show; a saved input of each is
    /// parsed by `a_saved_post_tool_use_failure_parses` and `a_saved_permission_denied_parses`.
    #[test]
    fn the_end_events_of_a_call_parse_from_built_inputs() {
        let failed = json!({"error": "Exit code 1", "is_interrupt": false, "duration_ms": 12});
        let got = parse(built("PostToolUseFailure", failed.clone(), &[]).as_bytes()).unwrap();
        let want = HookEvent::PostFailure {
            error: "Exit code 1".to_string(),
            is_interrupt: Some(false),
            duration_ms: Some(12),
        };
        assert_eq!(got.event, want);
        assert_eq!(got.tool, "Bash");
        assert_eq!(got.input["command"], json!("false"));
        assert_eq!(got.tool_use_id.as_deref(), Some("t"));
        assert_eq!(got.response, None);
        // Interrupted, and with no word on it.
        let interrupted = json!({"error": "Interrupted", "is_interrupt": true, "duration_ms": 0});
        let got = parse(built("PostToolUseFailure", interrupted, &[]).as_bytes()).unwrap();
        let want = HookEvent::PostFailure {
            error: "Interrupted".to_string(),
            is_interrupt: Some(true),
            duration_ms: Some(0),
        };
        assert_eq!(got.event, want);
        let unsaid = json!({"error": "Exit code 2", "duration_ms": 7});
        let got = parse(built("PostToolUseFailure", unsaid, &[]).as_bytes()).unwrap();
        let want = HookEvent::PostFailure {
            error: "Exit code 2".to_string(),
            is_interrupt: None,
            duration_ms: Some(7),
        };
        assert_eq!(got.event, want);
        // With no duration: the census never reads it, so its absence is no lost record.
        let timeless =
            parse(built("PostToolUseFailure", failed.clone(), &["duration_ms"]).as_bytes());
        let want = HookEvent::PostFailure {
            error: "Exit code 1".to_string(),
            is_interrupt: Some(false),
            duration_ms: None,
        };
        assert_eq!(timeless.map(|input| input.event), Ok(want));
        // A PermissionDenied input, with a key the guard has no field for.
        let denied = json!({"reason": "denied by the settings"});
        let got = parse(built("PermissionDenied", denied, &[]).as_bytes()).unwrap();
        assert_eq!(got.event, HookEvent::PermissionDenied);
        assert_eq!(got.tool, "Bash");
        assert_eq!(got.tool_use_id.as_deref(), Some("t"));
        // An end event with no tool use ID says of no call that it ended; it is read.
        let no_id = [
            ("PostToolUse", json!({"tool_response": {"stdout": ""}})),
            ("PostToolUseFailure", failed.clone()),
            ("PermissionDenied", json!({})),
        ];
        for (event, more) in no_id {
            let got = parse(built(event, more, &["tool_use_id"]).as_bytes());
            assert_eq!(got.map(|input| input.tool_use_id), Ok(None), "{event}");
        }
        // What isn't read: a failure's fields missing or holding what they don't, and a tool
        // use ID that is there and isn't one.
        let failure = |key: &str, value: Value| {
            let mut fields = failed.clone();
            fields[key] = value;
            built("PostToolUseFailure", fields, &[])
        };
        let cases: Vec<(&str, String)> = vec![
            (
                "no error",
                built("PostToolUseFailure", failed.clone(), &["error"]),
            ),
            ("an empty error", failure("error", json!(""))),
            ("an error that isn't text", failure("error", json!(1))),
            (
                "an interruption that is null",
                failure("is_interrupt", json!(null)),
            ),
            (
                "an interruption that is text",
                failure("is_interrupt", json!("false")),
            ),
            (
                "a duration that is null",
                failure("duration_ms", json!(null)),
            ),
            ("a duration below zero", failure("duration_ms", json!(-1))),
            (
                "a duration with a fraction",
                failure("duration_ms", json!(1.5)),
            ),
            (
                "a duration that is text",
                failure("duration_ms", json!("12")),
            ),
            (
                "a tool use ID that is a number",
                failure("tool_use_id", json!(7)),
            ),
            (
                "an empty tool use ID",
                built("PermissionDenied", json!({"tool_use_id": ""}), &[]),
            ),
            (
                "a tool use ID that is null",
                built("PostToolUse", json!({"tool_use_id": null}), &[]),
            ),
            (
                "no tool",
                built("PermissionDenied", json!({}), &["tool_name"]),
            ),
        ];
        for (what, text) in cases {
            let got = parse(text.as_bytes());
            assert!(
                matches!(&got, Err(Refusal { rule: "session.unknown", reason })
                    if reason.starts_with("the hook input can't be read: ")),
                "{what}: {got:?}"
            );
        }
    }

    /// A pin, not a test that failed first: an input of an event the guard isn't registered
    /// for was refused before the end events were known, and still is.
    #[test]
    fn an_input_of_an_event_the_guard_is_not_registered_for_is_refused() {
        for event in [
            "Stop",
            "SubagentStart",
            "UserPromptSubmit",
            "SessionStart",
            "SessionEnd",
            "Notification",
            "PreCompact",
            "PostToolFailure",
            "postToolUseFailure",
            "PostToolUseFailure ",
            "Permissiondenied",
            "PermissionRequest",
            "",
        ] {
            let got = parse(built(event, json!({}), &[]).as_bytes());
            assert!(
                matches!(&got, Err(Refusal { rule: "session.unknown", reason })
                    if reason.starts_with("the hook input can't be read: ")),
                "{event:?}: {got:?}"
            );
        }
    }

    /// The session's working folder, as the input names it. No rule reads it since a worker's
    /// Grep and Glob are refused (the ruling on I1), but it is still parsed and type-checked.
    #[test]
    fn the_working_folder_is_read_where_the_input_names_one() {
        let ws = "/private/var/folders/xy/0123456789abcdefghijklmnopqrst/T/lhfacts-f1-Bbbbb2/repo\
                  /.worktrees/ws";
        assert_eq!(parsed("worker-pre-handback").cwd.as_deref(), Some(ws));
        assert_eq!(parsed("worker-pre-bash").cwd.as_deref(), Some(ws));
        for name in [
            "main-pre-bash",
            "main-post-bash",
            "worker-post-bash",
            "main-pre-write",
            "worker-pre-write",
            "main-pre-agent",
            "main-pre-sendmessage",
        ] {
            let cwd = parsed(name).cwd;
            assert!(
                cwd.as_deref().is_some_and(|cwd| cwd.starts_with('/')),
                "{name}: {cwd:?}"
            );
        }
        // None named, and one that is there and isn't one.
        let whole = around(r#"{"command":"ls"}"#);
        assert_eq!(parse(whole.as_bytes()).map(|input| input.cwd), Ok(None));
        for cwd in [json!(null), json!(""), json!(1), json!(["/x"])] {
            let mut value: Value = serde_json::from_str(&whole).unwrap();
            value["cwd"] = cwd.clone();
            let got = parse(value.to_string().as_bytes());
            assert!(
                matches!(
                    &got,
                    Err(Refusal {
                        rule: "session.unknown",
                        ..
                    })
                ),
                "{cwd}: {got:?}"
            );
        }
    }
}
