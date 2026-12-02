//! Text display boundaries, exercised through the binary without process supervision.

use std::fs;
use std::process::Command;

fn cli(args: &[&std::ffi::OsStr]) -> std::process::Output {
    let home = tempfile::tempdir().unwrap();
    let bin =
        std::env::var_os("LEADHAND_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_leadhand").into());
    Command::new(bin)
        .args(args)
        .env("CODEX_HOME", home.path())
        .env_remove("LEADHAND_RUN_DIR")
        .env_remove("LEADHAND_RUN_ID")
        .output()
        .unwrap()
}

fn assert_safe(text: &[u8]) {
    assert!(!text.contains(&0x1b), "raw ESC in {text:?}");
    let text = String::from_utf8_lossy(text);
    assert!(!text.contains('\u{202e}'), "raw bidi override in {text:?}");
    assert!(text.contains(r"\x1b"), "missing ESC escape in {text:?}");
    assert!(
        text.contains(r"\u{202e}"),
        "missing bidi escape in {text:?}"
    );
}

#[test]
fn display_status_command_prints_safe_card_title() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("run.json"), r#"{"run_id":"demo"}"#).unwrap();
    fs::write(
        dir.path().join("deck.md"),
        "# Deck: demo\nSource: docs/plan.md\nBase: main @ abc\nBranch: leadhand/demo\nBuild: true\nTest: true\n## Card 1: card \x1b[31m\u{202e}\n",
    )
    .unwrap();
    let output = cli(&["status".as_ref(), dir.path().as_os_str()]);
    assert!(output.status.success(), "{:?}", output.stderr);
    assert_safe(&output.stdout);
}

#[test]
fn display_check_command_prints_safe_deck_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deck\x1b[31m\u{202e}.md");
    let output = cli(&["check".as_ref(), path.as_os_str()]);
    assert!(!output.status.success());
    assert_safe(&output.stdout);
}

#[test]
fn display_error_command_prints_safe_deck_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deck\x1b[31m\u{202e}.md");
    let output = cli(&[
        "route".as_ref(),
        path.as_os_str(),
        "1".as_ref(),
        "implementer".as_ref(),
    ]);
    assert!(!output.status.success());
    assert_safe(&output.stderr);
}

#[test]
fn display_usage_error_prints_safe_argument() {
    let output = cli(&["deck\x1b[31m\u{202e}".as_ref()]);
    assert_eq!(output.status.code(), Some(2));
    assert_safe(&output.stderr);
}
