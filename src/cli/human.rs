//! The conventions shared by the commands a person types (spec, "Commands you type"):
//! - `--json` prints the same information as the text output, as one JSON object;
//! - an error's first line is `error: <what happened>`;
//! - when one command fixes it, the last line is that command alone, ready to copy.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::process::ExitCode;

use serde::Serialize;

use crate::error::{Error, Result};
use crate::wire;

/// Prints `text` with visible control escapes, or with `json`, `value` as one JSON object
/// on a line of its own (ASCII, as Python's `json.dumps` writes it).
pub fn print_or_json<T: Serialize>(text: &str, value: &T, json: bool) -> Result<()> {
    let mut out = std::io::stdout().lock();
    if json {
        writeln!(out, "{}", wire::to_output(value)?)?;
    } else {
        out.write_all(crate::display::shown(text).as_bytes())?;
    }
    out.flush()?;
    Ok(())
}

/// Prints `e` on `err` (`error: <message>`, then the fix command alone, when there is one)
/// and gives its exit code.
pub fn fail_with_fix(e: Error, err: &mut dyn Write) -> ExitCode {
    let _ = render_error(&e, err);
    ExitCode::from(e.exit)
}

/// `e` as the commands a person types print it, with visible control escapes.
pub fn render_error(e: &Error, out: &mut dyn Write) -> std::io::Result<()> {
    if let Some(text) = &e.printed {
        out.write_all(&crate::display::shown_bytes(text))?;
        return out.flush();
    }
    writeln!(out, "error: {}", crate::display::shown(&e.message))?;
    if let Some(fix) = &e.fix {
        writeln!(out, "{}", crate::display::shown(fix))?;
    }
    out.flush()
}

/// `word` quoted for a POSIX shell, as Python's `shlex.quote` quotes it: unchanged when every
/// byte is in `[A-Za-z0-9_@%+=:,./-]`, else in single quotes.
pub fn shell_quote(word: &OsStr) -> OsString {
    let bytes = word.as_bytes();
    let safe = |b: &u8| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(b);
    if !bytes.is_empty() && bytes.iter().all(safe) {
        return word.to_os_string();
    }
    let mut out = vec![b'\''];
    for &b in bytes {
        if b == b'\'' {
            out.extend_from_slice(b"'\"'\"'");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
    OsString::from_vec(out)
}

/// `argv` as one shell command line, each word quoted, its bytes kept.
pub fn command_line(argv: &[OsString]) -> OsString {
    let words: Vec<Vec<u8>> = argv.iter().map(|w| shell_quote(w).into_vec()).collect();
    OsString::from_vec(words.join(&b' '))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered(e: &Error) -> String {
        let mut out = Vec::new();
        render_error(e, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn display_error_and_fix_escape_worker_text() {
        let e = Error::msg("worker \x1b[31m\u{202e}")
            .with_fix("leadhand check 'deck\x1b\u{202e}'".into());
        let text = rendered(&e);
        crate::display::tests::assert_safe(text.as_bytes());
        assert!(text.contains(r"leadhand check 'deck\x1b\u{202e}'"));
    }

    #[test]
    fn display_printed_error_escapes_controls_and_keeps_path_bytes() {
        let mut raw = b"error: /r/\xff \x1b".to_vec();
        raw.extend_from_slice("\u{202e}\n".as_bytes());
        let mut out = Vec::new();
        render_error(&Error::printed(raw), &mut out).unwrap();
        crate::display::tests::assert_safe(&out);
        assert!(out.contains(&0xff));
    }

    #[test]
    fn an_error_is_one_error_line() {
        assert_eq!(
            rendered(&Error::msg("dependency cycle among cards 1, 2")),
            "error: dependency cycle among cards 1, 2\n"
        );
    }

    #[test]
    fn the_fix_command_is_alone_on_the_last_line() {
        let e = Error::msg("/r is a sparse checkout")
            .with_fix("git -C /r sparse-checkout disable".into());
        let text = rendered(&e);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            [
                "error: /r is a sparse checkout",
                "git -C /r sparse-checkout disable"
            ]
        );
        assert!(text.ends_with("disable\n"));
    }

    #[test]
    fn a_printed_error_keeps_its_bytes() {
        let text = b"error: the checkout /r/\xff itself; with:\nleadhand start '/r/\xff/d.md'\n";
        let e = Error::printed(text.to_vec());
        let mut out = Vec::new();
        render_error(&e, &mut out).unwrap();
        assert_eq!(out, text);
        assert_eq!(
            (e.message.as_str(), e.exit),
            (
                "the checkout /r/\u{fffd} itself; with:\nleadhand start '/r/\u{fffd}/d.md'",
                1
            )
        );
    }

    #[test]
    fn fail_with_fix_exits_with_the_error_code() {
        for (e, code) in [(Error::msg("x"), 1), (Error::refused("x"), 3)] {
            let mut err = Vec::new();
            assert_eq!(fail_with_fix(e, &mut err), ExitCode::from(code));
            assert_eq!(err, b"error: x\n");
        }
    }

    #[test]
    fn shell_quote_is_shlex_quote() {
        for (word, want) in [
            ("/plain/path-1.2_x@%+=:,", "/plain/path-1.2_x@%+=:,"),
            ("", "''"),
            ("/tmp/my repo", "'/tmp/my repo'"),
            ("it's", "'it'\"'\"'s'"),
            ("caf\u{e9}", "'caf\u{e9}'"),
            ("$HOME", "'$HOME'"),
        ] {
            assert_eq!(
                shell_quote(OsStr::new(word)),
                OsString::from(want),
                "{word:?}"
            );
        }
        let raw = OsStr::from_bytes(b"/r/\xff");
        assert_eq!(shell_quote(raw).as_bytes(), b"'/r/\xff'");
        let argv: Vec<OsString> = ["git", "-C", "/tmp/my repo", "sparse-checkout", "disable"]
            .map(OsString::from)
            .to_vec();
        assert_eq!(
            command_line(&argv),
            "git -C '/tmp/my repo' sparse-checkout disable"
        );
        let odd = [OsString::from("git"), OsStr::from_bytes(b"/r \xff").into()];
        assert_eq!(command_line(&odd).as_bytes(), b"git '/r \xff'");
    }
}
