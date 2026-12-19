//! Launcher scenarios: `run`, which owns a run and starts its Claude Code supervisor, and
//! `launch-line`, which prints the command that does.
//!
//! The Rust form of the Python contract suite's `contract_launch` (converted from Python's
//! `test_launch`, with the self-path hook of Python's `test_test_hooks`). Every scenario runs on a
//! run that `start` made (one card, a worktree workspace, the supervisor route `sonnet low` in the
//! run's config.json), with the Rust fake `claude` as the `claude` found on PATH: the world is
//! `common::launch_world::World`. It reads what the launch leaves: the fake's log (its argv,
//! working directory, LEADHAND_* environment, pid and parent, and the signals it got), holder.json,
//! events.jsonl, run.lock (by taking the flock itself), exit codes and stderr.
//!
//! Spec contract item 11 (the `claude` argument order, environment, working directory, first
//! message and settings overlay) and item 12 (every lock is flock(2) on the same files): a
//! test that holds run.lock holds it with flock, as another leadhand process would.
//!
//! Where the binary passes or prints its own path (LEADHAND_CLI, the first message, the
//! sandbox exclusion, the launch line) the path is compared by resolved file (ruling S1-R11);
//! the rest of the text exactly. `launch-line` prints bare `leadhand` in Rust when the
//! `leadhand` on PATH is the binary itself, so the world's PATH holds no such `leadhand`.
//!
//! Tests run in parallel (S3-R19). The tests whose assertions rest on wall-clock budgets hold
//! `common::serial()` for their whole run, each naming its group in a comment: the 3 s
//! supervisor that must outlive its killed launcher while the test relaunches, signal
//! forwarding, and keep-awake beside a 1 s supervisor.

#[macro_use]
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::json::Json;
use common::launch_world::{
    AGENT, FIRST_MESSAGE_END, LOGGING_TOOL, RunOpts, SPACES_WARNING_TAIL, SUPERVISOR_ROUTE, WAIT,
    World,
};
use common::{names_bin, names_bin_between, os_vec, path_str, realpath, shlex_join, str_vec};

/// The first message names the run and the binary (by resolved file), then the skill.
fn first_message_ok(text: &str, run_dir: &Path) -> bool {
    names_bin_between(
        text,
        &format!(
            "Run the leadhand deck in {}. leadhand CLI: ",
            run_dir.display()
        ),
        FIRST_MESSAGE_END,
    )
}

