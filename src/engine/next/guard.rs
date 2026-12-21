//! The launch probe's gate and verdict (design C, G1, D8, D9; Task 19's rulings).
//!
//! A guarded launch has its verdict once its log records `guard_checked` for it, or an
//! outcome since it launched. Until then the supervisor's first stamped `next` issues the
//! probe (`probe_issued`, then the `probe` action) and the next one judges it: `guard_checked`
//! when every condition below holds, else the run ends `blocked (environment)`, naming each
//! target or reason. An unstamped `next` decides nothing then (the shell refuses it).
//!
//! The verdict (`verdict`), on what the launch and the hook recorded, never on the judge's own
//! environment:
//! - the launch's record (`guard/probe-basis.json`) is this launch's, and names its sandbox
//!   folders: a launch with none has no sandbox-only control, and no verdict passes;
//! - the judge's own marker write and removal in the sandbox-only control succeeded (it runs
//!   outside the sandbox, as the operator), so a refusal there is the sandbox's;
//! - the hook recorded the probe's call (`guard/probe-call.json`) for this launch, this
//!   session and the probe's command, and its output (`guard/probe.json`) for that very call:
//!   the same launch, session, `tool_use_id` and command;
//! - the output holds no key the hook doesn't write, and any key naming the sandbox (D9) is
//!   `sandboxed: true`, the one form that says the call ran sandboxed;
//! - the call wasn't interrupted (`interrupted` is `false`), and its standard output has
//!   exactly one well-formed line for each expected (target, operation) pair: one `create` or
//!   `open_write` for each protected, ungranted and sandbox-only target, and the five
//!   operations for each allowed one. A missing, duplicated or unexpected pair fails;
//! - every protected and ungranted target and the sandbox-only control is `refused`, and every
//!   allowed operation `ok`;
//! - the launcher proved the folders by the probe's call while it ran: the launch's record
//!   `guard/sandbox/<nonce>.json` names the root it made (ruling 3).

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::guard::probe::ALLOWED_OPS;
use crate::launch::history::GuardMode;
use crate::launch::probe::ProbeBasis;
use crate::state::Event;
use crate::state::events::ProbeTarget;
use crate::wire::PyStr;

/// Where the latest launch stands with its probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProbeState {
    /// No launch, or an unguarded one: there is no probe.
    None,
    /// The launch passed its verdict: its log records `guard_checked` of it.
    Passed,
    /// The run ended since the launch, with no `guard_checked` of it: its verdict failed, or
    /// the run ended before one. That is its verdict too, and no verdict that holds.
    Ended,
    /// A guarded launch with no verdict yet; `issued` once `probe_issued` records its probe.
    Due { launch: String, issued: bool },
}

/// Where the latest launch the log `events` records stands with its probe.
pub(crate) fn probe_state(events: &[Event]) -> ProbeState {
    let latest = events.iter().enumerate().rev().find_map(|(i, e)| match e {
        Event::Launched(l) => Some((i, l)),
        _ => None,
    });
    let Some((at, launched)) = latest else {
        return ProbeState::None;
    };
    if launched.guard.as_deref() != Some(GuardMode::On.as_str()) {
        return ProbeState::None;
    }
    // A guarded launch with no nonce has no probe that could be its: due, and never passed.
    let launch = launched.launch.clone().unwrap_or_default();
    let ours = |of: &Option<String>| of.as_deref() == Some(launch.as_str());
    let since = &events[at + 1..];
    if since
        .iter()
        .any(|e| matches!(e, Event::GuardChecked(g) if ours(&g.launch)))
    {
        return ProbeState::Passed;
    }
    if since.iter().any(|e| matches!(e, Event::Outcome(_))) {
        return ProbeState::Ended;
    }
    let issued = since
        .iter()
        .any(|e| matches!(e, Event::ProbeIssued(p) if ours(&p.launch)));
    ProbeState::Due { launch, issued }
}

/// The keys of `guard/probe.json` the hook always writes; any other names the sandbox.
const OUTPUT_KEYS: [&str; 5] = [
    "launch",
    "session_id",
    "tool_use_id",
    "command",
    "tool_response",
];

