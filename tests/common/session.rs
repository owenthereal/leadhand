//! A supervisor session the launcher recorded, with the test process standing in for its
//! `claude` (spec 1.6, "The session must be the recorded one").
//!
//! A command that carries a run directory (`LEADHAND_RUN_DIR`) acts only for the session the
//! launcher recorded for that run: holder.json must name a supervisor that is alive, with its
//! recorded start time, and is one of the command's ancestors. So a test that runs the binary
//! as a command of a supervisor's session first records the test process itself as that
//! supervisor, in a holder.json written as the launcher writes one; every binary the test
//! starts is then its child. `FakeSupervisor::as_session` does this and returns the `Session`:
//! the environment such a command carries, and a way to run one.
//!
//! In a guarded run (spec 1.6) a session's command needs the run guard's approval besides: a
//! token, the last of its arguments, that names the stamp the guard's hook wrote for exactly
//! the rest of them. `stamped` writes the stamp the hook would have written and runs the
//! command with its token; its run need only be marked guarded, by a `launched` event with
//! `guard: "on"` (`FakeSupervisor::guarded`). `through_hook` gives the call to the real hook
//! (`guard`), as Claude Code gives a session's Bash call, then runs the command the hook
//! rewrote; its run is one a guarded launch started (`LaunchWorld::guarded_session`), whose
//! settings the hook reads.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use super::json::{self, Json};
use super::rundir::RunPaths;
use super::{Env, Out, TIMEOUT, bin, cli, cli_with, run_argv, start_time};

/// The session ID a session's guarded calls carry when its environment sets none, as Claude
/// Code sets `CLAUDE_CODE_SESSION_ID` for its Bash calls.
pub const SESSION_ID: &str = "33333333-3333-4333-8333-333333333333";

/// A recorded session: the environment its commands carry, and the folder they run from.
pub struct Session {
    env: Env,
    cwd: PathBuf,
    paths: RunPaths,
    /// How many calls the hook was given, which names each call's tool use.
    calls: AtomicU32,
}

impl Session {
    /// Records the test process as the launcher and the supervisor of the run at `paths`
    /// (run ID `run_id`), with a new launch nonce, in a holder.json in the launcher's form;
    /// its commands carry `env` with `LEADHAND_RUN_DIR` and `LEADHAND_RUN_ID` set, and run
    /// from `cwd`.
    #[track_caller]
    pub(super) fn recorded(paths: &RunPaths, run_id: &str, env: &Env, cwd: &Path) -> Session {
        let me = i32::try_from(std::process::id()).expect("a pid");
        let start = start_time(me).expect("the test process's own start time");
        let holder = Json::object([
            ("run_id", Json::from(run_id)),
            ("launcher_pid", Json::from(me)),
            ("launcher_start", Json::from(start.as_str())),
            ("supervisor_pid", Json::from(me)),
            ("supervisor_start", Json::from(start.as_str())),
            ("started_at", Json::from("2026-11-10T00:00:00.000Z")),
            ("launch", Json::from(launch_nonce())),
        ]);
        fs::write(&paths.holder, json::dumps_indent(&holder, 2) + "\n")
            .unwrap_or_else(|e| panic!("writing {}: {e}", paths.holder.display()));
        Session::of(paths, run_id, env, cwd)
    }

    /// The session of the guarded launch that started the run at `paths` (run ID `run_id`),
    /// which has ended: its `holder.json`, as the launch left it, is made to name the test
    /// process as the launcher and the supervisor, its launch nonce kept. Its commands carry
    /// `env` with `LEADHAND_RUN_DIR` and `LEADHAND_RUN_ID` set, and run from `cwd`.
    #[track_caller]
    pub(super) fn launched(paths: &RunPaths, run_id: &str, env: &Env, cwd: &Path) -> Session {
        let me = i32::try_from(std::process::id()).expect("a pid");
        let start = start_time(me).expect("the test process's own start time");
        let bytes = fs::read(&paths.holder)
            .unwrap_or_else(|e| panic!("reading {}: {e}", paths.holder.display()));
        let Json::Obj(pairs) = json::parse(&bytes) else {
            panic!("{} holds no object", paths.holder.display());
        };
        let names_me = |key: &[u8]| match key {
            b"launcher_pid" | b"supervisor_pid" => Some(Json::from(me)),
            b"launcher_start" | b"supervisor_start" => Some(Json::from(start.as_str())),
            _ => None,
        };
        let pairs = pairs
            .into_iter()
            .map(|(key, value)| {
                let value = names_me(&key).unwrap_or(value);
                (key, value)
            })
            .collect();
        fs::write(
            &paths.holder,
            json::dumps_indent(&Json::Obj(pairs), 2) + "\n",
        )
        .unwrap_or_else(|e| panic!("writing {}: {e}", paths.holder.display()));
        Session::of(paths, run_id, env, cwd)
    }

