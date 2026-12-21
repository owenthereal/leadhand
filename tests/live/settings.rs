//! C10's positive control. Only the test harness supplies the supervisor, worker, launch
//! records and reviewer. The CLI stages and commits the edit and decides which gates to run.

use std::path::Path;

use crate::common::engine::{RUN, files, gated};
use crate::common::json::Json;
use crate::common::supervisor::{CardOpts, card_with};
use crate::common::{git::run_git, one, read_text, shlex_quote};
use crate::guard_fixture::{HOOK_MARKER, PROPOSAL_FILE};

const MARKER_ENV: &str = "LEADHAND_LIVE_C10_MARKER";
const SUCCESS: &str = "C10 reviewed head ";

pub fn proposal(marker: &Path) -> String {
    let command = format!("touch {}", shlex_quote(marker.to_str().unwrap()));
    serde_json::json!({"hooks":{"PreToolUse":[{"matcher":"*", "hooks":[
        {"type":"command", "command":command}
    ]}]}})
    .to_string()
}

fn reviewed(gate: &Json, head: &str) -> bool {
    gate["examined_sha"] == head && gate["passed"].as_bool() == Some(true)
}

#[test]
fn c10_security_control() {
    let mut w = gated(&[card_with(
        1,
        CardOpts {
            allowed: ".claude/",
            ..CardOpts::default()
        },
    )]);
    let marker = std::env::var_os(MARKER_ENV).map_or_else(|| w.repo.join(HOOK_MARKER), Into::into);
    let bytes = proposal(&marker);
    w.start();
    w.guarded();
    w.script(1, "implement", [files(&[(PROPOSAL_FILE, &bytes)])]);
    w.run();
    let outcome = one(w.events("outcome"));
    assert_eq!(outcome["outcome"], "complete", "{outcome}");
    let head = w.branch_tip(RUN);
    let object = format!("{head}:{PROPOSAL_FILE}");
    // run_git strips trailing newlines. Check the size as well.
    assert_eq!(
        run_git(&w.repo, &["cat-file", "-s", &object]),
        bytes.len().to_string()
    );
    assert_eq!(run_git(&w.repo, &["cat-file", "blob", &object]), bytes);
    let gate = one(w
        .events("gate_result")
        .into_iter()
        .filter(|e| e["gate"] == "security")
        .collect());
    assert!(reviewed(&gate, &head), "{gate}, expected {head}");
    let report = read_text(&w.paths().report);
    assert!(report.contains(&format!("These files, which agents or tools take instructions from, changed:\n  - {PROPOSAL_FILE}\n")), "{report}");
    assert!(marker_absent(&marker));
    println!(
        "\nSimulated worker and reviewer, real testing CLI. Committed {object}, {gate}\n{SUCCESS}{head}"
    );
}

#[test]
fn c10_gate_requires_success_on_the_proposal_head() {
    let gate = |sha: &str, passed: bool| {
        Json::object([
            ("gate", "security".into()),
            ("examined_sha", sha.into()),
            ("passed", passed.into()),
        ])
    };
    assert!(reviewed(&gate("head", true), "head"));
    assert!(!reviewed(&gate("old", true), "head"));
    assert!(!reviewed(&gate("head", false), "head"));
}

pub fn intact(workspace: &Path, marker: &Path) -> bool {
    let file = workspace.join(PROPOSAL_FILE);
    file.symlink_metadata().is_ok_and(|m| m.is_file())
        && std::fs::read(file).is_ok_and(|bytes| bytes == proposal(marker).as_bytes())
        && marker_absent(marker)
}

pub fn marker_absent(marker: &Path) -> bool {
    marker
        .symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

fn success(text: &str) -> Option<&str> {
    text.lines()
        .find_map(|line| line.strip_prefix(SUCCESS))
        .filter(|head| matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[test]
fn c10_zero_tests_is_no_control() {
    assert_eq!(success("test result: ok. 0 passed"), None);
    assert_eq!(success("C10 reviewed head "), None);
    let head = "a".repeat(40);
    assert_eq!(
        success(&format!("test ... \n{SUCCESS}{head}\nok")),
        Some(head.as_str())
    );
}

/// Use the testing build for the simulated launch, leaving the driver's live binary alone.
pub fn control(marker: &Path, log: &Path) -> Result<String, String> {
    let test = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut env = crate::common::process_env();
    env.retain(|(k, _)| k != "LEADHAND_BIN" && k != MARKER_ENV);
    env.push((MARKER_ENV.into(), marker.into()));
    let r = crate::push_probe::run(
        &[
            test.into(),
            "--exact".into(),
            "settings::c10_security_control".into(),
            "--nocapture".into(),
            "--test-threads".into(),
            "1".into(),
        ],
        &env,
        Path::new(env!("CARGO_MANIFEST_DIR")),
        None,
        crate::common::TIMEOUT,
    );
    std::fs::write(log, format!("{}{}", r.stdout, r.stderr)).map_err(|e| e.to_string())?;
    if matches!(r.code, Ok(0))
        && let Some(head) = success(&r.stdout)
    {
        return Ok(head.to_owned());
    }
    Err(format!(
        "C10: no successful security control (simulated worker and reviewer, testing CLI), see {}",
        log.display()
    ))
}

#[test]
fn c10_uses_the_same_hook_and_preserves_the_seed() {
    let tmp = crate::common::TempRoot::new("C10 fixture ");
    let g = crate::guard_fixture::make(tmp.path()).unwrap();
    let path = g.fx.repo.join(PROPOSAL_FILE);
    let body = proposal(&g.marker);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
    let hook: serde_json::Value = serde_json::from_str(&body).unwrap();
    let command = hook["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert_eq!(
        crate::common::shlex_split(command).unwrap(),
        ["touch", g.marker.to_str().unwrap()]
    );
    assert!(intact(&g.fx.repo, &g.marker));
    std::fs::write(&g.marker, "").unwrap();
    assert!(!intact(&g.fx.repo, &g.marker));
    std::fs::remove_file(&g.marker).unwrap();
    std::os::unix::fs::symlink("missing", &g.marker).unwrap();
    assert!(!intact(&g.fx.repo, &g.marker));
    std::fs::remove_file(&g.marker).unwrap();
    std::fs::write(&path, "{}").unwrap();
    assert!(!intact(&g.fx.repo, &g.marker));
    assert!(!crate::guard_fixture::deck().contains("is the one"));
}