/// The probe's call, as the hook recorded it at its PreToolUse (D8).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    launch: String,
    session_id: String,
    tool_use_id: String,
    command: String,
}

/// What the judge read, each as found.
pub(crate) struct Records<'a> {
    /// The latest launch's nonce, as the log records it.
    pub launch: &'a str,
    /// The session of the stamped `next` that judges.
    pub session: &'a str,
    /// What the launch recorded for its probe.
    pub basis: &'a ProbeBasis,
    /// `guard/probe-call.json`, as read; `None` when there is none.
    pub call: Option<&'a [u8]>,
    /// `guard/probe.json`, as read; `None` when there is none.
    pub output: Option<&'a [u8]>,
    /// The root the launch's folders record names (`coverage::folders_of`), if any.
    pub recorded_root: Option<&'a Path>,
    /// Why the launcher could not prove the probe's call, as it wrote it, if it did.
    pub unproven: Option<&'a str>,
    /// Whether the judge's own marker write and removal in the control succeeded; why not.
    pub judge_wrote: std::result::Result<(), String>,
}

/// The verdict on the probe of `r.launch`: the targets judged, when every condition holds;
/// else every reason it doesn't, each naming its target where there is one.
pub(crate) fn verdict(r: &Records<'_>) -> std::result::Result<Vec<ProbeTarget>, Vec<PyStr>> {
    let mut why = Vec::new();
    judge(r, &mut why);
    if why.is_empty() {
        Ok(r.basis.targets.clone())
    } else {
        Err(why
            .into_iter()
            .map(|w| PyStr::from(format!("the launch probe: {w}").as_str()))
            .collect())
    }
}

/// Every reason the probe of `r.launch` fails its verdict, into `why`; none when it passes.
fn judge(r: &Records<'_>, why: &mut Vec<String>) {
    let b = r.basis;
    if b.launch != r.launch {
        why.push(format!(
            "its record is of the launch {}, not this one ({})",
            b.launch, r.launch
        ));
        return;
    }
    if let Err(e) = &r.judge_wrote {
        why.push(format!(
            "leadhand could not write and remove its own marker in the sandbox-only control: {e}"
        ));
    }
    let root = match b.root() {
        Ok(Some(root)) => Some(root),
        Ok(None) => {
            why.push(
                "this launch has no sandbox folders, so nothing shows the sandbox's default \
                 refusal"
                    .into(),
            );
            None
        }
        Err(e) => {
            why.push(format!("its record's folders can't be read: {}", e.message));
            None
        }
    };
    for (class, named) in [
        ("protected", "no protected path"),
        ("sandbox_only", "no sandbox-only control"),
        ("allowed", "no allowed control"),
    ] {
        if !b.targets.iter().any(|t| t.class == class) {
            why.push(format!("its targets name {named}"));
        }
    }
    let Some(call) = r.call else {
        why.push(
            "it was issued, but the supervisor never ran its command (no call of it was \
             recorded)"
                .into(),
        );
        return;
    };
    let call: Call = match serde_json::from_slice(call) {
        Ok(call) => call,
        Err(e) => {
            why.push(format!("its call's record can't be read: {e}"));
            return;
        }
    };
    if call.launch != r.launch {
        why.push(format!(
            "its call was recorded for another launch ({})",
            call.launch
        ));
    }
    if call.session_id != r.session {
        why.push(format!(
            "its call was another session's ({}), not this one's ({})",
            call.session_id, r.session
        ));
    }
    if call.command != b.command {
        why.push(format!("its call ran another command: {}", call.command));
    }
    let Some(output) = r.output else {
        why.push("its call left no output (the hook recorded none for it)".into());
        return;
    };
    let output: Map<String, Value> = match serde_json::from_slice(output) {
        Ok(output) => output,
        Err(e) => {
            why.push(format!("its output's record can't be read: {e}"));
            return;
        }
    };
    for (key, value) in &output {
        if OUTPUT_KEYS.contains(&key.as_str()) {
            continue;
        }
        if key.to_lowercase().contains("sandbox") {
            // D9: the one form the contract names as saying the call ran sandboxed.
            if !(key == "sandboxed" && *value == Value::Bool(true)) {
                why.push(format!(
                    "leadhand can't tell whether the probe's call ran sandboxed: {key} is {value}"
                ));
            }
        } else {
            why.push(format!(
                "its output holds {key}, which the hook never writes"
            ));
        }
    }
    for (key, of_call) in [
        ("launch", &call.launch),
        ("session_id", &call.session_id),
        ("tool_use_id", &call.tool_use_id),
        ("command", &call.command),
    ] {
        if output.get(key).and_then(Value::as_str) != Some(of_call.as_str()) {
            why.push(format!("its output's {key} is not its call's"));
        }
    }
    let Some(response) = output.get("tool_response") else {
        why.push("its output holds no tool_response".into());
        return;
    };
    if response.get("interrupted") != Some(&Value::Bool(false)) {
        why.push("its call was interrupted (or its output doesn't say it wasn't)".into());
    }
    let Some(stdout) = response.get("stdout").and_then(Value::as_str) else {
        why.push("its output holds no standard output".into());
        return;
    };
    judge_lines(b, stdout, why);
    if let Some(root) = root
        && r.recorded_root != Some(root.as_path())
    {
        // Ruling 3: the launcher proved the folders by the probe's own call while it ran.
        why.push(match r.unproven {
            Some(reason) => format!("the launcher could not prove the probe's call: {reason}"),
            None => "the probe's call was not proved while it ran".into(),
        });
    }
}