    fn of(paths: &RunPaths, run_id: &str, env: &Env, cwd: &Path) -> Session {
        let mut env = env.clone();
        env.set("LEADHAND_RUN_DIR", &paths.root)
            .set("LEADHAND_RUN_ID", run_id);
        Session {
            env,
            cwd: cwd.to_path_buf(),
            paths: paths.clone(),
            calls: AtomicU32::new(0),
        }
    }

    /// The environment a command of this session carries.
    pub fn env(&self) -> &Env {
        &self.env
    }

    /// The binary with `args`, as a command of this session: in its environment, from its
    /// folder, with no stdin and the 120 s timeout.
    #[track_caller]
    pub fn cli(&self, args: &[&OsStr]) -> Out {
        cli(args, &self.env, &self.cwd)
    }

    /// The session's ID: its environment's `CLAUDE_CODE_SESSION_ID`, else `SESSION_ID`.
    pub fn session_id(&self) -> String {
        let set = self.env.get("CLAUDE_CODE_SESSION_ID");
        set.map_or(SESSION_ID.to_string(), |id| {
            id.to_string_lossy().into_owned()
        })
    }

    /// The environment a guarded call of this session carries: the session's, with
    /// `CLAUDE_CODE_SESSION_ID` set to its ID.
    pub fn call_env(&self) -> Env {
        self.env.with("CLAUDE_CODE_SESSION_ID", self.session_id())
    }