/// The settings overlay is `{"sandbox": {"excludedCommands": ["<the binary> *"]}}`.
#[track_caller]
fn settings_ok(settings_json: &str) {
    let settings = common::jv(settings_json);
    assert_eq!(settings.keys(), ["sandbox"]);
    assert_eq!(settings["sandbox"].keys(), ["excludedCommands"]);
    let entries = settings["sandbox"]["excludedCommands"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(
        names_bin_between(entries[0].as_str().unwrap(), "", " *"),
        "{entries:?}"
    );
}

/// argv[0] is the `claude` found on PATH: the fake.
#[track_caller]
fn claude_ok(w: &World, argv0: &str) {
    assert_eq!(
        realpath(Path::new(argv0)),
        realpath(&w.sup.env.fakes().join("claude"))
    );
}

// --------------------------------------------------------------------------
// argv, settings, first message

mod argv {
    use super::*;

    /// Without --plugin-dir: the settings overlay, the supervisor agent, the route's model
    /// and effort, auto mode, then the first message. Covers P1.
    #[test]
    fn test_argv_order_and_auto_mode() {
        let w = World::new();
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        let argv = w.argv(1);
        claude_ok(&w, &argv[0]);
        let (settings, last) = (argv[2].as_str(), argv.last().unwrap().as_str());
        assert_eq!(
            argv[1..],
            str_vec(&[
                "--settings",
                settings,
                "--agent",
                AGENT,
                "--model",
                "sonnet",
                "--effort",
                "low",
                "--permission-mode",
                "auto",
                last
            ])
        );
        settings_ok(settings);
        assert!(first_message_ok(last, &w.run_dir), "{last}");
    }

    /// A run whose configuration snapshot (config.json) has no supervisor role: the bare
    /// argv, with neither --model nor --effort.
    #[test]
    fn test_no_supervisor_route_means_no_model_or_effort() {
        let w = World::new();
        let config = w.run_dir.join("config.json");
        let mut data = common::read_json(&config);
        let Json::Obj(roles) = common::dispatch_world::at(&mut data, &["roles"]) else {
            panic!("config.json has no roles object");
        };
        let before = roles.len();
        roles.retain(|(k, _)| k != b"supervisor");
        assert!(roles.len() < before, "config.json has no supervisor role"); // Python's `del` raises
        fs::write(&config, common::json::dumps_indent(&data, 2) + "\n").unwrap();
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        let argv = w.argv(1);
        claude_ok(&w, &argv[0]);
        let (settings, last) = (argv[2].as_str(), argv.last().unwrap().as_str());
        assert_eq!(
            argv[1..],
            str_vec(&[
                "--settings",
                settings,
                "--agent",
                AGENT,
                "--permission-mode",
                "auto",
                last
            ])
        );
        settings_ok(settings);
        assert!(first_message_ok(last, &w.run_dir), "{last}");
    }

    /// Covers P1 and P5 (the settings overlay's CLI exclusion).
    #[test]
    fn test_run_passes_supervisor_model_effort_and_cli_settings() {
        let w = World::new();
        let plugin = w.tmp.join("plugin dir");
        let r = w.run(&os_args!["--plugin-dir", plugin]);
        assert_eq!(r.code, 0, "{r}");
        let argv = w.argv(1);
        claude_ok(&w, &argv[0]);
        let i = argv
            .iter()
            .position(|a| a == "--settings")
            .expect("no --settings");
        let settings = argv[i + 1].as_str();
        settings_ok(settings);
        assert_eq!(
            argv[1..],
            str_vec(&[
                "--plugin-dir",
                path_str(&plugin),
                "--settings",
                settings,
                "--agent",
                AGENT,
                "--model",
                "sonnet",
                "--effort",
                "low",
                "--permission-mode",
                "auto",
                argv.last().unwrap()
            ])
        );
    }

    #[test]
    fn test_print_mode_adds_headless_stream_flags_before_the_prompt() {
        let w = World::new();
        let r = w.run(&os_args!["--print"]);
        assert_eq!(r.code, 0, "{r}");
        let argv = w.argv(1);
        let (settings, last) = (argv[2].as_str(), argv.last().unwrap().as_str());
        assert_eq!(
            argv[1..],
            str_vec(&[
                "--settings",
                settings,
                "--agent",
                AGENT,
                "--model",
                "sonnet",
                "--effort",
                "low",
                "--permission-mode",
                "auto",
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                last
            ])
        );
        assert!(first_message_ok(last, &w.run_dir), "{last}");
    }

    #[test]
    fn test_print_option_is_hidden_and_off_by_default() {
        let w = World::new();
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        assert!(!w.argv(1).iter().any(|a| a == "-p"));
        assert!(!w.argv(1).iter().any(|a| a == "--output-format"));
        let h = common::cli(&os_args!["run", "--help"], &w.env, &w.elsewhere).ok();
        assert!(h.stdout_text().contains("--plugin-dir"), "{h}");
        assert!(!h.stdout_text().contains("--print"), "{h}");
    }

    #[test]
    fn test_first_message_names_skill_invocation() {
        let w = World::new();
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        let last = w.argv(1).last().unwrap().clone();
        assert!(first_message_ok(&last, &w.run_dir), "{last}");
    }

    #[test]
    fn test_attended_use_warning_printed() {
        let w = World::new();
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        assert!(r.stderr_text().contains("attended"), "{r}");
        assert!(r.stderr_text().contains("excludedCommands"), "{r}");
    }

    /// Covers R28.
    #[test]
    fn test_cli_path_with_spaces_warns_sandbox_exclusion_may_not_match() {
        let w = World::new();
        // The CLI's own path, set through the testing hook as the Python test patched CLI_PATH.
        let r = w.run_with(
            &[],
            RunOpts {
                env: &[("LEADHAND_TEST_CLI", "/opt/lead hand/bin/leadhand")],
                ..RunOpts::default()
            },
        );
        assert_eq!(r.code, 0, "{r}");
        assert!(r.stderr_text().contains(SPACES_WARNING_TAIL), "{r}");
        let argv = w.argv(1);
        let i = argv.iter().position(|a| a == "--settings").unwrap();
        assert_json_eq!(
            common::jv(&argv[i + 1]),
            common::jv(r#"{"sandbox": {"excludedCommands": ["/opt/lead hand/bin/leadhand *"]}}"#)
        );
        let r = w.run_with(
            &[],
            RunOpts {
                env: &[("LEADHAND_TEST_CLI", "/opt/leadhand/bin/leadhand")],
                ..RunOpts::default()
            },
        );
        assert_eq!(r.code, 0, "{r}");
        assert!(!r.stderr_text().contains("may not match"), "{r}");
        let argv = w.argv(2);
        let i = argv.iter().position(|a| a == "--settings").unwrap();
        assert_json_eq!(
            common::jv(&argv[i + 1]),
            common::jv(r#"{"sandbox": {"excludedCommands": ["/opt/leadhand/bin/leadhand *"]}}"#)
        );
    }
}

// --------------------------------------------------------------------------
// run dir, cwd, environment, exit code

mod child {
    use super::*;

    #[test]
    fn test_supervisor_cwd_is_workspace_when_launched_elsewhere() {
        let w = World::new();
        let r = w.run_with(
            &[],
            RunOpts {
                target: Some(&w.paths.deck),
                cwd: Some(&w.elsewhere),
                ..RunOpts::default()
            },
        );
        assert_eq!(r.code, 0, "{r}");
        let start = &w.starts()[0];
        assert_eq!(
            realpath(Path::new(&start.rec["cwd"].as_os().unwrap())),
            realpath(&w.workspace)
        );
        let last = start.argv().last().unwrap().clone();
        assert!(
            last.contains(&format!(
                "Run the leadhand deck in {}.",
                w.run_dir.display()
            )),
            "{last}"
        );
    }

    /// Covers P3 (LEADHAND_RUN_ID reaches the supervisor's session).
    #[test]
    fn test_env_has_run_id_dir_and_cli() {
        let w = World::new();
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        let env = w.starts()[0].rec["env"].clone();
        assert_eq!(
            (&env["LEADHAND_RUN_ID"], &env["LEADHAND_RUN_DIR"]),
            (
                &Json::from(w.run_id.as_str()),
                &Json::from(path_str(&w.run_dir))
            )
        );
        let cli = env["LEADHAND_CLI"].as_str().unwrap_or_default();
        assert!(!cli.is_empty() && names_bin(cli), "{env}");
    }

    /// Covers R24.
    #[test]
    fn test_run_accepts_deck_md_path() {
        let w = World::new();
        let r = w.run_with(
            &[],
            RunOpts {
                target: Some(&w.paths.deck),
                ..RunOpts::default()
            },
        );
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(
            w.starts()[0].rec["env"]["LEADHAND_RUN_DIR"],
            path_str(&w.run_dir)
        );
    }

    #[test]
    fn test_not_a_run_is_an_error_and_starts_nothing() {
        let w = World::new();
        let r = w.run_with(
            &[],
            RunOpts {
                target: Some(&w.elsewhere),
                ..RunOpts::default()
            },
        );
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().contains("not a run"), "{r}");
        assert!(w.starts().is_empty());
    }

    #[test]
    fn test_child_exit_code_returned() {
        let w = World::new();
        let r = w.run_with(
            &[],
            RunOpts {
                env: &[("FAKE_CLAUDE_EXIT", "7")],
                ..RunOpts::default()
            },
        );
        assert_eq!(r.code, 7, "{r}");
        assert_eq!(w.starts().len(), 1);
    }

    #[test]
    fn test_a_worktree_run_launch_is_refused_while_the_repository_is_sparse() {
        let w = World::new();
        common::git::commit(&w.repo, &[("far/away.txt", "far\n")], "far");
        common::git::run_git(
            &w.repo,
            &["sparse-checkout", "set", "--no-cone", "/README.md"],
        );
        let r = w.run(&[]);
        assert_eq!(r.code, 1, "{r}");
        assert!(
            r.stderr_text()
                .contains("sparse checkouts are not supported"),
            "{r}"
        );
        assert!(w.starts().is_empty());
    }
}

// --------------------------------------------------------------------------
// launch-line

mod launch_line {
    use super::*;
    use common::one_line as line;

    #[test]
    fn test_launch_line_quotes_paths_with_spaces() {
        let w = World::new();
        let plugin = w.tmp.join("plugin dir");
        let deck = path_str(&w.paths.deck).to_string();
        let l = line(w.launch_line(&os_args![w.run_dir, "--plugin-dir", plugin]));
        assert!(
            common::is_bin_command(
                &l,
                "",
                &format!(
                    " {}",
                    shlex_join(&os_vec(&["run", &deck, "--plugin-dir", path_str(&plugin)]))
                )
            ),
            "{l}"
        );
        let l = line(w.launch_line(&os_args![deck]));
        assert!(
            common::is_bin_command(
                &l,
                "",
                &format!(" {}", shlex_join(&os_vec(&["run", &deck])))
            ),
            "{l}"
        );
    }

    #[test]
    fn test_launch_line_defaults_to_recorded_plugin_dir() {
        let w = World::new();
        let plugin = w.tmp.join("dev plugin");
        let deck = path_str(&w.paths.deck).to_string();
        let r = w.run(&os_args!["--plugin-dir", plugin]);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(w.holder()["plugin_dir"], path_str(&plugin));
        let l = line(w.launch_line(&os_args![w.run_dir]));
        assert!(
            common::is_bin_command(
                &l,
                "",
                &format!(
                    " {}",
                    shlex_join(&os_vec(&["run", &deck, "--plugin-dir", path_str(&plugin)]))
                )
            ),
            "{l}"
        );
        let other = w.tmp.join("other plugin");
        let l = line(w.launch_line(&os_args![deck, "--plugin-dir", other]));
        assert!(
            common::is_bin_command(
                &l,
                "",
                &format!(
                    " {}",
                    shlex_join(&os_vec(&["run", &deck, "--plugin-dir", path_str(&other)]))
                )
            ),
            "{l}"
        );
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        assert!(w.holder().get("plugin_dir").is_none(), "{}", w.holder());
        assert_eq!(w.holder()["supervisor_pid"], i64::from(w.starts()[1].pid));
    }
}

/// The testing hook LEADHAND_TEST_CLI (converted from Python's `test_test_hooks`): under
/// LEADHAND_TESTING=1 it takes the place of the binary's own path wherever the binary names
/// itself; without LEADHAND_TESTING=1 it is ignored.
mod self_path_hook {
    use super::*;

    const ROUTER: &str = "/x/router";

    /// Covers limit L4 (test hooks need LEADHAND_TESTING=1).
    #[test]
    fn test_self_path_override_is_honoured_only_under_leadhand_testing() {
        let w = World::new();
        let deck = path_str(&w.paths.deck).to_string();
        for (testing, honoured) in [("1", true), ("0", false)] {
            let env = w
                .env
                .with("LEADHAND_TESTING", testing)
                .with("LEADHAND_TEST_CLI", ROUTER);
            let r = common::cli(&os_args!["launch-line", w.run_dir], &env, &w.elsewhere).ok();
            let words = common::shlex_split(&r.stdout_text()).expect("a shell line");
            assert_eq!(
                words[1..],
                str_vec(&["run", &deck]),
                "testing={testing}: {r}"
            );
            if honoured {
                assert_eq!(words[0], ROUTER, "testing={testing}: {r}");
            } else {
                assert!(names_bin(&words[0]), "testing={testing}: {r}");
            }
        }
        // Without the hook, under LEADHAND_TESTING=1, the binary names itself.
        let line = w.launch_line(&os_args![w.run_dir]).ok().stdout_text();
        assert!(
            common::is_bin_command(
                &line[..line.len() - 1],
                "",
                &format!(" {}", shlex_join(&os_vec(&["run", &deck])))
            ),
            "{line}"
        );
    }

    #[test]
    fn test_launch_and_pause_name_the_override() {
        let w = World::new();
        let r = w.run_with(
            &[],
            RunOpts {
                env: &[("LEADHAND_TEST_CLI", ROUTER)],
                ..RunOpts::default()
            },
        );
        assert_eq!(r.code, 0, "{r}");
        let start = &w.starts()[0];
        let argv = start.argv();
        assert_eq!(
            argv.last().unwrap(),
            &format!(
                "Run the leadhand deck in {}. leadhand CLI: {ROUTER}{FIRST_MESSAGE_END}",
                w.run_dir.display()
            )
        );
        let i = argv.iter().position(|a| a == "--settings").unwrap();
        assert_json_eq!(
            common::jv(&argv[i + 1]),
            Json::object([(
                "sandbox",
                Json::object([("excludedCommands", Json::from(&[format!("{ROUTER} *")][..]))])
            )])
        );
        assert_eq!(start.rec["env"]["LEADHAND_CLI"], ROUTER);
        let r = common::cli(
            &os_args!["pause", w.run_dir],
            &w.env.with("LEADHAND_TEST_CLI", ROUTER),
            &w.elsewhere,
        )
        .ok();
        assert!(
            r.stdout_text().trim_end_matches('\n').ends_with(&format!(
                "Continue it later with: {ROUTER} run {}",
                common::shlex_quote(path_str(&w.run_dir))
            )),
            "{r}"
        );
    }
}

// --------------------------------------------------------------------------
// ownership: run.lock and holder.json

mod ownership {
    use super::*;
    use common::launch_world::{holder_of, now, snapshot, wait_for};
    use common::{Out, lockable, started_by};
    use rustix::process::{Pid, Signal, kill_process};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    /// The launch `r`, which took `took`, stopped the `claude` it started and recorded
    /// nothing: its error names that claude's pid, holder.json's path and `cause`; the pid is
    /// gone well before the fake's 30 s sleep would have ended; no holder.json was written,
    /// and the flock is free. The fake's log, if it got as far as a line, names that pid.
    #[track_caller]
    fn assert_stopped_unrecorded(w: &World, r: &Out, took: Duration, cause: &str) {
        let err = r.stderr_text();
        let head = "error: cannot record claude (pid ";
        let line = err
            .lines()
            .find(|l| l.starts_with(head))
            .unwrap_or_else(|| panic!("no `{head}` line: {r}"));
        let pid: i32 = line[head.len()..]
            .split(')')
            .next()
            .and_then(|p| p.parse().ok())
            .unwrap_or_else(|| panic!("no pid: {r}"));
        let rest = format!(") in {}, which was stopped: ", w.paths.holder.display());
        assert!(line.contains(&rest) && line.contains(cause), "{r}");
        assert!(
            took < Duration::from_secs(25),
            "the launch waited for claude: {took:?}"
        );
        assert!(
            started_by(pid, now()).is_none(),
            "claude (pid {pid}) still runs"
        );
        assert!(!w.paths.holder.exists(), "{}", w.holder());
        assert!(lockable(&w.paths.lock));
        for start in w.starts() {
            assert_eq!(start.pid, pid, "{}", start.rec);
        }
    }

    /// The flock is the launcher's alone (spec 1.10): killed with SIGKILL while its
    /// supervisor runs, the launcher leaves run.lock free, and holder.json alone refuses a
    /// relaunch while the supervisor it recorded lives; once that supervisor is stopped, a
    /// relaunch owns the run.
    #[test]
    fn test_a_relaunch_is_refused_while_the_recorded_supervisor_outlives_a_killed_launcher() {
        let mut w = World::new();
        let launcher = w.launcher_with(None, "60", &[]);
        let sup = w.wait_supervisor(1, Some(&launcher.proc));
        launcher.proc.kill();
        launcher.wait(WAIT);
        assert!(World::alive(&sup), "fake supervisor died early");
        assert!(
            lockable(&w.paths.lock),
            "the killed launcher's flock outlived it"
        );
        let r = w.run(&[]);
        assert_eq!(r.code, 3, "{r}");
        assert!(
            r.stderr_text().contains(&format!(
                "Run already in progress: supervisor pid {} since ",
                sup.pid
            )),
            "{r}"
        );
        assert_eq!(w.starts().len(), 1);
        kill_process(Pid::from_raw(sup.pid).unwrap(), Signal::TERM)
            .expect("the supervisor exited before the test stopped it");
        w.wait_gone(&sup);
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(w.starts().len(), 2);
    }

    #[test]
    fn test_a_corrupted_holder_refuses_relaunch_after_the_launcher_exits() {
        let mut w = World::new();
        let launcher = w.launcher_with(None, "60", &[]);
        let sup = w.wait_supervisor(1, Some(&launcher.proc));
        launcher.proc.kill();
        launcher.wait(WAIT);
        assert!(lockable(&w.paths.lock));
        for bytes in [b"{\"supervisor_pid\":".as_slice(), b"[]", b"\xff"] {
            std::fs::write(&w.paths.holder, bytes).unwrap();
            let r = w.run(&[]);
            assert_eq!(r.code, 3, "{r}");
            assert!(r.stderr_text().contains("holder.json"), "{r}");
            assert_eq!(std::fs::read(&w.paths.holder).unwrap(), bytes);
            assert_eq!(w.starts().len(), 1);
            assert!(World::alive(&sup), "the original supervisor died");
        }
        // Truly absent data keeps the existing unrecorded-session behavior.
        std::fs::remove_file(&w.paths.holder).unwrap();
        assert_eq!(w.run(&[]).code, 0);
        assert!(World::alive(&sup));
        kill_process(Pid::from_raw(sup.pid).unwrap(), Signal::TERM).unwrap();
        w.wait_gone(&sup);
    }

    /// A `claude` the launcher started but never recorded does not hold back a relaunch
    /// (spec 1.10: the launcher killed just after `claude` starts, before holder.json names
    /// it). Here the launcher is killed and holder.json is left naming an earlier launch's
    /// supervisor, which is gone: the unrecorded `claude` holds nothing of the run, so a
    /// relaunch owns it while that `claude` still runs.
    #[test]
    fn test_a_session_the_launcher_never_recorded_does_not_block_a_relaunch() {
        let mut w = World::new();
        let env = w.env.clone();
        let earlier = w.popen(&os_vec(&["true"]), &env);
        earlier.wait(WAIT);
        let launcher = w.launcher_with(None, "60", &[]);
        let sup = w.wait_supervisor(1, Some(&launcher.proc));
        launcher.proc.kill();
        launcher.wait(WAIT);
        w.write_holder(&Json::object([
            ("run_id", Json::from(w.run_id.as_str())),
            ("launcher_pid", Json::from(earlier.pid())),
            ("supervisor_pid", Json::from(earlier.pid())),
            ("supervisor_start", Json::from("long gone")),
            ("started_at", Json::from("2026-11-10T00:00:00.000Z")),
            ("launch", Json::from("0123456789abcdef0123456789abcdef")),
        ]));
        assert!(World::alive(&sup), "fake supervisor died early");
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(w.starts().len(), 2);
        assert!(
            World::alive(&sup),
            "the relaunch stopped the unrecorded supervisor"
        );
        kill_process(Pid::from_raw(sup.pid).unwrap(), Signal::KILL)
            .expect("the unrecorded supervisor exited before the test killed it");
        w.wait_gone(&sup);
    }

    /// A launch that cannot write holder.json (here: a read-only run folder) stops the
    /// `claude` it started and exits 1 naming why: a session it did not record could do
    /// nothing, and would not hold back a relaunch.
    #[test]
    fn test_a_launch_that_cannot_record_its_supervisor_stops_it() {
        let w = World::new();
        fs::write(&w.paths.lock, "").unwrap(); // the launcher opens it; it could not make it
        let mode = |bits| fs::set_permissions(&w.run_dir, fs::Permissions::from_mode(bits));
        mode(0o555).unwrap();
        let began = Instant::now();
        let r = w.run_with(
            &[],
            RunOpts {
                env: &[("FAKE_CLAUDE_SLEEP", "30")],
                ..RunOpts::default()
            },
        );
        let took = began.elapsed();
        mode(0o755).unwrap();
        assert_eq!(r.code, 1, "{r}");
        // EACCES, the same 13 on Linux and macOS, creating holder.json's temporary file.
        assert_stopped_unrecorded(&w, &r, took, "[Errno 13] ");
        // The run is not left held: once its folder can be written, it launches.
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
    }

    /// A launch that cannot read its supervisor's start time (the testing build's
    /// LEADHAND_TEST_PROC_TABLE=unreadable) never writes holder.json with a pid and no start,
    /// which would read as no supervisor (ruling S1-R20): it stops the `claude` it started
    /// and exits 1 naming why.
    #[test]
    fn test_a_launch_that_cannot_read_its_supervisors_start_stops_it() {
        let w = World::new();
        let began = Instant::now();
        let r = w.run_with(
            &[],
            RunOpts {
                env: &[
                    ("FAKE_CLAUDE_SLEEP", "30"),
                    ("LEADHAND_TEST_PROC_TABLE", "unreadable"),
                ],
                ..RunOpts::default()
            },
        );
        let took = began.elapsed();
        assert_eq!(r.code, 1, "{r}");
        assert_stopped_unrecorded(
            &w,
            &r,
            took,
            "the process table could not be read, so its start time is not known",
        );
    }

    #[test]
    fn test_refused_launch_changes_nothing() {
        let mut w = World::new();
        w.progress();
        let first = w.launcher();
        let sup = w.wait_supervisor(1, Some(&first.proc));
        assert_eq!(w.events("resumed").len(), 1);
        let before = snapshot(&w.run_dir);
        let r = w.run(&[]);
        assert_eq!(r.code, 3, "{r}");
        assert!(
            r.stderr_text().contains(&format!(
                "Run already in progress: supervisor pid {} since ",
                sup.pid
            )),
            "{r}"
        );
        assert!(
            r.stderr_text().contains(&format!("(run {})", w.run_id)),
            "{r}"
        );
        assert_eq!(snapshot(&w.run_dir), before);
        assert_eq!(w.starts().len(), 1);
        assert!(World::alive(&sup));
        World::stop(&first, Signal::TERM);
        w.finish(&first, WAIT);
    }

    #[test]
    fn test_cli_run_refusal_exits_3() {
        let mut w = World::new();
        let first = w.launcher();
        let sup = w.wait_supervisor(1, Some(&first.proc));
        let r = w.run_with(
            &[],
            RunOpts {
                target: Some(&w.paths.deck),
                ..RunOpts::default()
            },
        );
        assert_eq!(r.code, 3, "{r}");
        assert!(
            r.stderr_text().contains(&format!(
                "Run already in progress: supervisor pid {}",
                sup.pid
            )),
            "{r}"
        );
        World::stop(&first, Signal::TERM);
        w.finish(&first, WAIT);
    }

    /// A second launch stays out while the supervisor outlives its killed launcher. The flock
    /// went with the launcher, and no descriptor of it was inherited: holder.json, which names
    /// the live supervisor, is what keeps the second launch out (spec 1.10).
    #[test]
    fn test_lock_held_by_supervisor_after_launcher_killed() {
        let _serial = common::serial(); // group: the 3 s supervisor outliving its launcher
        let mut w = World::new();
        let launcher = w.launcher_with(None, "3", &[]);
        let sup = w.wait_supervisor(1, Some(&launcher.proc));
        launcher.proc.kill();
        launcher.wait(WAIT);
        assert!(World::alive(&sup), "fake supervisor died early");
        let r = w.run(&[]);
        assert_eq!(r.code, 3, "{r}");
        assert!(
            r.stderr_text()
                .contains(&format!("supervisor pid {}", sup.pid)),
            "{r}"
        );
        w.wait_gone(&sup);
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(w.starts().len(), 2);
    }

    /// Covers limit L3: a relaunch is refused while the recorded supervisor lives.
    #[test]
    fn test_recorded_live_supervisor_blocks_takeover() {
        let mut w = World::new();
        fs::write(&w.paths.lock, "").unwrap(); // stale: nobody holds the flock
        let env = w.env.clone();
        let live = w.popen(&os_vec(&["sleep", "60"]), &env);
        let start = wait_for("the live process", None, || started_by(live.pid(), now()));
        w.write_holder(&Json::object([
            ("run_id", Json::from(w.run_id.as_str())),
            ("launcher_pid", Json::from(1)),
            ("supervisor_pid", Json::from(live.pid())),
            ("supervisor_start", Json::from(start.as_str())),
            ("started_at", Json::from("2026-11-10T00:00:00.000Z")),
        ]));
        w.progress();
        let before = snapshot(&w.run_dir);
        let r = w.run(&[]);
        assert_eq!(r.code, 3, "{r}");
        assert!(
            r.stderr_text().contains(&format!(
                "Run already in progress: supervisor pid {} since 2026-11-10T00:00:00.000Z (run {})",
                live.pid(),
                w.run_id
            )),
            "{r}"
        );
        assert_eq!(snapshot(&w.run_dir), before);
        assert!(w.starts().is_empty());

        // The same pid with another start time is a reused pid, not the supervisor.
        w.write_holder(&w.holder_with("supervisor_start", "other".into()));
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(w.starts().len(), 1);
    }

    /// A relaunch is refused, and changes nothing, while the process table cannot tell
    /// whether the recorded supervisor still runs (the testing build's
    /// LEADHAND_TEST_PROC_TABLE=unreadable): whether it is in fact alive or long gone.
    #[test]
    fn test_a_supervisor_the_process_table_cannot_tell_about_blocks_takeover() {
        let mut w = World::new();
        fs::write(&w.paths.lock, "").unwrap(); // stale: nobody holds the flock
        let env = w.env.clone();
        let live = w.popen(&os_vec(&["sleep", "60"]), &env);
        let live_start = wait_for("the live process", None, || started_by(live.pid(), now()));
        let gone = w.popen(&os_vec(&["true"]), &env);
        gone.wait(WAIT);
        let unreadable = || RunOpts {
            env: &[("LEADHAND_TEST_PROC_TABLE", "unreadable")],
            ..RunOpts::default()
        };
        w.progress();
        // Recorded with no start time (ruling S1-R23) is not to be told either.
        for (pid, start) in [
            (live.pid(), Some(live_start.as_str())),
            (gone.pid(), Some("long gone")),
            (gone.pid(), None),
        ] {
            let start = start.map_or(Json::Null, Json::from);
            w.write_holder(&Json::object([
                ("run_id", Json::from(w.run_id.as_str())),
                ("launcher_pid", Json::from(1)),
                ("supervisor_pid", Json::from(pid)),
                ("supervisor_start", start),
                ("started_at", Json::from("2026-11-10T00:00:00.000Z")),
            ]));
            let before = snapshot(&w.run_dir);
            let r = w.run_with(&[], unreadable());
            assert_eq!(r.code, 3, "{r}");
            let refusal = format!(
                "cannot tell whether supervisor pid {pid} is still running (run {})\n",
                w.run_id
            );
            assert!(r.stderr_text().contains(&refusal), "{r}");
            assert!(!r.stderr_text().contains("Run already in progress"), "{r}");
            assert_eq!(snapshot(&w.run_dir), before);
            assert!(w.starts().is_empty());
        }
        // The control: with the table readable, the recorded supervisor is gone, and the
        // launch goes ahead.
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(w.starts().len(), 1);
    }

    #[test]
    fn test_resumed_appended_only_after_acquire() {
        // While another process holds run.lock the launch is refused and appends nothing;
        // once it owns the run, it appends `resumed`, once.
        let mut w = World::new();
        w.progress();
        let lock = w.paths.lock.clone();
        let held = w.hold(&lock);
        let kinds = w.kinds();
        let r = w.run(&[]);
        assert_eq!(r.code, 3, "{r}");
        assert_eq!(w.kinds(), kinds);
        assert!(w.starts().is_empty());
        w.release(held);
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        let resumed = w.events("resumed");
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0]["run_id"], w.run_id.as_str());
        let mut want = kinds.clone();
        want.extend(["launched".to_string(), "resumed".to_string()]);
        assert_eq!(w.kinds(), want);
    }

    #[test]
    fn test_first_launch_of_a_fresh_run_appends_no_resumed() {
        let w = World::new();
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(w.starts().len(), 1);
        assert_eq!(
            w.kinds(),
            ["run_started", "requires_leadhand_0_4", "launched"]
        );
    }

    /// Covers R7: the recorded start time is the process table's, read without `ps`.
    #[test]
    fn test_holder_records_launcher_and_supervisor() {
        let mut w = World::new();
        let launcher = w.launcher();
        let sup = w.wait_supervisor(1, Some(&launcher.proc));
        let h = w.holder();
        assert_eq!(h["run_id"], w.run_id.as_str());
        assert_eq!(h["launcher_pid"], i64::from(launcher.pid()));
        assert_eq!(h["supervisor_pid"], i64::from(sup.pid));
        // the process table's, via the fake's log
        assert_eq!(h["supervisor_start"].as_str(), sup.start.as_deref());
        assert!(
            h["started_at"].as_str().is_some_and(|t| !t.is_empty()),
            "{h}"
        );
        World::stop(&launcher, Signal::TERM);
        w.finish(&launcher, WAIT);
    }

    #[test]
    fn test_signals_forwarded_to_child() {
        let _serial = common::serial(); // group: signal forwarding
        let mut w = World::new();
        for sig in [Signal::TERM, Signal::INT] {
            let n = w.starts().len() + 1;
            let launcher = w.launcher();
            let sup = w.wait_supervisor(n, Some(&launcher.proc));
            World::stop(&launcher, sig);
            let r = w.finish(&launcher, WAIT);
            assert_eq!(r.code, 128 + sig.as_raw(), "{sig:?}: {r}");
            assert_eq!(w.signals(sup.pid), [i64::from(sig.as_raw())], "{sig:?}");
            w.wait_gone(&sup);
        }
        // The lock was released: a new launch owns the run.
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
    }

    #[test]
    fn test_busy_lock_with_dead_recorded_supervisor_says_not_running() {
        let mut w = World::new();
        let env = w.env.clone();
        let gone = w.popen(&os_vec(&["true"]), &env);
        gone.wait(WAIT);
        w.write_holder(&Json::object([
            ("run_id", Json::from(w.run_id.as_str())),
            ("launcher_pid", Json::from(gone.pid())),
            ("supervisor_pid", Json::from(gone.pid())),
            ("supervisor_start", Json::from("long gone")),
            ("started_at", Json::from("2026-11-10T00:00:00.000Z")),
        ]));
        let lock = w.paths.lock.clone();
        w.hold(&lock);
        let r = w.run(&[]);
        assert_eq!(r.code, 3, "{r}");
        assert!(
            r.stderr_text().contains(&format!(
                "lock held by another process (supervisor pid {} recorded, not running)",
                gone.pid()
            )),
            "{r}"
        );
        assert!(!r.stderr_text().contains("since"), "{r}");
        assert!(w.starts().is_empty());
    }

    #[test]
    fn test_another_runs_live_supervisor_does_not_hold_back_a_launch() {
        // The worktree counterpart of the in-place tests where another run of the same
        // repository was being supervised: ownership is per run, so a second worktree run of
        // the repository launches while the first run's supervisor lives and holds its own
        // run.lock.
        let mut w = World::new();
        let other = w.sup.start_new();
        assert_ne!(other, w.run_dir);
        let first = w.launcher();
        let sup = w.wait_supervisor(1, Some(&first.proc));
        let r = w.run_with(
            &[],
            RunOpts {
                target: Some(&other),
                ..RunOpts::default()
            },
        );
        assert_eq!(r.code, 0, "{r}");
        let second = w.starts()[1].clone();
        assert_eq!(second.rec["env"]["LEADHAND_RUN_DIR"], path_str(&other));
        assert_eq!(holder_of(&other)["supervisor_pid"], i64::from(second.pid));
        assert!(World::alive(&sup));
        assert!(!lockable(&w.paths.lock)); // still the first run's
        World::stop(&first, Signal::TERM);
        w.finish(&first, WAIT);
    }
}

