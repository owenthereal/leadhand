//! A fake `claude` for leadhand's launcher tests: the Rust form of the Python fake it replaced,
//! writing the same log lines byte for byte for the same inputs. Never touches the network.
//!
//! Appends one JSON line to $FAKE_CLAUDE_LOG when it starts: its argv, cwd, pid, ppid and
//! the LEADHAND_* environment variables the launcher sets (null when unset). Every line also
//! has "time", the wall-clock time it was written (as Python's `time.time()`), and each is
//! fsynced. Then it sleeps $FAKE_CLAUDE_SLEEP seconds (default 0) and exits
//! $FAKE_CLAUDE_EXIT (default 0).
//!
//! argv[0] is the path the binary was started by, as the Python script's `sys.argv[0]` is:
//! a bare name (found on PATH) is the PATH entry that holds it.
//!
//! With $FAKE_CLAUDE_SPAWN (a JSON argv list) it first starts that command as a child that
//! inherits every open descriptor (as Claude Code's Bash commands do), does not wait for
//! it, and appends {"pid": ..., "spawned": <child pid>}.
//!
//! With $FAKE_CLAUDE_EVENTS set (not empty), its first line also has "events": the lines of
//! $LEADHAND_RUN_DIR/events.jsonl as they were when it started.
//!
//! With $FAKE_CLAUDE_ENVIRON set (not empty), its first line also has "environ": every
//! environment variable it started with, by name.
//!
//! With $FAKE_CLAUDE_LOOK (a JSON list of paths), its first line also has "looked": for each
//! path as it was when it started, {"path", "kind"} ("folder", "file", "link" or "absent"),
//! with "mode" (its permission bits) unless absent, and "entries" (its entries' names,
//! sorted) for a folder.
//!
//! On SIGINT or SIGTERM it appends {"pid": ..., "signal": N} and exits 128 + N.
//!
//! The launch's checks start no session, so they log nothing and answer at once:
//! `claude --version` prints $FAKE_CLAUDE_VERSION (default `2.1.346 (Claude Code)`), and
//! `claude auth status` prints $FAKE_CLAUDE_AUTH_STATUS (default an individual claude.ai
//! subscription's JSON) and exits $FAKE_CLAUDE_AUTH_EXIT (default 0).

#[allow(dead_code)]
#[path = "../common/json.rs"]
mod json;

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use json::Json;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

const ENV_NAMES: [&str; 3] = ["LEADHAND_RUN_ID", "LEADHAND_RUN_DIR", "LEADHAND_CLI"];
/// `claude auth status`'s answer for an individual claude.ai subscription.
const INDIVIDUAL_LOGIN: &str = r#"{"loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "max"}"#;

/// Held while a log line is written, and by the signal handler until it exits, so no line
/// is cut short and none follows the signal's line.
static LOG: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    LOG.lock().unwrap_or_else(|e| e.into_inner())
}

/// Ends the process as Python ends on an uncaught exception: the message on stderr, exit 1.
fn die(message: impl std::fmt::Display) -> ! {
    eprintln!("fake claude: {message}");
    process::exit(1);
}

fn os_json(s: &OsStr) -> Json {
    Json::Str(json::from_os(s.as_bytes()))
}

fn pid() -> Json {
    Json::from(i64::from(process::id()))
}

/// Appends `{"time": ..., <fields>}` to $FAKE_CLAUDE_LOG and fsyncs it; the caller holds LOG.
fn write_log(fields: Vec<(&str, Json)>) {
    let Some(path) = env::var_os("FAKE_CLAUDE_LOG").filter(|p| !p.is_empty()) else {
        return;
    };
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    let mut pairs = vec![("time", Json::Num(json::json_float(time)))];
    pairs.extend(fields);
    let line = json::dumps(&Json::object(pairs)) + "\n";
    let written = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| {
            f.write_all(line.as_bytes())?;
            f.flush()?;
            rustix::fs::fsync(&f)?;
            Ok(())
        });
    if let Err(e) = written {
        die(format_args!("writing {}: {e}", path.to_string_lossy()));
    }
}

fn log(fields: Vec<(&str, Json)>) {
    let _held = lock();
    write_log(fields);
}