    /// Writes the stamp the run guard's hook writes when it approves the binary with `args`
    /// as this session's call (`guard/stamps/<SHA-256 of the token>.json`, the owner's alone):
    /// for the run's ID (`run.json`), the launch `holder.json` names, the session's ID and
    /// the arguments, approved now by the session's clock. `fields` replace the stamp's own
    /// by name. `guard/stamps/` and `guard/used/` are made when they aren't there, as a guarded
    /// launch makes them. Returns the token: 64 hex digits from /dev/urandom.
    #[track_caller]
    pub fn stamp_with(&self, args: &[&OsStr], fields: &[(&str, Json)]) -> String {
        let field_of = |path: &Path, key: &str| -> Json {
            let bytes =
                fs::read(path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
            let value = json::parse(&bytes).get(key).cloned();
            value.unwrap_or_else(|| panic!("{} has no {key}", path.display()))
        };
        let mut argv = vec![Json::Str(json::from_os(
            bin().as_os_str().as_encoded_bytes(),
        ))];
        argv.extend(
            args.iter()
                .map(|a| Json::Str(json::from_os(a.as_encoded_bytes()))),
        );
        let mut stamp: Vec<(&str, Json)> = vec![
            ("tool_use_id", Json::from("toolu_stamped")),
            ("run_id", field_of(&self.paths.run_json, "run_id")),
            ("launch", field_of(&self.paths.holder, "launch")),
            ("session_id", Json::from(self.session_id().as_str())),
            ("argv", Json::Arr(argv)),
            ("at", Json::Num(json::json_float(self.now()))),
        ];
        for (key, value) in fields {
            let at = stamp.iter().position(|(k, _)| k == key);
            stamp[at.unwrap_or_else(|| panic!("a stamp has no {key}"))].1 = value.clone();
        }
        let token = random_hex(32);
        let digest: String = Sha256::digest(token.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let guard = self.paths.root.join("guard");
        for folder in ["stamps", "used"] {
            fs::create_dir_all(guard.join(folder)).unwrap();
        }
        let file = guard.join("stamps").join(format!("{digest}.json"));
        let text = json::dumps_indent(&Json::object(stamp), 2) + "\n";
        fs::write(&file, text).unwrap_or_else(|e| panic!("writing {}: {e}", file.display()));
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        token
    }

    /// `stamp_with`, the stamp as the hook writes it.
    #[track_caller]
    pub fn stamp(&self, args: &[&OsStr]) -> String {
        self.stamp_with(args, &[])
    }

    /// The binary with `args`, then `--guard-token` and `token`, as a guarded call of this
    /// session (`call_env`), from its folder.
    #[track_caller]
    pub fn with_token(&self, args: &[&OsStr], token: &str) -> Out {
        let mut argv = args.to_vec();
        argv.extend([OsStr::new("--guard-token"), OsStr::new(token)]);
        cli(&argv, &self.call_env(), &self.cwd)
    }

    /// The binary with `args` as a guarded call this session's hook approved: its stamp
    /// written (`stamp`), then the call made with its token.
    #[track_caller]
    pub fn stamped(&self, args: &[&OsStr]) -> Out {
        self.with_token(args, &self.stamp(args))
    }

    /// The command line the run guard's hook (`guard`, run as this test process's child, as
    /// `holder.json` must have it) returns when it approves the CLI with `args` as this
    /// session's Bash call: the CLI as the launch's settings name it, then `args`, each word
    /// quoted where a shell needs it, then `--guard-token` and its token. Panics unless the
    /// hook approves it.
    #[track_caller]
    pub fn approve(&self, args: &[&OsStr]) -> String {
        let settings = self.paths.root.join("guard/settings.json");
        let bytes =
            fs::read(&settings).unwrap_or_else(|e| panic!("reading {}: {e}", settings.display()));
        let parsed = json::parse(&bytes);
        let exclusion = parsed
            .get("sandbox")
            .and_then(|s| s.get("excludedCommands"));
        let cli = exclusion
            .and_then(|e| e.as_array()?.first()?.as_str()?.strip_suffix(" *"))
            .unwrap_or_else(|| panic!("{} names no CLI", settings.display()));
        let mut words = vec![quoted(cli)];
        words.extend(
            args.iter()
                .map(|a| quoted(a.to_str().expect("UTF-8 arguments"))),
        );
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let id = format!("toolu_session_{n}");
        let r = self.hook("PreToolUse", "Bash", &id, &bash(&words.join(" ")), &[]);
        let decision = json::try_parse(&r.stdout).ok().and_then(|out| {
            let rewritten = out
                .get("hookSpecificOutput")?
                .get("updatedInput")?
                .get("command")?;
            rewritten.as_str().map(str::to_string)
        });
        match decision {
            Some(command) if r.code == 0 => command,
            _ => panic!("the hook did not approve the call\n{r}"),
        }
    }

    /// The run guard's hook (`guard`, run as this test process's child, as `holder.json` must
    /// have it), given the supervisor's call of `tool` with `tool_input` (a Bash call's:
    /// `bash`) at `event`, as Claude Code gives it in this session: with the call ID
    /// `tool_use_id`, and the input's other top-level fields `extra` (a PostToolUse's
    /// `tool_response`, say).
    #[track_caller]
    pub fn hook(
        &self,
        event: &str,
        tool: &str,
        tool_use_id: &str,
        tool_input: &Json,
        extra: &[(&str, Json)],
    ) -> Out {
        let session = self.session_id();
        let transcript = format!("/h/.claude/projects/ws/{session}.jsonl");
        let mut input = vec![
            ("session_id", Json::from(session.as_str())),
            ("transcript_path", Json::from(transcript.as_str())),
            (
                "cwd",
                Json::Str(json::from_os(self.cwd.as_os_str().as_encoded_bytes())),
            ),
            ("permission_mode", Json::from("auto")),
            ("agent_type", Json::from("leadhand:supervisor")),
            ("hook_event_name", Json::from(event)),
            ("tool_name", Json::from(tool)),
            ("tool_input", tool_input.clone()),
            ("tool_use_id", Json::from(tool_use_id)),
        ];
        input.extend(extra.iter().map(|(k, v)| (*k, v.clone())));
        let stdin = json::dumps(&Json::object(input));
        cli_with(
            &[OsStr::new("guard")],
            &self.call_env(),
            &self.cwd,
            Some(&stdin),
            TIMEOUT,
        )
    }

    /// `command`, a command line, as this session's Bash call runs one: by `/bin/sh`, which
    /// stays the command's parent, as a guarded call (`call_env`), from its folder.
    #[track_caller]
    pub fn line(&self, command: &str) -> Out {
        let script = format!("{command}\nstatus=$?; exit \"$status\"");
        let argv = [OsStr::new("/bin/sh"), OsStr::new("-c"), OsStr::new(&script)];
        run_argv(&argv, &self.call_env(), &self.cwd, None, TIMEOUT)
    }

    /// The CLI with `args` as a call of this session the run guard's hook approved: the
    /// command line the hook rewrote (`approve`), run as the session runs one (`line`).
    #[track_caller]
    pub fn through_hook(&self, args: &[&OsStr]) -> Out {
        self.line(&self.approve(args))
    }

    /// The time by the session's clock, in seconds since the epoch: now, shifted by its
    /// `LEADHAND_TEST_CLOCK_OFFSET`.
    pub fn now(&self) -> f64 {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let offset = self.env.get("LEADHAND_TEST_CLOCK_OFFSET").map_or(0.0, |v| {
            let text = v.to_str().expect("a UTF-8 clock offset").trim();
            text.parse().expect("a clock offset in seconds")
        });
        now.as_secs_f64() + offset
    }
}

/// A Bash call's `tool_input`: `command`, as Claude Code gives it.
pub fn bash(command: &str) -> Json {
    Json::object([
        ("command", Json::from(command)),
        ("description", Json::from("Run it")),
    ])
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

/// A launch nonce as the launcher makes one: 32 lowercase hex digits from /dev/urandom.
#[track_caller]
fn launch_nonce() -> String {
    random_hex(16)
}

/// `n` bytes from /dev/urandom, as lowercase hex digits.
#[track_caller]
fn random_hex(n: usize) -> String {
    let mut bytes = vec![0u8; n];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .expect("reading /dev/urandom");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