// --------------------------------------------------------------------------
// The session must be the recorded one (spec 1.6): a command that carries a run directory
// acts only for the session the launcher recorded for that run

mod recorded_session {
    use super::*;
    use common::launch_world::snapshot;
    use common::{Out, cli};
    use rustix::process::Signal;
    use std::ffi::OsStr;

    /// The refusal of a command from a session the launcher did not record for its run.
    const NOT_RECORDED: &str = "error: refused: this session is not the one the launcher \
                                recorded for this run; start the run with the leadhand launch \
                                command\n";

    /// The binary with `args`, carrying the run's LEADHAND_RUN_DIR and LEADHAND_RUN_ID, set by
    /// hand: a command from this test's process, which holder.json does not name.
    #[track_caller]
    fn unrecorded(w: &World, args: &[&OsStr]) -> Out {
        let env = w
            .env
            .with("LEADHAND_RUN_DIR", &w.run_dir)
            .with("LEADHAND_RUN_ID", &w.run_id);
        cli(args, &env, &w.elsewhere)
    }

    #[test]
    fn test_a_cli_call_from_an_unrecorded_session_is_refused() {
        let mut w = World::new();
        let env = w.env.clone();
        let gone = w.popen(&os_vec(&["true"]), &env);
        gone.wait(WAIT);
        // No holder.json at all, then one from an earlier launch whose supervisor is gone.
        let earlier = Json::object([
            ("run_id", Json::from(w.run_id.as_str())),
            ("launcher_pid", Json::from(gone.pid())),
            ("supervisor_pid", Json::from(gone.pid())),
            ("supervisor_start", Json::from("long gone")),
            ("started_at", Json::from("2026-11-10T00:00:00.000Z")),
            ("launch", Json::from("0123456789abcdef0123456789abcdef")),
        ]);
        for holder in [None, Some(earlier)] {
            if let Some(holder) = &holder {
                w.write_holder(holder);
            }
            let before = snapshot(&w.run_dir);
            let run = w.run_dir.as_os_str();
            let calls: [&[&OsStr]; 4] = [
                &os_args!["next", run],
                &os_args!["status", run],
                &os_args!["pause", run],
                &os_args!["record", run, "park", "--card", "1", "--reason", "why"],
            ];
            for args in calls {
                let r = unrecorded(&w, args);
                assert_eq!(r.code, 1, "{r}");
                assert_eq!(r.stderr_text(), NOT_RECORDED, "{r}");
                assert_eq!(r.stdout_text(), "", "{r}");
            }
            assert_eq!(snapshot(&w.run_dir), before, "holder {holder:?}");
        }
        // `version`, and the detached `dispatch-runner`, are not a session's commands.
        let version = unrecorded(&w, &os_args!["version"]).ok();
        assert!(version.stdout_text().starts_with("leadhand "), "{version}");
        let runner = w.run_dir.join("workers/none");
        let r = unrecorded(&w, &os_args!["dispatch-runner", runner]);
        assert!(r.code != 0, "{r}");
        assert!(!r.stderr_text().contains("this session is not"), "{r}");
        // The control: the same call from the session the launcher recorded goes ahead.
        let session = w.sup.as_session();
        let a = session.cli(&os_args!["next", w.run_dir]).ok().json();
        assert_eq!(a["action"], "dispatch", "{a}");
    }

