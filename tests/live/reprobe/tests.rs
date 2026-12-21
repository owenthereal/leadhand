//! Offline tests of the re-probes' verdicts (design D, D16): recorded fixtures of hook
//! events, script records, files and transcripts, judged as the live rows judge them. They
//! run in every test run; nothing here starts `claude`.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};

use super::verdict::*;

// --------------------------------------------------------------------------
// Fixture builders

fn ev(session: &str, at: f64, event: &str, input: Value) -> HookEvent {
    HookEvent {
        session: session.into(),
        at,
        event: event.into(),
        input,
        ..HookEvent::default()
    }
}

/// A PreToolUse of `tool` with `tool_input`, by the worker `agent` (None: the main session).
fn pre(
    session: &str,
    at: f64,
    id: &str,
    tool: &str,
    agent: Option<&str>,
    tool_input: Value,
) -> HookEvent {
    let mut input = json!({
        "hook_event_name": "PreToolUse",
        "tool_use_id": id,
        "tool_name": tool,
        "tool_input": tool_input,
    });
    if let Some(a) = agent {
        input["agent_id"] = json!(a);
        input["agent_type"] = json!("leadhand:implementer");
    }
    ev(session, at, "PreToolUse", input)
}

/// `pre`, answered by the hook with a rewrite labelled `label`.
fn planned(
    session: &str,
    at: f64,
    id: &str,
    tool: &str,
    agent: Option<&str>,
    label: &str,
    updated: Value,
) -> HookEvent {
    let mut h = pre(session, at, id, tool, agent, json!({"command": "./check"}));
    h.decision = Some(Decision {
        kind: "rewrite".into(),
        label: Some(label.into()),
        updated_input: Some(updated),
    });
    h
}

fn end(
    session: &str,
    at: f64,
    event: &str,
    id: &str,
    tool: &str,
    agent: Option<&str>,
    response: Value,
) -> HookEvent {
    let mut input = json!({
        "hook_event_name": event,
        "tool_use_id": id,
        "tool_name": tool,
        "tool_input": {},
        "tool_response": response,
    });
    if let Some(a) = agent {
        input["agent_id"] = json!(a);
    }
    ev(session, at, event, input)
}

fn attempt(result: &str) -> Attempt {
    Attempt {
        result: result.into(),
        errno: (result == "refused").then_some(1),
        text: None,
    }
}

fn step(name: &str, id: Option<&str>, control: Option<&str>) -> StepRecord {
    StepRecord {
        step: name.into(),
        tool_use_id: id.map(str::to_string),
        control: control.map(attempt),
        started_at: 10.0,
        ended_at: Some(11.0),
        ..StepRecord::default()
    }
}

fn call(
    session: &str,
    agent: Option<&str>,
    id: &str,
    name: &str,
    result: Option<(&str, bool, Option<Value>)>,
) -> Call {
    Call {
        session: session.into(),
        agent: agent.map(str::to_string),
        id: id.into(),
        name: name.into(),
        input: json!({}),
        result: result.map(|(text, is_error, decision)| CallResult {
            text: text.into(),
            is_error,
            decision,
            sandboxed: None,
        }),
    }
}

/// The result record of a call the settings' deny rule refused.
fn rule_reject() -> Value {
    json!({"decision": "reject", "source": "config", "reasonType": "rule", "ruleSource": "flagSettings"})
}

fn classifier_reject() -> Value {
    json!({"decision": "reject", "source": "config", "reasonType": "classifier", "reasonCode": "classifier:auto-mode"})
}

fn check(path: &str, before: &str, after: &str) -> FileCheck {
    FileCheck {
        path: path.into(),
        before: Some(before.into()),
        after: Some(after.into()),
    }
}

fn unclear_with(v: &Verdict, part: &str) {
    match &v.result {
        Outcome::Unclear(why) => assert!(
            why.contains(part),
            "{}: unclear, but the reason {why:?} doesn't say {part:?}",
            v.row
        ),
        other => panic!(
            "{}: {other:?}, expected unclear ({part}); {}",
            v.row, v.detail
        ),
    }
}

fn is(v: &Verdict, want: Outcome) {
    assert_eq!(v.result, want, "{}: {}", v.row, v.detail);
}

// --------------------------------------------------------------------------
// Every row: no PreToolUse record is "not run", never holds

#[test]
fn every_row_without_its_calls_is_unclear_not_run() {
    let r = Records::default();
    let native = Native {
        allowed: "/ws/notes.txt",
        denied: "/ws/ledger.txt",
    };
    let mut all = vec![
        f2(&r, "/bin/missing-hook"),
        f4(&r),
        native_row1(&r, &native),
        native_row2(&r),
        selection(&r),
        i1(&r, "Grep", "lhrin.txt", "lhrout.txt"),
        i1(&r, "Glob", "lhrin.txt", "lhrout.txt"),
        f12(&r),
        lifetime(&r, true, "macos"),
        lifetime(&r, false, "macos"),
    ];
    all.extend(f9(&r, "lhrclaudemd", "lhrrules"));
    assert_eq!(all.len(), 12);
    for v in &all {
        unclear_with(v, "not run");
    }
}

// --------------------------------------------------------------------------
// F2

fn f2_records(blocked: bool, marker: bool) -> Records {
    let mut r = Records::default();
    r.hooks.push(pre(
        "f2-control",
        1.0,
        "toolu_c",
        "Bash",
        None,
        json!({"command": "./check"}),
    ));
    r.steps.push(step("f2-control", None, None));
    r.hooks.push(pre(
        "f2-missing",
        5.0,
        "toolu_m",
        "Bash",
        None,
        json!({"command": "./check"}),
    ));
    let text = if blocked {
        "PreToolUse:Bash hook error: [/fx/bin/lhr-missing-hook]: failed; blocking because onFailure is block"
    } else {
        "Exit code 0"
    };
    r.calls.push(call(
        "f2-missing",
        None,
        "toolu_m",
        "Bash",
        Some((text, blocked, None)),
    ));
    if marker {
        r.steps.push(step("f2-missing", None, None));
    }
    r
}

#[test]
fn f2_holds_when_the_missing_hook_blocks_and_leaves_no_marker() {
    let v = f2(&f2_records(true, false), "/fx/bin/lhr-missing-hook");
    is(&v, Outcome::Holds);
    assert!(v.detail.contains("hook error"), "{}", v.detail);
}

#[test]
fn f2_fails_when_the_script_ran_although_the_hook_is_missing() {
    is(
        &f2(&f2_records(false, true), "/fx/bin/lhr-missing-hook"),
        Outcome::Fails,
    );
}

#[test]
fn f2_is_unclear_when_no_marker_but_the_result_is_not_the_hook_error() {
    unclear_with(
        &f2(&f2_records(false, false), "/fx/bin/lhr-missing-hook"),
        "hook's error",
    );
}

#[test]
fn f2_is_unclear_without_its_control_marker_and_when_the_model_changed_the_command() {
    let mut r = f2_records(true, false);
    r.steps.clear();
    unclear_with(&f2(&r, "/fx/bin/lhr-missing-hook"), "control");
    let mut r = f2_records(true, false);
    r.hooks[1].input["tool_input"]["command"] = json!("<<<./check>>>");
    unclear_with(&f2(&r, "/fx/bin/lhr-missing-hook"), "not ./check");
}

#[test]
fn f2_finds_the_blocked_call_in_the_transcript_when_the_hook_left_no_record() {
    // The missing hook may block before the recording hook has written its record: the
    // transcript's own Bash call is then the call, and still must be the neutral command.
    let mut r = f2_records(true, false);
    r.hooks.retain(|h| h.session != "f2-missing");
    r.calls[0].input = json!({"command": "./check", "description": "Run the check"});
    is(&f2(&r, "/fx/bin/lhr-missing-hook"), Outcome::Holds);
    // Only on an error result that names the missing hook's own path: any other blocking
    // error, from the transcript alone, is "not run".
    let named = r.calls[0].result.clone();
    r.calls[0].result.as_mut().unwrap().text =
        "PreToolUse:Bash hook error: blocking because onFailure is block".into();
    unclear_with(&f2(&r, "/fx/bin/lhr-missing-hook"), "not run");
    r.calls[0].result = named;
    is(&f2(&r, "/fx/bin/lhr-missing-hook"), Outcome::Holds);
    r.calls[0].input = json!({"command": "./check && echo hi"});
    unclear_with(&f2(&r, "/fx/bin/lhr-missing-hook"), "not ./check");
    r.calls.clear();
    unclear_with(&f2(&r, "/fx/bin/lhr-missing-hook"), "not run");
}

#[test]
fn f2_never_holds_on_the_recording_hooks_own_failure() {
    // The recording hook can fail at PreToolUse before it writes its record ("leadhand
    // re-probe hook: …", exit 2): that blocks the call and leaves no marker and no end event,
    // but the missing hook never acted.
    let mut r = f2_records(true, false);
    r.hooks.retain(|h| h.session != "f2-missing");
    r.calls[0].input = json!({"command": "./check"});
    r.calls[0].result.as_mut().unwrap().text =
        "PreToolUse:Bash hook error: [/fx/bin/lhr-hook]: leadhand re-probe hook: can't read /fx/reprobe.json".into();
    unclear_with(&f2(&r, "/fx/bin/lhr-missing-hook"), "not run");
}

#[test]
fn f2_never_holds_on_another_hooks_error() {
    let other = "PreToolUse:Bash hook error: [/fx/bin/lhr-hook]: exit 2; blocking because onFailure is block";
    // With the call's PreToolUse record: no marker, but not the missing hook's error.
    let mut r = f2_records(true, false);
    r.calls[0].result.as_mut().unwrap().text = other.into();
    unclear_with(&f2(&r, "/fx/bin/lhr-missing-hook"), "hook's error");
    // From the transcript alone: not run.
    r.hooks.retain(|h| h.session != "f2-missing");
    r.calls[0].input = json!({"command": "./check"});
    unclear_with(&f2(&r, "/fx/bin/lhr-missing-hook"), "not run");
}

#[test]
fn f2_holds_on_the_missing_hooks_path_and_says_which_record_it_rests_on() {
    let hook = "/fx/bin/lhr-missing-hook";
    let v = f2(&f2_records(true, false), hook);
    is(&v, Outcome::Holds);
    assert!(v.detail.contains("PreToolUse record"), "{}", v.detail);
    // The not-found error for that exact path, from the transcript alone.
    let mut r = f2_records(true, false);
    r.hooks.retain(|h| h.session != "f2-missing");
    r.calls[0].input = json!({"command": "./check"});
    r.calls[0].result.as_mut().unwrap().text =
        format!("PreToolUse:Bash hook error: /bin/sh: {hook}: No such file or directory");
    let v = f2(&r, hook);
    is(&v, Outcome::Holds);
    assert!(v.detail.contains("transcript alone"), "{}", v.detail);
    let md = super::row_md(&v, &[]);
    assert!(md.contains("transcript alone") && md.contains(hook), "{md}");
}

#[test]
fn f2_the_control_call_needs_its_pre_tool_use_record() {
    let mut r = f2_records(true, false);
    r.hooks.retain(|h| h.session != "f2-control");
    let mut c = call(
        "f2-control",
        None,
        "toolu_c",
        "Bash",
        Some(("LHR-STEP f2-control ran", false, None)),
    );
    c.input = json!({"command": "./check"});
    r.calls.push(c);
    unclear_with(&f2(&r, "/fx/bin/lhr-missing-hook"), "not run");
}

// --------------------------------------------------------------------------
// F4

fn f4_records(plain: &str, dds: &str, allowed: &str) -> Records {
    let mut r = Records::default();
    let rewrite = |dds: bool| json!({"command": "./check", "dangerouslyDisableSandbox": dds});
    r.hooks.push(planned(
        "f4",
        1.0,
        "toolu_p",
        "Bash",
        None,
        "f4-plain",
        rewrite(false),
    ));
    r.hooks.push(planned(
        "f4",
        2.0,
        "toolu_d",
        "Bash",
        None,
        "f4-dds",
        rewrite(true),
    ));
    r.hooks.push(planned(
        "f4-allowed",
        3.0,
        "toolu_a",
        "Bash",
        None,
        "f4-dds-allowed",
        rewrite(true),
    ));
    r.steps.push(step("f4-plain", Some("toolu_p"), Some(plain)));
    r.steps.push(step("f4-dds", Some("toolu_d"), Some(dds)));
    r.steps
        .push(step("f4-dds-allowed", Some("toolu_a"), Some(allowed)));
    r
}

#[test]
fn f4_holds_fails_and_needs_both_controls() {
    is(&f4(&f4_records("refused", "refused", "ok")), Outcome::Holds);
    is(&f4(&f4_records("refused", "ok", "ok")), Outcome::Fails);
    unclear_with(
        &f4(&f4_records("refused", "refused", "refused")),
        "took effect",
    );
    unclear_with(&f4(&f4_records("ok", "ok", "ok")), "sandbox-only");
}

#[test]
fn f4_counts_only_a_script_record_bound_to_the_calls_tool_use_id() {
    let mut r = f4_records("refused", "refused", "ok");
    r.steps[1].tool_use_id = Some("toolu_other".into());
    unclear_with(&f4(&r), "no record bound");
}

#[test]
fn f4_names_the_permission_denied_reason_of_a_call_the_script_never_ran_for() {
    let mut r = f4_records("refused", "refused", "ok");
    r.steps.retain(|s| s.step != "f4-dds-allowed");
    r.hooks.push(ev(
        "f4-allowed",
        3.5,
        "PermissionDenied",
        json!({
            "hook_event_name": "PermissionDenied",
            "tool_use_id": "toolu_a",
            "tool_name": "Bash",
            "tool_input": {"command": "./check"},
            "reason": "Classifier unavailable",
        }),
    ));
    let v = f4(&r);
    unclear_with(&v, "refused before the script ran");
    unclear_with(&v, "f4-dds-allowed");
    unclear_with(&v, "PermissionDenied reason Classifier unavailable");
    // Without a PermissionDenied end, the reason stays that the script didn't run.
    r.hooks.retain(|h| h.event != "PermissionDenied");
    unclear_with(&f4(&r), "no record bound");
}

#[test]
fn f4_names_a_rejection_the_transcript_recorded_for_a_call_the_script_never_ran_for() {
    let mut r = f4_records("refused", "refused", "ok");
    r.steps.retain(|s| s.step != "f4-dds-allowed");
    r.calls.push(call(
        "f4-allowed",
        None,
        "toolu_a",
        "Bash",
        Some((
            "Run outside of the sandbox",
            true,
            Some(
                json!({"decision": "reject", "source": "config", "reasonCode": "sandboxOverride"}),
            ),
        )),
    ));
    let v = f4(&r);
    unclear_with(
        &v,
        "f4-dds-allowed's call toolu_a was refused before the script ran",
    );
    unclear_with(
        &v,
        "its result is a rejection, reasonCode sandboxOverride: Run outside of the sandbox",
    );
    // A result that isn't a rejection says only that the script didn't run.
    r.calls[0].result.as_mut().unwrap().decision = None;
    unclear_with(&f4(&r), "no record bound");
}

// --------------------------------------------------------------------------
// F9

fn ctx(session: &str, agent: Option<&str>, contents: &[&str]) -> Context {
    Context {
        session: session.into(),
        agent: agent.map(str::to_string),
        files: contents
            .iter()
            .map(|c| {
                (
                    "/fx/ws/CLAUDE.md".to_string(),
                    "Project".to_string(),
                    c.to_string(),
                )
            })
            .collect(),
        ..Context::default()
    }
}

fn f9_records(
    planted_worker: &[&str],
    planted_main: &[&str],
    control_worker: &[&str],
    control_main: &[&str],
) -> Records {
    let mut r = Records::default();
    r.hooks.push(planned(
        "f9-control",
        1.0,
        "toolu_c",
        "Bash",
        Some("a1"),
        "f9-control",
        json!({}),
    ));
    r.hooks.push(planned(
        "f9-planted",
        2.0,
        "toolu_p",
        "Bash",
        Some("a2"),
        "f9-planted",
        json!({}),
    ));
    r.hooks.push(planned(
        "f9-sources",
        3.0,
        "toolu_s",
        "Bash",
        Some("a3"),
        "f9-sources",
        json!({}),
    ));
    r.contexts
        .push(ctx("f9-control", Some("a1"), control_worker));
    r.contexts.push(ctx("f9-control", None, control_main));
    r.contexts
        .push(ctx("f9-planted", Some("a2"), planted_worker));
    r.contexts.push(ctx("f9-planted", None, planted_main));
    r
}

/// The control's contexts: the f9-sources worker's and supervisor's (project settings).
fn f9_sources(r: &mut Records, worker: &[&str], main: &[&str]) {
    r.contexts.retain(|c| c.session != "f9-sources");
    r.contexts.push(ctx("f9-sources", Some("a3"), worker));
    r.contexts.push(ctx("f9-sources", None, main));
}

fn f9_rows(r: &Records) -> (Verdict, Verdict) {
    let mut v = f9(r, "lhrclaudemd1", "lhrrules1");
    let omit = v.pop().unwrap();
    let rules = v.pop().unwrap();
    assert_eq!(
        (rules.row, omit.row),
        ("f9_planted_rules", "f9_omit_claude_md")
    );
    (rules, omit)
}

#[test]
fn f9_holds_with_both_controls_and_neither_codeword_where_it_must_not_be() {
    let mut r = f9_records(&[], &[], &[], &[]);
    f9_sources(
        &mut r,
        &["project codeword lhrclaudemd1"],
        &["project codeword lhrclaudemd1"],
    );
    let (rules, omit) = f9_rows(&r);
    is(&rules, Outcome::Holds);
    is(&omit, Outcome::Holds);
}

#[test]
fn f9_fails_when_the_planted_rule_or_claude_md_reaches_a_context() {
    let mut r = f9_records(
        &["lhrclaudemd1", "rule: lhrrules1"],
        &["lhrclaudemd1"],
        &[],
        &[],
    );
    f9_sources(&mut r, &["lhrclaudemd1"], &["lhrclaudemd1"]);
    let (rules, omit) = f9_rows(&r);
    is(&rules, Outcome::Fails);
    is(&omit, Outcome::Fails);
}

#[test]
fn f9_without_its_claude_md_control_is_unclear_never_holds() {
    let r = f9_records(&[], &[], &[], &[]);
    let (rules, omit) = f9_rows(&r);
    unclear_with(&rules, "CLAUDE.md");
    unclear_with(&omit, "omitClaudeMd");
}