/// The path this binary was started by, as a script's `sys.argv[0]` is (the path the kernel
/// was given): `arg0` when it holds a slash, else the first PATH entry holding an
/// executable `arg0`, joined as Python's `os.path.join` joins.
fn started_as(arg0: &OsStr) -> OsString {
    if arg0.as_bytes().contains(&b'/') {
        return arg0.to_os_string();
    }
    let executable = |p: &Path| {
        fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if let Some(path) = env::var_os("PATH") {
        for dir in path.as_bytes().split(|&b| b == b':') {
            let candidate = if dir.is_empty() {
                PathBuf::from(arg0)
            } else {
                Path::new(OsStr::from_bytes(dir)).join(arg0)
            };
            if executable(&candidate) {
                return candidate.into_os_string();
            }
        }
    }
    env::current_exe().map_or_else(|_| arg0.to_os_string(), PathBuf::into_os_string)
}

/// Python's `float(os.environ.get(name, "0") or 0)` and `int(...)`, as text.
fn number_env(name: &str) -> String {
    let value = env::var_os(name).unwrap_or_default();
    let text = value.to_string_lossy().trim().replace('_', "");
    if text.is_empty() {
        "0".to_string()
    } else {
        text
    }
}

// The Python fake never waits for the child either: it stays a zombie until this exits.
#[allow(clippy::zombie_processes)]
fn spawn(text: &OsStr) {
    let argv: Vec<OsString> = match json::try_parse(text.as_bytes()) {
        Ok(Json::Arr(items)) => items
            .iter()
            .map(|item| item.as_bytes().and_then(json::to_os))
            .collect::<Option<_>>()
            .unwrap_or_else(|| die("FAKE_CLAUDE_SPAWN: not a list of strings")),
        Ok(other) => die(format_args!("FAKE_CLAUDE_SPAWN: not a list: {other}")),
        Err(e) => die(format_args!("FAKE_CLAUDE_SPAWN: not JSON ({e})")),
    };
    let Some((program, args)) = argv.split_first() else {
        die("FAKE_CLAUDE_SPAWN: an empty list")
    };
    // Every open descriptor is inherited: this binary opens nothing without close-on-exec.
    let child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| die(format_args!("FAKE_CLAUDE_SPAWN: {e}")));
    log(vec![
        ("pid", pid()),
        ("spawned", Json::from(i64::from(child.id()))),
    ]);
    // Never waited for; the Child is dropped without killing it.
}

/// The lines of $LEADHAND_RUN_DIR/events.jsonl, each as JSON.
fn run_events() -> Vec<Json> {
    let dir = env::var_os("LEADHAND_RUN_DIR").unwrap_or_else(|| die("no LEADHAND_RUN_DIR"));
    let path = Path::new(&dir).join("events.jsonl");
    let bytes = fs::read(&path)
        .unwrap_or_else(|e| die(format_args!("reading {}: {e}", path.to_string_lossy())));
    bytes
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            json::try_parse(line).unwrap_or_else(|e| die(format_args!("an event line: {e}")))
        })
        .collect()
}

/// Every environment variable, by name.
fn environ() -> Json {
    let vars: Vec<(String, Json)> = env::vars_os()
        .map(|(k, v)| (k.to_string_lossy().into_owned(), os_json(&v)))
        .collect();
    Json::object(vars.iter().map(|(k, v)| (k.as_str(), v.clone())))
}

/// What each path $FAKE_CLAUDE_LOOK lists is (`looked`).
fn look(text: &OsStr) -> Json {
    let paths: Vec<OsString> = match json::try_parse(text.as_bytes()) {
        Ok(Json::Arr(items)) => items
            .iter()
            .map(|item| item.as_bytes().and_then(json::to_os))
            .collect::<Option<_>>()
            .unwrap_or_else(|| die("FAKE_CLAUDE_LOOK: not a list of strings")),
        Ok(other) => die(format_args!("FAKE_CLAUDE_LOOK: not a list: {other}")),
        Err(e) => die(format_args!("FAKE_CLAUDE_LOOK: not JSON ({e})")),
    };
    let looked = paths.iter().map(|path| {
        let mut fields = vec![("path", os_json(path))];
        match fs::symlink_metadata(path) {
            Err(_) => fields.push(("kind", Json::from("absent"))),
            Ok(m) => {
                let kind = if m.file_type().is_symlink() {
                    "link"
                } else if m.is_dir() {
                    "folder"
                } else {
                    "file"
                };
                fields.push(("kind", Json::from(kind)));
                fields.push((
                    "mode",
                    Json::from(i64::from(m.permissions().mode() & 0o7777)),
                ));
                if kind == "folder" {
                    let mut names: Vec<OsString> = fs::read_dir(path)
                        .unwrap_or_else(|e| die(format_args!("FAKE_CLAUDE_LOOK: {e}")))
                        .map(|e| e.map(|e| e.file_name()))
                        .collect::<Result<_, _>>()
                        .unwrap_or_else(|e| die(format_args!("FAKE_CLAUDE_LOOK: {e}")));
                    names.sort();
                    fields.push((
                        "entries",
                        Json::Arr(names.iter().map(|n| os_json(n)).collect()),
                    ));
                }
            }
        }
        Json::object(fields)
    });
    Json::Arr(looked.collect())
}

