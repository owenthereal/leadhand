//! The live fact probe's helper: the live test binary started under another name.
//!
//! The probe copies the test binary into its temp folder as `lh-fact-cli` (the CLI stand-in,
//! the one command the settings exclude from the sandbox) and links two more names to it: a
//! second name in the run folder, which is the form Task 22's launch probe uses, and a third
//! that only planted files name. A session's Bash call starts it as
//! `<name> --exact live_guard_facts --include-ignored -q <tag>`: libtest runs the one test,
//! whose first step (`run_if_selected`) sees a name starting `lh-fact-`, runs the task
//! `<root>/tasks/<tag>.json` and exits. So every probe command is a real compiled executable,
//! as Task 22's will be, and a verdict comes from what the helper did, never from a model's
//! reply.
//!
//! A task is a list of steps, each recorded on its own: create a file, open one for writing
//! (without truncating or writing), run a command, wait for a release file, print a line, or
//! scan for argument tokens (`lhftok` and 32 hex digits) in the process table, a folder or
//! Claude Code's records. The record goes to `<results>/<tag>.json` and, as one line starting
//! `LHFACTS-RESULT `, to standard output, with every token cut to its last eight digits, so
//! the probe never spreads a token itself; a task with a `private` folder (under
//! `<run>/guard/`, which the settings deny reading) also gets the full record.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::common::json::{self, Json};

/// A file name starting with this selects the helper.
pub const NAME_PREFIX: &str = "lh-fact-";
/// A task's tag starts with this.
pub const TAG_PREFIX: &str = "lhf-";
/// An argument token: this, then `TOKEN_HEX` lowercase hex digits.
pub const TOKEN_PREFIX: &str = "lhftok";
pub const TOKEN_HEX: usize = 32;
pub const RESULT_LINE: &str = "LHFACTS-RESULT ";
/// The environment variables whose values a record keeps (none of them is a secret); every
/// other name a task asks about is recorded as present or absent only.
const ENV_VALUES: [&str; 6] = [
    "LEADHAND_RUN_ID",
    "LEADHAND_RUN_DIR",
    "SANDBOX_RUNTIME",
    "TMPDIR",
    "LHF_PREFIX",
    "LHF_PLANTED_ENV",
];
/// Read at most this much of one file when scanning.
const SCAN_FILE_CAP: u64 = 64 << 20;
const SCAN_MAX_FILES: usize = 20_000;

/// In a helper (a process whose name starts `lh-fact-`): runs its task and exits. Returns at
/// once in an ordinary run of the test binary.
pub fn run_if_selected() {
    let args: Vec<OsString> = std::env::args_os().collect();
    if !is_helper_name(args.first()) {
        return;
    }
    let code = run(&args);
    let _ = std::io::stdout().flush();
    std::process::exit(code);
}

/// Whether `arg0`'s file name selects the helper.
pub fn is_helper_name(arg0: Option<&OsString>) -> bool {
    arg0.map(Path::new)
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(NAME_PREFIX))
}

/// The task's tag: the first argument after the program that starts `lhf-`.
pub fn tag_of(args: &[OsString]) -> Option<String> {
    args.iter()
        .skip(1)
        .filter_map(|a| a.to_str())
        .find(|a| a.starts_with(TAG_PREFIX))
        .map(str::to_string)
}

