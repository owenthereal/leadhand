//! A worker's transcript, read for the Bash calls one dispatch made and how each ended
//! (design E2, "The census"): what `account` compares the census with, to find a call whose
//! record was lost.
//!
//! Claude Code keeps one transcript for a worker, however often it is resumed
//! (`docs/compatibility.md`, "Worker lifecycle"), so a dispatch's calls are those of the span
//! its prompt opened: from the prompt of the supervisor's that holds the dispatch's opener
//! (its brief's path) to the supervisor's next prompt that opens another dispatch
//! (`opens_a_dispatch`), or the end. The span is there only to keep an earlier or a later
//! dispatch's calls out: a message of the supervisor's that opens no dispatch, or that names
//! the opener again, is inside it, and so are the calls after it. The supervisor's prompts
//! are the one that started the worker and each message it sent since (`supervisors`).
//!
//! The reader takes the transcript whole or not at all: a missing file, a line that isn't a
//! JSON object, an end with no newline, a tool call named twice or a result with no call is an
//! error that names the file, never a shorter list of calls. Only a worker's own lines are
//! read (`assistant` for a call, `user` for a prompt or a result): Claude Code's records of
//! its requests repeat a call's block, and are no second call.

use std::collections::HashMap;
use std::path::Path;

use serde_json::Value;

use crate::error::{Error, Result};

/// A Bash call of the span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptCall {
    pub tool_use_id: String,
    /// The command, as the worker gave it. Empty for a call of another tool (`calls`).
    pub command: String,
    pub end: CallEnd,
}

/// How the transcript shows a call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallEnd {
    /// It has a result: the call ran, or was refused by something other than a deny rule.
    Result,
    /// A deny rule of the permission settings refused it (its result's line, which holds no
    /// other result, has a `permissionDecision` that is a `reject` with `reasonType` `rule`):
    /// it never ran, and no hook saw it.
    Denied,
    /// The transcript shows no result for it, as when the session ends while the call runs:
    /// it may have run.
    NoResult,
}

/// A call of the span, of any tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Call {
    /// The tool's name.
    pub(crate) tool: String,
    pub(crate) call: TranscriptCall,
}

/// The Bash calls of the span `opener` opened in the transcript `path`, in the order made.
pub fn bash_calls(path: &Path, opener: &str) -> Result<Vec<TranscriptCall>> {
    let all = calls(path, opener)?;
    Ok(all
        .into_iter()
        .filter(|c| c.tool == BASH)
        .map(|c| c.call)
        .collect())
}

const BASH: &str = "Bash";

