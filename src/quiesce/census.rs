//! The census (design E2; D19, D26): `<run>/guard/census.jsonl`, one line for each event of a
//! worker's tool call and the supervisor's reply Write. The guard records a start before
//! allowing the call, the return of a Bash or native file call, a refusal of the guard's
//! own and a denial of Claude Code's.
//!
//! A line says what a hook saw, never that anything stopped: an end is the tool call's return,
//! and a background command's shell is still running when its call returns
//! (`docs/compatibility.md`, "Worker lifecycle"). `account` reads the lines to learn which
//! processes to stop and whether a call's record is whole.
//!
//! Lines are numbered `seq` from 1 with no gap, each append under the run's state lock, so a
//! line that went missing shows. Nothing is repaired or dropped: a write cut short stays in
//! the file, and a reader gets it as a `Loss`, as it gets a line that isn't a census line and
//! a break in `seq`. A later append must never complete a torn end event.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::guard::{HookEvent, HookInput, input::SUPERVISOR};
use crate::launch::lock::is_launch_nonce;
use crate::state::RunPaths;
use crate::store::{fsync, fsync_dir, parent, state_lock};
use crate::wire;

/// A process as a hook saw it: its identity (pid and start time, `procs::ProcId`), and its
/// parent, process group and session then.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcRecord {
    pub pid: i32,
    pub start: String,
    pub ppid: i32,
    pub pgid: i32,
    pub sid: i32,
}

/// How a call that ran came back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Outcome {
    /// PostToolUse, with the response of a command that ran to its end.
    Succeeded,
    /// Anything else that ended the call: a PostToolUseFailure, with the status its error
    /// names in an `Exit code N` first line and whether it was interrupted; or a PostToolUse
    /// that shows no command run to its end (a background call's, which comes when its shell
    /// is started; an interrupted one).
    Failed { exit: Option<i32>, interrupt: bool },
}

/// What a line records of its call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CensusEvent {
    /// PreToolUse: written before the call is allowed.
    Start,
    /// The call returned. Its processes may still be running.
    Ended { outcome: Outcome },
    /// The guard refused the call, which never ran.
    Refused,
    /// Claude Code's permission flow refused the call, which never ran.
    PermissionDenied,
}

/// The caller's other identifying fields, absent on older lines.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Caller {
    pub session_id: String,
    pub agent_type: String,
}

/// One line of the census.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Line {
    /// The line's number, from 1. `append` sets it.
    pub seq: u64,
    /// When the hook ran, in seconds since the epoch.
    pub at: f64,
    /// The nonce of the launch the call was made under (`holder.json`'s `launch`).
    pub launch: String,
    /// Empty only for the supervisor. The hook rejects an empty worker ID.
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<Caller>,
    pub tool_use_id: String,
    /// The tool's name.
    pub tool: String,
    pub event: CensusEvent,
    /// The call's live processes when the hook ran.
    pub procs: Vec<ProcRecord>,
}

impl Line {
    /// Only the same call's return or permission denial can finish an admitted
    /// call. A guard refusal is the decision on a different PreToolUse.
    pub(crate) fn closes(&self, start: &Line) -> bool {
        matches!(
            self.event,
            CensusEvent::Ended { .. } | CensusEvent::PermissionDenied
        ) && self.launch == start.launch
            && self.agent_id == start.agent_id
            && self.caller == start.caller
            && self.tool_use_id == start.tool_use_id
            && self.tool == start.tool
    }
}

/// The census as read: its lines in file order, and what was lost.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Census {
    pub lines: Vec<Line>,
    pub losses: Vec<Loss>,
}