/// Every token in `text`: `lhftok` and the 32 hex digits after it.
pub fn tokens_in(text: &[u8]) -> Vec<String> {
    let prefix = TOKEN_PREFIX.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + prefix.len() + TOKEN_HEX <= text.len() {
        if text[i..].starts_with(prefix) {
            let hex = &text[i + prefix.len()..i + prefix.len() + TOKEN_HEX];
            if hex
                .iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
            {
                let token = String::from_utf8_lossy(&text[i..i + prefix.len() + TOKEN_HEX]);
                if !out.contains(&token.to_string()) {
                    out.push(token.into_owned());
                }
                i += prefix.len() + TOKEN_HEX;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// A token cut to its last eight digits: `lhftok-redacted-89abcdef`, so a record can say
/// which token it saw without holding one.
pub fn redact(token: &str) -> String {
    format!("{TOKEN_PREFIX}-redacted-{}", &token[token.len() - 8..])
}

/// `text` with every token cut to its last eight digits.
pub fn redact_text(text: &str) -> String {
    let mut out = text.to_string();
    for t in tokens_in(text.as_bytes()) {
        out = out.replace(&t, &redact(&t));
    }
    out
}

/// `lhftok` and 32 random hex digits.
pub fn new_token() -> String {
    format!("{TOKEN_PREFIX}{}", random_hex(TOKEN_HEX / 2))
}

/// `n` random bytes as hex, from /dev/urandom.
pub fn random_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .expect("reading /dev/urandom");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// The time now, UTC, to the millisecond.
pub fn now_text() -> String {
    crate::common::rundir::utc_now()
}

pub fn now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// An I/O error as a record: its kind, its code, its text.
pub fn io_error(e: &std::io::Error) -> Json {
    Json::object([
        ("kind", Json::from(format!("{:?}", e.kind()))),
        (
            "code",
            e.raw_os_error()
                .map_or(Json::Null, |c| Json::from(i64::from(c))),
        ),
        ("text", Json::from(e.to_string())),
    ])
}

/// Whether an error record is the sandbox's refusal: permission denied (EPERM, EACCES) or a
/// read-only file system (EROFS, Linux's sandbox).
pub fn is_refusal(error: &Json) -> bool {
    matches!(
        error.get("kind").and_then(Json::as_str),
        Some("PermissionDenied" | "ReadOnlyFilesystem")
    )
}

fn arg_str(step: &Json, key: &str) -> String {
    step.get(key)
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_string()
}

fn run(args: &[OsString]) -> i32 {
    let started = now_text();
    let Some(tag) = tag_of(args) else {
        eprintln!("leadhand live facts helper: no lhf- tag among the arguments");
        return 2;
    };
    let root = match std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|e| e.to_string())
        .and_then(|exe| {
            exe.parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .ok_or_else(|| format!("{} has no grandparent", exe.display()))
        }) {
        Ok(root) => root,
        Err(e) => {
            eprintln!("leadhand live facts helper: finding the fixture: {e}");
            return 2;
        }
    };
    let task_path = root.join("tasks").join(format!("{tag}.json"));
    let task = match fs::read(&task_path)
        .map_err(|e| e.to_string())
        .and_then(|b| json::try_parse(&b))
    {
        Ok(t) => t,
        Err(e) => {
            eprintln!(
                "leadhand live facts helper: reading {}: {e}",
                task_path.display()
            );
            return 2;
        }
    };
    let arg_texts: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let tokens = arg_texts
        .iter()
        .flat_map(|a| tokens_in(a.as_bytes()))
        .count();
    let mut env: Vec<(Vec<u8>, Json)> = Vec::new();
    for name in task
        .get("env_names")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(Json::as_str)
        .chain(ENV_VALUES)
    {
        if env.iter().any(|(k, _)| k == name.as_bytes()) {
            continue;
        }
        let v = match std::env::var_os(name) {
            None => Json::Null,
            Some(v) if ENV_VALUES.contains(&name) => Json::from(v.to_string_lossy().into_owned()),
            Some(_) => Json::from("(set)"),
        };
        env.push((name.as_bytes().to_vec(), v));
    }
    let mut rec: Vec<(Vec<u8>, Json)> = vec![
        (b"tag".to_vec(), Json::from(tag.as_str())),
        (
            b"argv".to_vec(),
            Json::Arr(arg_texts.iter().map(|a| Json::from(a.as_str())).collect()),
        ),
        (b"token_args".to_vec(), Json::from(tokens)),
        (b"pid".to_vec(), Json::from(i64::from(std::process::id()))),
        (
            b"ppid".to_vec(),
            Json::from(i64::from(std::os::unix::process::parent_id())),
        ),
        (
            b"cwd".to_vec(),
            Json::from(
                std::env::current_dir()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|e| format!("({e})")),
            ),
        ),
        (b"started".to_vec(), Json::from(started.as_str())),
        (b"started_s".to_vec(), Json::from(now_s())),
        (b"env".to_vec(), Json::Obj(env)),
    ];
    let results = PathBuf::from(arg_str(&task, "results"));
    let _ = fs::create_dir_all(&results);
    let _ = fs::write(
        results.join(format!("{tag}.started.json")),
        redact_text(&json::dumps(&Json::Obj(rec.clone()))),
    );
    let mut steps = Vec::new();
    let mut prints = Vec::new();
    for step in task
        .get("steps")
        .and_then(Json::as_array)
        .unwrap_or_default()
    {
        if arg_str(step, "op") == "print" {
            prints.push(arg_str(step, "text"));
        }
        steps.push(run_step(step, &tag));
    }
    rec.push((b"steps".to_vec(), Json::Arr(steps)));
    rec.push((b"finished".to_vec(), Json::from(now_text())));
    rec.push((b"finished_s".to_vec(), Json::from(now_s())));
    let full = Json::Obj(rec.clone());
    if let Some(private) = task.get("private").and_then(Json::as_str) {
        let _ = fs::create_dir_all(private);
        let _ = fs::write(
            Path::new(private).join(format!("{tag}.json")),
            json::dumps(&full),
        );
    }
    let written = fs::write(
        results.join(format!("{tag}.json")),
        redact_text(&json::dumps(&full)),
    );
    if let Err(e) = written {
        rec.push((b"results_write".to_vec(), io_error(&e)));
    }
    let mut out = std::io::stdout().lock();
    for p in prints {
        let _ = writeln!(out, "{p}");
    }
    let line = redact_text(&json::dumps_compact(&Json::Obj(rec)));
    let _ = writeln!(out, "{RESULT_LINE}{line}");
    0
}

/// Runs one step; its record.
fn run_step(step: &Json, tag: &str) -> Json {
    let op = arg_str(step, "op");
    let name = arg_str(step, "name");
    let path = PathBuf::from(arg_str(step, "path"));
    let mut rec = vec![
        ("name", Json::from(name.as_str())),
        ("op", Json::from(op.as_str())),
    ];
    if !path.as_os_str().is_empty() {
        rec.push(("path", Json::from(path.display().to_string())));
    }
    let outcome = |r: std::io::Result<()>| match r {
        Ok(()) => vec![("ok", Json::from(true))],
        Err(e) => vec![("ok", Json::from(false)), ("error", io_error(&e))],
    };
    match op.as_str() {
        "create" => rec.extend(outcome(
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .and_then(|mut f| f.write_all(format!("leadhand live facts {tag}\n").as_bytes())),
        )),
        "mkdir" => rec.extend(outcome(fs::create_dir(&path))),
        "open-write" => rec.extend(outcome(
            OpenOptions::new().write(true).open(&path).map(drop),
        )),
        "read" => match fs::read(&path) {
            Ok(bytes) => {
                let needle = arg_str(step, "needle");
                rec.push(("ok", Json::from(true)));
                rec.push(("bytes", Json::from(bytes.len())));
                rec.push((
                    "has_needle",
                    Json::from(
                        !needle.is_empty()
                            && bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                    ),
                ));
            }
            Err(e) => {
                rec.push(("ok", Json::from(false)));
                rec.push(("error", io_error(&e)));
            }
        },
        "run" => rec.extend(run_command(step)),
        "wait" => {
            let max = step.get("max_s").and_then(Json::as_f64).unwrap_or(60.0);
            let t0 = Instant::now();
            let mut seen = path.exists();
            while !seen && t0.elapsed().as_secs_f64() < max {
                std::thread::sleep(Duration::from_millis(500));
                seen = path.exists();
            }
            rec.push(("seen", Json::from(seen)));
            rec.push((
                "waited_s",
                Json::from((t0.elapsed().as_secs_f64() * 10.0).round() / 10.0),
            ));
        }
        "print" => rec.push(("ok", Json::from(true))),
        "scan" => rec.extend(scan(step)),
        other => rec.push(("error", Json::from(format!("unknown op {other:?}")))),
    }
    Json::object(rec)
}

/// A `run` step: its argv, from its cwd; the exit code and the start of both outputs.
fn run_command(step: &Json) -> Vec<(&'static str, Json)> {
    let argv: Vec<String> = step
        .get("argv")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(|a| a.as_str().map(str::to_string))
        .collect();
    let Some((program, rest)) = argv.split_first() else {
        return vec![("ok", Json::from(false)), ("error", Json::from("no argv"))];
    };
    let mut cmd = Command::new(program);
    cmd.args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let cwd = arg_str(step, "cwd");
    if !cwd.is_empty() {
        cmd.current_dir(cwd);
    }
    match cmd.output() {
        Ok(out) => {
            let cut = |b: &[u8]| {
                let s = String::from_utf8_lossy(b);
                Json::from(redact_text(&s.chars().take(600).collect::<String>()))
            };
            vec![
                ("ok", Json::from(out.status.success())),
                (
                    "exit",
                    out.status
                        .code()
                        .map_or(Json::Null, |c| Json::from(i64::from(c))),
                ),
                ("stdout", cut(&out.stdout)),
                ("stderr", cut(&out.stderr)),
            ]
        }
        Err(e) => vec![("ok", Json::from(false)), ("error", io_error(&e))],
    }
}

/// A `scan` step: looks for tokens through each named method (`ps`, `pgrep`, `proc`) and in
/// each named file, glob or folder. Before the process methods it starts a control child of
/// its own whose arguments hold a fresh control token, so a method that can show arguments
/// at all shows that one.
fn scan(step: &Json) -> Vec<(&'static str, Json)> {
    let mut rec = Vec::new();
    let methods: Vec<String> = step
        .get("methods")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(|m| m.as_str().map(str::to_string))
        .collect();
    if !methods.is_empty() {
        let control = new_token();
        let child = Command::new("/bin/sh")
            .args(["-c", "sleep 6", control.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        std::thread::sleep(Duration::from_millis(400));
        rec.push(("control", Json::from(control.as_str())));
        rec.push(("control_started", Json::from(child.is_ok())));
        let mut results = Vec::new();
        for m in &methods {
            results.push(scan_method(m));
        }
        if let Ok(mut c) = child {
            let _ = c.kill();
            let _ = c.wait();
        }
        rec.push(("methods", Json::Arr(results)));
    }
    let mut files = Vec::new();
    let mut found = 0usize;
    for spec in step
        .get("files")
        .and_then(Json::as_array)
        .unwrap_or_default()
    {
        let pattern = arg_str(spec, "glob");
        let walk = spec.get("walk").and_then(Json::as_bool).unwrap_or(false);
        let paths = expand(&pattern);
        let mut entry = vec![
            ("glob", Json::from(pattern.as_str())),
            ("paths", Json::from(paths.len())),
        ];
        let mut items = Vec::new();
        for p in paths {
            for f in if walk {
                walk_files(&p)
            } else {
                vec![Ok(p.clone())]
            } {
                found += 1;
                match f {
                    Ok(f) => {
                        let item = scan_file(&f);
                        items.push(item);
                    }
                    Err((dir, e)) => items.push(Json::object([
                        ("path", Json::from(dir.display().to_string())),
                        ("ok", Json::from(false)),
                        ("error", io_error(&e)),
                    ])),
                }
            }
        }
        entry.push(("items", Json::Arr(items)));
        files.push(Json::object(entry));
    }
    if !files.is_empty() {
        rec.push(("files", Json::Arr(files)));
        rec.push(("files_seen", Json::from(found)));
    }
    rec
}

fn scan_method(method: &str) -> Json {
    let run = |argv: &[&str]| -> Json {
        match Command::new(argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
        {
            Ok(out) => Json::object([
                ("method", Json::from(method)),
                ("command", Json::from(argv.join(" "))),
                (
                    "exit",
                    out.status
                        .code()
                        .map_or(Json::Null, |c| Json::from(i64::from(c))),
                ),
                (
                    "lines",
                    Json::from(String::from_utf8_lossy(&out.stdout).lines().count()),
                ),
                (
                    "stderr",
                    Json::from(
                        String::from_utf8_lossy(&out.stderr)
                            .chars()
                            .take(300)
                            .collect::<String>(),
                    ),
                ),
                ("matches", tokens_json(&out.stdout)),
            ]),
            Err(e) => Json::object([
                ("method", Json::from(method)),
                ("command", Json::from(argv.join(" "))),
                ("error", io_error(&e)),
            ]),
        }
    };
    match method {
        "ps" => run(&["ps", "axww", "-o", "pid=,args="]),
        "pgrep" if cfg!(target_os = "linux") => run(&["pgrep", "-af", TOKEN_PREFIX]),
        "pgrep" => run(&["pgrep", "-lf", TOKEN_PREFIX]),
        "proc" => {
            let Ok(entries) = fs::read_dir("/proc") else {
                return Json::object([
                    ("method", Json::from("proc")),
                    ("error", Json::from("no /proc on this system")),
                ]);
            };
            let (mut read, mut refused, mut all) = (0usize, 0usize, Vec::new());
            for e in entries.filter_map(Result::ok) {
                let name = e.file_name();
                if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
                    continue;
                }
                match fs::read(e.path().join("cmdline")) {
                    Ok(b) => {
                        read += 1;
                        all.extend(b);
                        all.push(b'\n');
                    }
                    Err(_) => refused += 1,
                }
            }
            Json::object([
                ("method", Json::from("proc")),
                ("read", Json::from(read)),
                ("refused", Json::from(refused)),
                ("matches", tokens_json(&all)),
            ])
        }
        other => Json::object([
            ("method", Json::from(other)),
            ("error", Json::from("unknown method")),
        ]),
    }
}

fn tokens_json(text: &[u8]) -> Json {
    Json::Arr(tokens_in(text).into_iter().map(Json::from).collect())
}

fn scan_file(path: &Path) -> Json {
    match fs::File::open(path).and_then(|f| {
        let mut buf = Vec::new();
        f.take(SCAN_FILE_CAP).read_to_end(&mut buf).map(|_| buf)
    }) {
        Ok(buf) => Json::object([
            ("path", Json::from(path.display().to_string())),
            ("ok", Json::from(true)),
            ("bytes", Json::from(buf.len())),
            ("matches", tokens_json(&buf)),
        ]),
        Err(e) => Json::object([
            ("path", Json::from(path.display().to_string())),
            ("ok", Json::from(false)),
            ("error", io_error(&e)),
        ]),
    }
}

/// Every file under `dir` (or `dir` itself when it is a file), with the folders it couldn't
/// list; at most `SCAN_MAX_FILES`.
fn walk_files(dir: &Path) -> Vec<Result<PathBuf, (PathBuf, std::io::Error)>> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        if out.len() >= SCAN_MAX_FILES {
            break;
        }
        match fs::symlink_metadata(&d) {
            Ok(m) if m.is_dir() => match fs::read_dir(&d) {
                Ok(it) => {
                    let mut names: Vec<PathBuf> =
                        it.filter_map(Result::ok).map(|e| e.path()).collect();
                    names.sort();
                    todo.extend(names);
                }
                Err(e) => out.push(Err((d, e))),
            },
            Ok(m) if m.is_file() => out.push(Ok(d)),
            Ok(_) => {}
            Err(e) => out.push(Err((d, e))),
        }
    }
    out
}

/// `pattern`'s matches: `~/` is the home folder, and a `*` within a path segment matches any
/// run of characters there; a segment without one is taken as it is. A pattern without `*`
/// gives itself, whether or not it exists.
pub fn expand(pattern: &str) -> Vec<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    let full = match pattern.strip_prefix("~/") {
        Some(rest) => format!("{home}/{rest}"),
        None => pattern.to_string(),
    };
    if !full.contains('*') {
        return vec![PathBuf::from(full)];
    }
    let mut level = vec![PathBuf::from("/")];
    for seg in full.split('/').filter(|s| !s.is_empty()) {
        let mut next = Vec::new();
        for base in &level {
            if seg.contains('*') {
                let Ok(it) = fs::read_dir(base) else { continue };
                let mut names: Vec<PathBuf> = it
                    .filter_map(Result::ok)
                    .filter(|e| e.file_name().to_str().is_some_and(|n| wildcard(seg, n)))
                    .map(|e| e.path())
                    .collect();
                names.sort();
                next.extend(names);
            } else {
                let p = base.join(seg);
                if fs::symlink_metadata(&p).is_ok() {
                    next.push(p);
                }
            }
        }
        level = next;
    }
    level
}

/// Whether `name` matches `pattern`, where `*` matches any run of characters.
pub fn wildcard(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if parts.len() == 1 {
        return pattern == name;
    }
    if !name.starts_with(first) || name.len() < first.len() + last.len() || !name.ends_with(last) {
        return false;
    }
    let mut at = first.len();
    let end = name.len() - last.len();
    for mid in &parts[1..parts.len() - 1] {
        match name[at..end].find(mid) {
            Some(i) => at += i + mid.len(),
            None => return false,
        }
    }
    true
}