/// Every tool call of the span `opener` opened in the transcript `path`, in the order made.
pub(crate) fn calls(path: &Path, opener: &str) -> Result<Vec<Call>> {
    let bad = |why: String| Error::msg(format!("transcript {}: {why}", path.display()));
    let bytes = std::fs::read(path).map_err(|e| Error::io(path, e))?;
    if opener.is_empty() {
        return Err(bad(
            "no brief path to find the dispatch's prompt by".to_string()
        ));
    }
    if bytes.last().is_some_and(|&b| b != b'\n') {
        return Err(bad("its last line is cut short".to_string()));
    }
    // Every call of the transcript, in order, with whether it is the span's; and where each
    // is, by ID.
    let mut all: Vec<(Call, bool)> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut ended: Vec<bool> = Vec::new();
    // Whether the worker's first prompt has been seen, a prompt held the opener, and the
    // line being read is in the span.
    let mut started = false;
    let mut opened = false;
    let mut in_span = false;
    for (n, text) in bytes.split_inclusive(|&b| b == b'\n').enumerate() {
        let at = n + 1;
        let line: Value = serde_json::from_slice(text)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| bad(format!("line {at} is not a JSON object")))?;
        let content = &line["message"]["content"];
        match line["type"].as_str() {
            Some("assistant") => {
                for block in blocks(content) {
                    if block["type"] != "tool_use" {
                        continue;
                    }
                    let text_of = |key: &str| block[key].as_str().filter(|v| !v.is_empty());
                    let (Some(id), Some(tool)) = (text_of("id"), text_of("name")) else {
                        return Err(bad(format!("line {at} has a tool call with no ID or name")));
                    };
                    let command = match (tool, block["input"]["command"].as_str()) {
                        (BASH, None) => {
                            return Err(bad(format!(
                                "line {at} has the Bash call {id} with no command"
                            )));
                        }
                        (BASH, Some(command)) => command.to_string(),
                        _ => String::new(),
                    };
                    if by_id.insert(id.to_string(), all.len()).is_some() {
                        return Err(bad(format!("line {at} names the tool call {id} again")));
                    }
                    let call = TranscriptCall {
                        tool_use_id: id.to_string(),
                        command,
                        end: CallEnd::NoResult,
                    };
                    let tool = tool.to_string();
                    all.push((Call { tool, call }, in_span));
                    ended.push(false);
                }
            }
            Some("user") => {
                if let Some(prompt) = content.as_str() {
                    if supervisors(&line, started) {
                        started = true;
                        if prompt.contains(opener) {
                            in_span = true;
                            opened = true;
                        } else if opens_a_dispatch(prompt) {
                            in_span = false;
                        }
                    }
                    continue;
                }
                let results = || {
                    blocks(content)
                        .iter()
                        .filter(|b| b["type"] == "tool_result")
                };
                // The line's decision is one call's only when the line holds one result.
                let denied = results().count() == 1 && denied_by_rule(&line["permissionDecision"]);
                for block in results() {
                    let Some(id) = block["tool_use_id"].as_str() else {
                        return Err(bad(format!("line {at} has a result that names no call")));
                    };
                    let Some(&i) = by_id.get(id) else {
                        return Err(bad(format!(
                            "line {at} has a result for {id}, a call it doesn't show"
                        )));
                    };
                    if std::mem::replace(&mut ended[i], true) {
                        return Err(bad(format!("line {at} has a second result for {id}")));
                    }
                    all[i].0.call.end = if denied {
                        CallEnd::Denied
                    } else {
                        CallEnd::Result
                    };
                }
            }
            _ => {}
        }
    }
    if !opened {
        return Err(bad(format!("no prompt of the supervisor's names {opener}")));
    }
    Ok(all
        .into_iter()
        .filter_map(|(call, mine)| mine.then_some(call))
        .collect())
}

/// The blocks of a message's `content`, when it is a list.
fn blocks(content: &Value) -> &[Value] {
    content.as_array().map_or(&[], Vec::as_slice)
}

/// Whether a `user` line whose content is text is a prompt of the supervisor's: a message it
/// sent the worker, which says where it came from (`origin`), or the prompt that started the
/// worker, the first such line (`started`: one was seen) that is no note of Claude Code's
/// (`isMeta`) and no summary a compaction left (`isCompactSummary`). Any other text line
/// neither opens nor ends a span: a span that runs on too far holds more calls to account
/// for, never fewer.
fn supervisors(line: &Value, started: bool) -> bool {
    line["origin"]["kind"] == "coordinator"
        || !started && line["isMeta"] != true && line["isCompactSummary"] != true
}

/// Whether a prompt of the supervisor's opens a dispatch: it holds the message the engine
/// composes for a Claude worker (`briefs_write::dispatch_message`), which the run skill
/// passes on as it is and which always starts with a `Brief: ` line and then a
/// `Report file: ` line. Claude Code may put lines of its own around a message sent to a
/// running worker, so the two are looked for anywhere in the prompt, one right after the
/// other. Anything else the supervisor says opens none: a wider test would end a span early
/// and drop calls from it. (The Codex proxy's message, one command line, is not looked for:
/// the proxy is never resumed, so its transcript holds one dispatch.)
fn opens_a_dispatch(prompt: &str) -> bool {
    let mut lines = prompt.lines().peekable();
    while let Some(line) = lines.next() {
        if line.starts_with("Brief: ")
            && lines.peek().is_some_and(|l| l.starts_with("Report file: "))
        {
            return true;
        }
    }
    false
}