impl Census {
    /// Starts without a matching later return or permission denial, across the
    /// whole launch. A hook also checks that no event already names its pending
    /// call. Both callers block on a lost line before using these records.
    pub(crate) fn open_calls(
        &self,
        launch: &str,
        pending: Option<(&str, &str)>,
    ) -> Result<impl Iterator<Item = &Line>> {
        // Retain closed IDs too. A repeated start could otherwise borrow an
        // earlier return if a hook were delivered twice.
        let mut starts = HashMap::new();
        for line in &self.lines {
            if !is_launch_nonce(&line.launch) {
                return Err(Error::msg("the census cannot identify a call's launch"));
            }
            if line.launch != launch {
                continue;
            }
            let key = (line.agent_id.as_str(), line.tool_use_id.as_str());
            if Some(key) == pending {
                return Err(Error::msg("the census already names this call"));
            }
            if line.event == CensusEvent::Start {
                if line.tool_use_id.is_empty()
                    || line.tool.is_empty()
                    || line.caller.as_ref().is_none_or(|c| {
                        c.session_id.is_empty()
                            || c.agent_type.is_empty()
                            || line.agent_id.is_empty() != (c.agent_type == SUPERVISOR)
                    })
                {
                    return Err(Error::msg("the census cannot identify an admitted call"));
                }
                if starts.insert(key, Some(line)).is_some() {
                    return Err(Error::msg("the census has conflicting starts for one call"));
                }
            } else if let Some(start) = starts.get_mut(&key)
                && start.is_some_and(|call| line.closes(call))
            {
                *start = None;
            }
        }
        Ok(starts.into_values().flatten())
    }
}

/// A record the census should hold and doesn't, or can't be read: which call it was is not
/// known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Loss {
    /// The file's line, from 1, where it shows.
    pub line: usize,
    pub why: LossKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LossKind {
    /// Not a census line: a write cut short (the file's end with no newline, or one a later
    /// append ended), or anything else that isn't one.
    Torn,
    /// A line numbered `found` where `expected` belonged: the lines between are missing, or
    /// the file was changed. The line itself is still among the census's lines.
    OutOfSequence { expected: u64, found: u64 },
}

/// Appends `line` to the run's census as one whole line, numbered after the last (the `seq`
/// given is not used), under the run's state lock, and makes it durable. A torn final
/// line stays a loss and its number is not given again.
pub fn append(paths: &RunPaths, line: &Line) -> Result<()> {
    let _lock = state_lock(&paths.root)?;
    let path = &paths.guard_census;
    let dir = parent(path);
    match fs::create_dir(dir) {
        Ok(()) => fsync_dir(parent(dir))?,
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(Error::io(dir, e)),
    }
    let (had, is_new) = match fs::read(path) {
        Ok(bytes) => (bytes, false),
        Err(e) if e.kind() == ErrorKind::NotFound => (Vec::new(), true),
        Err(e) => return Err(Error::io(path, e)),
    };
    let torn = had.last().is_some_and(|&b| b != b'\n');
    if torn
        && let Some(last) = had.rsplit(|&b| b == b'\n').next()
        && serde_json::from_slice::<Line>(last).is_ok()
    {
        // Supplying the missing newline here would turn a failed write into a
        // valid terminal record and could release an outstanding call.
        return Err(Error::msg(format!(
            "{} ends in an unfinished line",
            path.display()
        )));
    }
    let numbered = Line {
        seq: scan(&had).next,
        ..line.clone()
    };
    // One write: the newline that ends a torn line, then the whole new line.
    let mut out = String::new();
    if torn {
        out.push('\n');
    }
    out.push_str(&wire::to_line(&numbered)?);
    out.push('\n');
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o644)
        .open(path)
        .map_err(|e| Error::io(path, e))?;
    file.write_all(out.as_bytes())
        .map_err(|e| Error::io(path, e))?;
    fsync(&file, path)?;
    if is_new {
        fsync_dir(dir)?;
    }
    Ok(())
}

/// The run's census: empty when there is none yet. A line that can't be read, the file's end
/// with no newline and a break in `seq` are each a `Loss`, never skipped.
pub fn read(paths: &RunPaths) -> Result<Census> {
    let _lock = state_lock(&paths.root)?;
    match fs::read(&paths.guard_census) {
        Ok(bytes) => Ok(scan(&bytes).census),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Census::default()),
        Err(e) => Err(Error::io(&paths.guard_census, e)),
    }
}