    /// holder.json names a live supervisor, recorded by a launch, that is not one of the
    /// caller's ancestors: the caller is not of its session.
    #[test]
    fn test_a_cli_call_from_a_session_an_earlier_launch_recorded_is_refused() {
        let mut w = World::new();
        let launcher = w.launcher_with(None, "60", &[]);
        let sup = w.wait_supervisor(1, Some(&launcher.proc));
        let before = snapshot(&w.run_dir);
        let r = unrecorded(&w, &os_args!["next", w.run_dir]);
        assert_eq!(r.code, 1, "{r}");
        assert_eq!(r.stderr_text(), NOT_RECORDED, "{r}");
        assert_eq!(r.stdout_text(), "", "{r}");
        assert_eq!(snapshot(&w.run_dir), before);
        assert!(World::alive(&sup));
        World::stop(&launcher, Signal::TERM);
        w.finish(&launcher, WAIT);
    }

    /// The process table cannot tell (the testing build's LEADHAND_TEST_PROC_TABLE=unreadable)
    /// whether the supervisor holder.json names still runs, or whose ancestor it is: refused,
    /// saying so, though the session is the recorded one.
    #[test]
    fn test_a_cli_call_whose_supervisor_the_process_table_cannot_tell_about_is_refused() {
        let mut w = World::new();
        let session = w.sup.as_session();
        let before = snapshot(&w.run_dir);
        let env = session.env().with("LEADHAND_TEST_PROC_TABLE", "unreadable");
        let r = cli(&os_args!["next", w.run_dir], &env, &w.elsewhere);
        assert_eq!(r.code, 1, "{r}");
        assert_eq!(
            r.stderr_text(),
            format!(
                "error: refused: cannot tell whether supervisor pid {} is still running (run {})\n",
                std::process::id(),
                w.run_id
            ),
            "{r}"
        );
        assert_eq!(snapshot(&w.run_dir), before);
        // The control: with the table readable, the session's call goes ahead.
        let a = session.cli(&os_args!["next", w.run_dir]).ok().json();
        assert_eq!(a["action"], "dispatch", "{a}");
    }

    /// A LEADHAND_RUN_DIR set but empty is a cleared anchor, never an operator's terminal:
    /// every command but `version` and `dispatch-runner` refuses it before it does anything.
    #[test]
    fn test_a_cli_call_with_an_emptied_run_directory_is_refused() {
        let w = World::new();
        let before = snapshot(&w.run_dir);
        for blank in ["", " "] {
            let env = w.env.with("LEADHAND_RUN_DIR", blank);
            let r = cli(&os_args!["next", w.run_dir], &env, &w.elsewhere);
            assert_eq!(r.code, 1, "{r}");
            assert_eq!(
                r.stderr_text(),
                "error: refused: $LEADHAND_RUN_DIR is set but empty\n",
                "{r}"
            );
        }
        assert_eq!(snapshot(&w.run_dir), before);
    }
}

// --------------------------------------------------------------------------
// A long-lived CLI command of the recorded session, and the run lock

mod session_cli_child {
    use super::*;
    use common::launch_world::{wait_for, write_big};
    use common::{lockable, started_by};
    use rustix::process::{Pid, Signal, kill_process};
    use std::fs::File;
    use std::path::PathBuf;

    /// Far more than a pipe holds: writing it all means it was read.
    fn big() -> Vec<u8> {
        vec![b'x'; 1 << 20]
    }

    /// A dispatch of the world's run, recorded as started.
    #[track_caller]
    fn started_dispatch(w: &World) -> (PathBuf, String) {
        let run_dir = w.run_dir.clone();
        let did = w.progress();
        w.sup
            .cli(&os_args![
                "record",
                run_dir,
                "started",
                "--dispatch",
                did,
                "--worker",
                "fake-agent"
            ])
            .ok();
        (run_dir, did)
    }

    /// Opens `fifo` for writing once a reader has it open (polled while `proc` runs) and
    /// writes BIG into it; returns the open writer. Once the write returns, the reader has
    /// read most of it, so it is past its startup; it then waits for the rest.
    #[track_caller]
    fn feed(fifo: &Path, proc: &common::supervisor::Proc) -> File {
        use rustix::fs::{Mode, OFlags};
        let fd = wait_for("the CLI child to open its stdin", Some(proc), || {
            match rustix::fs::open(
                fifo,
                OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => Some(fd),
                Err(rustix::io::Errno::NXIO) => None, // no reader yet
                Err(e) => panic!("opening {}: {e}", fifo.display()),
            }
        });
        let mut writer = File::from(fd);
        write_big(
            &mut writer,
            &big(),
            proc,
            "the CLI child to read its reply from the FIFO",
        );
        writer
    }

    /// Covers limit L3: a long-lived CLI command of the session the launcher recorded keeps
    /// nothing of the run's lock, so while the launcher and the supervisor live a relaunch is
    /// refused, and once both are gone a relaunch goes ahead though the command still runs
    /// (spec 1.10). It is also a command started under a supervisor the launcher recorded,
    /// with the launcher's LEADHAND_RUN_DIR, which the session check lets through (spec 1.6).
    #[test]
    fn test_relaunch_succeeds_while_a_cli_child_of_the_killed_supervisor_runs() {
        let mut w = World::new();
        let (run_dir, did) = started_dispatch(&w);
        let fifo = w.tmp.join("reply fifo");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success(), "mkfifo failed");
        // The supervisor's long-lived CLI command (`record ... --reply -`, reading its reply
        // from a pipe the test writes), started the way Claude Code starts a Bash command:
        // inheriting every descriptor. It waits (at most 15 s) until holder.json exists, as a
        // real session's first command comes seconds after `claude` starts: a command run
        // before the launcher has recorded its supervisor is refused.
        let spawn = common::json::dumps(&Json::from(
            &[
                "/bin/sh",
                "-c",
                "i=0; while [ ! -e \"$2/holder.json\" ] && [ \"$i\" -lt 750 ]; do sleep 0.02; i=$((i + 1)); done; \
                 exec \"$1\" record \"$2\" result --dispatch \"$3\" --worker fake-agent --reply - < \"$4\"",
                "sh",
                path_str(&common::bin()),
                path_str(&run_dir),
                did.as_str(),
                path_str(&fifo),
            ][..],
        ));
        let launcher = w.launcher_with(None, "60", &[("FAKE_CLAUDE_SPAWN", &spawn)]);
        let sup = w.wait_supervisor(1, Some(&launcher.proc));
        let rec = wait_for("the CLI child to run", None, || {
            w.records()
                .into_iter()
                .find(|r| r.get("spawned").is_some_and(common::supervisor::truthy))
        });
        let child_pid = rec["spawned"].as_i64().unwrap() as i32;
        let child = common::launch_world::Start {
            rec: Json::Null,
            pid: child_pid,
            start: started_by(child_pid, rec["time"].as_f64().unwrap()),
        };
        assert!(child.start.is_some(), "the CLI child exited at once");
        let writer = feed(&fifo, &launcher.proc);
        // The CLI child is past its startup, and so past the session check. It holds no
        // descriptor on run.lock: the launcher holds the flock, and holder.json names the
        // live supervisor, so while they live a second launch is refused.
        assert!(World::alive(&sup) && World::alive(&child) && launcher.proc.poll().is_none());
        assert!(
            !lockable(&w.paths.lock),
            "a CLI child unlocked the live supervisor's run.lock"
        );
        let r = w.run(&[]);
        assert_eq!(r.code, 3, "{r}");
        assert_eq!(w.starts().len(), 1);
        launcher.proc.kill();
        launcher.wait(WAIT);
        kill_process(Pid::from_raw(sup.pid).unwrap(), Signal::KILL)
            .expect("the supervisor exited before the test killed it");
        w.wait_gone(&sup);
        // The supervisor is gone; its CLI child is not, and does not keep the run locked.
        assert!(World::alive(&child), "the CLI child exited early");
        assert!(lockable(&w.paths.lock), "the CLI child kept the run locked");
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        assert!(World::alive(&child));
        drop(writer); // EOF: the CLI child records the result and exits
        w.wait_gone(&child);
    }
}

// --------------------------------------------------------------------------
// keep-awake beside the supervisor

mod keep_awake {
    use super::*;
    use common::launch_world::other_keep_awake_tool;
    use common::launch_world::{keep_awake_tool, keep_awake_unsupported as unsupported};
    use common::{read_jsonl, started_by};