/// Whether a result line's `permissionDecision` says a deny rule refused the call.
fn denied_by_rule(decision: &Value) -> bool {
    decision["decision"] == "reject" && decision["reasonType"] == "rule"
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;

    use serde_json::{Value, json};

    use super::*;
    use crate::wire::PyStr;

    /// A worker's transcript saved under `tests/fixtures/quiesce/`: what Claude Code wrote,
    /// cut down to the lines these tests read, with every ID, time and path replaced by a
    /// made-up one of the same shape, and every other text by `<placeholder>` but the prompts,
    /// the tool names, a Bash call's command and result, and each result's
    /// `permissionDecision`.
    /// - `worker-handback`: a guarded worker that ran four Bash calls (one that failed, two in
    ///   the background) and handed back (2.1.346, the lifetime re-probe).
    /// - `worker-killed`: the same worker's steps in a session killed during a foreground
    ///   call (2.1.346).
    /// - `worker-rule-denied`: a worker whose Edit and Write calls met a deny rule (2.1.346,
    ///   the native-tools re-probe). It made no Bash call.
    /// - `worker-resumed`: a worker of a leadhand run, resumed for a fix round (2.1.329, an
    ///   end-to-end run): an implement dispatch's calls, then the fix dispatch's. Its Bash
    ///   commands and results are placeholders.
    pub(crate) fn saved(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/quiesce")
            .join(format!("{name}.jsonl"))
    }

    const TEMP: &str = "/private/var/folders/xy/0123456789abcdefghijklmnopqrst/T";

    /// The brief path in the opening prompt of `worker-handback` and `worker-killed`.
    pub(crate) fn handback_brief() -> String {
        format!("{TEMP}/lhr-lifetime_guarded-Eeeee5/repo/.worktrees/ws/.leadhand/brief.md")
    }

    pub(crate) fn denied_brief() -> String {
        format!("{TEMP}/lhr-native_tools-Eeeee5/repo/.worktrees/ws/.leadhand/brief.md")
    }

    /// The brief path of `worker-resumed`'s dispatch `id`.
    pub(crate) fn resumed_brief(id: &str) -> String {
        let ws = "lh e2e Aaaaa1/fixture repo/.worktrees/2026-11-20-calc-e2e";
        format!("{TEMP}/{ws}/.leadhand/1/{id}/brief.md")
    }

    fn lines_of(name: &str) -> Vec<String> {
        let text = std::fs::read_to_string(saved(name)).unwrap();
        text.lines().map(str::to_string).collect()
    }

    /// A transcript built here from `lines`, each ended by a newline, and then `tail`.
    pub(crate) fn built(lines: &[String], tail: &str) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("agent-a0000000000000001.jsonl");
        let mut text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        text.push_str(tail);
        std::fs::write(&path, text).unwrap();
        (tmp, path)
    }

    /// Built: the lines of `worker-rule-denied` with the Edit a deny rule refused made a Bash
    /// call, its result line as saved. No saved transcript has a Bash call a rule refused.
    pub(crate) fn denied_bash_lines() -> Vec<String> {
        lines_of("worker-rule-denied")
            .iter()
            .map(|l| {
                let mut line: Value = serde_json::from_str(l).unwrap();
                if let Some(block) = line.pointer_mut("/message/content/0")
                    && block["type"] == "tool_use"
                    && block["id"] == "toolu_fixture_2"
                {
                    block["name"] = json!("Bash");
                    block["input"] = json!({"command": "./check", "description": "x"});
                }
                line.to_string()
            })
            .collect()
    }

    /// Built: `lines` with the `permissionDecision` of the call `id`'s result line made
    /// `decision`.
    pub(crate) fn with_decision(lines: &[String], id: &str, decision: &Value) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                let mut line: Value = serde_json::from_str(l).unwrap();
                if line.pointer("/message/content/0/tool_use_id") == Some(&json!(id)) {
                    line["permissionDecision"] = decision.clone();
                }
                line.to_string()
            })
            .collect()
    }

    /// Built: the line of a message the supervisor sent a running worker, with the lines
    /// Claude Code 2.1.329 put before and after one (`worker-resumed`'s resume prompt).
    pub(crate) fn sent(text: &str) -> String {
        let content = format!(
            "The coordinator sent a message while you were working:\n{text}\n\n\
             Address this before completing your current task."
        );
        json!({
            "type": "user", "isMeta": true, "origin": {"kind": "coordinator"},
            "message": {"role": "user", "content": content},
        })
        .to_string()
    }

    /// The message the engine composes for a Claude worker's dispatch whose brief is `brief`
    /// (`briefs_write::dispatch_message`), its report beside it.
    fn engine_message(brief: &str) -> String {
        let report = brief.replace("brief.md", "report.md");
        let message = crate::briefs_write::dispatch_message(
            "leadhand:implementer",
            &PyStr::from(brief),
            &PyStr::from(report.as_str()),
            None,
        );
        message.unwrap().lossy().into_owned()
    }

    fn ends(calls: &[TranscriptCall]) -> Vec<(&str, CallEnd)> {
        calls
            .iter()
            .map(|c| (c.tool_use_id.as_str(), c.end))
            .collect()
    }

    fn all_ends(calls: &[Call]) -> Vec<(&str, &str, CallEnd)> {
        calls
            .iter()
            .map(|c| (c.tool.as_str(), c.call.tool_use_id.as_str(), c.call.end))
            .collect()
    }

    #[test]
    fn a_saved_transcripts_bash_calls_each_have_a_result() {
        let got = bash_calls(&saved("worker-handback"), &handback_brief()).unwrap();
        // One that ran to its end, one that failed (`Exit code 1`), and two that were started
        // in the background: each has a result. The request record that repeats the first
        // call's block is no second call, and the reminder after the prompt ends no span.
        let want = [
            ("toolu_fixture_2", CallEnd::Result),
            ("toolu_fixture_3", CallEnd::Result),
            ("toolu_fixture_4", CallEnd::Result),
            ("toolu_fixture_5", CallEnd::Result),
        ];
        assert_eq!(ends(&got), want);
        assert!(got.iter().all(|c| c.command == "./check"), "{got:?}");
        // The other tools' calls are the span's too, and not Bash calls.
        let all = calls(&saved("worker-handback"), &handback_brief()).unwrap();
        let tools: Vec<&str> = all.iter().map(|c| c.tool.as_str()).collect();
        let want = [
            "Read",
            "Bash",
            "Bash",
            "Bash",
            "Bash",
            "Write",
            "SubagentHandback",
        ];
        assert_eq!(tools, want);
        assert!(all.iter().all(|c| c.call.end == CallEnd::Result));
        assert!(
            all.iter()
                .all(|c| c.tool == "Bash" || c.call.command.is_empty())
        );
    }

    #[test]
    fn a_call_a_deny_rule_refused_is_denied() {
        // The saved transcript: an Edit and a Write that a deny rule refused, beside calls
        // that ran and a Write the hook's rewrite got refused, which is no rule's denial.
        let all = calls(&saved("worker-rule-denied"), &denied_brief()).unwrap();
        let want = [
            ("Read", "toolu_fixture_1", CallEnd::Result),
            ("Edit", "toolu_fixture_2", CallEnd::Denied),
            ("Write", "toolu_fixture_3", CallEnd::Result),
            ("Write", "toolu_fixture_4", CallEnd::Denied),
            ("Write", "toolu_fixture_5", CallEnd::Result),
            ("SubagentHandback", "toolu_fixture_6", CallEnd::Result),
        ];
        assert_eq!(all_ends(&all), want);
        assert_eq!(
            bash_calls(&saved("worker-rule-denied"), &denied_brief()).unwrap(),
            []
        );

        // Built: no saved transcript has a Bash call a deny rule refused, so the saved
        // transcript's denied Edit is made a Bash call, its result line as saved.
        let lines = denied_bash_lines();
        let (_tmp, path) = built(&lines, "");
        let got = bash_calls(&path, &denied_brief()).unwrap();
        let want = TranscriptCall {
            tool_use_id: "toolu_fixture_2".to_string(),
            command: "./check".to_string(),
            end: CallEnd::Denied,
        };
        assert_eq!(got, [want]);
        // Built: only a reject with `reasonType` `rule` is a denial.
        for decision in [
            json!({"decision": "accept", "source": "config", "reasonType": "rule"}),
            json!({"decision": "reject", "source": "hook", "reasonType": "hook"}),
            json!({"decision": "reject", "source": "config", "reasonType": "classifier"}),
            json!({"decision": "reject", "source": "config"}),
            json!("reject"),
            json!(null),
        ] {
            let lines = with_decision(&lines, "toolu_fixture_2", &decision);
            let (_tmp, path) = built(&lines, "");
            let got = bash_calls(&path, &denied_brief()).unwrap();
            assert_eq!(
                ends(&got),
                [("toolu_fixture_2", CallEnd::Result)],
                "{decision}"
            );
        }
        // Built: a result line that holds another call's result as well says of neither that
        // a rule refused it (the two Writes' results, which are a line each as saved, in one).
        let mut merged = lines.clone();
        assert!(merged[9].contains("\"reasonType\":\"rule\""));
        let other: Value = serde_json::from_str(&merged.remove(8)).unwrap();
        let mut both: Value = serde_json::from_str(&merged[8]).unwrap();
        let block = other["message"]["content"][0].clone();
        assert_eq!(block["tool_use_id"], "toolu_fixture_3");
        both["message"]["content"]
            .as_array_mut()
            .unwrap()
            .push(block);
        merged[8] = both.to_string();
        let (_tmp, path) = built(&merged, "");
        let all = calls(&path, &denied_brief()).unwrap();
        let want = [
            ("Read", "toolu_fixture_1", CallEnd::Result),
            ("Bash", "toolu_fixture_2", CallEnd::Denied),
            ("Write", "toolu_fixture_3", CallEnd::Result),
            ("Write", "toolu_fixture_4", CallEnd::Result),
            ("Write", "toolu_fixture_5", CallEnd::Result),
            ("SubagentHandback", "toolu_fixture_6", CallEnd::Result),
        ];
        assert_eq!(all_ends(&all), want);
    }

    #[test]
    fn a_transcript_that_stops_after_a_bash_call_shows_it_with_no_result() {
        // The saved transcript of a session killed during a foreground call: it ends with the
        // call's `tool_use` line.
        let lines = lines_of("worker-killed");
        assert!(lines.last().unwrap().contains("\"tool_use\""));
        let got = bash_calls(&saved("worker-killed"), &handback_brief()).unwrap();
        let want = [
            ("toolu_fixture_2", CallEnd::Result),
            ("toolu_fixture_3", CallEnd::NoResult),
        ];
        assert_eq!(ends(&got), want);
    }

    #[test]
    fn a_resumed_workers_transcript_gives_only_the_span_its_brief_opened() {
        let path = saved("worker-resumed");
        // The fix dispatch, which resumed the worker: none of the implement dispatch's three
        // calls, which the same transcript holds before the fix's prompt.
        let fix = bash_calls(&path, &resumed_brief("c1-a1-fix-1")).unwrap();
        let want = [
            ("toolu_fixture_5", CallEnd::Result),
            ("toolu_fixture_6", CallEnd::Result),
        ];
        assert_eq!(ends(&fix), want);
        // The implement dispatch: its span ends at the prompt that opens the fix dispatch.
        let implement = bash_calls(&path, &resumed_brief("c1-a1-implement-1")).unwrap();
        let want = [
            ("toolu_fixture_1", CallEnd::Result),
            ("toolu_fixture_2", CallEnd::Result),
            ("toolu_fixture_3", CallEnd::Result),
        ];
        assert_eq!(ends(&implement), want);
        // Each span's other calls are its own too.
        let all = calls(&path, &resumed_brief("c1-a1-fix-1")).unwrap();
        let handback = ("SubagentHandback", "toolu_fixture_7", CallEnd::Result);
        assert_eq!(all_ends(&all)[2..], [handback]);

        // Built: a result that comes after the supervisor's next prompt still ends its call
        // (the saved lines, with the last implement call's result moved below the prompt).
        let mut lines = lines_of("worker-resumed");
        assert!(lines[8].contains("\"tool_use_id\":\"toolu_fixture_3\""));
        assert!(lines[10].contains("\"origin\":{\"kind\":\"coordinator\"}"));
        let result = lines.remove(8);
        lines.insert(10, result);
        let (_tmp, moved) = built(&lines, "");
        let got = bash_calls(&moved, &resumed_brief("c1-a1-implement-1")).unwrap();
        assert_eq!(got, implement);
        assert_eq!(
            bash_calls(&moved, &resumed_brief("c1-a1-fix-1")).unwrap(),
            fix
        );
    }

    /// The brief of another dispatch than the saved transcripts'.
    const OTHER: &str = "/ws/.leadhand/1/c1-a1-fix-1/brief.md";

    /// Built: of the `user` lines put in the middle of a dispatch, only a prompt of the
    /// supervisor's that opens another dispatch ends its span.
    #[test]
    fn only_a_supervisors_prompt_that_opens_another_dispatch_ends_a_span() {
        let mut lines = lines_of("worker-handback");
        let whole = bash_calls(&saved("worker-handback"), &handback_brief()).unwrap();
        let interrupted = json!({
            "type": "user",
            "message": {"role": "user", "content": [
                {"type": "text", "text": "[Request interrupted by user for tool use]"},
            ]},
        });
        let reminder = json!({
            "type": "user", "isMeta": true,
            "message": {"role": "user", "content": "<system-reminder>\nnotes\n</system-reminder>"},
        });
        // The summary a compaction leaves, with the keys Claude Code 2.1.346 gives one in a
        // worker's transcript (seen in a live one; the probes saved none), and a text line
        // that says nothing of where it came from, though it reads as the engine's message.
        let summary = json!({
            "type": "user", "isCompactSummary": true, "isVisibleInTranscriptOnly": true,
            "message": {"role": "user", "content": "This session is being continued from a \
                previous conversation that ran out of context."},
        });
        let unsigned = json!({
            "type": "user",
            "message": {"role": "user", "content": engine_message(OTHER)},
        });
        lines.insert(8, interrupted.to_string());
        lines.insert(8, reminder.to_string());
        lines.insert(8, summary.to_string());
        lines.insert(8, unsigned.to_string());
        let (_tmp, path) = built(&lines, "");
        assert_eq!(bash_calls(&path, &handback_brief()).unwrap(), whole);
        // Nor does one open a span: no prompt of the supervisor's names that brief.
        assert!(bash_calls(&path, OTHER).is_err());
        // Nor does a message the supervisor sent that opens no dispatch: the calls after it
        // are still this span's. One that only quotes a line of the engine's message, or its
        // two lines the other way round, opens none.
        assert!(lines[7].contains("\"id\":\"toolu_fixture_3\""));
        for text in [
            "Run the tests again before you report.".to_string(),
            format!("Brief: {OTHER}"),
            format!("Report file: /ws/report.md\nBrief: {OTHER}"),
        ] {
            let mut nudged = lines.clone();
            nudged.insert(7, sent(&text));
            let (_tmp, path) = built(&nudged, "");
            assert_eq!(
                bash_calls(&path, &handback_brief()).unwrap(),
                whole,
                "{text}"
            );
        }
        // The engine's message for another dispatch does: the calls after it are that one's.
        lines.insert(7, sent(&engine_message(OTHER)));
        let (_tmp, path) = built(&lines, "");
        let got = bash_calls(&path, &handback_brief()).unwrap();
        assert_eq!(ends(&got), [("toolu_fixture_2", CallEnd::Result)]);
        let later = bash_calls(&path, OTHER).unwrap();
        assert_eq!(later, whole[1..]);
        // The engine's message for this dispatch, sent again, goes on with its span.
        lines[7] = sent(&engine_message(&handback_brief()));
        let (_tmp, path) = built(&lines, "");
        assert_eq!(bash_calls(&path, &handback_brief()).unwrap(), whole);
    }

    /// Built: a message of the supervisor's that opens no dispatch, before the call a
    /// session was killed in.
    #[test]
    fn a_call_after_a_supervisors_message_that_opens_no_dispatch_is_still_the_spans() {
        let mut lines = lines_of("worker-killed");
        assert!(lines[6].contains("\"id\":\"toolu_fixture_3\",\"name\":\"Bash\""));
        lines.insert(6, sent("Keep going, and run the tests before you report."));
        let (_tmp, path) = built(&lines, "");
        let got = bash_calls(&path, &handback_brief()).unwrap();
        // The call after the message may have run: it is the dispatch's, with no result.
        let want = [
            ("toolu_fixture_2", CallEnd::Result),
            ("toolu_fixture_3", CallEnd::NoResult),
        ];
        assert_eq!(ends(&got), want);
    }

    #[test]
    fn the_engines_message_for_a_claude_worker_is_what_opens_a_dispatch() {
        // What `briefs_write::dispatch_message` composes, as the supervisor passes it on.
        let message = engine_message(OTHER);
        assert!(opens_a_dispatch(&message), "{message}");
        // And as Claude Code records one sent to a running worker: the saved resume prompt
        // is the engine's message for its brief, in the lines `sent` builds around one.
        let resumed = lines_of("worker-resumed");
        let saved: Value = serde_json::from_str(&resumed[10]).unwrap();
        let saved = saved["message"]["content"].as_str().unwrap();
        let built: Value =
            serde_json::from_str(&sent(&engine_message(&resumed_brief("c1-a1-fix-1")))).unwrap();
        assert_eq!(built["message"]["content"].as_str().unwrap(), saved);
        assert!(opens_a_dispatch(saved));
        // What opens none: anything that isn't the engine's first two lines, one after the
        // other. The Codex proxy's message, one command line, is not a Claude worker's.
        for text in [
            "",
            "Keep going.",
            "Brief: /b",
            "Report file: /r",
            "Report file: /r\nBrief: /b",
            "Brief: /b\n\nReport file: /r",
            " Brief: /b\nReport file: /r",
            "brief: /b\nreport file: /r",
            "The brief: /b\nReport file: /r",
            "/bin/leadhand dispatch --run /run --dispatch-id c1-a1-fix-1 --brief /b --report /r",
        ] {
            assert!(!opens_a_dispatch(text), "{text:?}");
        }
    }

    /// Review Focus 2: a transcript that is missing, cut short or names a call twice is an
    /// error that names it, never a list with fewer calls or none. The cases are built here
    /// from the saved transcripts' lines.
    #[test]
    fn a_transcript_that_cannot_be_read_whole_is_an_error_never_no_calls() {
        let opener = handback_brief();
        let lines = lines_of("worker-handback");
        let bash_call = &lines[4];
        let bash_result = &lines[5];
        assert!(bash_call.contains("\"id\":\"toolu_fixture_2\",\"name\":\"Bash\""));
        assert!(bash_result.contains("\"tool_use_id\":\"toolu_fixture_2\""));
        let with = |more: &[&str]| -> Vec<String> {
            let mut all = lines.clone();
            all.extend(more.iter().map(|l| l.to_string()));
            all
        };
        let cut = |n: usize| lines[..n].to_vec();
        let no_command = bash_call
            .replace("toolu_fixture_2", "toolu_fixture_9")
            .replacen("\"input\":{\"command\":\"./check\",", "\"input\":{", 1);
        assert_ne!(&no_command, bash_call);
        let no_id = bash_call.replacen("\"id\":\"toolu_fixture_2\",", "", 1);
        let stray = bash_result.replace("toolu_fixture_2", "toolu_fixture_9");
        let half = &bash_call[..bash_call.len() / 2];
        let cases: Vec<(&str, Vec<String>, &str)> = vec![
            ("the control", lines.clone(), ""),
            ("an end with no newline, mid-line", cut(8), half),
            (
                "an end with no newline, a whole line",
                cut(8),
                lines[8].as_str(),
            ),
            ("a line cut short and ended", with(&[half]), ""),
            ("a line that is no object", with(&["[]"]), ""),
            ("an empty line", with(&[""]), ""),
            ("a call named twice", with(&[bash_call.as_str()]), ""),
            ("a result given twice", with(&[bash_result.as_str()]), ""),
            ("a result with no call", with(&[stray.as_str()]), ""),
            (
                "a Bash call with no command",
                with(&[no_command.as_str()]),
                "",
            ),
            ("a call with no ID", with(&[no_id.as_str()]), ""),
            ("an empty file", Vec::new(), ""),
            ("only the prompt's reminder", lines[1..2].to_vec(), ""),
        ];
        for (what, lines, tail) in cases {
            let (_tmp, path) = built(&lines, tail);
            let got = bash_calls(&path, &opener);
            if what == "the control" {
                assert_eq!(got.map(|calls| calls.len()), Ok(4), "{what}");
                continue;
            }
            let err = got.expect_err(what);
            let name = path.to_str().unwrap();
            assert!(err.message.contains(name), "{what}: {err}");
            assert!(calls(&path, &opener).is_err(), "{what}");
        }
        // A call named twice in an earlier span spoils the whole transcript.
        let mut resumed = lines_of("worker-resumed");
        resumed.push(resumed[2].clone());
        let (_tmp, path) = built(&resumed, "");
        assert!(bash_calls(&path, &resumed_brief("c1-a1-fix-1")).is_err());

        // No prompt holds the opener: another dispatch's brief, part of a path, nothing.
        let path = saved("worker-handback");
        for opener in [
            resumed_brief("c1-a1-fix-1"),
            format!("{opener}.bak"),
            String::new(),
        ] {
            let err = bash_calls(&path, &opener).expect_err(&opener);
            assert!(err.message.contains(path.to_str().unwrap()), "{err}");
        }
        // A missing file.
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("agent-a0000000000000001.jsonl");
        let err = bash_calls(&gone, &opener).unwrap_err();
        assert!(err.message.contains(gone.to_str().unwrap()), "{err}");
        assert!(bash_calls(tmp.path(), &opener).is_err(), "a folder");
    }
}