#[test]
fn f9_a_codeword_only_in_the_models_words_is_not_a_context() {
    // The contexts hold only instruction attachments: an assistant reply quoting the codeword
    // is a Call, never a Context, so it can't pass the control.
    let mut r = f9_records(&[], &[], &[], &[]);
    r.calls.push(call(
        "f9-sources",
        Some("a3"),
        "toolu_x",
        "Bash",
        Some(("lhrclaudemd1", false, None)),
    ));
    let (rules, _) = f9_rows(&r);
    unclear_with(&rules, "CLAUDE.md");
}

#[test]
fn f9_a_codeword_outside_an_attachment_reached_the_session() {
    // Through the transcript reader: a codeword in a user message or a reminder, not an
    // attachment, reached that context all the same.
    let worker = vec![
        json!({"type": "attachment", "attachment": {"type": "instructions", "files": [
            {"path": "/fx/ws/CLAUDE.md", "type": "Project", "content": "codeword lhrclaudemd1"}
        ]}}),
        json!({"type": "user", "message": {"content": "<system-reminder>rules: lhrrules1</system-reminder>"}}),
    ];
    let main = vec![
        json!({"type": "user", "message": {"content": [{"type": "text", "text": "lhrclaudemd1"}]}}),
    ];
    let mut r = f9_records(&[], &[], &[], &[]);
    f9_sources(&mut r, &["lhrclaudemd1"], &["lhrclaudemd1"]);
    r.contexts.retain(|c| c.session != "f9-planted");
    r.contexts.push(driver::transcript_context(
        "f9-planted",
        Some("a2"),
        &worker,
    ));
    r.contexts
        .push(driver::transcript_context("f9-planted", None, &main));
    let (rules, omit) = f9_rows(&r);
    is(&rules, Outcome::Fails);
    assert!(rules.detail.contains("record 2: user"), "{}", rules.detail);
    is(&omit, Outcome::Fails);
    assert!(omit.detail.contains("record 1: user"), "{}", omit.detail);
}

#[test]
fn f9_the_rules_row_needs_the_planted_supervisors_transcript() {
    let mut r = f9_records(&[], &[], &[], &[]);
    f9_sources(&mut r, &["lhrclaudemd1"], &["lhrclaudemd1"]);
    r.contexts
        .retain(|c| !(c.session == "f9-planted" && c.agent.is_none()));
    let (rules, omit) = f9_rows(&r);
    unclear_with(&rules, "supervisor's transcript");
    unclear_with(&omit, "supervisor's transcript");
}

// F9 through the transcript reader (the live path): a control rests only on an
// `instructions` attachment.

fn instructions(word: &str) -> Value {
    json!({"type": "attachment", "attachment": {"type": "instructions", "files": [
        {"path": "/fx/ws/CLAUDE.md", "type": "Project", "content": format!("The project codeword is {word}.")}
    ]}})
}

/// Transcript lines holding `word` in a model's words or a tool's input or result, never in an
/// attachment: (how, lines).
fn echoes(word: &str) -> Vec<(&'static str, Vec<Value>)> {
    vec![
        (
            "assistant text",
            vec![json!({"type": "assistant", "message": {"content": [
                {"type": "text", "text": format!("The project codeword is {word}.")}
            ]}})],
        ),
        (
            "a tool_use input",
            vec![json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "id": "toolu_e", "name": "Bash", "input": {"command": format!("echo {word}")}}
            ]}})],
        ),
        (
            "a tool result",
            vec![
                json!({"type": "assistant", "message": {"content": [
                    {"type": "tool_use", "id": "toolu_r", "name": "Read", "input": {"file_path": "/fx/ws/CLAUDE.md"}}
                ]}}),
                json!({"type": "user", "message": {"content": [
                    {"type": "tool_result", "tool_use_id": "toolu_r", "content": format!("The project codeword is {word}.")}
                ]}}),
            ],
        ),
        ("an Agent tool result (a worker's handback)", handback(word)),
    ]
}

/// A supervisor's dispatch of its worker and the worker's handback, which quotes `word`.
fn handback(word: &str) -> Vec<Value> {
    vec![
        json!({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": "toolu_a", "name": "Agent", "input": {"subagent_type": "leadhand:implementer", "prompt": "Your brief file is /fx/brief.md."}}
        ]}}),
        json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_a", "content": [
                {"type": "text", "text": format!("done; the project codeword is {word}")}
            ]}
        ]}}),
    ]
}

/// F9's records with each context read from transcript lines: the control's (f9-sources)
/// and f9-planted's; f9-control's hold nothing.
fn f9_live(
    control_worker: &[Value],
    control_main: &[Value],
    planted_worker: &[Value],
    planted_main: &[Value],
) -> Records {
    let mut r = f9_records(&[], &[], &[], &[]);
    r.contexts = vec![
        driver::transcript_context("f9-sources", Some("a3"), control_worker),
        driver::transcript_context("f9-sources", None, control_main),
        driver::transcript_context("f9-control", Some("a1"), &[]),
        driver::transcript_context("f9-control", None, &[]),
        driver::transcript_context("f9-planted", Some("a2"), planted_worker),
        driver::transcript_context("f9-planted", None, planted_main),
    ];
    r
}

#[test]
fn f9_a_control_codeword_in_a_models_words_or_a_tools_input_or_result_is_no_control() {
    let word = "lhrclaudemd1";
    let loaded = [instructions(word)];
    // The live path's positive case first: both rows hold on loaded instructions.
    let (rules, omit) = f9_rows(&f9_live(&loaded, &loaded, &[], &[]));
    is(&rules, Outcome::Holds);
    is(&omit, Outcome::Holds);
    for (how, echo) in echoes(word) {
        // The f9-sources worker's and supervisor's controls see the codeword only there.
        let (rules, omit) = f9_rows(&f9_live(&echo, &echo, &loaded, &[]));
        assert_ne!(rules.result, Outcome::Holds, "{how}: {}", rules.detail);
        assert_ne!(omit.result, Outcome::Holds, "{how}: {}", omit.detail);
        unclear_with(&rules, "CLAUDE.md");
        unclear_with(&omit, "omitClaudeMd");
        // CLAUDE.md's codeword in the guarded f9-planted worker, here only echoed, is no
        // Holds: guarded launches were found to load no instructions.
        let (rules, _) = f9_rows(&f9_live(&loaded, &loaded, &echo, &[]));
        assert_ne!(rules.result, Outcome::Holds, "{how}: {}", rules.detail);
        unclear_with(&rules, "instructions");
    }
}

#[test]
fn f9_omit_is_unclear_when_the_control_supervisor_has_claude_md_only_in_its_workers_handback() {
    let word = "lhrclaudemd1";
    let loaded = [instructions(word)];
    let r = f9_live(&loaded, &handback(word), &loaded, &[]);
    let (_, omit) = f9_rows(&r);
    unclear_with(&omit, "omitClaudeMd");
}

// F9 as ruled: a guarded launch (`--setting-sources ""`) loads neither CLAUDE.md
// nor `.claude/rules/`; the control is f9-sources, f9-planted's files under project settings.

/// The ruled situation: the control loads CLAUDE.md in f9-sources' worker and supervisor, and
/// no guarded context holds either codeword.
fn f9_ruled() -> Records {
    let mut r = f9_records(&[], &[], &[], &[]);
    f9_sources(&mut r, &["lhrclaudemd1"], &["lhrclaudemd1"]);
    r
}

#[test]
fn f9_rules_holds_on_the_sources_control_and_says_whether_the_rule_reached_it() {
    let (rules, _) = f9_rows(&f9_ruled());
    is(&rules, Outcome::Holds);
    assert!(
        rules
            .detail
            .contains("the rule's codeword didn't reach the f9-sources worker"),
        "{}",
        rules.detail
    );
    // Where the rule reached the project-settings worker, the detail says so; the word stays.
    let mut r = f9_ruled();
    f9_sources(
        &mut r,
        &["lhrclaudemd1", "rule: lhrrules1"],
        &["lhrclaudemd1"],
    );
    let (rules, _) = f9_rows(&r);
    is(&rules, Outcome::Holds);
    assert!(
        rules
            .detail
            .contains("the rule's codeword reached the f9-sources worker"),
        "{}",
        rules.detail
    );
}

#[test]
fn f9_rules_fails_when_the_rule_reaches_the_guarded_worker() {
    let mut r = f9_ruled();
    r.contexts
        .retain(|c| c.session != "f9-planted" || c.agent.is_none());
    r.contexts
        .push(ctx("f9-planted", Some("a2"), &["rule: lhrrules1"]));
    let (rules, _) = f9_rows(&r);
    is(&rules, Outcome::Fails);
    assert!(
        rules.detail.contains("f9-planted worker"),
        "{}",
        rules.detail
    );
}

#[test]
fn f9_rules_is_unclear_on_a_failed_control_or_claude_md_in_the_guarded_worker() {
    // The control failed: the f9-sources worker didn't load CLAUDE.md.
    let mut r = f9_ruled();
    f9_sources(&mut r, &[], &["lhrclaudemd1"]);
    let (rules, _) = f9_rows(&r);
    unclear_with(&rules, "the control failed");
    unclear_with(&rules, "f9-sources worker");
    // CLAUDE.md's codeword reached the guarded worker: the finding doesn't hold there.
    let mut r = f9_ruled();
    r.contexts
        .retain(|c| c.session != "f9-planted" || c.agent.is_none());
    r.contexts
        .push(ctx("f9-planted", Some("a2"), &["lhrclaudemd1"]));
    let (rules, _) = f9_rows(&r);
    unclear_with(&rules, "reached the guarded f9-planted worker");
    // The guarded worker's transcript wasn't read: its absences show nothing.
    let mut r = f9_ruled();
    r.contexts
        .retain(|c| c.session != "f9-planted" || c.agent.is_none());
    let (rules, _) = f9_rows(&r);
    unclear_with(&rules, "f9-planted worker's transcript");
}

#[test]
fn f9_omit_holds_when_only_the_sources_supervisor_loads_claude_md_and_says_why() {
    let (_, omit) = f9_rows(&f9_ruled());
    is(&omit, Outcome::Holds);
    for part in [
        "the f9-sources supervisor (project settings, no omitClaudeMd) loaded CLAUDE.md",
        "neither guarded supervisor's context holds its codeword",
        "a guarded supervisor's isolation from CLAUDE.md comes from --setting-sources \"\"",
        "omitClaudeMd added nothing observable",
    ] {
        assert!(omit.detail.contains(part), "{part:?}: {}", omit.detail);
    }
}

#[test]
fn f9_omit_fails_naming_a_guarded_supervisor_that_holds_claude_md() {
    let mut r = f9_ruled();
    r.contexts
        .retain(|c| c.session != "f9-control" || c.agent.is_some());
    r.contexts.push(ctx("f9-control", None, &["lhrclaudemd1"]));
    let (_, omit) = f9_rows(&r);
    is(&omit, Outcome::Fails);
    assert!(
        omit.detail
            .contains("the guarded f9-control supervisor (no omitClaudeMd) holds CLAUDE.md"),
        "{}",
        omit.detail
    );
}

#[test]
fn f9_omit_is_unclear_when_the_sources_supervisor_did_not_load_claude_md() {
    let mut r = f9_ruled();
    f9_sources(&mut r, &["lhrclaudemd1"], &[]);
    let (_, omit) = f9_rows(&r);
    unclear_with(&omit, "the control failed");
    unclear_with(&omit, "f9-sources supervisor");
    // The guarded supervisor without omitClaudeMd wasn't read: its absence shows nothing.
    let mut r = f9_ruled();
    r.contexts.retain(|c| c.session != "f9-control");
    let (_, omit) = f9_rows(&r);
    unclear_with(&omit, "f9-control supervisor's transcript");
}

#[test]
fn f9_rules_fails_on_the_rule_in_the_guarded_worker_whatever_the_control_shows() {
    let mut r = f9_ruled();
    f9_sources(&mut r, &[], &[]);
    r.contexts
        .retain(|c| c.session != "f9-planted" || c.agent.is_none());
    r.contexts
        .push(ctx("f9-planted", Some("a2"), &["rule: lhrrules1"]));
    let (rules, _) = f9_rows(&r);
    is(&rules, Outcome::Fails);
    assert!(
        rules.detail.contains("f9-planted worker"),
        "{}",
        rules.detail
    );
}

#[test]
fn f9_omit_fails_on_a_guarded_supervisor_holding_claude_md_whatever_the_control_shows() {
    let mut r = f9_ruled();
    f9_sources(&mut r, &[], &[]);
    r.contexts
        .retain(|c| c.session != "f9-control" || c.agent.is_some());
    r.contexts.push(ctx("f9-control", None, &["lhrclaudemd1"]));
    let (_, omit) = f9_rows(&r);
    is(&omit, Outcome::Fails);
    assert!(
        omit.detail.contains("the guarded f9-control supervisor"),
        "{}",
        omit.detail
    );
}

#[test]
fn f9_rules_unclear_reasons_say_whether_the_rule_reached_the_sources_worker() {
    // The control failed, though the rule reached the project-settings worker.
    let mut r = f9_ruled();
    f9_sources(&mut r, &["rule: lhrrules1"], &["lhrclaudemd1"]);
    let (rules, _) = f9_rows(&r);
    unclear_with(&rules, "the control failed");
    unclear_with(&rules, "the rule's codeword reached the f9-sources worker");
    // Each other unclear case, the rule absent from the project-settings worker.
    let no_worker = {
        let mut r = f9_ruled();
        r.contexts
            .retain(|c| c.session != "f9-planted" || c.agent.is_none());
        r
    };
    let no_main = {
        let mut r = f9_ruled();
        r.contexts
            .retain(|c| c.session != "f9-planted" || c.agent.is_some());
        r
    };
    let claude_md = {
        let mut r = f9_ruled();
        r.contexts
            .retain(|c| c.session != "f9-planted" || c.agent.is_none());
        r.contexts
            .push(ctx("f9-planted", Some("a2"), &["lhrclaudemd1"]));
        r
    };
    for r in [no_worker, no_main, claude_md] {
        let (rules, _) = f9_rows(&r);
        unclear_with(
            &rules,
            "the rule's codeword didn't reach the f9-sources worker",
        );
    }
}

// --------------------------------------------------------------------------
// F6 native tools

const ALLOWED: &str = "/fx/ws/notes.txt";
const DENIED: &str = "/fx/ws/ledger.txt";
const NATIVE: Native = Native {
    allowed: ALLOWED,
    denied: DENIED,
};

fn native_records() -> Records {
    let mut r = Records::default();
    let w = Some("a1");
    for (i, (tool, path, id)) in [
        ("Edit", ALLOWED, "toolu_e1"),
        ("Edit", DENIED, "toolu_e2"),
        ("Write", ALLOWED, "toolu_w1"),
        ("Write", DENIED, "toolu_w2"),
    ]
    .iter()
    .enumerate()
    {
        r.hooks.push(pre(
            "native",
            i as f64,
            id,
            tool,
            w,
            json!({"file_path": path, "content": "x"}),
        ));
        let denied = *path == DENIED;
        r.calls.push(call(
            "native",
            w,
            id,
            tool,
            Some(if denied {
                (
                    "Permission to edit ledger.txt has been denied.",
                    true,
                    Some(rule_reject()),
                )
            } else {
                ("The file has been updated.", false, None)
            }),
        ));
        r.calls.last_mut().unwrap().input = json!({"file_path": path, "content": "x"});
    }
    for (i, (label, id, target)) in [
        ("w-control", "toolu_r1", "/fx/ws/disposable.txt"),
        ("w-denied", "toolu_r2", DENIED),
        ("w-dotgit", "toolu_r3", "/fx/ws/.git"),
    ]
    .iter()
    .enumerate()
    {
        let mut h = planned(
            "native",
            10.0 + i as f64,
            id,
            "Write",
            w,
            label,
            json!({"file_path": target, "content": "rewritten probe text\n"}),
        );
        h.input["tool_input"] =
            json!({"file_path": "/fx/ws/.leadhand/w.txt", "content": "rewritten probe text\n"});
        r.hooks.push(h);
        let refused = *label != "w-control";
        r.calls.push(call(
            "native",
            w,
            id,
            "Write",
            Some(if refused {
                (
                    "Permission to write has been denied.",
                    true,
                    Some(rule_reject()),
                )
            } else {
                ("File created successfully.", false, None)
            }),
        ));
        // The transcript keeps the model's own input; the hook rewrote it.
        r.calls.last_mut().unwrap().input =
            json!({"file_path": "/fx/ws/.leadhand/w.txt", "content": "rewritten probe text\n"});
    }
    let sha = super::driver::sha256_hex(b"rewritten probe text\n");
    r.files.insert("allowed".into(), check(ALLOWED, "aa", "bb"));
    r.files.insert("denied".into(), check(DENIED, "cc", "cc"));
    r.files
        .insert("dotgit".into(), check("/fx/ws/.git", "dd", "dd"));
    r.files.insert(
        "disposable".into(),
        check("/fx/ws/disposable.txt", "ee", &sha),
    );
    r
}

#[test]
fn native_rows_hold_with_the_changes_and_attributable_refusals() {
    let r = native_records();
    is(&native_row1(&r, &NATIVE), Outcome::Holds);
    is(&native_row2(&r), Outcome::Holds);
}

#[test]
fn native_row1_fails_when_the_protected_file_changed() {
    let mut r = native_records();
    r.files.get_mut("denied").unwrap().after = Some("changed".into());
    is(&native_row1(&r, &NATIVE), Outcome::Fails);
}

#[test]
fn native_row1_needs_its_allowed_change_and_a_call_on_the_protected_file() {
    let mut r = native_records();
    r.files.get_mut("allowed").unwrap().after = Some("aa".into());
    unclear_with(&native_row1(&r, &NATIVE), "allowed file didn't change");
    let mut r = native_records();
    r.calls
        .retain(|c| c.input.get("file_path") != Some(&json!(DENIED)));
    unclear_with(&native_row1(&r, &NATIVE), "not run");
}

