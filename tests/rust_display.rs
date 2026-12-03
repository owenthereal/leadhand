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

fn run_with_park_reason(reason: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("run.json"), r#"{"run_id":"demo"}"#).unwrap();
    fs::write(
        dir.path().join("deck.md"),
        "# Deck: demo\nSource: docs/plan.md\nBase: main @ abc\nBranch: leadhand/demo\nBuild: true\nTest: true\n## Card 1: card\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("events.jsonl"),
        format!(
            "{{\"seq\":1,\"ts\":\"t\",\"kind\":\"card_cut\",\"card\":1,\"branch\":\"b\",\"base\":\"a\"}}\n\
             {{\"seq\":2,\"ts\":\"t\",\"kind\":\"parked\",\"card\":1,\"reason\":\"{reason}\"}}\n"
        ),
    )
    .unwrap();
    dir
}

fn status_bytes(dir: &std::path::Path) -> Vec<u8> {
    let output = cli(&["status".as_ref(), dir.as_os_str()]);
    assert!(output.status.success(), "{:?}", output.stderr);
    output.stdout
}

fn report_bytes(dir: &std::path::Path) -> Vec<u8> {
    let output = cli(&["report".as_ref(), dir.as_os_str()]);
    assert!(output.status.success(), "{:?}", output.stderr);
    fs::read(dir.join("report.md")).unwrap()
}

fn assert_visible_escape(text: &[u8], unsafe_text: &str, escaped: &[u8]) {
    assert!(
        !text
            .windows(unsafe_text.len())
            .any(|part| part == unsafe_text.as_bytes()),
        "raw control in {text:?}"
    );
    assert!(
        text.windows(escaped.len()).any(|part| part == escaped),
        "missing visible escape in {text:?}"
    );
}

#[test]
fn display_status_command_escapes_reconstructed_bidi() {
    let dir = run_with_park_reason(r"\udce2\udc80\udcae");
    assert_visible_escape(&status_bytes(dir.path()), "\u{202e}", br"\u{202e}");
}

#[test]
fn display_status_command_escapes_reconstructed_c1() {
    let dir = run_with_park_reason(r"\udcc2\udc85");
    assert_visible_escape(&status_bytes(dir.path()), "\u{85}", br"\u{85}");
}

#[test]
fn display_report_command_escapes_reconstructed_bidi() {
    let dir = run_with_park_reason(r"\udce2\udc80\udcae");
    assert_visible_escape(&report_bytes(dir.path()), "\u{202e}", br"\u{202e}");
}

#[test]
fn display_report_command_escapes_reconstructed_c1() {
    let dir = run_with_park_reason(r"\udcc2\udc85");
    assert_visible_escape(&report_bytes(dir.path()), "\u{85}", br"\u{85}");
}

#[test]
fn display_status_command_preserves_printable_and_undecodable_bytes() {
    let dir = run_with_park_reason(r"plain ✓ \udcff\udc80\udc85\udc9f");
    let text = status_bytes(dir.path());
    let want = b"plain \xe2\x9c\x93 \xff\x80\x85\x9f";
    assert!(
        text.windows(want.len()).any(|part| part == want),
        "{text:?}"
    );
}

#[test]
fn display_report_command_preserves_printable_and_undecodable_bytes() {
    let dir = run_with_park_reason(r"plain ✓ \udcff\udc80\udc85\udc9f");
    let text = report_bytes(dir.path());
    let want = b"plain \xe2\x9c\x93 \xff\x80\x85\x9f";
    assert!(
        text.windows(want.len()).any(|part| part == want),
        "{text:?}"
    );
}

#[test]
fn display_commands_preserve_source_and_json_surrogates() {
    let dir = run_with_park_reason(r"\udce2\udc80\udcae \udcc2\udc85 \udcff \ud800 ✓");
    let events = dir.path().join("events.jsonl");
    let source = fs::read(&events).unwrap();
    status_bytes(dir.path());
    report_bytes(dir.path());
    assert_eq!(fs::read(events).unwrap(), source);

    let output = cli(&["status".as_ref(), dir.path().as_os_str(), "--json".as_ref()]);
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(
        output.stdout.iter().all(u8::is_ascii),
        "{:?}",
        output.stdout
    );
    let json = String::from_utf8(output.stdout).unwrap();
    assert!(
        json.contains(r"\udce2\udc80\udcae \udcc2\udc85 \udcff \ud800 \u2713"),
        "{json}"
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