    /// macOS: `caffeinate -i -w <supervisor pid>`; Linux: `systemd-inhibit --what=idle
    /// --why='leadhand run' tail --pid=<supervisor pid> -f /dev/null`. Either is a child of
    /// the launcher beside the supervisor, and is gone when the launch returns. Covers R27.
    #[test]
    fn test_keep_awake_runs_beside_claude_which_stays_the_direct_child() {
        if unsupported() {
            return;
        }
        let _serial = common::serial(); // group: keep-awake beside a 1 s supervisor
        let mut w = World::new();
        let mine = keep_awake_tool();
        for name in ["caffeinate", "systemd-inhibit"] {
            w.tool(name, LOGGING_TOOL);
        }
        let launcher = w.launcher_with(None, "1", &[]);
        let r = w.finish(&launcher, WAIT);
        assert_eq!(r.code, 0, "{r}");
        let start = w.starts()[0].clone();
        claude_ok(&w, &start.argv()[0]);
        assert_eq!(start.rec["ppid"], i64::from(launcher.pid()));
        assert_eq!(w.holder()["supervisor_pid"], i64::from(start.pid));
        let recs = read_jsonl(&w.keep_awake_log);
        let names: Vec<String> = recs
            .iter()
            .map(|r| {
                Path::new(r["argv"][0].as_str().unwrap())
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(names, [mine]);
        let rec = &recs[0];
        assert_eq!(rec["ppid"], i64::from(launcher.pid()));
        let args = &common::strs(&rec["argv"])[1..];
        if cfg!(target_os = "macos") {
            assert_eq!(args, str_vec(&["-i", "-w", &start.pid.to_string()]));
        } else {
            assert_eq!(
                args,
                str_vec(&[
                    "--what=idle",
                    "--why=leadhand run",
                    "tail",
                    &format!("--pid={}", start.pid),
                    "-f",
                    "/dev/null"
                ])
            );
        }
        assert!(
            started_by(
                rec["pid"].as_i64().unwrap() as i32,
                rec["time"].as_f64().unwrap()
            )
            .is_none(),
            "keep-awake left running"
        );
    }

    /// The other platform's tool on PATH is never started (macOS ignores systemd-inhibit).
    #[test]
    fn test_only_the_platforms_keep_awake_tool_is_used() {
        if unsupported() {
            return;
        }
        let w = World::new();
        let other = other_keep_awake_tool();
        w.tool(other, LOGGING_TOOL);
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(w.starts().len(), 1);
        assert!(!w.keep_awake_log.exists());
    }
}

// --------------------------------------------------------------------------
// Guarded and unguarded launches, and the launch history (D1, D2, D17, D20)

mod launch_history {
    use std::ffi::OsStr;

    use super::*;
    use common::json;
    use common::supervisor::GUARDED_LAUNCH;
    use common::{Out, lines, read_json, shlex_split, write_text};

    /// `run TARGET`, guarded: no `--unguarded`.
    #[track_caller]
    fn guarded(w: &World) -> Out {
        w.run_with(
            &[],
            RunOpts {
                guarded: true,
                ..RunOpts::default()
            },
        )
    }

    /// A refusal's shell line, as its words.
    #[track_caller]
    fn words(line: &str) -> Vec<String> {
        shlex_split(line).unwrap_or_else(|| panic!("not a shell line: {line}"))
    }

    /// The words, after the binary, of the line that launches the world's run unguarded,
    /// keeping `plugin`, the plugin folder the refused launch was given (A-M2).
    fn unguarded_line(w: &World, plugin: Option<&Path>) -> Vec<String> {
        let mut line = str_vec(&["run", path_str(&w.run_dir)]);
        if let Some(dir) = plugin {
            line.extend(str_vec(&["--plugin-dir", path_str(dir)]));
        }
        line.push("--unguarded".to_string());
        line
    }

    /// The words, after the binary, of the line that starts a new run of the world's deck.
    fn new_run_line(w: &World) -> Vec<String> {
        let meta = w.sup.meta();
        str_vec(&[
            "start",
            meta["deck_source"].as_str().unwrap(),
            "--repo",
            meta["repo"].as_str().unwrap(),
            "--new",
        ])
    }

    /// What a refused launch must leave as it was: the run's event kinds and the supervisors
    /// started.
    fn before(w: &World) -> (Vec<String>, usize) {
        (w.kinds(), w.starts().len())
    }

    /// The guard's own refusal (D20): exit 1, no supervisor started and no event appended
    /// since `before`, `error: …` first, then the line that launches the run unguarded and,
    /// when `start_new`, the one that starts a new run of its deck, last. Returns the stderr
    /// lines.
    #[track_caller]
    fn assert_guard_refusal(
        w: &World,
        r: &Out,
        before: &(Vec<String>, usize),
        start_new: bool,
    ) -> Vec<String> {
        assert_guard_refusal_given(w, r, before, start_new, None)
    }

    /// `assert_guard_refusal` of a launch given the plugin folder `plugin`, which the line
    /// that launches the run unguarded keeps.
    #[track_caller]
    fn assert_guard_refusal_given(
        w: &World,
        r: &Out,
        before: &(Vec<String>, usize),
        start_new: bool,
        plugin: Option<&Path>,
    ) -> Vec<String> {
        assert_eq!(r.code, 1, "{r}");
        assert_eq!(w.starts().len(), before.1, "{r}");
        assert_eq!(w.kinds(), before.0, "{r}");
        let stderr = lines(&r.stderr_text());
        assert!(stderr[0].starts_with("error: "), "{r}");
        let commands: Vec<Vec<String>> = stderr
            .iter()
            .filter(|l| shlex_split(l).is_some_and(|w| w.first().is_some_and(names_bin)))
            .map(|l| words(l))
            .collect();
        let mut want = vec![unguarded_line(w, plugin)];
        if start_new {
            want.push(new_run_line(w));
        }
        let got: Vec<Vec<String>> = commands.iter().map(|c| c[1..].to_vec()).collect();
        assert_eq!(got, want, "{r}");
        assert_eq!(
            words(stderr.last().unwrap())[1..],
            *want.last().unwrap(),
            "{r}"
        );
        stderr
    }

    /// A refusal 0.3.0 already makes: it never offers `--unguarded`.
    #[track_caller]
    fn assert_never_unguarded(r: &Out) {
        assert_eq!(r.code, 1, "{r}");
        assert!(!r.stderr_text().contains("--unguarded"), "{r}");
    }

    /// A launch's `launched` and `resumed` are appended under one hold of the run's state lock,
    /// so no other writer's event (an operator's `unpark`, a runner's) lands between them: at
    /// the point between the two, a command that takes the state lock waits until both are
    /// written.
    #[test]
    fn test_nothing_lands_between_a_launchs_launched_and_resumed() {
        let w = World::new();
        assert_eq!(w.run(&[]).code, 0);
        w.progress();
        let probe = w.tmp.join("probe.sh");
        let done = w.tmp.join("probe-done");
        let seen = w.tmp.join("probe-seen");
        let q = |p: &Path| format!("'{}'", p.display());
        common::write_executable(
            &probe,
            format!(
                "#!/bin/sh\n\
                 ( {bin} unpark {run} --card 1 --note probe >/dev/null 2>&1; : > {done} ) &\n\
                 i=0\n\
                 while [ $i -lt 40 ]; do\n\
                 \x20 if [ -e {done} ]; then echo ran > {seen}; exit 0; fi\n\
                 \x20 /bin/sleep 0.05; i=$((i+1))\n\
                 done\n\
                 echo waited > {seen}\n",
                bin = q(&common::bin()),
                run = q(&w.run_dir),
                done = q(&done),
                seen = q(&seen),
            ),
        );
        let probe_text = path_str(&probe);
        let r = w.run_with(
            &[],
            RunOpts {
                env: &[
                    ("LEADHAND_TEST_RUN_AT", "between_launched_and_resumed"),
                    ("LEADHAND_TEST_RUN_PROGRAM", probe_text),
                ],
                ..RunOpts::default()
            },
        );
        assert_eq!(r.code, 0, "{r}");
        // The command that takes the state lock was still waiting for it two seconds on.
        assert_eq!(fs::read_to_string(&seen).unwrap(), "waited\n", "{r}");
        let kinds = w.kinds();
        let last = kinds.iter().rposition(|k| k == "launched").unwrap();
        assert_eq!(kinds[last..last + 2], ["launched", "resumed"], "{kinds:?}");
    }

    #[test]
    fn test_every_launch_appends_launched_with_its_nonce_before_claude_starts() {
        let w = World::guardable();
        let seeing = RunOpts {
            env: &[("FAKE_CLAUDE_EVENTS", "1")],
            ..RunOpts::default()
        };
        assert_eq!(w.run_with(&[], seeing).code, 0);
        let first_holder = w.holder();
        w.progress();
        let seeing = RunOpts {
            env: &[("FAKE_CLAUDE_EVENTS", "1")],
            ..RunOpts::default()
        };
        assert_eq!(w.run_with(&[], seeing).code, 0);
        let launched = w.events("launched");
        assert_eq!(launched.len(), 2, "{launched:?}");
        let starts = w.starts();
        assert_eq!(starts.len(), 2);
        // Each `claude` found its launch's event already written: the first launch's last,
        // a relaunch's followed only by `resumed`.
        let seen = |n: usize| -> Vec<Json> { starts[n].rec["events"].as_array().unwrap().to_vec() };
        let kinds = |events: &[Json]| -> Vec<String> {
            events
                .iter()
                .map(|e| e["kind"].as_str().unwrap().to_string())
                .collect()
        };
        let first = seen(0);
        assert_eq!(
            kinds(&first),
            ["run_started", "requires_leadhand_0_4", "launched"]
        );
        assert_eq!(first.last().unwrap(), &launched[0]);
        let second = seen(1);
        assert_eq!(kinds(&second[second.len() - 2..]), ["launched", "resumed"]);
        assert_eq!(&second[second.len() - 2], &launched[1]);
        // The nonce each records is the one holder.json got, new at each launch.
        assert_eq!(launched[0]["launch"], first_holder["launch"]);
        assert_eq!(launched[1]["launch"], w.holder()["launch"]);
        assert_ne!(launched[0]["launch"], launched[1]["launch"]);
        for e in &launched {
            assert_eq!(e["run_id"], w.run_id.as_str(), "{e}");
            assert_eq!(e["guard"], "off", "{e}");
        }
        // What a guarded launch would have refused, and the operator passed: nothing at
        // first, then the unguarded launch before.
        assert_eq!(launched[0]["passed"], Json::Arr(Vec::new()));
        assert_eq!(launched[1]["passed"], Json::from(&["unguarded_launch"][..]));
    }

    /// A-M3: a guarded launch too appends its `launched`, `guard: on` with the nonce
    /// holder.json gets, before `claude` starts: the first launch's last, and a relaunch's,
    /// once its supervisor worked, followed only by `resumed`.
    #[test]
    fn test_every_guarded_launch_appends_launched_with_its_nonce_before_claude_starts() {
        let w = World::guarded();
        let seeing = || RunOpts {
            guarded: true,
            env: &[("FAKE_CLAUDE_EVENTS", "1")],
            ..RunOpts::default()
        };
        let kinds = |events: &[Json]| -> Vec<String> {
            events
                .iter()
                .map(|e| e["kind"].as_str().unwrap().to_string())
                .collect()
        };
        let r = w.run_with(&[], seeing());
        assert_eq!(r.code, 0, "{r}");
        let first_holder = w.holder();
        let starts = w.starts();
        assert_eq!(starts.len(), 1, "{r}");
        let first = starts[0].rec["events"].as_array().unwrap().to_vec();
        assert_eq!(
            kinds(&first),
            ["run_started", "requires_leadhand_0_4", "launched"]
        );
        let launched = first.last().unwrap();
        assert_eq!(launched["launch"], first_holder["launch"], "{launched}");
        assert_eq!(launched["guard"], "on", "{launched}");
        assert_eq!(launched["run_id"], w.run_id.as_str(), "{launched}");
        assert_eq!(launched["passed"], Json::Arr(Vec::new()), "{launched}");
        // Its supervisor worked: the launch's probe was issued and passed.
        let launch = || ("launch", first_holder["launch"].clone());
        common::rundir::append_event(&w.run_dir, "probe_issued", [launch()]);
        common::rundir::append_event(
            &w.run_dir,
            "guard_checked",
            [launch(), ("targets", Json::Arr(Vec::new()))],
        );
        let r = w.run_with(&[], seeing());
        assert_eq!(r.code, 0, "{r}");
        let starts = w.starts();
        assert_eq!(starts.len(), 2, "{r}");
        let second = starts[1].rec["events"].as_array().unwrap().to_vec();
        assert_eq!(kinds(&second[second.len() - 2..]), ["launched", "resumed"]);
        let relaunched = &second[second.len() - 2];
        assert_eq!(relaunched["launch"], w.holder()["launch"], "{relaunched}");
        assert_ne!(relaunched["launch"], first_holder["launch"], "{relaunched}");
        assert_eq!(relaunched["guard"], "on", "{relaunched}");
        assert_eq!(w.events("launched").len(), 2);
    }

    #[test]
    fn test_a_launch_that_cannot_append_its_event_never_starts_claude() {
        let w = World::new();
        // A last line with no integer seq: no event can follow it.
        let mut log = fs::read(&w.paths.events).unwrap();
        log.extend_from_slice(b"{\"ts\":\"t\",\"kind\":\"paused\"}\n");
        fs::write(&w.paths.events, &log).unwrap();
        let r = w.run(&[]);
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().contains("no integer seq"), "{r}");
        assert!(w.starts().is_empty(), "{r}");
        assert!(!w.paths.holder.exists());
        assert_eq!(fs::read(&w.paths.events).unwrap(), log);
    }

    /// A guarded launch of a fresh run takes it: its session starts, and the supervisor's first
    /// stamped `next` returns the launch probe, the command the launch recorded (design C).
    #[test]
    fn test_a_guarded_launch_of_a_fresh_run_starts_its_session_with_the_probe_first() {
        let w = World::guardable();
        let was = before(&w);
        assert_eq!(was.0, ["run_started", "requires_leadhand_0_4"]);
        let r = guarded(&w);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(w.starts().len(), 1, "{r}");
        assert_eq!(
            w.kinds(),
            ["run_started", "requires_leadhand_0_4", "launched"],
            "{r}"
        );
        assert!(w.paths.holder.exists());
        let session = w.guarded_session();
        let next = [OsStr::new("next"), w.run_dir.as_os_str()];
        let probe = session.stamped(&next).ok().json();
        let basis = read_json(&w.run_dir.join("guard/probe-basis.json"));
        assert_eq!(probe["action"], "probe", "{probe}");
        assert_eq!(probe["command"], basis["command"], "{probe}");
        assert_eq!(w.kinds().last().map(String::as_str), Some("probe_issued"));
    }

    #[test]
    fn test_a_guarded_launch_refuses_a_run_0_3_0_started() {
        // No mark: nothing shows how it ran. Then `--unguarded` finishes it as 0.3.0 ran it.
        let w = World::guardable();
        let log = fs::read_to_string(&w.paths.events).unwrap();
        let first = log.lines().next().unwrap();
        fs::write(&w.paths.events, format!("{first}\n")).unwrap();
        let was = before(&w);
        let r = guarded(&w);
        let stderr = assert_guard_refusal(&w, &r, &was, true);
        assert!(stderr[0].contains("before 0.4.0"), "{r}");
        assert_eq!(w.run(&[]).code, 0);
        let launched = w.events("launched");
        assert_eq!(launched.len(), 1);
        assert_eq!(launched[0]["passed"], Json::from(&["no_mark"][..]));
    }

    #[test]
    fn test_a_guarded_launch_refuses_work_before_the_first_launch() {
        // A supervisor's session wrote work, and no event records the launch that started it.
        let w = World::new();
        w.progress();
        let was = before(&w);
        let r = guarded(&w);
        let stderr = assert_guard_refusal(&w, &r, &was, true);
        assert!(stderr[0].contains("before the run's first launch"), "{r}");
    }

    #[test]
    fn test_a_guarded_launch_refuses_a_holder_naming_a_launch_no_event_records() {
        let mut w = World::guardable();
        w.sup.guarded();
        let nonce = "f".repeat(32);
        w.write_holder(&Json::object([
            ("run_id", Json::from(w.run_id.as_str())),
            ("launch", Json::from(nonce.as_str())),
        ]));
        let was = before(&w);
        let r = guarded(&w);
        let stderr = assert_guard_refusal(&w, &r, &was, true);
        assert!(stderr[0].contains(&nonce), "{r}");
        // The nonce of the guarded launch the world recorded is one a launch carries: the
        // launch takes the run.
        w.write_holder(&w.holder_with("launch", Json::from(GUARDED_LAUNCH)));
        let r = guarded(&w);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(w.starts().len(), was.1 + 1, "{r}");
        assert_eq!(w.events("launched").len(), 2, "{r}");
    }

    #[test]
    fn test_a_guarded_run_relaunched_unguarded_is_unguarded_from_then_on() {
        let mut w = World::guardable();
        w.sup.guarded();
        // Admitted: its whole history is guarded, and the launch takes it.
        let r = guarded(&w);
        assert_eq!(r.code, 0, "{r}");
        // `--unguarded` is accepted while attended, guarded run or not.
        assert_eq!(w.run(&[]).code, 0);
        let launched = w.events("launched");
        let guards: Vec<&Json> = launched.iter().map(|e| &e["guard"]).collect();
        assert_eq!(
            guards,
            [&Json::from("on"), &Json::from("on"), &Json::from("off")]
        );
        assert_eq!(launched[2]["passed"], Json::Arr(Vec::new()));
        let status = |args: &[&OsStr]| {
            let mut argv = vec![OsStr::new("status"), w.run_dir.as_os_str()];
            argv.extend_from_slice(args);
            common::cli(&argv, &w.env, &w.elsewhere).ok()
        };
        let text = status(&[]).stdout_text();
        let headline = text.lines().next().unwrap();
        assert!(headline.ends_with(" · guard: off"), "{text}");
        assert_eq!(status(&[OsStr::new("--json")]).json()["guard"], "off");
        // A guarded launch then refuses it, with both ways on.
        let was = before(&w);
        let r = guarded(&w);
        let stderr = assert_guard_refusal(&w, &r, &was, true);
        let seq = launched[2]["seq"].as_i64().unwrap();
        assert!(
            stderr[0].contains(&format!("an unguarded launch (event {seq})")),
            "{r}"
        );
    }

    #[test]
    fn test_a_run_started_before_0_3_0_gets_a_new_run_alone_in_both_modes() {
        let w = World::new();
        let path = &w.paths.run_json;
        let Json::Obj(entries) = read_json(path) else {
            panic!("run.json is not an object")
        };
        let kept: Vec<(Vec<u8>, Json)> = entries
            .into_iter()
            .filter(|(key, _)| key != b"git_common")
            .collect();
        write_text(path, json::dumps(&Json::Obj(kept)));
        for r in [guarded(&w), w.run(&[])] {
            assert_never_unguarded(&r);
            let stderr = lines(&r.stderr_text());
            assert!(stderr[0].contains("before 0.3.0"), "{r}");
            assert_eq!(words(stderr.last().unwrap())[1..], new_run_line(&w), "{r}");
            assert!(w.starts().is_empty());
        }
    }

    // -- A guarded launch that its history admits and its checks pass (spec 1.2, design B,
    // D10, D24).

    /// A made-up leadhand plugin folder, `<dir>/plugin` with its manifest.
    fn made_plugin(dir: &Path) -> PathBuf {
        let plugin = dir.join("plugin");
        fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        write_text(&plugin.join(".claude-plugin/plugin.json"), "{}\n");
        plugin
    }

    /// `run TARGET --plugin-dir PLUGIN`, guarded, with `env` over the world's.
    #[track_caller]
    fn guarded_with(w: &World, plugin: &Path, env: &[(&str, &str)]) -> Out {
        w.run_with(
            &[OsStr::new("--plugin-dir"), plugin.as_os_str()],
            RunOpts {
                guarded: true,
                env,
                ..RunOpts::default()
            },
        )
    }

    /// Writes the operator's Claude Code user settings (`$CLAUDE_CONFIG_DIR/settings.json`).
    fn user_settings(w: &World, text: &str) {
        let dir = PathBuf::from(w.env.get("CLAUDE_CONFIG_DIR").unwrap());
        fs::create_dir_all(&dir).unwrap();
        write_text(&dir.join("settings.json"), text);
    }

    fn settings_file(w: &World) -> PathBuf {
        w.run_dir.join("guard/settings.json")
    }

    /// The guarded argv: no settings sources and strict MCP, the plugin by its folder, the
    /// launch's settings file, then 0.3.0's. The settings' exclusion and every hook command
    /// hold the CLI the first message names; they grant the workspace, the evidence base
    /// worktree's folder (made, empty) and, on macOS, the launch's sandbox folder, each by its
    /// real path. `launched` records the guarded launch, which passed no refusal. On stderr,
    /// the guarded launch's warning alone, of what the guard holds.
    #[test]
    fn test_a_guarded_launch_runs_claude_on_its_own_settings_file_alone() {
        let w = World::guarded();
        let plugin = made_plugin(&w.tmp);
        let r = guarded_with(&w, &plugin, &[]);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(
            r.stderr_text(),
            "leadhand: guarded, attended use only: keep this session in view. The session runs \
             on the run's own settings alone, its Bash commands (all but the leadhand CLI's) in \
             the sandbox those settings set, and the run guard's hook answers each tool call \
             before it runs. docs/compatibility.md says what the guard holds and what it \
             doesn't.\n",
            "{r}"
        );
        let argv = w.argv(1);
        claude_ok(&w, &argv[0]);
        let file = settings_file(&w);
        let last = argv.last().unwrap().as_str();
        assert_eq!(
            argv[1..],
            str_vec(&[
                "--setting-sources",
                "",
                "--strict-mcp-config",
                "--plugin-dir",
                path_str(&plugin),
                "--settings",
                path_str(&file),
                "--agent",
                AGENT,
                "--model",
                "sonnet",
                "--effort",
                "low",
                "--permission-mode",
                "auto",
                last
            ])
        );
        assert!(first_message_ok(last, &w.run_dir), "{last}");
        let cli = last
            .strip_prefix(&format!(
                "Run the leadhand deck in {}. leadhand CLI: ",
                w.run_dir.display()
            ))
            .and_then(|rest| rest.strip_suffix(FIRST_MESSAGE_END))
            .unwrap();
        let settings = read_json(&file);
        assert_eq!(
            settings["sandbox"]["excludedCommands"],
            Json::from(&[format!("{cli} *")][..])
        );
        for (event, matcher) in [
            ("PreToolUse", "*"),
            ("PostToolUse", "Bash|Read|Write|Edit"),
            ("PostToolUseFailure", "Bash|Read|Write|Edit"),
            ("PermissionDenied", "*"),
        ] {
            let entry = &settings["hooks"][event][0];
            assert_eq!(entry["matcher"], matcher, "{event}");
            assert_eq!(
                entry["hooks"][0]["command"],
                format!("{cli} guard").as_str()
            );
        }
        let base = common::engine::base_wt(&w.sup);
        let launched = w.events("launched");
        assert_eq!(launched.len(), 1);
        assert_eq!(launched[0]["guard"], "on");
        assert_eq!(launched[0]["passed"], Json::Arr(Vec::new()));
        let mut grants = vec![
            path_str(&realpath(&w.workspace)).to_string(),
            path_str(&realpath(&base)).to_string(),
        ];
        if cfg!(target_os = "macos") {
            let nonce = launched[0]["launch"].as_str().unwrap();
            let granted = realpath(&w.tmp)
                .join("state/leadhand/sandbox")
                .join(&w.run_id)
                .join(nonce)
                .join("granted");
            assert!(granted.is_dir());
            grants.push(path_str(&granted).to_string());
        }
        let allow: Vec<&str> = settings["sandbox"]["filesystem"]["allowWrite"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g.as_str().unwrap())
            .collect();
        assert_eq!(allow, grants);
        let deny_read = settings["sandbox"]["filesystem"]["denyRead"]
            .as_array()
            .unwrap();
        let guard = realpath(&w.run_dir).join("guard");
        assert!(
            deny_read.contains(&Json::from(path_str(&guard))),
            "{deny_read:?}"
        );
    }

    /// Before `claude` starts, beside its settings file, a guarded launch records what it
    /// verified the managed policy against, for the hook's check at each call: Claude Code's
    /// folder as the session has it (here the carried `env`'s, over the operator's), the
    /// session's home and working folder, and the folders the settings grant; readable by the
    /// owner alone.
    #[test]
    fn test_a_guarded_launch_records_what_it_verified_the_managed_policy_against() {
        let w = World::guarded();
        let plugin = made_plugin(&w.tmp);
        let carried = w.tmp.join("carried claude");
        fs::create_dir_all(&carried).unwrap();
        let env = format!(
            r#"{{"env": {{"CLAUDE_CONFIG_DIR": "{}"}}}}"#,
            path_str(&carried)
        );
        user_settings(&w, &env);
        let file = w.run_dir.join("guard/policy-basis.json");
        let look = json::dumps(&Json::Arr(vec![Json::from(path_str(&file))]));
        let r = guarded_with(&w, &plugin, &[("FAKE_CLAUDE_LOOK", look.as_str())]);
        assert_eq!(r.code, 0, "{r}");
        let looked = w.starts()[0].rec["looked"].as_array().unwrap().to_vec();
        assert_eq!(looked[0]["kind"], "file", "{looked:?}");
        assert_eq!(looked[0]["mode"], Json::from(0o600), "{looked:?}");
        let record = read_json(&file);
        assert_eq!(record.keys(), ["claude_dir", "home", "workspace", "grants"]);
        assert_eq!(record["claude_dir"], path_str(&carried));
        assert_eq!(record["home"], w.env.get_str("HOME"));
        assert_eq!(record["workspace"], path_str(&realpath(&w.workspace)));
        let settings = read_json(&settings_file(&w));
        assert!(
            record["grants"] == settings["sandbox"]["filesystem"]["allowWrite"],
            "{record:?}"
        );
    }

    /// `claude` runs with the guard's variables (spec 1.2) over the operator's own and their
    /// user settings' `env`, which never reaches the settings file; Git's signing is turned
    /// off after the entries the operator's environment already has.
    #[test]
    fn test_a_guarded_launchs_claude_gets_the_guards_environment_over_the_operators() {
        let w = World::guarded();
        let plugin = made_plugin(&w.tmp);
        user_settings(
            &w,
            r#"{"env": {"FROM_SETTINGS": "the operator's value",
                "CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH": "5"}}"#,
        );
        let env = [
            ("FAKE_CLAUDE_ENVIRON", "1"),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "leadhand.test"),
            ("GIT_CONFIG_VALUE_0", "kept"),
        ];
        let r = guarded_with(&w, &plugin, &env);
        assert_eq!(r.code, 0, "{r}");
        let environ = w.starts()[0].rec["environ"].clone();
        for (name, value) in [
            ("CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH", "1"),
            ("GIT_NO_REPLACE_OBJECTS", "1"),
            ("GIT_CONFIG_COUNT", "3"),
            ("GIT_CONFIG_KEY_0", "leadhand.test"),
            ("GIT_CONFIG_VALUE_0", "kept"),
            ("GIT_CONFIG_KEY_1", "commit.gpgsign"),
            ("GIT_CONFIG_VALUE_1", "false"),
            ("GIT_CONFIG_KEY_2", "tag.gpgsign"),
            ("GIT_CONFIG_VALUE_2", "false"),
            ("FROM_SETTINGS", "the operator's value"),
            ("LEADHAND_RUN_ID", w.run_id.as_str()),
            ("LEADHAND_RUN_DIR", path_str(&w.run_dir)),
        ] {
            assert_eq!(environ[name], value, "{name}");
        }
        let text = fs::read_to_string(settings_file(&w)).unwrap();
        assert!(!text.contains("FROM_SETTINGS"), "{text}");
        assert!(!text.contains("the operator's value"), "{text}");
    }

    /// A guarded `claude` gets no signing socket (spec 1.2, C37), whether the operator's
    /// environment names one or their user settings' `env` does; an unguarded one keeps
    /// 0.3.0's environment (D1).
    #[test]
    fn test_a_guarded_launchs_claude_gets_no_signing_socket() {
        let w = World::guarded();
        let plugin = made_plugin(&w.tmp);
        let sockets = ["SSH_AUTH_SOCK", "GPG_AGENT_INFO"];
        let env = [
            ("FAKE_CLAUDE_ENVIRON", "1"),
            ("SSH_AUTH_SOCK", "/launcher/agent.sock"),
            ("GPG_AGENT_INFO", "/launcher/S.gpg-agent:0:1"),
        ];
        for carried in [
            "{}",
            r#"{"env": {"SSH_AUTH_SOCK": "/carried/agent.sock",
                "GPG_AGENT_INFO": "/carried/S.gpg-agent:0:1"}}"#,
        ] {
            user_settings(&w, carried);
            let r = guarded_with(&w, &plugin, &env);
            assert_eq!(r.code, 0, "{r}");
            let environ = w.starts().last().unwrap().rec["environ"].clone();
            for name in sockets {
                assert!(
                    environ.get(name).is_none(),
                    "{carried}: {name} reached claude"
                );
            }
        }
        let r = w.run_with(
            &[],
            RunOpts {
                env: &env,
                ..RunOpts::default()
            },
        );
        assert_eq!(r.code, 0, "{r}");
        let environ = w.starts().last().unwrap().rec["environ"].clone();
        assert_eq!(environ["SSH_AUTH_SOCK"], "/launcher/agent.sock");
        assert_eq!(environ["GPG_AGENT_INFO"], "/launcher/S.gpg-agent:0:1");
    }

    /// With no `--plugin-dir`, the plugin is the folder the binary sits in; a binary that sits
    /// in none fails before the launch is recorded.
    #[test]
    fn test_a_guarded_launch_given_no_plugin_dir_loads_the_plugin_the_binary_sits_in() {
        let w = World::guarded();
        // A CLI path a shell command must quote is refused, so not in the temp root's.
        let dir = tempfile::Builder::new()
            .prefix("lh-plugin-")
            .tempdir_in(common::guarded_temp_dir())
            .unwrap();
        let plugin = made_plugin(dir.path());
        let installed = plugin.join("bin/some-target/leadhand");
        let loose = dir.path().join("loose/leadhand");
        for bin in [&installed, &loose] {
            fs::create_dir_all(bin.parent().unwrap()).unwrap();
            fs::copy(common::bin(), bin).unwrap();
        }
        let run = |bin: &Path| {
            let argv = [bin.as_os_str(), OsStr::new("run"), w.run_dir.as_os_str()];
            common::run_argv(&argv, &w.env, &w.elsewhere, None, Duration::from_secs(60))
        };
        let was = before(&w);
        let r = run(&loose);
        assert_eq!(r.code, 1, "{r}");
        assert_eq!(
            r.stderr_text(),
            "error: cannot find the leadhand plugin folder; pass --plugin-dir\n",
            "{r}"
        );
        assert_eq!(before(&w), was);
        let r = run(&installed);
        assert_eq!(r.code, 0, "{r}");
        let argv = w.argv(1);
        assert_eq!(
            argv[1..7],
            str_vec(&[
                "--setting-sources",
                "",
                "--strict-mcp-config",
                "--plugin-dir",
                path_str(&realpath(&plugin)),
                "--settings",
            ])
        );
    }

    /// Before `claude` starts, the evidence base worktree's folder exists, empty, so the
    /// settings grant it by its real path (D24); `guard/` is the owner's alone, the settings
    /// file too, and `guard/stamps/` is empty, whatever an earlier launch left there.
    #[test]
    fn test_a_guarded_launch_makes_the_base_folder_and_empties_the_stamps_before_claude_starts() {
        let w = World::guarded();
        let plugin = made_plugin(&w.tmp);
        let base = common::engine::base_wt(&w.sup);
        let guard = w.run_dir.join("guard");
        let stamps = guard.join("stamps");
        fs::create_dir_all(stamps.join("a folder")).unwrap();
        write_text(&stamps.join("a stamp"), "an earlier launch's\n");
        assert!(!base.exists());
        let paths = [&base, &stamps, &guard, &settings_file(&w)];
        let look = json::dumps(&Json::Arr(
            paths.iter().map(|p| Json::from(path_str(p))).collect(),
        ));
        let r = guarded_with(&w, &plugin, &[("FAKE_CLAUDE_LOOK", look.as_str())]);
        assert_eq!(r.code, 0, "{r}");
        let looked = w.starts()[0].rec["looked"].as_array().unwrap().to_vec();
        let empty = Json::Arr(Vec::new());
        assert_eq!(looked[0]["kind"], "folder", "{looked:?}");
        assert_eq!(looked[0]["entries"], empty, "{looked:?}");
        assert_eq!(looked[1]["kind"], "folder", "{looked:?}");
        assert_eq!(looked[1]["entries"], empty, "{looked:?}");
        assert_eq!(looked[2]["mode"], Json::from(0o700), "{looked:?}");
        assert_eq!(looked[3]["kind"], "file", "{looked:?}");
        assert_eq!(looked[3]["mode"], Json::from(0o600), "{looked:?}");
    }

    /// Spec 1.6, the whole path of a guarded session's CLI call: its `claude` gives the call to
    /// the run guard's hook, which approves it and rewrites it to carry a token; run as
    /// rewritten, the CLI's caller check takes the call's stamp, which leaves `guard/stamps/`
    /// for `guard/used/`, beside the record of who took it: the CLI's process, and the shell
    /// that ran it as its parent.
    #[test]
    fn test_a_guarded_sessions_cli_call_goes_through_the_hook_and_takes_its_stamp() {
        let w = World::guarded();
        let plugin = made_plugin(&w.tmp);
        let words = ["status", path_str(&w.run_dir), "--json"];
        let call = Json::Arr(words.iter().map(|&word| Json::from(word)).collect());
        let calls = json::dumps(&Json::Arr(vec![call.clone()]));
        let r = guarded_with(&w, &plugin, &[("FAKE_CLAUDE_CALLS", calls.as_str())]);
        assert_eq!(r.code, 0, "{r}");
        let made: Vec<Json> = w
            .records()
            .into_iter()
            .filter(|rec| rec.get("call").is_some())
            .collect();
        assert_eq!(made.len(), 1, "{made:?}");
        assert_eq!(made[0]["call"], call);
        assert_eq!(made[0]["hook"]["code"], Json::from(0), "{}", made[0]);
        let ran = &made[0]["ran"];
        assert_eq!(ran["code"], Json::from(0), "{ran}");
        assert!(ran["stdout"].as_str().unwrap().contains(&w.run_id), "{ran}");

        let guard = w.run_dir.join("guard");
        assert_eq!(fs::read_dir(guard.join("stamps")).unwrap().count(), 0);
        let mut used: Vec<String> = fs::read_dir(guard.join("used"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        used.sort();
        assert_eq!(used.len(), 2, "{used:?}");
        let digest = used[0]
            .strip_suffix(".by.json")
            .unwrap_or_else(|| panic!("{used:?}"));
        assert_eq!(used[1], format!("{digest}.json"), "{used:?}");
        let by = read_json(&guard.join("used").join(&used[0]));
        assert_eq!(by["parent_pid"], ran["shell"], "{by}");
    }

    /// D10: a carried denial of a folder above a grant refuses the launch, naming both, with
    /// the guard's own way on; nothing is written.
    #[test]
    fn test_a_guarded_launch_refuses_a_carried_denial_of_a_folder_its_workers_must_write() {
        let w = World::guarded();
        let plugin = made_plugin(&w.tmp);
        let repo = path_str(&w.repo);
        user_settings(
            &w,
            &format!(r#"{{"sandbox": {{"filesystem": {{"denyWrite": ["{repo}"]}}}}}}"#),
        );
        let was = before(&w);
        let r = guarded_with(&w, &plugin, &[]);
        let stderr = assert_guard_refusal_given(&w, &r, &was, false, Some(&plugin));
        assert!(stderr[0].contains(repo), "{r}");
        assert!(stderr[0].contains(path_str(&realpath(&w.workspace))), "{r}");
        assert!(!w.paths.holder.exists());
        assert!(!w.run_dir.join("guard").exists());
        assert!(!common::engine::base_wt(&w.sup).exists());
    }

    /// Ruling 2: the exclusion `<cli> *` is not established to match a quoted call, so a CLI
    /// path a shell command must quote refuses the guarded launch, naming it.
    #[test]
    fn test_a_guarded_launch_refuses_a_cli_path_a_shell_command_must_quote() {
        let mut w = World::guarded();
        let plugin = made_plugin(&w.tmp);
        let link = w.tmp.join("lead hand bin/leadhand");
        fs::create_dir(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(common::bin(), &link).unwrap();
        w.env.set("LEADHAND_TEST_CLI", &link);
        let was = before(&w);
        let r = guarded_with(&w, &plugin, &[]);
        let stderr = assert_guard_refusal_given(&w, &r, &was, false, Some(&plugin));
        assert!(stderr[0].contains(path_str(&link)), "{r}");
        assert!(stderr[0].contains("a path without it"), "{r}");
        assert!(!w.run_dir.join("guard").exists());
    }

    /// An unguarded launch is 0.3.0's (D1): no settings file, no base folder made.
    #[test]
    fn test_an_unguarded_launch_writes_no_guard_settings_and_makes_no_base_folder() {
        let w = World::guarded();
        assert_eq!(w.run(&[]).code, 0);
        assert!(!w.run_dir.join("guard").exists());
        assert!(!common::engine::base_wt(&w.sup).exists());
    }

    #[test]
    fn test_a_sparse_repositorys_refusal_never_offers_unguarded() {
        let w = World::new();
        common::git::commit(&w.repo, &[("far/away.txt", "far\n")], "far");
        common::git::run_git(
            &w.repo,
            &["sparse-checkout", "set", "--no-cone", "/README.md"],
        );
        for r in [guarded(&w), w.run(&[])] {
            assert_never_unguarded(&r);
            assert!(
                r.stderr_text()
                    .contains("sparse checkouts are not supported"),
                "{r}"
            );
        }
        assert!(w.starts().is_empty());
    }

    // -- The launch's refusals (spec 1.7, C40; D3, D14), in their order (ruling 4): the
    // platform, the Codex routes, the session's planning (Task 14's refusals), Claude Code's
    // version, the managed policy, the login. The world's fake `claude` answers
    // `claude --version` and `claude auth status` as `FAKE_CLAUDE_VERSION`,
    // `FAKE_CLAUDE_AUTH_STATUS` and `FAKE_CLAUDE_AUTH_EXIT` say.

    /// The Codex route's refusal of a run of the default preset (D3), before the ways on.
    const CODEX_REFUSAL: &str = "\
error: this run can route workers to Codex, which the run guard doesn't hold yet. These of its roles can resolve to Codex:
  implementer: its own routes, escalation to implementer_hard
  reviewer: its own routes, escalation to reviewer_hard
  final_reviewer: its own routes
  verifier: its own routes
To launch guarded, choose the claude-only preset: set preset = \"claude-only\" in leadhand's configuration file ($LEADHAND_CONFIG, else ~/.config/leadhand/config.toml) or in the repository's .leadhand.toml, with no Codex route of your own and no card's Route pinned to Codex. A run keeps the configuration it started with, so then start a new run of its deck.";

    /// `claude auth status`'s answer for a Team subscription.
    const TEAM_LOGIN: &str = r#"{"loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "team"}"#;

    /// A refusal's text: its stderr before the line that offers the unguarded launch.
    #[track_caller]
    fn refusal_text(r: &Out) -> String {
        let text = r.stderr_text();
        match text.split_once("\nTo launch it without the run guard,") {
            Some((refusal, _)) => refusal.to_string(),
            None => panic!("no guard refusal: {r}"),
        }
    }

    /// Makes the world's system one a guarded launch refuses (D14): Linux, by the testing
    /// hook on macOS, and the system itself elsewhere.
    fn not_macos(w: &mut World) {
        if cfg!(target_os = "macos") {
            w.env.set("LEADHAND_TEST_PLATFORM", "linux");
        } else {
            w.env.remove("LEADHAND_TEST_PLATFORM");
        }
    }

    /// A policy a server delivered, cached in the operator's Claude Code folder.
    fn server_policy(w: &World) -> PathBuf {
        let path =
            PathBuf::from(w.env.get("CLAUDE_CONFIG_DIR").unwrap()).join("remote-settings.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_text(&path, "{}\n");
        path
    }

    /// The world's managed settings folder (`LEADHAND_TEST_MANAGED_DIR`'s), which the launch
    /// reads in place of the machine's.
    fn managed_settings(w: &World, text: &str) -> PathBuf {
        let dir = PathBuf::from(w.env.get("LEADHAND_TEST_MANAGED_DIR").unwrap()).join("ClaudeCode");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("managed-settings.json");
        write_text(&path, text);
        path
    }

    /// Nothing of the guarded session was made: no holder, no settings, no base folder.
    #[track_caller]
    fn assert_nothing_made(w: &World) {
        assert!(!w.paths.holder.exists());
        assert!(!w.run_dir.join("guard").exists());
        assert!(!common::engine::base_wt(&w.sup).exists());
    }

    /// D3: a run of the default preset routes every worker role to Codex, so a guarded launch
    /// refuses it, naming each role and how, with the claude-only preset and a new run as the
    /// way on.
    #[test]
    fn test_a_guarded_launch_refuses_a_run_whose_roles_can_resolve_to_codex() {
        let w = World::guardable_with(SUPERVISOR_ROUTE);
        let was = before(&w);
        let r = guarded(&w);
        assert_guard_refusal(&w, &r, &was, true);
        assert_eq!(refusal_text(&r), CODEX_REFUSAL, "{r}");
        assert_nothing_made(&w);
    }

    /// D14: anywhere but macOS, a guarded launch is refused, even one the guard would take.
    #[test]
    fn test_a_guarded_launch_is_refused_anywhere_but_macos() {
        let mut w = World::guarded();
        not_macos(&mut w);
        let was = before(&w);
        let r = guarded(&w);
        let stderr = assert_guard_refusal(&w, &r, &was, false);
        assert_eq!(
            stderr[0], "error: the run guard has not been observed on Linux yet",
            "{r}"
        );
        assert_nothing_made(&w);
    }

    /// A-M2: a guarded launch given `--plugin-dir` and refused offers the unguarded launch with
    /// that plugin folder kept, as `launch-line --unguarded` keeps one, so the run loads the
    /// plugin the same way.
    #[test]
    fn test_a_guard_refusals_unguarded_line_keeps_the_plugin_dir_given() {
        let mut w = World::guarded();
        not_macos(&mut w);
        let plugin = made_plugin(&w.tmp);
        let was = before(&w);
        let r = guarded_with(&w, &plugin, &[]);
        assert_eq!(r.code, 1, "{r}");
        assert_eq!(before(&w), was, "{r}");
        let stderr = lines(&r.stderr_text());
        assert_eq!(
            stderr[0], "error: the run guard has not been observed on Linux yet",
            "{r}"
        );
        assert_eq!(
            words(stderr.last().unwrap())[1..],
            str_vec(&[
                "run",
                path_str(&w.run_dir),
                "--plugin-dir",
                path_str(&plugin),
                "--unguarded"
            ]),
            "{r}"
        );
    }

    /// Ruling 4: each refusal is the first of those left, in the module's order; each names
    /// only what it found, and with all of them gone the launch takes the run.
    #[test]
    fn test_a_guarded_launchs_refusals_come_in_their_order() {
        // The session can't be planned: Claude Code's records would be kept where the guard
        // can't tell (Task 14).
        let unplanned = (
            "CLAUDE_CODE_PROJECT_DIR_NAME",
            "error: CLAUDE_CODE_PROJECT_DIR_NAME is set (work): where Claude Code then keeps this \
             session's records is not established, so the session's commands could not be kept \
             from reading them",
        );
        let mut w = World::guardable_with(SUPERVISOR_ROUTE);
        not_macos(&mut w);
        w.env
            .set(unplanned.0, "work")
            .set("FAKE_CLAUDE_VERSION", "2.1.321 (Claude Code)")
            .set("FAKE_CLAUDE_AUTH_STATUS", TEAM_LOGIN);
        server_policy(&w);
        let was = before(&w);
        let r = guarded(&w);
        let stderr = assert_guard_refusal(&w, &r, &was, false);
        assert_eq!(
            stderr[0], "error: the run guard has not been observed on Linux yet",
            "{r}"
        );
        w.env.set("LEADHAND_TEST_PLATFORM", "macos");
        let r = guarded(&w);
        assert_guard_refusal(&w, &r, &was, true);
        assert_eq!(refusal_text(&r), CODEX_REFUSAL, "{r}");
        // The rest, in a run of the claude-only preset.
        let mut w = World::guardable();
        w.env
            .set(unplanned.0, "work")
            .set("FAKE_CLAUDE_VERSION", "2.1.321 (Claude Code)")
            .set("FAKE_CLAUDE_AUTH_STATUS", TEAM_LOGIN);
        let policy = server_policy(&w);
        let was = before(&w);
        let r = guarded(&w);
        let stderr = assert_guard_refusal(&w, &r, &was, false);
        assert_eq!(stderr[0], unplanned.1, "{r}");
        w.env.remove(unplanned.0);
        let r = guarded(&w);
        let stderr = assert_guard_refusal(&w, &r, &was, false);
        assert_eq!(
            stderr[0],
            "error: Claude Code 2.1.321 is older than 2.1.322, the oldest a guarded launch \
             takes; update it with: claude update",
            "{r}"
        );
        w.env.set("FAKE_CLAUDE_VERSION", "2.1.322 (Claude Code)");
        let r = guarded(&w);
        let stderr = assert_guard_refusal(&w, &r, &was, false);
        assert_eq!(
            stderr[0],
            format!(
                "error: leadhand can't verify the managed policy: {} holds a policy a server \
                 delivered, which can change while a session runs",
                path_str(&policy)
            ),
            "{r}"
        );
        fs::remove_file(&policy).unwrap();
        let r = guarded(&w);
        let stderr = assert_guard_refusal(&w, &r, &was, false);
        assert_eq!(
            stderr[0],
            "error: this login can receive managed settings from a server or a gateway: it is \
             a claude.ai team subscription (subscriptionType \"team\"), whose organization's \
             server can send managed settings",
            "{r}"
        );
        w.env.remove("FAKE_CLAUDE_AUTH_STATUS");
        let r = guarded(&w);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(w.starts().len(), was.1 + 1, "{r}");
        assert_eq!(w.events("launched").len(), 1, "{r}");
    }

    /// A version or a login the launch can't tell is refused (ruling 6): `claude auth status`
    /// failing leaves the login one leadhand can't place.
    #[test]
    fn test_a_guarded_launch_refuses_a_version_or_a_login_it_cant_tell() {
        let mut w = World::guardable();
        w.env
            .set("FAKE_CLAUDE_VERSION", "Claude Code, some version");
        let was = before(&w);
        let r = guarded(&w);
        let stderr = assert_guard_refusal(&w, &r, &was, false);
        assert_eq!(
            stderr[0],
            "error: cannot tell Claude Code's version: `claude --version` printed \
             \"Claude Code, some version\"",
            "{r}"
        );
        w.env
            .remove("FAKE_CLAUDE_VERSION")
            .set("FAKE_CLAUDE_AUTH_EXIT", "1");
        let r = guarded(&w);
        let stderr = assert_guard_refusal(&w, &r, &was, false);
        assert_eq!(
            stderr[0],
            "error: cannot tell whether this login can receive managed settings: \
             `claude auth status` failed (exit status: 1)",
            "{r}"
        );
        w.env
            .remove("FAKE_CLAUDE_AUTH_EXIT")
            .set("FAKE_CLAUDE_AUTH_STATUS", r#"{"loggedIn": true}"#);
        let r = guarded(&w);
        let stderr = assert_guard_refusal(&w, &r, &was, false);
        assert_eq!(
            stderr[0],
            "error: cannot tell whether this login can receive managed settings: \
             `claude auth status` gives no authMethod",
            "{r}"
        );
        assert_nothing_made(&w);
    }

    /// Ruling 6: `claude auth status` runs in the environment the session gets, the operator's
    /// carried `env` included, so the login it reports is the session's.
    #[test]
    fn test_a_guarded_launch_asks_for_the_login_the_session_gets() {
        let w = World::guardable();
        user_settings(
            &w,
            r#"{"env": {"FAKE_CLAUDE_AUTH_STATUS": "{\"loggedIn\": true, \"authMethod\": \"api_key\", \"apiProvider\": \"firstParty\"}"}}"#,
        );
        let was = before(&w);
        let r = guarded(&w);
        let stderr = assert_guard_refusal(&w, &r, &was, false);
        assert_eq!(
            stderr[0],
            "error: this login can receive managed settings from a server or a gateway: it is \
             an API key (authMethod \"api_key\")",
            "{r}"
        );
    }

    /// A managed settings file that sets what leadhand can't verify refuses the launch, naming
    /// the file and the key; the launch reads the managed folder the testing hook names, so no
    /// managed source of the machine the test runs on is read.
    #[test]
    fn test_a_guarded_launch_refuses_a_managed_settings_file_it_cant_verify() {
        let w = World::guardable();
        let path = managed_settings(&w, r#"{"sandbox": {"excludedCommands": ["make *"]}}"#);
        let was = before(&w);
        let r = guarded(&w);
        let stderr = assert_guard_refusal(&w, &r, &was, false);
        assert_eq!(
            stderr[0],
            format!(
                "error: leadhand can't verify the managed policy: {} sets \
                 sandbox.excludedCommands, which runs the commands it names outside the sandbox",
                path_str(&path)
            ),
            "{r}"
        );
        assert_nothing_made(&w);
    }

    /// Ruling 5: an unguarded launch refuses none of them, and records in `passed` the ID of
    /// each a guarded launch would have refused, in their order.
    #[test]
    fn test_an_unguarded_launch_records_each_refusal_a_guarded_launch_would_have_made() {
        let mut w = World::guardable_with(SUPERVISOR_ROUTE);
        not_macos(&mut w);
        w.env
            .set("FAKE_CLAUDE_VERSION", "2.1.321 (Claude Code)")
            .set("FAKE_CLAUDE_AUTH_STATUS", TEAM_LOGIN);
        server_policy(&w);
        let r = w.run(&[]);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(w.starts().len(), 1);
        let launched = w.events("launched");
        assert_eq!(launched.len(), 1);
        assert_eq!(launched[0]["guard"], "off");
        assert_eq!(
            launched[0]["passed"],
            Json::from(
                &[
                    "unobserved_platform",
                    "codex_routes",
                    "claude_version",
                    "managed_policy",
                    "login"
                ][..]
            )
        );
    }

    /// Ruling 5: a check an unguarded launch can't make never stops it, and is recorded as
    /// one a guarded launch would have refused.
    #[test]
    fn test_an_unguarded_launch_records_a_check_it_cant_make_and_goes_on() {
        let w = World::guardable();
        let cant_tell = RunOpts {
            env: &[
                ("FAKE_CLAUDE_VERSION", "Claude Code, some version"),
                ("FAKE_CLAUDE_AUTH_EXIT", "1"),
            ],
            ..RunOpts::default()
        };
        let r = w.run_with(&[], cant_tell);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(w.starts().len(), 1);
        let launched = w.events("launched");
        assert_eq!(
            launched[0]["passed"],
            Json::from(&["claude_version", "login"][..])
        );
    }
}