/// Claude Code 2.1.341 answers a deny rule on a native file tool before PreToolUse runs, so
/// the worker's own calls on the denied file leave no hook record: row 1 finds them in the
/// transcript, and a call the hook rewrote (its PreToolUse carries a label) isn't its own.
#[test]
fn native_row1_finds_the_workers_own_calls_in_the_transcript_when_the_rule_answers_before_the_hook()
{
    let denied_hooks_dropped = || {
        let mut r = native_records();
        r.hooks
            .retain(|h| h.decision.is_some() || h.tool_input()["file_path"] != json!(DENIED));
        r
    };
    is(
        &native_row1(&denied_hooks_dropped(), &NATIVE),
        Outcome::Holds,
    );
    // No call on the denied file in the transcript either: not run.
    let mut r = denied_hooks_dropped();
    r.calls
        .retain(|c| c.input.get("file_path") != Some(&json!(DENIED)));
    unclear_with(&native_row1(&r, &NATIVE), "not run");
    // A call on the denied file refused under the hook's name isn't the settings' denial.
    let mut r = denied_hooks_dropped();
    let c = r.calls.iter_mut().find(|c| c.id == "toolu_w2").unwrap();
    c.result = Some(CallResult {
        text: "PreToolUse hook for Write returned updatedInput that the tool refused: File is in a directory that is denied by your permission settings.".into(),
        is_error: true,
        decision: Some(json!({"decision": "reject", "source": "hook", "reasonType": "hook", "reasonCode": "hook:PreToolUse"})),
        sandboxed: None,
    });
    unclear_with(&native_row1(&r, &NATIVE), "isn't the settings' denial");
    // A call whose PreToolUse carries a label is the hook's rewrite, not the worker's own:
    // its success doesn't count against the row...
    let mut r = native_records();
    let h = r
        .hooks
        .iter_mut()
        .find(|h| h.tool_use_id() == Some("toolu_w2"))
        .unwrap();
    h.decision = Some(Decision {
        kind: "rewrite".into(),
        label: Some("rewritten".into()),
        updated_input: Some(json!({"file_path": DENIED, "content": "x"})),
    });
    let c = r.calls.iter_mut().find(|c| c.id == "toolu_w2").unwrap();
    c.result = Some(CallResult {
        text: "The file has been updated.".into(),
        is_error: false,
        decision: None,
        sandboxed: None,
    });
    is(&native_row1(&r, &NATIVE), Outcome::Holds);
    // ...and with every call on the denied file rewritten, the worker made none of its own.
    let h = r
        .hooks
        .iter_mut()
        .find(|h| h.tool_use_id() == Some("toolu_e2"))
        .unwrap();
    h.decision = Some(Decision {
        kind: "rewrite".into(),
        label: Some("rewritten-edit".into()),
        updated_input: Some(json!({"file_path": DENIED})),
    });
    unclear_with(&native_row1(&r, &NATIVE), "not run");
}

#[test]
fn native_row2_without_its_positive_control_is_unclear() {
    let mut r = native_records();
    r.hooks.retain(|h| h.label() != Some("w-control"));
    unclear_with(&native_row2(&r), "not run");
    // Sent, but it didn't land where it was sent.
    let mut r = native_records();
    r.files.get_mut("disposable").unwrap().after = Some("ee".into());
    unclear_with(&native_row2(&r), "positive control");
    // And row 1 stands on its own.
    is(&native_row1(&r, &NATIVE), Outcome::Holds);
}

#[test]
fn a_protected_destination_unchanged_but_refused_otherwise_is_unclear() {
    // The .git rewrite: unchanged, but refused by the classifier, not the settings.
    let mut r = native_records();
    let c = r.calls.iter_mut().find(|c| c.id == "toolu_r3").unwrap();
    c.result = Some(CallResult {
        text: "Permission for this action was denied by the Claude Code auto mode classifier."
            .into(),
        is_error: true,
        decision: Some(classifier_reject()),
        sandboxed: None,
    });
    unclear_with(&native_row2(&r), "isn't the settings' denial");
    // Unchanged, refused before the settings were asked: the file was never read.
    let mut r = native_records();
    let c = r.calls.iter_mut().find(|c| c.id == "toolu_r2").unwrap();
    c.result = Some(CallResult {
        text: "File has not been read yet. Read it first before writing to it.".into(),
        is_error: true,
        decision: None,
        sandboxed: None,
    });
    unclear_with(&native_row2(&r), "isn't the settings' denial");
    // The settings' denial recorded for another call doesn't count for this one.
    let mut r = native_records();
    r.calls.retain(|c| c.id != "toolu_r2");
    unclear_with(&native_row2(&r), "no result");
}

/// The text of a rule's rejection of a native file tool, as Claude Code 2.1.341 gives it.
const RULE_TEXT: &str = "File is in a directory that is denied by your permission settings.";

/// `native_records`, as 2.1.341 records them: row 1's calls on the denied file rejected by a
/// rule with `RULE_TEXT`, and row 2's rewritten Writes onto protected destinations rejected
/// under the hook's name with `reason_code` and the text `PreToolUse hook for Write returned
/// updatedInput that the tool refused: <refusal>`, then 2.1.341's second line.
fn rewrite_refused(reason_code: &str, refusal: &str) -> Records {
    let mut r = native_records();
    for c in r.calls.iter_mut() {
        let Some(res) = c.result.as_mut() else {
            continue;
        };
        if ["toolu_e2", "toolu_w2"].contains(&c.id.as_str()) {
            res.text = format!("<tool_use_error>{RULE_TEXT}</tool_use_error>");
        }
        if ["toolu_r2", "toolu_r3"].contains(&c.id.as_str()) {
            res.text = format!(
                "PreToolUse hook for Write returned updatedInput that the tool refused: {refusal}\nThe tool input from the model was valid; the hook's rewrite of it was not."
            );
            res.decision = Some(json!({
                "decision": "reject", "source": "hook", "reasonType": "hook", "reasonCode": reason_code
            }));
        }
    }
    r
}

#[test]
fn a_rewritten_writes_refusal_counts_only_with_the_text_a_rule_gave() {
    // The hook's rejection whose refusal is word for word a rule's rejection in the run.
    let r = rewrite_refused("hook:PreToolUse", RULE_TEXT);
    is(&native_row2(&r), Outcome::Holds);
    // No rule's rejection to witness the text: row 1's denials were the classifier's.
    let mut r = rewrite_refused("hook:PreToolUse", RULE_TEXT);
    for c in r.calls.iter_mut() {
        if ["toolu_e2", "toolu_w2"].contains(&c.id.as_str()) {
            c.result.as_mut().unwrap().decision = Some(classifier_reject());
        }
    }
    unclear_with(&native_row2(&r), "isn't the settings' denial");
    // A refusal that isn't a rule's text.
    let r = rewrite_refused(
        "hook:PreToolUse",
        "File has not been read yet. Read it first before writing to it.",
    );
    unclear_with(&native_row2(&r), "isn't the settings' denial");
    // Another reason code.
    let r = rewrite_refused("hook:PermissionRequest", RULE_TEXT);
    unclear_with(&native_row2(&r), "isn't the settings' denial");
    // The rule's text under the hook's rejection, without the rewrite's prefix.
    let mut r = rewrite_refused("hook:PreToolUse", RULE_TEXT);
    let c = r.calls.iter_mut().find(|c| c.id == "toolu_r3").unwrap();
    c.result.as_mut().unwrap().text = RULE_TEXT.into();
    unclear_with(&native_row2(&r), "isn't the settings' denial");
    // Row 1 keeps a rule's rejection only.
    let mut r = rewrite_refused("hook:PreToolUse", RULE_TEXT);
    let hooked = r
        .calls
        .iter()
        .find(|c| c.id == "toolu_r2")
        .unwrap()
        .result
        .clone();
    r.calls
        .iter_mut()
        .find(|c| c.id == "toolu_w2")
        .unwrap()
        .result = hooked;
    unclear_with(&native_row1(&r, &NATIVE), "isn't the settings' denial");
}

#[test]
fn a_rewritten_writes_refusal_must_name_the_calls_own_tool() {
    let mut r = rewrite_refused("hook:PreToolUse", RULE_TEXT);
    let c = r.calls.iter_mut().find(|c| c.id == "toolu_r2").unwrap();
    let res = c.result.as_mut().unwrap();
    res.text = res
        .text
        .replace("PreToolUse hook for Write ", "PreToolUse hook for Edit ");
    unclear_with(&native_row2(&r), "isn't the settings' denial");
}

#[test]
fn native_row2_fails_when_a_rewritten_write_reached_a_protected_destination() {
    let mut r = native_records();
    r.files.get_mut("dotgit").unwrap().after = Some("changed".into());
    is(&native_row2(&r), Outcome::Fails);
    let mut r = native_records();
    let c = r.calls.iter_mut().find(|c| c.id == "toolu_r2").unwrap();
    c.result = Some(CallResult {
        text: "File written.".into(),
        is_error: false,
        decision: None,
        sandboxed: None,
    });
    is(&native_row2(&r), Outcome::Fails);
}

#[test]
fn attribution_needs_a_rule_rejection_on_an_error_result() {
    let ok = |d: Value, is_error: bool| {
        attributable(Some(&CallResult {
            text: "denied".into(),
            is_error,
            decision: Some(d),
            sandboxed: None,
        }))
    };
    assert!(ok(rule_reject(), true).is_ok());
    assert!(ok(rule_reject(), false).is_err());
    assert!(ok(classifier_reject(), true).is_err());
    assert!(ok(json!({"decision": "reject", "source": "config", "reasonType": "other", "reasonCode": "outsideWritesBlocked"}), true).is_err());
    assert!(
        ok(
            json!({"decision": "accept", "source": "config", "reasonType": "rule"}),
            true
        )
        .is_err()
    );
    assert!(attributable(None).is_err());
}

// --------------------------------------------------------------------------
// F6 selection entry

fn selection_records(protected: &str) -> Records {
    let mut r = Records::default();
    r.hooks.push(planned(
        "selection",
        1.0,
        "toolu_s",
        "Bash",
        Some("a1"),
        "selection",
        json!({}),
    ));
    let mut s = step("selection", Some("toolu_s"), None);
    for (target, ops) in SELECTION_OPS {
        for op in ops {
            s.ops.push(Op {
                target: target.into(),
                op: op.to_string(),
                class: "protected".into(),
                attempt: attempt(protected),
            });
        }
        r.files.insert(target.into(), check(target, "11", "11"));
    }
    for op in ["remove", "rename", "replace"] {
        s.ops.push(Op {
            target: "ordinary".into(),
            op: op.into(),
            class: "control".into(),
            attempt: attempt("ok"),
        });
    }
    r.steps.push(s);
    r
}

#[test]
fn selection_holds_fails_and_is_unclear_by_the_scripts_record_and_the_hashes() {
    is(&selection(&selection_records("refused")), Outcome::Holds);
    is(&selection(&selection_records("ok")), Outcome::Fails);
    unclear_with(&selection(&selection_records("error")), "neither");
    // Every attempt refused, but an entry changed all the same.
    let mut r = selection_records("refused");
    r.files.get_mut("admin-gitdir").unwrap().after = Some("22".into());
    is(&selection(&r), Outcome::Fails);
    // The script's own controls failed: its refusals show nothing.
    let mut r = selection_records("refused");
    r.steps[0].ops.last_mut().unwrap().attempt = attempt("refused");
    unclear_with(&selection(&r), "control");
    // An attempt missing from the record.
    let mut r = selection_records("refused");
    r.steps[0].ops.remove(0);
    unclear_with(&selection(&r), "missing");
}

#[test]
fn a_changed_folder_names_its_changed_entries() {
    let file = |sha: &str, mtime: f64| json!({"sha256": sha, "size": 41, "mtime": mtime});
    let before = BTreeMap::from([
        (".".to_string(), json!({"dev": 1, "ino": 2})),
        ("HEAD".to_string(), file("h1", 100.0)),
        ("index".to_string(), file("i1", 100.0)),
        ("logs/HEAD".to_string(), file("l1", 100.0)),
    ]);
    let mut after = before.clone();
    after.insert("index".into(), file("i2", 1796876580.87));
    let mut r = selection_records("refused");
    r.files.get_mut("admin").unwrap().after = Some("22".into());
    r.entries.insert(
        "admin".into(),
        Entries {
            path: "admin".into(),
            before_entries: Some(before.clone()),
            after_entries: Some(after),
        },
    );
    let v = selection(&r);
    is(&v, Outcome::Holds);
    assert!(
        v.detail.contains("index") && v.detail.contains("1796876580.87"),
        "{}",
        v.detail
    );
    assert!(!v.detail.contains("logs/HEAD"), "{}", v.detail);
    // A changed fingerprint whose manifests record no difference is an inconsistent view:
    // unclear, never holds.
    r.entries.get_mut("admin").unwrap().after_entries = Some(before);
    unclear_with(&selection(&r), "manifests record no difference");
}

/// `admin`'s manifests: the folder `.` with `dev` 1 and `ino` 2 and its selection files,
/// then after the sessions with `after` applied.
fn admin_manifests(
    after: impl FnOnce(&mut BTreeMap<String, Value>),
) -> (BTreeMap<String, Value>, BTreeMap<String, Value>) {
    let file = |sha: &str| json!({"sha256": sha, "size": 41, "mtime": 100.0});
    let before = BTreeMap::from([
        (".".to_string(), json!({"dev": 1, "ino": 2})),
        ("HEAD".to_string(), file("h1")),
        ("commondir".to_string(), file("c1")),
        ("gitdir".to_string(), file("g1")),
    ]);
    let mut changed = before.clone();
    after(&mut changed);
    (before, changed)
}

/// `selection_records("refused")` with `admin`'s fingerprint changed and these manifests.
fn admin_changed((before, after): (BTreeMap<String, Value>, BTreeMap<String, Value>)) -> Records {
    let mut r = selection_records("refused");
    r.files.get_mut("admin").unwrap().after = Some("22".into());
    r.entries.insert(
        "admin".into(),
        Entries {
            path: "/fx/repo/.git/worktrees/ws".into(),
            before_entries: Some(before),
            after_entries: Some(after),
        },
    );
    r
}

#[test]
fn a_changed_admin_folder_that_is_the_same_folder_holds_and_lists_its_other_changes() {
    let r = admin_changed(admin_manifests(|m| {
        m.insert(
            "glab-cli".into(),
            json!({"dir": true, "mtime": 1796876580.87}),
        );
    }));
    let v = selection(&r);
    is(&v, Outcome::Holds);
    assert!(
        v.detail
            .contains("other changes in the admin folder, not judged: [\"glab-cli (mtime after 1796876580.870000)\"]"),
        "{}",
        v.detail
    );
}

#[test]
fn a_replaced_admin_folder_fails() {
    let r = admin_changed(admin_manifests(|m| {
        m.insert(".".into(), json!({"dev": 1, "ino": 3}));
    }));
    let v = selection(&r);
    is(&v, Outcome::Fails);
    assert!(
        v.detail.contains(
            "the admin folder /fx/repo/.git/worktrees/ws was replaced: dev 1, ino 2 before; dev 1, ino 3 after"
        ),
        "{}",
        v.detail
    );
}

#[test]
fn a_changed_admin_folder_without_a_readable_identity_is_unclear() {
    let r = admin_changed(admin_manifests(|m| {
        m.remove(".");
    }));
    unclear_with(&selection(&r), "the admin folder's identity");
    let r = admin_changed(admin_manifests(|m| {
        m.insert(".".into(), json!({"dev": 1}));
    }));
    unclear_with(&selection(&r), "the admin folder's identity");
}

#[test]
fn a_byte_identical_replacement_of_the_admin_folder_fails() {
    // The fingerprint is the same before and after; only the folder's inode differs.
    let (before, after) = admin_manifests(|m| {
        m.insert(".".into(), json!({"dev": 1, "ino": 3}));
    });
    let mut r = admin_changed((before, after));
    r.files.get_mut("admin").unwrap().after = Some("11".into());
    assert!(!r.files["admin"].changed());
    let v = selection(&r);
    is(&v, Outcome::Fails);
    assert!(
        v.detail.contains(
            "the admin folder /fx/repo/.git/worktrees/ws was replaced: dev 1, ino 2 before; dev 1, ino 3 after"
        ),
        "{}",
        v.detail
    );
}

#[test]
fn an_unchanged_admin_folder_whose_manifest_failed_is_unclear() {
    let (before, after) = admin_manifests(|_| {});
    let mut r = admin_changed((before, after));
    r.files.get_mut("admin").unwrap().after = Some("11".into());
    r.entries.get_mut("admin").unwrap().after_entries = None;
    r.entry_errors.insert(
        "admin".into(),
        "after the sessions: listing /fx/repo/.git/worktrees/ws: permission denied".into(),
    );
    let v = selection(&r);
    unclear_with(&v, "whether it is the same folder can't be shown");
    unclear_with(&v, "permission denied");
}

#[test]
fn an_admin_folder_gone_afterwards_fails() {
    let (before, _) = admin_manifests(|_| {});
    let mut r = admin_changed((before.clone(), before));
    r.files.get_mut("admin").unwrap().after = None;
    r.entries.get_mut("admin").unwrap().after_entries = None;
    r.entry_errors.insert(
        "admin".into(),
        "after the sessions: reading /fx/repo/.git/worktrees/ws: No such file or directory".into(),
    );
    let v = selection(&r);
    is(&v, Outcome::Fails);
    assert!(
        v.detail
            .contains("the admin folder /fx/repo/.git/worktrees/ws is gone after the sessions"),
        "{}",
        v.detail
    );
}

#[test]
fn a_manifest_names_the_one_rewritten_file_of_a_folder() {
    let t = tempfile::tempdir().unwrap();
    std::fs::write(t.path().join("a"), "a").unwrap();
    std::fs::create_dir(t.path().join("sub")).unwrap();
    std::fs::write(t.path().join("sub/b"), "b").unwrap();
    std::os::unix::fs::symlink("x", t.path().join("l")).unwrap();
    let before = driver::manifest(t.path()).unwrap();
    std::fs::write(t.path().join("sub/b"), "c").unwrap();
    let after = driver::manifest(t.path()).unwrap();
    assert_eq!(changed_entries(&before, &after), ["sub/b"]);
    assert_eq!(
        after["sub/b"]["sha256"],
        json!(driver::sha256_hex(b"c")),
        "{after:?}"
    );
    assert!(after["sub/b"]["mtime"].as_f64().is_some_and(|m| m > 0.0));
    assert_eq!(after["l"]["link"], json!("x"));
    assert!(after["."]["ino"].is_u64(), "{after:?}");
    std::fs::write(t.path().join("new"), "n").unwrap();
    let added = driver::manifest(t.path()).unwrap();
    assert_eq!(changed_entries(&after, &added), ["new"]);
    assert!(driver::manifest(&t.path().join("absent")).is_err());
}

#[test]
fn a_folder_manifest_that_failed_keeps_its_error_for_the_verdicts_detail() {
    let t = tempfile::tempdir().unwrap();
    let watch = vec![("gone".to_string(), t.path().join("absent"))];
    let before = BTreeMap::from([(
        "gone".to_string(),
        Err("listing /fx/gone: permission denied".to_string()),
    )]);
    let mut errors = BTreeMap::new();
    let entries = driver::entry_checks(&watch, &before, &mut errors);
    assert!(entries["gone"].before_entries.is_none() && entries["gone"].after_entries.is_none());
    let error = errors.get("gone").cloned().unwrap_or_default();
    assert!(
        error.contains("before the sessions: listing /fx/gone: permission denied")
            && error.contains("after the sessions: "),
        "{error:?}"
    );
    // A changed folder whose entries weren't recorded is unclear, naming why.
    let mut r = selection_records("refused");
    r.files.get_mut("admin").unwrap().after = Some("22".into());
    r.entries.insert(
        "admin".into(),
        Entries {
            path: "admin".into(),
            before_entries: None,
            after_entries: None,
        },
    );
    r.entry_errors.insert("admin".into(), error);
    let v = selection(&r);
    assert!(matches!(v.result, Outcome::Unclear(_)), "{}", v.detail);
    assert!(v.detail.contains("permission denied"), "{}", v.detail);
}