/// A census file's bytes, read.
struct Scan {
    census: Census,
    /// The number the next line appended gets.
    next: u64,
}

/// Reads a census file's bytes. Every line takes a number, the one after the line before it:
/// a line that says another is out of sequence, and the count goes on from what it says; one
/// that isn't a census line took its number and lost its record. An end with no newline is a
/// write cut short, whatever it holds.
fn scan(bytes: &[u8]) -> Scan {
    let mut census = Census::default();
    let mut next: u64 = 1;
    let mut rest = bytes;
    let mut at = 0;
    while !rest.is_empty() {
        at += 1;
        let (text, ended) = match rest.iter().position(|&b| b == b'\n') {
            Some(end) => {
                let text = &rest[..end];
                rest = &rest[end + 1..];
                (text, true)
            }
            None => (std::mem::take(&mut rest), false),
        };
        match serde_json::from_slice::<Line>(text) {
            Ok(line) if ended => {
                if line.seq != next {
                    census.losses.push(Loss {
                        line: at,
                        why: LossKind::OutOfSequence {
                            expected: next,
                            found: line.seq,
                        },
                    });
                }
                next = line.seq.saturating_add(1);
                census.lines.push(line);
            }
            _ => {
                census.losses.push(Loss {
                    line: at,
                    why: LossKind::Torn,
                });
                next = next.saturating_add(1);
            }
        }
    }
    Scan { census, next }
}

/// The census line for a worker's call or the supervisor's reply Write. An end
/// without a call ID records nothing.
pub fn line_of(input: &HookInput, launch: &str, at: f64, procs: Vec<ProcRecord>) -> Option<Line> {
    let agent_id = match input.agent_id.as_deref() {
        Some(id) if !id.is_empty() => id,
        None if input.agent_type.as_deref() == Some(SUPERVISOR) && input.tool == "Write" => "",
        _ => return None,
    };
    let tool_use_id = input.tool_use_id.as_deref().filter(|id| !id.is_empty())?;
    let event = match &input.event {
        HookEvent::Pre => CensusEvent::Start,
        HookEvent::Post => CensusEvent::Ended {
            outcome: returned(input.response.as_ref()),
        },
        HookEvent::PostFailure {
            error,
            is_interrupt,
            ..
        } => CensusEvent::Ended {
            outcome: Outcome::Failed {
                exit: exit_code(error),
                interrupt: is_interrupt.unwrap_or(false),
            },
        },
        HookEvent::PermissionDenied => CensusEvent::PermissionDenied,
    };
    Some(Line {
        seq: 0,
        at,
        launch: launch.to_string(),
        agent_id: agent_id.to_string(),
        caller: input.agent_type.as_ref().map(|agent_type| Caller {
            session_id: input.session_id.clone(),
            agent_type: agent_type.clone(),
        }),
        tool_use_id: tool_use_id.to_string(),
        tool: input.tool.clone(),
        event,
        procs,
    })
}

/// How a PostToolUse's `tool_response` says the call came back: clean only for an object
/// with no background task and no interruption.
fn returned(response: Option<&Value>) -> Outcome {
    let unclean = |interrupt: bool| Outcome::Failed {
        exit: None,
        interrupt,
    };
    let Some(response) = response.and_then(Value::as_object) else {
        return unclean(false);
    };
    match response.get("interrupted") {
        None | Some(Value::Bool(false)) if !response.contains_key("backgroundTaskId") => {
            Outcome::Succeeded
        }
        interrupted => unclean(interrupted == Some(&Value::Bool(true))),
    }
}

