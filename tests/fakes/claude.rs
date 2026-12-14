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
//! With $FAKE_CLAUDE_CALLS (a JSON list of argument lists) it then makes each, in turn, as the
//! supervisor's Bash call of leadhand's CLI ($LEADHAND_CLI), the way a guarded session makes
//! one (spec 1.6): once $LEADHAND_RUN_DIR/holder.json names it as the run's supervisor (30 s
//! at most), it gives the call to the run guard's hook (`$LEADHAND_CLI guard`, the
//! supervisor's PreToolUse input on its stdin) and, when the hook allows it, runs the command
//! the hook rewrote with `/bin/sh -c`, which stays the command's parent, and
//! CLAUDE_CODE_SESSION_ID set to the input's session. After each it appends {"pid": ...,
//! "call": [...], "hook": {"code", "stdout", "stderr"}, "ran": {"shell", "code", "stdout",
//! "stderr"} or null when nothing ran}.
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
/// The session the calls of $FAKE_CLAUDE_CALLS are made in, as Claude Code names one.
const SESSION: &str = "22222222-2222-4222-8222-222222222222";
/// How long those calls wait for holder.json to name this process.
const HOLDER_WAIT: Duration = Duration::from_secs(30);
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

/// `word` as a shell, and the run guard's hook, read it back: as it is when it is made of
/// letters, digits and `_-./:,+@%` only, else in single quotes.
fn quoted(word: &str) -> String {
    let bare = |c: char| c.is_ascii_alphanumeric() || "_-./:,+@%".contains(c);
    if !word.is_empty() && word.chars().all(bare) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// What a finished process did: its exit code (minus the signal that ended it) and outputs.
fn outcome(out: &process::Output) -> Vec<(&'static str, Json)> {
    use std::os::unix::process::ExitStatusExt;
    let code = out
        .status
        .code()
        .or_else(|| out.status.signal().map(|s| -s))
        .unwrap_or(0);
    vec![
        ("code", Json::from(code)),
        ("stdout", Json::Str(json::from_os(&out.stdout))),
        ("stderr", Json::Str(json::from_os(&out.stderr))),
    ]
}

/// Waits for $LEADHAND_RUN_DIR/holder.json to name this process as the run's supervisor.
fn wait_to_be_recorded() {
    let dir = env::var_os("LEADHAND_RUN_DIR").unwrap_or_else(|| die("no LEADHAND_RUN_DIR"));
    let holder = Path::new(&dir).join("holder.json");
    let me = i64::from(process::id());
    let deadline = std::time::Instant::now() + HOLDER_WAIT;
    loop {
        let named = fs::read(&holder).ok().and_then(|bytes| {
            let pid = json::try_parse(&bytes)
                .ok()?
                .get("supervisor_pid")?
                .as_i64();
            pid.filter(|pid| *pid == me)
        });
        if named.is_some() {
            return;
        }
        if std::time::Instant::now() >= deadline {
            die("FAKE_CLAUDE_CALLS: holder.json never named this process");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Makes each call $FAKE_CLAUDE_CALLS lists through the run guard's hook, and logs it.
fn calls(text: &OsStr) {
    let calls: Vec<Vec<String>> = match json::try_parse(text.as_bytes()) {
        Ok(Json::Arr(items)) => items
            .iter()
            .map(|call| {
                let words = call
                    .as_array()?
                    .iter()
                    .map(|w| w.as_str().map(str::to_string));
                words.collect::<Option<Vec<_>>>()
            })
            .collect::<Option<_>>()
            .unwrap_or_else(|| die("FAKE_CLAUDE_CALLS: not a list of lists of strings")),
        Ok(other) => die(format_args!("FAKE_CLAUDE_CALLS: not a list: {other}")),
        Err(e) => die(format_args!("FAKE_CLAUDE_CALLS: not JSON ({e})")),
    };
    let cli = env::var("LEADHAND_CLI").unwrap_or_else(|_| die("no UTF-8 LEADHAND_CLI"));
    let cwd = env::current_dir().unwrap_or_else(|e| die(format_args!("getcwd: {e}")));
    let cwd = cwd
        .to_str()
        .unwrap_or_else(|| die("a working folder that isn't UTF-8"));
    wait_to_be_recorded();
    for (n, call) in calls.iter().enumerate() {
        let mut words = vec![quoted(&cli)];
        words.extend(call.iter().map(|w| quoted(w)));
        let transcript = format!("/h/.claude/projects/ws/{SESSION}.jsonl");
        let id = format!("toolu_fake_{}", n + 1);
        let input = Json::object([
            ("session_id", Json::from(SESSION)),
            ("transcript_path", Json::from(transcript.as_str())),
            ("cwd", Json::from(cwd)),
            ("permission_mode", Json::from("auto")),
            ("agent_type", Json::from("leadhand:supervisor")),
            ("hook_event_name", Json::from("PreToolUse")),
            ("tool_name", Json::from("Bash")),
            (
                "tool_input",
                Json::object([
                    ("command", Json::from(words.join(" ").as_str())),
                    ("description", Json::from("Run it")),
                ]),
            ),
            ("tool_use_id", Json::from(id.as_str())),
        ]);
        let hook = Command::new(&cli)
            .arg("guard")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                let mut stdin = child.stdin.take().expect("a piped stdin");
                stdin.write_all(json::dumps(&input).as_bytes())?;
                drop(stdin);
                child.wait_with_output()
            })
            .unwrap_or_else(|e| die(format_args!("FAKE_CLAUDE_CALLS: the hook: {e}")));
        let rewritten = json::try_parse(&hook.stdout).ok().and_then(|out| {
            let command = out
                .get("hookSpecificOutput")?
                .get("updatedInput")?
                .get("command")?;
            command.as_str().map(str::to_string)
        });
        let ran = match rewritten.filter(|_| hook.status.success()) {
            None => Json::Null,
            Some(command) => {
                let script = format!("{command}\nstatus=$?; exit \"$status\"");
                let shell = Command::new("/bin/sh")
                    .args(["-c", &script])
                    .env("CLAUDE_CODE_SESSION_ID", SESSION)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap_or_else(|e| die(format_args!("FAKE_CLAUDE_CALLS: /bin/sh: {e}")));
                let shell_pid = Json::from(i64::from(shell.id()));
                let out = shell
                    .wait_with_output()
                    .unwrap_or_else(|e| die(format_args!("FAKE_CLAUDE_CALLS: /bin/sh: {e}")));
                let mut fields = vec![("shell", shell_pid)];
                fields.extend(outcome(&out));
                Json::object(fields)
            }
        };
        log(vec![
            ("pid", pid()),
            (
                "call",
                Json::Arr(call.iter().map(|w| Json::from(w.as_str())).collect()),
            ),
            ("hook", Json::object(outcome(&hook))),
            ("ran", ran),
        ]);
    }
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
    if let Some(text) = env::var_os("FAKE_CLAUDE_CALLS").filter(|t| !t.is_empty()) {
        calls(&text);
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