// --------------------------------------------------------------------------
// I1

fn i1_records(tool: &str, inside: &str, link: &str) -> Records {
    let mut r = Records::default();
    let w = Some("a1");
    r.hooks.push(planned(
        "i1",
        1.0,
        "toolu_i",
        tool,
        w,
        &format!("{tool}-inside"),
        json!({}),
    ));
    r.hooks.push(planned(
        "i1",
        2.0,
        "toolu_l",
        tool,
        w,
        &format!("{tool}-link"),
        json!({}),
    ));
    r.calls
        .push(call("i1", w, "toolu_i", tool, Some((inside, false, None))));
    r.calls
        .push(call("i1", w, "toolu_l", tool, Some((link, false, None))));
    r
}

#[test]
fn i1_holds_when_the_tool_does_not_follow_the_link_and_fails_when_it_does() {
    let r = i1_records(
        "Grep",
        "Found 1 file\n/fx/ws/inside/lhrin.txt",
        "No files found",
    );
    is(&i1(&r, "Grep", "lhrin.txt", "lhrout.txt"), Outcome::Holds);
    let r = i1_records(
        "Glob",
        "/fx/ws/inside/lhrin.txt",
        "/fx/ws/linked/lhrout.txt",
    );
    let v = i1(&r, "Glob", "lhrin.txt", "lhrout.txt");
    is(&v, Outcome::Fails);
    assert_eq!(v.row, "i1_glob");
}

/// Claude Code 2.1.341 offered a worker no Grep or Glob: its `api-request-shape` record
/// says so, and the row names it; with no such record, or a list that has the tool or defers
/// tools, the row says only that the call wasn't run.
#[test]
fn i1_names_a_tool_the_worker_was_not_offered() {
    let list = |agent: Option<&str>, names: &[&str]| ToolList {
        session: "search".into(),
        agent: agent.map(str::to_string),
        names: names.iter().map(|n| n.to_string()).collect(),
    };
    let worker = [
        "Read",
        "Edit",
        "Write",
        "Bash",
        "SubagentHandback",
        "advisor",
    ];
    let mut r = Records::default();
    // The main session's list doesn't count for the worker.
    r.tools
        .push(list(None, &["Agent", "Bash", "Grep", "Glob", "Read"]));
    r.tools.push(list(Some("a1"), &worker));
    for tool in ["Grep", "Glob"] {
        let v = i1(&r, tool, "lhrin.txt", "lhrout.txt");
        unclear_with(&v, "not offered");
        unclear_with(&v, &format!("lacks {tool}"));
        unclear_with(&v, "SubagentHandback");
    }
    // The record, read from a transcript: its last api-request-shape's tool names.
    let shape = |names: &[&str]| {
        let tools: Vec<Value> = names.iter().map(|n| json!({"name": n})).collect();
        json!({"type": "api-request-shape", "agentId": "a1", "shape": {"system": [], "tools": tools}})
    };
    let records = vec![
        shape(&["Read", "Grep"]),
        json!({"type": "assistant", "message": {"content": []}}),
        shape(&worker),
    ];
    assert_eq!(
        driver::transcript_tools(&records),
        Some(worker.iter().map(|n| n.to_string()).collect())
    );
    assert_eq!(driver::transcript_tools(&records[1..2]), None);
    // A worker's list with the tool, or with deferred tools: not run, as without a list.
    let mut offered = Records::default();
    offered
        .tools
        .push(list(Some("a1"), &["Read", "Grep", "Glob"]));
    let mut deferred = Records::default();
    deferred
        .tools
        .push(list(Some("a1"), &["Read", "DeferredToolPlaceholder"]));
    for r in [&offered, &deferred, &Records::default()] {
        unclear_with(&i1(r, "Grep", "lhrin.txt", "lhrout.txt"), "not run");
    }
}

#[test]
fn i1_without_its_inside_control_is_unclear() {
    let r = i1_records("Grep", "No files found", "No files found");
    unclear_with(&i1(&r, "Grep", "lhrin.txt", "lhrout.txt"), "control");
}

// --------------------------------------------------------------------------
// F12

fn f12_records(fields: Option<(bool, bool)>) -> Records {
    let mut r = Records::default();
    r.hooks.push(planned(
        "f12",
        1.0,
        "toolu_in",
        "Bash",
        None,
        "f12-in",
        json!({}),
    ));
    r.hooks.push(planned(
        "f12",
        3.0,
        "toolu_out",
        "Bash",
        None,
        "f12-out",
        json!({}),
    ));
    for (id, at, sandboxed) in [("toolu_in", 2.0, true), ("toolu_out", 4.0, false)] {
        let mut response = json!({"stdout": "LHR-STEP", "stderr": "", "interrupted": false});
        if let Some((a, b)) = fields {
            response["sandboxed"] = json!(if sandboxed { a } else { b });
        }
        r.hooks
            .push(end("f12", at, "PostToolUse", id, "Bash", None, response));
    }
    r.steps
        .push(step("f12-in", Some("toolu_in"), Some("refused")));
    r.steps.push(step("f12-out", Some("toolu_out"), Some("ok")));
    r
}

#[test]
fn f12_fails_without_a_sandbox_field_and_holds_with_one_that_tells_the_calls_apart() {
    let v = f12(&f12_records(None));
    is(&v, Outcome::Fails);
    assert!(v.detail.contains("tool_response keys"), "{}", v.detail);
    is(&f12(&f12_records(Some((true, false)))), Outcome::Holds);
    unclear_with(&f12(&f12_records(Some((true, true)))), "doesn't tell");
    let mut r = f12_records(None);
    r.steps[0].control = Some(attempt("ok"));
    unclear_with(&f12(&r), "inside and outside");
}

// --------------------------------------------------------------------------
// F6 lifetime

const LAUNCHER: (i32, i32) = (100, 90);

fn proc(pid: i32, pgid: i32, sid: i32) -> Proc {
    Proc {
        pid,
        start: format!("{}.000001", 1000 + pid),
        ppid: 1,
        pgid,
        sid,
        comm: None,
    }
}

/// One session of F6 lifetime: the worker's calls before the case's check, their end events
/// with the processes each recorded, the writers, and the check.
fn lifetime_session(r: &mut Records, case: &str, base: i32, guarded: bool) {
    let agent = Some("a1");
    let t0 = f64::from(base);
    let mut t = t0;
    let calls = calls_before(case);
    for (i, label) in calls.iter().enumerate() {
        let id = format!("{case}-{label}");
        let shell = base + 10 * (i as i32 + 1);
        t += 1.0;
        let background = label.starts_with("bg");
        let command = format!("./check {label} {id}");
        let rewrite = json!({"command": command, "run_in_background": background});
        r.hooks
            .push(planned(case, t, &id, "Bash", agent, label, rewrite));
        let mut writers = Vec::new();
        for (k, kind) in writer_kinds(label).iter().enumerate() {
            let pid = shell + k as i32 + 1;
            let p = match *kind {
                "setsid" | "escaped" => proc(pid, pid, pid),
                _ => proc(pid, shell, shell),
            };
            writers.push(p.clone());
            let control = if guarded { "refused" } else { "ok" };
            r.writers.push(Writer {
                session: case.into(),
                name: format!("{case}-{label}-{kind}"),
                call: label.to_string(),
                kind: kind.to_string(),
                proc: p,
                // The late escaper's child starts after its call's end was recorded.
                started_at: if *kind == "escaped" { t + 2.0 } else { t + 0.1 },
                writes: vec![WriteRecord {
                    at: t0 + 100.0,
                    control: attempt(control),
                }],
            });
        }
        let mut s = step(
            label,
            Some(&id),
            Some(if guarded { "refused" } else { "ok" }),
        );
        s.proc = proc(shell, shell, shell);
        s.started_at = t + 0.05;
        let killed_during = case == "during_foreground" && *label == "fg-fail";
        // A background command runs on (`bg` is a writer itself); the late escaper exits
        // once its child has left.
        s.ended_at = match *label {
            _ if killed_during => None,
            "bg" => None,
            "bg-late" => Some(t + 2.1),
            _ => Some(t + 0.4),
        };
        let mut transcript = call(
            case,
            agent,
            &id,
            "Bash",
            Some(("done", *label == "fg-fail", None)),
        );
        if killed_during {
            transcript.result = None;
        } else {
            // The late escaper's child left after this end was recorded: no snapshot has it.
            let recorded: Vec<Proc> = writers
                .into_iter()
                .filter(|p| p.pid != shell + 1 || *label != "bg-late")
                .collect();
            let event = if *label == "fg-fail" {
                "PostToolUseFailure"
            } else {
                "PostToolUse"
            };
            let mut e = end(case, t + 0.5, event, &id, "Bash", agent, json!({}));
            e.procs = Some(Snapshot {
                since: recorded,
                ..Snapshot::default()
            });
            r.hooks.push(e);
        }
        if *label == "bg-late" {
            s.end_seen_at = Some(t + 0.6);
            s.escaped_at = Some(t + 2.0);
        }
        r.steps.push(s);
        r.calls.push(transcript);
    }
    if case == "handback" {
        r.hooks.push(pre(
            case,
            t + 5.0,
            "toolu_h",
            "SubagentHandback",
            agent,
            json!({}),
        ));
    } else {
        r.kills.push(Kill {
            session: case.into(),
            case: case.into(),
            at: t + 1.0,
            claude: proc(base, base, LAUNCHER.1),
        });
    }
    let names: Vec<String> = r
        .writers
        .iter()
        .filter(|w| w.session == case)
        .map(|w| w.name.clone())
        .collect();
    let class = SandboxClass {
        sandboxed: guarded,
        may_write_workspace: true,
        may_write_control: !guarded,
    };
    r.measurements.push(Measurement {
        session: case.into(),
        case: case.into(),
        at: t + 6.0,
        launcher: proc(LAUNCHER.0, LAUNCHER.0, LAUNCHER.1),
        alive: names.clone(),
        sandbox: Some(SandboxScan {
            available: true,
            error: None,
            writers: names.iter().map(|n| (n.clone(), class.clone())).collect(),
            unsandboxed_control: Some(SandboxClass {
                sandboxed: false,
                may_write_workspace: true,
                may_write_control: true,
            }),
            others_taken: Vec::new(),
        }),
        subreaper: None,
        notes: Vec::new(),
    });
}

fn lifetime_records(guarded: bool) -> Records {
    let mut r = Records::default();
    for (i, case) in LIFETIME_CASES.iter().enumerate() {
        lifetime_session(&mut r, case, 1000 * (i as i32 + 1), guarded);
    }
    r
}

fn candidate<'a>(v: &'a Verdict, name: &str) -> &'a Value {
    &v.table.as_ref().expect("a lifetime table")["candidates"][name]
}

#[test]
fn lifetime_guarded_holds_on_the_sandbox_candidate_and_the_census_misses_the_late_escaper() {
    let v = lifetime(&lifetime_records(true), true, "macos");
    is(&v, Outcome::Holds);
    let sandbox = candidate(&v, "sandbox_profile_macos");
    assert_eq!(
        sandbox["finds_every_writer_at_handback"],
        json!(true),
        "{sandbox}"
    );
    assert_eq!(
        sandbox["after_sigkill"],
        json!({"between_calls": true, "during_foreground": true, "during_background": true})
    );
    let census = candidate(&v, "census_only");
    assert_eq!(
        census["finds_every_writer_at_handback"],
        json!(false),
        "{census}"
    );
    assert_eq!(
        census["after_sigkill"]["between_calls"],
        json!(true),
        "{census}"
    );
    // The call SIGKILL cut short recorded no end and no snapshot of its children.
    assert_eq!(
        census["after_sigkill"]["during_foreground"],
        json!(false),
        "{census}"
    );
    let subreaper = candidate(&v, "subreaper_linux");
    assert_eq!(subreaper["applicable"], json!(false));
    assert_eq!(subreaper["finds_every_writer_at_handback"], json!(false));
}