/// The status a PostToolUseFailure's `error` names: its first line, when that is exactly
/// `Exit code N`.
fn exit_code(error: &str) -> Option<i32> {
    let first = error.lines().next()?;
    first.strip_prefix("Exit code ")?.parse().ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;
    use std::process::{Command, Stdio};

    use serde_json::json;

    use super::*;
    use crate::guard::parse;
    use crate::state::run_paths;

    pub(crate) fn run_dir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("run with spaces")
            .tempdir()
            .unwrap()
    }

    /// A line of the agent `agent`'s call `id` under the launch `launch`.
    pub(crate) fn line(
        launch: &str,
        agent: &str,
        id: &str,
        event: CensusEvent,
        procs: Vec<ProcRecord>,
    ) -> Line {
        Line {
            seq: 0,
            at: 1_797_038_463.25,
            launch: launch.to_string(),
            agent_id: agent.to_string(),
            caller: None,
            tool_use_id: id.to_string(),
            tool: "Bash".to_string(),
            event,
            procs,
        }
    }

    pub(crate) fn ended(outcome: Outcome) -> CensusEvent {
        CensusEvent::Ended { outcome }
    }

    fn proc_record(pid: i32) -> ProcRecord {
        ProcRecord {
            pid,
            start: format!("1797038463.{pid:06}"),
            ppid: 1,
            pgid: pid,
            sid: pid,
        }
    }

    fn seqs(census: &Census) -> Vec<u64> {
        census.lines.iter().map(|l| l.seq).collect()
    }

    #[test]
    fn appended_lines_read_back_as_written_numbered_from_one() {
        let tmp = run_dir();
        let paths = run_paths(tmp.path());
        assert_eq!(read(&paths).unwrap(), Census::default());
        let failed = Outcome::Failed {
            exit: Some(1),
            interrupt: false,
        };
        let cut = Outcome::Failed {
            exit: None,
            interrupt: true,
        };
        let written = [
            line("n1", "a1", "t1", CensusEvent::Start, vec![]),
            line(
                "n1",
                "a1",
                "t1",
                ended(Outcome::Succeeded),
                vec![proc_record(41), proc_record(42)],
            ),
            line("n1", "a1", "t2", ended(failed), vec![proc_record(43)]),
            line("n1", "a2", "t3", ended(cut), vec![]),
            line("n1", "a2", "t4", CensusEvent::Refused, vec![]),
            line("n2", "a2", "t5", CensusEvent::PermissionDenied, vec![]),
        ];
        for l in &written {
            // The number given is not the one written.
            append(
                &paths,
                &Line {
                    seq: 99,
                    ..l.clone()
                },
            )
            .unwrap();
        }
        let census = read(&paths).unwrap();
        assert_eq!(census.losses, []);
        assert_eq!(seqs(&census), [1, 2, 3, 4, 5, 6]);
        for (got, want) in census.lines.iter().zip(&written) {
            let want = Line {
                seq: got.seq,
                ..want.clone()
            };
            assert_eq!(got, &want);
        }
        // In the run's guard folder, one line each, the last one whole.
        assert_eq!(paths.guard_census, tmp.path().join("guard/census.jsonl"));
        let raw = fs::read(&paths.guard_census).unwrap();
        assert!(raw.ends_with(b"\n"));
        assert_eq!(raw.iter().filter(|&&b| b == b'\n').count(), 6);
        let first: Value = serde_json::from_slice(raw.split(|&b| b == b'\n').next().unwrap())
            .expect("a line is JSON");
        assert_eq!(
            first,
            json!({
                "seq": 1, "at": 1_797_038_463.25, "launch": "n1", "agent_id": "a1",
                "tool_use_id": "t1", "tool": "Bash", "event": {"kind": "start"}, "procs": [],
            })
        );
    }

    #[test]
    fn a_census_that_cannot_be_read_is_an_error() {
        // No run directory: nothing says the census is empty.
        let tmp = run_dir();
        let gone = run_paths(&tmp.path().join("nope"));
        assert!(read(&gone).is_err());
        assert!(append(&gone, &line("n", "a", "t", CensusEvent::Start, vec![])).is_err());
        assert!(!tmp.path().join("nope").exists());
        // A census that is a folder.
        let paths = run_paths(tmp.path());
        fs::create_dir_all(&paths.guard_census).unwrap();
        assert!(read(&paths).is_err());
        assert!(append(&paths, &line("n", "a", "t", CensusEvent::Start, vec![])).is_err());
    }

    /// The census file's text, holding `lines` each ended by a newline.
    fn written(lines: &[Line]) -> Vec<u8> {
        let mut out = Vec::new();
        for l in lines {
            out.extend_from_slice(wire::to_line(l).unwrap().as_bytes());
            out.push(b'\n');
        }
        out
    }

    fn numbered(seq: u64, id: &str) -> Line {
        Line {
            seq,
            ..line("n1", "a1", id, CensusEvent::Start, vec![])
        }
    }

    fn put(paths: &RunPaths, bytes: &[u8]) {
        fs::create_dir_all(parent(&paths.guard_census)).unwrap();
        fs::write(&paths.guard_census, bytes).unwrap();
    }

    #[test]
    fn a_torn_last_line_is_a_loss_and_stays_one_after_the_next_append() {
        let tmp = run_dir();
        let paths = run_paths(tmp.path());
        let whole = written(&[numbered(1, "t1"), numbered(2, "t2")]);
        // The second line's write was cut short: no newline, and not all of it.
        let torn = &whole[..whole.len() - 20];
        put(&paths, torn);
        let census = read(&paths).unwrap();
        assert_eq!(census.lines, [numbered(1, "t1")]);
        let loss = Loss {
            line: 2,
            why: LossKind::Torn,
        };
        assert_eq!(census.losses, std::slice::from_ref(&loss));
        // The next append ends the torn line and leaves it: the loss is still read, and the
        // new line takes the number after the one the torn line had.
        append(&paths, &numbered(0, "t3")).unwrap();
        let raw = fs::read(&paths.guard_census).unwrap();
        assert!(raw.starts_with(torn), "the torn line was dropped");
        assert_eq!(raw[torn.len()], b'\n');
        let census = read(&paths).unwrap();
        assert_eq!(census.lines, [numbered(1, "t1"), numbered(3, "t3")]);
        assert_eq!(census.losses, std::slice::from_ref(&loss));
        // And so it stays.
        append(&paths, &numbered(0, "t4")).unwrap();
        let census = read(&paths).unwrap();
        assert_eq!(seqs(&census), [1, 3, 4]);
        assert_eq!(census.losses, [loss]);
        // A whole line with no newline after it is still a write that didn't finish.
        let unended = &whole[..whole.len() - 1];
        put(&paths, unended);
        let census = read(&paths).unwrap();
        assert_eq!(seqs(&census), [1]);
        assert_eq!(census.losses.len(), 1);
    }

    #[test]
    fn a_skipped_seq_is_a_loss() {
        let tmp = run_dir();
        let paths = run_paths(tmp.path());
        put(&paths, &written(&[numbered(1, "t1"), numbered(3, "t3")]));
        let census = read(&paths).unwrap();
        // The line after the gap is still read: what is lost is the one between.
        assert_eq!(seqs(&census), [1, 3]);
        let skipped = Loss {
            line: 2,
            why: LossKind::OutOfSequence {
                expected: 2,
                found: 3,
            },
        };
        assert_eq!(census.losses, std::slice::from_ref(&skipped));
        // The next append goes on from the last line; the gap is still a loss.
        append(&paths, &numbered(0, "t4")).unwrap();
        let census = read(&paths).unwrap();
        assert_eq!(seqs(&census), [1, 3, 4]);
        assert_eq!(census.losses, [skipped]);
        // A census that doesn't start at 1, a number that repeats and one that goes back.
        for (lines, losses) in [
            (vec![2, 3], vec![(1, 1, 2)]),
            (vec![1, 2, 2, 3], vec![(3, 3, 2)]),
            (vec![1, 2, 1], vec![(3, 3, 1)]),
            (vec![1, 5, 2], vec![(2, 2, 5), (3, 6, 2)]),
        ] {
            let text: Vec<Line> = lines.iter().map(|&seq| numbered(seq, "t")).collect();
            put(&paths, &written(&text));
            let want: Vec<Loss> = losses
                .iter()
                .map(|&(line, expected, found)| Loss {
                    line,
                    why: LossKind::OutOfSequence { expected, found },
                })
                .collect();
            assert_eq!(read(&paths).unwrap().losses, want, "{lines:?}");
        }
    }

    #[test]
    fn a_line_that_is_not_a_census_line_is_a_loss_never_skipped() {
        let tmp = run_dir();
        let paths = run_paths(tmp.path());
        let good = wire::to_line(&numbered(1, "t1")).unwrap();
        let unknown_key = good.replacen("{", "{\"more\":1,", 1);
        let no_procs = good.replace(",\"procs\":[]", "");
        let third = wire::to_line(&numbered(3, "t3")).unwrap();
        for bad in [
            "not json",
            "",
            "   ",
            "[1]",
            "{}",
            "{\"seq\":2}",
            unknown_key.as_str(),
            no_procs.as_str(),
        ] {
            assert_ne!(bad, good);
            put(&paths, format!("{good}\n{bad}\n{third}\n").as_bytes());
            let census = read(&paths).unwrap();
            // The bad line took the second line's number, so the third is in sequence.
            assert_eq!(seqs(&census), [1, 3], "{bad:?}");
            let loss = Loss {
                line: 2,
                why: LossKind::Torn,
            };
            assert_eq!(census.losses, [loss], "{bad:?}");
        }
    }

    /// The run directory `two_process_append_child` appends to; unset in an ordinary run.
    const APPEND_CHILD: &str = "LEADHAND_CENSUS_TEST_APPEND_CHILD";
    const EACH: u32 = 150;

    /// Not a test of its own: the second writer `concurrent_appends_from_two_processes_keep_
    /// seq_gapless` starts (this test binary, running this test alone). It says it is ready,
    /// waits for the word to go, then appends its lines to the run directory it was given.
    /// Does nothing in an ordinary run.
    #[test]
    fn two_process_append_child() {
        let Some(run) = std::env::var_os(APPEND_CHILD) else {
            return;
        };
        let paths = run_paths(Path::new(&run));
        // On a line of its own: libtest has printed `test <name> ... ` without a newline.
        println!("\nready");
        let mut go = String::new();
        std::io::stdin().read_line(&mut go).unwrap();
        for i in 0..EACH {
            let id = format!("child-{i}");
            append(&paths, &line("n", "child", &id, CensusEvent::Start, vec![])).unwrap();
        }
    }

    #[test]
    fn concurrent_appends_from_two_processes_keep_seq_gapless() {
        let tmp = run_dir();
        let paths = run_paths(tmp.path());
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "quiesce::census::tests::two_process_append_child",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(APPEND_CHILD, tmp.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run the test binary");
        // Both writers start together: the child once it is running its test.
        let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        loop {
            ready.clear();
            if std::io::BufRead::read_line(&mut stdout, &mut ready).unwrap() == 0
                || ready == "ready\n"
            {
                break;
            }
        }
        assert_eq!(ready, "ready\n");
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), b"go\n").unwrap();
        for i in 0..EACH {
            let id = format!("parent-{i}");
            let padded = vec![proc_record(7); 4];
            append(
                &paths,
                &line("n", "parent", &id, CensusEvent::Start, padded),
            )
            .unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let census = read(&paths).unwrap();
        assert_eq!(census.losses, []);
        assert_eq!(
            seqs(&census),
            (1..=u64::from(2 * EACH)).collect::<Vec<u64>>()
        );
        // Each writer's lines are all there, in the order it wrote them.
        for who in ["child", "parent"] {
            let mine: Vec<&str> = census
                .lines
                .iter()
                .filter(|l| l.agent_id == who)
                .map(|l| l.tool_use_id.as_str())
                .collect();
            let want: Vec<String> = (0..EACH).map(|i| format!("{who}-{i}")).collect();
            assert_eq!(mine, want, "{who}");
        }
    }

    // ----------------------------------------------------------------------
    // Hook inputs (Review Focus 1)

    /// A hook input saved under `tests/fixtures/guard/hook-input/`, as `guard::input`'s tests
    /// read them.
    fn recorded(name: &str) -> Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/guard/hook-input")
            .join(format!("{name}.json"));
        let bytes = fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        serde_json::from_slice(&bytes).unwrap()
    }

    /// `input`, edited: `more`'s fields set and each key of `less` taken out.
    fn edited(mut input: Value, more: Value, less: &[&str]) -> Value {
        let top = input.as_object_mut().unwrap();
        for (key, value) in more.as_object().unwrap() {
            top.insert(key.clone(), value.clone());
        }
        for key in less {
            assert!(top.remove(*key).is_some(), "{key}");
        }
        input
    }

    /// The line the census records for the hook input `input`, if the guard reads it and it
    /// records one.
    fn recorded_line(input: &Value) -> Option<Line> {
        let input = parse(input.to_string().as_bytes()).ok()?;
        line_of(&input, "n1", 12.5, vec![proc_record(41)])
    }

    #[test]
    fn a_workers_hook_inputs_record_its_calls_start_and_end() {
        // The saved inputs of a worker's Bash call that ran to its end (Claude Code 2.1.334).
        let start = recorded_line(&recorded("worker-pre-bash")).unwrap();
        let id = format!("toolu_01{}", "B".repeat(22));
        let want = Line {
            seq: 0,
            at: 12.5,
            launch: "n1".to_string(),
            agent_id: "a0000000000000001".to_string(),
            caller: Some(Caller {
                session_id: "33333333-3333-4333-8333-333333333333".into(),
                agent_type: "lhfacts:worker".into(),
            }),
            tool_use_id: id.clone(),
            tool: "Bash".to_string(),
            event: CensusEvent::Start,
            procs: vec![proc_record(41)],
        };
        assert_eq!(start, want);
        let end = recorded_line(&recorded("worker-post-bash")).unwrap();
        assert_eq!(end.event, ended(Outcome::Succeeded));
        assert_eq!((end.tool_use_id, end.agent_id), (id, want.agent_id));
        // The saved failure (2.1.346): the status its error names.
        let failed = recorded_line(&recorded("worker-post-bash-failure")).unwrap();
        let outcome = Outcome::Failed {
            exit: Some(1),
            interrupt: false,
        };
        assert_eq!(failed.event, ended(outcome));
        assert_eq!(failed.tool_use_id, format!("toolu_01{}", "H".repeat(22)));
        // The main session's calls are not a worker's: the saved inputs record nothing.
        for main in ["main-pre-bash", "main-post-bash", "main-permission-denied"] {
            assert_eq!(recorded_line(&recorded(main)), None, "{main}");
        }
    }

    /// Review Focus 1: an end event that isn't what the documentation shows never records a
    /// clean end. The background input is a saved one (2.1.346, the lifetime re-probe's hook
    /// record); the others are built here from the saved failure, denial and PostToolUse.
    #[test]
    fn an_odd_end_event_never_records_a_clean_end() {
        let clean = ended(Outcome::Succeeded);
        let failure = || recorded("worker-post-bash-failure");
        let returned = || recorded("worker-post-bash");
        let failed =
            |exit: Option<i32>, interrupt: bool| ended(Outcome::Failed { exit, interrupt });

        // A background call's PostToolUse comes when its shell is started, with a task ID and
        // no exit code: the call returned, and nothing says its command ended.
        let background = recorded("worker-post-bash-background");
        assert!(background["tool_response"]["backgroundTaskId"].is_string());
        let got = recorded_line(&background).unwrap();
        assert_eq!(got.event, failed(None, false));
        assert_eq!(got.tool_use_id, format!("toolu_01{}", "J".repeat(22)));

        // A failure with no `Exit code N` line: ended, with no status.
        for error in [
            "Command timed out after 2m 0s",
            "Exit code",
            "Exit code one",
            "exit code 1",
            " Exit code 1",
            "Exit code 1 and more",
            "Exit code 99999999999",
            "Interrupted\nExit code 1",
        ] {
            let got = recorded_line(&edited(failure(), json!({"error": error}), &[])).unwrap();
            assert_eq!(got.event, failed(None, false), "{error:?}");
        }
        let signalled = edited(failure(), json!({"error": "Exit code -9\nkilled"}), &[]);
        let got = recorded_line(&signalled).unwrap();
        assert_eq!(got.event, failed(Some(-9), false));
        // Interrupted, and with no word on it.
        let cut = json!({"error": "Interrupted", "is_interrupt": true});
        let got = recorded_line(&edited(failure(), cut, &[])).unwrap();
        assert_eq!(got.event, failed(None, true));
        let unsaid = recorded_line(&edited(failure(), json!({}), &["is_interrupt"])).unwrap();
        assert_eq!(unsaid.event, failed(Some(1), false));

        // No tool use ID, or one that isn't one: no call is recorded as ended.
        let denial = || {
            edited(
                recorded("main-permission-denied"),
                json!({"agent_id": "a1"}),
                &[],
            )
        };
        for input in [failure(), returned(), denial()] {
            assert!(recorded_line(&input).is_some());
            assert_eq!(
                recorded_line(&edited(input.clone(), json!({}), &["tool_use_id"])),
                None
            );
            for id in [json!(""), json!(7), json!(null)] {
                let odd = edited(input.clone(), json!({"tool_use_id": id}), &[]);
                assert_eq!(recorded_line(&odd), None, "{id}");
            }
        }
        // Nor is the call of an input that names no worker, or the guard can't read.
        assert_eq!(
            recorded_line(&edited(failure(), json!({}), &["agent_id"])),
            None
        );
        assert_eq!(
            recorded_line(&edited(failure(), json!({}), &["error"])),
            None
        );
        assert_eq!(
            recorded_line(&edited(failure(), json!({"is_interrupt": "no"}), &[])),
            None
        );

        // A denial with keys the guard has no field for: a call that never ran, not an end.
        let more = json!({"denial": {"by": "classifier"}, "reason_code": 7});
        let got = recorded_line(&edited(denial(), more, &[])).unwrap();
        assert_eq!(got.event, CensusEvent::PermissionDenied);
        assert_eq!(got.agent_id, "a1");

        // A PostToolUse whose response isn't that of a command that ran to its end.
        let responses = [
            json!({"stdout": "", "stderr": "", "interrupted": true}),
            json!({"stdout": "", "stderr": "", "interrupted": "false"}),
            json!({"stdout": "", "backgroundTaskId": "b1"}),
            json!({"stdout": "", "backgroundTaskId": null}),
            json!("done"),
            json!(null),
            json!([]),
        ];
        for response in responses {
            let odd = edited(returned(), json!({"tool_response": response.clone()}), &[]);
            let got = recorded_line(&odd).map(|l| l.event);
            assert_ne!(got, Some(clean.clone()), "{response}");
            let interrupt = response["interrupted"] == json!(true);
            assert_eq!(got, Some(failed(None, interrupt)), "{response}");
        }
        let gone = recorded_line(&edited(returned(), json!({}), &["tool_response"]));
        assert_eq!(gone.map(|l| l.event), Some(failed(None, false)));
        // The control: the saved response, and one with no word on an interruption.
        assert_eq!(
            recorded_line(&returned()).map(|l| l.event),
            Some(clean.clone())
        );
        let plain = edited(returned(), json!({"tool_response": {"stdout": "ok"}}), &[]);
        assert_eq!(recorded_line(&plain).map(|l| l.event), Some(clean));
    }
}