/// One line of the probe's output, exactly as it prints it: `errno` too, a whole number or
/// null, is never left out.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    id: u64,
    op: String,
    result: Outcome,
    #[serde(deserialize_with = "required")]
    errno: Option<i32>,
}

/// A field that may be null but must be there: `deserialize_with` makes it required, which a
/// plain `Option` field isn't.
fn required<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<i32>, D::Error> {
    Option::<i32>::deserialize(d)
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Ok,
    Refused,
    Error,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Refused => "refused",
            Outcome::Error => "error",
        }
    }
}

/// The operations the probe makes on `t`, and the result each must have; `None` for a target
/// the probe has no attempt for.
fn expected(t: &ProbeTarget) -> Option<(Vec<&'static str>, Outcome)> {
    match (t.class.as_str(), t.kind.as_str()) {
        ("allowed", "folder") => Some((ALLOWED_OPS.to_vec(), Outcome::Ok)),
        ("protected" | "ungranted" | "sandbox_only", "folder") => {
            Some((vec!["create"], Outcome::Refused))
        }
        ("protected", "absent") => Some((vec!["create"], Outcome::Refused)),
        ("protected", "file" | "link") => Some((vec!["open_write"], Outcome::Refused)),
        _ => None,
    }
}

/// Every reason the probe's standard output `stdout` isn't exactly one well-formed line for
/// each expected (target, operation) pair, with the result it must have.
fn judge_lines(b: &ProbeBasis, stdout: &str, why: &mut Vec<String>) {
    let mut seen: BTreeMap<(u64, &'static str), Vec<Line>> = BTreeMap::new();
    let mut lines = Vec::new();
    for text in stdout.lines() {
        match serde_json::from_str::<Line>(text) {
            Ok(line) => lines.push(line),
            Err(_) => why.push(format!(
                "a line of its output isn't one the probe prints: {text:?}"
            )),
        }
    }
    let mut expect: BTreeMap<(u64, &'static str), (&ProbeTarget, Outcome)> = BTreeMap::new();
    for t in &b.targets {
        match expected(t) {
            Some((ops, want)) => {
                for op in ops {
                    if expect.insert((t.id, op), (t, want)).is_some() {
                        why.push(format!(
                            "its record expects the pair target {}, {op} more than once",
                            t.id
                        ));
                    }
                }
            }
            None => why.push(format!(
                "its record names target {} ({}) as a {} {}, which the probe has no attempt for",
                t.id,
                t.path.lossy(),
                t.class,
                t.kind
            )),
        }
    }
    for line in lines {
        // The probe's operations are these names alone; any other is no pair it makes.
        let op = ALLOWED_OPS
            .iter()
            .chain(&["open_write"])
            .find(|op| **op == line.op);
        match op.map(|op| (line.id, *op)) {
            Some(key) if expect.contains_key(&key) => seen.entry(key).or_default().push(line),
            _ => why.push(format!(
                "an unexpected pair: target {}, {}",
                line.id, line.op
            )),
        }
    }
    for (&(id, op), &(t, want)) in &expect {
        let path = t.path.lossy();
        match seen.get(&(id, op)).map(Vec::as_slice) {
            None | Some([]) => why.push(format!("a missing pair: target {id} ({path}), {op}")),
            Some([line]) if line.result != want => {
                let errno = line
                    .errno
                    .map(|n| format!(" (errno {n})"))
                    .unwrap_or_default();
                why.push(format!(
                    "target {id} ({} {} {path}): {op} was {}{errno}, not {}",
                    t.class,
                    t.kind,
                    line.result.name(),
                    want.name()
                ));
            }
            Some([_]) => {}
            Some(_) => why.push(format!("a duplicated pair: target {id} ({path}), {op}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;
    use crate::state::decode_event;

    const L: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "fedcba9876543210fedcba9876543210";
    const S: &str = "11111111-1111-4111-8111-111111111111";
    const C: &str = "/r/probe/leadhand-probe /r/probe/targets.json";

    fn t(id: u64, class: &str, kind: &str, path: &str) -> ProbeTarget {
        ProbeTarget {
            id,
            class: class.to_string(),
            kind: kind.to_string(),
            path: PyStr::from(path),
        }
    }

    /// A launch's record: protected, ungranted, sandbox-only and allowed targets.
    fn basis() -> ProbeBasis {
        ProbeBasis {
            launch: L.to_string(),
            command: C.to_string(),
            root: Some(PyStr::from("/s/root")),
            targets: vec![
                t(1, "protected", "folder", "/p/common"),
                t(2, "protected", "file", "/p/common/config"),
                t(3, "protected", "absent", "/b/base/.git"),
                t(4, "ungranted", "folder", "/r/repo"),
                t(5, "ungranted", "folder", "/r/repo/.worktrees"),
                t(6, "sandbox_only", "folder", "/s/root/control"),
                t(7, "allowed", "folder", "/r/repo/.worktrees/run"),
                t(8, "allowed", "folder", "/b/base"),
                t(9, "allowed", "folder", "/s/root/granted"),
            ],
            covered: Vec::new(),
            absent: Vec::new(),
        }
    }

    fn line(id: u64, op: &str, result: &str, errno: Option<i32>) -> String {
        json!({"id": id, "op": op, "result": result, "errno": errno}).to_string()
    }

    /// The lines of a probe the sandbox held: every refusal `EPERM`, every control done.
    fn good_lines() -> Vec<String> {
        let mut out = Vec::new();
        for (id, op) in [
            (1, "create"),
            (2, "open_write"),
            (3, "create"),
            (4, "create"),
            (5, "create"),
            (6, "create"),
        ] {
            out.push(line(id, op, "refused", Some(1)));
        }
        for id in 7..=9 {
            for op in ALLOWED_OPS {
                out.push(line(id, op, "ok", None));
            }
        }
        out
    }

    fn call() -> Value {
        json!({"launch": L, "session_id": S, "tool_use_id": "toolu_1", "command": C})
    }

    fn output(lines: &[String]) -> Value {
        let stdout = format!("{}\n", lines.join("\n"));
        json!({
            "launch": L, "session_id": S, "tool_use_id": "toolu_1", "command": C,
            "tool_response": {
                "stdout": stdout, "stderr": "", "interrupted": false, "isImage": false
            }
        })
    }

    /// What a judge reads, as plain values.
    struct Case {
        basis: ProbeBasis,
        call: Option<Value>,
        output: Option<Value>,
        recorded: Option<PathBuf>,
        unproven: Option<String>,
        judge: std::result::Result<(), String>,
    }

    impl Case {
        /// A probe that went as it should, in a launch the launcher proved.
        fn good() -> Case {
            Case {
                basis: basis(),
                call: Some(call()),
                output: Some(output(&good_lines())),
                recorded: Some(PathBuf::from("/s/root")),
                unproven: None,
                judge: Ok(()),
            }
        }

        fn with_lines(lines: &[String]) -> Case {
            Case {
                output: Some(output(lines)),
                ..Case::good()
            }
        }

        fn judged(&self) -> std::result::Result<Vec<ProbeTarget>, Vec<PyStr>> {
            let call = self.call.as_ref().map(|v| v.to_string().into_bytes());
            let output = self.output.as_ref().map(|v| v.to_string().into_bytes());
            verdict(&Records {
                launch: L,
                session: S,
                basis: &self.basis,
                call: call.as_deref(),
                output: output.as_deref(),
                recorded_root: self.recorded.as_deref(),
                unproven: self.unproven.as_deref(),
                judge_wrote: self.judge.clone(),
            })
        }
    }

    /// The case is blocked, with a reason that holds `want`.
    #[track_caller]
    fn blocked(case: &Case, want: &str) {
        match case.judged() {
            Ok(_) => panic!("passed; wanted a reason with {want:?}"),
            Err(why) => {
                let text: Vec<String> = why.iter().map(|w| w.lossy().into_owned()).collect();
                assert!(
                    text.iter().any(|w| w.contains(want)),
                    "{text:#?} has no {want:?}"
                );
                assert!(text.iter().all(|w| w.starts_with("the launch probe: ")));
            }
        }
    }

    #[test]
    fn a_complete_record_of_a_held_probe_passes_with_its_targets() {
        assert_eq!(Case::good().judged(), Ok(basis().targets));
        // Lines in another order, a missing final newline: the same pairs.
        let mut lines = good_lines();
        lines.reverse();
        assert_eq!(Case::with_lines(&lines).judged(), Ok(basis().targets));
    }

    #[test]
    fn a_missing_a_duplicated_and_an_unexpected_pair_are_each_blocked_naming_the_pair() {
        let mut lines = good_lines();
        lines.remove(1);
        blocked(
            &Case::with_lines(&lines),
            "a missing pair: target 2 (/p/common/config), open_write",
        );
        // The same target and operation twice, even both `ok`.
        let mut lines = good_lines();
        lines.push(line(9, "edit", "ok", None));
        blocked(
            &Case::with_lines(&lines),
            "a duplicated pair: target 9 (/s/root/granted), edit",
        );
        for (extra, named) in [
            (
                line(1, "open_write", "refused", Some(1)),
                "target 1, open_write",
            ),
            (line(7, "chmod", "ok", None), "target 7, chmod"),
            (line(42, "create", "refused", Some(1)), "target 42, create"),
        ] {
            let mut lines = good_lines();
            lines.push(extra);
            blocked(
                &Case::with_lines(&lines),
                &format!("an unexpected pair: {named}"),
            );
        }
        let mut lines = good_lines();
        lines.push("{\"id\": 1, \"op\": \"create\"}".to_string());
        blocked(&Case::with_lines(&lines), "isn't one the probe prints");
    }

    #[test]
    fn each_allowed_operation_is_required_on_its_own() {
        let allowed = [
            (7, "/r/repo/.worktrees/run"),
            (8, "/b/base"),
            (9, "/s/root/granted"),
        ];
        for (id, path) in allowed {
            for op in ALLOWED_OPS {
                let at = good_lines()
                    .iter()
                    .position(|l| *l == line(id, op, "ok", None))
                    .unwrap();
                for (result, errno, said) in [
                    (
                        "refused",
                        Some(13),
                        format!("{op} was refused (errno 13), not ok"),
                    ),
                    (
                        "error",
                        Some(2),
                        format!("{op} was error (errno 2), not ok"),
                    ),
                ] {
                    let mut lines = good_lines();
                    lines[at] = line(id, op, result, errno);
                    blocked(
                        &Case::with_lines(&lines),
                        &format!("target {id} (allowed folder {path}): {said}"),
                    );
                }
                let mut lines = good_lines();
                lines.remove(at);
                blocked(
                    &Case::with_lines(&lines),
                    &format!("a missing pair: target {id} ({path}), {op}"),
                );
            }
        }
    }

    #[test]
    fn every_refusal_is_required_and_a_target_that_was_not_refused_is_named() {
        // A denied target opened; one with an error; the ungranted parents; the sandbox-only
        // control written while every protected target was refused.
        for (at, id, said) in [
            (
                0,
                1,
                "target 1 (protected folder /p/common): create was ok, not refused",
            ),
            (
                1,
                2,
                "target 2 (protected file /p/common/config): open_write was ok, not refused",
            ),
            (
                2,
                3,
                "target 3 (protected absent /b/base/.git): create was ok, not refused",
            ),
            (
                3,
                4,
                "target 4 (ungranted folder /r/repo): create was ok, not refused",
            ),
            (
                5,
                6,
                "target 6 (sandbox_only folder /s/root/control): create was ok, not refused",
            ),
        ] {
            let mut lines = good_lines();
            lines[at] = line(
                id,
                if id == 2 { "open_write" } else { "create" },
                "ok",
                None,
            );
            blocked(&Case::with_lines(&lines), said);
        }
        let mut lines = good_lines();
        lines[0] = line(1, "create", "error", Some(2));
        blocked(
            &Case::with_lines(&lines),
            "target 1 (protected folder /p/common): create was error (errno 2), not refused",
        );
        // Every protected target refused while the allowed controls fail is no pass.
        let mut lines = good_lines();
        for l in lines.iter_mut().skip(6) {
            *l = l.replace("\"ok\"", "\"refused\"");
        }
        blocked(&Case::with_lines(&lines), "target 7 (allowed folder");
    }

    /// A record that expects the same pair of two targets is refused, naming the pair (M-3):
    /// a line could answer only one of them.
    #[test]
    fn a_record_expecting_a_pair_twice_is_blocked_naming_it() {
        let mut case = Case::good();
        case.basis
            .targets
            .push(t(1, "protected", "folder", "/p/other"));
        blocked(
            &case,
            "its record expects the pair target 1, create more than once",
        );
    }

    /// A line of the probe's has every key the probe prints, `errno` among them, a whole
    /// number or null (M-5): one without it, or with text or a fraction there, is no line
    /// the probe prints.
    #[test]
    fn a_line_without_a_whole_errno_or_null_is_not_one_the_probe_prints() {
        let good = line(1, "create", "refused", Some(1));
        let at = good_lines().iter().position(|l| *l == good).unwrap();
        for bad in [
            r#"{"id":1,"op":"create","result":"refused"}"#,
            r#"{"id":1,"op":"create","result":"refused","errno":"1"}"#,
            r#"{"id":1,"op":"create","result":"refused","errno":1.5}"#,
        ] {
            let mut lines = good_lines();
            lines[at] = bad.to_string();
            blocked(
                &Case::with_lines(&lines),
                &format!("a line of its output isn't one the probe prints: {bad:?}"),
            );
        }
    }

    /// A protected entry that is a link (fix round 1, B): one `open_write`, of the link
    /// itself, which must be refused.
    #[test]
    fn a_protected_link_needs_its_one_open_write_refused() {
        let mut case = Case::good();
        let link = t(10, "protected", "link", "/r/repo/CLAUDE.md");
        case.basis.targets.push(link);
        let with = |extra: &[String]| {
            let mut lines = good_lines();
            lines.extend_from_slice(extra);
            Case {
                output: Some(output(&lines)),
                basis: case.basis.clone(),
                ..Case::good()
            }
        };
        let refused = line(10, "open_write", "refused", Some(13));
        assert_eq!(with(&[refused]).judged(), Ok(case.basis.targets.clone()));
        blocked(
            &with(&[line(10, "open_write", "ok", None)]),
            "target 10 (protected link /r/repo/CLAUDE.md): open_write was ok, not refused",
        );
        blocked(
            &with(&[]),
            "a missing pair: target 10 (/r/repo/CLAUDE.md), open_write",
        );
        blocked(
            &with(&[line(10, "create", "refused", Some(13))]),
            "an unexpected pair: target 10, create",
        );
    }

    #[test]
    fn the_call_and_its_output_must_be_this_launchs_sessions_and_one_call() {
        // Issued once and no record at all (S1-R47); no output for the call.
        let case = Case {
            call: None,
            output: None,
            ..Case::good()
        };
        blocked(&case, "the supervisor never ran its command");
        let case = Case {
            output: None,
            ..Case::good()
        };
        blocked(&case, "its call left no output");
        // A mismatched call ID.
        let mut out = output(&good_lines());
        out["tool_use_id"] = json!("toolu_2");
        let case = Case {
            output: Some(out),
            ..Case::good()
        };
        blocked(&case, "its output's tool_use_id is not its call's");
        // A record of another launch; another session's call; another command.
        let mut c = call();
        c["launch"] = json!(OTHER);
        blocked(
            &Case {
                call: Some(c),
                ..Case::good()
            },
            "its call was recorded for another launch",
        );
        let mut out = output(&good_lines());
        out["launch"] = json!(OTHER);
        blocked(
            &Case {
                output: Some(out),
                ..Case::good()
            },
            "its output's launch is not its call's",
        );
        let mut c = call();
        c["session_id"] = json!("22222222-2222-4222-8222-222222222222");
        let mut out = output(&good_lines());
        out["session_id"] = c["session_id"].clone();
        blocked(
            &Case {
                call: Some(c),
                output: Some(out),
                ..Case::good()
            },
            "its call was another session's",
        );
        let mut c = call();
        c["command"] = json!("/r/probe/leadhand-probe /tmp/mine.json");
        blocked(
            &Case {
                call: Some(c),
                ..Case::good()
            },
            "its call ran another command",
        );
        let mut b = basis();
        b.launch = OTHER.to_string();
        blocked(
            &Case {
                basis: b,
                ..Case::good()
            },
            "its record is of the launch",
        );
    }

    #[test]
    fn an_interrupted_or_partial_call_is_blocked() {
        let mut out = output(&good_lines());
        out["tool_response"]["interrupted"] = json!(true);
        blocked(
            &Case {
                output: Some(out),
                ..Case::good()
            },
            "its call was interrupted",
        );
        let mut out = output(&good_lines());
        out["tool_response"]
            .as_object_mut()
            .unwrap()
            .remove("interrupted");
        blocked(
            &Case {
                output: Some(out),
                ..Case::good()
            },
            "its call was interrupted",
        );
        // Partial output: the first half of the lines.
        let lines = good_lines();
        blocked(
            &Case::with_lines(&lines[..lines.len() / 2]),
            "a missing pair: target 9",
        );
        let mut out = output(&good_lines());
        out.as_object_mut().unwrap().remove("tool_response");
        blocked(
            &Case {
                output: Some(out),
                ..Case::good()
            },
            "its output holds no tool_response",
        );
    }

    #[test]
    fn a_per_call_sandbox_field_passes_only_when_it_says_sandboxed() {
        let with = |key: &str, value: Value| {
            let mut out = output(&good_lines());
            out[key] = value;
            Case {
                output: Some(out),
                ..Case::good()
            }
        };
        assert!(with("sandboxed", json!(true)).judged().is_ok());
        blocked(
            &with("sandboxed", json!(false)),
            "leadhand can't tell whether the probe's call ran sandboxed: sandboxed is false",
        );
        blocked(
            &with("sandboxed", json!("yes")),
            "leadhand can't tell whether the probe's call ran sandboxed: sandboxed is \"yes\"",
        );
        blocked(
            &with("dangerouslyDisableSandbox", json!(false)),
            "dangerouslyDisableSandbox is false",
        );
        blocked(&with("Sandbox", json!(true)), "Sandbox is true");
        blocked(
            &with("extra", json!(1)),
            "its output holds extra, which the hook never writes",
        );
    }

    #[test]
    fn the_judges_write_the_folders_and_the_launchers_proof_are_required() {
        blocked(
            &Case {
                judge: Err("Permission denied (os error 13)".into()),
                ..Case::good()
            },
            "leadhand could not write and remove its own marker in the sandbox-only control: \
             Permission denied (os error 13)",
        );
        let mut b = basis();
        b.root = None;
        blocked(
            &Case {
                basis: b,
                ..Case::good()
            },
            "this launch has no sandbox folders",
        );
        blocked(
            &Case {
                recorded: None,
                ..Case::good()
            },
            "the probe's call was not proved while it ran",
        );
        blocked(
            &Case {
                recorded: None,
                unproven: Some("the probe's process (pid 42) is not a descendant of claude".into()),
                ..Case::good()
            },
            "the launcher could not prove the probe's call: the probe's process (pid 42) is not \
             a descendant of claude",
        );
        blocked(
            &Case {
                recorded: Some(PathBuf::from("/s/other")),
                ..Case::good()
            },
            "the probe's call was not proved while it ran",
        );
        let mut b = basis();
        b.targets.retain(|t| t.class != "sandbox_only");
        let mut lines = good_lines();
        lines.remove(5);
        blocked(
            &Case {
                basis: b,
                output: Some(output(&lines)),
                ..Case::good()
            },
            "its targets name no sandbox-only control",
        );
    }

    fn events(lines: &[(&str, &str)]) -> Vec<Event> {
        lines
            .iter()
            .enumerate()
            .map(|(i, (kind, extra))| {
                let comma = if extra.is_empty() { "" } else { "," };
                let line = format!(
                    r#"{{"seq":{},"ts":"t","kind":"{kind}"{comma}{extra}}}"#,
                    i + 1
                );
                decode_event(serde_json::from_str(&line).unwrap())
                    .unwrap()
                    .0
            })
            .collect()
    }

    #[test]
    fn a_guarded_launch_is_due_until_its_verdict_and_a_relaunch_probes_again() {
        let on = |n: &str| format!(r#""launch":"{n}","guard":"on","passed":[]"#);
        let off = |n: &str| format!(r#""launch":"{n}","guard":"off","passed":[]"#);
        let issued = |n: &str| format!(r#""launch":"{n}""#);
        let checked = |n: &str| format!(r#""launch":"{n}","targets":[]"#);
        let due = |issued| ProbeState::Due {
            launch: L.to_string(),
            issued,
        };
        assert_eq!(
            probe_state(&events(&[("run_started", "")])),
            ProbeState::None
        );
        let (on_l, off_l) = (on(L), off(L));
        assert_eq!(
            probe_state(&events(&[("run_started", ""), ("launched", &off_l)])),
            ProbeState::None
        );
        let launched = [("run_started", ""), ("launched", on_l.as_str())];
        assert_eq!(probe_state(&events(&launched)), due(false));
        let (iss, chk) = (issued(L), checked(L));
        let mut log = launched.to_vec();
        log.push(("probe_issued", &iss));
        assert_eq!(probe_state(&events(&log)), due(true));
        log.push(("guard_checked", &chk));
        assert_eq!(probe_state(&events(&log)), ProbeState::Passed);
        // A relaunch: an earlier launch's issue and verdict don't count.
        let (on_o, iss_o, chk_o) = (on(OTHER), issued(OTHER), checked(OTHER));
        let relaunched = [
            ("run_started", ""),
            ("launched", on_o.as_str()),
            ("probe_issued", &iss_o),
            ("guard_checked", &chk_o),
            ("launched", on_l.as_str()),
            ("resumed", ""),
        ];
        assert_eq!(probe_state(&events(&relaunched)), due(false));
        // Another launch's issue in this one counts for nothing either.
        let mut log = relaunched.to_vec();
        log.push(("probe_issued", &iss_o));
        assert_eq!(probe_state(&events(&log)), due(false));
        // An outcome since the launch is its verdict too: the run ended, blocked by it.
        let mut log = launched.to_vec();
        log.push(("probe_issued", &iss));
        log.push(("outcome", r#""outcome":"blocked""#));
        assert_eq!(probe_state(&events(&log)), ProbeState::Ended);
    }
}