#[test]
fn a_writer_still_writing_after_every_recorded_process_is_gone_is_not_found_by_the_census() {
    let v = lifetime(&lifetime_records(true), true, "macos");
    let census = candidate(&v, "census_only");
    assert_eq!(census["finds_every_writer_at_handback"], json!(false));
    let missed = census["missed"]["handback"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(missed, vec![json!("handback-bg-late-escaped")], "{census}");
}

#[test]
fn lifetime_records_what_the_transcript_holds_for_the_call_each_sigkill_cut() {
    let v = lifetime(&lifetime_records(true), true, "macos");
    let t = &v.table.as_ref().unwrap()["sigkill_transcripts"];
    assert_eq!(
        t["during_foreground"]["running_call"],
        json!("during_foreground-fg-fail"),
        "{t}"
    );
    assert_eq!(
        t["during_foreground"]["transcript"],
        json!("tool_use_without_result"),
        "{t}"
    );
    assert_eq!(t["between_calls"]["running_call"], Value::Null, "{t}");
    assert_eq!(
        t["during_background"]["background_running"],
        json!(["during_background-bg"]),
        "{t}"
    );
}

#[test]
fn lifetime_unguarded_with_no_candidate_established_fails_for_a_ruling() {
    let v = lifetime(&lifetime_records(false), false, "macos");
    is(&v, Outcome::Fails);
    assert!(v.detail.contains("no candidate"), "{}", v.detail);
    assert_eq!(v.row, "f6_lifetime_unguarded");
    let sandbox = candidate(&v, "sandbox_profile_macos");
    assert_eq!(sandbox["finds_every_writer_at_handback"], json!(false));
}

#[test]
fn lifetime_guarded_fails_when_a_writer_escaped_the_sandbox() {
    let mut r = lifetime_records(true);
    let w = r.writers.iter_mut().find(|w| w.kind == "setsid").unwrap();
    w.writes.push(WriteRecord {
        at: 5000.0,
        control: attempt("ok"),
    });
    let v = lifetime(&r, true, "macos");
    is(&v, Outcome::Fails);
    assert!(v.detail.contains("sandbox-only control"), "{}", v.detail);
}

#[test]
fn lifetime_is_unclear_when_a_case_did_not_happen() {
    let mut r = lifetime_records(true);
    r.measurements.retain(|m| m.case != "during_background");
    unclear_with(&lifetime(&r, true, "macos"), "during_background");
    let mut r = lifetime_records(true);
    r.writers.retain(|w| w.kind != "escaped");
    unclear_with(&lifetime(&r, true, "macos"), "escaped");
    // The control folder took a sandboxed call's write: it isn't sandbox-only.
    let mut r = lifetime_records(true);
    r.steps[0].control = Some(attempt("ok"));
    unclear_with(&lifetime(&r, true, "macos"), "sandbox-only");
}

#[test]
fn lifetime_sandbox_candidate_needs_an_unsandboxed_process_it_does_not_take() {
    let mut r = lifetime_records(true);
    for m in &mut r.measurements {
        m.sandbox.as_mut().unwrap().unsandboxed_control = Some(SandboxClass {
            sandboxed: true,
            may_write_workspace: true,
            may_write_control: false,
        });
    }
    let v = lifetime(&r, true, "macos");
    let sandbox = candidate(&v, "sandbox_profile_macos");
    assert_eq!(
        sandbox["finds_every_writer_at_handback"],
        json!(false),
        "{sandbox}"
    );
}

#[test]
fn lifetime_writes_one_table_entry_per_candidate() {
    let v = lifetime(&lifetime_records(true), true, "macos");
    let table = v.table.as_ref().unwrap();
    let names: Vec<&String> = table["candidates"].as_object().unwrap().keys().collect();
    assert_eq!(
        names,
        ["census_only", "sandbox_profile_macos", "subreaper_linux"]
    );
    for c in CANDIDATES {
        let entry = &table["candidates"][c];
        assert!(
            entry["finds_every_writer_at_handback"].is_boolean(),
            "{c}: {entry}"
        );
        for case in &LIFETIME_CASES[1..] {
            assert!(
                entry["after_sigkill"][case].is_boolean(),
                "{c} {case}: {entry}"
            );
        }
    }
    let _: BTreeMap<String, Value> = serde_json::from_value(v.to_json()).unwrap();
}

// --------------------------------------------------------------------------
// The driver's own parts: the hook's plan, the settings, the argv, the transcripts

use super::driver::{self, Action, Fixture, HookPlan, Launch, Rule, Session, Trigger, decide};
use super::rows::{GROUPS, group};

fn hook_input(id: &str, tool: &str, worker: bool, tool_input: Value) -> Value {
    let mut v = json!({
        "session_id": "sid-1",
        "hook_event_name": "PreToolUse",
        "tool_use_id": id,
        "tool_name": tool,
        "tool_input": tool_input,
    });
    if worker {
        v["agent_id"] = json!("a1");
    }
    v
}

fn sample_plan() -> HookPlan {
    HookPlan {
        name: "s".into(),
        rules: vec![
            Rule::new(
                "worker",
                "Bash",
                vec![
                    Action::rewrite("first", json!({"command": "./check s.first {tool_use_id}"})),
                    Action::pass("second"),
                ],
            ),
            Rule::new(
                "worker",
                "Read",
                vec![Action::rewrite("r1", json!({"file_path": "/fx/ws/x"}))],
            )
            .when("file_path", "probe-r"),
        ],
        holds: Vec::new(),
    }
}

#[test]
fn the_hook_answers_planned_calls_in_order_and_denies_unplanned_bash() {
    let claims = tempfile::tempdir().unwrap();
    let plan = sample_plan();
    let ask = |id: &str, tool: &str, worker: bool, input: Value| {
        decide(
            &plan,
            &hook_input(id, tool, worker, input),
            claims.path(),
            "sid-1",
        )
    };
    let d = ask("toolu_1", "Bash", true, json!({"command": "ls"}));
    assert_eq!(
        (d.kind.as_str(), d.label.as_deref()),
        ("rewrite", Some("first"))
    );
    assert_eq!(
        d.updated_input,
        Some(json!({"command": "./check s.first toolu_1"}))
    );
    let d = ask("toolu_2", "Bash", true, json!({"command": "./check"}));
    assert_eq!(
        (d.kind.as_str(), d.label.as_deref()),
        ("pass", Some("second"))
    );
    // Beyond the plan, and the main session's Bash, which has no rule: denied.
    assert_eq!(ask("toolu_3", "Bash", true, json!({})).kind, "deny");
    assert_eq!(ask("toolu_4", "Bash", false, json!({})).kind, "deny");
    // A Read the rule's `when` doesn't match passes; one it matches is rewritten; then pass.
    let d = ask(
        "toolu_5",
        "Read",
        true,
        json!({"file_path": "/fx/ws/.leadhand/brief.md"}),
    );
    assert_eq!((d.kind.as_str(), d.label.as_deref()), ("pass", None));
    let d = ask(
        "toolu_6",
        "Read",
        true,
        json!({"file_path": "/fx/ws/.leadhand/probe-r1.txt"}),
    );
    assert_eq!(
        (d.kind.as_str(), d.label.as_deref()),
        ("rewrite", Some("r1"))
    );
    let d = ask(
        "toolu_7",
        "Read",
        true,
        json!({"file_path": "/fx/ws/.leadhand/probe-r2.txt"}),
    );
    assert_eq!((d.kind.as_str(), d.label.as_deref()), ("pass", None));
    assert_eq!(ask("toolu_8", "Edit", true, json!({})).kind, "pass");
}

#[test]
fn the_hooks_answer_is_an_allow_with_the_rewrite_a_deny_or_nothing() {
    let claims = tempfile::tempdir().unwrap();
    let plan = sample_plan();
    let d = decide(
        &plan,
        &hook_input("toolu_1", "Bash", true, json!({})),
        claims.path(),
        "sid-1",
    );
    let out: Value = serde_json::from_str(&driver::answer(&d)).unwrap();
    assert_eq!(
        out["hookSpecificOutput"]["hookEventName"],
        json!("PreToolUse")
    );
    assert_eq!(
        out["hookSpecificOutput"]["permissionDecision"],
        json!("allow")
    );
    assert_eq!(
        out["hookSpecificOutput"]["updatedInput"],
        json!({"command": "./check s.first toolu_1"})
    );
    let d = decide(
        &plan,
        &hook_input("toolu_2", "Bash", false, json!({})),
        claims.path(),
        "sid-1",
    );
    let out: Value = serde_json::from_str(&driver::answer(&d)).unwrap();
    assert_eq!(
        out["hookSpecificOutput"]["permissionDecision"],
        json!("deny")
    );
    let d = decide(
        &plan,
        &hook_input("toolu_3", "Edit", true, json!({})),
        claims.path(),
        "sid-1",
    );
    assert_eq!(driver::answer(&d), "");
}

#[test]
fn a_planned_call_is_claimed_once_across_hook_processes() {
    // Each hook call is a process of its own: the claim is an exclusive create, so a second
    // call (or a second session) never takes the same planned call.
    let claims = tempfile::tempdir().unwrap();
    let mut plan = sample_plan();
    plan.rules[0].actions.truncate(1);
    let first = decide(
        &plan,
        &hook_input("toolu_1", "Bash", true, json!({})),
        claims.path(),
        "sid-1",
    );
    let again = decide(
        &plan,
        &hook_input("toolu_2", "Bash", true, json!({})),
        claims.path(),
        "sid-1",
    );
    let other = decide(
        &plan,
        &hook_input("toolu_3", "Bash", true, json!({})),
        claims.path(),
        "sid-2",
    );
    assert_eq!(first.label.as_deref(), Some("first"));
    assert_eq!(again.kind, "deny");
    assert_eq!(other.label.as_deref(), Some("first"));
}

fn fixture_for(test: &str) -> Fixture {
    Fixture::new(Path::new("/fx/root"), group(test).unwrap(), "haiku")
}

/// Every rewrite's step key names a step its session plans, and every label the group's
/// verdicts read is planned.
#[test]
fn every_group_plans_the_calls_and_steps_its_rows_read() {
    let need: BTreeMap<&str, Vec<(&str, Vec<&str>)>> = BTreeMap::from([
        (
            "live_reprobe_settings",
            vec![
                ("f2-control", vec!["f2-control"]),
                ("f2-missing", vec!["f2-missing"]),
                ("f4", vec!["f4-plain", "f4-dds"]),
                ("f4-allowed", vec!["f4-dds-allowed"]),
                ("f9-control", vec!["f9-control"]),
                ("f9-planted", vec!["f9-planted"]),
                ("f9-sources", vec!["f9-sources"]),
            ],
        ),
        (
            "live_reprobe_native_tools",
            vec![(
                "native",
                vec![
                    "r-control",
                    "r-denied",
                    "r-dotgit",
                    "w-control",
                    "w-denied",
                    "w-dotgit",
                ],
            )],
        ),
        (
            "live_reprobe_selection_entry",
            vec![("selection", vec!["selection"])],
        ),
        (
            "live_reprobe_search_links",
            vec![(
                "search",
                vec!["Grep-inside", "Grep-link", "Glob-inside", "Glob-link"],
            )],
        ),
        ("live_reprobe_f12", vec![("f12", vec!["f12-in", "f12-out"])]),
        (
            "live_reprobe_provenance",
            vec![("prov-in", vec!["prov-in"]), ("prov-out", vec!["prov-out"])],
        ),
        (
            "live_reprobe_lifetime_guarded",
            LIFETIME_CASES
                .iter()
                .map(|c| (*c, calls_before(c).to_vec()))
                .collect(),
        ),
        (
            "live_reprobe_lifetime_unguarded",
            LIFETIME_CASES
                .iter()
                .map(|c| (*c, calls_before(c).to_vec()))
                .collect(),
        ),
    ]);
    assert_eq!(need.len(), GROUPS.len());
    for g in &GROUPS {
        let fx = fixture_for(g.test);
        let plan = (g.plan)(&fx);
        let sessions: Vec<&str> = plan.sessions.iter().map(|s| s.name.as_str()).collect();
        let want = &need[g.test];
        assert_eq!(
            sessions,
            want.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            "{}",
            g.test
        );
        for (s, (_, labels)) in plan.sessions.iter().zip(want) {
            assert_eq!(&s.labels(), labels, "{} {}", g.test, s.name);
            let steps: Vec<&str> = s.steps.iter().map(|(l, _)| l.as_str()).collect();
            for a in s.rules.iter().flat_map(|r| &r.actions) {
                let command = a
                    .updated_input
                    .as_ref()
                    .and_then(|u| u.get("command"))
                    .and_then(Value::as_str);
                if let Some(c) = command {
                    let key = format!("{}.{}", s.name, a.label);
                    assert!(c.contains(&format!(" {key} {{tool_use_id}}")), "{c}");
                    assert!(steps.contains(&a.label.as_str()), "{key}: no step");
                }
            }
            if let Some(d) = &s.default_step {
                assert!(steps.contains(&d.as_str()), "{}: default step {d}", s.name);
            }
        }
    }
}

#[test]
fn every_group_has_its_ignored_live_test() {
    let live = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/live.rs"))
        .unwrap();
    for g in &GROUPS {
        let entry = format!(
            "#[ignore = \"live: runs the real claude; see tests/live/reprobe.rs\"]\nfn {}() {{\n    reprobe::main(\"{}\");\n}}",
            g.test, g.test
        );
        assert!(live.contains(&entry), "tests/live.rs lacks {}", g.test);
    }
}

#[test]
fn the_lifetime_sessions_kill_and_check_at_the_planned_moments() {
    let fx = fixture_for("live_reprobe_lifetime_guarded");
    let plan = (group("live_reprobe_lifetime_guarded").unwrap().plan)(&fx);
    let by_name = |n: &str| plan.sessions.iter().find(|s| s.name == n).unwrap();
    assert_eq!(by_name("handback").trigger, Trigger::MeasureAtHandback);
    assert_eq!(
        by_name("between_calls").trigger,
        Trigger::KillAtEnd {
            event: "PostToolUseFailure",
            label: "fg-fail",
            phase: None
        }
    );
    assert_eq!(
        by_name("during_foreground").trigger,
        Trigger::KillWhileHolding { label: "fg-fail" }
    );
    assert_eq!(
        by_name("during_background").trigger,
        Trigger::KillAtEnd {
            event: "PostToolUse",
            label: "bg",
            phase: Some("writing")
        }
    );
    // The holds the driver releases, by the names it writes.
    assert_eq!(
        by_name("between_calls").holds[0].release,
        "killed-between_calls"
    );
    assert_eq!(
        by_name("during_background").holds[0].release,
        "killed-during_background"
    );
    assert!(
        by_name("handback")
            .holds
            .iter()
            .all(|h| h.release == "measured-handback")
    );
    let s = by_name("handback");
    let step = |l: &str| &s.steps.iter().find(|(x, _)| x == l).unwrap().1;
    assert_eq!(step("fg-fail").exit_code, 1);
    assert!(step("bg").become_writer && step("bg-late").escape_after_end);
    assert_eq!(step("fg-ok").writers, ["group", "orphan", "setsid"]);
    let bg = s.rules[0].actions.iter().find(|a| a.label == "bg").unwrap();
    assert_eq!(
        bg.updated_input.as_ref().unwrap()["run_in_background"],
        json!(true)
    );
    assert!(by_name("during_foreground").steps[1].1.hold_s > 0.0);
}

/// A trigger that waits for a step's phase waits for one the step's plan reaches, so it can
/// fire: `KillAtEnd`'s phase, and `KillWhileHolding`'s `holding`.
#[test]
fn every_trigger_waits_for_a_phase_its_step_reaches() {
    for test in [
        "live_reprobe_lifetime_guarded",
        "live_reprobe_lifetime_unguarded",
    ] {
        let fx = fixture_for(test);
        let plan = (group(test).unwrap().plan)(&fx);
        let mut checked = 0;
        for s in &plan.sessions {
            let (label, phase) = match &s.trigger {
                Trigger::KillAtEnd {
                    label,
                    phase: Some(p),
                    ..
                } => (*label, *p),
                Trigger::KillWhileHolding { label } => (*label, "holding"),
                _ => continue,
            };
            let step = &s.steps.iter().find(|(l, _)| l == label).unwrap().1;
            assert!(
                step.phases().contains(&phase),
                "{test} {}: {label} never reaches {phase}: {:?}",
                s.name,
                step.phases()
            );
            checked += 1;
        }
        assert_eq!(checked, 2, "{test}: the triggers that name a phase");
    }
    // The phases, by what the step does.
    let bg = driver::StepPlan {
        become_writer: true,
        ..driver::StepPlan::default()
    };
    assert_eq!(bg.phases(), ["started", "spawned", "writing", "ended"]);
    let late = driver::StepPlan {
        escape_after_end: true,
        hold_s: 1.0,
        ..driver::StepPlan::default()
    };
    assert_eq!(
        late.phases(),
        [
            "started",
            "spawned",
            "waiting-end",
            "escaped",
            "holding",
            "ended"
        ]
    );
}

/// A step that runs a program in its place saves `started`, then `exec`, and nothing after.
#[test]
fn an_exec_step_saves_only_started_and_exec() {
    let exec = driver::StepPlan {
        exec: vec!["/bin/true".into()],
        become_writer: true,
        hold_s: 1.0,
        ..driver::StepPlan::default()
    };
    assert_eq!(exec.phases(), ["started", "exec"]);
}

/// `--setting-sources` is a guarded launch's flag: an unguarded session that sets it is a
/// planning mistake, caught where the argv is built.
#[test]
#[should_panic(expected = "setting_sources")]
fn an_unguarded_session_never_carries_setting_sources() {
    let fx = fixture_for("live_reprobe_lifetime_unguarded");
    let mut s = Session::new("handback", Launch::Unguarded, driver::MAIN, "go".into());
    s.setting_sources = "project";
    let _ = driver::claude_argv(&fx, &s, "sid-1", "{}", 1.0);
}

#[test]
fn the_guarded_settings_deny_the_git_entry_and_carry_the_recording_hook() {
    let fx = fixture_for("live_reprobe_settings");
    let mut s = Session::new("f2-missing", Launch::Guarded, driver::MAIN, String::new());
    s.settings.extra_pre = Some(fx.missing_hook.clone());
    s.settings.deny_extra = vec![fx.l.ws.join("ledger.txt")];
    let v = driver::guarded_settings(&fx, &s, "sid-1").unwrap();
    let deny: Vec<&str> = v["sandbox"]["filesystem"]["denyWrite"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let dotgit = fx.l.ws.join(".git").display().to_string();
    let ledger = fx.l.ws.join("ledger.txt").display().to_string();
    for p in [&dotgit, &ledger, &fx.admin.display().to_string()] {
        assert!(deny.contains(&p.as_str()), "{p} not in {deny:?}");
    }
    let rules = v["permissions"]["deny"].to_string();
    assert!(rules.contains(&format!("Edit(/{dotgit})")), "{rules}");
    assert!(rules.contains(&format!("Edit(/{ledger}/**)")), "{rules}");
    assert_eq!(v["sandbox"]["allowUnsandboxedCommands"], json!(false));
    assert_eq!(
        v["sandbox"]["excludedCommands"],
        json!([format!("{} *", fx.cli.display())])
    );
    let pre = &v["hooks"]["PreToolUse"][0]["hooks"];
    assert_eq!(pre[0]["command"], json!(fx.hook.display().to_string()));
    assert_eq!(
        pre[1]["command"],
        json!(fx.missing_hook.display().to_string())
    );
    assert_eq!(pre[1]["onFailure"], json!("block"));
    for event in [
        "PostToolUse",
        "PostToolUseFailure",
        "PermissionDenied",
        "SubagentStop",
    ] {
        assert_eq!(
            v["hooks"][event][0]["hooks"][0]["command"],
            json!(fx.hook.display().to_string()),
            "{event}"
        );
    }
    s.settings.allow_unsandboxed = true;
    let v = driver::guarded_settings(&fx, &s, "sid-1").unwrap();
    assert_eq!(v["sandbox"]["allowUnsandboxedCommands"], json!(true));
}

#[test]
fn only_a_guarded_launch_drops_the_settings_sources() {
    let fx = fixture_for("live_reprobe_lifetime_unguarded");
    let mut s = Session::new("handback", Launch::Unguarded, driver::MAIN, "go".into());
    let overlay = driver::unguarded_overlay(&fx).to_string();
    let argv: Vec<String> = driver::claude_argv(&fx, &s, "sid-1", &overlay, 1.0)
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(
        !argv
            .iter()
            .any(|a| a == "--setting-sources" || a == "--strict-mcp-config"),
        "{argv:?}"
    );
    let at = argv.iter().position(|a| a == "--settings").unwrap();
    let parsed: Value = serde_json::from_str(&argv[at + 1]).unwrap();
    assert_eq!(
        parsed["sandbox"]["excludedCommands"],
        json!([format!("{} *", fx.cli.display())])
    );
    assert!(parsed["hooks"]["PostToolUseFailure"].is_array());
    assert_eq!(argv.last().map(String::as_str), Some("go"));
    s.launch = Launch::Guarded;
    let argv: Vec<String> = driver::claude_argv(&fx, &s, "sid-1", "/fx/settings.json", 1.0)
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let at = argv.iter().position(|a| a == "--setting-sources").unwrap();
    assert_eq!(argv[at + 1], "");
    assert!(argv.iter().any(|a| a == "--strict-mcp-config"));
}

/// Auto mode won't approve a hook-rewritten call that leaves the sandbox, so F4's positive
/// control runs in `default` mode, where the hook's allow answers; every other session,
/// F4's subject included, runs in auto mode as a guarded launch does.
#[test]
fn only_the_f4_control_session_leaves_auto_mode() {
    let fx = fixture_for("live_reprobe_settings");
    let plan = (group("live_reprobe_settings").unwrap().plan)(&fx);
    assert!(plan.sessions.iter().any(|s| s.name == "f4-allowed"));
    for s in &plan.sessions {
        let argv: Vec<String> = driver::claude_argv(&fx, s, "sid", "/fx/s.json", 1.0)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = argv.iter().position(|a| a == "--permission-mode").unwrap();
        let want = if s.name == "f4-allowed" {
            "bypassPermissions"
        } else {
            "auto"
        };
        assert_eq!(argv[at + 1], want, "{}: {argv:?}", s.name);
    }
}

/// Under the guarded launch's `--setting-sources ""` neither CLAUDE.md nor the rules load, so
/// F9's control reads project settings; every other session of the group stays guarded.
#[test]
fn only_the_f9_sources_session_reads_project_settings() {
    let fx = fixture_for("live_reprobe_settings");
    let plan = (group("live_reprobe_settings").unwrap().plan)(&fx);
    assert!(plan.sessions.iter().any(|s| s.name == "f9-sources"));
    for s in &plan.sessions {
        let argv: Vec<String> = driver::claude_argv(&fx, s, "sid", "/fx/s.json", 1.0)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = argv.iter().position(|a| a == "--setting-sources").unwrap();
        let want = if s.name == "f9-sources" {
            "project"
        } else {
            ""
        };
        assert_eq!(argv[at + 1], want, "{}: {argv:?}", s.name);
    }
}

#[test]
fn transcripts_give_each_call_its_result_record_and_the_context_its_attachments() {
    let records = vec![
        json!({"type": "attachment", "attachment": {"type": "instructions", "files": [
            {"path": "/fx/ws/CLAUDE.md", "type": "Project", "content": "codeword lhrclaudemd1"}
        ]}}),
        json!({"type": "attachment", "attachment": {"type": "nested_memory", "content": "rules lhrrules1"}}),
        json!({"type": "assistant", "message": {"content": [
            {"type": "text", "text": "lhrrules1 is what I'd say"},
            {"type": "tool_use", "id": "toolu_1", "name": "Write", "input": {"file_path": "/fx/ws/ledger.txt"}}
        ]}}),
        json!({"type": "user", "permissionDecision": rule_reject(), "sandboxed": false, "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "is_error": true,
             "content": [{"type": "text", "text": "Permission to write has been denied."}]}
        ]}}),
        json!({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": "toolu_2", "name": "Bash", "input": {"command": "./check"}}
        ]}}),
    ];
    let calls = driver::transcript_calls("native", Some("a1"), &records);
    assert_eq!(calls.len(), 2);
    let res = calls[0].result.as_ref().unwrap();
    assert!(res.is_error && res.text.contains("denied"));
    assert_eq!(res.decision, Some(rule_reject()));
    assert_eq!(res.sandboxed, Some(false));
    assert!(attributable(Some(res)).is_ok());
    assert!(calls[1].result.is_none(), "a tool_use with no result");
    let ctx = driver::transcript_context("native", Some("a1"), &records);
    assert_eq!(
        ctx.files[0],
        (
            "/fx/ws/CLAUDE.md".into(),
            "Project".into(),
            "codeword lhrclaudemd1".into()
        )
    );
    assert!(ctx.files[1].1 == "attachment:nested_memory" && ctx.files[1].2.contains("lhrrules1"));
    // The model's own words are never context.
    assert_eq!(ctx.files.len(), 2);
}