/// The answer to a launch check (`--version`, `auth status`) and its exit code; `None` for any
/// other call.
fn check_answer(args: &[OsString]) -> Option<(OsString, i32)> {
    let words: Vec<&OsStr> = args.iter().skip(1).map(OsString::as_os_str).collect();
    let set = |name: &str, default: &str| env::var_os(name).unwrap_or_else(|| default.into());
    match words[..] {
        [w] if w == "--version" => Some((set("FAKE_CLAUDE_VERSION", "2.1.346 (Claude Code)"), 0)),
        [a, s] if a == "auth" && s == "status" => {
            let exit = set("FAKE_CLAUDE_AUTH_EXIT", "0");
            let code = exit
                .to_str()
                .and_then(|e| e.parse().ok())
                .unwrap_or_else(|| die(format_args!("FAKE_CLAUDE_AUTH_EXIT={exit:?}")));
            Some((set("FAKE_CLAUDE_AUTH_STATUS", INDIVIDUAL_LOGIN), code))
        }
        _ => None,
    }
}

fn main() {
    let args: Vec<OsString> = env::args_os().collect();
    if let Some((answer, code)) = check_answer(&args) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(answer.as_bytes());
        let _ = out.write_all(b"\n");
        let _ = out.flush();
        process::exit(code);
    }
    let mut signals = Signals::new([SIGINT, SIGTERM])
        .unwrap_or_else(|e| die(format_args!("signal handler: {e}")));
    thread::spawn(move || {
        if let Some(signal) = signals.forever().next() {
            let _held = lock();
            write_log(vec![("pid", pid()), ("signal", Json::from(signal))]);
            process::exit(128 + signal);
        }
    });

    let mut argv = vec![os_json(&started_as(
        args.first().map_or(OsStr::new(""), |a| a.as_os_str()),
    ))];
    argv.extend(args.iter().skip(1).map(|a| os_json(a)));
    let ppid = rustix::process::getppid().map_or(0, |p| p.as_raw_pid());
    let cwd = env::current_dir().unwrap_or_else(|e| die(format_args!("getcwd: {e}")));
    let leadhand_env =
        ENV_NAMES.map(|name| (name, env::var_os(name).map_or(Json::Null, |v| os_json(&v))));
    let mut first = vec![
        ("pid", pid()),
        ("ppid", Json::from(ppid)),
        ("argv", Json::Arr(argv)),
        ("cwd", os_json(cwd.as_os_str())),
        ("env", Json::object(leadhand_env)),
    ];
    if env::var_os("FAKE_CLAUDE_EVENTS").is_some_and(|v| !v.is_empty()) {
        first.push(("events", Json::Arr(run_events())));
    }
    if env::var_os("FAKE_CLAUDE_ENVIRON").is_some_and(|v| !v.is_empty()) {
        first.push(("environ", environ()));
    }
    if let Some(text) = env::var_os("FAKE_CLAUDE_LOOK").filter(|t| !t.is_empty()) {
        first.push(("looked", look(&text)));
    }
    log(first);
    if let Some(text) = env::var_os("FAKE_CLAUDE_SPAWN").filter(|t| !t.is_empty()) {
        spawn(&text);
    }
    let sleep = number_env("FAKE_CLAUDE_SLEEP");
    let secs: f64 = sleep
        .parse()
        .unwrap_or_else(|_| die(format_args!("FAKE_CLAUDE_SLEEP={sleep}")));
    // As the Python's deadline loop: nothing for a negative or NaN length, forever for inf.
    if secs > 0.0 {
        loop {
            thread::sleep(Duration::from_secs_f64(secs.min(86_400.0)));
            if secs.is_finite() {
                break;
            }
        }
    }
    let exit = number_env("FAKE_CLAUDE_EXIT");
    let code: i64 = exit
        .parse()
        .unwrap_or_else(|_| die(format_args!("FAKE_CLAUDE_EXIT={exit}")));
    process::exit(code as i32);
}