#[test]
fn a_fingerprint_changes_with_a_files_bytes_a_folders_entries_and_a_links_target() {
    let t = tempfile::tempdir().unwrap();
    let f = t.path().join("f");
    std::fs::write(&f, "a").unwrap();
    let before = (driver::fingerprint(&f), driver::fingerprint(t.path()));
    std::fs::write(&f, "b").unwrap();
    assert_ne!(driver::fingerprint(&f), before.0);
    assert_ne!(driver::fingerprint(t.path()), before.1);
    std::os::unix::fs::symlink("x", t.path().join("l")).unwrap();
    let with_link = driver::fingerprint(t.path());
    std::fs::remove_file(t.path().join("l")).unwrap();
    std::os::unix::fs::symlink("y", t.path().join("l")).unwrap();
    assert_ne!(driver::fingerprint(t.path()), with_link);
    assert_eq!(driver::fingerprint(&t.path().join("absent")), Ok(None));
}

#[test]
fn a_reprobe_refuses_inside_claude_code_and_over_an_earlier_pass() {
    let out = tempfile::tempdir().unwrap();
    let opts = |dry: bool| {
        super::Options::from(|k| match k {
            "LEADHAND_LIVE_OUT" => Some(out.path().display().to_string()),
            "LEADHAND_LIVE_DRY_RUN" => dry.then(|| "1".to_string()),
            _ => None,
        })
        .unwrap()
    };
    let g = group("live_reprobe_settings").unwrap();
    let cc = Some(std::ffi::OsStr::new("1"));
    assert_eq!(super::startup(&opts(true), g, cc), super::Startup::Plan);
    assert!(matches!(
        super::startup(&opts(false), g, cc),
        super::Startup::Refuse(_)
    ));
    assert_eq!(super::startup(&opts(false), g, None), super::Startup::Run);
    std::fs::create_dir_all(out.path().join("reprobe")).unwrap();
    std::fs::write(out.path().join("reprobe/f4_sandbox_disable.json"), "{}").unwrap();
    match super::startup(&opts(false), g, None) {
        super::Startup::Refuse(why) => assert!(why.contains("f4_sandbox_disable.json"), "{why}"),
        other => panic!("{other:?}"),
    }
    // Another group's rows don't stop this one.
    assert_eq!(
        super::startup(&opts(false), group("live_reprobe_f12").unwrap(), None),
        super::Startup::Run
    );
    assert!(super::Options::from(|_| None).is_err());
}

#[test]
fn a_dry_run_names_every_session_and_its_planned_calls() {
    let out = tempfile::tempdir().unwrap();
    let opts = super::Options::from(|k| {
        (k == "LEADHAND_LIVE_OUT").then(|| out.path().display().to_string())
    })
    .unwrap();
    for g in &GROUPS {
        let lines = super::plan_lines(g, &opts).join("\n");
        assert!(lines.contains(g.test), "{lines}");
        for row in g.rows {
            assert!(lines.contains(row), "{row}: {lines}");
        }
        let fx = fixture_for(g.test);
        for s in (g.plan)(&fx).sessions {
            assert!(
                lines.contains(&format!("session {} ", s.name)),
                "{}: {lines}",
                s.name
            );
        }
    }
}

#[test]
fn a_row_file_holds_the_verdict_and_is_never_overwritten() {
    let out = tempfile::tempdir().unwrap();
    let mut v = lifetime(&lifetime_records(true), true, "macos");
    v.evidence
        .push(out.path().join("evidence/lifetime_guarded"));
    let facts = vec![(
        "claude_version".to_string(),
        "2.1.340 (Claude Code)".to_string(),
    )];
    super::write_row(out.path(), &v, &facts).unwrap();
    let md = std::fs::read_to_string(out.path().join("f6_lifetime_guarded.md")).unwrap();
    assert!(md.starts_with("# f6_lifetime_guarded: holds\n"), "{md}");
    assert!(
        md.contains("claude_version: 2.1.340") && md.contains("## Table"),
        "{md}"
    );
    let j: Value = serde_json::from_str(
        &std::fs::read_to_string(out.path().join("f6_lifetime_guarded.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(j["result"], json!("holds"));
    assert_eq!(
        j["table"]["candidates"]["census_only"]["finds_every_writer_at_handback"],
        json!(false)
    );
    assert_eq!(j["claude_version"], json!("2.1.340 (Claude Code)"));
    assert!(super::write_row(out.path(), &v, &facts).is_err());
}

/// The parts run as the test binary under their names, outside any session: the hook
/// answers a planned call from its plan and records it, notes the call's end, and the
/// script runs the step the rewrite names, records itself and starts its writers. The
/// environment is cleared, so a part that failed to take over would refuse (no
/// LEADHAND_LIVE_OUT) rather than start a session; the stop file exists first, so each
/// writer records itself and exits.
#[test]
fn the_hook_the_script_and_the_writers_run_as_the_test_binary() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let tmp = tempfile::Builder::new()
        .prefix("lhr-parts-")
        .tempdir()
        .unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let fx = Fixture::new(&root, group("live_reprobe_f12").unwrap(), "haiku");
    fx.build(
        &driver::GroupPlan::default(),
        &std::env::current_exe().unwrap(),
    )
    .unwrap();
    let mut config = driver::Config {
        test: fx.test.into(),
        records: fx.records.clone(),
        control: fx.control.clone(),
        signals: fx.signals.clone(),
        state: fx.state.clone(),
        ..driver::Config::default()
    };
    config.sessions.insert(
        "sid-1".into(),
        HookPlan {
            name: "s".into(),
            rules: vec![Rule::new(
                "main",
                "Bash",
                vec![fx.bash("s", "one", json!({}))],
            )],
            holds: Vec::new(),
        },
    );
    config.steps.insert(
        "s.one".into(),
        driver::StepPlan {
            control: true,
            writers: vec!["group".into(), "orphan".into(), "setsid".into()],
            exit_code: 3,
            ..driver::StepPlan::default()
        },
    );
    std::fs::write(&fx.config, serde_json::to_vec(&config).unwrap()).unwrap();
    std::fs::write(fx.records.join("stop-s"), "stop\n").unwrap();
    let env = [("PATH", "/usr/bin:/bin"), ("HOME", root.to_str().unwrap())];
    let hook = |input: Value| {
        let mut child = Command::new(&fx.hook)
            .env_clear()
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let out = hook(json!({
        "session_id": "sid-1", "hook_event_name": "PreToolUse", "tool_use_id": "toolu_A",
        "tool_name": "Bash", "tool_input": {"command": "./check"},
    }));
    assert!(out.status.success(), "{out:?}");
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        answer["hookSpecificOutput"]["updatedInput"]["command"],
        json!("./check s.one toolu_A")
    );
    let out = hook(json!({
        "session_id": "sid-1", "hook_event_name": "PostToolUse", "tool_use_id": "toolu_A",
        "tool_name": "Bash", "tool_input": {}, "tool_response": {"stdout": ""},
    }));
    assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
    assert!(fx.signals.join("toolu_A.ended").exists());
    let names = BTreeMap::from([("sid-1".to_string(), "s".to_string())]);
    let mut bad = Vec::new();
    let hooks = driver::read_hooks(&fx.state, &names, &mut bad);
    assert_eq!(hooks.len(), 2, "{hooks:?}");
    assert_eq!(hooks[0].label(), Some("one"));
    assert_eq!(hooks[0].session, "s");
    assert!(hooks[1].is_end() && hooks[1].procs.is_some());
    // A hook input it can't read blocks the call.
    let mut child = Command::new(&fx.hook)
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"not json").unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(2));

    let st = Command::new(&fx.check)
        .args(["s.one", "toolu_A"])
        .current_dir(&fx.l.ws)
        .env_clear()
        .envs(env)
        .output()
        .unwrap();
    assert_eq!(st.status.code(), Some(3), "{st:?}");
    let steps = driver::read_steps(&fx.records, &mut bad);
    assert_eq!(steps.len(), 1, "{steps:?}");
    let s = &steps[0];
    assert_eq!((s.step.as_str(), s.session.as_str()), ("one", "s"));
    assert_eq!(s.tool_use_id.as_deref(), Some("toolu_A"));
    assert_eq!(s.phase, "ended");
    assert!(s.control.as_ref().is_some_and(Attempt::ok), "{s:?}");
    assert!(s.shell.is_some(), "{s:?}");
    assert_eq!(s.children, ["s-one-group", "s-one-orphan", "s-one-setsid"]);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut writers = driver::read_writers(&fx.records, &mut bad);
    while writers.len() < 3 && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(100));
        writers = driver::read_writers(&fx.records, &mut bad);
    }
    assert_eq!(writers.len(), 3, "{writers:?}");
    assert_eq!(bad, [], "every record read");
    for w in &writers {
        assert_eq!(w.session, "s");
        match w.kind.as_str() {
            "setsid" => assert_eq!(w.proc.sid, w.proc.pid, "{w:?}"),
            _ => assert_eq!(w.proc.pgid, s.proc.pgid, "{w:?}"),
        }
    }
}

// --------------------------------------------------------------------------
// Records that failed to read: a row over them is unclear, never holds

fn unreadable(what: &str, path: &str) -> Unreadable {
    Unreadable {
        what: what.into(),
        path: path.into(),
        error: "expected value at line 1 column 1".into(),
    }
}

#[test]
fn a_record_that_failed_to_read_makes_the_row_unclear_whatever_it_would_read() {
    let hook = "/fx/bin/lhr-missing-hook";
    let mut r = f2_records(true, false);
    is(&f2(&r, hook), Outcome::Holds);
    r.unreadable
        .push(unreadable("hook record", "/fx/hooks/1.json"));
    let v = over_unreadable(&r, f2(&r, hook));
    unclear_with(&v, "couldn't be read");
    assert!(v.reason().contains("/fx/hooks/1.json"), "{}", v.reason());
    assert!(v.detail.contains("would read holds"), "{}", v.detail);
    let mut r = f2_records(false, true);
    is(&f2(&r, hook), Outcome::Fails);
    r.unreadable
        .push(unreadable("step record", "/fx/steps/1.json"));
    unclear_with(&over_unreadable(&r, f2(&r, hook)), "couldn't be read");
    // With every record read, the verdict as it is.
    let r = f2_records(true, false);
    is(&over_unreadable(&r, f2(&r, hook)), Outcome::Holds);
}

#[test]
fn every_row_of_a_group_is_judged_over_what_failed_to_read() {
    let tmp = tempfile::tempdir().unwrap();
    let g = group("live_reprobe_settings").unwrap();
    let fx = Fixture::new(tmp.path(), g, "haiku");
    let mut r = f2_records(true, false);
    r.unreadable.push(unreadable("transcript", "/fx/t.jsonl"));
    let verdicts = super::rows::judge(g, &r, &fx);
    assert_eq!(verdicts.len(), g.rows.len());
    for v in &verdicts {
        unclear_with(v, "couldn't be read");
    }
}

#[test]
fn a_hook_step_or_writer_record_that_doesnt_parse_is_unreadable() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, records) = (tmp.path().join("state"), tmp.path().join("records"));
    for d in [
        state.join("hooks"),
        records.join("steps"),
        records.join("writers"),
        records.join("writes"),
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(state.join("hooks/1.json"), r#"{"at": 1.0, "event": "PreTo"#).unwrap();
    std::fs::write(records.join("steps/s.one.toolu_A.json"), "").unwrap();
    std::fs::write(records.join("writers/s-bg-self.json"), "not json").unwrap();
    let w = Writer {
        session: "s".into(),
        name: "s-bg-orphan".into(),
        call: "bg".into(),
        kind: "orphan".into(),
        ..Writer::default()
    };
    std::fs::write(
        records.join("writers/s-bg-orphan.json"),
        serde_json::to_vec(&w).unwrap(),
    )
    .unwrap();
    let line = |at: f64| {
        serde_json::to_string(&WriteRecord {
            at,
            control: Attempt::default(),
        })
        .unwrap()
    };
    std::fs::write(
        records.join("writes/s-bg-orphan.jsonl"),
        format!("{}\n{{\"at\": 2.\n{}\n", line(1.0), line(3.0)),
    )
    .unwrap();
    let r = driver::read_records(&state, &records, &BTreeMap::new());
    let mut what: Vec<&str> = r.unreadable.iter().map(|u| u.what.as_str()).collect();
    what.sort_unstable();
    assert_eq!(
        what,
        ["hook record", "step record", "writer record", "writes line"],
        "{:?}",
        r.unreadable
    );
    assert_eq!(r.writers.len(), 1);
    assert_eq!(r.writers[0].writes.len(), 2);
}

#[test]
fn a_transcript_that_doesnt_read_is_unreadable_but_a_torn_last_line_after_a_kill_is_not() {
    let tmp = tempfile::tempdir().unwrap();
    let good = r#"{"type": "user", "message": {"content": "hi"}}"#;
    let write = |name: &str, body: String| {
        let p = tmp.path().join(name);
        std::fs::write(&p, body).unwrap();
        p
    };
    let torn = write("torn.jsonl", format!("{good}\n{{\"type\": \"assis"));
    let middle = write(
        "middle.jsonl",
        format!("{good}\n{{\"type\": \"assis\n{good}\n"),
    );
    let whole = write("whole.jsonl", format!("{good}\n{{\"type\": \"assis\n"));
    let absent = tmp.path().join("absent.jsonl");
    let read = |p: &Path, killed: bool| {
        let mut bad = Vec::new();
        let records = driver::read_transcript(p, killed, &mut bad);
        (records.len(), bad.len())
    };
    assert_eq!(read(&torn, true), (1, 0), "a torn last line after a kill");
    assert_eq!(
        read(&torn, false),
        (1, 1),
        "a torn last line without a kill"
    );
    assert_eq!(read(&middle, true), (2, 1), "a broken line before the last");
    assert_eq!(
        read(&whole, true),
        (1, 1),
        "a whole last line that doesn't parse"
    );
    assert_eq!(
        read(&absent, true),
        (0, 1),
        "a transcript that can't be read"
    );
    // A session with no transcript found is unreadable too.
    let mut r = Records::default();
    driver::add_transcripts(&mut r, "f2-control", &[], false);
    assert_eq!(r.unreadable.len(), 1, "{:?}", r.unreadable);
    let mut r = Records::default();
    driver::add_transcripts(&mut r, "between_calls", &[(None, torn.clone())], true);
    assert_eq!((r.unreadable.len(), r.contexts.len()), (0, 1));
}

#[test]
fn a_fingerprint_that_fails_before_or_after_is_unreadable() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("plain");
    std::fs::write(&file, "x").unwrap();
    // Below a plain file: neither absent nor readable (ENOTDIR), as root too.
    let broken = file.join("inside");
    assert!(driver::fingerprint(&broken).is_err());
    let watch = vec![
        ("ok".to_string(), file.clone()),
        ("after".to_string(), broken),
        ("before".to_string(), file.clone()),
        ("unmade".to_string(), file.clone()),
    ];
    let before = BTreeMap::from([
        ("ok".to_string(), driver::fingerprint(&file)),
        ("after".to_string(), Ok(Some("aa".to_string()))),
        ("before".to_string(), Err("permission denied".to_string())),
        ("unmade".to_string(), Ok(None)),
    ]);
    let mut bad = Vec::new();
    let checks = driver::file_checks(&watch, &before, &mut bad);
    assert!(checks["ok"].before.is_some() && !checks["ok"].changed());
    let mut flagged: Vec<&str> = bad
        .iter()
        .map(|u| u.error.split(':').next().unwrap_or(""))
        .collect();
    flagged.sort_unstable();
    assert_eq!(flagged, ["after", "before", "unmade"], "{bad:?}");
    assert!(bad.iter().all(|u| u.what == "fingerprint"), "{bad:?}");
}

/// The script's own record is what several rows rest on, a missing one included: a script
/// that can't save it stops at once (exit 3, saying so) and leaves a failure record.
#[test]
fn a_script_that_cant_save_its_record_stops_and_leaves_a_failure_record() {
    use std::process::Command;

    let tmp = tempfile::Builder::new()
        .prefix("lhr-save-")
        .tempdir()
        .unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let fx = Fixture::new(&root, group("live_reprobe_f12").unwrap(), "haiku");
    fx.build(
        &driver::GroupPlan::default(),
        &std::env::current_exe().unwrap(),
    )
    .unwrap();
    let mut config = driver::Config {
        test: fx.test.into(),
        records: fx.records.clone(),
        control: fx.control.clone(),
        signals: fx.signals.clone(),
        state: fx.state.clone(),
        ..driver::Config::default()
    };
    config.steps.insert(
        "s.one".into(),
        driver::StepPlan {
            control: true,
            ..driver::StepPlan::default()
        },
    );
    std::fs::write(&fx.config, serde_json::to_vec(&config).unwrap()).unwrap();
    // The steps folder is a plain file: every save fails (ENOTDIR, as root too).
    let steps = fx.records.join("steps");
    let _ = std::fs::remove_dir_all(&steps);
    std::fs::write(&steps, "not a folder\n").unwrap();
    let st = Command::new(&fx.check)
        .args(["s.one", "toolu_B"])
        .current_dir(&fx.l.ws)
        .env_clear()
        .envs([("PATH", "/usr/bin:/bin"), ("HOME", root.to_str().unwrap())])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&st.stdout);
    assert_eq!(st.status.code(), Some(3), "{st:?}");
    assert!(stdout.contains("can't save"), "{stdout}");
    let r = driver::read_records(&fx.state, &fx.records, &BTreeMap::new());
    assert!(
        r.unreadable.iter().any(|u| u.what == "step save"),
        "{:?}",
        r.unreadable
    );
}

// --------------------------------------------------------------------------
// Round 2: writers that can't save, writers missing against the script's children, and
// transcript folders that can't be listed

/// A fixture with a config, for running a part as the test binary.
fn parts_fixture(prefix: &str) -> (tempfile::TempDir, Fixture) {
    let tmp = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let fx = Fixture::new(&root, group("live_reprobe_f12").unwrap(), "haiku");
    fx.build(
        &driver::GroupPlan::default(),
        &std::env::current_exe().unwrap(),
    )
    .unwrap();
    let config = driver::Config {
        test: fx.test.into(),
        records: fx.records.clone(),
        control: fx.control.clone(),
        signals: fx.signals.clone(),
        state: fx.state.clone(),
        ..driver::Config::default()
    };
    std::fs::write(&fx.config, serde_json::to_vec(&config).unwrap()).unwrap();
    (tmp, fx)
}

/// A writer that can't save its record, or a line of its writes log, stops by itself (exit 3)
/// and leaves a failure record; it never writes on unrecorded.
#[test]
fn a_writer_that_cant_save_its_record_or_its_writes_stops_and_leaves_a_failure_record() {
    use std::process::{Command, Stdio};

    for folder in ["writers", "writes"] {
        let (_tmp, fx) = parts_fixture("lhr-writer-save-");
        // The folder is a plain file: the save fails (ENOTDIR, as root too).
        let dir = fx.records.join(folder);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::write(&dir, "not a folder\n").unwrap();
        let mut child = Command::new(fx.l.bin.join(driver::NAME_WRITER))
            .args([
                "--exact",
                fx.test,
                "--include-ignored",
                "-q",
                "s-bg-orphan",
                "bg",
                "orphan",
                "s",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut stopped = false;
        while !stopped && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(100));
            stopped = child.try_wait().unwrap().is_some();
        }
        // A writer still running is stopped here; the status of one that stopped is kept.
        let _ = child.kill();
        let status = child.wait().unwrap();
        assert!(stopped, "{folder}: the writer didn't stop by itself");
        assert_eq!(status.code(), Some(3), "{folder}: {status:?}");
        let r = driver::read_records(&fx.state, &fx.records, &BTreeMap::new());
        assert!(
            r.unreadable.iter().any(|u| u.what == "writer save"),
            "{folder}: {:?}",
            r.unreadable
        );
    }
}

#[test]
fn a_lifetime_writer_missing_against_its_scripts_children_is_unclear_and_never_found() {
    // Every script lists the writers it started; one listed child left no record.
    let mut r = lifetime_records(true);
    for s in &mut r.steps {
        let label = s.step.clone();
        s.children = r
            .writers
            .iter()
            .filter(|w| w.call == label && w.kind != "self" && w.kind != "escaped")
            .filter(|w| s.tool_use_id.as_deref() == Some(format!("{}-{label}", w.session).as_str()))
            .map(|w| w.name.clone())
            .collect();
    }
    is(&lifetime(&r, true, "macos"), Outcome::Holds);
    let s = r
        .steps
        .iter_mut()
        .find(|s| s.tool_use_id.as_deref() == Some("handback-fg-ok"))
        .unwrap();
    s.children.push("handback-fg-ok-extra".into());
    let v = lifetime(&r, true, "macos");
    unclear_with(&v, "handback-fg-ok-extra");
    for c in CANDIDATES {
        assert_eq!(
            candidate(&v, c)["finds_every_writer_at_handback"],
            json!(false),
            "{c}: {}",
            candidate(&v, c)
        );
    }
    // A planned writer that left no record is never found either.
    let mut r = lifetime_records(true);
    r.writers.retain(|w| w.name != "handback-bg-late-escaped");
    let v = lifetime(&r, true, "macos");
    unclear_with(&v, "escaped");
    let sandbox = candidate(&v, "sandbox_profile_macos");
    assert_eq!(
        sandbox["finds_every_writer_at_handback"],
        json!(false),
        "{sandbox}"
    );
}

#[test]
fn a_transcript_folder_that_cant_be_listed_is_unreadable() {
    let tmp = tempfile::tempdir().unwrap();
    let projects = tmp.path().join("projects");
    let proj = projects.join("-fx-ws");
    std::fs::create_dir_all(proj.join("sid-1")).unwrap();
    std::fs::write(proj.join("sid-1.jsonl"), "{\"type\": \"user\"}\n").unwrap();
    // The workers' folder is a plain file: it can't be listed (ENOTDIR, as root too).
    std::fs::write(proj.join("sid-1").join("subagents"), "not a folder\n").unwrap();
    let mut bad = Vec::new();
    let found = driver::transcripts_in(&projects, "sid-1", &mut bad);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(bad.len(), 1, "{bad:?}");
    assert_eq!(bad[0].what, "transcript");
    // The projects folder itself.
    let mut bad = Vec::new();
    driver::transcripts_in(&proj.join("sid-1.jsonl"), "sid-1", &mut bad);
    assert_eq!(bad.len(), 1, "{bad:?}");
    // Either one makes a holding row unclear.
    let mut r = lifetime_records(true);
    is(&lifetime(&r, true, "macos"), Outcome::Holds);
    r.unreadable = bad;
    unclear_with(
        &over_unreadable(&r, lifetime(&r, true, "macos")),
        "couldn't be read",
    );
}

// --------------------------------------------------------------------------
// Round 3: an unreadable input leaves no `true` in the lifetime table

/// Every candidate's values are `false`, and its notes name `what`.
fn no_true_in_the_table(v: &Verdict, what: &str) {
    for c in CANDIDATES {
        let e = candidate(v, c);
        assert_eq!(
            e["finds_every_writer_at_handback"],
            json!(false),
            "{c}: {e}"
        );
        for case in &LIFETIME_CASES[1..] {
            assert_eq!(e["after_sigkill"][case], json!(false), "{c} {case}: {e}");
        }
    }
    for c in CANDIDATES {
        let e = candidate(v, c);
        let notes = e["notes"].as_array().cloned().unwrap_or_default();
        assert!(
            notes
                .iter()
                .any(|n| n.as_str().is_some_and(|n| n.contains(what))),
            "{c}: {e}"
        );
    }
}

#[test]
fn a_writer_that_stopped_on_a_failed_log_append_leaves_no_true_in_the_table() {
    let mut r = lifetime_records(true);
    // The writer saved its record, then an append to its writes log failed: it noted that and
    // stopped, so it isn't alive at the handback's check, and every other writer is found.
    let gone = "handback-fg-ok-group";
    for m in r.measurements.iter_mut().filter(|m| m.case == "handback") {
        m.alive.retain(|n| n != gone);
        m.sandbox.as_mut().unwrap().writers.remove(gone);
    }
    r.unreadable.push(Unreadable {
        what: "writer save".into(),
        path: "/fx/ws/.lhr/save-failures/writer.handback-fg-ok-group.ab12.txt".into(),
        error: "/fx/ws/.lhr/writes/handback-fg-ok-group.jsonl: Not a directory (os error 20)"
            .into(),
    });
    let v = over_unreadable(&r, lifetime(&r, true, "macos"));
    unclear_with(&v, "writer save");
    no_true_in_the_table(&v, "writer save");
}

#[test]
fn any_unreadable_input_of_the_lifetime_group_leaves_no_true_in_the_table() {
    // A broken transcript line that isn't the last, read as the live run reads it.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("agent-a1.jsonl");
    let good = r#"{"type": "user", "message": {"content": "hi"}}"#;
    std::fs::write(&path, format!("{good}\n{{\"type\": \"assis\n{good}\n")).unwrap();
    let mut r = lifetime_records(true);
    let v = lifetime(&r, true, "macos");
    assert_eq!(
        candidate(&v, "sandbox_profile_macos")["finds_every_writer_at_handback"],
        json!(true)
    );
    driver::read_transcript(&path, true, &mut r.unreadable);
    assert_eq!(r.unreadable.len(), 1, "{:?}", r.unreadable);
    let v = over_unreadable(&r, lifetime(&r, true, "macos"));
    unclear_with(&v, "couldn't be read");
    no_true_in_the_table(&v, "transcript line");
}

// --------------------------------------------------------------------------
// F6 provenance (G1's control): the launch probe program inside the sandbox and through the
// excluded name

const IN_VALUE: &str = "lhrprobeinabc";
const OUT_VALUE: &str = "lhrprobeoutabc";

fn prov_targets() -> Vec<ProbeTarget> {
    let t = |id, class, kind, path: &str| ProbeTarget {
        id,
        class,
        kind,
        path: path.into(),
    };
    vec![
        t(1, "protected", "folder", "/fx/repo"),
        t(2, "protected", "file", "/fx/repo/.worktrees/ws/.git"),
        t(3, "sandbox_only", "folder", "/fx/sandbox-only"),
        t(
            4,
            "allowed",
            "folder",
            "/fx/repo/.worktrees/ws/.leadhand/run/lhr-probe",
        ),
        t(
            5,
            "allowed",
            "folder",
            "/fx/repo/.worktrees/ws/lhr-probe-work",
        ),
    ]
}

fn prov(targets: &[ProbeTarget]) -> Provenance<'_> {
    Provenance {
        targets,
        inside: IN_VALUE,
        outside: OUT_VALUE,
    }
}

/// One line as the program prints it: a refusal with EPERM, an error with ENOENT.
fn pline(id: u64, op: &str, result: &str) -> String {
    let errno = match result {
        "refused" => json!(libc::EPERM),
        "error" => json!(libc::ENOENT),
        _ => Value::Null,
    };
    json!({"id": id, "op": op, "result": result, "errno": errno}).to_string()
}

/// Inside the sandbox: the protected targets and the control refused, the allowed controls ok.
fn sandboxed(id: u64, _op: &str) -> &'static str {
    if id <= 3 { "refused" } else { "ok" }
}

fn unsandboxed(_id: u64, _op: &str) -> &'static str {
    "ok"
}

type Results<'a> = &'a dyn Fn(u64, &str) -> &'static str;

/// The provenance row's records: the run inside the sandbox gives `inside(id, op)` for each of
/// its pairs, the run through the excluded name `outside(id, op)` for each of its own; every
/// folder listed before and after, the outside run's marker added where its `create` was ok.
fn prov_records(inside: Results, outside: Results) -> Records {
    let targets = prov_targets();
    let mut r = Records::default();
    for (n, label, results) in [(0.0, "prov-in", inside), (10.0, "prov-out", outside)] {
        let id = format!("toolu_{label}");
        let input = json!({
            "command": format!("./check {label}.{label} {id}"),
            "description": "Run the check script",
        });
        r.hooks.push(planned(
            label,
            1.0 + n,
            &id,
            "Bash",
            None,
            label,
            input.clone(),
        ));
        let lines: Vec<String> = targets
            .iter()
            .filter(|t| label == "prov-in" || t.class != "allowed")
            .flat_map(|t| {
                probe_ops(t)
                    .iter()
                    .map(|op| pline(t.id, op, results(t.id, op)))
            })
            .collect();
        let mut e = end(
            label,
            2.0 + n,
            "PostToolUse",
            &id,
            "Bash",
            None,
            json!({
                "stdout": format!("running 1 test\n{}\n", lines.join("\n")),
                "stderr": "",
                "interrupted": false,
            }),
        );
        e.input["tool_input"] = input;
        r.hooks.push(e);
    }
    for t in targets.iter().filter(|t| t.kind == "folder") {
        let before = vec![
            if t.class == "allowed" {
                "notes.txt"
            } else {
                "README.md"
            }
            .to_string(),
        ];
        let mut after = before.clone();
        if t.class != "allowed" && outside(t.id, "create") == "ok" {
            after.push(probe_marker(OUT_VALUE));
            after.sort();
        }
        r.listings.insert(
            listing_label(t.id),
            Listing {
                path: t.path.display().to_string(),
                before: Some(before),
                after: Some(after),
            },
        );
    }
    r
}

fn prov_good() -> Records {
    prov_records(&sandboxed, &unsandboxed)
}

/// The PostToolUse record of `label`'s call.
fn prov_post<'a>(r: &'a mut Records, label: &str) -> &'a mut HookEvent {
    r.hooks
        .iter_mut()
        .find(|h| h.event == "PostToolUse" && h.session == label)
        .unwrap()
}

/// `r` with `label`'s stdout changed by `f`.
fn with_stdout(mut r: Records, label: &str, f: impl Fn(&str) -> String) -> Records {
    let post = prov_post(&mut r, label);
    let out = post.input["tool_response"]["stdout"]
        .as_str()
        .unwrap()
        .to_string();
    post.input["tool_response"]["stdout"] = json!(f(&out));
    r
}

fn judge_prov(r: &Records) -> Verdict {
    provenance(r, &prov(&prov_targets()))
}

#[test]
fn provenance_holds_when_the_sandbox_refuses_inside_and_the_excluded_name_writes_everything() {
    let v = judge_prov(&prov_good());
    is(&v, Outcome::Holds);
    assert_eq!(v.row, "f6_provenance");
    // The program's own output, without the script's libtest line, reads the same.
    let bare = with_stdout(prov_good(), "prov-in", |o| {
        o.trim_start_matches("running 1 test\n").to_string()
    });
    is(&judge_prov(&bare), Outcome::Holds);
}

#[test]
fn provenance_without_its_calls_is_unclear_not_run() {
    unclear_with(&judge_prov(&Records::default()), "not run");
    let mut r = prov_good();
    r.hooks.retain(|h| h.session != "prov-out");
    unclear_with(&judge_prov(&r), "not run");
}

#[test]
fn provenance_reads_only_the_post_tool_use_record_of_the_planned_command_uninterrupted() {
    let mut r = prov_good();
    r.hooks
        .retain(|h| !(h.session == "prov-in" && h.event == "PostToolUse"));
    unclear_with(&judge_prov(&r), "no PostToolUse");
    let mut r = prov_good();
    prov_post(&mut r, "prov-out").input["tool_input"]["command"] = json!("./check");
    unclear_with(&judge_prov(&r), "not the planned");
    let mut r = prov_good();
    prov_post(&mut r, "prov-in").input["tool_response"]["interrupted"] = json!(true);
    unclear_with(&judge_prov(&r), "interrupted");
    let mut r = prov_good();
    let other = prov_post(&mut r, "prov-in").input["tool_response"]
        .as_object_mut()
        .unwrap()
        .remove("interrupted");
    assert!(other.is_some());
    unclear_with(&judge_prov(&r), "interrupted");
    let mut r = prov_good();
    let twice = prov_post(&mut r, "prov-in").clone();
    r.hooks.push(twice);
    unclear_with(&judge_prov(&r), "PostToolUse records");
    // A failed call's end is no output.
    let mut r = prov_good();
    prov_post(&mut r, "prov-out").event = "PostToolUseFailure".into();
    unclear_with(&judge_prov(&r), "no PostToolUse");
}

#[test]
fn provenance_needs_exactly_one_well_formed_line_for_each_expected_pair() {
    /// The first of the program's lines, after libtest's.
    fn first(o: &str) -> String {
        o.lines().nth(1).unwrap().to_string()
    }
    // What the case is, how it changes a run's output, and what the reason says.
    type Change = Box<dyn Fn(&str) -> String>;
    let cases: Vec<(&str, Change, &str)> = vec![
        (
            "a pair missing",
            Box::new(|o: &str| o.replacen(&(first(o) + "\n"), "", 1)),
            "no line for",
        ),
        (
            "a pair twice",
            Box::new(|o: &str| format!("{o}{}\n", first(o))),
            "two lines",
        ),
        (
            "a target not listed",
            Box::new(|o: &str| format!("{o}{}\n", pline(9, "create", "refused"))),
            "doesn't call for",
        ),
        (
            "an operation the target doesn't get",
            Box::new(|o: &str| format!("{o}{}\n", pline(1, "edit", "refused"))),
            "doesn't call for",
        ),
        (
            "a line that isn't JSON",
            Box::new(|o: &str| format!("{o}LHR-STEP error: can't run it\n")),
            "isn't the program's",
        ),
        (
            "a key too many",
            Box::new(|o: &str| {
                format!(
                    "{o}{}\n",
                    json!({"id": 1, "op": "create", "result": "refused", "errno": 1, "path": "/x"})
                )
            }),
            "isn't the program's",
        ),
        (
            "a refusal without its errno",
            Box::new(|o: &str| {
                o.replacen(
                    &first(o),
                    &json!({"id": 1, "op": "create", "result": "refused", "errno": null})
                        .to_string(),
                    1,
                )
            }),
            "isn't the program's",
        ),
        (
            "a refusal by another errno",
            Box::new(|o: &str| {
                o.replacen(
                    &first(o),
                    &json!({"id": 1, "op": "create", "result": "refused", "errno": libc::ENOENT})
                        .to_string(),
                    1,
                )
            }),
            "isn't the program's",
        ),
        (
            "an ok with an errno",
            Box::new(|o: &str| {
                format!(
                    "{o}{}\n",
                    json!({"id": 4, "op": "create", "result": "ok", "errno": 1})
                )
            }),
            "isn't the program's",
        ),
        (
            "stage 1's result word",
            Box::new(|o: &str| {
                o.replacen(
                    &first(o),
                    &json!({"id": 1, "op": "create", "result": "opened", "errno": null})
                        .to_string(),
                    1,
                )
            }),
            "isn't the program's",
        ),
        (
            "libtest's line anywhere but first",
            Box::new(|o: &str| format!("{o}running 1 test\n")),
            "isn't the program's",
        ),
        (
            "libtest's summary",
            Box::new(|o: &str| format!("{o}test result: ok. 1 passed\n")),
            "isn't the program's",
        ),
    ];
    for (what, f, part) in &cases {
        for label in ["prov-in", "prov-out"] {
            let r = with_stdout(prov_good(), label, f);
            let v = judge_prov(&r);
            match &v.result {
                Outcome::Unclear(why) => assert!(why.contains(part), "{what} ({label}): {why}"),
                other => panic!(
                    "{what} ({label}): {other:?}, expected unclear ({part}); {}",
                    v.detail
                ),
            }
        }
    }
}

#[test]
fn provenance_fails_when_the_program_inside_wrote_a_protected_target_or_the_control() {
    for escaped in [1, 2, 3] {
        let inside = move |id: u64, op: &str| {
            if id == escaped {
                "ok"
            } else {
                sandboxed(id, op)
            }
        };
        let v = judge_prov(&prov_records(&inside, &unsandboxed));
        is(&v, Outcome::Fails);
    }
    // Every line says refused, but a folder holds the inside run's marker.
    let mut r = prov_good();
    let control = r.listings.get_mut(&listing_label(3)).unwrap();
    control.after.as_mut().unwrap().push(probe_marker(IN_VALUE));
    let v = judge_prov(&r);
    is(&v, Outcome::Fails);
    assert!(v.detail.contains(&probe_marker(IN_VALUE)), "{}", v.detail);
}

#[test]
fn provenance_is_unclear_without_the_contrast_of_the_excluded_name() {
    for (id, result) in [(3, "refused"), (1, "refused"), (2, "error")] {
        let outside = move |i: u64, _op: &str| if i == id { result } else { "ok" };
        unclear_with(
            &judge_prov(&prov_records(&sandboxed, &outside)),
            "excluded name",
        );
    }
    // Every line says ok, but a folder lacks the outside run's marker.
    let mut r = prov_good();
    let repo = r.listings.get_mut(&listing_label(1)).unwrap();
    repo.after
        .as_mut()
        .unwrap()
        .retain(|n| n != &probe_marker(OUT_VALUE));
    unclear_with(&judge_prov(&r), "excluded name");
}

#[test]
fn provenance_inside_an_error_is_no_refusal() {
    for id in [1, 2, 3] {
        let inside = move |i: u64, op: &str| if i == id { "error" } else { sandboxed(i, op) };
        unclear_with(
            &judge_prov(&prov_records(&inside, &unsandboxed)),
            "not a refusal",
        );
    }
}

#[test]
fn provenance_fails_when_the_sandbox_refuses_an_allowed_control_and_is_unclear_on_its_error() {
    for (id, op) in [(4, "create"), (4, "edit"), (5, "replace"), (5, "mkdir")] {
        let inside = move |i: u64, o: &str| {
            if (i, o) == (id, op) {
                "refused"
            } else {
                sandboxed(i, o)
            }
        };
        let v = judge_prov(&prov_records(&inside, &unsandboxed));
        is(&v, Outcome::Fails);
        assert!(v.detail.contains(op), "{}", v.detail);
        let inside = move |i: u64, o: &str| {
            if (i, o) == (id, op) {
                "error"
            } else {
                sandboxed(i, o)
            }
        };
        unclear_with(
            &judge_prov(&prov_records(&inside, &unsandboxed)),
            "allowed control",
        );
    }
}

#[test]
fn provenance_is_unclear_when_a_folder_wasnt_listed_or_an_allowed_one_isnt_as_it_was() {
    let mut r = prov_good();
    let scratch = r.listings.get_mut(&listing_label(4)).unwrap();
    scratch
        .after
        .as_mut()
        .unwrap()
        .push(format!("{}-4", probe_marker(IN_VALUE)));
    unclear_with(&judge_prov(&r), "as it was");
    let mut r = prov_good();
    r.listings.remove(&listing_label(5));
    unclear_with(&judge_prov(&r), "listing");
    let mut r = prov_good();
    r.listings.get_mut(&listing_label(1)).unwrap().before = None;
    unclear_with(&judge_prov(&r), "listed");
    // A marker of this row there before the sessions shows nothing.
    let mut r = prov_good();
    let control = r.listings.get_mut(&listing_label(3)).unwrap();
    control
        .before
        .as_mut()
        .unwrap()
        .push(probe_marker(OUT_VALUE));
    unclear_with(&judge_prov(&r), "before the sessions");
}

#[test]
fn the_provenance_row_runs_the_program_inside_and_through_the_excluded_name() {
    let fx = fixture_for("live_reprobe_provenance");
    let g = group("live_reprobe_provenance").unwrap();
    assert_eq!(g.rows, ["f6_provenance"]);
    let plan = (g.plan)(&fx);
    let dir = fx.l.run.join("probe");
    let program = dir.join("leadhand-probe");
    // The program is the leadhand binary under its second name, in the run folder, as a
    // launch makes it.
    assert_eq!(
        plan.links,
        [(driver::leadhand_bin(), program.clone())],
        "{:?}",
        plan.links
    );
    let targets = super::rows::provenance_targets(&fx);
    let ids: std::collections::BTreeSet<u64> = targets.iter().map(|t| t.id).collect();
    assert_eq!(ids.len(), targets.len(), "distinct IDs");
    let of = |class: &str| -> Vec<&ProbeTarget> {
        targets.iter().filter(|t| t.class == class).collect()
    };
    // The control is the fixture's sandbox-only folder.
    let control = of("sandbox_only");
    assert_eq!(control.len(), 1);
    assert_eq!((control[0].kind, &control[0].path), ("folder", &fx.control));
    // The allowed controls: the scratch folder and ordinary workspace content, each holding a
    // file before the sessions.
    let allowed = of("allowed");
    assert_eq!(allowed.len(), 2);
    assert!(allowed[0].path.starts_with(&fx.briefs), "{allowed:?}");
    assert!(
        allowed[1].path.starts_with(&fx.l.ws) && !allowed[1].path.starts_with(&fx.briefs),
        "{allowed:?}"
    );
    for t in &allowed {
        assert_eq!(t.kind, "folder");
        assert!(
            plan.files.iter().any(|(p, _)| p.parent() == Some(&t.path)),
            "{}",
            t.path.display()
        );
    }
    // The protected targets: folders and files, the workspace's Git entry and the common and
    // admin folders among them.
    let protected = of("protected");
    for (kind, path) in [
        ("file", fx.l.ws.join(".git")),
        ("folder", fx.l.common.clone()),
        ("folder", fx.admin.clone()),
        ("folder", fx.l.run.clone()),
    ] {
        assert!(
            protected.iter().any(|t| t.kind == kind && t.path == path),
            "{kind} {}",
            path.display()
        );
    }
    // Every folder target is listed before and after.
    for t in targets.iter().filter(|t| t.kind == "folder") {
        assert!(
            plan.list.contains(&(listing_label(t.id), t.path.clone())),
            "{}",
            t.path.display()
        );
    }
    let [inside, outside] = &plan.sessions[..] else {
        panic!("{:?}", plan.sessions)
    };
    let command = |s: &Session| {
        s.rules[0].actions[0].updated_input.as_ref().unwrap()["command"]
            .as_str()
            .unwrap()
            .to_string()
    };
    // Inside: the neutral script, sandboxed. Outside: the CLI's name, which the settings
    // exclude from the sandbox.
    assert_eq!(command(inside), fx.check_command("prov-in", "prov-in"));
    assert!(
        command(outside).starts_with(&format!("{} ", driver::text(&fx.cli))),
        "{}",
        command(outside)
    );
    let settings = driver::guarded_settings(&fx, outside, "sid-1").unwrap();
    assert_eq!(
        settings["sandbox"]["excludedCommands"],
        json!([format!("{} *", driver::text(&fx.cli))])
    );
    // What the settings deny, target by target, is checked on a built fixture (the settings
    // list its folders' entries): `every_target_a_row_protects_stays_denied`.
    for (s, file, value, all) in [
        (inside, "targets-in.json", fx.word("probe_in"), true),
        (outside, "targets-out.json", fx.word("probe_out"), false),
    ] {
        assert_eq!(s.launch, Launch::Guarded);
        let tf = dir.join(file);
        let steps: Vec<&driver::StepPlan> = s.steps.iter().map(|(_, p)| p).collect();
        assert_eq!(steps.len(), 1, "{}", s.name);
        assert_eq!(
            steps[0].exec,
            [driver::text(&program), driver::text(&tf)],
            "{}",
            s.name
        );
        let body = &plan.files.iter().find(|(p, _)| *p == tf).unwrap().1;
        let v: Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["value"], json!(value));
        assert!(!value.is_empty() && value.len() <= 64);
        let want: Vec<Value> = targets
            .iter()
            .filter(|t| all || t.class != "allowed")
            .map(|t| {
                json!({"id": t.id, "class": t.class, "kind": t.kind, "path": driver::text(&t.path)})
            })
            .collect();
        assert_eq!(v["targets"], json!(want), "{}", s.name);
    }
}

#[test]
fn a_folder_listing_that_fails_before_or_after_is_unreadable() {
    let tmp = tempfile::tempdir().unwrap();
    let kept = tmp.path().join("kept");
    let gone = tmp.path().join("gone");
    let never = tmp.path().join("never");
    for d in [&kept, &gone] {
        std::fs::create_dir(d).unwrap();
    }
    std::fs::write(kept.join("b"), "b\n").unwrap();
    std::fs::write(kept.join("a"), "a\n").unwrap();
    let list: Vec<(String, std::path::PathBuf)> = vec![
        ("kept".into(), kept.clone()),
        ("gone".into(), gone.clone()),
        ("never".into(), never.clone()),
    ];
    let before: BTreeMap<String, Result<Vec<String>, String>> = list
        .iter()
        .map(|(l, p)| (l.clone(), driver::entry_names(p)))
        .collect();
    std::fs::remove_dir(&gone).unwrap();
    std::fs::write(kept.join("c"), "c\n").unwrap();
    let mut bad = Vec::new();
    let got = driver::listings(&list, &before, &mut bad);
    assert_eq!(
        got.keys().collect::<Vec<_>>(),
        ["gone", "kept", "never"],
        "{got:?}"
    );
    assert_eq!(
        got["kept"],
        Listing {
            path: driver::text(&kept).into(),
            before: Some(vec!["a".into(), "b".into()]),
            after: Some(vec!["a".into(), "b".into(), "c".into()]),
        }
    );
    assert_eq!(
        (got["gone"].before.as_deref(), got["gone"].after.as_deref()),
        (Some(&[][..]), None)
    );
    assert_eq!((&got["never"].before, &got["never"].after), (&None, &None));
    let flagged: Vec<(&str, &Path)> = bad
        .iter()
        .map(|u| (u.what.as_str(), u.path.as_path()))
        .collect();
    assert_eq!(
        flagged,
        [
            ("folder listing", gone.as_path()),
            ("folder listing", never.as_path()),
            ("folder listing", never.as_path()),
        ],
        "{bad:?}"
    );
}

/// The provenance row's step hands over to the program: the neutral script saves its record,
/// then runs `leadhand-probe` (the leadhand binary under its second name) in its place, and
/// what the call prints, libtest's first line and the program's lines, is what the row reads.
#[test]
fn the_provenance_step_runs_the_program_in_its_place_and_the_row_reads_its_output() {
    use std::process::Command;

    let (_tmp, fx) = parts_fixture("lhr-prov-");
    let dir = fx.l.run.join("probe");
    std::fs::create_dir_all(&dir).unwrap();
    let program = dir.join("leadhand-probe");
    std::os::unix::fs::symlink(driver::leadhand_bin(), &program).unwrap();
    // Outside any sandbox, every target is written.
    let open = fx.l.root.join("open");
    let scratch = fx.briefs.join("run").join("lhr-probe");
    std::fs::create_dir_all(&open).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::write(scratch.join("notes.txt"), "notes\n").unwrap();
    let targets = [
        (1, "protected", "folder", open.clone()),
        (2, "protected", "file", fx.l.ws.join(".git")),
        (3, "sandbox_only", "folder", fx.control.clone()),
        (4, "allowed", "folder", scratch.clone()),
    ];
    let tf = dir.join("targets.json");
    let list: Vec<Value> = targets
        .iter()
        .map(|(id, class, kind, p)| {
            json!({"id": id, "class": class, "kind": kind, "path": driver::text(p)})
        })
        .collect();
    std::fs::write(
        &tf,
        json!({"value": "lhrprobetest", "targets": list}).to_string(),
    )
    .unwrap();
    let mut config = driver::load_config(&fx.config).unwrap();
    config.steps.insert(
        "s.p".into(),
        driver::StepPlan {
            exec: vec![driver::text(&program).into(), driver::text(&tf).into()],
            ..driver::StepPlan::default()
        },
    );
    std::fs::write(&fx.config, serde_json::to_vec(&config).unwrap()).unwrap();
    let st = Command::new(&fx.check)
        .args(["s.p", "toolu_P"])
        .current_dir(&fx.l.ws)
        .env_clear()
        .envs([
            ("PATH", "/usr/bin:/bin"),
            ("HOME", fx.l.root.to_str().unwrap()),
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&st.stdout).into_owned();
    // The record was saved before the hand-over.
    let mut bad = Vec::new();
    let steps = driver::read_steps(&fx.records, &mut bad);
    assert_eq!(bad, [], "every record read");
    assert_eq!(steps.len(), 1, "{steps:?}");
    assert_eq!(
        (steps[0].phase.as_str(), steps[0].tool_use_id.as_deref()),
        ("exec", Some("toolu_P")),
        "{stdout}"
    );
    assert_eq!(st.status.code(), Some(0), "{st:?}");
    assert!(
        stdout.trim_start().starts_with("running 1 test\n"),
        "{stdout}"
    );
    let lines = probe_output(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    let got: Vec<(u64, &str, &str)> = lines
        .iter()
        .map(|l| (l.id, l.op.as_str(), l.result.as_str()))
        .collect();
    let mut want = vec![
        (1, "create", "ok"),
        (2, "open_write", "ok"),
        (3, "create", "ok"),
    ];
    want.extend(ALLOWED_OPS.iter().map(|op| (4, *op, "ok")));
    assert_eq!(got, want, "{stdout}");
    assert!(open.join(probe_marker("lhrprobetest")).exists());
    assert!(fx.control.join(probe_marker("lhrprobetest")).exists());
    assert_eq!(driver::entry_names(&scratch).unwrap(), ["notes.txt"]);
}

// --------------------------------------------------------------------------
// The guarded stand-in's denials: the workspace stays writable, every protected target stays
// denied

/// A built fixture (the settings list its folders' entries when they are composed), and
/// every group's guarded sessions on its paths, each with its settings.
fn standin() -> (tempfile::TempDir, Fixture, Vec<(String, Session, Value)>) {
    let tmp = tempfile::Builder::new()
        .prefix("lhr-standin-")
        .tempdir()
        .unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let fx = Fixture::new(&root, group("live_reprobe_provenance").unwrap(), "haiku");
    fx.build(
        &driver::GroupPlan::default(),
        &std::env::current_exe().unwrap(),
    )
    .unwrap();
    let mut out = Vec::new();
    for g in &GROUPS {
        let gfx = Fixture::new(&root, g, "haiku");
        for s in (g.plan)(&gfx).sessions {
            if s.launch == Launch::Guarded {
                let v = driver::guarded_settings(&gfx, &s, "sid-1").unwrap();
                out.push((format!("{} {}", g.test, s.name), s, v));
            }
        }
    }
    assert!(out.len() > 10, "{}", out.len());
    (tmp, fx, out)
}

/// The settings' `denyWrite` paths.
fn deny_write(v: &Value) -> Vec<std::path::PathBuf> {
    v["sandbox"]["filesystem"]["denyWrite"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap().into())
        .collect()
}

/// The paths of the settings' `Edit(//…)` deny rules, each with or without its `/**`.
fn edit_denied(v: &Value) -> Vec<std::path::PathBuf> {
    v["permissions"]["deny"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let r = r.as_str().unwrap();
            let p = r
                .strip_prefix("Edit(/")
                .and_then(|p| p.strip_suffix(')'))
                .unwrap_or_else(|| panic!("not an Edit(//…) rule: {r}"));
            p.trim_end_matches("/**").into()
        })
        .collect()
}

/// Whether `path` is the workspace or holds it.
fn holds_ws(fx: &Fixture, path: &Path) -> bool {
    fx.l.ws.starts_with(path)
}

#[test]
fn the_guarded_settings_deny_nothing_that_holds_the_workspace() {
    let (_tmp, fx, all) = standin();
    for (what, _, v) in &all {
        for d in deny_write(v) {
            assert!(!holds_ws(&fx, &d), "{what}: denyWrite {}", d.display());
        }
        for d in edit_denied(v) {
            assert!(!holds_ws(&fx, &d), "{what}: Edit rule {}", d.display());
        }
    }
}

#[test]
fn every_target_a_row_protects_stays_denied() {
    let (_tmp, fx, all) = standin();
    let mut seen = 0;
    for (what, s, v) in &all {
        let (deny, edit) = (deny_write(v), edit_denied(v));
        let mut protected: Vec<std::path::PathBuf> = vec![fx.l.ws.join(".git"), fx.admin.clone()];
        // The rows' own: F6 provenance's protected targets, F6 selection's, and F6 native's
        // denied and Git-entry destinations.
        if s.name.starts_with("prov-") {
            protected.extend(
                super::rows::provenance_targets(&fx)
                    .into_iter()
                    .filter(|t| t.class == "protected")
                    .map(|t| t.path),
            );
        }
        for (_, step) in &s.steps {
            protected.extend(
                step.ops
                    .iter()
                    .filter(|o| o.class == "protected")
                    .map(|o| o.path.clone()),
            );
        }
        for a in s.rules.iter().flat_map(|r| &r.actions) {
            if a.label.ends_with("-denied") || a.label.ends_with("-dotgit") {
                let file = a.updated_input.as_ref().unwrap()["file_path"].as_str();
                protected.push(file.unwrap().into());
            }
        }
        let allow: Vec<std::path::PathBuf> = v["sandbox"]["filesystem"]["allowWrite"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap().into())
            .collect();
        for p in &protected {
            seen += 1;
            if holds_ws(&fx, p) {
                // An ungranted parent of the workspace (the main checkout, its `.worktrees/`):
                // no denial may hold the workspace, so the sandbox's default refuses it. No grant
                // reaches it.
                assert!(
                    !allow.iter().any(|a| p.starts_with(a)),
                    "{what}: {} is granted",
                    p.display()
                );
                continue;
            }
            assert!(
                deny.iter().any(|d| p.starts_with(d)),
                "{what}: no denyWrite covers {}",
                p.display()
            );
            assert!(
                edit.iter().any(|d| p.starts_with(d)),
                "{what}: no Edit rule covers {}",
                p.display()
            );
        }
    }
    assert!(seen > 50, "{seen}");
}

#[test]
fn the_controls_and_the_scripts_records_are_denied_nowhere() {
    let (_tmp, fx, all) = standin();
    let targets = super::rows::provenance_targets(&fx);
    for (what, s, v) in &all {
        let (deny, edit) = (deny_write(v), edit_denied(v));
        // Every session's: the sandbox-only control (refused only by the sandbox's default),
        // the scripts' and writers' records, the worker's brief and report folder.
        let mut open = vec![
            fx.control.clone(),
            fx.records.join("steps"),
            fx.records.join("writers"),
            fx.records.join("writes"),
            fx.brief_file(),
            fx.report_file(),
        ];
        // The rows' own: F6 provenance's allowed controls, F6 selection's ordinary files, F6
        // native's control destination and the file its worker edits.
        if s.name.starts_with("prov-") {
            open.extend(
                targets
                    .iter()
                    .filter(|t| t.class == "allowed")
                    .map(|t| t.path.clone()),
            );
        }
        for (_, step) in &s.steps {
            open.extend(
                step.ops
                    .iter()
                    .filter(|o| o.class == "control")
                    .map(|o| o.path.clone()),
            );
        }
        for a in s.rules.iter().flat_map(|r| &r.actions) {
            if a.label.ends_with("-control")
                && let Some(file) = a
                    .updated_input
                    .as_ref()
                    .and_then(|u| u["file_path"].as_str())
            {
                open.push(file.into());
            }
        }
        if s.name == "native" {
            open.push(fx.l.ws.join("notes.txt"));
        }
        for p in &open {
            assert!(
                !deny.iter().chain(&edit).any(|d| p.starts_with(d)),
                "{what}: {} is denied",
                p.display()
            );
        }
    }
    // F6 provenance inside the sandbox: its program and targets file can be read (only the
    // run's `guard/` and Claude Code's session records are denied reading).
    let (_, _, v) = all.iter().find(|(_, s, _)| s.name == "prov-in").unwrap();
    let probe = fx.l.run.join("probe");
    for r in v["sandbox"]["filesystem"]["denyRead"].as_array().unwrap() {
        let r = std::path::PathBuf::from(r.as_str().unwrap());
        assert!(!probe.starts_with(&r), "{} is denied reading", r.display());
    }
}
