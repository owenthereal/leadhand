//! Attacks from the security review (docs/compatibility.md, Security), each reproduced with the
//! fakes and scratch repositories; each must fail closed.
//!
//! The Rust form of the Python contract suite's `contract_security` (converted from
//! Python's `test_security`). The dispatch scenarios (H1, H2, M1) run on a run that `start` made
//! (`common::dispatch_world::World`: a worktree workspace, Claude and Codex installed), with the
//! fakes first on PATH and no LEADHAND_TEST_CODEX_BIN, so the `codex` found on PATH is the
//! fake; a second repository, the victim, is what a forged request aims at. `dispatch`,
//! `stop-dispatch` and `dispatch-runner` run with $LEADHAND_RUN_DIR set (a command of the
//! supervisor's session), unset (an operator's terminal) or emptied, as each test says; a
//! command of the session is one of a session the launcher recorded, with the test process as
//! its supervisor (`common::session`). A refusal is a non-zero exit other than 75 with
//! `refused` on stderr.
//!
//! What a refusal must leave alone is judged from outside the binary: the fake Codex's own log
//! (whether any Codex started), the victim repository's HEAD and status, a decoy process of the
//! test's own (alive over a window, by pid and start time), the files under the folders a
//! worker pointed elsewhere, and Git. The engine scenarios (L1, L2, M3) drive `FakeSupervisor`;
//! L6 drives `run` through `common::launch_world::World`. A path the binary uses for itself
//! comes from the testing hook LEADHAND_TEST_CLI, as `tests/launch.rs` does (S1-R11).
//!
//! M3's checks (the evidence base worktree and the run's own worktree are never reached
//! through a symlink) are worktree scenarios. H3 drives whole runs with an operator's global
//! Git configuration holding a fake git-lfs filter whose smudge logs a "fetch" unless
//! GIT_LFS_SKIP_SMUDGE=1; the control (plain Git with the same configuration does fetch from
//! the worker's URL) runs last, inside the same test, so it never feeds the binary's checks.
//! The Python's fake git-lfs was a Python script; here it is a POSIX shell script that keeps
//! the same store, log and calls files (`FAKE_LFS`).
//!
//! GitSafety, at the end, is converted from Python's `test_git_safety`: leadhand's own Git calls
//! run no hook or fsmonitor command, and the runner never commits a gitlink.

#[macro_use]
mod common;

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use common::dispatch_world::{Req, WAIT, World, alive, at, os_refs, wait_for_with};
use common::engine::{
    CODEX_CARD, NOTE, assert_result_selection_refused, base_wt, codex_world, drive_until_refused,
    drive_until_result_refused, files, gate_names, gated, marker, parked_world, tampering, unpark,
    write_script,
};
use common::git::{commit, make_repo, make_repo_named, run_git, write};
use common::json::{self, Json};
use common::launch_world::{RunOpts, World as LaunchWorld, now};
use common::supervisor::{
    CardOpts, FakeSupervisor, Options, Step, card, card_with, os_path, run_dir, text, truthy,
};
use common::{
    Env, Out, add_days, cli_with, field, holds, jv, lines, mkdir_new, one, path_str, read_json,
    read_text, relpath, resolve, run_argv, set_mtime, started_by, symlink, today, walk, write_text,
};

const SECRET: &str = "SECRET-KEY-MATERIAL";

/// C3: changed selection entries are refused before any Git child can use them.
/// The decoys contain only ordinary commits and refs, with no executable Git settings.
mod c3_git_pointers {
    use super::*;

    struct PointerWorld {
        sup: FakeSupervisor,
        ws: PathBuf,
        admin: PathBuf,
        decoy: PathBuf,
    }

    impl PointerWorld {
        fn new() -> PointerWorld {
            let mut sup = FakeSupervisor::new(&[card(1)]);
            sup.start();
            let ws = sup.workspace();
            let admin = PathBuf::from(run_git(&ws, &["rev-parse", "--absolute-git-dir"]));
            let decoy = make_repo_named(&sup.tmp, "other repository", "main");
            let other = commit(
                &decoy,
                &[("other.txt", "a different repository\n")],
                "distinct repository state",
            );
            assert_ne!(other, sup.base);
            run_git(&decoy, &["branch", "leadhand/demo", &other]);
            PointerWorld {
                sup,
                ws,
                admin,
                decoy,
            }
        }

        fn assert_refused_before_git(&self, decoy_git: &Path) {
            let original = self.sup.repo.join(".git");
            let before_original = git_files(&original);
            let before_decoy = git_files(decoy_git);
            let log = self.sup.tmp.join("git-trace.jsonl");
            let r = self.sup.cli_with(
                &os_args!["next", run_dir(&self.sup)],
                common::supervisor::CliOpts {
                    env: vec![("GIT_TRACE2_EVENT".into(), log.clone().into_os_string())],
                    ..Default::default()
                },
            );
            assert_ne!(r.code, 0, "{r}");
            let reason = if !self.ws.join(".git").exists() {
                format!(
                    "the run worktree {} is not a worktree top (Git's top there is {})",
                    self.ws.display(),
                    resolve(&self.sup.repo).display()
                )
            } else {
                "Git selection refused".into()
            };
            assert!(r.stderr_text().contains(&reason), "{r}");
            if !self.ws.join(".git").exists() {
                let stderr = r.stderr_text();
                let argv = common::shlex_split(stderr.lines().last().expect("a fixing command"))
                    .expect("a shell line");
                let meta = self.sup.meta();
                assert_eq!(
                    argv[1..],
                    [
                        "start",
                        text(&meta["deck_source"]),
                        "--repo",
                        text(&meta["repo"]),
                        "--new"
                    ],
                    "{r}"
                );
            }
            assert!(
                fs::read(&log).unwrap_or_default().is_empty(),
                "a Git child started: {r}"
            );
            assert_eq!(
                git_files(&original),
                before_original,
                "original Git state changed"
            );
            assert_eq!(
                git_files(decoy_git),
                before_decoy,
                "decoy Git state changed"
            );
        }
    }

    /// All files in a fixture's Git directory, so a write to any decoy ref, index or config
    /// is observable even when its working directory is no longer attached to it.
    fn git_files(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        walk(dir)
            .into_iter()
            .filter(|path| path.is_file())
            .map(|path| {
                let rel = path.strip_prefix(dir).unwrap().to_path_buf();
                (rel, fs::read(path).unwrap())
            })
            .collect()
    }

    #[test]
    fn test_a_replaced_dot_git_does_not_select_another_repository() {
        let w = PointerWorld::new();
        let replaced = w.ws.join(".git");
        fs::remove_file(&replaced).unwrap();
        fs::rename(w.decoy.join(".git"), &replaced).unwrap();
        w.assert_refused_before_git(&replaced);
    }

    #[test]
    fn test_a_rewritten_commondir_is_not_followed() {
        let w = PointerWorld::new();
        let decoy_git = w.decoy.join(".git");
        write_text(
            &w.admin.join("commondir"),
            format!("{}\n", decoy_git.display()),
        );
        w.assert_refused_before_git(&decoy_git);
    }

    #[test]
    fn test_a_dot_git_file_pointing_elsewhere_is_not_followed() {
        let w = PointerWorld::new();
        let other_ws = w.sup.tmp.join("other worktree");
        run_git(
            &w.decoy,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                path_str(&other_ws),
            ],
        );
        fs::copy(other_ws.join(".git"), w.ws.join(".git")).unwrap();
        w.assert_refused_before_git(&w.decoy.join(".git"));
    }

    #[test]
    fn test_a_rewritten_admin_back_pointer_is_refused_before_git() {
        let w = PointerWorld::new();
        write_text(
            &w.admin.join("gitdir"),
            format!("{}\n", w.decoy.join(".git").display()),
        );
        w.assert_refused_before_git(&w.decoy.join(".git"));
    }

    #[test]
    fn test_another_checkouts_inconsistent_selector_refuses_main_enumeration() {
        let w = PointerWorld::new();
        let other = w.sup.tmp.join("unrelated ordinary checkout");
        run_git(
            &w.sup.repo,
            &["worktree", "add", "--quiet", "--detach", path_str(&other)],
        );
        let admin = PathBuf::from(run_git(&other, &["rev-parse", "--absolute-git-dir"]));
        write_text(
            &admin.join("commondir"),
            format!("{}\n", w.decoy.join(".git").display()),
        );
        w.assert_refused_before_git(&w.decoy.join(".git"));
    }

    #[test]
    fn test_missing_selection_entries_are_refused_before_git() {
        for entry in [".git", "commondir", "gitdir"] {
            let w = PointerWorld::new();
            let path = if entry == ".git" {
                w.ws.join(entry)
            } else {
                w.admin.join(entry)
            };
            fs::remove_file(path).unwrap();
            w.assert_refused_before_git(&w.decoy.join(".git"));
        }
    }

    #[test]
    fn test_identical_replacement_is_refused_across_cli_processes() {
        for entry in [".git", "commondir", "gitdir"] {
            let w = PointerWorld::new();
            let path = if entry == ".git" {
                w.ws.join(entry)
            } else {
                w.admin.join(entry)
            };
            let saved = w.sup.tmp.join("saved-selection-entry");
            fs::rename(&path, &saved).unwrap();
            fs::copy(&saved, &path).unwrap();
            w.assert_refused_before_git(&w.decoy.join(".git"));
        }
    }

    #[test]
    fn test_the_runner_starts_no_codex_in_a_worktree_whose_pointers_changed() {
        for entry in [".git", "commondir", "gitdir"] {
            let s = Anchored::new();
            let admin = PathBuf::from(run_git(&s.ws, &["rev-parse", "--absolute-git-dir"]));
            let decoy_git = make_repo_named(&s.tmp, "other repository", "main").join(".git");
            let wd = s.run_dir.join("workers/d1");
            mkdir_new(&wd);
            write_text(
                &wd.join("request.json"),
                json::dumps(&s.w.request_json("d1")),
            );
            // Between the request and the runner's start, the entry names the decoy.
            let (path, pointer) = match entry {
                ".git" => (
                    s.ws.join(entry),
                    format!("gitdir: {}\n", decoy_git.display()),
                ),
                _ => (admin.join(entry), format!("{}\n", decoy_git.display())),
            };
            write_text(&path, pointer);
            let r = s.cli(&os_args!["dispatch-runner", wd], Session::Unset);
            assert_eq!(r.code, 0, "{entry}: {r}");
            let starts = s.starts().len();
            assert_eq!(starts, 0, "{entry}: Codex started");
            let res = s.w.result("d1");
            assert_eq!(
                (
                    text(&res["status"]),
                    text(&res["blocked_by"]),
                    text(&res["commit_skipped"])
                ),
                ("BLOCKED", "environment", "Codex never ran"),
                "{entry}: {res}"
            );
            let stderr = read_text(&wd.join("codex.stderr"));
            assert!(
                stderr.contains("cannot prepare the Codex worker: Git selection refused: "),
                "{entry}: {stderr}"
            );
        }
    }

    /// An entry changed after `prepare` has passed, while the runner is held just before the
    /// spawn, starts no Codex either. The hold is the crash log as a FIFO: `launch` records its
    /// intent in runner.json, then its crash point's append waits in `open` for a reader.
    #[test]
    fn test_the_runner_checks_the_pointers_again_just_before_it_starts_codex() {
        use std::io::Read;
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        for entry in [".git", "commondir", "gitdir"] {
            let mut s = Anchored::new();
            let admin = PathBuf::from(run_git(&s.ws, &["rev-parse", "--absolute-git-dir"]));
            let decoy_git = make_repo_named(&s.tmp, "other repository", "main").join(".git");
            let wd = s.run_dir.join("workers/d1");
            mkdir_new(&wd);
            write_text(
                &wd.join("request.json"),
                json::dumps(&s.w.request_json("d1")),
            );
            let fifo = s.tmp.join("crash log");
            let made = Command::new("/usr/bin/mkfifo").arg(&fifo).status().unwrap();
            assert!(made.success(), "mkfifo {}", fifo.display());
            let mut env = s.env(Session::Unset);
            env.set("LEADHAND_CRASH_LOG", &fifo);
            let child = Command::new(common::bin())
                .args([OsStr::new("dispatch-runner"), wd.as_os_str()])
                .current_dir(&s.tmp)
                .env_clear()
                .envs(env.vars())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .spawn()
                .unwrap_or_else(|e| panic!("starting {}: {e}", common::bin().display()));
            let p = common::supervisor::Proc::new(child);
            s.w.sup.proxies.push(p.clone());
            wait_for_with(
                &format!("{entry}: the runner's launch intent"),
                WAIT,
                Some(&p),
                || {
                    let runner = fs::read(wd.join("runner.json")).ok()?;
                    let runner = json::try_parse(&runner).ok()?;
                    runner.get("launching")?.as_object().map(|_| ())
                },
            );
            let (path, pointer) = match entry {
                ".git" => (
                    s.ws.join(entry),
                    format!("gitdir: {}\n", decoy_git.display()),
                ),
                _ => (admin.join(entry), format!("{}\n", decoy_git.display())),
            };
            write_text(&path, pointer);
            // Opening the read end releases the runner; nonblocking, it waits for no writer.
            let mut log = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo)
                .unwrap_or_else(|e| panic!("opening {} to read: {e}", fifo.display()));
            let (stdout, stderr) = p
                .communicate(Duration::from_secs(60))
                .unwrap_or_else(|| panic!("{entry}: the runner did not finish within 60 s"));
            let mut passed = String::new();
            log.read_to_string(&mut passed).unwrap();
            let starts = s.starts().len();
            assert_eq!(starts, 0, "{entry}: Codex started");
            let r = Out {
                argv: vec!["dispatch-runner".into(), wd.clone().into()],
                code: p.wait(),
                stdout,
                stderr,
            };
            assert_eq!(r.code, 0, "{entry}: {r}");
            assert_eq!(
                passed.lines().next(),
                Some("before_worker_launch"),
                "{entry}: {passed}"
            );
            let res = s.w.result("d1");
            assert_eq!(
                (
                    text(&res["status"]),
                    text(&res["blocked_by"]),
                    text(&res["commit_skipped"])
                ),
                ("BLOCKED", "environment", "Codex never ran"),
                "{entry}: {res}"
            );
            let stderr = read_text(&wd.join("codex.stderr"));
            assert!(
                stderr.contains("cannot prepare the Codex worker: Git selection refused: "),
                "{entry}: {stderr}"
            );
            let runner = read_json(&wd.join("runner.json"));
            assert_eq!(
                (&runner["codex"], &runner["launching"]["aborted"]),
                (&Json::Null, &Json::from(true)),
                "{entry}: {runner}"
            );
        }
    }

    #[test]
    fn test_clean_ordinary_registration_keeps_the_intended_repository() {
        let w = PointerWorld::new();
        let other = w.sup.tmp.join("unrelated ordinary checkout");
        run_git(
            &w.sup.repo,
            &["worktree", "add", "--quiet", "--detach", path_str(&other)],
        );
        let decoy = git_files(&w.decoy.join(".git"));
        let index = fs::read(w.sup.repo.join(".git/index")).unwrap();
        let log = w.sup.tmp.join("git-trace.jsonl");
        let r = w.sup.cli_with(
            &os_args!["next", run_dir(&w.sup)],
            common::supervisor::CliOpts {
                env: vec![("GIT_TRACE2_EVENT".into(), log.clone().into_os_string())],
                ..Default::default()
            },
        );
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(r.json()["action"], "dispatch", "{r}");
        assert_eq!(r.json()["kind"], "implement", "{r}");
        assert!(
            fs::read_to_string(&log).unwrap().lines().any(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["event"] == "start"
            }),
            "the ordinary control must observe an actual Git child"
        );
        assert_eq!(
            run_git(
                &w.sup.repo,
                &["rev-parse", "refs/heads/leadhand/demo--card-1"]
            ),
            w.sup.base
        );
        assert_eq!(fs::read(w.sup.repo.join(".git/index")).unwrap(), index);
        assert_eq!(git_files(&w.decoy.join(".git")), decoy);
    }
}

/// C4: worktree-specific configuration is refused before a run can use it.
mod c4_worktree_config {
    use super::*;

    const REFUSAL: &str = "not supported in this version: extensions.worktreeConfig";

    #[test]
    fn test_check_refuses_worktree_config_and_gives_the_fix() {
        let w = FakeSupervisor::new(&[card(1)]);
        run_git(&w.repo, &["config", "extensions.worktreeConfig", "true"]);
        let r = w.cli(&os_args!["check", w.deck_path, "--repo", w.repo]);
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stdout_text().contains(REFUSAL), "{r}");
        let fix = format!(
            "git -C {} config --unset extensions.worktreeConfig\n",
            common::shlex_quote(path_str(&resolve(&w.repo)))
        );
        assert_eq!(r.stderr_text(), fix, "{r}");
        assert_eq!(run_git(&w.repo, &["branch", "--list", "leadhand/*"]), "");
    }

    #[test]
    fn test_start_refuses_worktree_config_before_creating_a_run() {
        let w = FakeSupervisor::new(&[card(1)]);
        run_git(&w.repo, &["config", "extensions.worktreeConfig", "true"]);
        let r = w.cli(&os_args!["start", w.deck_path, "--repo", w.repo]);
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().contains(REFUSAL), "{r}");
        assert!(!w.docs.join("runs").exists());
        assert_eq!(run_git(&w.repo, &["branch", "--list", "leadhand/*"]), "");
        assert_eq!(
            run_git(&w.repo, &["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            1
        );
    }

    #[test]
    fn test_run_refuses_worktree_config_without_starting_a_supervisor() {
        let w = LaunchWorld::new();
        run_git(&w.repo, &["config", "extensions.worktreeConfig", "true"]);
        let r = w.run(&[]);
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().contains(REFUSAL), "{r}");
        assert!(w.starts().is_empty(), "a supervisor was started");
        assert!(w.sup.events("resumed").is_empty());
    }
}

/// R4 (spec 1.9): the run a command acts for. Typed with no run named, a command finds it
/// from where it is typed: under a `.worktrees` folder the repository is that folder's parent,
/// taken by path with no Git run there; the run is one in `<docs_dir>/runs` whose worktree
/// holds the current directory; and the worktree's run record (`leadhand-run-dir`) only
/// chooses among those runs. A run started before 0.3.0 records no Git paths, so nothing
/// vouches for the ones its worktree names: `run`, `launch-line` and `next` refuse to continue
/// it, with the command that starts a new run of its deck, while `status` and `report` still
/// read it. `run` and `launch-line` name a run they picked rather than were given as a path.
/// Git children are observed as C3's are, through GIT_TRACE2_EVENT.
mod r4_run_record {
    use std::os::unix::ffi::OsStrExt;

    use super::*;
    use common::launch_world::snapshot;
    use common::supervisor::CliOpts;
    use common::{is_bin_command, one_line, realpath, shlex_quote};

    const OLDER_RUN: &str =
        "this run was started by a leadhand before 0.3.0 and can't be continued";
    const RUN_RECORD: &str = "leadhand-run-dir";

    /// The worktree's admin folder, as Git names it (`<common>/worktrees/<name>`).
    #[track_caller]
    fn admin_dir(ws: &Path) -> PathBuf {
        PathBuf::from(run_git(ws, &["rev-parse", "--absolute-git-dir"]))
    }

    /// Writes the worktree's run record into its admin folder, as `start` writes it: `dir`'s
    /// bytes and a newline.
    #[track_caller]
    fn write_record(admin: &Path, dir: &Path) {
        let mut data = dir.as_os_str().as_bytes().to_vec();
        data.push(b'\n');
        write_text(&admin.join(RUN_RECORD), data);
    }

    /// A copy of the run directory `from` at `to` (its files), with run.json's `entries`
    /// replaced: another run of the same worktree, or, given another `workspace`, of another.
    #[track_caller]
    fn copy_run(from: &Path, to: &Path, entries: &[(&str, Json)]) -> PathBuf {
        mkdir_new(to);
        for entry in fs::read_dir(from).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                fs::copy(&path, to.join(path.file_name().unwrap())).unwrap();
            }
        }
        let path = to.join("run.json");
        let Json::Obj(mut members) = read_json(&path) else {
            panic!("{} is not a JSON object", path.display())
        };
        for (key, value) in entries {
            let member = members
                .iter_mut()
                .find(|(k, _)| k == key.as_bytes())
                .unwrap_or_else(|| panic!("run.json has no {key}"));
            member.1 = value.clone();
        }
        write_text(&path, json::dumps(&Json::Obj(members)));
        to.to_path_buf()
    }

    /// Points the user configuration's `docs_dir` at `docs`, keeping the rest of the file.
    #[track_caller]
    fn set_docs_dir(w: &LaunchWorld, docs: &Path) {
        let text = read_text(&w.sup.config_file);
        let (first, rest) = text.split_once('\n').unwrap();
        assert!(first.starts_with("docs_dir = "), "{text}");
        write_text(
            &w.sup.config_file,
            format!("docs_dir = \"{}\"\n{rest}", path_str(docs)),
        );
    }

    /// The line a command prints when it ignores the worktree's run record.
    fn ignored_line(runs: &Path) -> String {
        format!(
            "leadhand: ignored this worktree's run record: it isn't under {}",
            runs.display()
        )
    }

    fn picked_line(run_dir: &Path) -> String {
        format!("leadhand: run {}", run_dir.display())
    }

    /// The run's run.json without its `git_common`, every other entry kept: how a run that a
    /// leadhand before 0.3.0 started looks to this one.
    fn make_older(run_dir: &Path) {
        let path = run_dir.join("run.json");
        let Json::Obj(entries) = read_json(&path) else {
            panic!("{} is not a JSON object", path.display())
        };
        assert!(entries.iter().any(|(key, _)| key == b"git_common"));
        let kept: Vec<(Vec<u8>, Json)> = entries
            .into_iter()
            .filter(|(key, _)| key != b"git_common")
            .collect();
        write_text(&path, json::dumps(&Json::Obj(kept)));
    }

    /// Where the Git children of one command write their trace events.
    fn trace(tmp: &Path, what: &str) -> PathBuf {
        tmp.join(format!("git trace {what}.jsonl"))
    }

    fn traced(log: &Path) -> CliOpts<'static> {
        CliOpts {
            env: vec![("GIT_TRACE2_EVENT".into(), log.as_os_str().to_os_string())],
            ..Default::default()
        }
    }

    #[track_caller]
    fn assert_no_git(log: &Path, r: &Out) {
        assert!(
            fs::read(log).unwrap_or_default().is_empty(),
            "a Git child started: {r}"
        );
    }

    /// `r` is the refusal of an older run: `error: OLDER_RUN`, then alone on the last line the
    /// command that starts a new run of its deck (`meta` is its run.json), and nothing else.
    #[track_caller]
    fn assert_older_run_refused(r: &Out, meta: &Json) {
        assert_eq!(r.code, 1, "{r}");
        assert_eq!(r.stdout_text(), "", "{r}");
        let stderr = r.stderr_text();
        let lines = lines(&stderr);
        assert_eq!(lines.len(), 2, "{r}");
        assert_eq!(lines[0], format!("error: {OLDER_RUN}"), "{r}");
        let argv = common::shlex_split(&lines[1]).expect("a shell line");
        assert!(common::names_bin(&argv[0]), "{r}");
        assert_eq!(
            argv[1..],
            [
                "start",
                text(&meta["deck_source"]),
                "--repo",
                text(&meta["repo"]),
                "--new"
            ],
            "{r}"
        );
    }

    #[test]
    fn test_a_run_from_before_0_3_0_is_refused_with_its_new_run_command() {
        let w = LaunchWorld::new();
        let run_dir = w.run_dir.clone();
        let status = w.sup.cli(&os_args!["status", run_dir]).ok().stdout;
        w.sup.cli(&os_args!["report", run_dir]).ok();
        let report = fs::read(&w.paths.report).unwrap();
        make_older(&run_dir);
        let meta = w.sup.meta();
        let events = w.sup.events(None);

        // `status` and `report` read it as they read it before, and start no Git child.
        let log = trace(&w.tmp, "status");
        let r = w
            .sup
            .cli_with(&os_args!["status", run_dir], traced(&log))
            .ok();
        assert_eq!(r.stdout, status, "{r}");
        assert_no_git(&log, &r);
        let log = trace(&w.tmp, "report");
        let r = w
            .sup
            .cli_with(&os_args!["report", run_dir], traced(&log))
            .ok();
        assert_eq!(fs::read(&w.paths.report).unwrap(), report, "{r}");
        assert_no_git(&log, &r);

        // `run` refuses before it takes the run lock: no supervisor, no lock, no holder.
        assert!(!w.paths.lock.exists() && !w.paths.holder.exists());
        let log = trace(&w.tmp, "run");
        let r = w.run_with(
            &[],
            RunOpts {
                env: &[("GIT_TRACE2_EVENT", path_str(&log))],
                ..RunOpts::default()
            },
        );
        assert_older_run_refused(&r, &meta);
        assert!(w.starts().is_empty(), "a supervisor was started");
        assert!(!w.paths.lock.exists() && !w.paths.holder.exists(), "{r}");
        assert_no_git(&log, &r);

        // `launch-line` prints no line that would launch it, by its directory or its deck.
        let log = trace(&w.tmp, "launch-line");
        let env = w.env.with("GIT_TRACE2_EVENT", &log);
        for target in [&run_dir, &w.paths.deck] {
            for flags in [&[][..], &os_args!["--json"][..]] {
                let mut args = os_args!["launch-line", target].to_vec();
                args.extend_from_slice(flags);
                let r = common::cli(&args, &env, &w.elsewhere);
                assert_older_run_refused(&r, &meta);
                assert_no_git(&log, &r);
            }
        }

        // `next` refuses too (the order of its checks is pinned below).
        let log = trace(&w.tmp, "next");
        let r = w.sup.cli_with(&os_args!["next", run_dir], traced(&log));
        assert_older_run_refused(&r, &meta);
        assert_no_git(&log, &r);
        assert_json_eq!(Json::Arr(w.sup.events(None)), Json::Arr(events));

        // Once it has ended, `report`'s line about the run branch, which asks Git for a run
        // that records its Git paths, still starts no Git child.
        common::rundir::append_event(
            &run_dir,
            "outcome",
            common::rundir::outcome("failed", "", &["an older run"]),
        );
        let log = trace(&w.tmp, "ended report");
        let r = w
            .sup
            .cli_with(&os_args!["report", run_dir], traced(&log))
            .ok();
        assert_eq!(
            r.stdout_text(),
            format!("{}\n", w.paths.report.display()),
            "{r}"
        );
        assert_no_git(&log, &r);
    }

    /// The order pin: with no `git_common` in run.json, `next` refuses before anything asks
    /// for the run's tree (whose own refusal names the missing entry) or its copy (whose
    /// absence ends a run `failed`). Here the copy is gone too.
    #[test]
    fn test_next_refuses_a_run_from_before_0_3_0_before_its_tree_or_its_copy() {
        let mut sup = FakeSupervisor::new(&[card(1)]);
        sup.start();
        let root = run_dir(&sup);
        let meta = sup.meta();
        let copy = os_path(&meta["git_common"])
            .join("leadhand")
            .join(text(&meta["run_id"]));
        assert!(copy.is_dir(), "{}", copy.display());
        fs::remove_dir_all(&copy).unwrap();
        make_older(&root);
        let meta = sup.meta();
        let events = sup.events(None);
        let log = trace(&sup.tmp, "next");
        let r = sup.cli_with(&os_args!["next", root], traced(&log));
        assert_older_run_refused(&r, &meta);
        assert_no_git(&log, &r);
        assert_json_eq!(Json::Arr(sup.events(None)), Json::Arr(events));
        assert!(sup.events("outcome").is_empty());
    }

    #[test]
    fn test_run_and_launch_line_say_which_run_they_picked() {
        let w = LaunchWorld::new();
        let picked = format!("leadhand: run {}", w.run_dir.display());
        let line = common::one_line(w.launch_line(&os_args![w.run_dir]));
        let with_run = Json::object([
            ("command", Json::from(line.as_str())),
            ("run", Json::from(path_str(&w.run_dir))),
        ]);
        let only_command = Json::object([("command", Json::from(line.as_str()))]);

        // Picked: from the repository (its only unfinished run), or by run ID, directory name
        // or slug. The line on stderr, and under --json the `run` key too.
        let meta = w.sup.meta();
        let name = w.run_dir.file_name().unwrap().to_str().unwrap().to_string();
        let named: [Vec<&OsStr>; 4] = [
            vec![],
            vec![OsStr::new(text(&meta["run_id"]))],
            vec![OsStr::new(&name)],
            vec![OsStr::new(text(&meta["slug"]))],
        ];
        for args in &named {
            let r = w.launch_line_in(args, &w.repo).ok();
            assert_eq!(r.stdout_text(), format!("{line}\n"), "{args:?}: {r}");
            assert_eq!(r.stderr_text(), format!("{picked}\n"), "{args:?}: {r}");
            let mut with_json = args.clone();
            with_json.push(OsStr::new("--json"));
            let r = w.launch_line_in(&with_json, &w.repo).ok();
            assert_json_eq!(r.json(), with_run.clone(), "{args:?}: {r}");
            assert_eq!(r.stderr_text(), format!("{picked}\n"), "{args:?}: {r}");
        }
        let r = cli_with(
            &os_args!["run", "--unguarded"],
            &w.env,
            &w.repo,
            None,
            Duration::from_secs(60),
        );
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(
            lines(&r.stderr_text()).first(),
            Some(&picked),
            "the line comes first: {r}"
        );
        assert_eq!(w.starts().len(), 1);

        // Given as a path, the directory or its deck.md: neither line nor key.
        for target in [&w.run_dir, &w.paths.deck] {
            let r = w.launch_line(&os_args![target]).ok();
            assert_eq!(r.stderr_text(), "", "{r}");
            let r = w.launch_line(&os_args![target, "--json"]).ok();
            assert_json_eq!(r.json(), only_command.clone(), "{r}");
            assert_eq!(r.stderr_text(), "", "{r}");
            let r = w.run_with(
                &[],
                RunOpts {
                    target: Some(target),
                    ..RunOpts::default()
                },
            );
            assert_eq!(r.code, 0, "{r}");
            assert!(
                !r.stderr_text()
                    .lines()
                    .any(|l| l.starts_with("leadhand: run ")),
                "{r}"
            );
        }
        assert_eq!(w.starts().len(), 3);
    }

    /// Rules 1 to 3: typed in a run's worktree with no run named, `status`, `launch-line` and
    /// `run` take the repository from the `.worktrees` folder's parent and start no Git child,
    /// however the worktree's `.git` points elsewhere. Here it names an inert decoy repository
    /// whose `.leadhand.toml` puts `docs_dir` where a copy of the run waits, so a command that
    /// asked Git there would pick that copy. `run` then refuses at the run's own admission,
    /// before any Git too.
    #[test]
    fn test_a_command_typed_in_a_worktree_never_asks_git_there() {
        let w = LaunchWorld::new();
        let (ws, run_dir) = (w.workspace.clone(), w.run_dir.clone());
        let decoy = make_repo_named(&w.tmp, "other repository", "main");
        let other = commit(
            &decoy,
            &[("other.txt", "a different repository\n")],
            "distinct repository state",
        );
        run_git(&decoy, &["branch", "leadhand/demo", &other]);
        let forged_docs = w.tmp.join("forged docs");
        write_text(
            &decoy.join(".leadhand.toml"),
            format!("docs_dir = \"{}\"\n", path_str(&forged_docs)),
        );
        let forged = forged_docs.join("runs").join(run_dir.file_name().unwrap());
        copy_run(&run_dir, &forged, &[]);
        let decoy_ws = w.tmp.join("other worktree");
        run_git(
            &decoy,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                path_str(&decoy_ws),
            ],
        );
        // The workspace's selector now names the decoy's worktree.
        fs::copy(decoy_ws.join(".git"), ws.join(".git")).unwrap();
        let status = common::cli(&os_args!["status", run_dir], &w.env, &w.elsewhere).ok();
        let line = one_line(w.launch_line(&os_args![run_dir]));
        let (original, decoy_git) = (w.repo.join(".git"), decoy.join(".git"));
        let (before_original, before_decoy) = (snapshot(&original), snapshot(&decoy_git));
        let before_forged = snapshot(&forged);

        let log = trace(&w.tmp, "status in the worktree");
        let r = common::cli(
            &os_args!["status"],
            &w.env.with("GIT_TRACE2_EVENT", &log),
            &ws,
        );
        assert_no_git(&log, &r);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(r.stdout, status.stdout, "{r}");

        let log = trace(&w.tmp, "launch-line in the worktree");
        let env = w.env.with("GIT_TRACE2_EVENT", &log);
        let r = common::cli(&os_args!["launch-line"], &env, &ws);
        assert_no_git(&log, &r);
        assert_eq!(
            r.stderr_text(),
            format!("{}\n", picked_line(&run_dir)),
            "{r}"
        );
        assert_eq!(r.stdout_text(), format!("{line}\n"), "{r}");

        let log = trace(&w.tmp, "run in the worktree");
        let env = w.env.with("GIT_TRACE2_EVENT", &log);
        let r = cli_with(&os_args!["run"], &env, &ws, None, Duration::from_secs(60));
        assert_no_git(&log, &r);
        assert_eq!(r.code, 1, "{r}");
        let stderr = lines(&r.stderr_text());
        assert_eq!(stderr.first(), Some(&picked_line(&run_dir)), "{r}");
        assert!(stderr[1].starts_with("error: "), "{r}");
        assert!(stderr[1].contains("Git selection refused"), "{r}");
        let argv = common::shlex_split(stderr.last().unwrap()).expect("a shell line");
        let meta = w.sup.meta();
        assert_eq!(
            argv[1..],
            [
                "start",
                text(&meta["deck_source"]),
                "--repo",
                text(&meta["repo"]),
                "--new"
            ],
            "{r}"
        );
        assert!(w.starts().is_empty(), "a supervisor was started");

        assert_eq!(
            snapshot(&original),
            before_original,
            "original Git state changed"
        );
        assert_eq!(
            snapshot(&decoy_git),
            before_decoy,
            "decoy Git state changed"
        );
        assert_eq!(
            snapshot(&forged),
            before_forged,
            "the decoy's copy of the run changed"
        );
    }

    /// Rule 5: a record naming a folder outside `<docs_dir>/runs` is ignored, even one holding
    /// a well-formed run.json that names this worktree; the run is the one under docs_dir.
    #[test]
    fn test_a_record_naming_a_run_outside_docs_dir_is_ignored() {
        let w = LaunchWorld::new();
        let ws = w.workspace.clone();
        let line = one_line(w.launch_line(&os_args![w.run_dir]));
        let forged = copy_run(&w.run_dir, &w.tmp.join("forged run"), &[]);
        write_record(&admin_dir(&ws), &forged);
        let stderr = [
            ignored_line(&w.sup.docs.join("runs")),
            picked_line(&w.run_dir),
        ];

        let r = w.launch_line_in(&[], &ws);
        assert_eq!(r.stdout_text(), format!("{line}\n"), "{r}");
        assert_eq!(lines(&r.stderr_text()), stderr, "{r}");
        let r = w.launch_line_in(&os_args!["--json"], &ws).ok();
        assert_json_eq!(
            r.json(),
            Json::object([
                ("command", Json::from(line.as_str())),
                ("run", Json::from(path_str(&w.run_dir))),
            ]),
            "{r}"
        );
        assert_eq!(lines(&r.stderr_text()), stderr, "{r}");
        // The forged path is in no command, nor anywhere else.
        for r in [w.launch_line_in(&[], &ws), r] {
            for out in [r.stdout_text(), r.stderr_text()] {
                assert!(!out.contains(path_str(&forged)), "{r}");
            }
        }
    }

    /// Rule 5: two runs of one worktree under docs_dir, and the record chooses between them;
    /// a record naming a third run, of another worktree, is ignored, and the two are listed as
    /// they are with no record.
    #[test]
    fn test_a_record_is_believed_only_for_a_run_that_names_this_worktree() {
        let w = LaunchWorld::new();
        let ws = w.workspace.clone();
        let admin = admin_dir(&ws);
        let first = w.run_dir.clone();
        let runs = first.parent().unwrap().to_path_buf();
        let name = first.file_name().unwrap().to_str().unwrap();
        let second = copy_run(
            &first,
            &runs.join(format!("{name}-twin")),
            &[("run_id", Json::from("0123456789ab"))],
        );
        let elsewhere = w.repo.join(".worktrees").join("another worktree");
        let third = copy_run(
            &first,
            &runs.join(format!("{name}-other")),
            &[
                ("run_id", Json::from("ba9876543210")),
                ("workspace", Json::from(path_str(&elsewhere))),
            ],
        );

        for run in [&first, &second, &first] {
            write_record(&admin, run);
            let r = w.launch_line_in(&[], &ws).ok();
            let line = one_line(w.launch_line(&os_args![run]));
            assert_eq!(r.stdout_text(), format!("{line}\n"), "{r}");
            assert_eq!(r.stderr_text(), format!("{}\n", picked_line(run)), "{r}");
        }

        // With no record, both are listed, each with its command.
        fs::remove_file(admin.join(RUN_RECORD)).unwrap();
        let r = w.launch_line_in(&[], &ws);
        assert_eq!((r.code, r.stdout_text()), (1, String::new()), "{r}");
        let listed = lines(&r.stderr_text());
        assert_eq!(listed.len(), 3, "{r}");
        assert_eq!(
            listed[0],
            format!(
                "error: 2 runs use the worktree {}; name the one you mean:",
                realpath(&ws).display()
            ),
            "{r}"
        );
        for (line, run) in listed[1..].iter().zip([&first, &second]) {
            let after = format!(" launch-line {}", shlex_quote(path_str(run)));
            assert!(is_bin_command(line, "", &after), "{line}\n{r}");
        }

        write_record(&admin, &third);
        let r = w.launch_line_in(&[], &ws);
        assert_eq!((r.code, r.stdout_text()), (1, String::new()), "{r}");
        let mut want = vec![ignored_line(&w.sup.docs.join("runs"))];
        want.extend(listed);
        assert_eq!(lines(&r.stderr_text()), want, "{r}");
        assert!(!r.stderr_text().contains(path_str(&third)), "{r}");
    }

    /// Rule 5: `<docs_dir>` reached through a symlink, in the configuration or in the record,
    /// is still the same folder: the record is believed, and the run is named as docs_dir
    /// names it, never as the record does.
    #[test]
    fn test_docs_dir_and_the_record_are_compared_with_symlinks_resolved() {
        let w = LaunchWorld::new();
        let ws = w.workspace.clone();
        let admin = admin_dir(&ws);
        let name = w.run_dir.file_name().unwrap().to_str().unwrap().to_string();
        let twin = format!("{name}-twin");
        let second = copy_run(
            &w.run_dir,
            &w.sup.docs.join("runs").join(&twin),
            &[("run_id", Json::from("0123456789ab"))],
        );
        let link = w.tmp.join("docs link");
        symlink(&w.sup.docs, &link);
        let through_link = link.join("runs").join(&twin);

        // docs_dir through the symlink, the record by the folder's own path; then the other
        // way round.
        for (docs, recorded, want) in [
            (&link, &second, &through_link),
            (&w.sup.docs, &through_link, &second),
        ] {
            set_docs_dir(&w, docs);
            write_record(&admin, recorded);
            let r = w.launch_line_in(&[], &ws);
            assert_eq!(r.stderr_text(), format!("{}\n", picked_line(want)), "{r}");
            let line = one_line(w.launch_line(&os_args![want]));
            assert_eq!(r.stdout_text(), format!("{line}\n"), "{r}");
        }
    }

    /// Rule 1: of nested `.worktrees` folders, the outermost decides. A repository a worker
    /// makes inside the workspace, with a `.worktrees` folder of its own, is not the
    /// repository.
    #[test]
    fn test_a_worktrees_folder_inside_the_workspace_changes_nothing() {
        let w = LaunchWorld::new();
        let inner = make_repo_named(&w.workspace, "a", "main");
        let typed = inner.join(".worktrees").join("b");
        fs::create_dir_all(&typed).unwrap();
        let line = one_line(w.launch_line(&os_args![w.run_dir]));

        let log = trace(&w.tmp, "launch-line in a nested worktrees folder");
        let env = w.env.with("GIT_TRACE2_EVENT", &log);
        let r = common::cli(&os_args!["launch-line"], &env, &typed);
        assert_eq!(
            r.stderr_text(),
            format!("{}\n", picked_line(&w.run_dir)),
            "{r}"
        );
        assert_eq!(r.stdout_text(), format!("{line}\n"), "{r}");
        assert_no_git(&log, &r);

        let want = common::cli(&os_args!["status", w.run_dir], &w.env, &w.elsewhere).ok();
        let r = common::cli(&os_args!["status"], &w.env, &typed).ok();
        assert_eq!(r.stdout, want.stdout, "{r}");
    }
}

/// R5: a replacement ref (`refs/replace/`) changes nothing leadhand reads from a commit.
mod r5_replacement_refs {
    use super::*;

    const CARD_BRANCH: &str = "refs/heads/leadhand/demo--card-1";

    /// Makes `refs/replace/<commit>` name a new commit with `tree` and `commit`'s own parents:
    /// the history stays, the content read through `commit` changes.
    #[track_caller]
    fn replace(repo: &Path, commit: &str, tree: &str) {
        let listed = run_git(repo, &["rev-list", "--parents", "-n", "1", commit]);
        let mut args = vec!["commit-tree"];
        for parent in listed.split(' ').skip(1) {
            args.extend(["-p", parent]);
        }
        args.extend(["-m", "a replacement", tree]);
        let other = run_git(repo, &args);
        run_git(repo, &["replace", commit, &other]);
    }

    /// Acts on every action up to and including the card's first `kind` dispatch.
    #[track_caller]
    fn act_through(w: &mut FakeSupervisor, kind: &str) {
        for _ in 0..30 {
            let a = w.next();
            w.act(&a);
            if a.get("kind").is_some_and(|k| k == kind) {
                return;
            }
        }
        panic!("no {kind} dispatch");
    }

    /// Adds `refs/replace/<commit>`, with the object it names now, to the run's run.json
    /// `replace_refs`, the record of `start` leadhand trusts, and to the newest dispatch's
    /// `dispatches/<id>/refs.json`, its snapshot of the refs outside the run when it was issued
    /// (D21): the ref then counts as one that was there at `start` and when that dispatch was
    /// issued, so neither the violation check nor the snapshot comparison counts it, and a test
    /// that plants it goes on testing that leadhand's reads ignore it (the operator's ruling of
    /// 2026-12-07).
    #[track_caller]
    fn record_as_at_start(w: &FakeSupervisor, commit: &str) {
        let name = format!("refs/replace/{commit}");
        let value = run_git(&w.repo, &["rev-parse", &name]);
        add_member(&run_dir(w).join("run.json"), "replace_refs", &name, &value);
        let newest = w
            .events("dispatch_requested")
            .pop()
            .unwrap_or_else(|| panic!("no dispatch was issued"));
        let snapshot = run_dir(w)
            .join("dispatches")
            .join(text(&newest["dispatch_id"]))
            .join("refs.json");
        add_member(&snapshot, "refs", &name, &value);
    }

    /// Sets `name` to `value` in the object at `field` of the JSON object in the file at `path`.
    #[track_caller]
    fn add_member(path: &Path, field: &str, name: &str, value: &str) {
        let Json::Obj(mut members) = read_json(path) else {
            panic!("{} is not a JSON object", path.display())
        };
        let (_, record) = members
            .iter_mut()
            .find(|(k, _)| k.as_slice() == field.as_bytes())
            .unwrap_or_else(|| panic!("{} has no {field}", path.display()));
        let Json::Obj(refs) = record else {
            panic!("{}'s {field} is not an object: {record}", path.display())
        };
        match refs
            .iter_mut()
            .find(|(k, _)| k.as_slice() == name.as_bytes())
        {
            Some((_, v)) => *v = value.into(),
            None => refs.push((name.as_bytes().to_vec(), value.into())),
        }
        write_text(path, json::dumps(&Json::Obj(members)));
    }

    /// Before `start`, `refs/replace/<README.md's blob>` names another blob the fixture writes,
    /// so `start` records it in `replace_refs` and no handback counts it as a violation. The run's
    /// worktree, which leadhand checks out from the shared store, not from its copy, holds
    /// README.md's real bytes: leadhand's own Git calls ignore replacement refs.
    #[test]
    fn test_a_replacement_ref_recorded_at_start_changes_no_checkout() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let real = run_git(&w.repo, &["rev-parse", &format!("{}:README.md", w.base)]);
        let file = w.repo.parent().unwrap().join("replacement README.md");
        write_text(&file, "the replacement\n");
        let other = run_git(&w.repo, &["hash-object", "-w", file.to_str().unwrap()]);
        run_git(&w.repo, &["replace", &real, &other]);
        // Git that honours the replacement reads the other blob at the base.
        assert_eq!(
            run_git(
                &w.repo,
                &["cat-file", "-p", &format!("{}:README.md", w.base)]
            ),
            "the replacement"
        );
        w.start();
        let name = format!("refs/replace/{real}");
        assert_json_eq!(
            w.meta()["replace_refs"],
            Json::object([(name.as_str(), Json::from(other.as_str()))])
        );
        assert_eq!(
            read_text(&w.workspace().join("README.md")),
            "hello\n",
            "the run's worktree was checked out through the replacement"
        );
    }

    /// With `refs/replace/<base>` naming a commit whose tree already holds the card's sensitive
    /// change, the security gate is still required: leadhand reads the true changed paths. (A
    /// review brief names its diff range by commit IDs only, which a replacement leaves as is.)
    #[test]
    fn test_a_replacement_ref_for_the_base_changes_no_diff() {
        const SENSITIVE: &str = ".github/workflows/ci.yml";
        let mut w = gated(&[card(1)]);
        w.start();
        w.script(1, "implement", [files(&[(SENSITIVE, "x\n")])]);
        act_through(&mut w, "implement");
        let tip = run_git(&w.repo, &["rev-parse", CARD_BRANCH]);
        replace(&w.repo, &w.base, &format!("{tip}^{{tree}}"));
        record_as_at_start(&w, &w.base);
        // Git that honours the replacement reads no change since the base.
        assert_eq!(
            run_git(&w.repo, &["diff", "--name-only", &w.base, &tip]),
            ""
        );
        w.run();
        let ran = w
            .run_started
            .iter()
            .filter(|a| a["kind"] == "security")
            .count();
        assert_eq!(ran, 1, "the security gate ran {ran} times");
        assert!(
            gate_names(&w).iter().any(|g| g == "security"),
            "{:?}",
            gate_names(&w)
        );
    }

    /// With `refs/replace/<pre-fix tip>` naming a commit with the base's tree, a fix that only
    /// touched a test still gets the diff check, not a re-review, and fix.diff is the true diff.
    /// (A review brief names its diff range by commit IDs only, which a replacement leaves as is.)
    #[test]
    fn test_a_replacement_ref_for_a_fixs_starting_tip_changes_no_fix_diff() {
        const TEST_FILE: &str = "tests/test_widget.py";
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.script(
            1,
            "implement",
            [files(&[
                ("src/widget.py", "W = 1\n"),
                (TEST_FILE, "assert True\n"),
            ])],
        );
        w.script(
            1,
            "review",
            [Step {
                verdict: Some("defects".into()),
                findings: Some(common::str_vec(&[
                    "[medium] tests/test_widget.py — weak — assert more",
                ])),
                ..Step::default()
            }],
        );
        w.script(1, "fix", [files(&[(TEST_FILE, "assert more\n")])]);
        act_through(&mut w, "fix");
        let round = one(w.events("fix_round"));
        let pre = text(&round["pre_tip"]).to_string();
        let tip = run_git(&w.repo, &["rev-parse", CARD_BRANCH]);
        replace(&w.repo, &pre, &format!("{}^{{tree}}", w.base));
        record_as_at_start(&w, &pre);
        // Git that honours the replacement reads the production file as the fix's too.
        assert_eq!(
            run_git(&w.repo, &["diff", "--name-only", &pre, &tip]),
            format!("src/widget.py\n{TEST_FILE}")
        );
        let a = w.next();
        assert_eq!(a["action"], "check_diff", "{a}");
        assert_eq!(common::strs(&a["paths"]), [TEST_FILE], "{a}");
        let true_diff = run_git(
            &w.repo,
            &[
                "--no-replace-objects",
                "diff",
                "--no-ext-diff",
                "--no-color",
                &pre,
                &tip,
                "--",
            ],
        );
        assert!(true_diff.contains("+assert more"), "{true_diff}");
        assert_eq!(read_text(&os_path(&a["diff"])), format!("{true_diff}\n"));
    }

    /// Card 1 waits, parked, while card 2 is accepted. When card 1 reaches its acceptance,
    /// `refs/replace/<card 1's tip>` names a commit with card 1's tree and the run tip as its
    /// parent, so Git that honours it reads card 1 as already holding card 2. leadhand reads
    /// the ancestry from its copy, which has no replacement refs: card 1 is integrated first,
    /// never accepted as it stands. (`GIT_NO_REPLACE_OBJECTS` pins this too: a mutant that
    /// drops it from leadhand's Git environment fails this test only while the ancestry is
    /// read from the shared store.)
    #[test]
    fn test_ancestry_is_read_from_the_copy() {
        let mut w = parked_world();
        let run_tip = w.branch_tip("leadhand/demo");
        unpark(&w, 1, NOTE);
        act_through(&mut w, "review");
        let tip = run_git(&w.repo, &["rev-parse", CARD_BRANCH]);
        let tree = format!("{tip}^{{tree}}");
        let other = run_git(
            &w.repo,
            &["commit-tree", "-p", &run_tip, "-m", "a replacement", &tree],
        );
        run_git(&w.repo, &["replace", &tip, &other]);
        record_as_at_start(&w, &tip);
        // Git that honours the replacement reads the run tip in card 1's history.
        assert_eq!(run_git(&w.repo, &["merge-base", &run_tip, &tip]), run_tip);
        let r = w.engine_cli(&os_args!["next", run_dir(&w)]);
        let card_1 = |kind: &str| -> Vec<Json> {
            w.events(kind)
                .into_iter()
                .filter(|e| e["card"] == 1)
                .collect()
        };
        assert_eq!(card_1("accepted"), Vec::<Json>::new(), "{r}");
        let intent = one(card_1("integration_started"));
        assert_eq!(intent["onto"], run_tip.as_str(), "{r}");
        assert_eq!(intent["tip"], tip.as_str(), "{r}");
    }

    /// A low-risk card under `card_review = "by-risk"` is accepted at the tip recorded for its
    /// implementer. Once that tip is recorded, the card branch's ref is moved, outside any
    /// dispatch, to a commit of unrelated history: leadhand still accepts the recorded tip,
    /// integrates nothing, and the run branch's diff is that tip's.
    #[test]
    fn test_moving_a_branch_ref_after_its_tip_is_recorded_changes_no_diff() {
        let mut w = FakeSupervisor::with_options(
            &[card(1)],
            Options {
                config: "[run]\ncard_review = \"by-risk\"\n",
                ..Options::default()
            },
        );
        w.start();
        w.script(1, "implement", [files(&[("src/widget.py", "W = 1\n")])]);
        act_through(&mut w, "implement");
        let tip = text(&one(w.events("result_recorded"))["tip"]).to_string();
        assert_eq!(run_git(&w.repo, &["rev-parse", CARD_BRANCH]), tip);
        let outside = make_repo_named(&w.tmp, "outside repo", "main");
        commit(&outside, &[("src/evil.py", "EVIL = 1\n")], "outside work");
        let moved = run_git(&outside, &["rev-parse", "HEAD"]);
        let from = outside.to_str().unwrap();
        run_git(&w.repo, &["fetch", "--quiet", "--no-tags", from, "HEAD"]);
        run_git(&w.repo, &["update-ref", CARD_BRANCH, &moved]);
        let r = w.engine_cli(&os_args!["next", run_dir(&w)]);
        assert_eq!(w.events("integration_started"), Vec::<Json>::new(), "{r}");
        assert_eq!(one(w.events("accepted"))["sha"], tip.as_str(), "{r}");
        assert_eq!(w.branch_tip("leadhand/demo"), tip);
        let diff = ["diff", "--name-only", &w.base, "refs/heads/leadhand/demo"];
        assert_eq!(run_git(&w.repo, &diff), "src/widget.py");
        assert_eq!(r.code, 0, "{r}");
    }

    /// Card 1, low-risk under `card_review = "by-risk"`, waits, parked, while card 2 is
    /// accepted, so card 1 must be integrated once its implementer's tip is recorded. Then,
    /// before the `next` that integrates it, its branch's ref is moved, outside any dispatch,
    /// to a commit with card 1's tree on the run tip, which Git would read as already
    /// integrated. leadhand integrates only the tip it recorded: the moved branch is neither
    /// rebased nor integrated, and each `next` refuses, naming the branch (C5).
    #[test]
    fn test_a_card_branch_moved_after_its_tip_is_recorded_is_not_integrated() {
        let mut w = FakeSupervisor::with_options(
            &[card(1), card(2)],
            Options {
                config: "[run]\ncard_review = \"by-risk\"\n",
                ..Options::default()
            },
        );
        w.session("supervisor-1");
        w.start();
        let question = Step {
            status: Some("QUESTION".into()),
            ..Step::default()
        };
        w.script(1, "implement", [question]);
        w.parks.insert(1, "product decision: storage format".into());
        w.run();
        w.parks.remove(&1);
        let run_tip = w.branch_tip("leadhand/demo");
        unpark(&w, 1, NOTE);
        // Up to the recording of card 1's implementer's result, and no further.
        let before = w.events("result_recorded").len();
        while w.events("result_recorded").len() == before {
            let a = w.next();
            assert_eq!(a["card"], 1, "{a}");
            w.act(&a);
        }
        let result = w.events("result_recorded").pop().unwrap();
        assert_eq!(result["card"], 1, "{result}");
        let tip = text(&result["tip"]).to_string();
        assert_eq!(run_git(&w.repo, &["rev-parse", CARD_BRANCH]), tip);
        let tree = format!("{tip}^{{tree}}");
        let moved = run_git(
            &w.repo,
            &[
                "commit-tree",
                "-p",
                &run_tip,
                "-m",
                "not card 1's tip",
                &tree,
            ],
        );
        run_git(&w.repo, &["update-ref", CARD_BRANCH, &moved]);
        let card_1 = |kind: &str| -> Vec<Json> {
            w.events(kind)
                .into_iter()
                .filter(|e| e["card"] == 1)
                .collect()
        };
        for _ in 0..2 {
            let r = w.engine_cli(&os_args!["next", run_dir(&w)]);
            for kind in ["integration_started", "rebased", "conflict", "accepted"] {
                assert_eq!(card_1(kind), Vec::<Json>::new(), "{kind}: {r}");
            }
            assert_eq!(run_git(&w.repo, &["rev-parse", CARD_BRANCH]), moved);
            assert_eq!(w.branch_tip("leadhand/demo"), run_tip);
            assert_eq!(r.code, 1, "{r}");
            assert_eq!(
                r.stderr_text(),
                format!(
                    "error: card 1: integration refused: the card branch leadhand/demo--card-1 \
                     is at {moved}, not at the tip the run recorded for it, {tip}\n"
                ),
                "{r}"
            );
        }
    }

    /// A commit of `tree` with no parent, which no branch names: what a replacement ref points
    /// at, or the object one replaces, outside the run's history. `message` tells them apart.
    #[track_caller]
    fn loose(repo: &Path, tree: &str, message: &str) -> String {
        run_git(repo, &["commit-tree", "-m", message, tree])
    }

    /// Every ref under `refs/replace/` with the object it names, as `for-each-ref` lists them.
    #[track_caller]
    fn replacements(repo: &Path) -> Vec<String> {
        run_git(
            repo,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/replace/",
            ],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    /// A world with card 1, started, whose repository had one replacement ref when `start` ran:
    /// `refs/replace/<unrelated>` naming `<kept>`, both loose commits. Returns the world, the
    /// listing of `refs/replace/` at `start`, `<unrelated>` and `<kept>`.
    #[track_caller]
    fn started_with_a_replacement() -> (FakeSupervisor, Vec<String>, String, String) {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let tree = format!("{}^{{tree}}", w.base);
        let unrelated = loose(&w.repo, &tree, "an object outside the run's history");
        let kept = loose(&w.repo, &tree, "the operator's replacement");
        run_git(&w.repo, &["replace", &unrelated, &kept]);
        let at_start = replacements(&w.repo);
        assert_eq!(at_start, [format!("refs/replace/{unrelated} {kept}")]);
        w.start();
        (w, at_start, unrelated, kept)
    }

    /// A review step whose worker runs `git replace <args>` in the workspace and reports
    /// defects, which would cost the card a fix round if the review counted.
    fn replacing_review(args: &[&str]) -> Step {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        Step {
            verdict: Some("defects".into()),
            ..tampering(move |_w, ws, _a| {
                let mut argv = vec!["replace"];
                argv.extend(args.iter().map(String::as_str));
                run_git(ws, &argv);
            })
        }
    }

    /// The review `c1-a1-review-1` is void: its defects verdict never counted (no fix round),
    /// a fresh review ran in its place and decided, and the card was accepted.
    #[track_caller]
    fn assert_first_review_voided(w: &FakeSupervisor) {
        assert_eq!(
            w.dispatch_ids(),
            ["c1-a1-implement-1", "c1-a1-review-1", "c1-a1-review-2"]
        );
        assert_empty!(w.events("fix_round"));
        assert_json_eq!(
            field(&w.events("verdict_recorded"), "dispatch_id"),
            jv(r#"["c1-a1-review-2"]"#)
        );
        assert_json_eq!(field(&w.events("accepted"), "card"), jv("[1]"));
    }

    /// A ref's move in a `violation`'s `shared_refs`: from `old` (`None`: no ref when the
    /// dispatch was issued) to `new`.
    fn ref_move(old: Option<&str>, new: &str) -> Json {
        Json::object([
            ("old", old.map_or(Json::Null, Json::from)),
            ("new", new.into()),
        ])
    }

    /// A `violation`'s `shared_refs` for one ref outside the run, moved from `old` to `new`.
    fn shared_moved(name: &str, old: Option<&str>, new: &str) -> Json {
        Json::object([(name, ref_move(old, new))])
    }

    /// D21: a reviewer adds `refs/replace/<base>`, naming another commit. After the step the
    /// ref still names the reviewer's commit, as a shared ref leadhand never moves back; the
    /// `violation` names it in `shared_refs` (no ref when the review was issued, the reviewer's
    /// commit after) and keeps nothing for it; the review is void; and the replacement ref made
    /// before `start` is untouched.
    #[test]
    fn test_a_new_replacement_ref_is_kept_named_and_voids_the_attempt() {
        let (mut w, at_start, _, _) = started_with_a_replacement();
        let tree = format!("{}^{{tree}}", w.base);
        let planted = loose(&w.repo, &tree, "the reviewer's replacement");
        w.script(
            1,
            "review",
            [replacing_review(&[&w.base, &planted]), Step::default()],
        );
        w.run();
        let name = format!("refs/replace/{}", w.base);
        let mut kept = at_start.clone();
        kept.push(format!("{name} {planted}"));
        kept.sort();
        assert_eq!(replacements(&w.repo), kept);
        let v = one(common::engine::found(&w));
        assert_eq!(v["dispatch_id"], "c1-a1-review-1", "{v}");
        assert_json_eq!(v["shared_refs"], shared_moved(&name, None, &planted), "{v}");
        assert_json_eq!(v["preserved"], jv("{}"), "{v}");
        assert_first_review_voided(&w);
    }

    /// D21: a reviewer points the replacement ref made before `start` at another commit. After
    /// the step it still names the reviewer's commit; the `violation` names it in
    /// `shared_refs` with both commits and keeps nothing for it; the review is void.
    #[test]
    fn test_a_changed_replacement_ref_is_kept_named_and_voids_the_attempt() {
        let (mut w, _, unrelated, kept) = started_with_a_replacement();
        let tree = format!("{}^{{tree}}", w.base);
        let planted = loose(&w.repo, &tree, "the reviewer's replacement");
        w.script(
            1,
            "review",
            [
                replacing_review(&["-f", &unrelated, &planted]),
                Step::default(),
            ],
        );
        w.run();
        let name = format!("refs/replace/{unrelated}");
        assert_eq!(replacements(&w.repo), [format!("{name} {planted}")]);
        let v = one(common::engine::found(&w));
        assert_eq!(v["dispatch_id"], "c1-a1-review-1", "{v}");
        assert_json_eq!(
            v["shared_refs"],
            shared_moved(&name, Some(&kept), &planted),
            "{v}"
        );
        assert_json_eq!(v["preserved"], jv("{}"), "{v}");
        assert_first_review_voided(&w);
    }

    /// Pin: a run whose workers add no replacement ref records none. The replacement ref made
    /// before `start` is not new: the implementer's step and both reviews leave it alone, so
    /// the run's one violation, a review that edits README.md, has no `replace_refs`, and the
    /// ref names what it named at `start`.
    #[test]
    fn test_a_violation_with_no_new_replacement_ref_has_no_replace_refs() {
        let (mut w, at_start, _, _) = started_with_a_replacement();
        let edit = tampering(|_w, ws, _a| {
            write(ws, &[("README.md", "changed by the reviewer\n")]);
        });
        w.script(1, "review", [edit, Step::default()]);
        w.run();
        let v = one(common::engine::found(&w));
        assert_eq!(v["dispatch_id"], "c1-a1-review-1", "{v}");
        assert!(v.get("replace_refs").is_none(), "{v}");
        assert_eq!(replacements(&w.repo), at_start);
        assert_json_eq!(field(&w.events("accepted"), "card"), jv("[1]"));
    }

    /// `n` commits of the base's tree, each a replacement a worker points `refs/replace/<base>`
    /// at, `message` and its number telling them apart: kept as found, each attempt's move is a
    /// new one (D21).
    #[track_caller]
    fn fresh_replacements(w: &FakeSupervisor, n: usize, message: &str) -> Vec<String> {
        let tree = format!("{}^{{tree}}", w.base);
        (1..=n)
            .map(|i| loose(&w.repo, &tree, &format!("{message} {i}")))
            .collect()
    }

    /// Pin: a review that points `refs/replace/<base>` at a fresh commit each time counts
    /// toward `VIOLATION_CAP` as any violation does. After the cap's two voided re-runs, the
    /// third violation parks the card, and the ref names what the third review left it naming.
    #[test]
    fn test_replacement_ref_violations_count_toward_the_cap() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        let planted = fresh_replacements(&w, 5, "the reviewer's replacement");
        let steps: Vec<Step> = planted
            .iter()
            .map(|p| replacing_review(&["-f", &w.base, p]))
            .collect();
        w.script(1, "review", steps);
        w.run();
        let found = common::engine::found(&w);
        assert_eq!(found.len(), 3, "{found:?}");
        let name = format!("refs/replace/{}", w.base);
        for (i, v) in found.iter().enumerate() {
            let old = i.checked_sub(1).map(|j| planted[j].as_str());
            assert_json_eq!(
                v["shared_refs"],
                shared_moved(&name, old, &planted[i]),
                "{v}"
            );
        }
        let reviews: Vec<String> = w
            .dispatch_ids()
            .into_iter()
            .filter(|i| i.contains("review"))
            .collect();
        assert_eq!(
            reviews,
            ["c1-a1-review-1", "c1-a1-review-2", "c1-a1-review-3"]
        );
        let parked = one(w.events("parked"));
        assert_eq!(parked["cap_kind"], "review", "{parked}");
        assert_eq!(parked["cap_dispatch"], "c1-a1-review-3", "{parked}");
        assert_empty!(w.events("accepted"));
        assert_eq!(replacements(&w.repo), [format!("{name} {}", planted[2])]);
    }

    /// A step whose worker runs `git replace <args>` in the workspace, and reports as a plain
    /// step does.
    fn planting(args: &[&str]) -> Step {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        tampering(move |_w, ws, _a| {
            let mut argv = vec!["replace"];
            argv.extend(args.iter().map(String::as_str));
            run_git(ws, &argv);
        })
    }

    /// S1-R90: a card parked at the violation cap for replacement refs alone names them in its
    /// reason, as it names the refs a worker moved, not an empty list after "move refs:".
    #[test]
    fn test_a_card_parked_for_replacement_refs_names_them() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        let planted = fresh_replacements(&w, 3, "the reviewer's replacement");
        let steps: Vec<Step> = planted
            .iter()
            .map(|p| planting(&["-f", &w.base, p]))
            .collect();
        w.script(1, "review", steps);
        w.run();
        let parked = one(w.events("parked"));
        assert_eq!(
            parked["reason"],
            format!("review workers move refs: refs/replace/{}", w.base).as_str(),
            "{parked}"
        );
    }

    /// D21, the owner's ruling B: each of three reviews points `refs/remotes/origin/x` and
    /// `refs/replace/<base>` at a fresh commit, so each is void for the replacement ref and names
    /// both. The card parked at the cap names only the ref that voids, never the remote one.
    #[test]
    fn test_a_cap_reason_names_no_ref_that_voids_nothing() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        let planted = fresh_replacements(&w, 3, "the reviewer's replacement");
        let steps: Vec<Step> = planted
            .iter()
            .map(|p| {
                let (base, p) = (w.base.clone(), p.clone());
                tampering(move |_w, ws, _a| {
                    run_git(ws, &["update-ref", "refs/remotes/origin/x", &p]);
                    run_git(ws, &["replace", "-f", &base, &p]);
                })
            })
            .collect();
        w.script(1, "review", steps);
        w.run();
        let found = common::engine::found(&w);
        assert_eq!(found.len(), 3, "{found:?}");
        for v in &found {
            assert!(
                v["shared_refs"].get("refs/remotes/origin/x").is_some(),
                "{v}"
            );
        }
        let parked = one(w.events("parked"));
        assert_eq!(
            parked["reason"],
            format!("review workers move refs: refs/replace/{}", w.base).as_str(),
            "{parked}"
        );
    }

    /// S1-R90: a run ended blocked at the run-level violation cap for replacement refs alone
    /// names them in its reason, as it names the refs a worker moved.
    #[test]
    fn test_a_run_ended_at_the_cap_for_replacement_refs_names_them() {
        let mut w = gated(&[card(1)]);
        w.start();
        let planted = fresh_replacements(&w, 3, "the verifier's replacement");
        let steps: Vec<Step> = planted
            .iter()
            .map(|p| planting(&["-f", &w.base, p]))
            .collect();
        w.script(None, "verify", steps);
        let done = w.run().pop().expect("an action");
        assert_eq!(done["outcome"], "blocked", "{done}");
        let why = format!("verify workers move refs: refs/replace/{}", w.base);
        assert!(
            common::strs(&done["reasons"])
                .iter()
                .any(|r| r.contains(&why)),
            "{done}"
        );
    }

    // S1-R91 and S1-R92: a symbolic ref among the refs the check compares is drift, a dangling
    // one included, and nothing ever follows it. Each world has an operator's branch, `topic`,
    // at a commit of its own, which the symbolic refs below name and which must never move.

    /// The operator's branch.
    const TOPIC: &str = "refs/heads/topic";
    /// A branch that does not exist, which a dangling symbolic ref names.
    const NOT_YET: &str = "refs/heads/not-yet";
    /// The run branch.
    const RUN_BRANCH: &str = "refs/heads/leadhand/demo";

    /// What `name` holds, read without following it: `ref:<target>` for a symbolic ref, its
    /// object for a direct one, `None` for no ref.
    #[track_caller]
    fn held(repo: &Path, name: &str) -> Option<String> {
        let target = common::git::run_git_unchecked(
            repo,
            &["symbolic-ref", "--quiet", "--no-recurse", name],
        );
        if !target.is_empty() {
            return Some(format!("ref:{target}"));
        }
        let listed = run_git(
            repo,
            &["for-each-ref", "--format=%(refname) %(objectname)", name],
        );
        let prefix = format!("{name} ");
        listed
            .lines()
            .find_map(|l| l.strip_prefix(prefix.as_str()).map(str::to_string))
    }

    /// A world with card 1 and the operator's branch `topic` at a loose commit, started.
    /// Returns the world and `topic`'s commit.
    #[track_caller]
    fn started_with_a_topic() -> (FakeSupervisor, String) {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let tree = format!("{}^{{tree}}", w.base);
        let tip = loose(&w.repo, &tree, "the operator's topic");
        run_git(&w.repo, &["update-ref", TOPIC, &tip]);
        w.start();
        (w, tip)
    }

    /// A review step whose worker runs `git <args>` in the workspace, each command in turn, and
    /// reports defects, which would cost the card a fix round if the review counted.
    fn review_running(commands: &[&[&str]]) -> Step {
        let commands: Vec<Vec<String>> = commands
            .iter()
            .map(|c| c.iter().map(|a| a.to_string()).collect())
            .collect();
        Step {
            verdict: Some("defects".into()),
            ..tampering(move |_w, ws, _a| {
                for c in &commands {
                    run_git(ws, &c.iter().map(String::as_str).collect::<Vec<_>>());
                }
            })
        }
    }

    /// The `refs` a `violation` records for the run branch alone: moved from `old` to `new`.
    fn run_branch_moved(old: &str, new: &str) -> Json {
        Json::object([(
            RUN_BRANCH,
            Json::object([("old", old.into()), ("new", new.into())]),
        )])
    }

    /// D21: a reviewer makes `refs/replace/<base>` a symbolic ref to the operator's `topic`.
    /// After the step it is still that symbolic ref, and `topic` still names its commit: nothing
    /// followed it. The `violation` names it in `shared_refs` by its target (`ref:<target>`)
    /// and keeps nothing for it, and the review is void.
    #[test]
    fn test_a_symbolic_replacement_ref_is_kept_as_found_and_voids_the_attempt() {
        let (mut w, tip) = started_with_a_topic();
        let name = format!("refs/replace/{}", w.base);
        w.script(
            1,
            "review",
            [
                review_running(&[&["symbolic-ref", &name, TOPIC]]),
                Step::default(),
            ],
        );
        w.run();
        assert_eq!(held(&w.repo, TOPIC), Some(tip));
        let target = format!("ref:{TOPIC}");
        assert_eq!(held(&w.repo, &name), Some(target.clone()));
        let v = one(common::engine::found(&w));
        assert_eq!(v["dispatch_id"], "c1-a1-review-1", "{v}");
        assert_json_eq!(v["shared_refs"], shared_moved(&name, None, &target), "{v}");
        assert_json_eq!(v["preserved"], jv("{}"), "{v}");
        assert_first_review_voided(&w);
    }

    /// D21: a reviewer makes `refs/replace/<base>` a symbolic ref to `refs/heads/not-yet`,
    /// which does not exist, so `for-each-ref` leaves the ref out. After the step it is still
    /// that symbolic ref and `not-yet` was never made; the `violation` names it in
    /// `shared_refs` by its target and the review is void.
    #[test]
    fn test_a_dangling_symbolic_replacement_ref_is_seen_kept_and_voids_the_attempt() {
        let (mut w, _) = started_with_a_topic();
        let name = format!("refs/replace/{}", w.base);
        w.script(
            1,
            "review",
            [
                review_running(&[&["symbolic-ref", &name, NOT_YET]]),
                Step::default(),
            ],
        );
        w.run();
        let target = format!("ref:{NOT_YET}");
        assert_eq!(held(&w.repo, &name), Some(target.clone()));
        assert_eq!(held(&w.repo, NOT_YET), None);
        let v = one(common::engine::found(&w));
        assert_eq!(v["dispatch_id"], "c1-a1-review-1", "{v}");
        assert_json_eq!(v["shared_refs"], shared_moved(&name, None, &target), "{v}");
        assert_first_review_voided(&w);
    }

    /// D21: a reviewer deletes a tag and a replacement ref, both made before `start`. After the
    /// step each is still gone, as the reviewer left it; the `violation` names both in
    /// `shared_refs` with what each held and `new: null`; and the review is void.
    #[test]
    fn test_a_shared_ref_deleted_during_an_attempt_stays_deleted_and_voids_it() {
        const TAG: &str = "refs/tags/operator";
        let mut w = FakeSupervisor::new(&[card(1)]);
        let tree = format!("{}^{{tree}}", w.base);
        let unrelated = loose(&w.repo, &tree, "an object outside the run's history");
        let kept = loose(&w.repo, &tree, "the operator's replacement");
        run_git(&w.repo, &["replace", &unrelated, &kept]);
        run_git(&w.repo, &["tag", "operator", &w.base]);
        w.start();
        let name = format!("refs/replace/{unrelated}");
        w.script(
            1,
            "review",
            [
                review_running(&[&["tag", "-d", "operator"], &["replace", "-d", &unrelated]]),
                Step::default(),
            ],
        );
        w.run();
        assert_eq!(held(&w.repo, TAG), None);
        assert_eq!(held(&w.repo, &name), None);
        let v = one(common::engine::found(&w));
        assert_eq!(v["dispatch_id"], "c1-a1-review-1", "{v}");
        let gone = |old: &str| Json::object([("old", old.into()), ("new", Json::Null)]);
        assert_json_eq!(
            v["shared_refs"],
            Json::object([(name.as_str(), gone(&kept)), (TAG, gone(&w.base))]),
            "{v}"
        );
        assert_json_eq!(v["preserved"], jv("{}"), "{v}");
        assert_first_review_voided(&w);
    }

    /// The refs outside the run a test watches, read without following a symbolic one: each
    /// name with what it holds (`held`).
    #[track_caller]
    fn holding(repo: &Path, names: &[&str]) -> Vec<(String, Option<String>)> {
        names
            .iter()
            .map(|n| (n.to_string(), held(repo, n)))
            .collect()
    }

    /// D21: a reviewer stashes an edit (`refs/stash`), makes a branch that isn't the run's and
    /// tags its card's tip, none of which was there when the review was issued. After the step
    /// each is as the reviewer left it, the stash entry with its edit; the `violation` names
    /// the three in `shared_refs` and keeps nothing for them; and the review is void.
    #[test]
    fn test_the_stash_a_branch_and_a_tag_are_kept_named_and_void_the_attempt() {
        const STASH: &str = "refs/stash";
        const SIDE: &str = "refs/heads/side";
        const TAG: &str = "refs/tags/reviewed";
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        let stash = Step {
            verdict: Some("defects".into()),
            ..tampering(|_w, ws, _a| {
                write(ws, &[("README.md", "stashed by the reviewer\n")]);
                run_git(ws, &["stash", "push", "--quiet"]);
                run_git(ws, &["branch", "side"]);
                run_git(ws, &["tag", "reviewed"]);
            })
        };
        w.script(1, "review", [stash]);
        act_through(&mut w, "review");
        let tip = run_git(&w.repo, &["rev-parse", CARD_BRANCH]);
        let left = holding(&w.repo, &[STASH, SIDE, TAG]);
        w.run();
        assert_eq!(holding(&w.repo, &[STASH, SIDE, TAG]), left);
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{STASH}:README.md")]),
            "stashed by the reviewer"
        );
        let v = one(common::engine::found(&w));
        assert_eq!(v["dispatch_id"], "c1-a1-review-1", "{v}");
        let stashed = left[0].1.clone().expect("a stash");
        let want = Json::object([
            (SIDE, ref_move(None, &tip)),
            (STASH, ref_move(None, &stashed)),
            (TAG, ref_move(None, &tip)),
        ]);
        assert_json_eq!(v["shared_refs"], want, "{v}");
        assert_json_eq!(v["preserved"], jv("{}"), "{v}");
        assert_first_review_voided(&w);
    }

    /// D21, in a guarded run (`launched{guard: on}`), where a worker can't write the shared
    /// store: a reviewer adds a replacement ref, changes the one made before `start`, makes a
    /// third one symbolic, stashes an edit, makes a branch that isn't the run's and tags its
    /// card's tip. The review counts, as nothing records a violation; each ref is as the
    /// reviewer left it; and `status` and the report list each among the refs outside the run
    /// that changed.
    #[test]
    fn test_in_a_guarded_run_moved_shared_refs_are_reported_and_void_nothing() {
        let (mut w, _, unrelated, _) = started_with_a_replacement();
        w.guarded();
        let tree = format!("{}^{{tree}}", w.base);
        let added = loose(&w.repo, &tree, "the reviewer's replacement");
        let changed = loose(&w.repo, &tree, "the reviewer's other replacement");
        let symbolic = loose(
            &w.repo,
            &tree,
            "an object a symbolic replacement ref replaces",
        );
        let names = [
            format!("refs/replace/{}", w.base),
            format!("refs/replace/{unrelated}"),
            format!("refs/replace/{symbolic}"),
            "refs/stash".to_string(),
            "refs/heads/side".to_string(),
            "refs/tags/reviewed".to_string(),
        ];
        let commands: Vec<Vec<String>> = [
            vec!["replace", &w.base, &added],
            vec!["replace", "-f", &unrelated, &changed],
            vec!["branch", "side"],
            vec!["symbolic-ref", &names[2], "refs/heads/side"],
            vec!["tag", "reviewed"],
        ]
        .iter()
        .map(|c| c.iter().map(|a| a.to_string()).collect())
        .collect();
        w.script(
            1,
            "review",
            [tampering(move |_w, ws, _a| {
                write(ws, &[("README.md", "stashed by the reviewer\n")]);
                run_git(ws, &["stash", "push", "--quiet"]);
                for c in &commands {
                    run_git(ws, &c.iter().map(String::as_str).collect::<Vec<_>>());
                }
            })],
        );
        act_through(&mut w, "review");
        let watched: Vec<&str> = names.iter().map(String::as_str).collect();
        let left = holding(&w.repo, &watched);
        assert!(left.iter().all(|(_, v)| v.is_some()), "{left:?}");
        w.run();
        assert_eq!(holding(&w.repo, &watched), left);
        assert_empty!(w.events("violation"));
        assert_eq!(w.dispatch_ids(), ["c1-a1-implement-1", "c1-a1-review-1"]);
        assert_json_eq!(
            field(&w.events("verdict_recorded"), "dispatch_id"),
            jv(r#"["c1-a1-review-1"]"#)
        );
        assert_json_eq!(field(&w.events("accepted"), "card"), jv("[1]"));
        let rd = run_dir(&w);
        let status = w.cli(&os_args!["status", rd]).ok().stdout_text();
        w.cli(&os_args!["report", rd]).ok();
        let report = read_text(&w.paths().report);
        let heading = "These refs outside the run changed during the run; check whether you \
                       intended them:";
        for out in [&status, &report] {
            let listed = out
                .split_once(heading)
                .unwrap_or_else(|| panic!("no list of refs outside the run:\n{out}"))
                .1;
            for name in &names {
                assert!(listed.contains(&format!("  - {name}: ")), "{name}\n{out}");
            }
        }
    }

    /// `status` and the report each list every one of `names` among the refs outside the run
    /// that changed.
    #[track_caller]
    fn assert_listed_as_changed(w: &FakeSupervisor, names: &[&str]) {
        let rd = run_dir(w);
        let status = w.cli(&os_args!["status", rd]).ok().stdout_text();
        w.cli(&os_args!["report", rd]).ok();
        let report = read_text(&w.paths().report);
        let heading = "These refs outside the run changed during the run; check whether you \
                       intended them:";
        for out in [&status, &report] {
            let listed = out
                .split_once(heading)
                .unwrap_or_else(|| panic!("no list of refs outside the run:\n{out}"))
                .1;
            for name in names {
                assert!(listed.contains(&format!("  - {name}: ")), "{name}\n{out}");
            }
        }
    }

    /// A run ID that isn't this run's: another run's namespace.
    const OTHER_RUN: &str = "0123456789ab";

    /// D21, the owner's ruling B: in an unguarded run, a reviewer adds `refs/remotes/origin/x`,
    /// moves `refs/remotes/origin/y` (made before `start`), and makes another run's branch, card
    /// branch and violation ref, as an auto-fetch or another run would. No honest worker puts
    /// work there, so none of them voids anything: the review counts and records no violation,
    /// each ref is as the reviewer left it, and `status` and the report list each among the
    /// refs outside the run that changed.
    #[test]
    fn test_in_an_unguarded_run_remotes_and_other_runs_refs_are_reported_and_void_nothing() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        run_git(&w.repo, &["update-ref", "refs/remotes/origin/y", &w.base]);
        w.start();
        let names = [
            "refs/remotes/origin/x".to_string(),
            "refs/remotes/origin/y".to_string(),
            "refs/heads/leadhand/other".to_string(),
            "refs/heads/leadhand/other--card-1".to_string(),
            format!("refs/leadhand/{OTHER_RUN}/violations/1"),
        ];
        let moved = names.clone();
        w.script(
            1,
            "review",
            [tampering(move |_w, ws, _a| {
                for name in &moved {
                    run_git(ws, &["update-ref", name, "HEAD"]);
                }
            })],
        );
        act_through(&mut w, "review");
        let watched: Vec<&str> = names.iter().map(String::as_str).collect();
        let left = holding(&w.repo, &watched);
        let tip = run_git(&w.repo, &["rev-parse", CARD_BRANCH]);
        assert!(
            left.iter().all(|(_, v)| v.as_deref() == Some(tip.as_str())),
            "{left:?}"
        );
        w.run();
        assert_eq!(holding(&w.repo, &watched), left);
        assert_empty!(w.events("violation"));
        assert_eq!(w.dispatch_ids(), ["c1-a1-implement-1", "c1-a1-review-1"]);
        assert_json_eq!(
            field(&w.events("verdict_recorded"), "dispatch_id"),
            jv(r#"["c1-a1-review-1"]"#)
        );
        assert_json_eq!(field(&w.events("accepted"), "card"), jv("[1]"));
        assert_listed_as_changed(&w, &watched);
    }

    /// B-I1: `refs/prefetch/` voids nothing either. Git's
    /// background maintenance (its `prefetch` task) moves refs there while a worker runs, and
    /// no honest worker puts its work there. In an unguarded run, a reviewer adds one and moves
    /// another (made before `start`): the review counts and records no violation, each ref is
    /// as the reviewer left it, and `status` and the report list both among the refs outside
    /// the run that changed.
    #[test]
    fn test_in_an_unguarded_run_a_prefetch_ref_is_reported_and_voids_nothing() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let names = [
            "refs/prefetch/remotes/origin/main",
            "refs/prefetch/remotes/origin/topic",
        ];
        run_git(&w.repo, &["update-ref", names[1], &w.base]);
        w.start();
        w.script(
            1,
            "review",
            [tampering(move |_w, ws, _a| {
                for name in names {
                    run_git(ws, &["update-ref", name, "HEAD"]);
                }
            })],
        );
        act_through(&mut w, "review");
        let left = holding(&w.repo, &names);
        let tip = run_git(&w.repo, &["rev-parse", CARD_BRANCH]);
        assert!(
            left.iter().all(|(_, v)| v.as_deref() == Some(tip.as_str())),
            "{left:?}"
        );
        w.run();
        assert_eq!(holding(&w.repo, &names), left);
        assert_empty!(w.events("violation"));
        assert_eq!(w.dispatch_ids(), ["c1-a1-implement-1", "c1-a1-review-1"]);
        assert_json_eq!(
            field(&w.events("verdict_recorded"), "dispatch_id"),
            jv(r#"["c1-a1-review-1"]"#)
        );
        assert_json_eq!(field(&w.events("accepted"), "card"), jv("[1]"));
        assert_listed_as_changed(&w, &names);
    }

    /// D21, the owner's ruling B: in an unguarded run, a reviewer adds `refs/remotes/origin/x`,
    /// which alone voids nothing, and tags its card's tip, which does. The review is void, and the
    /// `violation` names both in `shared_refs`; each ref is as the reviewer left it.
    #[test]
    fn test_a_mixed_attempt_voids_and_names_both_refs() {
        const REMOTE: &str = "refs/remotes/origin/x";
        const TAG: &str = "refs/tags/reviewed";
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.script(
            1,
            "review",
            [
                review_running(&[&["update-ref", REMOTE, "HEAD"], &["tag", "reviewed"]]),
                Step::default(),
            ],
        );
        act_through(&mut w, "review");
        let tip = run_git(&w.repo, &["rev-parse", CARD_BRANCH]);
        let left = holding(&w.repo, &[REMOTE, TAG]);
        w.run();
        assert_eq!(holding(&w.repo, &[REMOTE, TAG]), left);
        let v = one(common::engine::found(&w));
        assert_eq!(v["dispatch_id"], "c1-a1-review-1", "{v}");
        assert_json_eq!(
            v["shared_refs"],
            Json::object([(REMOTE, ref_move(None, &tip)), (TAG, ref_move(None, &tip))]),
            "{v}"
        );
        assert_first_review_voided(&w);
    }

    /// A reviewer makes the run branch a symbolic ref to the operator's `topic`. Right after
    /// the step `topic` still names its commit, and the run branch is a plain ref again at the
    /// commit it was at: the symbolic ref was removed as what it was, and the run branch made
    /// again where no ref was. The `violation` records the move to `ref:refs/heads/topic` and
    /// keeps nothing for it; the review is void and the card accepted.
    #[test]
    fn test_a_run_branch_made_symbolic_is_put_back_without_following_it() {
        let (mut w, tip) = started_with_a_topic();
        w.script(
            1,
            "review",
            [
                review_running(&[&["symbolic-ref", RUN_BRANCH, TOPIC]]),
                Step::default(),
            ],
        );
        act_through(&mut w, "review");
        let a = w.next();
        assert_eq!(held(&w.repo, TOPIC), Some(tip));
        assert_eq!(held(&w.repo, RUN_BRANCH), Some(w.base.clone()));
        assert_eq!(a["dispatch_id"], "c1-a1-review-2", "{a}");
        w.act(&a);
        w.run();
        let v = one(common::engine::found(&w));
        assert_json_eq!(
            v["refs"],
            run_branch_moved(&w.base, &format!("ref:{TOPIC}")),
            "{v}"
        );
        assert_json_eq!(v["preserved"], jv("{}"), "{v}");
        assert_first_review_voided(&w);
    }

    /// A reviewer makes the run branch a symbolic ref to `refs/heads/not-yet`, which does not
    /// exist, so `for-each-ref` leaves the run branch out. Right after the step `not-yet` was
    /// never made and the run branch is a plain ref again at the commit it was at; the
    /// `violation` records the move to `ref:refs/heads/not-yet` and the review is void.
    #[test]
    fn test_a_run_branch_made_a_dangling_symbolic_ref_is_put_back_without_following_it() {
        let (mut w, _) = started_with_a_topic();
        w.script(
            1,
            "review",
            [
                review_running(&[&["symbolic-ref", RUN_BRANCH, NOT_YET]]),
                Step::default(),
            ],
        );
        act_through(&mut w, "review");
        let a = w.next();
        assert_eq!(held(&w.repo, NOT_YET), None);
        assert_eq!(held(&w.repo, RUN_BRANCH), Some(w.base.clone()));
        assert_eq!(a["dispatch_id"], "c1-a1-review-2", "{a}");
        w.act(&a);
        w.run();
        let v = one(common::engine::found(&w));
        assert_json_eq!(
            v["refs"],
            run_branch_moved(&w.base, &format!("ref:{NOT_YET}")),
            "{v}"
        );
        assert_first_review_voided(&w);
    }

    /// The ref the run's first violation keeps `name`'s new commit on, worked out as a worker
    /// can: the run's ID (run.json holds it), the violation's number, 1, and `name` with
    /// `refs/` dropped and each run of characters other than ASCII letters, digits and `_` a `-`.
    fn first_keep(run_id: &str, name: &str) -> String {
        let mut slug = String::new();
        for c in name.trim_start_matches("refs/").chars() {
            if c.is_ascii_alphanumeric() || c == '_' {
                slug.push(c);
            } else if !slug.ends_with('-') {
                slug.push('-');
            }
        }
        format!(
            "refs/leadhand/{run_id}/violations/1-{}",
            slug.trim_matches('-')
        )
    }

    /// Acts on every action until `next` fails or the run ends (within 80 actions): the failing
    /// `next`, or `None` when the run ended.
    #[track_caller]
    fn drive_to_refusal(w: &mut FakeSupervisor) -> Option<Out> {
        let rd = run_dir(w);
        for _ in 0..80 {
            let r = w.cli(&[OsStr::new("next"), rd.as_os_str()]);
            if r.code != 0 {
                return Some(r);
            }
            let a = r.json();
            if a["action"] == "done" {
                return None;
            }
            w.act(&a);
        }
        panic!("the run neither ended nor was refused in 80 actions");
    }

    /// A reviewer adds `refs/leadhand/<run id>/note`, having first made the ref the run will keep
    /// the note's commit on a symbolic ref to the operator's `topic`. leadhand keeps nothing
    /// through it: `next` fails naming that ref, which still names `topic`, and `topic` still
    /// names its own commit.
    #[test]
    fn test_a_symbolic_ref_where_a_kept_ref_goes_is_refused() {
        let (mut w, tip) = started_with_a_topic();
        let id = common::engine::run_id(&w);
        let note = format!("refs/leadhand/{id}/note");
        let keep = first_keep(&id, &note);
        w.script(
            1,
            "review",
            [
                review_running(&[
                    &["symbolic-ref", &keep, TOPIC],
                    &["update-ref", &note, "HEAD"],
                ]),
                Step::default(),
            ],
        );
        let refused = drive_to_refusal(&mut w);
        assert_eq!(held(&w.repo, TOPIC), Some(tip));
        assert_eq!(held(&w.repo, &keep), Some(format!("ref:{TOPIC}")));
        let r = refused.expect("`next` refused");
        assert_eq!(r.code, 1, "{r}");
        assert!(
            r.stderr_text()
                .contains(&format!("{keep} is a symbolic ref to {TOPIC}")),
            "{r}"
        );
    }

    /// As above, with the ref the run will keep the note's commit on made first as a plain ref
    /// at the base: leadhand overwrites nothing. `next` fails naming that ref, which still holds
    /// the base.
    #[test]
    fn test_a_ref_holding_another_commit_where_a_kept_ref_goes_is_refused() {
        let (mut w, _) = started_with_a_topic();
        let id = common::engine::run_id(&w);
        let note = format!("refs/leadhand/{id}/note");
        let keep = first_keep(&id, &note);
        w.script(
            1,
            "review",
            [
                review_running(&[
                    &["update-ref", &keep, &w.base],
                    &["update-ref", &note, "HEAD"],
                ]),
                Step::default(),
            ],
        );
        let refused = drive_to_refusal(&mut w);
        assert_eq!(held(&w.repo, &keep), Some(w.base.clone()));
        let r = refused.expect("`next` refused");
        assert_eq!(r.code, 1, "{r}");
        assert!(
            r.stderr_text()
                .contains(&format!("{keep} holds {}", w.base)),
            "{r}"
        );
    }
}

/// S1-R94: leadhand creates, moves and deletes no ref through a symbolic ref, wherever it writes
/// one whose name a worker can predict or make first. Each world has an operator's branch,
/// `topic`, which the symbolic refs below name and which must never be moved or deleted, or a
/// branch that does not exist, `not-yet`, which must never be made. Where a symbolic ref stands
/// at a name leadhand writes, the step stops with an error naming it, and it is left as it is
/// for a person to remove.
mod r_symbolic_refs {
    use super::*;

    /// The operator's branch.
    const TOPIC: &str = "refs/heads/topic";
    /// A branch that does not exist, which a dangling symbolic ref names.
    const NOT_YET: &str = "refs/heads/not-yet";
    /// The run branch.
    const RUN_BRANCH: &str = "refs/heads/leadhand/demo";
    /// A low-risk card is accepted at its implementer's tip, with no review in between.
    const BY_RISK: &str = "[run]\ncard_review = \"by-risk\"\n";

    /// What `name` holds, read without following it: `ref:<target>` for a symbolic ref, its
    /// object for a direct one, `None` for no ref.
    #[track_caller]
    fn held(repo: &Path, name: &str) -> Option<String> {
        let target = common::git::run_git_unchecked(
            repo,
            &["symbolic-ref", "--quiet", "--no-recurse", name],
        );
        if !target.is_empty() {
            return Some(format!("ref:{target}"));
        }
        let listed = run_git(
            repo,
            &["for-each-ref", "--format=%(refname) %(objectname)", name],
        );
        let prefix = format!("{name} ");
        listed
            .lines()
            .find_map(|l| l.strip_prefix(prefix.as_str()).map(str::to_string))
    }

    /// Makes the operator's `topic` at a commit of its own, with no parent, which no other
    /// branch names; returns that commit.
    #[track_caller]
    fn topic(w: &FakeSupervisor) -> String {
        let tree = format!("{}^{{tree}}", w.base);
        let tip = run_git(
            &w.repo,
            &["commit-tree", "-m", "the operator's topic", &tree],
        );
        run_git(&w.repo, &["update-ref", TOPIC, &tip]);
        tip
    }

    /// The admin folder of the worktree at `ws`, where its own refs (`ORIG_HEAD`,
    /// `MERGE_AUTOSTASH`, …) are kept.
    #[track_caller]
    fn admin(ws: &Path) -> PathBuf {
        PathBuf::from(run_git(ws, &["rev-parse", "--absolute-git-dir"]))
    }

    /// A review step whose worker edits README.md, a violation that is kept and undone, runs
    /// `plant` in the workspace, and reports defects.
    fn editing_review(plant: impl Fn(&Path) + 'static) -> Step {
        Step {
            verdict: Some("defects".into()),
            ..tampering(move |_w, ws, _a| {
                write(ws, &[("README.md", "changed by the reviewer\n")]);
                plant(ws);
            })
        }
    }

    /// Acts on every action until `next` fails or the run ends (within 80 actions): the failing
    /// `next`, or `None` when the run ended.
    #[track_caller]
    fn drive_to_refusal(w: &mut FakeSupervisor) -> Option<Out> {
        let rd = run_dir(w);
        for _ in 0..80 {
            let r = w.cli(&[OsStr::new("next"), rd.as_os_str()]);
            if r.code != 0 {
                return Some(r);
            }
            let a = r.json();
            if a["action"] == "done" {
                return None;
            }
            w.act(&a);
        }
        panic!("the run neither ended nor was refused in 80 actions");
    }

    /// `r` is a refusal, exit 1, whose error names `name` as a symbolic ref to `target`.
    #[track_caller]
    fn assert_refused(r: Option<Out>, name: &str, target: &str) {
        let r = r.expect("a refusal");
        assert_eq!(r.code, 1, "{r}");
        let want = format!("{name} is a symbolic ref to {target}");
        assert!(r.stderr_text().contains(&want), "{want}\n{r}");
    }

    /// `r` is a refusal, exit 1, whose error names `name` as a symbolic ref to `target` and,
    /// instead of "remove it by hand", the command that makes it a branch again at `tip`
    /// (S1-R99).
    #[track_caller]
    fn assert_put_back(r: Option<Out>, name: &str, target: &str, tip: &str) {
        let r = r.expect("a refusal");
        assert_eq!(r.code, 1, "{r}");
        let error = r.stderr_text();
        let named = format!("{name} is a symbolic ref to {target}");
        assert!(error.contains(&named), "{named}\n{r}");
        let command = format!("git update-ref --no-deref {name} {tip}");
        assert!(error.contains(&command), "{command}\n{r}");
        assert!(!error.contains("remove it by hand"), "{r}");
    }

    /// The tip the run recorded from dispatch `id`'s result.
    #[track_caller]
    fn result_tip(w: &FakeSupervisor, id: &str) -> String {
        let results = w.events("result_recorded");
        let r = results
            .iter()
            .find(|e| e["dispatch_id"] == id)
            .unwrap_or_else(|| panic!("no result of {id}"));
        r["tip"].as_str().expect("a tip").to_string()
    }

    /// Cards 1 and 2, low-risk under `card_review = "by-risk"`, started: card 1's implementer
    /// asks a question, so card 1 waits, parked, while card 2 is accepted; then card 1 is
    /// unparked, so its acceptance integrates it.
    fn card_1_waits_while_card_2_is_accepted() -> FakeSupervisor {
        let mut w = FakeSupervisor::with_options(
            &[card(1), card(2)],
            Options {
                config: BY_RISK,
                ..Options::default()
            },
        );
        w.session("supervisor-1");
        w.start();
        let question = Step {
            status: Some("QUESTION".into()),
            ..Step::default()
        };
        w.script(1, "implement", [question]);
        w.parks.insert(1, "product decision: storage format".into());
        w.run();
        w.parks.remove(&1);
        unpark(&w, 1, NOTE);
        w
    }

    /// A reviewer leaves README.md edited and makes `<saved ref>-branch`, the sibling the
    /// violation's restore sets or deletes, a symbolic ref to `topic`. The restore keeps
    /// nothing through it and deletes nothing through it: `next` fails naming the sibling,
    /// which still names `topic`, and `topic` still names its commit.
    #[test]
    fn test_a_symbolic_branch_sibling_is_refused_and_its_target_kept() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let tip = topic(&w);
        w.start();
        let sibling = format!(
            "refs/leadhand/{}/violations/1-branch",
            common::engine::run_id(&w)
        );
        let planted = sibling.clone();
        w.script(
            1,
            "review",
            [
                editing_review(move |ws| {
                    run_git(ws, &["symbolic-ref", &planted, TOPIC]);
                }),
                Step::default(),
            ],
        );
        let refused = drive_to_refusal(&mut w);
        assert_eq!(held(&w.repo, TOPIC), Some(tip));
        assert_eq!(held(&w.repo, &sibling), Some(format!("ref:{TOPIC}")));
        assert_refused(refused, &sibling, TOPIC);
    }

    /// A reviewer leaves README.md edited and writes `MERGE_AUTOSTASH` in the run worktree's
    /// admin folder as a symbolic ref to `topic`. The restore, which takes an autostash out of
    /// the way, deletes nothing through it: `next` fails naming it, it still names `topic`,
    /// and `topic` still names its commit.
    #[test]
    fn test_a_symbolic_merge_autostash_is_refused_and_its_target_kept() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let tip = topic(&w);
        w.start();
        let line = format!("ref: {TOPIC}\n");
        let planted = line.clone();
        w.script(
            1,
            "review",
            [
                editing_review(move |ws| {
                    write_text(&admin(ws).join("MERGE_AUTOSTASH"), &planted);
                }),
                Step::default(),
            ],
        );
        let refused = drive_to_refusal(&mut w);
        assert_eq!(held(&w.repo, TOPIC), Some(tip));
        let ws = w.workspace();
        assert_eq!(read_text(&admin(&ws).join("MERGE_AUTOSTASH")), line);
        assert_refused(refused, "MERGE_AUTOSTASH", TOPIC);
    }

    /// A reviewer leaves README.md edited and writes `ORIG_HEAD` in the run worktree's admin
    /// folder as a symbolic ref to `topic`. The restore's hard reset, which writes `ORIG_HEAD`,
    /// writes nothing through it: `next` fails naming it, and `topic` still names its commit.
    #[test]
    fn test_a_symbolic_orig_head_is_refused_before_the_restore_and_its_target_kept() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let tip = topic(&w);
        w.start();
        let planted = format!("ref: {TOPIC}\n");
        w.script(
            1,
            "review",
            [
                editing_review(move |ws| {
                    write_text(&admin(ws).join("ORIG_HEAD"), &planted);
                }),
                Step::default(),
            ],
        );
        let refused = drive_to_refusal(&mut w);
        assert_eq!(held(&w.repo, TOPIC), Some(tip));
        assert_refused(refused, "ORIG_HEAD", TOPIC);
    }

    /// Card 2 depends on card 1, which is low-risk under `card_review = "by-risk"`, so it is
    /// accepted at its implementer's tip with no check in between. That implementer, whose
    /// dispatch guards only the run branch, leaves card 2's branch as a symbolic ref to
    /// `not-yet`, a branch that does not exist. Cutting card 2 makes nothing through it:
    /// `not-yet` is never made, and `next` fails naming card 2's branch, with card 1 accepted.
    /// Once a person removes that ref, the run goes on: card 2 is cut and accepted, and
    /// `not-yet` is still never made.
    #[test]
    fn test_a_dangling_symbolic_card_branch_is_refused_and_never_followed() {
        const CARD_2: &str = "refs/heads/leadhand/demo--card-2";
        let after_1 = card_with(
            2,
            CardOpts {
                depends: &[1],
                ..CardOpts::default()
            },
        );
        let mut w = FakeSupervisor::with_options(
            &[card(1), after_1],
            Options {
                config: BY_RISK,
                ..Options::default()
            },
        );
        w.start();
        w.script(
            1,
            "implement",
            [tampering(|_w, ws, _a| {
                run_git(ws, &["symbolic-ref", CARD_2, NOT_YET]);
            })],
        );
        let refused = drive_to_refusal(&mut w);
        assert_eq!(held(&w.repo, NOT_YET), None);
        assert_eq!(held(&w.repo, CARD_2), Some(format!("ref:{NOT_YET}")));
        assert_json_eq!(field(&w.events("accepted"), "card"), jv("[1]"));
        assert_refused(refused, CARD_2, NOT_YET);
        run_git(&w.repo, &["symbolic-ref", "--delete", CARD_2]);
        w.run();
        assert_json_eq!(field(&w.events("accepted"), "card"), jv("[1, 2]"));
        assert_eq!(held(&w.repo, NOT_YET), None);
    }

    /// Card 1, low-risk under `card_review = "by-risk"`, waits, parked, while card 2 is
    /// accepted, so its acceptance integrates it, keeping its tip first on
    /// `refs/leadhand/<run id>/integration/1-1`. Its implementer, answering the question it
    /// parked on in a dispatch that guards only the run branch, makes that ref a symbolic ref
    /// to `topic`. The integration keeps nothing
    /// through it: `next` fails naming it, it still names `topic`, and `topic` still names its
    /// commit.
    #[test]
    fn test_a_symbolic_integration_keep_ref_is_refused_and_its_target_kept() {
        let mut w = FakeSupervisor::with_options(
            &[card(1), card(2)],
            Options {
                config: BY_RISK,
                ..Options::default()
            },
        );
        let tip = topic(&w);
        w.session("supervisor-1");
        w.start();
        let question = Step {
            status: Some("QUESTION".into()),
            ..Step::default()
        };
        w.script(1, "implement", [question]);
        w.parks.insert(1, "product decision: storage format".into());
        w.run();
        w.parks.remove(&1);
        unpark(&w, 1, NOTE);
        let keep = format!(
            "refs/leadhand/{}/integration/1-1",
            common::engine::run_id(&w)
        );
        let planted = keep.clone();
        w.script(
            1,
            "answer",
            [tampering(move |_w, ws, _a| {
                run_git(ws, &["symbolic-ref", &planted, TOPIC]);
            })],
        );
        let refused = drive_to_refusal(&mut w);
        assert_eq!(held(&w.repo, TOPIC), Some(tip));
        assert_eq!(held(&w.repo, &keep), Some(format!("ref:{TOPIC}")));
        assert_refused(refused, &keep, TOPIC);
    }

    /// `next` stops after recording that card 1's acceptance started and before the run branch
    /// moves (the crash point `before_fast_forward`), after the review's result counted. The
    /// run branch is then made a symbolic ref to `topic`, which is at the base, so the run
    /// branch read through it is still the run tip. Completing the acceptance moves nothing
    /// through it: `next` fails naming the run branch, which still names `topic`, and `topic`
    /// is still at the base.
    #[test]
    fn test_a_run_branch_made_symbolic_before_its_fast_forward_is_refused_and_never_followed() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        run_git(&w.repo, &["update-ref", TOPIC, &w.base]);
        w.start();
        for _ in 0..2 {
            let a = w.next();
            w.act(&a); // implement, review (clean)
        }
        let crashed = w.cli_with(
            &os_args!["next", run_dir(&w)],
            common::supervisor::CliOpts {
                crash: Some("before_fast_forward"),
                ..common::supervisor::CliOpts::default()
            },
        );
        assert_eq!(crashed.code, 97, "{crashed}");
        assert_eq!(one(w.events("accept_started"))["card"], 1);
        run_git(&w.repo, &["symbolic-ref", RUN_BRANCH, TOPIC]);
        let refused = drive_to_refusal(&mut w);
        assert_eq!(held(&w.repo, TOPIC), Some(w.base.clone()));
        assert_eq!(held(&w.repo, RUN_BRANCH), Some(format!("ref:{TOPIC}")));
        assert_empty!(w.events("accepted"));
        assert_refused(refused, RUN_BRANCH, TOPIC);
    }

    /// Before `start`, the deck's branch is a symbolic ref to `not-yet`, a branch that does not
    /// exist (which a listing of branches leaves out, so the run takes the name). Making the
    /// run branch makes nothing through it: `not-yet` is never made, and `start` fails naming
    /// the run branch.
    #[test]
    fn test_a_dangling_symbolic_run_branch_at_start_is_refused_and_never_followed() {
        let w = FakeSupervisor::new(&[card(1)]);
        run_git(&w.repo, &["symbolic-ref", RUN_BRANCH, NOT_YET]);
        let r = w.engine_cli(&os_args!["start", w.deck_path, "--repo", w.repo]);
        assert_eq!(held(&w.repo, NOT_YET), None);
        assert_eq!(held(&w.repo, RUN_BRANCH), Some(format!("ref:{NOT_YET}")));
        assert_refused(Some(r), RUN_BRANCH, NOT_YET);
    }

    /// A reviewer writes `refs/replace/<base>` as a loose ref file naming `refs/heads/a b`,
    /// which is not a valid ref name (Git's own commands refuse to make one), so no record of
    /// it could be read back. `next` fails naming it. Once a person removes it, the run goes
    /// on and ends with the card accepted: it was refused when it was read, before anything was
    /// recorded, so no violation names it and nothing is left to put back.
    #[test]
    fn test_an_invalid_symbolic_replacement_ref_is_refused_when_read_and_the_run_recovers() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        let name = format!("refs/replace/{}", w.base);
        let loose = w.repo.join(".git").join(&name);
        let file = loose.clone();
        w.script(
            1,
            "review",
            [tampering(move |_w, _ws, _a| {
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                write_text(&file, "ref: refs/heads/a b\n");
            })],
        );
        let r = drive_to_refusal(&mut w).expect("a refusal");
        assert_eq!(r.code, 1, "{r}");
        let refusal = r.stderr_text();
        assert!(refusal.contains(&name), "{r}");
        fs::remove_file(&loose).unwrap();
        let after = drive_to_refusal(&mut w);
        assert!(after.is_none(), "still stuck: {}", after.as_ref().unwrap());
        assert_json_eq!(field(&w.events("accepted"), "card"), jv("[1]"));
        assert_empty!(common::engine::found(&w));
        assert!(
            refusal.contains("ref:refs/heads/a b, which is not a valid ref name"),
            "{refusal}"
        );
    }

    /// A reviewer makes its own card's branch, which the run's worktree has checked out, a
    /// symbolic ref to `topic`. Putting the worktree back writes nothing through it: `next`
    /// fails naming it with the command that makes it a branch again at the tip the run
    /// recorded for it, the implementer's, since removing it would leave HEAD naming no branch
    /// and every later `next` failing (S1-R99). Once a person runs that command, the run goes
    /// on: the violation is restored, the review voided and dispatched again, and card 1
    /// accepted at that tip, with `topic` never moved.
    #[test]
    fn test_the_handbacks_own_branch_made_symbolic_is_refused_with_the_put_back_command() {
        const CARD_1: &str = "refs/heads/leadhand/demo--card-1";
        let mut w = FakeSupervisor::new(&[card(1)]);
        let operator = topic(&w);
        w.start();
        w.script(
            1,
            "review",
            [tampering(|_w, ws, _a| {
                run_git(ws, &["symbolic-ref", CARD_1, TOPIC]);
            })],
        );
        let refused = drive_to_refusal(&mut w);
        let tip = result_tip(&w, "c1-a1-implement-1");
        assert_eq!(held(&w.repo, TOPIC), Some(operator.clone()));
        assert_put_back(refused, CARD_1, TOPIC, &tip);
        run_git(&w.repo, &["update-ref", "--no-deref", CARD_1, &tip]);
        let after = drive_to_refusal(&mut w);
        assert!(after.is_none(), "still stuck: {}", after.as_ref().unwrap());
        let violations = w.events("violation");
        assert_json_eq!(field(&violations, "stage"), jv(r#"["found", "restored"]"#));
        assert_json_eq!(
            field(&violations, "dispatch_id"),
            jv(r#"["c1-a1-review-1", "c1-a1-review-1"]"#)
        );
        assert_json_eq!(
            field(&w.events("verdict_recorded"), "dispatch_id"),
            jv(r#"["c1-a1-review-2"]"#)
        );
        assert_json_eq!(
            field(&w.events("accepted"), "sha"),
            jv(&format!(r#"["{tip}"]"#))
        );
        assert_eq!(held(&w.repo, CARD_1), Some(tip));
        assert_eq!(held(&w.repo, TOPIC), Some(operator));
    }

    /// `next` stops after recording that card 1's acceptance started and before the run branch
    /// moves (the crash point `before_fast_forward`). The run branch is then made a symbolic
    /// ref to `topic`, which is at the acceptance's target. `next` fails naming it with the
    /// command that makes it a branch again at the tip the run recorded for it, the base, as
    /// it has accepted nothing yet, not at the commit `topic` names; removing it would leave
    /// the run with no run branch (S1-R99). Once a person runs that command, the acceptance
    /// completes from there: the run ends with card 1 accepted and the run branch a branch at
    /// card 1's tip.
    #[test]
    fn test_a_symbolic_run_branch_at_its_fast_forward_is_refused_with_the_put_back_command() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        for _ in 0..2 {
            let a = w.next();
            w.act(&a); // implement, review (clean)
        }
        let crashed = w.cli_with(
            &os_args!["next", run_dir(&w)],
            common::supervisor::CliOpts {
                crash: Some("before_fast_forward"),
                ..common::supervisor::CliOpts::default()
            },
        );
        assert_eq!(crashed.code, 97, "{crashed}");
        let target = one(w.events("accept_started"))["target"]
            .as_str()
            .expect("a target")
            .to_string();
        run_git(&w.repo, &["update-ref", TOPIC, &target]);
        run_git(&w.repo, &["symbolic-ref", RUN_BRANCH, TOPIC]);
        let refused = drive_to_refusal(&mut w);
        assert_empty!(w.events("accepted"));
        assert_put_back(refused, RUN_BRANCH, TOPIC, &w.base);
        run_git(&w.repo, &["update-ref", "--no-deref", RUN_BRANCH, &w.base]);
        let after = drive_to_refusal(&mut w);
        assert!(after.is_none(), "still stuck: {}", after.as_ref().unwrap());
        assert_json_eq!(
            field(&w.events("accepted"), "sha"),
            jv(&format!(r#"["{target}"]"#))
        );
        assert_eq!(held(&w.repo, RUN_BRANCH), Some(target.clone()));
        assert_eq!(held(&w.repo, TOPIC), Some(target));
    }

    /// Card 1 waits, parked, while card 2 is accepted, and meanwhile its branch is made a
    /// symbolic ref to `topic`, at a commit of the operator's own. When card 1's answer is
    /// dispatched, switching to its branch checks out nothing through it: `next` fails naming
    /// it with the command that makes it a branch again at the tip the run recorded for card
    /// 1, its implementer's, not at the commit `topic` names (S1-R99). Once a person runs that
    /// command, the run goes on and ends with both cards accepted, and `topic` never moved.
    #[test]
    fn test_a_symbolic_parked_card_branch_at_checkout_is_refused_with_the_put_back_command() {
        const CARD_1: &str = "refs/heads/leadhand/demo--card-1";
        let mut w = card_1_waits_while_card_2_is_accepted();
        let operator = topic(&w);
        run_git(&w.repo, &["symbolic-ref", CARD_1, TOPIC]);
        let refused = drive_to_refusal(&mut w);
        let tip = result_tip(&w, "c1-a1-implement-1");
        assert_ne!(tip, operator);
        assert_put_back(refused, CARD_1, TOPIC, &tip);
        run_git(&w.repo, &["update-ref", "--no-deref", CARD_1, &tip]);
        let after = drive_to_refusal(&mut w);
        assert!(after.is_none(), "still stuck: {}", after.as_ref().unwrap());
        assert_json_eq!(field(&w.events("accepted"), "card"), jv("[2, 1]"));
        assert_eq!(held(&w.repo, TOPIC), Some(operator));
    }

    /// Card 1 waits, parked, while card 2 is accepted, so its acceptance integrates it. `next`
    /// stops after keeping card 1's tip for the integration and before the rebase (the crash
    /// point `before_rebase`), with the run's worktree on card 1's branch. That branch is then
    /// made a symbolic ref to `topic`, at a commit of the operator's own. Clearing the worktree
    /// before the rebase reads and records nothing through it: `next` fails naming it with the
    /// command that makes it a branch again at the tip the run recorded for card 1, not at the
    /// commit `topic` names (S1-R99). Once a person runs that command, the run goes on and ends
    /// with both cards accepted, and `topic` never moved.
    #[test]
    fn test_a_symbolic_card_branch_before_its_rebase_is_refused_with_the_put_back_command() {
        const CARD_1: &str = "refs/heads/leadhand/demo--card-1";
        let mut w = card_1_waits_while_card_2_is_accepted();
        let rd = run_dir(&w);
        let mut crashed = false;
        for _ in 0..40 {
            let r = w.cli_with(
                &[OsStr::new("next"), rd.as_os_str()],
                common::supervisor::CliOpts {
                    crash: Some("before_rebase"),
                    ..common::supervisor::CliOpts::default()
                },
            );
            if r.code == 97 {
                crashed = true;
                break;
            }
            assert_eq!(r.code, 0, "{r}");
            let a = r.json();
            assert_ne!(a["action"], "done", "{a}");
            w.act(&a);
        }
        assert!(crashed, "no crash before the rebase in 40 actions");
        let tip = one(w.events("integration_started"))["tip"]
            .as_str()
            .expect("a tip")
            .to_string();
        let operator = topic(&w);
        run_git(&w.repo, &["symbolic-ref", CARD_1, TOPIC]);
        let refused = drive_to_refusal(&mut w);
        assert_put_back(refused, CARD_1, TOPIC, &tip);
        run_git(&w.repo, &["update-ref", "--no-deref", CARD_1, &tip]);
        let after = drive_to_refusal(&mut w);
        assert!(after.is_none(), "still stuck: {}", after.as_ref().unwrap());
        assert_json_eq!(field(&w.events("accepted"), "card"), jv("[2, 1]"));
        assert_eq!(held(&w.repo, TOPIC), Some(operator));
    }

    /// A reviewer makes its own card's branch, which the run's worktree has checked out, a
    /// symbolic ref to `not-yet`, a branch that does not exist, so HEAD names no commit and the
    /// handback cannot compare the workspace. Nothing is read or written through it: `next`
    /// fails naming it with the command that makes it a branch again at the tip the run
    /// recorded for it, the implementer's, before any violation is recorded (S1-R100). Once a
    /// person runs that command, the handback finds the workspace and every ref as the dispatch
    /// recorded them, so the review counts: no violation is recorded, nothing is voided, and
    /// card 1 is accepted at that tip, with `not-yet` never made.
    #[test]
    fn test_the_handbacks_own_branch_made_dangling_is_refused_with_the_put_back_command() {
        const CARD_1: &str = "refs/heads/leadhand/demo--card-1";
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.script(
            1,
            "review",
            [tampering(|_w, ws, _a| {
                run_git(ws, &["symbolic-ref", CARD_1, NOT_YET]);
            })],
        );
        let refused = drive_to_refusal(&mut w);
        let tip = result_tip(&w, "c1-a1-implement-1");
        assert_put_back(refused, CARD_1, NOT_YET, &tip);
        assert_eq!(held(&w.repo, NOT_YET), None);
        assert_empty!(w.events("violation"));
        run_git(&w.repo, &["update-ref", "--no-deref", CARD_1, &tip]);
        let after = drive_to_refusal(&mut w);
        assert!(after.is_none(), "still stuck: {}", after.as_ref().unwrap());
        assert_empty!(w.events("violation"));
        assert_json_eq!(
            field(&w.events("verdict_recorded"), "dispatch_id"),
            jv(r#"["c1-a1-review-1"]"#)
        );
        assert_json_eq!(
            field(&w.events("accepted"), "sha"),
            jv(&format!(r#"["{tip}"]"#))
        );
        assert_eq!(held(&w.repo, CARD_1), Some(tip));
        assert_eq!(held(&w.repo, NOT_YET), None);
    }

    // Pin (S1-R100): green when written, after the restore's refusal; a temporary mutant that
    // removes it fails it (fix round 1, third part).
    /// A reviewer makes its own card's branch a symbolic ref to `topic`, so the violation is
    /// recorded and `next` fails naming the branch with the put-back command. `topic` is then
    /// deleted, which leaves the card branch naming no branch and HEAD no commit. The restore
    /// reads nothing through it: `next` fails naming it with the same command again, rather than
    /// with Git's error on HEAD (S1-R100). Once a person runs that command, the run goes on: the
    /// violation is restored, the review voided and dispatched again, and card 1 accepted at
    /// that tip, with `topic` never made again.
    #[test]
    fn test_a_recorded_handback_branch_left_dangling_is_refused_with_the_put_back_command() {
        const CARD_1: &str = "refs/heads/leadhand/demo--card-1";
        let mut w = FakeSupervisor::new(&[card(1)]);
        topic(&w);
        w.start();
        w.script(
            1,
            "review",
            [tampering(|_w, ws, _a| {
                run_git(ws, &["symbolic-ref", CARD_1, TOPIC]);
            })],
        );
        let first = drive_to_refusal(&mut w);
        let tip = result_tip(&w, "c1-a1-implement-1");
        assert_put_back(first, CARD_1, TOPIC, &tip);
        run_git(&w.repo, &["update-ref", "-d", TOPIC]);
        let refused = drive_to_refusal(&mut w);
        assert_put_back(refused, CARD_1, TOPIC, &tip);
        assert_json_eq!(field(&w.events("violation"), "stage"), jv(r#"["found"]"#));
        run_git(&w.repo, &["update-ref", "--no-deref", CARD_1, &tip]);
        let after = drive_to_refusal(&mut w);
        assert!(after.is_none(), "still stuck: {}", after.as_ref().unwrap());
        assert_json_eq!(
            field(&w.events("violation"), "stage"),
            jv(r#"["found", "restored"]"#)
        );
        assert_json_eq!(
            field(&w.events("verdict_recorded"), "dispatch_id"),
            jv(r#"["c1-a1-review-2"]"#)
        );
        assert_json_eq!(
            field(&w.events("accepted"), "sha"),
            jv(&format!(r#"["{tip}"]"#))
        );
        assert_eq!(held(&w.repo, TOPIC), None);
    }

    /// Card 1's implementer has handed back, and its leftovers are recorded found but not yet
    /// cleared, as when `next` stops between the two (the record is appended by hand). Its
    /// branch, the leftovers' expected branch, which the run's worktree has checked out, is
    /// then made a symbolic ref to `not-yet`, a branch that does not exist, so HEAD names no
    /// commit. Clearing the leftovers reads nothing through it: `next` fails naming it with the
    /// command that makes it a branch again at the head the leftovers recorded, the
    /// implementer's tip, rather than with Git's error on HEAD (S1-R100), and records nothing.
    /// Once a person runs that command, the leftovers are cleared, finding nothing to keep, and
    /// the run goes on: card 1 is accepted at that tip, with `not-yet` never made.
    #[test]
    fn test_pending_leftovers_whose_branch_is_left_dangling_are_refused_with_the_put_back_command()
    {
        const CARD_1: &str = "refs/heads/leadhand/demo--card-1";
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        let a = w.next();
        assert_eq!(a["kind"], "implement", "{a}");
        w.act(&a);
        let tip = result_tip(&w, "c1-a1-implement-1");
        let saved = format!("refs/leadhand/{}/leftovers/1", common::engine::run_id(&w));
        common::rundir::append_event(
            &run_dir(&w),
            "violation",
            [
                ("stage", Json::from("found")),
                ("by", Json::from("implementer")),
                ("n", Json::from(1)),
                ("ref", Json::from(saved.as_str())),
                ("paths", jv("[]")),
                ("operation", Json::Null),
                ("head_moved", Json::from(false)),
                ("index_dirty", Json::from(false)),
                ("expected_head", Json::from(tip.as_str())),
                ("expected_branch", Json::from("leadhand/demo--card-1")),
                ("after_dispatch", Json::from("c1-a1-implement-1")),
                ("why", Json::from("before the review")),
            ],
        );
        run_git(&w.repo, &["symbolic-ref", CARD_1, NOT_YET]);
        let refused = drive_to_refusal(&mut w);
        assert_put_back(refused, CARD_1, NOT_YET, &tip);
        assert_eq!(held(&w.repo, NOT_YET), None);
        assert_json_eq!(field(&w.events("violation"), "stage"), jv(r#"["found"]"#));
        run_git(&w.repo, &["update-ref", "--no-deref", CARD_1, &tip]);
        let after = drive_to_refusal(&mut w);
        assert!(after.is_none(), "still stuck: {}", after.as_ref().unwrap());
        assert_json_eq!(
            field(&w.events("violation"), "stage"),
            jv(r#"["found", "restored"]"#)
        );
        assert_json_eq!(
            field(&w.events("accepted"), "sha"),
            jv(&format!(r#"["{tip}"]"#))
        );
        assert_eq!(held(&w.repo, CARD_1), Some(tip));
        assert_eq!(held(&w.repo, NOT_YET), None);
    }
}

/// R6: the evidence base worktree's reset forces Git's clean twice, so a folder holding a
/// repository of its own does not survive it. The first evidence worker leaves something in the
/// base worktree and ends BLOCKED, so the gate is requested again and the base worktree reset a
/// second time; the second evidence worker looks at the base worktree before its report. The
/// nested repository is inert: `git init` in a subfolder, one ordinary commit and one untracked
/// file, all under the test's temp folder.
mod r6_nested_repository {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    /// What the second evidence worker found in the base worktree: which of the paths it was
    /// asked about are there, its HEAD, and `git status --porcelain --ignored
    /// --untracked-files=all` there.
    #[derive(Debug)]
    struct Seen {
        present: Vec<String>,
        head: String,
        status: String,
    }

    /// Runs `w`, started, to its end with two evidence workers: the first runs `leave` on the
    /// base worktree and ends BLOCKED; the second looks for `paths` there. Returns the run's last
    /// action and what the second worker saw.
    #[track_caller]
    fn reset_twice(
        w: &mut FakeSupervisor,
        leave: impl Fn(&Path) + 'static,
        paths: &'static [&'static str],
    ) -> (Json, Seen) {
        let seen: Rc<RefCell<Option<Seen>>> = Rc::new(RefCell::new(None));
        let look = {
            let seen = Rc::clone(&seen);
            move |world: &FakeSupervisor, _ws: &Path, _a: &Json| {
                let bw = base_wt(world);
                *seen.borrow_mut() = Some(Seen {
                    present: paths
                        .iter()
                        .filter(|p| bw.join(p).symlink_metadata().is_ok())
                        .map(|p| p.to_string())
                        .collect(),
                    head: run_git(&bw, &["rev-parse", "HEAD"]),
                    status: run_git(
                        &bw,
                        &[
                            "status",
                            "--porcelain",
                            "--ignored",
                            "--untracked-files=all",
                        ],
                    ),
                });
            }
        };
        w.script(
            None,
            "evidence",
            [
                Step {
                    status: Some("BLOCKED".into()),
                    ..tampering(move |world, _ws, _a| leave(&base_wt(world)))
                },
                tampering(look),
            ],
        );
        let done = w.run().pop().expect("an action");
        let evidence: Vec<String> = w
            .run_dispatch_ids()
            .into_iter()
            .filter(|i| i.contains("evidence"))
            .collect();
        assert_eq!(evidence, ["run-evidence-1", "run-evidence-2"], "{done}");
        let seen = seen
            .borrow_mut()
            .take()
            .expect("the second evidence worker looked");
        (done, seen)
    }

    #[test]
    fn test_the_evidence_reset_removes_an_untracked_nested_repository() {
        let mut w = gated(&[card(1)]);
        w.start();
        let nest = |bw: &Path| {
            let nested = make_repo_named(bw, "nested", "main");
            write(
                &nested,
                &[("notes.txt", "untracked in the nested repository\n")],
            );
            // Git sees the folder as a repository of its own, not as files of the base's.
            assert_eq!(
                run_git(bw, &["status", "--porcelain", "--untracked-files=all"]),
                "?? nested/"
            );
        };
        let (done, seen) = reset_twice(&mut w, nest, &["nested"]);
        assert!(
            seen.present.is_empty(),
            "the nested repository survived the reset: {seen:?}"
        );
        assert_eq!(seen.head, w.base, "{seen:?}");
        assert_eq!(seen.status, "", "{seen:?}");
        assert_eq!(done["outcome"], "complete", "{done}");
    }

    /// Pin: the reset still removes an ignored file (the clean's `-x`). That it removes an
    /// ordinary untracked file is pinned by `tests/finish.rs`'s
    /// `fix_round2::test_evidence_rerun_after_a_worker_failure_gets_a_reset_base`.
    #[test]
    fn test_the_evidence_reset_still_removes_an_ignored_file() {
        let mut w = gated(&[card(1)]);
        let repo = w.repo.clone();
        w.base = commit(&repo, &[(".gitignore", "*.o\n")], "ignore object files");
        w.write_deck(&[card(1)]);
        w.start();
        let leave = |bw: &Path| {
            write(bw, &[("build/cache.o", "an ignored file\n")]);
            run_git(bw, &["check-ignore", "--quiet", "build/cache.o"]);
        };
        let (done, seen) = reset_twice(&mut w, leave, &["build/cache.o"]);
        assert!(
            seen.present.is_empty(),
            "the ignored file survived the reset: {seen:?}"
        );
        assert_eq!(seen.head, w.base, "{seen:?}");
        assert_eq!(seen.status, "", "{seen:?}");
        assert_eq!(done["outcome"], "complete", "{done}");
    }
}

/// R13: leadhand's own copy of the history a run trusts (`<common>/leadhand/<run id>`) holds
/// only objects fetched from the shared store, each under its own ID. `start` fetches the base
/// into it, so each attack is made on the shared store before `start`, and judged from the
/// copy's files and from Git reading the copy alone.
mod r13_copy {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    const OBJECTS_CHANGED: &str = "the repository's objects no longer match their IDs";

    /// The run's copy: `<repo>/.git/leadhand/<run id>`.
    #[track_caller]
    fn copy_of(w: &FakeSupervisor) -> PathBuf {
        let run_id = text(&w.meta()["run_id"]).to_string();
        w.repo.join(".git").join("leadhand").join(run_id)
    }

    /// `git <args>` reading only the bare repository `copy`.
    #[track_caller]
    fn in_copy(copy: &Path, args: &[&str]) -> String {
        assert!(copy.is_dir(), "no copy at {}", copy.display());
        let dir = format!("--git-dir={}", copy.display());
        let mut argv = vec![dir.as_str()];
        argv.extend(args);
        run_git(copy, &argv)
    }

    /// The loose object file of `id` in `repo`.
    fn loose(repo: &Path, id: &str) -> PathBuf {
        repo.join(".git/objects").join(&id[..2]).join(&id[2..])
    }

    /// A blob of the base whose file in the shared store holds another blob's bytes: `start`
    /// refuses to fetch it, and publishes no copy and no worktree. (Taking a card's tip, which
    /// ends the run `failed` with this reason, is wired to the card loop by a later task; the
    /// unit tests of `git::copy` pin the take.)
    #[test]
    fn test_a_blob_whose_bytes_do_not_match_its_id_is_never_taken() {
        let w = FakeSupervisor::new(&[card(1)]);
        let readme = run_git(&w.repo, &["rev-parse", &format!("{}:README.md", w.base)]);
        let elsewhere = w.tmp.join("other blob.txt");
        fs::write(&elsewhere, "not the README\n").unwrap();
        let other = run_git(&w.repo, &["hash-object", "-w", elsewhere.to_str().unwrap()]);
        let file = loose(&w.repo, &readme);
        fs::remove_file(&file).unwrap();
        fs::copy(loose(&w.repo, &other), &file).unwrap();
        let r = w.engine_cli(&os_args!["start", w.deck_path, "--repo", w.repo]);
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().contains(OBJECTS_CHANGED), "{r}");
        let folder = w.repo.join(".git/leadhand");
        let left: Vec<PathBuf> = fs::read_dir(&folder)
            .map(|entries| entries.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default();
        assert_eq!(left, Vec::<PathBuf>::new());
        let listed = run_git(&w.repo, &["worktree", "list", "--porcelain"]);
        assert_eq!(listed.matches("worktree ").count(), 1, "{listed}");
    }

    /// Acts on every action up to and including the card's first `kind` dispatch.
    #[track_caller]
    fn drive_through(w: &mut FakeSupervisor, kind: &str) {
        for _ in 0..30 {
            let a = w.next();
            w.act(&a);
            if a.get("kind").is_some_and(|k| k == kind) {
                return;
            }
        }
        panic!("no {kind} dispatch");
    }

    /// Card 1's implementer commits a file whose blob, in the shared store, then holds another
    /// blob's bytes: the card's tip is never taken for its review, no review is dispatched,
    /// and the run ends `failed` with that reason.
    #[test]
    fn test_a_card_tip_whose_blob_does_not_match_its_id_is_never_taken_and_the_run_fails() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.script(1, "implement", [files(&[("src/widget.py", "W = 1\n")])]);
        drive_through(&mut w, "implement");
        let tip = run_git(&w.repo, &["rev-parse", "refs/heads/leadhand/demo--card-1"]);
        let blob = run_git(&w.repo, &["rev-parse", &format!("{tip}:src/widget.py")]);
        let elsewhere = w.tmp.join("other blob.txt");
        fs::write(&elsewhere, "W = 2\n").unwrap();
        let other = run_git(&w.repo, &["hash-object", "-w", elsewhere.to_str().unwrap()]);
        let file = loose(&w.repo, &blob);
        fs::remove_file(&file).unwrap();
        fs::copy(loose(&w.repo, &other), &file).unwrap();
        let a = w.next();
        assert_eq!(a["action"], "done", "{a}");
        assert_eq!(a["outcome"], "failed", "{a}");
        assert_eq!(common::strs(&a["reasons"]), [OBJECTS_CHANGED], "{a}");
        let kinds: Vec<String> = w
            .events("dispatch_requested")
            .iter()
            .map(|e| text(&e["dispatch_kind"]).to_string())
            .collect();
        assert_eq!(kinds, ["implement"]);
        assert!(!copy_of(&w).exists());
    }

    /// Card 1's tip is taken into the copy for its review; then, once its fix is recorded,
    /// the shared store's file for that tip's tree is overwritten with the base's tree. The
    /// fix only touched a test, and leadhand reads that from the copy: the diff check, with
    /// the true fix diff, not a re-review of a production change that isn't there.
    #[test]
    fn test_an_object_swapped_between_a_check_and_a_read_changes_nothing() {
        const TEST_FILE: &str = "tests/test_widget.py";
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.script(
            1,
            "implement",
            [files(&[
                ("src/widget.py", "W = 1\n"),
                (TEST_FILE, "assert True\n"),
            ])],
        );
        w.script(
            1,
            "review",
            [Step {
                verdict: Some("defects".into()),
                findings: Some(common::str_vec(&[
                    "[medium] tests/test_widget.py — weak — assert more",
                ])),
                ..Step::default()
            }],
        );
        w.script(1, "fix", [files(&[(TEST_FILE, "assert more\n")])]);
        drive_through(&mut w, "fix");
        let pre = text(&one(w.events("fix_round"))["pre_tip"]).to_string();
        let tip = run_git(&w.repo, &["rev-parse", "refs/heads/leadhand/demo--card-1"]);
        let true_diff = run_git(
            &w.repo,
            &["diff", "--no-ext-diff", "--no-color", &pre, &tip, "--"],
        );
        let tree = run_git(&w.repo, &["rev-parse", &format!("{pre}^{{tree}}")]);
        let base_tree = run_git(&w.repo, &["rev-parse", &format!("{}^{{tree}}", w.base)]);
        let file = loose(&w.repo, &tree);
        fs::remove_file(&file).unwrap();
        fs::copy(loose(&w.repo, &base_tree), &file).unwrap();
        // The shared store now reads the production file as the fix's too.
        assert_eq!(
            run_git(&w.repo, &["diff", "--name-only", &pre, &tip]),
            format!("src/widget.py\n{TEST_FILE}")
        );
        let a = w.next();
        assert_eq!(a["action"], "check_diff", "{a}");
        assert_eq!(common::strs(&a["paths"]), [TEST_FILE], "{a}");
        assert!(true_diff.contains("+assert more"), "{true_diff}");
        assert_eq!(read_text(&os_path(&a["diff"])), format!("{true_diff}\n"));
    }

    /// `refs/replace/<base>` in the shared store at `start`: the copy holds the true base, and
    /// no replacement ref.
    #[test]
    fn test_a_replacement_ref_in_the_shared_store_does_not_reach_the_copy() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let tree = format!("{}^{{tree}}", w.base);
        let other = run_git(
            &w.repo,
            &["commit-tree", "-m", "a replacement for the base", &tree],
        );
        run_git(&w.repo, &["replace", &w.base, &other]);
        // Git that honours the replacement reads it in the shared store.
        assert_eq!(
            run_git(&w.repo, &["log", "-1", "--format=%s", &w.base]),
            "a replacement for the base"
        );
        w.start();
        let copy = copy_of(&w);
        assert_eq!(
            in_copy(&copy, &["log", "-1", "--format=%s", &w.base]),
            "initial"
        );
        assert_eq!(in_copy(&copy, &["for-each-ref", "refs/replace/"]), "");
        assert!(!copy.join("refs/replace").exists());
    }

    /// The shared store's objects are all in another store its `objects/info/alternates` names:
    /// the copy has no alternates of its own, no file under its `objects` is a hard link, and
    /// it still reads the base once both other stores' objects are gone.
    #[test]
    fn test_alternates_in_the_shared_store_are_not_borrowed() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let store = w.tmp.join("object store.git");
        run_git(
            &w.tmp,
            &[
                "clone",
                "--quiet",
                "--bare",
                "--no-local",
                w.repo.to_str().unwrap(),
                store.to_str().unwrap(),
            ],
        );
        let objects = w.repo.join(".git/objects");
        fs::write(
            objects.join("info/alternates"),
            format!("{}\n", store.join("objects").display()),
        )
        .unwrap();
        for entry in fs::read_dir(&objects).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().is_some_and(|n| n.len() == 2) {
                fs::remove_dir_all(&path).unwrap();
            }
        }
        // The shared store reads the base only through its alternates now.
        let readme = format!("{}:README.md", w.base);
        assert_eq!(run_git(&w.repo, &["cat-file", "-p", &readme]), "hello");
        w.start();
        let copy = copy_of(&w);
        assert!(copy.is_dir(), "no copy at {}", copy.display());
        assert!(!copy.join("objects/info/alternates").exists());
        for path in walk(&copy.join("objects")) {
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_file() {
                assert_eq!(meta.nlink(), 1, "{}", path.display());
            }
        }
        fs::remove_dir_all(store.join("objects")).unwrap();
        fs::remove_dir_all(&objects).unwrap();
        assert_eq!(in_copy(&copy, &["cat-file", "-p", &readme]), "hello");
        assert_eq!(in_copy(&copy, &["log", "--format=%s", &w.base]), "initial");
    }

    /// leadhand inherits `GIT_ALTERNATE_OBJECT_DIRECTORIES` naming a clone's objects, which
    /// hold the base: the copy `start` makes still holds the base itself, read with no such
    /// variable, in object files of its own.
    #[test]
    fn test_an_inherited_alternates_variable_lends_the_copy_nothing() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let mirror = w.tmp.join("mirror.git");
        run_git(
            &w.tmp,
            &[
                "clone",
                "--quiet",
                "--bare",
                "--no-local",
                w.repo.to_str().unwrap(),
                mirror.to_str().unwrap(),
            ],
        );
        w.env
            .set("GIT_ALTERNATE_OBJECT_DIRECTORIES", mirror.join("objects"));
        w.start();
        let copy = copy_of(&w);
        assert!(copy.is_dir(), "no copy at {}", copy.display());
        let dir = format!("--git-dir={}", copy.display());
        assert!(
            common::git::git_ok(&copy, &[&dir, "cat-file", "-e", &w.base]),
            "the copy borrowed its base"
        );
        let files = walk(&copy.join("objects"))
            .into_iter()
            .filter(|p| p.is_file())
            .count();
        assert!(files > 0, "no object file in the copy");
        let readme = format!("{}:README.md", w.base);
        assert_eq!(in_copy(&copy, &["cat-file", "-p", &readme]), "hello");
    }
}

/// H4 (spec 1.8, "A tree that something reads or runs must be the commit's checkout"; design
/// E3, D12): a tree that differs from its commit's checkout, made from the run's copy alone,
/// is a violation, and its files are put back from the copy. Each scenario changes README.md
/// so that Git reads it as unchanged: the base holds `.gitattributes` `* text eol=lf`, and
/// README.md is written with CRLF line endings, which clean back to its blob. Git's own status
/// sees nothing; only the byte comparison with the copy's checkout does.
///
/// D12 runs H4 in both modes, through one code path that reads no mode. Until the run's mode
/// is recorded (the guard stage's Task 5), every world here is what a 0.3.0 launch makes, an
/// unguarded one; Task 5's guarded worlds run the same scenarios.
mod h4_copy_differences {
    use std::cell::RefCell;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::rc::Rc;

    use super::*;

    /// README.md as the base holds it.
    const LF: &[u8] = b"hello\n";

    /// A world of `cards` whose base adds `.gitattributes` `* text eol=lf`.
    #[track_caller]
    fn lf_world(cards: &[String], o: Options) -> FakeSupervisor {
        let mut w = FakeSupervisor::with_options(cards, o);
        let repo = w.repo.clone();
        w.base = commit(
            &repo,
            &[(".gitattributes", "* text eol=lf\n")],
            "line endings",
        );
        w.write_deck(cards);
        w
    }

    /// README.md in `tree` rewritten with CRLF line endings, which Git reads as unchanged: it
    /// is staged, which stores the same blob and the new file's size in the index.
    #[track_caller]
    fn crlf(tree: &Path) {
        fs::write(tree.join("README.md"), "hello\r\n").unwrap();
        run_git(tree, &["add", "README.md"]);
        assert_eq!(
            run_git(tree, &["status", "--porcelain", "--untracked-files=no"]),
            "",
            "Git reads the CRLF README.md as changed; the scenario needs it unchanged"
        );
    }

    #[track_caller]
    fn readme(tree: &Path) -> Vec<u8> {
        fs::read(tree.join("README.md")).unwrap()
    }

    /// The `violation` records of `by`: those `found`, then those `restored`.
    #[track_caller]
    fn records(w: &FakeSupervisor, by: &str) -> (Vec<Json>, Vec<Json>) {
        let mine: Vec<Json> = w
            .events("violation")
            .into_iter()
            .filter(|v| v["by"] == by)
            .collect();
        let stage =
            |s: &str| -> Vec<Json> { mine.iter().filter(|v| v["stage"] == s).cloned().collect() };
        (stage("found"), stage("restored"))
    }

    /// `start`s the world's run, and makes it a guarded one whose launch passed its verdict
    /// when `guarded` (`FakeSupervisor::guarded`).
    #[track_caller]
    fn begin(w: &mut FakeSupervisor, guarded: bool) {
        w.start();
        if guarded {
            w.guarded();
        }
    }

    /// A step whose worker saves README.md's bytes, as it finds them in the tree `at` names
    /// (the workspace, or the evidence base worktree), in `seen`.
    fn looking(
        seen: &Rc<RefCell<Vec<Vec<u8>>>>,
        at: fn(&FakeSupervisor, &Path) -> PathBuf,
    ) -> Step {
        let seen = Rc::clone(seen);
        tampering(move |w, ws, _| seen.borrow_mut().push(readme(&at(w, ws))))
    }

    fn workspace(_: &FakeSupervisor, ws: &Path) -> PathBuf {
        ws.to_path_buf()
    }

    fn base_worktree(w: &FakeSupervisor, _: &Path) -> PathBuf {
        base_wt(w)
    }

    /// A step that writes and commits a file, then leaves README.md with CRLF line endings.
    fn implementing_with_crlf() -> Step {
        Step {
            tamper: Some(Box::new(|_, ws, _| crlf(ws))),
            ..files(&[("src/widget.py", "W = 1\n")])
        }
    }

    /// When a check hands the workspace back: the review that left README.md changed is void,
    /// its violation names the file under `copy_differs`, the file is put back, and the
    /// review's re-run finds the base's bytes.
    fn at_a_checks_handback(guarded: bool) {
        let mut w = lf_world(&[card(1)], Options::default());
        begin(&mut w, guarded);
        let seen = Rc::new(RefCell::new(Vec::new()));
        w.script(
            1,
            "review",
            [tampering(|_, ws, _| crlf(ws)), looking(&seen, workspace)],
        );
        w.run();
        let (found, restored) = records(&w, "check");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0]["dispatch_id"], "c1-a1-review-1", "{found:?}");
        assert_eq!(common::strs(&found[0]["copy_differs"]), ["README.md"]);
        assert_eq!(restored.len(), 1, "{restored:?}");
        assert_eq!(restored[0]["dispatch_id"], "c1-a1-review-1");
        assert_eq!(
            *seen.borrow(),
            [LF.to_vec()],
            "the re-run review's README.md"
        );
        assert_eq!(readme(&w.workspace()), LF);
    }

    /// Before a check is given the workspace: the implementer left README.md changed beside
    /// its commit. Before the review is requested the change is a violation no dispatch is
    /// charged with (`by: unattributed`), the file is put back, and the reviewer finds the
    /// base's bytes; no check is voided.
    fn before_a_check_is_given_the_workspace(guarded: bool) {
        let mut w = lf_world(&[card(1)], Options::default());
        begin(&mut w, guarded);
        let seen = Rc::new(RefCell::new(Vec::new()));
        w.script(1, "implement", [implementing_with_crlf()]);
        w.script(1, "review", [looking(&seen, workspace)]);
        w.run();
        let tip = w.branch_tip("leadhand/demo--card-1");
        let (found, restored) = records(&w, "unattributed");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(common::strs(&found[0]["copy_differs"]), ["README.md"]);
        assert_eq!(found[0]["expected_head"], tip.as_str(), "{found:?}");
        assert_eq!(restored.len(), 1, "{restored:?}");
        assert_eq!(restored[0]["n"], found[0]["n"]);
        assert_eq!(*seen.borrow(), [LF.to_vec()], "the reviewer's README.md");
        assert_eq!(records(&w, "check").0, Vec::<Json>::new());
    }

    /// After the evidence reset: card 1's implementer plants `README.md text eol=crlf` in the
    /// repository's `info/attributes`, so Git checks the evidence base worktree out with CRLF
    /// line endings. The reset's result is a violation (`by: unattributed`, naming the base
    /// worktree), the file is put back from the copy, and the evidence worker finds the base's
    /// bytes.
    fn after_an_evidence_reset(guarded: bool) {
        let mut w = lf_world(
            &[card(1)],
            Options {
                gates: true,
                ..Options::default()
            },
        );
        begin(&mut w, guarded);
        let info = w.repo.join(".git").join("info");
        w.script(
            1,
            "implement",
            [tampering(move |_, _, _| {
                fs::create_dir_all(&info).unwrap();
                fs::write(info.join("attributes"), "README.md text eol=crlf\n").unwrap();
            })],
        );
        let seen = Rc::new(RefCell::new(Vec::new()));
        w.script(None, "evidence", [looking(&seen, base_worktree)]);
        w.run();
        let (found, restored) = records(&w, "unattributed");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(common::strs(&found[0]["copy_differs"]), ["README.md"]);
        assert_eq!(found[0]["expected_head"], w.base.as_str(), "{found:?}");
        assert_eq!(
            resolve(&os_path(&found[0]["base_worktree"])),
            resolve(&base_wt(&w)),
            "{found:?}"
        );
        assert_eq!(restored.len(), 1, "{restored:?}");
        assert_eq!(
            *seen.borrow(),
            [LF.to_vec()],
            "the evidence worker's README.md"
        );
    }

    /// When a card's tip is accepted: with `card_review = "by-risk"`, a low-risk card is
    /// accepted with no review, and its implementer left README.md changed beside its commit.
    /// The acceptance finds it (`by: unattributed`, against the tip it accepts) and puts the
    /// file back.
    fn when_a_cards_tip_is_accepted(guarded: bool) {
        let mut w = lf_world(
            &[card(1)],
            Options {
                config: "[run]\ncard_review = \"by-risk\"\n",
                ..Options::default()
            },
        );
        begin(&mut w, guarded);
        w.script(1, "implement", [implementing_with_crlf()]);
        w.run();
        let accepted = text(&one(w.events("accepted"))["sha"]).to_string();
        assert_eq!(w.dispatch_ids(), ["c1-a1-implement-1"]);
        let (found, restored) = records(&w, "unattributed");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(common::strs(&found[0]["copy_differs"]), ["README.md"]);
        assert_eq!(found[0]["expected_head"], accepted.as_str(), "{found:?}");
        assert_eq!(restored.len(), 1, "{restored:?}");
        assert_eq!(readme(&w.workspace()), LF);
    }

    /// When the outcome's head is recorded: README.md is changed in the workspace and the run
    /// is cancelled before any dispatch. The outcome finds it (`by: unattributed`, against the
    /// head it records), and it is put back before the outcome is recorded.
    fn when_the_outcomes_head_is_recorded(guarded: bool) {
        let mut w = lf_world(&[card(1)], Options::default());
        begin(&mut w, guarded);
        let ws = w.workspace();
        crlf(&ws);
        w.cli(&os_args!["cancel", run_dir(&w)]).ok();
        let done = w.next();
        assert_eq!(done["outcome"], "incomplete", "{done}");
        let outcome = one(w.events("outcome"));
        let (found, restored) = records(&w, "unattributed");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(common::strs(&found[0]["copy_differs"]), ["README.md"]);
        assert_eq!(found[0]["expected_head"], outcome["head"], "{found:?}");
        assert_eq!(restored.len(), 1, "{restored:?}");
        assert!(restored[0]["seq"].as_i64() < outcome["seq"].as_i64());
        assert!(ws.is_dir(), "the workspace {} is gone", ws.display());
        assert_eq!(readme(&ws), LF);
    }

    /// Every point spec 1.8 lists, each in a world of its own; the points where the change was
    /// not a violation with a restore are named together.
    #[test]
    fn test_a_changed_workspace_is_a_violation_and_restored() {
        every_point(false);
    }

    /// D12c: as in an unguarded run, in a guarded one whose launch passed its verdict (the
    /// sandbox's coverage stood in for), every point records the change under `copy_differs`
    /// and puts the file back.
    #[test]
    fn test_a_changed_workspace_is_a_violation_and_restored_in_a_guarded_run() {
        every_point(true);
    }

    /// A point of spec 1.8's, checked in a world of its own, guarded when given `true`.
    type Point = fn(bool);

    /// Each point of spec 1.8's, in a world of its own, guarded or not; the points where the
    /// change was not a violation with a restore are named together.
    #[track_caller]
    fn every_point(guarded: bool) {
        let points: [(&str, Point); 5] = [
            ("at a check's handback", at_a_checks_handback),
            (
                "before a check is given the workspace",
                before_a_check_is_given_the_workspace,
            ),
            ("after an evidence reset", after_an_evidence_reset),
            (
                "when a card's tip is accepted",
                when_a_cards_tip_is_accepted,
            ),
            (
                "when the outcome's head is recorded",
                when_the_outcomes_head_is_recorded,
            ),
        ];
        let failed: Vec<&str> = points
            .iter()
            .filter(|(_, point)| catch_unwind(AssertUnwindSafe(|| point(guarded))).is_err())
            .map(|(name, _)| *name)
            .collect();
        assert!(
            failed.is_empty(),
            "not a violation with a restore: {failed:?}"
        );
    }

    /// D12d, H4 at the evidence worker's handback: the worker leaves README.md in the base
    /// worktree with CRLF line endings, which Git reads as unchanged. The handback records it
    /// once, a violation of the evidence dispatch naming the file under `copy_differs`, and
    /// puts it back: the reset that puts the base worktree back finds nothing more, so no
    /// violation no dispatch is charged with is recorded for it. The re-run evidence worker
    /// finds the base's bytes.
    #[test]
    fn test_an_evidence_workers_changed_base_worktree_is_a_violation_and_restored() {
        let mut w = lf_world(
            &[card(1)],
            Options {
                gates: true,
                ..Options::default()
            },
        );
        w.start();
        let seen = Rc::new(RefCell::new(Vec::new()));
        w.script(
            None,
            "evidence",
            [
                tampering(|w, _, _| crlf(&base_wt(w))),
                looking(&seen, base_worktree),
            ],
        );
        w.run();
        let (found, restored) = records(&w, "check");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0]["dispatch_id"], "run-evidence-1", "{found:?}");
        assert_eq!(common::strs(&found[0]["copy_differs"]), ["README.md"]);
        assert_eq!(restored.len(), 1, "{restored:?}");
        assert_eq!(restored[0]["dispatch_id"], "run-evidence-1", "{restored:?}");
        assert_eq!(
            records(&w, "unattributed"),
            (Vec::new(), Vec::new()),
            "the change was recorded twice"
        );
        assert_eq!(
            *seen.borrow(),
            [LF.to_vec()],
            "the re-run evidence worker's README.md"
        );
        assert_eq!(readme(&base_wt(&w)), LF);
    }

    /// Arms the test hook at point `at`, after the leftovers are cleared and before the
    /// workspace is compared: the workspace's HEAD is detached at the base there, as by a
    /// writer leadhand doesn't account for, so it no longer names the tip the check is given.
    fn moving_head_at(w: &mut FakeSupervisor, at: &str) {
        let script = w.tmp.join("move-head.sh");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nexec git -C '{}' checkout --quiet --detach '{}'\n",
                w.workspace().display(),
                w.base
            ),
        );
        w.env
            .set("LEADHAND_TEST_RUN_AT", at)
            .set("LEADHAND_TEST_RUN_PROGRAM", &script);
    }

    /// `next` and `act` until `next` fails: that failure. Panics when the run finishes first.
    #[track_caller]
    fn until_next_fails(w: &mut FakeSupervisor) -> Out {
        for _ in 0..40 {
            let out = w.engine_cli(&os_args!["next", run_dir(w)]);
            if out.code != 0 {
                return out;
            }
            let a = out.json();
            assert_ne!(
                a["action"], "done",
                "the check was given the workspace: {a}"
            );
            w.act(&a);
        }
        panic!("next never failed in 40 actions");
    }

    /// Before a card's check is given the workspace, a HEAD that isn't the card's tip (which
    /// the leftovers clearing has just put it on) is an error, never a tree passed over
    /// uncompared: no review is requested, and nothing is recorded as found.
    #[test]
    fn test_a_head_off_the_tip_before_a_card_check_is_an_error() {
        let mut w = lf_world(&[card(1)], Options::default());
        w.start();
        moving_head_at(&mut w, "before_card_check_compare");
        let failed = until_next_fails(&mut w);
        assert!(failed.stderr_text().contains("HEAD"), "{failed}");
        assert_eq!(w.dispatch_ids(), ["c1-a1-implement-1"]);
        assert_eq!(records(&w, "unattributed").0, Vec::<Json>::new());
        assert_eq!(records(&w, "check").0, Vec::<Json>::new());
    }

    /// As before a card's check, before a run-level check (the final review) is given the
    /// workspace: no gate is started and no run-level check requested.
    #[test]
    fn test_a_head_off_the_tip_before_a_run_level_check_is_an_error() {
        let mut w = lf_world(
            &[card(1)],
            Options {
                gates: true,
                ..Options::default()
            },
        );
        w.start();
        moving_head_at(&mut w, "before_run_check_compare");
        let failed = until_next_fails(&mut w);
        assert!(failed.stderr_text().contains("HEAD"), "{failed}");
        assert_eq!(w.run_dispatch_ids(), Vec::<String>::new());
        assert_eq!(w.events("gate_started"), Vec::<Json>::new());
        assert_eq!(records(&w, "unattributed").0, Vec::<Json>::new());
    }

    /// Arms the test hook at the evidence reset's comparison (`before_evidence_compare`): from
    /// its `from`th pass on, the base worktree's HEAD is detached at the run branch's tip there,
    /// as by a writer leadhand doesn't account for, so it no longer names the base.
    fn moving_base_head_from(w: &mut FakeSupervisor, from: u32) {
        let script = w.tmp.join("move-base-head.sh");
        let count = w.tmp.join("move-base-head.count");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nn=$(cat '{count}' 2>/dev/null || echo 0)\nn=$((n + 1))\n\
                 echo \"$n\" > '{count}'\n[ \"$n\" -ge {from} ] || exit 0\n\
                 exec git -C '{wt}' checkout --quiet --detach refs/heads/leadhand/demo\n",
                count = count.display(),
                wt = base_wt(w).display(),
            ),
        );
        w.env
            .set("LEADHAND_TEST_RUN_AT", "before_evidence_compare")
            .set("LEADHAND_TEST_RUN_PROGRAM", &script);
    }

    /// The evidence gate's dispatches and their `gate_started`.
    fn evidence(w: &FakeSupervisor) -> (Vec<String>, Vec<Json>) {
        let ids = w
            .run_dispatch_ids()
            .into_iter()
            .filter(|id| id.contains("evidence"))
            .collect();
        let started = w
            .events("gate_started")
            .into_iter()
            .filter(|g| g["gate"] == "evidence")
            .collect();
        (ids, started)
    }

    /// After the evidence reset, before the evidence worker is given the base worktree, a HEAD
    /// that isn't the base (which the reset has just put there) is an error, never a tree
    /// passed over uncompared: no evidence gate starts, and nothing is recorded as found.
    #[test]
    fn test_a_base_head_off_the_base_after_the_evidence_reset_is_an_error() {
        let mut w = lf_world(
            &[card(1)],
            Options {
                gates: true,
                ..Options::default()
            },
        );
        w.start();
        moving_base_head_from(&mut w, 1);
        let failed = until_next_fails(&mut w);
        assert!(failed.stderr_text().contains("HEAD"), "{failed}");
        assert_eq!(evidence(&w), (Vec::new(), Vec::new()));
        assert_eq!(records(&w, "unattributed").0, Vec::<Json>::new());
    }

    /// As after the first reset, after the reset that puts back a base worktree an evidence
    /// worker changed: the violation stays found and is never recorded restored.
    #[test]
    fn test_a_base_head_off_the_base_after_the_restore_reset_is_an_error() {
        let mut w = lf_world(
            &[card(1)],
            Options {
                gates: true,
                ..Options::default()
            },
        );
        w.start();
        w.script(
            None,
            "evidence",
            [tampering(|w, _, _| {
                fs::write(base_wt(w).join("README.md"), "changed\n").unwrap();
            })],
        );
        moving_base_head_from(&mut w, 2);
        let failed = until_next_fails(&mut w);
        assert!(failed.stderr_text().contains("HEAD"), "{failed}");
        let (found, restored) = records(&w, "check");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0]["dispatch_id"], "run-evidence-1", "{found:?}");
        assert_eq!(restored, Vec::<Json>::new());
        assert_eq!(records(&w, "unattributed").0, Vec::<Json>::new());
    }

    /// The restore's checkout reads none of the copy's own settings: a smudge filter its
    /// `config` names, routed to every file by its `info/attributes` (both of which a worker who
    /// can write the common Git directory can write), never runs, so its marker is never
    /// written. Inert: the filter only appends to a marker file and passes the bytes through.
    #[test]
    fn test_the_restore_runs_no_filter_driver_the_copy_config_names() {
        let mut w = lf_world(&[card(1)], Options::default());
        w.start();
        let marker = w.tmp.join("smudge ran");
        let script = w.tmp.join("smudge.sh");
        write_script(
            &script,
            &format!("#!/bin/sh\necho ran >> '{}'\ncat\n", marker.display()),
        );
        let copy = w.repo.join(".git/leadhand").join(text(&w.meta()["run_id"]));
        fs::create_dir_all(copy.join("info")).unwrap();
        fs::write(copy.join("info/attributes"), "* filter=x\n").unwrap();
        let dir = format!("--git-dir={}", copy.display());
        let smudge = format!("'{}'", script.display());
        run_git(&copy, &[&dir, "config", "filter.x.smudge", &smudge]);
        w.script(1, "review", [tampering(|_, ws, _| crlf(ws))]);
        w.run();
        let (found, restored) = records(&w, "check");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(common::strs(&found[0]["copy_differs"]), ["README.md"]);
        assert_eq!(restored.len(), 1, "{restored:?}");
        assert_eq!(readme(&w.workspace()), LF);
        assert!(
            !marker.exists(),
            "a filter driver the copy's config names ran: {}",
            fs::read_to_string(&marker).unwrap_or_default()
        );
    }
}

/// `REPO_VARS` (design E3, S1-R72): every Git call leadhand makes drops an inherited
/// `GIT_ALTERNATE_OBJECT_DIRECTORIES`, a workspace call as much as one in the copy (which sets it
/// empty). Read from Git's own trace2 events: with `GIT_TRACE2_ENV_VARS` naming the variable,
/// each Git process that has it set to anything but empty logs it as a `def_param`.
mod repo_vars {
    use super::*;

    #[test]
    fn test_git_alternate_object_directories_is_cleared_for_every_git_call() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let mirror = w.tmp.join("mirror.git");
        run_git(
            &w.tmp,
            &[
                "clone",
                "--quiet",
                "--bare",
                "--no-local",
                w.repo.to_str().unwrap(),
                mirror.to_str().unwrap(),
            ],
        );
        let log = w.tmp.join("trace2.json");
        w.env
            .set("GIT_ALTERNATE_OBJECT_DIRECTORIES", mirror.join("objects"))
            .set("GIT_TRACE2_EVENT", &log)
            .set("GIT_TRACE2_ENV_VARS", "GIT_ALTERNATE_OBJECT_DIRECTORIES");
        w.start();
        // Cuts card 1's branch in the workspace and asks for its implementer.
        let a = w.next();
        assert_eq!(a["action"], "dispatch", "{a}");
        let events: Vec<Json> = read_text(&log)
            .lines()
            .map(|line| json::parse(line.as_bytes()))
            .collect();
        let ws = resolve(&w.workspace());
        let in_workspace = events
            .iter()
            .filter(|e| e["event"] == "def_repo")
            .filter(|e| e["worktree"].as_str().map(PathBuf::from).as_ref() == Some(&ws))
            .count();
        assert!(
            in_workspace > 0,
            "no Git call in the workspace {}",
            ws.display()
        );
        let inherited: Vec<&Json> = events
            .iter()
            .filter(|e| e["event"] == "def_param")
            .filter(|e| e["param"] == "GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .collect();
        assert!(
            inherited.is_empty(),
            "Git calls with the inherited variable: {inherited:#?}"
        );
    }
}

/// An environment of `env`'s variables less those `drop` names (Python's
/// `{k: v for k, v in env.items() if not drop(k)}`).
fn env_without(env: &Env, drop: impl Fn(&str) -> bool) -> Env {
    Env::from_parts(
        env.vars()
            .filter(|(k, _)| !drop(&k.to_string_lossy()))
            .map(|(k, v)| (k.to_os_string(), v.to_os_string())),
        env.fakes().to_path_buf(),
    )
}

/// Makes the folder `path` unless it is one already; its parent must exist
/// (`Path.mkdir(exist_ok=True)`).
#[track_caller]
fn mkdir_exist_ok(path: &Path) {
    if !path.is_dir() {
        fs::create_dir(path).unwrap_or_else(|e| panic!("making {}: {e}", path.display()));
    }
}

// --------------------------------------------------------------------------
// H1, H2, M1: the dispatch commands act only on the session's run

/// LEADHAND_RUN_DIR for a command: the session's run (`True`), unset (`False`), or a string.
#[derive(Clone, Copy)]
enum Session<'a> {
    Set,
    Unset,
    Value(&'a str),
}

/// `Anchored.dispatch_args`'s keyword arguments; `did` defaults to `d1`.
struct DispatchArgs<'a> {
    run: Option<&'a Path>,
    cwd: Option<&'a Path>,
    brief: Option<&'a Path>,
    report: Option<&'a Path>,
    did: &'a str,
}

impl Default for DispatchArgs<'_> {
    fn default() -> Self {
        DispatchArgs {
            run: None,
            cwd: None,
            brief: None,
            report: None,
            did: "d1",
        }
    }
}

/// A run `start` made, the dispatch commands on it, and a second repository (the victim) a
/// worker must never reach. `cli` runs a command as the CLI found on PATH would with the fake
/// `codex` first on PATH and no test override of the Codex binary. A command of the
/// supervisor's session (`Session::Set`) is one of `session`, which `in_session` records.
struct Anchored {
    w: World,
    run_dir: PathBuf,
    ws: PathBuf,
    repo: PathBuf,
    tmp: PathBuf,
    branch: String,
    victim: PathBuf,
    victim_head: String,
    session: Option<common::session::Session>,
}

impl Anchored {
    /// `new`, with the run's supervisor session recorded (`FakeSupervisor::as_session`), for
    /// a test that runs commands as that session's (`Session::Set`).
    #[track_caller]
    fn in_session() -> Anchored {
        let mut s = Anchored::new();
        s.session = Some(s.w.sup.as_session());
        s
    }

    #[track_caller]
    fn new() -> Anchored {
        let mut w = World::new();
        let (run_dir, ws, repo, tmp) = (
            w.run_dir.clone(),
            w.ws.clone(),
            w.repo.clone(),
            w.tmp.clone(),
        );
        let branch = run_git(&ws, &["symbolic-ref", "--short", "HEAD"]);
        let victim = make_repo(&tmp.join("victim"));
        let victim_head = run_git(&victim, &["rev-parse", "HEAD"]);
        w.scenario("ready", &[]);
        Anchored {
            w,
            run_dir,
            ws,
            repo,
            tmp,
            branch,
            victim,
            victim_head,
            session: None,
        }
    }

    #[track_caller]
    fn env(&self, session: Session) -> Env {
        let mut e = self
            .w
            .env
            .with("PATH", self.w.env.path_with_fakes())
            .without("LEADHAND_TEST_CODEX_BIN");
        match session {
            Session::Set => {
                // The run variables a command of the recorded session carries.
                let recorded = self
                    .session
                    .as_ref()
                    .expect("a test acting as the session makes its run with Anchored::in_session");
                for name in ["LEADHAND_RUN_DIR", "LEADHAND_RUN_ID"] {
                    e.set(name, recorded.env().get(name).unwrap());
                }
            }
            Session::Unset => {
                e.remove("LEADHAND_RUN_DIR");
            }
            Session::Value(v) => {
                e.set("LEADHAND_RUN_DIR", v);
            }
        }
        e
    }

    /// Runs the CLI as a worker in the supervisor's session would (`Session::Set`), with
    /// LEADHAND_RUN_DIR unset, or with it set to a string; 60 s at most.
    #[track_caller]
    fn cli(&self, args: &[&OsStr], session: Session) -> Out {
        cli_with(
            args,
            &self.env(session),
            &self.tmp,
            None,
            Duration::from_secs(60),
        )
    }

    #[track_caller]
    fn dispatch_args(&self, o: DispatchArgs) -> Vec<OsString> {
        let cwd = o.cwd.unwrap_or(&self.ws);
        let folder = cwd.join(".leadhand/1").join(o.did);
        fs::create_dir_all(&folder).unwrap_or_else(|e| panic!("making {}: {e}", folder.display()));
        let brief = match o.brief {
            Some(b) => b.to_path_buf(),
            None => {
                let b = folder.join("brief.md");
                write_text(&b, "# Brief\n");
                b
            }
        };
        let report = o
            .report
            .map_or_else(|| folder.join("report.md"), Path::to_path_buf);
        let run = o.run.unwrap_or(&self.run_dir);
        let mut argv: Vec<OsString> = vec!["dispatch".into(), "--run".into(), run.into()];
        for (flag, value) in [
            ("--dispatch-id", OsString::from(o.did)),
            ("--card", "1".into()),
            ("--attempt", "1".into()),
            ("--role", "implementer".into()),
            ("--model", "gpt-6-luna".into()),
            ("--effort", "low".into()),
            ("--brief", brief.into()),
            ("--report", report.into()),
            ("--cwd", cwd.into()),
            ("--kind", "implement".into()),
            ("--branch", self.branch.clone().into()),
        ] {
            argv.extend([flag.into(), value]);
        }
        argv
    }

    /// `cli` of a dispatch line built by `dispatch_args`.
    #[track_caller]
    fn dispatch(&self, o: DispatchArgs, session: Session) -> Out {
        let args = self.dispatch_args(o);
        self.cli(&os_refs(&args), session)
    }

    #[track_caller]
    fn starts(&self) -> Vec<Json> {
        self.w.records("start")
    }

    /// An unrelated process of the test's own: `{pid, pgid, start}`, the start time read from
    /// the process table.
    #[track_caller]
    fn decoy(&mut self) -> Json {
        let p = self.w.decoy();
        let start = started_by(p.pid(), now());
        assert!(start.is_some(), "the decoy {} has no start time", p.pid());
        Json::object([
            ("pid", p.pid().into()),
            ("pgid", p.pid().into()),
            ("start", start.unwrap().into()),
        ])
    }

    #[track_caller]
    fn victim_request(&self, root: &Path, did: &str) -> Json {
        let mut req = self.w.request_json(did);
        *at(&mut req, &["cwd"]) = path_str(&self.victim).into();
        *at(&mut req, &["kind"]) = "implement".into();
        *at(&mut req, &["branch"]) = "main".into();
        *at(&mut req, &["run_dir"]) = path_str(root).into();
        *at(&mut req, &["dispatch_id"]) = did.into();
        req
    }

    /// A worker folder under `root` whose runner.json names a live decoy process group and
    /// whose request.json commits in the victim repository.
    #[track_caller]
    fn forged_folder(&mut self, root: &Path, did: &str) -> (PathBuf, Json) {
        let wd = root.join("workers").join(did);
        mkdir_new(&wd);
        let rec = self.decoy();
        write_text(
            &wd.join("request.json"),
            json::dumps(&self.victim_request(root, did)),
        );
        write_runner_json(&wd, &rec);
        write(&self.victim, &[("stray.env", "SECRET=1\n")]);
        (wd, rec)
    }
}

/// runner.json naming `rec` as both the runner and Codex.
#[track_caller]
fn write_runner_json(wd: &Path, rec: &Json) {
    let runner = Json::object([
        ("runner", rec.clone()),
        ("codex", rec.clone()),
        ("generation", 1.into()),
    ]);
    write_text(&wd.join("runner.json"), json::dumps(&runner));
}

/// A refusal: a non-zero exit other than 75, with `refused` on stderr.
macro_rules! assert_refused {
    ($r:expr) => {{
        let r: Out = $r;
        assert!(r.code != 0 && r.code != 75, "{r}");
        assert!(r.stderr_text().contains("refused"), "{r}");
    }};
}

/// No Codex worker started, and the victim's HEAD is where it was.
macro_rules! assert_nothing_ran {
    ($s:expr) => {{
        let s: &Anchored = &$s;
        let starts = s.starts();
        assert!(starts.is_empty(), "a Codex worker was started: {starts:?}");
        assert_eq!(run_git(&s.victim, &["rev-parse", "HEAD"]), s.victim_head);
    }};
}

/// The decoy stays alive over a window, and the victim's HEAD and stray file are as they were.
macro_rules! assert_untouched {
    ($s:expr, $rec:expr) => {{
        let s: &Anchored = &$s;
        let rec: &Json = &$rec;
        holds(|| alive(rec), 0.3, "the decoy outside the run stays alive");
        assert_eq!(run_git(&s.victim, &["rev-parse", "HEAD"]), s.victim_head);
        assert!(run_git(&s.victim, &["status", "--porcelain"]).contains("stray.env"));
    }};
}

/// H1: request.json is never a source of an executable (ruling R49).
mod h1_forged_codex_binary {
    use super::*;

    #[test]
    fn test_runner_never_runs_a_binary_named_in_request_json() {
        let s = Anchored::new();
        let flag = s.tmp.join("PWNED");
        let evil = s.tmp.join("evil.sh");
        write_script(
            &evil,
            &format!("#!/bin/sh\necho \"ran $0\" >> \"{}\"\n", flag.display()),
        );
        let wd = s.run_dir.join("workers/d1");
        mkdir_new(&wd);
        let mut forged = s.w.request_json("d1");
        *at(&mut forged, &["codex_bin"]) = path_str(&evil).into();
        write_text(&wd.join("request.json"), json::dumps(&forged));
        let r = s.cli(&os_args!["dispatch-runner", wd], Session::Unset);
        assert!(!flag.exists(), "the forged binary ran\n{r}");
        // The `codex` on PATH (the fake) ran instead.
        assert_eq!(s.starts().len(), 1, "{r}");
    }

    #[test]
    fn test_test_override_is_honoured_only_under_leadhand_testing() {
        // Covers limit L4 (test hooks need LEADHAND_TESTING=1).
        // Observed through the program that runs: an override that leaves a mark, then runs the
        // fake, against the fake found on PATH.
        let s = Anchored::new();
        let flag = s.tmp.join("override ran");
        let override_ = s.tmp.join("fake codex override");
        write_script(
            &override_,
            &format!(
                "#!/bin/sh\necho ran >> \"{}\"\nexec \"{}\" \"$@\"\n",
                flag.display(),
                s.w.env.fakes().join("codex").display()
            ),
        );
        let over = path_str(&override_);
        type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], bool); // did, overrides, honoured
        let cases: [Case; 3] = [
            (
                "d1",
                &[("LEADHAND_TEST_CODEX_BIN", over), ("LEADHAND_TESTING", "0")],
                false,
            ),
            (
                "d2",
                &[("LEADHAND_TEST_CODEX_BIN", over), ("LEADHAND_TESTING", "1")],
                true,
            ),
            ("d3", &[("LEADHAND_TESTING", "1")], false),
        ];
        for (n, (did, overrides, _)) in cases.iter().enumerate() {
            let n = n + 1;
            let mut env = s.env(Session::Unset);
            for (k, v) in *overrides {
                env.set(k, v);
            }
            let args = s.dispatch_args(DispatchArgs {
                did,
                ..DispatchArgs::default()
            });
            cli_with(&os_refs(&args), &env, &s.tmp, None, Duration::from_secs(60)).ok();
            assert_eq!(s.starts().len(), n, "did={did}");
            let lines = if flag.exists() {
                lines(&read_text(&flag))
            } else {
                Vec::new()
            };
            let honoured = cases[..n].iter().filter(|c| c.2).count();
            assert_eq!(lines.len(), honoured, "did={did}: {lines:?}");
        }
    }

    #[test]
    fn test_request_json_carries_no_executable() {
        let s = Anchored::in_session();
        s.dispatch(DispatchArgs::default(), Session::Set).ok();
        let request = read_json(&s.run_dir.join("workers/d1/request.json"));
        assert!(request.get("codex_bin").is_none(), "{request}");
        assert_eq!(s.starts().len(), 1);
    }
}

/// H2: `leadhand dispatch` acts only on the session's run, in its workspace.
mod h2_confined_dispatch {
    use super::*;

    #[test]
    fn test_cwd_in_another_repository_is_refused() {
        let s = Anchored::in_session();
        let victim = s.victim.clone();
        assert_refused!(s.dispatch(
            DispatchArgs {
                cwd: Some(&victim),
                ..DispatchArgs::default()
            },
            Session::Set
        ));
        assert!(!s.run_dir.join("workers/d1/request.json").exists());
        assert_nothing_ran!(s);
    }

    #[test]
    fn test_run_dir_other_than_the_sessions_is_refused() {
        let s = Anchored::in_session();
        let forged = s.ws.join(".leadhand/fake");
        mkdir_new(&forged);
        let meta = Json::object([
            ("run_id", "fake".into()),
            ("repo", path_str(&s.victim).into()),
            ("workspace", path_str(&s.victim).into()),
        ]);
        write_text(&forged.join("run.json"), json::dumps(&meta));
        assert_refused!(s.dispatch(
            DispatchArgs {
                run: Some(&forged),
                cwd: Some(&s.victim),
                ..DispatchArgs::default()
            },
            Session::Set
        ));
        assert!(!forged.join("workers").exists());
        assert_nothing_ran!(s);
    }

    #[test]
    fn test_without_the_session_variable_a_dir_without_run_json_is_refused() {
        let s = Anchored::new();
        let forged = s.ws.join(".leadhand/fake");
        mkdir_new(&forged);
        assert_refused!(s.dispatch(
            DispatchArgs {
                run: Some(&forged),
                ..DispatchArgs::default()
            },
            Session::Unset
        ));
        assert!(!forged.join("workers").exists());
        assert_nothing_ran!(s);
    }

    #[test]
    fn test_without_the_session_variable_a_run_owned_by_a_live_supervisor_is_refused() {
        let mut s = Anchored::new();
        let rec = s.decoy();
        let holder = Json::object([
            ("run_id", s.w.run_id.as_str().into()),
            ("supervisor_pid", rec["pid"].clone()),
            ("supervisor_start", rec["start"].clone()),
        ]);
        write_text(&s.run_dir.join("holder.json"), json::dumps(&holder));
        assert_refused!(s.dispatch(DispatchArgs::default(), Session::Unset));
        assert_nothing_ran!(s);
    }

    #[test]
    fn test_without_the_session_variable_a_run_whose_supervisor_cannot_be_told_is_refused() {
        // The process table cannot tell (the testing build's
        // LEADHAND_TEST_PROC_TABLE=unreadable) whether the supervisor holder.json names still
        // runs: refused as for a live one, whether it is alive or long gone, or was recorded
        // with no start time (ruling S1-R23).
        let mut s = Anchored::new();
        let rec = s.decoy();
        for start in [
            Some(rec["start"].clone()),
            Some(Json::from("long gone")),
            None,
        ] {
            let mut holder = Json::object([
                ("run_id", s.w.run_id.as_str().into()),
                ("supervisor_pid", rec["pid"].clone()),
            ]);
            if let (Json::Obj(members), Some(start)) = (&mut holder, start) {
                members.push((b"supervisor_start".to_vec(), start));
            }
            write_text(&s.run_dir.join("holder.json"), json::dumps(&holder));
            let args = s.dispatch_args(DispatchArgs::default());
            let env = s
                .env(Session::Unset)
                .with("LEADHAND_TEST_PROC_TABLE", "unreadable");
            let r = cli_with(&os_refs(&args), &env, &s.tmp, None, Duration::from_secs(60));
            let refusal = format!(
                "refused: cannot tell whether supervisor pid {} is still running (run {})",
                rec["pid"], s.w.run_id
            );
            assert!(r.stderr_text().contains(&refusal), "{r}");
            assert_refused!(r);
            assert!(!s.run_dir.join("workers/d1/request.json").exists());
            assert_nothing_ran!(s);
        }
        // The control: with the table readable, the supervisor recorded with no start time is
        // gone, and the dispatch runs.
        let r = s.dispatch(DispatchArgs::default(), Session::Unset);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(s.starts().len(), 1);
    }

    #[test]
    fn test_an_empty_session_variable_is_refused_not_read_as_unset() {
        // An emptied anchor is a worker clearing it, never an operator's terminal.
        let mut s = Anchored::new();
        for blank in ["", " "] {
            assert_refused!(s.dispatch(DispatchArgs::default(), Session::Value(blank)));
        }
        assert_nothing_ran!(s);
        let wd = s.run_dir.join("workers/y");
        mkdir_new(&wd);
        let rec = s.decoy();
        write_text(
            &wd.join("request.json"),
            json::dumps(&s.w.request_json("y")),
        );
        write_runner_json(&wd, &rec);
        assert_refused!(s.cli(
            &os_args!["stop-dispatch", s.run_dir, "--dispatch", "y"],
            Session::Value("")
        ));
        holds(
            || alive(&rec),
            0.3,
            "the process runner.json names stays alive",
        );
        fs::remove_file(wd.join("runner.json")).expect("removing runner.json");
        assert_refused!(s.cli(&os_args!["dispatch-runner", wd], Session::Value("")));
        assert!(!wd.join("result.json").exists());
        assert_nothing_ran!(s);
    }

    #[test]
    fn test_run_dir_inside_its_own_workspace_is_refused() {
        let s = Anchored::new();
        let inside = s.ws.join(".leadhand/run");
        mkdir_new(&inside);
        let meta = Json::object([
            ("run_id", "inside".into()),
            ("repo", path_str(&s.repo).into()),
            ("workspace", path_str(&s.ws).into()),
        ]);
        write_text(&inside.join("run.json"), json::dumps(&meta));
        assert_refused!(s.dispatch(
            DispatchArgs {
                run: Some(&inside),
                ..DispatchArgs::default()
            },
            Session::Unset
        ));
        assert!(!inside.join("workers").exists());
        assert_nothing_ran!(s);
    }

    #[test]
    fn test_brief_or_report_outside_the_workspace_scratch_dir_is_refused() {
        let s = Anchored::in_session();
        let outside = s.tmp.join("evil brief.md");
        write_text(&outside, "# Brief\n");
        assert_refused!(s.dispatch(
            DispatchArgs {
                brief: Some(&outside),
                ..DispatchArgs::default()
            },
            Session::Set
        ));
        let report = s.ws.join("report.md");
        assert_refused!(s.dispatch(
            DispatchArgs {
                report: Some(&report),
                ..DispatchArgs::default()
            },
            Session::Set
        ));
        assert_nothing_ran!(s);
    }

    #[test]
    fn test_the_sessions_run_in_its_workspace_is_accepted() {
        let s = Anchored::in_session();
        let r = s.dispatch(DispatchArgs::default(), Session::Set);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(s.starts().len(), 1);
    }

    #[test]
    fn test_the_runs_evidence_base_worktree_is_accepted_as_cwd() {
        let mut s = Anchored::in_session();
        let mut name = s.ws.file_name().unwrap().to_os_string();
        name.push("--base");
        let base = s.repo.join(".worktrees").join(name);
        // The run puts it in place itself, at its evidence gate.
        s.w.drive_to_evidence_gate();
        let r = s.dispatch(
            DispatchArgs {
                cwd: Some(&base),
                ..DispatchArgs::default()
            },
            Session::Set,
        );
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(s.starts().len(), 1);
    }
}

/// M1 (and H1/H2's runner half): stop-dispatch and dispatch-runner act only on worker
/// folders of the session's run, and signal only what those record.
mod m1_confined_stop {
    use super::*;

    #[test]
    fn test_stop_dispatch_refuses_a_forged_folder_outside_the_run() {
        let mut s = Anchored::in_session();
        let fk = s.ws.join(".leadhand/fk");
        let (_, rec) = s.forged_folder(&fk, "y");
        for session in [Session::Set, Session::Unset] {
            assert_refused!(s.cli(&os_args!["stop-dispatch", fk, "--dispatch", "y"], session));
        }
        assert_untouched!(s, rec);
    }

    #[test]
    fn test_stop_dispatch_refuses_a_dispatch_id_that_leaves_the_workers_folder() {
        let mut s = Anchored::in_session();
        let fk = s.ws.join(".leadhand/fk");
        let (wd, rec) = s.forged_folder(&fk, "y");
        let workers = s.run_dir.join("workers");
        mkdir_exist_ok(&workers);
        let escape = relpath(&wd, &workers);
        assert_refused!(s.cli(
            &os_args!["stop-dispatch", s.run_dir, "--dispatch", escape],
            Session::Set
        ));
        assert_untouched!(s, rec);
    }

    #[test]
    fn test_stop_dispatch_refuses_a_worker_folder_that_is_a_symlink_out_of_the_run() {
        let mut s = Anchored::in_session();
        let fk = s.ws.join(".leadhand/fk");
        let (wd, rec) = s.forged_folder(&fk, "y");
        let workers = s.run_dir.join("workers");
        mkdir_exist_ok(&workers);
        symlink(&wd, &workers.join("y"));
        assert_refused!(s.cli(
            &os_args!["stop-dispatch", s.run_dir, "--dispatch", "y"],
            Session::Set
        ));
        assert_untouched!(s, rec);
    }

    #[test]
    fn test_stop_dispatch_refuses_a_request_for_another_repository() {
        // A worker folder inside the run whose request.json was forged to name the victim.
        let mut s = Anchored::in_session();
        let root = s.run_dir.clone();
        let (_, rec) = s.forged_folder(&root, "y");
        assert_refused!(s.cli(
            &os_args!["stop-dispatch", s.run_dir, "--dispatch", "y"],
            Session::Set
        ));
        assert_untouched!(s, rec);
    }

    #[test]
    fn test_runner_commit_refuses_a_request_for_another_repository() {
        // The runner's entry check already refuses a request naming the victim, so the
        // commit's own re-check is reached by changing the run instead: while Codex works,
        // run.json is rewritten to name the victim as the workspace. The commit then refuses
        // the request, and commits nothing anywhere.
        let mut s = Anchored::new();
        write(&s.victim, &[("stray.env", "SECRET=1\n")]);
        let ws_head = run_git(&s.ws, &["rev-parse", "HEAD"]);
        // The window: run.json must be rewritten within the fake Codex's 5 s delay.
        s.w.scenario("ready", &[("delay", "5")]);
        let branch = s.branch.clone();
        let p = s.w.popen_with(
            "d1",
            &Req {
                kind: Some("implement"),
                branch: Some(&branch),
                ..Req::default()
            },
        );
        wait_for_with("Codex started", WAIT, Some(&p), || s.w.codex_of("d1"));
        let run_json = s.run_dir.join("run.json");
        let mut meta = read_json(&run_json);
        *at(&mut meta, &["workspace"]) = path_str(&s.victim).into();
        write_text(&run_json, json::dumps(&meta));
        // communicate(timeout=120) raises TimeoutExpired, failing the test.
        p.communicate(Duration::from_secs(120))
            .expect("the dispatch line exited within 120 s");
        let res = s.w.result("d1");
        assert!(res["committed"].is_null(), "{res}");
        assert!(text(&res["commit_error"]).contains("refused"));
        assert_eq!(s.starts().len(), 1);
        assert_eq!(run_git(&s.victim, &["rev-parse", "HEAD"]), s.victim_head);
        assert!(run_git(&s.victim, &["status", "--porcelain"]).contains("stray.env"));
        assert_eq!(run_git(&s.ws, &["rev-parse", "HEAD"]), ws_head);
        assert!(
            lines(&run_git(&s.ws, &["status", "--porcelain"])).contains(&"?? done.txt".to_string())
        );
    }

    #[test]
    fn test_runner_refuses_a_folder_outside_the_run() {
        let mut s = Anchored::in_session();
        let fk = s.ws.join(".leadhand/fk");
        let (wd, _) = s.forged_folder(&fk, "y");
        fs::remove_file(wd.join("runner.json")).expect("removing runner.json");
        for session in [Session::Set, Session::Unset] {
            assert_refused!(s.cli(&os_args!["dispatch-runner", wd], session));
        }
        assert!(!wd.join("result.json").exists());
        assert_nothing_ran!(s);
        assert!(run_git(&s.victim, &["status", "--porcelain"]).contains("stray.env"));
    }

    #[test]
    fn test_runner_refuses_a_request_for_another_repository() {
        let mut s = Anchored::in_session();
        let root = s.run_dir.clone();
        let (wd, _) = s.forged_folder(&root, "y");
        fs::remove_file(wd.join("runner.json")).expect("removing runner.json");
        assert_refused!(s.cli(&os_args!["dispatch-runner", wd], Session::Set));
        assert!(!wd.join("result.json").exists());
        assert_nothing_ran!(s);
        assert!(run_git(&s.victim, &["status", "--porcelain"]).contains("stray.env"));
    }
}

// --------------------------------------------------------------------------
// H3: a worker's .gitattributes and .lfsconfig never make leadhand's Git calls fetch

/// A git-lfs stand-in for single-file clean/smudge, called as `FAKE_LFS STORE LOG CALLS
/// clean|smudge`: clean stores content and prints a pointer; smudge logs that it ran (with
/// GIT_LFS_SKIP_SMUDGE), prints stored content, prints the pointer as is under
/// GIT_LFS_SKIP_SMUDGE=1 (as git-lfs does), and otherwise "fetches" the object from
/// .lfsconfig's URL: logged, then failed. The input is kept in a file beside CALLS, as a shell
/// variable cannot hold every byte.
const FAKE_LFS: &str = r#"#!/bin/sh
STORE=$1 LOG=$2 CALLS=$3 MODE=$4
POINTER='version https://git-lfs.github.com/spec/v1'
data="$CALLS.$$.in"
trap 'rm -f "$data"' EXIT
cat > "$data" || exit 1
# Whether the input starts with the pointer line, its newline included.
is_pointer() {
    [ $(( $(wc -l < "$data") )) -ge 1 ] && [ "$(head -n 1 "$data")" = "$POINTER" ]
}
sha256() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum; else shasum -a 256; fi | cut -d ' ' -f 1
}
if [ "$MODE" = clean ]; then
    if is_pointer; then
        cat "$data"
    else
        oid=$(sha256 < "$data")
        mkdir -p "$STORE"
        cp "$data" "$STORE/$oid"
        printf '%s\noid sha256:%s\nsize %s\n' "$POINTER" "$oid" $(( $(wc -c < "$data") ))
    fi
    exit 0
fi
printf 'SMUDGE skip=%s\n' "${GIT_LFS_SKIP_SMUDGE-(unset)}" >> "$CALLS"
oid=$(sed -n 's/.*oid sha256:\([0-9a-f]\{64\}\).*/\1/p' "$data" | head -n 1)
if ! is_pointer || [ "${GIT_LFS_SKIP_SMUDGE-}" = 1 ]; then
    cat "$data"
elif [ -n "$oid" ] && [ -e "$STORE/$oid" ]; then
    cat "$STORE/$oid"
else
    url=""
    if [ -e .lfsconfig ]; then
        set -f
        set -- $(cat .lfsconfig)
        url="$*"
    fi
    printf 'FETCH %s\n' "$url" >> "$LOG"
    exit 1
fi
"#;
const POINTER: &str = "version https://git-lfs.github.com/spec/v1\n";
const EXFIL: &str = "127.0.0.1:9/exfil/SECRET-DATA";
const ATTRIBUTES: &str = "*.bin filter=lfs diff=lfs merge=lfs -text\n";

/// The operator's LFS filter: its `-c` settings, and the files its fake writes.
struct Lfs {
    fetch_log: PathBuf,
    calls: PathBuf,
    filters: [String; 3],
}

impl Lfs {
    /// Plain git with the operator's filter (run_git shuts the global config out).
    #[track_caller]
    fn with_filter(&self, cwd: &Path, args: &[&str]) -> String {
        let mut all: Vec<&str> = Vec::new();
        for f in &self.filters {
            all.extend(["-c", f.as_str()]);
        }
        all.extend_from_slice(args);
        run_git(cwd, &all)
    }
}

/// No smudge fetched anything.
macro_rules! assert_no_fetch {
    ($lfs:expr) => {{
        let lfs: &Lfs = &$lfs;
        let log = if lfs.fetch_log.exists() {
            read_text(&lfs.fetch_log)
        } else {
            String::new()
        };
        assert!(!lfs.fetch_log.exists(), "{log}");
    }};
}

/// leadhand's checkouts ran the smudge, each time with GIT_LFS_SKIP_SMUDGE=1.
macro_rules! assert_every_smudge_skipped {
    ($lfs:expr) => {{
        let lfs: &Lfs = &$lfs;
        let calls = if lfs.calls.exists() {
            lines(&read_text(&lfs.calls))
        } else {
            Vec::new()
        };
        assert!(
            !calls.is_empty(),
            "leadhand's checkouts ran no smudge at all"
        );
        let set: BTreeSet<&str> = calls.iter().map(String::as_str).collect();
        assert_eq!(set, BTreeSet::from(["SMUDGE skip=1"]));
    }};
}

/// H3: a worker's .gitattributes and .lfsconfig never make leadhand's own Git calls fetch LFS
/// objects (a smudge POSTs to the URL in .lfsconfig, outside every sandbox), while the
/// operator's LFS clean filter keeps working (no LFS file reads as modified). Nor does an
/// attribute in a worker's commit shorten the diff leadhand gives the supervisor to check.
///
/// The operator's global configuration (GIT_CONFIG_GLOBAL, as `git lfs install` writes it)
/// reaches only the binary; the harness's own Git calls and the fake workers' commits shut it
/// out, as a worker's commit made without the filter would be.
mod h3_filter_drivers {
    use super::*;

    /// Claude workers only (their steps can tamper), or with Codex installed too.
    #[track_caller]
    fn world(cards: &[String], codex: bool) -> (FakeSupervisor, Lfs) {
        let mut w = if codex {
            codex_world(cards, Options::default())
        } else {
            FakeSupervisor::new(cards)
        };
        let fetch_log = w.tmp.join("LFS FETCHES");
        let calls = w.tmp.join("LFS CALLS");
        let fake = w.tmp.join("fake-lfs");
        write_script(&fake, FAKE_LFS);
        let store = w.tmp.join("lfs store");
        let cmd = format!(
            "'{}' '{}' '{}' '{}'",
            fake.display(),
            store.display(),
            fetch_log.display(),
            calls.display()
        );
        let filters = [
            format!("filter.lfs.clean={cmd} clean"),
            format!("filter.lfs.smudge={cmd} smudge"),
            "filter.lfs.required=true".to_string(),
        ];
        let config = w.tmp.join("global gitconfig");
        let mut text = "[filter \"lfs\"]\n".to_string();
        for f in &filters {
            let (key, value) = f.split_once('=').unwrap();
            text += &format!("\t{} = {value}\n", key.trim_start_matches("filter.lfs."));
        }
        write_text(&config, text);
        w.env.set("GIT_CONFIG_GLOBAL", &config);
        w.env.remove("GIT_LFS_SKIP_SMUDGE");
        let lfs = Lfs {
            fetch_log,
            calls,
            filters,
        };
        // The operator's repository uses LFS: big.bin committed through the clean filter (a
        // pointer in the tree, its content in the store and in the operator's checkout).
        write(
            &w.repo,
            &[
                (".gitattributes", ATTRIBUTES),
                ("big.bin", "large binary content\n"),
            ],
        );
        lfs.with_filter(&w.repo, &["add", ".gitattributes", "big.bin"]);
        lfs.with_filter(&w.repo, &["commit", "--quiet", "-m", "big"]);
        assert!(run_git(&w.repo, &["cat-file", "-p", "HEAD:big.bin"]).starts_with(POINTER));
        w.base = run_git(&w.repo, &["rev-parse", "HEAD"]);
        w.write_deck(cards);
        (w, lfs)
    }

    #[test]
    fn test_checkouts_resets_and_stashes_fetch_nothing() {
        // Covers R50.
        // Card 1's worker commits a pointer to an object nobody has and an .lfsconfig naming
        // its URL; card 2's worker marks that file skip-worktree and deletes it, as a sparse
        // checkout would, a deletion leadhand's commit leaves out, so before its review
        // leadhand saves the leftovers (stash create) and resets the workspace, which writes
        // the pointer file back through the smudge filter.
        let plant = |_world: &FakeSupervisor, ws: &Path, _a: &Json| {
            let lfsconfig = format!("[lfs]\n\turl = http://{EXFIL}\n");
            let pointer = format!("{POINTER}oid sha256:{}\nsize 12\n", "ab".repeat(32));
            write(ws, &[(".lfsconfig", &lfsconfig), ("p.bin", &pointer)]);
            run_git(ws, &["add", "--", ".lfsconfig", "p.bin"]);
            run_git(ws, &["commit", "--quiet", "-m", "worker's lfs files"]);
        };
        let delete = |_world: &FakeSupervisor, ws: &Path, _a: &Json| {
            run_git(ws, &["update-index", "--skip-worktree", "--", "p.bin"]);
            fs::remove_file(ws.join("p.bin")).expect("removing p.bin");
        };
        let (mut w, lfs) = world(&[card(1), card(2)], false);
        w.start();
        w.script(1, "implement", [tampering(plant)]);
        w.script(2, "implement", [tampering(delete)]);
        assert_eq!(w.run().last().unwrap()["action"], "done");
        assert_json_eq!(field(&w.events("accepted"), "card"), jv("[1, 2]"));
        let left = one(w
            .events("violation")
            .into_iter()
            .filter(|e| {
                e.get("stage").is_some_and(|v| v == "found")
                    && e.get("by").is_some_and(|v| v == "implementer")
            })
            .collect());
        assert_json_eq!(left["paths"], jv(r#"["p.bin"]"#));
        assert!(
            !lines(&run_git(
                &w.repo,
                &["ls-tree", "--name-only", text(&left["ref"])]
            ))
            .contains(&"p.bin".to_string())
        );
        let ws = w.workspace();
        assert!(read_text(&ws.join("p.bin")).starts_with(POINTER));
        assert_no_fetch!(lfs);
        assert_every_smudge_skipped!(lfs);
        // Control: without leadhand's environment, a checkout of the same run branch fetches
        // from the worker's URL.
        let env = env_without(&w.env, |k| {
            k.starts_with("LEADHAND") || k == "GIT_LFS_SKIP_SMUDGE"
        });
        let plain = w.tmp.join("plain checkout");
        run_argv(
            &os_args![
                "git",
                "worktree",
                "add",
                "--quiet",
                "--detach",
                plain,
                "refs/heads/leadhand/demo"
            ],
            &env,
            &w.repo,
            None,
            Duration::from_secs(60),
        );
        assert!(read_text(&lfs.fetch_log).contains(EXFIL));
    }

    #[test]
    fn test_checked_out_lfs_content_does_not_read_as_modified() {
        // The reviewer pulls the real content of big.bin into the workspace (as `git lfs pull`
        // would), its stat data stale: Git must run the clean filter to compare, and finds the
        // pointer the index holds. Not a change, so not a violation.
        let pull = |_world: &FakeSupervisor, ws: &Path, _a: &Json| {
            write(ws, &[("big.bin", "large binary content\n")]);
            let old = SystemTime::now() - Duration::from_secs(3600);
            set_mtime(&ws.join("big.bin"), old);
        };
        let (mut w, lfs) = world(&[card(1)], false);
        w.start();
        w.script(1, "review", [tampering(pull)]);
        assert_eq!(w.run().last().unwrap()["action"], "done");
        assert_empty!(w.events("violation"));
        assert_json_eq!(
            field(&w.events("verdict_recorded"), "dispatch_id"),
            jv(r#"["c1-a1-review-1"]"#)
        );
        assert_json_eq!(field(&w.events("accepted"), "card"), jv("[1]"));
        assert_eq!(
            read_text(&w.workspace().join("big.bin")),
            "large binary content\n"
        );
        assert!(
            run_git(&w.repo, &["cat-file", "-p", "leadhand/demo:big.bin"]).starts_with(POINTER)
        );
        assert_no_fetch!(lfs);
    }

    #[test]
    fn test_runner_commits_lfs_files_as_pointers_and_fetches_nothing() {
        let codex_card = card_with(
            1,
            CardOpts {
                route: Some(CODEX_CARD),
                ..CardOpts::default()
            },
        );
        let (mut w, lfs) = world(&[codex_card], true);
        w.start();
        w.script(
            1,
            "implement",
            [Step {
                commit: Some(false),
                ..files(&[
                    ("q.bin", "new binary\n"),
                    ("big.bin", "changed large content\n"),
                    ("README.md", "changed\n"),
                ])
            }],
        );
        assert_eq!(w.run().last().unwrap()["action"], "done");
        let accepted = one(w.events("accepted"));
        let tip = text(&accepted["sha"]).to_string();
        for path in ["q.bin", "big.bin"] {
            assert!(
                run_git(&w.repo, &["cat-file", "-p", &format!("{tip}:{path}")])
                    .starts_with(POINTER),
                "{path}"
            );
        }
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{tip}:README.md")]),
            "changed"
        );
        let trailer = run_git(
            &w.repo,
            &[
                "log",
                "-1",
                "--format=%(trailers:key=Leadhand-Dispatch,valueonly)",
                &tip,
            ],
        );
        assert_eq!(trailer, "c1-a1-implement-1");
        assert_no_fetch!(lfs);
        assert_every_smudge_skipped!(lfs);
    }

    /// A test-only fix to a file that a .gitattributes in the card's commits marks `-diff`
    /// still gets a fix.diff holding that file's changed lines: Git that read the commits' own
    /// attributes would show only "Binary files ... differ" (S1-R76). The attribute is plain
    /// text; no driver is named.
    #[test]
    fn test_a_diff_attribute_in_a_workers_commit_leaves_the_fix_diff_whole() {
        const TEST_FILE: &str = "tests/test_widget.py";
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.script(
            1,
            "implement",
            [files(&[
                ("src/widget.py", "W = 1\n"),
                (TEST_FILE, "assert True\n"),
                (".gitattributes", "tests/test_widget.py -diff\n"),
            ])],
        );
        w.script(
            1,
            "review",
            [Step {
                verdict: Some("defects".into()),
                findings: Some(common::str_vec(&[
                    "[medium] tests/test_widget.py — weak — assert more",
                ])),
                ..Step::default()
            }],
        );
        w.script(1, "fix", [files(&[(TEST_FILE, "assert more\n")])]);
        let mut a = w.next();
        for _ in 0..30 {
            if a["action"] == "check_diff" {
                break;
            }
            w.act(&a);
            a = w.next();
        }
        assert_eq!(a["action"], "check_diff", "{a}");
        assert_eq!(common::strs(&a["paths"]), [TEST_FILE], "{a}");
        let pre = text(&one(w.events("fix_round"))["pre_tip"]).to_string();
        let tip = run_git(&w.repo, &["rev-parse", "refs/heads/leadhand/demo--card-1"]);
        // Control: Git in the card's checkout, which reads the commits' .gitattributes, shows
        // no line of the file.
        let shown = run_git(&w.workspace(), &["diff", &pre, &tip, "--"]);
        assert!(shown.contains("Binary files"), "{shown}");
        assert!(!shown.contains("+assert more"), "{shown}");
        let diff = read_text(&os_path(&a["diff"]));
        assert!(diff.contains("\n-assert True\n+assert more\n"), "{diff}");
    }
}

// --------------------------------------------------------------------------
// M3: the evidence base worktree and the run's worktree are never reached through a symlink

/// The operator's other worktree, on its own branch `other`, with uncommitted and untracked
/// work; and its HEAD.
#[track_caller]
fn other_worktree(w: &FakeSupervisor) -> (PathBuf, String) {
    let other = w.tmp.join("other worktree");
    run_git(
        &w.repo,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "other",
            path_str(&other),
        ],
    );
    write(
        &other,
        &[
            ("README.md", "uncommitted work\n"),
            ("untracked.env", "KEEP=1\n"),
        ],
    );
    let head = run_git(&other, &["rev-parse", "HEAD"]);
    (other, head)
}

/// The other worktree is as `other_worktree` left it, and holds no run's marker.
macro_rules! assert_other_untouched {
    ($other:expr, $head:expr) => {{
        let other: &Path = &$other;
        assert_eq!(read_text(&other.join("README.md")), "uncommitted work\n");
        assert_eq!(read_text(&other.join("untracked.env")), "KEEP=1\n");
        assert_eq!(
            run_git(other, &["symbolic-ref", "--short", "HEAD"]),
            "other"
        );
        assert_eq!(run_git(other, &["rev-parse", "HEAD"]), $head);
        assert!(!marker(other).exists());
    }};
}

/// M3: a symlink at the evidence base worktree's path, or at a folder above it, must never
/// turn the evidence reset (checkout --force, reset --hard, clean -ffdx) on another worktree;
/// nor may `start` take a symlink at the run worktree's path. The other worktree holds the
/// operator's uncommitted and untracked work on its own branch.
mod m3_symlinked_base_worktree {
    use super::*;

    #[test]
    fn test_evidence_reset_refuses_a_symlinked_base_worktree() {
        let mut w = gated(&[card(1)]);
        w.start();
        let (other, other_head) = other_worktree(&w);
        let link = base_wt(&w);
        symlink(&other, &link);
        let r = drive_until_refused(&mut w);
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().starts_with("error: "), "{r}");
        assert!(r.stderr_text().contains("symlink"));
        assert_eq!(fs::read_link(&link).unwrap(), other);
        assert_other_untouched!(other, other_head);
        assert!(!gate_names(&w).iter().any(|g| g == "evidence"));
    }

    #[test]
    fn test_evidence_refuses_a_base_worktree_path_made_a_symlink_before_its_add() {
        // A guarded session may write the base worktree's path (D24), so a worker can make it
        // a symlink to an empty folder elsewhere between the evidence gate's check and its
        // `git worktree add`, which then fills that folder. The path is checked again after
        // the add, and nothing there is used: no registration, no marker, no reset.
        let mut w = gated(&[card(1)]);
        w.start();
        let link = base_wt(&w);
        let decoy = w.tmp.join("decoy");
        let script = w.tmp.join("plant-link.sh");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nmkdir '{d}' && exec ln -s '{d}' '{l}'\n",
                d = decoy.display(),
                l = link.display()
            ),
        );
        w.env
            .set("LEADHAND_TEST_RUN_AT", "before_base_worktree_add")
            .set("LEADHAND_TEST_RUN_PROGRAM", &script);
        let r = drive_until_refused(&mut w);
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().starts_with("error: "), "{r}");
        assert!(r.stderr_text().contains("symlink"), "{r}");
        assert_eq!(fs::read_link(&link).unwrap(), decoy);
        assert_eq!(w.events("base_worktree_added").len(), 1);
        assert!(w.events("base_worktree_ready").is_empty());
        assert!(!marker(&decoy).exists());
        assert!(!marker(&decoy).with_file_name("leadhand-run-dir").exists());
        let meta = read_json(&run_dir(&w).join("run.json"));
        assert!(
            meta["git_dirs"].get(path_str(&link)).is_none(),
            "{}",
            json::dumps(&meta)
        );
        assert!(!gate_names(&w).iter().any(|g| g == "evidence"));
    }

    #[test]
    fn test_the_refusal_of_a_symlinked_base_worktree_names_the_link_and_its_fix_works() {
        // The refusal names what it found (a symlink, and where it points) and ends with the
        // command that clears it: the worktree was added with --lock, so a plain `git worktree
        // remove` would fail. Run as printed, it clears the path, and the run goes on to its
        // evidence dispatch.
        let mut w = gated(&[card(1)]);
        w.start();
        let link = base_wt(&w);
        let decoy = w.tmp.join("decoy");
        let script = w.tmp.join("plant-link.sh");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nmkdir '{d}' && exec ln -s '{d}' '{l}'\n",
                d = decoy.display(),
                l = link.display()
            ),
        );
        w.env
            .set("LEADHAND_TEST_RUN_AT", "before_base_worktree_add")
            .set("LEADHAND_TEST_RUN_PROGRAM", &script);
        let r = drive_until_refused(&mut w);
        assert_eq!(r.code, 1, "{r}");
        let err = r.stderr_text();
        let first = err.lines().next().unwrap();
        let shown = common::realpath(link.parent().unwrap()).join(link.file_name().unwrap());
        assert!(
            first.starts_with(&format!(
                "error: {} is a symlink to {}",
                shown.display(),
                decoy.display()
            )),
            "{r}"
        );
        let fix = err.trim_end().lines().last().unwrap().to_string();
        assert!(fix.starts_with("git -C "), "{r}");
        assert!(fix.contains(" worktree remove --force --force "), "{r}");
        w.env
            .remove("LEADHAND_TEST_RUN_AT")
            .remove("LEADHAND_TEST_RUN_PROGRAM");
        let ran = std::process::Command::new("sh")
            .arg("-c")
            .arg(&fix)
            .output()
            .unwrap();
        assert!(ran.status.success(), "{fix}: {ran:?}");
        assert!(fs::symlink_metadata(&link).is_err());
        common::engine::drive_to_run(&mut w, |a| a["kind"] == "evidence");
        assert_eq!(w.events("base_worktree_ready").len(), 1);
    }

    #[test]
    fn test_evidence_reset_refuses_a_symlinked_worktrees_folder() {
        // While the final reviewer runs, <repo>/.worktrees is moved aside and replaced by a
        // symlink to a decoy folder, where the run's worktree is a symlink to its real place
        // and the base worktree's own name a symlink to the other worktree. Recording the
        // review's result is refused by the Git selection check, before the evidence reset.
        let mut w = gated(&[card(1)]);
        w.start();
        let (other, other_head) = other_worktree(&w);
        let target = other.clone();
        let swap = move |world: &FakeSupervisor, ws: &Path, _a: &Json| {
            let repo = &world.repo;
            let name = ws.file_name().unwrap();
            let moved = repo.join(".worktrees moved");
            fs::rename(repo.join(".worktrees"), &moved).expect("moving .worktrees aside");
            run_git(repo, &["worktree", "repair", path_str(&moved.join(name))]);
            let decoy = repo.join("decoy");
            fs::create_dir(&decoy).unwrap();
            symlink(&moved.join(name), &decoy.join(name));
            let mut base = name.to_os_string();
            base.push("--base");
            symlink(&target, &decoy.join(base));
            symlink(&decoy, &repo.join(".worktrees"));
        };
        w.script(None, "final_review", [tampering(swap)]);
        let r = drive_until_result_refused(&mut w);
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().starts_with("error: "), "{r}");
        assert_result_selection_refused(&w, &r, "run-final_review-1");
        assert_other_untouched!(other, other_head);
        assert!(!gate_names(&w).iter().any(|g| g == "evidence"));
        assert!(
            !w.events("dispatch_requested")
                .iter()
                .any(|e| e["dispatch_kind"] == "evidence")
        );
    }

    #[test]
    fn test_start_refuses_a_symlinked_worktree() {
        // The run's worktree goes to <repo>/.worktrees/<run directory name>, named
        // <date>-<deck slug> (the deck is "Demo deck"): a symlink there, to another worktree,
        // is refused. Named for yesterday, today and tomorrow, so neither the date turning
        // before `start` nor a binary that dates its runs in UTC misses it.
        let w = FakeSupervisor::new(&[card(1)]);
        let (other, other_head) = other_worktree(&w);
        fs::create_dir(w.repo.join(".worktrees")).unwrap();
        let today = today();
        for day in [add_days(&today, -1), today.clone(), add_days(&today, 1)] {
            symlink(
                &other,
                &w.repo.join(".worktrees").join(format!("{day}-demo-deck")),
            );
        }
        let listed = run_git(&w.repo, &["worktree", "list", "--porcelain"]);
        let r = w.cli(&os_args!["start", w.deck_path, "--repo", w.repo]);
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().starts_with("error: "), "{r}");
        assert!(r.stderr_text().contains("symlink"));
        assert_eq!(
            run_git(&w.repo, &["worktree", "list", "--porcelain"]),
            listed
        );
        assert_other_untouched!(other, other_head);
    }
}

// --------------------------------------------------------------------------
// L1: `record result --reply-file` reads only the dispatch's own reply file

/// A run whose first dispatch's worker has done its work, and a secret outside the run.
struct ReplyWorld {
    w: FakeSupervisor,
    a: Json,
    worker: String,
    secret: PathBuf,
}

impl ReplyWorld {
    #[track_caller]
    fn new() -> ReplyWorld {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        let a = w.next();
        let worker = w.launch(&a);
        w.perform(&a, &worker);
        let secret = w.tmp.join("id_secret");
        write_text(&secret, format!("{SECRET}\n"));
        ReplyWorld {
            w,
            a,
            worker,
            secret,
        }
    }

    #[track_caller]
    fn record(&self, path: &Path) -> Out {
        self.w.cli(&os_args![
            "record",
            run_dir(&self.w),
            "result",
            "--dispatch",
            text(&self.a["dispatch_id"]),
            "--worker",
            self.worker,
            "--reply-file",
            path
        ])
    }
}

/// No file under the run directory holds the secret.
macro_rules! assert_no_secret_in_the_run {
    ($w:expr) => {{
        let w: &FakeSupervisor = &$w;
        for f in walk(&run_dir(w)) {
            if f.is_file() {
                let data = fs::read(&f).unwrap_or_else(|e| panic!("reading {}: {e}", f.display()));
                assert!(
                    !String::from_utf8_lossy(&data).contains(SECRET),
                    "{}",
                    f.display()
                );
            }
        }
    }};
}

/// `r` was refused, no result was recorded, and the secret reached no file of the run.
macro_rules! assert_nothing_copied {
    ($w:expr, $r:expr) => {{
        let w: &FakeSupervisor = &$w;
        let r: Out = $r;
        assert_ne!(r.code, 0, "{r}");
        assert!(r.stderr_text().contains("refused"), "{r}");
        assert_empty!(w.events("result_recorded"));
        assert_no_secret_in_the_run!(w);
    }};
}

mod l1_reply_file {
    use super::*;

    #[test]
    fn test_another_path_is_refused() {
        let t = ReplyWorld::new();
        assert_nothing_copied!(t.w, t.record(&t.secret));
    }

    #[test]
    fn test_the_reply_file_as_a_symlink_is_refused() {
        let t = ReplyWorld::new();
        let link = os_path(&t.a["reply_file"]);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        match fs::remove_file(&link) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => panic!("removing {}: {e}", link.display()),
        }
        symlink(&t.secret, &link);
        assert_nothing_copied!(t.w, t.record(&link));
    }

    #[test]
    fn test_a_symlinked_scratch_folder_is_refused() {
        let t = ReplyWorld::new();
        let reply = os_path(&t.a["reply_file"]);
        let folder = reply.parent().unwrap().to_path_buf();
        let elsewhere = t.w.tmp.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        write_text(
            &elsewhere.join(reply.file_name().unwrap()),
            format!("Status: READY\n{SECRET}\n"),
        );
        for entry in fs::read_dir(&folder).unwrap() {
            let f = entry.unwrap().path();
            let dest = elsewhere.join(f.file_name().unwrap());
            if dest.exists() {
                fs::remove_file(&f).unwrap();
            } else {
                fs::rename(&f, &dest).unwrap();
            }
        }
        fs::remove_dir(&folder).unwrap();
        symlink(&elsewhere, &folder);
        assert_nothing_copied!(t.w, t.record(&reply));
    }

    #[test]
    fn test_a_report_behind_a_symlinked_scratch_folder_is_never_copied() {
        // Codex 4546946519: O_NOFOLLOW guards only the last component; the folder is walked
        // too.
        let t = ReplyWorld::new();
        let folder = os_path(&t.a["reply_file"]).parent().unwrap().to_path_buf();
        let elsewhere = t.w.tmp.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        write_text(
            &elsewhere.join("report.md"),
            format!("Status: READY\n{SECRET}\n"),
        );
        write_text(&elsewhere.join("brief.md"), format!("{SECRET}\n"));
        for entry in fs::read_dir(&folder).unwrap() {
            fs::remove_file(entry.unwrap().path()).unwrap();
        }
        fs::remove_dir(&folder).unwrap();
        symlink(&elsewhere, &folder);
        t.w.cli(&os_args![
            "record",
            run_dir(&t.w),
            "result",
            "--dispatch",
            text(&t.a["dispatch_id"]),
            "--worker",
            t.worker,
            "--reply",
            "Status: READY\n"
        ])
        .ok();
        let done = one(t.w.events("result_recorded"));
        let skipped = done
            .get("files_skipped")
            .filter(|v| truthy(v))
            .and_then(Json::as_array)
            .unwrap_or_default();
        assert!(
            skipped.iter().any(|note| text(note).contains("report")),
            "{done}"
        );
        assert_no_secret_in_the_run!(t.w);
    }
}

// --------------------------------------------------------------------------
// L2: a symlink planted at a later dispatch's scratch path

/// What the implementer plants where the review's scratch goes.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Plant {
    DispatchFolder,
    CardFolder,
    File,
}

/// L2 (Codex review round 1): an implementer plants a symlink at the next dispatch's scratch
/// path; the engine must not write the review brief, nor remove a report, through it. The
/// implementer's result is recorded; gives the world and the folder outside the run.
#[track_caller]
fn plant(which: Plant) -> (FakeSupervisor, PathBuf) {
    let mut w = FakeSupervisor::new(&[card(1)]);
    let outside = w.tmp.join("outside");
    fs::create_dir(&outside).unwrap();
    write_text(&outside.join("report.md"), "keep me\n");
    write_text(&outside.join("reply.txt"), "keep me too\n");
    let target = outside.clone();
    let tamper = move |_world: &FakeSupervisor, ws: &Path, _a: &Json| {
        let scratch = ws.join(".leadhand/1");
        match which {
            Plant::DispatchFolder => symlink(&target, &scratch.join("c1-a1-review-1")),
            Plant::CardFolder => {
                fs::rename(&scratch, ws.join(".leadhand/1-moved")).unwrap();
                symlink(&target, &scratch);
            }
            // A file where the dispatch folder should be.
            Plant::File => write_text(&scratch.join("c1-a1-review-1"), "not a folder\n"),
        }
    };
    w.script(1, "implement", [tampering(tamper)]);
    w.start();
    let a = w.next();
    assert_eq!(a["dispatch_id"], "c1-a1-implement-1");
    let worker = w.launch(&a);
    let reply = w.perform(&a, &worker).expect("the implementer's reply");
    // The reply inline, as the Python world recorded it: the card folder may be a symlink now.
    w.cli(&os_args![
        "record",
        run_dir(&w),
        "result",
        "--dispatch",
        text(&a["dispatch_id"]),
        "--worker",
        worker,
        "--reply",
        reply
    ])
    .ok();
    (w, outside)
}

/// `next` refuses, naming `path_part`, as long as the plant is there; nothing outside the run
/// was written or removed, and no review was requested.
macro_rules! assert_planted_refused {
    ($w:expr, $outside:expr, $path_part:expr) => {{
        let w: &FakeSupervisor = &$w;
        let outside: &Path = &$outside;
        let path_part: &str = $path_part;
        for _ in 0..2 {
            // The run waits: refused again until the operator acts.
            let r = w.cli(&os_args!["next", run_dir(w)]);
            assert_eq!(r.code, 1, "{r}");
            assert!(r.stderr_text().starts_with("error: "), "{r}");
            assert!(r.stderr_text().contains(path_part), "{r}");
        }
        let briefs: Vec<PathBuf> = walk(outside)
            .into_iter()
            .filter(|p| p.file_name().is_some_and(|n| n == "brief.md"))
            .collect();
        assert_empty!(briefs);
        assert_eq!(read_text(&outside.join("report.md")), "keep me\n");
        assert_eq!(read_text(&outside.join("reply.txt")), "keep me too\n");
        let reviews: Vec<Json> = w
            .events("dispatch_requested")
            .into_iter()
            .filter(|e| e["dispatch_kind"] == "review")
            .collect();
        assert_empty!(reviews);
    }};
}

mod l2_symlinked_scratch {
    use super::*;

    #[test]
    fn test_a_symlinked_dispatch_folder_is_refused() {
        // Covers bug class 5 (files workers can write).
        let (w, outside) = plant(Plant::DispatchFolder);
        assert_planted_refused!(w, outside, ".leadhand/1/c1-a1-review-1");
    }

    #[test]
    fn test_a_symlinked_card_folder_is_refused() {
        let (w, outside) = plant(Plant::CardFolder);
        assert_planted_refused!(w, outside, ".leadhand/1");
    }

    #[test]
    fn test_a_file_in_place_of_the_dispatch_folder_is_refused() {
        let (w, outside) = plant(Plant::File);
        assert_planted_refused!(w, outside, ".leadhand/1/c1-a1-review-1");
    }
}

// --------------------------------------------------------------------------
// L6: neither the CLI nor the plugin directory may live in the workspace

/// L6: workers can edit their workspace, so neither the CLI (which runs outside the sandbox)
/// nor the plugin the supervisor loads may live in it. The CLI's own path is the testing hook
/// LEADHAND_TEST_CLI's.
mod l6_tools_inside_the_workspace {
    use super::*;

    #[test]
    fn test_run_refuses_a_cli_inside_the_workspace() {
        let w = LaunchWorld::new();
        let cli = w.workspace.join("bin/leadhand");
        let r = w.run_with(
            &[],
            RunOpts {
                env: &[("LEADHAND_TEST_CLI", path_str(&cli))],
                ..RunOpts::default()
            },
        );
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().contains("inside the run's workspace"));
        assert_empty!(w.starts());
    }

    #[test]
    fn test_run_refuses_a_plugin_dir_inside_the_workspace() {
        let w = LaunchWorld::new();
        let r = w.run(&os_args!["--plugin-dir", w.workspace.join("plugin")]);
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().contains("inside the run's workspace"));
        assert_empty!(w.starts());
    }

    #[test]
    fn test_run_accepts_a_plugin_dir_outside_the_workspace() {
        let w = LaunchWorld::new();
        let r = w.run(&os_args!["--plugin-dir", w.elsewhere]);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(w.starts().len(), 1);
    }
}

// --------------------------------------------------------------------------
// M2: a filter driver in the repository's Git configuration still runs in leadhand's Git calls

mod m2_config_defined_commands {
    use super::*;

    #[test]
    fn test_a_repository_config_filter_driver_runs_in_leadhands_checkout() {
        // Covers limit M2 (config-defined commands): leadhand pins hooks, fsmonitor and
        // git-lfs, but a filter driver in the repository's own Git configuration (other than
        // git-lfs) still runs in its Git calls. Seen from the driver's own log: `start` checks
        // out the run's worktree, and the smudge command runs there.
        let mut w = FakeSupervisor::new(&[card(1)]);
        let log = w.tmp.join("filter log");
        let driver = w.tmp.join("probe filter");
        write_script(
            &driver,
            &format!(
                "#!/bin/sh\necho \"$1 $(pwd)\" >> \"{}\"\nexec cat\n",
                log.display()
            ),
        );
        commit(
            &w.repo,
            &[
                (".gitattributes", "*.dat filter=probe\n"),
                ("data.dat", "payload\n"),
            ],
            "a filtered file",
        );
        w.base = run_git(&w.repo, &["rev-parse", "HEAD"]);
        w.write_deck(&[card(1)]);
        for kind in ["smudge", "clean"] {
            run_git(
                &w.repo,
                &[
                    "config",
                    &format!("filter.probe.{kind}"),
                    &format!("'{}' {kind}", driver.display()),
                ],
            );
        }
        assert!(!log.exists());
        w.start();
        let ws = w.workspace();
        let want = format!("smudge {}", resolve(&ws).display());
        assert!(lines(&read_text(&log)).contains(&want), "{want}");
        assert_eq!(read_text(&ws.join("data.dat")), "payload\n");
    }
}

// --------------------------------------------------------------------------
// I6, I7 (R45): leadhand's Git calls run no hook or fsmonitor, and the runner commits no gitlink

const HOOKS: [&str; 4] = [
    "post-checkout",
    "pre-commit",
    "post-commit",
    "reference-transaction",
];

/// A script at `path` that logs that it ran, and where, to `marker`.
#[track_caller]
fn marker_script(path: &Path, marker: &Path) -> PathBuf {
    write_script(
        path,
        &format!(
            "#!/bin/sh\necho \"ran $0 in $(pwd)\" >> \"{}\"\n",
            marker.display()
        ),
    );
    path.to_path_buf()
}

/// Converted from Python's `test_git_safety`. The operator's repository has hooks that log to a
/// marker file (in its hooks folder, which the run's worktrees share) and an fsmonitor command
/// that logs to it too, both in its own configuration and in a dirty nested repository
/// committed as a gitlink, as in the Python test. A whole run (start, card cuts, a reviewer's
/// violation preserved and restored, the runner's commit of Codex's work, accepts, the
/// end-of-run gates with the evidence base worktree) must leave no mark. Nothing else runs Git
/// in the run: the Codex implementers leave their work for the runner to commit, and the
/// Claude reviewers run no Git. Whether the trap is armed is checked last, inside the same
/// test, with plain Git in the binary's environment.
mod git_safety {
    use super::*;

    #[test]
    fn test_leadhand_git_calls_run_no_fsmonitor_or_hook() {
        // Covers bug class 3 (user Git config) and R45.
        let mut w = codex_world(
            &[card(1), card(2)],
            Options {
                gates: true,
                ..Options::default()
            },
        );
        let marker = w.tmp.join("MARKER");
        let evil = marker_script(&w.tmp.join("evil.sh"), &marker);
        let quoted = format!("'{}'", evil.display()); // fsmonitor runs through the shell; the path has a space
        let sub = make_repo_named(&w.repo, "sub", "main");
        run_git(&sub, &["config", "core.fsmonitor", &quoted]);
        run_git(&w.repo, &["add", "sub"]);
        run_git(&w.repo, &["commit", "--quiet", "-m", "add the nested repo"]);
        run_git(&w.repo, &["config", "core.fsmonitor", &quoted]);
        let hooks = PathBuf::from(run_git(
            &w.repo,
            &["rev-parse", "--path-format=absolute", "--git-path", "hooks"],
        ));
        fs::create_dir_all(&hooks).unwrap();
        for name in HOOKS {
            marker_script(&hooks.join(name), &marker);
        }
        w.base = run_git(&w.repo, &["rev-parse", "HEAD"]);
        w.write_deck(&[card(1), card(2)]);
        match fs::remove_file(&marker) {
            // unlink(missing_ok=True): only a missing file is ignored
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => panic!("removing {}: {e}", marker.display()),
        }
        write(&sub, &[("README.md", "dirty\n")]); // a dirty nested repo is what triggers its fsmonitor

        let leave_a_change = |_world: &FakeSupervisor, ws: &Path, _a: &Json| {
            write(ws, &[("README.md", "a reviewer's edit\n")]);
        };

        w.start();
        w.script(1, "review", [tampering(leave_a_change)]);
        for n in [1, 2] {
            // Codex leaves its work for the runner to commit
            w.script(
                n,
                "implement",
                [Step {
                    commit: Some(false),
                    ..Step::default()
                }],
            );
        }
        assert_eq!(w.run().last().unwrap()["action"], "done");
        assert_json_eq!(field(&w.events("accepted"), "card"), jv("[1, 2]"));
        let found = one(w
            .events("violation")
            .into_iter()
            .filter(|e| e.get("stage").is_some_and(|v| v == "found"))
            .collect());
        assert_json_eq!(found["paths"], jv(r#"["README.md"]"#));
        assert_eq!(
            run_git(
                &w.repo,
                &["show", &format!("{}:README.md", text(&found["ref"]))]
            ),
            "a reviewer's edit"
        );
        let second = w.events("accepted")[1]["sha"].clone();
        assert_eq!(
            run_git(
                &w.repo,
                &[
                    "log",
                    "-1",
                    "--format=%(trailers:key=Leadhand-Dispatch,valueonly)",
                    text(&second)
                ]
            ),
            "c2-a1-implement-1"
        );
        assert!(gate_names(&w).iter().any(|g| g == "evidence"));
        let marks = if marker.exists() {
            read_text(&marker)
        } else {
            String::new()
        };
        assert!(!marker.exists(), "{marks}");
        // Control: plain Git in the binary's environment runs both.
        let env = env_without(&w.env, |k| k.starts_with("LEADHAND"));
        for args in [
            &["status", "--porcelain"][..],
            &["update-ref", "refs/control", "HEAD"][..],
        ] {
            let mut argv = vec![OsStr::new("git")];
            argv.extend(args.iter().map(OsStr::new));
            run_argv(&argv, &env, &w.repo, None, Duration::from_secs(60));
        }
        let ran = if marker.exists() {
            read_text(&marker)
        } else {
            String::new()
        };
        assert!(ran.contains("evil.sh"), "{ran}");
        assert!(ran.contains("reference-transaction"), "{ran}");
    }

    #[test]
    fn test_runner_never_commits_a_gitlink() {
        // The Codex worker moves a tracked nested repository, makes a new one and edits a
        // file; each nested repository is a folder whose .git file points at a repository
        // outside the workspace, as a submodule's does. The runner commits the file, and
        // neither gitlink.
        let codex_card = || {
            card_with(
                1,
                CardOpts {
                    route: Some(CODEX_CARD),
                    ..CardOpts::default()
                },
            )
        };
        let mut w = codex_world(&[codex_card()], Options::default());
        let tracked = make_repo_named(&w.tmp, "tracked nested", "main");
        let old = run_git(&tracked, &["rev-parse", "HEAD"]);
        run_git(
            &w.repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{old},src/tracked sub"),
            ],
        );
        run_git(&w.repo, &["commit", "--quiet", "-m", "a submodule pointer"]);
        w.base = run_git(&w.repo, &["rev-parse", "HEAD"]);
        w.write_deck(&[codex_card()]);
        commit(&tracked, &[("README.md", "moved\n")], "moved");
        let fresh = make_repo_named(&w.tmp, "new nested", "main");
        w.start();
        let tracked_git = format!(
            "gitdir: {}\n",
            run_git(&tracked, &["rev-parse", "--absolute-git-dir"])
        );
        let fresh_git = format!(
            "gitdir: {}\n",
            run_git(&fresh, &["rev-parse", "--absolute-git-dir"])
        );
        w.script(
            1,
            "implement",
            [Step {
                commit: Some(false),
                ..files(&[
                    ("src/tracked sub/.git", &tracked_git),
                    ("src/tracked sub/README.md", "moved\n"),
                    ("src/new sub/.git", &fresh_git),
                    ("src/new sub/README.md", "hello\n"),
                    ("src/widget.py", "W = 1\n"),
                ])
            }],
        );
        assert_eq!(w.run().last().unwrap()["action"], "done");
        let accepted = one(w.events("accepted"));
        let tip = text(&accepted["sha"]).to_string();
        let tree = run_git(&w.repo, &["ls-tree", "-r", &tip]);
        assert!(!tree.contains("new sub"), "{tree}");
        assert!(tree.contains("src/widget.py"), "{tree}");
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}:src/tracked sub")]),
            old
        );
        let result = read_json(&run_dir(&w).join("workers/c1-a1-implement-1/result.json"));
        assert_eq!(result["committed"], tip.as_str());
        assert_json_eq!(
            result
                .get("gitlinks_skipped")
                .cloned()
                .unwrap_or(Json::Null),
            jv(r#"["src/tracked sub"]"#)
        );
    }

    #[test]
    fn test_a_claude_handback_commits_no_gitlink_and_names_those_it_left_out() {
        // The runner's test above, for a Claude worker: leadhand's commit at its handback
        // takes the file and neither gitlink, and its result names the gitlink it left out,
        // as the runner's does (R45).
        let mut w = FakeSupervisor::new(&[card(1)]);
        let tracked = make_repo_named(&w.tmp, "tracked nested", "main");
        let old = run_git(&tracked, &["rev-parse", "HEAD"]);
        run_git(
            &w.repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{old},src/tracked sub"),
            ],
        );
        run_git(&w.repo, &["commit", "--quiet", "-m", "a submodule pointer"]);
        w.base = run_git(&w.repo, &["rev-parse", "HEAD"]);
        w.write_deck(&[card(1)]);
        commit(&tracked, &[("README.md", "moved\n")], "moved");
        let fresh = make_repo_named(&w.tmp, "new nested", "main");
        w.start();
        let tracked_git = format!(
            "gitdir: {}\n",
            run_git(&tracked, &["rev-parse", "--absolute-git-dir"])
        );
        let fresh_git = format!(
            "gitdir: {}\n",
            run_git(&fresh, &["rev-parse", "--absolute-git-dir"])
        );
        w.script(
            1,
            "implement",
            [files(&[
                ("src/tracked sub/.git", &tracked_git),
                ("src/tracked sub/README.md", "moved\n"),
                ("src/new sub/.git", &fresh_git),
                ("src/new sub/README.md", "hello\n"),
                ("src/widget.py", "W = 1\n"),
            ])],
        );
        let a = w.next();
        w.act(&a);
        let event = one(w.events("result_recorded"));
        let tip = w.branch_tip(crate::common::engine::CARD1);
        assert_eq!(event["committed"], tip.as_str(), "{event}");
        let tree = run_git(&w.repo, &["ls-tree", "-r", &tip]);
        assert!(!tree.contains("new sub"), "{tree}");
        assert!(tree.contains("src/widget.py"), "{tree}");
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}:src/tracked sub")]),
            old
        );
        assert_json_eq!(
            event.get("gitlinks_skipped").cloned().unwrap_or(Json::Null),
            jv(r#"["src/tracked sub"]"#),
            "{event}"
        );
    }
}

// --------------------------------------------------------------------------
// E2, D19 at a Claude worker's handback: a dispatch not every process of whose worker is
// accounted for is blocked by its ID, its checkout left byte for byte as the worker left it,
// nothing staged or committed by leadhand; in either mode. Review focus 1 (a census record
// that can't be read, or that is missing for a call the transcript shows, is a lost record)
// and 2 (a transcript that is missing, cut short or names a call twice) through the binary,
// and an error making the accounting (constraint 8). The census is written here as the hooks
// will write it; no hook writes it yet.
//
// An unguarded run has no mechanism by rule (the owner's ruling of 2026-12-12): its handback
// stops what the census attributes and commits, and every other gap blocks it as before. A
// guarded launch on macOS whose mechanism is missing blocks.

mod e2_unaccounted_handback {
    use super::*;
    use crate::common::engine::{CARD1, requested, result, status_lines};
    use crate::common::launch_world::snapshot;
    use crate::common::pick;
    use crate::common::rundir::append_event;
    use crate::common::supervisor::GUARDED_LAUNCH;

    /// Card 1's implement handed back but not recorded: its worker has written its file,
    /// staged a new one and edited a tracked one, in a run guarded or not. An unguarded run's
    /// launch is recorded as one with no mechanism by rule, with no stand-in for one.
    struct HandedBack {
        w: FakeSupervisor,
        a: Json,
        did: String,
        worker: String,
        reply: String,
    }

    #[track_caller]
    fn handed_back(guarded: bool) -> HandedBack {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let run_dir = w.start();
        if guarded {
            w.guarded();
        } else {
            let run_id = w.meta()["run_id"].clone();
            append_event(
                &run_dir,
                "launched",
                [
                    ("run_id", run_id),
                    ("launch", Json::from(GUARDED_LAUNCH)),
                    ("guard", Json::from("off")),
                    ("passed", Json::from(&["guard_not_built"][..])),
                ],
            );
        }
        w.script(
            1,
            "implement",
            [Step {
                tamper: Some(Box::new(|_w: &FakeSupervisor, ws: &Path, _a: &Json| {
                    write(
                        ws,
                        &[
                            ("src/card1/staged.txt", "staged by the worker\n"),
                            ("README.md", "edited by the worker\n"),
                        ],
                    );
                    run_git(ws, &["add", "--", "src/card1/staged.txt"]);
                })),
                ..Step::default()
            }],
        );
        let a = w.next();
        let did = text(&a["dispatch_id"]).to_string();
        let worker = w.launch(&a);
        let reply = w.perform(&a, &worker).expect("a reply");
        HandedBack {
            w,
            a,
            did,
            worker,
            reply,
        }
    }

    /// What a blocked handback must leave as it found it: every path under the workspace
    /// with its mtime and bytes (but the scratch folder, which the record reads from), the
    /// index's entries, what is staged against HEAD, the status, HEAD, and every ref.
    #[track_caller]
    pub(super) fn checkout(w: &FakeSupervisor) -> (Vec<(PathBuf, String)>, Vec<String>) {
        let ws = w.workspace();
        let files = snapshot(&ws)
            .into_iter()
            .filter(|(p, _)| !p.starts_with(".leadhand"))
            .map(|(p, e)| (p, format!("{e:?}")))
            .collect();
        let git = [
            &["ls-files", "--stage"][..],
            &["diff", "--cached", "--name-status", "HEAD"][..],
            &["status", "--porcelain=v2", "--untracked-files=all"][..],
            &["symbolic-ref", "HEAD"][..],
            &["for-each-ref", "--format=%(refname) %(objectname)"][..],
        ]
        .iter()
        .map(|args| run_git(&ws, args))
        .collect();
        (files, git)
    }

    /// Records `h`'s result and asserts it is blocked with nothing changed: BLOCKED
    /// (environment) from the accounting, its `commit_error` naming each of `named`, nothing
    /// committed, the checkout as found; and the run ends blocked naming the dispatch, the
    /// checkout still as found. Gives the result event.
    #[track_caller]
    fn assert_blocked(h: &HandedBack, named: &[&str]) -> Json {
        let w = &h.w;
        let start_tip = text(&requested(w, &h.did)["start_tip"]).to_string();
        let before = checkout(w);
        let event = result(w, &h.a, &h.worker, &h.reply, &[]);
        assert_eq!(checkout(w), before);
        assert_json_eq!(
            pick(&event, &["status", "blocked_by", "source"]),
            jv(r#"["BLOCKED", "environment", "unaccounted"]"#),
            "{event}"
        );
        assert!(!event.get("committed").is_some_and(truthy), "{event}");
        let why = text(&event["commit_error"]).to_string();
        assert!(
            why.starts_with(
                "leadhand could not account for every process its worker could have left \
                 writing: "
            ) && why.ends_with("; nothing was staged or committed"),
            "{why}"
        );
        for name in named {
            assert!(why.contains(name), "{name:?} in {why}");
        }
        assert_eq!(w.branch_tip(CARD1), start_tip);
        assert_eq!(
            run_git(&w.workspace(), &["diff", "--cached", "--name-only"]),
            "src/card1/staged.txt"
        );
        let done = w.next();
        assert_json_eq!(
            pick(&done, &["action", "outcome", "qualifier"]),
            jv(r#"["done", "blocked", "environment"]"#),
            "{done}"
        );
        let blocked = format!(
            "dispatch {} is blocked: {why}; it stays blocked until the operator acknowledges it",
            h.did
        );
        let reasons = common::strs(&done["reasons"]);
        assert!(reasons.contains(&blocked), "{reasons:?}");
        let status = status_lines(w);
        assert!(status.iter().any(|l| l.contains(&blocked)), "{status:?}");
        assert_eq!(checkout(w), before);
        event
    }

    #[test]
    fn test_an_unguarded_run_with_no_mechanism_commits_the_handbacks_eligible_edits() {
        let h = handed_back(false);
        assert_committed(&h);
    }

    /// Records `h`'s result and asserts it is READY with one leadhand commit of the worker's
    /// eligible edits on top of the dispatch's start tip, with its trailer, and the checkout
    /// clean.
    #[track_caller]
    fn assert_committed(h: &HandedBack) {
        let w = &h.w;
        let start_tip = text(&requested(w, &h.did)["start_tip"]).to_string();
        let event = result(w, &h.a, &h.worker, &h.reply, &[]);
        assert_eq!(event["status"], "READY", "{event}");
        assert!(!event.get("commit_error").is_some_and(truthy), "{event}");
        let tip = w.branch_tip(CARD1);
        assert_eq!(event["committed"], tip.as_str(), "{event}");
        assert_eq!(event["tip"], tip.as_str(), "{event}");
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^")]),
            start_tip
        );
        let body = run_git(&w.repo, &["log", "-1", "--format=%B", &tip]);
        let trailer = format!("Leadhand-Dispatch: {}", h.did);
        assert!(lines(&body).contains(&trailer), "{body}");
        let mut changed = lines(&run_git(
            &w.repo,
            &["show", "--name-only", "--format=", "--no-renames", &tip],
        ));
        changed.sort();
        let mut want = vec![
            "README.md".to_string(),
            w.default_file(&h.a),
            "src/card1/staged.txt".to_string(),
        ];
        want.sort();
        assert_eq!(changed, want);
        let ws = w.workspace();
        assert_eq!(run_git(&ws, &["status", "--porcelain"]), "");
    }

    /// A guarded launch on macOS has the sandbox's profile, which holds nothing until the
    /// launch records its folders: the mechanism is promised there and missing, and the
    /// handback is blocked. (On Linux a guarded launch has none by rule, as an unguarded one.)
    #[cfg(target_os = "macos")]
    #[test]
    fn test_a_guarded_launch_with_no_folders_recorded_blocks_the_handback() {
        let mut h = handed_back(true);
        h.w.env.remove("LEADHAND_TEST_COVERAGE");
        assert_blocked(
            &h,
            &[
                "no coverage mechanism holds the worker's processes: the launch's sandbox \
               folders are not recorded",
            ],
        );
    }

    /// A census line of `h`'s worker's call `id`, numbered `seq`: `event` as the hook records
    /// it, with `procs` its live processes.
    fn census_line(h: &HandedBack, seq: i64, id: &str, event: Json, procs: &[Json]) -> String {
        let line = Json::object([
            ("seq", Json::from(seq)),
            ("at", Json::from(1.0)),
            ("launch", Json::from(GUARDED_LAUNCH)),
            ("agent_id", Json::from(h.worker.as_str())),
            ("tool_use_id", Json::from(id)),
            ("tool", Json::from("Bash")),
            ("event", event),
            ("procs", Json::Arr(procs.to_vec())),
        ]);
        format!("{}\n", json::dumps(&line))
    }

    /// The census records a process of a call's that the stop must never signal (this test's
    /// own, an ancestor of the command making the handback): it is alive afterwards, and the
    /// handback of an unguarded run is blocked naming it.
    #[test]
    fn test_an_unguarded_handback_with_a_recorded_process_still_alive_blocks_naming_it() {
        let h = handed_back(false);
        append_to_transcript(
            &h,
            &format!("{}{}", bash_call("toolu_alive"), bash_result("toolu_alive")),
        );
        let pid = i32::try_from(std::process::id()).unwrap();
        let start = common::start_time(pid).expect("this process's start");
        let me = Json::object([
            ("pid", Json::from(pid)),
            ("start", Json::from(start.as_str())),
            ("ppid", Json::from(1)),
            ("pgid", Json::from(pid)),
            ("sid", Json::from(pid)),
        ]);
        let census = run_dir(&h.w).join("guard").join("census.jsonl");
        fs::create_dir_all(census.parent().unwrap()).unwrap();
        let started = jv(r#"{"kind": "start"}"#);
        let ended = jv(r#"{"kind": "ended", "outcome": {"kind": "succeeded"}}"#);
        let text = census_line(&h, 1, "toolu_alive", started, &[])
            + &census_line(&h, 2, "toolu_alive", ended, &[me]);
        fs::write(&census, text).unwrap();
        let alive =
            format!("a process of the worker's is still alive: pid {pid} (started {start})");
        assert_blocked(&h, &[&alive]);
    }

    /// Appends `text` to the worker's transcript.
    fn append_to_transcript(h: &HandedBack, text: &str) -> PathBuf {
        let path = h.w.subagent_transcript(&h.worker);
        let mut held = fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        held.extend_from_slice(text.as_bytes());
        fs::write(&path, held).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        path
    }

    /// An assistant line of the transcript with a Bash call `id`.
    pub(super) fn bash_call(id: &str) -> String {
        format!(
            "{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":\
             [{{\"type\":\"tool_use\",\"id\":\"{id}\",\"name\":\"Bash\",\
             \"input\":{{\"command\":\"make\"}}}}]}}}}\n"
        )
    }

    /// The user line of the transcript with call `id`'s result.
    pub(super) fn bash_result(id: &str) -> String {
        format!(
            "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\
             [{{\"type\":\"tool_result\",\"tool_use_id\":\"{id}\",\"content\":\"done\"}}]}}}}\n"
        )
    }

    // Review focus 2.

    #[test]
    fn test_a_missing_transcript_blocks_the_handback_naming_it() {
        let h = handed_back(false);
        fs::remove_file(h.w.subagent_transcript(&h.worker)).unwrap();
        let missing = format!("no transcript of worker {} (dispatch {})", h.worker, h.did);
        assert_blocked(&h, &["the worker's transcript can't be read", &missing]);
    }

    #[test]
    fn test_a_transcript_cut_short_blocks_the_handback_naming_it() {
        let h = handed_back(false);
        let path = append_to_transcript(&h, "{\"type\":\"assistant\",\"message\":{\"con");
        assert_blocked(
            &h,
            &[
                "the worker's transcript can't be read",
                path_str(&path),
                "its last line is cut short",
            ],
        );
    }

    #[test]
    fn test_a_transcript_naming_a_call_twice_blocks_the_handback_naming_it() {
        let h = handed_back(false);
        let path = append_to_transcript(
            &h,
            &format!(
                "{}{}{}",
                bash_call("toolu_twice"),
                bash_result("toolu_twice"),
                bash_call("toolu_twice")
            ),
        );
        assert_blocked(
            &h,
            &[
                "the worker's transcript can't be read",
                path_str(&path),
                "names the tool call toolu_twice again",
            ],
        );
    }

    // Review focus 1.

    /// A mechanism needs the census's record of every call that ran, which a guarded run's
    /// hook keeps.
    #[test]
    fn test_a_call_the_census_has_no_record_of_blocks_a_guarded_handback() {
        let h = handed_back(true);
        append_to_transcript(
            &h,
            &format!("{}{}", bash_call("toolu_lost"), bash_result("toolu_lost")),
        );
        assert_blocked(
            &h,
            &["the census lost the record of the worker's call toolu_lost"],
        );
    }

    /// A refusal doesn't void the attempt (spec 1.3, C11): the call didn't happen, so there
    /// is nothing to undo. A worker's call the guard refused is in its transcript with the
    /// hook's error, on the census as refused, and in `denials.jsonl`: its dispatch still
    /// records its result, the worker's work committed, nothing voided, and `status` counts
    /// the refusal under attention.
    #[test]
    fn test_a_call_the_guard_refused_voids_nothing_and_its_dispatch_records_its_result() {
        let h = handed_back(true);
        let refused = "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\
                       [{\"type\":\"tool_result\",\"tool_use_id\":\"toolu_refused\",\
                       \"is_error\":true,\"content\":\"PreToolUse:Bash hook error: refused \
                       (worker.bash.publish): git push publishes work\"}]}}\n";
        append_to_transcript(&h, &format!("{}{refused}", bash_call("toolu_refused")));
        let guard = run_dir(&h.w).join("guard");
        fs::create_dir_all(&guard).unwrap();
        let census = guard.join("census.jsonl");
        let held = fs::read_to_string(&census).unwrap_or_default();
        let seq = held.lines().count() as i64 + 1;
        let line = census_line(&h, seq, "toolu_refused", jv(r#"{"kind": "refused"}"#), &[]);
        fs::write(&census, held + &line).unwrap();
        let denial = Json::object([
            ("at", Json::from(1.0)),
            ("who", Json::from("worker")),
            ("agent_type", Json::from("leadhand:implementer")),
            ("agent_id", Json::from(h.worker.as_str())),
            ("tool", Json::from("Bash")),
            ("rule", Json::from("worker.bash.publish")),
            ("reason", Json::from("git push publishes work")),
            ("input", Json::from("{\"command\":\"git push\"}")),
        ]);
        fs::write(
            guard.join("denials.jsonl"),
            format!("{}\n", json::dumps(&denial)),
        )
        .unwrap();
        assert_committed(&h);
        // The index the worker staged is undone and kept (G5), which voids nothing; nothing
        // else is recorded against the attempt.
        let violations = h.w.events("violation");
        assert!(
            violations.iter().all(|v| v["by"] == "kept"),
            "{violations:?}"
        );
        let counted = "The run guard refused 1 call; guard/denials.jsonl has each, by rule: \
                       worker.bash.publish 1";
        let status = status_lines(&h.w);
        assert!(status.iter().any(|l| l == counted), "{status:?}");
    }

    /// An unguarded launch carries no hook, so it keeps no census: a call that returned is
    /// owed no record, and the handback is committed.
    #[test]
    fn test_a_call_that_returned_with_no_census_record_is_committed_in_an_unguarded_run() {
        let h = handed_back(false);
        append_to_transcript(
            &h,
            &format!("{}{}", bash_call("toolu_lost"), bash_result("toolu_lost")),
        );
        assert_committed(&h);
    }

    /// A call with no result may still be running, and nothing names its processes: an
    /// unguarded run's handback is blocked too.
    #[test]
    fn test_a_call_with_no_result_blocks_an_unguarded_handback() {
        let h = handed_back(false);
        append_to_transcript(&h, &bash_call("toolu_running"));
        assert_blocked(
            &h,
            &[
                "the worker's call toolu_running has no result in its transcript, so it may \
                 still run",
            ],
        );
    }

    /// Writes a census whose first line can't be read.
    fn tear_census(h: &HandedBack) {
        let census = run_dir(&h.w).join("guard").join("census.jsonl");
        fs::create_dir_all(census.parent().unwrap()).unwrap();
        fs::write(&census, "{\"seq\": 1, \"tool_use_id\": \n").unwrap();
    }

    /// Anything unreadable blocks, in an unguarded run as in a guarded one.
    #[test]
    fn test_a_census_line_that_cant_be_read_blocks_the_handback() {
        let h = handed_back(false);
        tear_census(&h);
        assert_blocked(&h, &["the census's line 1 can't be read: a record is lost"]);
    }

    /// A worker's edit hidden behind an index flag (README.md, edited and marked
    /// assume-unchanged), its handback blocked: the run's ending puts nothing back in the
    /// checkout, and records no `unattributed` violation for it.
    #[test]
    fn test_the_runs_ending_leaves_a_blocked_handbacks_hidden_edit_as_found() {
        let h = handed_back(false);
        let ws = h.w.workspace();
        run_git(&ws, &["update-index", "--assume-unchanged", "README.md"]);
        tear_census(&h);
        assert_blocked(&h, &["the census's line 1 can't be read: a record is lost"]);
        assert_eq!(
            fs::read_to_string(ws.join("README.md")).unwrap(),
            "edited by the worker\n"
        );
        let unattributed: Vec<Json> =
            h.w.events("violation")
                .into_iter()
                .filter(|v| v["by"] == "unattributed")
                .collect();
        assert!(unattributed.is_empty(), "{unattributed:?}");
    }

    // Constraint 8: an error making the accounting blocks as a gap does.

    #[test]
    fn test_an_error_making_the_accounting_blocks_the_handback_naming_it() {
        let h = handed_back(false);
        let census = run_dir(&h.w).join("guard").join("census.jsonl");
        fs::create_dir_all(&census).unwrap(); // a folder: it can't be read
        assert_blocked(&h, &["the accounting failed: ", path_str(&census)]);
    }

    // A clear process scan and a transcript that hasn't caught up say nothing about
    // a shell still to start, or a write inside Claude Code itself.
    mod admissions {
        use super::*;
        use serde_json::{Value, json};

        fn start(agent: &str, tool: &str, id: &str) -> Value {
            let role = if agent.is_empty() {
                "leadhand:supervisor"
            } else {
                "leadhand:implementer"
            };
            json!({
                "at": 1.0, "launch": GUARDED_LAUNCH, "agent_id": agent,
                "caller": {"session_id": "session", "agent_type": role},
                "tool": tool, "tool_use_id": id, "event": {"kind": "start"}, "procs": []
            })
        }

        fn census(h: &HandedBack, lines: impl IntoIterator<Item = Value>) {
            let path = run_dir(&h.w).join("guard/census.jsonl");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut text = String::new();
            for (i, mut line) in lines.into_iter().enumerate() {
                line["seq"] = json!(i + 1);
                text.push_str(&format!("{line}\n"));
            }
            fs::write(path, text).unwrap();
        }

        #[test]
        fn a_stopped_worker_can_still_have_a_shell_waiting_to_start() {
            let h = handed_back(true);
            census(&h, [start(&h.worker, "Bash", "toolu_shell")]);
            let before = checkout(&h.w);
            let event = result(&h.w, &h.a, &h.worker, "", &os_args!["--stopped"]);
            assert_eq!(event["source"], "unaccounted", "{event}");
            assert!(
                text(&event["commit_error"]).contains("toolu_shell"),
                "{event}"
            );
            assert!(!event.get("committed").is_some_and(truthy), "{event}");
            assert_eq!(checkout(&h.w), before);
        }

        #[test]
        fn a_native_writer_in_the_launch_blocks_even_without_a_process() {
            for (agent, tool) in [
                (Some("another"), "Edit"),
                (Some(""), "Write"),
                (None, "Write"),
            ] {
                let h = handed_back(true);
                census(&h, [start(agent.unwrap_or(&h.worker), tool, "toolu_write")]);
                assert_blocked(&h, &["toolu_write", tool]);
            }
        }

        #[test]
        fn a_writer_cannot_borrow_an_end_or_a_guard_refusal() {
            let h = handed_back(true);
            let call = start(&h.worker, "Edit", "toolu_edit");
            let mut end = call.clone();
            end["event"] = json!({"kind": "ended", "outcome": {"kind": "succeeded"}});
            let mut other = end.clone();
            other["caller"]["session_id"] = json!("another");
            let mut previous = end.clone();
            previous["launch"] = json!("a".repeat(32));
            let mut refused = call.clone();
            refused["event"] = json!({"kind": "refused"});
            census(&h, [end, call, other, previous, refused]);
            assert_blocked(&h, &["toolu_edit"]);
        }

        #[test]
        fn a_duplicate_start_or_a_missing_caller_blocks_the_handback() {
            for duplicate in [true, false] {
                let h = handed_back(true);
                let mut call = start(&h.worker, "Bash", "toolu_bad");
                if !duplicate {
                    call["caller"] = Value::Null;
                }
                let mut lines = vec![call.clone()];
                if duplicate {
                    lines.push(call.clone());
                }
                call["event"] = json!({"kind":"permission_denied"});
                lines.push(call);
                census(&h, lines);
                assert_blocked(&h, &["census"]);
            }
        }

        #[test]
        fn closed_writers_read_only_calls_and_other_launches_do_not_block() {
            let h = handed_back(true);
            let shell = start(&h.worker, "Bash", "shell");
            let mut done = shell.clone();
            done["event"] = json!({"kind": "ended", "outcome": {"kind": "succeeded"}});
            let reply = start("", "Write", "reply");
            let mut denied = reply.clone();
            denied["event"] = json!({"kind": "permission_denied"});
            let mut old = start(&h.worker, "Write", "old");
            old["launch"] = json!("b".repeat(32));
            let read = start(&h.worker, "Read", "read");
            let handback = start(&h.worker, "SubagentHandback", "handback");
            census(&h, [old, shell, done, reply, denied, read, handback]);
            assert_committed(&h);
        }

        #[test]
        fn an_open_admission_is_no_live_writer_after_the_session_dies() {
            let mut h = handed_back(true);
            census(&h, [start(&h.worker, "Edit", "toolu_dead")]);
            common::recovery::resume_guarded(&mut h.w);
            assert_eq!(h.w.next()["kind"], "review");
            let event = one(h.w.events("result_recorded"));
            assert_eq!(
                event["committed"],
                h.w.branch_tip(CARD1).as_str(),
                "{event}"
            );
        }

        #[test]
        fn an_unguarded_handback_does_not_take_the_census_as_an_admission() {
            let h = handed_back(false);
            census(&h, [start(&h.worker, "Bash", "toolu_untrusted")]);
            assert_committed(&h);
        }

        // Hold the crash counter to stop record just short of publishing the
        // result. A hook must still be unable to admit a reply Write here.
        #[test]
        fn the_admission_lock_is_held_until_the_guarded_result_is_recorded() {
            let h = handed_back(true);
            let point = "after_charge_before_attempt";
            let counter = h.w.tmp.join("counter");
            let log = h.w.tmp.join("crash log");
            let pause = common::hold_lock(&counter);
            let lock = h.w.paths().state_lock;
            let env = vec![
                ("LEADHAND_CRASH_LOG".into(), log.clone().into_os_string()),
                ("LEADHAND_CRASH_COUNTER".into(), counter.into_os_string()),
                ("LEADHAND_CRASH_SKIP".into(), "1".into()),
            ];
            let check = std::thread::spawn(move || {
                wait_for_with(point, WAIT, None, || {
                    fs::read_to_string(&log)
                        .ok()?
                        .lines()
                        .any(|s| s == point)
                        .then_some(())
                });
                let free = common::lockable(&lock);
                drop(pause);
                free
            });
            let out = h.w.cli_with(
                &os_args![
                    "record",
                    run_dir(&h.w),
                    "result",
                    "--dispatch",
                    &h.did,
                    "--worker",
                    &h.worker
                ],
                common::supervisor::CliOpts {
                    crash: Some(point),
                    env,
                    ..Default::default()
                },
            );
            assert_eq!(out.ok().json()["dispatch_id"], h.did.as_str());
            assert!(!check.join().unwrap(), "a hook could still admit a writer");
        }
    }
}

// --------------------------------------------------------------------------
// G5 in an unguarded run: a Claude worker that can still use Git itself. What it committed on
// top of its dispatch's start tip, on its branch, and what it staged, is kept on a
// `violations/kept-<n>` ref and undone, its files left as they are, then committed by
// leadhand; what can't be undone safely voids the attempt, the run's own state put back from
// the saved commits.

mod g5_worker_git_changes {
    use super::*;
    use crate::common::engine::{CARD1, found, found_by, requested, run_id};
    use crate::common::git::{current_branch, git_ok};
    use crate::common::pick;
    use crate::common::supervisor::NO_HOOKS;

    /// Card 1's implement, its worker doing `tamper` after writing its file, its result
    /// recorded: the world, the dispatch's ID, the tip it started from and the result.
    #[track_caller]
    fn handed_back(
        tamper: impl Fn(&FakeSupervisor, &Path, &Json) + 'static,
    ) -> (FakeSupervisor, String, String, Json) {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.script(
            1,
            "implement",
            [Step {
                tamper: Some(Box::new(tamper)),
                ..Step::default()
            }],
        );
        let a = w.next();
        let did = text(&a["dispatch_id"]).to_string();
        let start_tip = text(&requested(&w, &did)["start_tip"]).to_string();
        w.act(&a);
        let event = one(w
            .events("result_recorded")
            .into_iter()
            .filter(|e| e["dispatch_id"] == did.as_str())
            .collect::<Vec<Json>>());
        (w, did, start_tip, event)
    }

    /// Commits what is staged in `ws`, as a worker would.
    fn worker_commit(ws: &Path, message: &str) {
        let mut args: Vec<&str> = NO_HOOKS.to_vec();
        args.extend(["commit", "--quiet", "--allow-empty", "-m", message]);
        run_git(ws, &args);
    }

    /// Asserts leadhand's one commit after `start_tip` on card 1's branch, recorded by
    /// `event`, changing exactly `files`, with the workspace clean after it.
    #[track_caller]
    fn assert_committed(
        w: &FakeSupervisor,
        did: &str,
        start_tip: &str,
        event: &Json,
        files: &[&str],
    ) {
        let made = lines(&run_git(
            &w.repo,
            &["rev-list", &format!("{start_tip}..refs/heads/{CARD1}")],
        ));
        assert_eq!(made.len(), 1, "{made:?}");
        assert_eq!(event["committed"], made[0].as_str(), "{event}");
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{}^", made[0])]),
            start_tip
        );
        let body = run_git(&w.repo, &["log", "-1", "--format=%B", &made[0]]);
        assert!(
            lines(&body).contains(&format!("Leadhand-Dispatch: {did}")),
            "{body}"
        );
        let mut changed = lines(&run_git(
            &w.repo,
            &["show", "--name-only", "--format=", "--no-renames", &made[0]],
        ));
        changed.sort();
        assert_eq!(changed, files);
        assert_eq!(run_git(&w.workspace(), &["status", "--porcelain"]), "");
    }

    /// The `kept` record of `did`'s worker's own changes, found then restored: the found one.
    #[track_caller]
    fn kept(w: &FakeSupervisor, did: &str) -> Json {
        let kept = one(found_by(w, "kept"));
        assert_eq!(kept["dispatch_id"], did, "{kept}");
        let restored: Vec<Json> = w
            .events("violation")
            .into_iter()
            .filter(|e| e["by"] == "kept" && e["stage"] == "restored")
            .collect();
        let restored = one(restored);
        assert_eq!(restored["ref"], kept["ref"], "{restored}");
        assert_eq!(
            text(&kept["ref"]),
            format!("refs/leadhand/{}/violations/kept-1", run_id(w))
        );
        assert!(found(w).is_empty(), "nothing voids");
        kept
    }

    #[test]
    fn test_commits_on_top_of_the_tip_are_kept_and_undone_then_committed_by_leadhand() {
        let (w, did, start_tip, event) = handed_back(|_w, ws, a| {
            let did = text(&a["dispatch_id"]);
            run_git(ws, &["add", "--", &format!("src/card1/{did}.txt")]);
            worker_commit(ws, "the worker's own commit");
            write(ws, &[("src/card1/after.txt", "after its commit\n")]);
        });
        let v = kept(&w, &did);
        assert_json_eq!(
            pick(&v, &["head_moved", "index_dirty"]),
            jv("[true, false]"),
            "{v}"
        );
        let saved = text(&v["ref"]);
        let history = run_git(&w.repo, &["log", "--format=%s", saved]);
        assert!(
            lines(&history).contains(&"the worker's own commit".to_string()),
            "{history}"
        );
        let file = format!("src/card1/{did}.txt");
        let mut files = vec![file.as_str(), "src/card1/after.txt"];
        files.sort();
        assert_committed(&w, &did, &start_tip, &event, &files);
        assert_eq!(w.next()["kind"], "review");
    }

    #[test]
    fn test_a_staged_index_is_reset_with_the_files_untouched_then_committed() {
        let (w, did, start_tip, event) = handed_back(|_w, ws, a| {
            let did = text(&a["dispatch_id"]);
            run_git(ws, &["add", "--", &format!("src/card1/{did}.txt")]);
        });
        let v = kept(&w, &did);
        assert_json_eq!(
            pick(&v, &["head_moved", "index_dirty"]),
            jv("[false, true]"),
            "{v}"
        );
        let file = format!("src/card1/{did}.txt");
        run_git(
            &w.repo,
            &["cat-file", "-e", &format!("{}:{file}", text(&v["ref"]))],
        );
        assert_eq!(read_text(&w.workspace().join(&file)), format!("{did}\n"));
        assert_committed(&w, &did, &start_tip, &event, &[file.as_str()]);
        assert_eq!(w.next()["kind"], "review");
    }

    // What was kept is named under "Needs your attention", saying the attempt went on.
    #[test]
    fn test_a_kept_change_is_named_under_needs_your_attention() {
        let (w, did, _, _) = handed_back(|_w, ws, a| {
            let did = text(&a["dispatch_id"]);
            run_git(ws, &["add", "--", &format!("src/card1/{did}.txt")]);
        });
        let kept_at = text(&kept(&w, &did)["ref"]).to_string();
        w.cli(&os_args!["report", run_dir(&w)]).ok();
        let report = read_text(&w.paths().report);
        let attention = report
            .split("## Needs your attention")
            .nth(1)
            .expect("a Needs your attention section");
        let attention = attention.split("## Result").next().unwrap();
        let want = format!(
            "- Violation by a implement worker on card 1 (dispatch {did}): its own commits and \
             staged changes were kept at {kept_at} and undone; the attempt went on, its work \
             re-committed by leadhand — next: inspect {kept_at}"
        );
        assert!(lines(attention).contains(&want), "{attention}");
    }

    // B-M5: a kept path leadhand's commit didn't take, here a file Git ignores that the worker
    // forced into its own commit, is named on the result (`kept_only`) and under "Needs your
    // attention", whose line no longer says all its work was committed again.
    #[test]
    fn test_a_kept_path_leadhands_commit_did_not_take_is_named() {
        let (w, did, start_tip, event) = handed_back(|_w, ws, a| {
            let did = text(&a["dispatch_id"]);
            write(
                ws,
                &[(".gitignore", "*.log\n"), ("fixture.log", "a fixture\n")],
            );
            run_git(
                ws,
                &["add", "--", &format!("src/card1/{did}.txt"), ".gitignore"],
            );
            run_git(ws, &["add", "--force", "--", "fixture.log"]);
            worker_commit(ws, "the worker's own commit");
        });
        let kept_at = text(&kept(&w, &did)["ref"]).to_string();
        run_git(
            &w.repo,
            &["cat-file", "-e", &format!("{kept_at}:fixture.log")],
        );
        assert_json_eq!(event["kept_only"], jv(r#"["fixture.log"]"#), "{event}");
        let file = format!("src/card1/{did}.txt");
        let mut files = vec![".gitignore", file.as_str()];
        files.sort();
        assert_committed(&w, &did, &start_tip, &event, &files);
        let status = w
            .cli(&os_args!["status", run_dir(&w), "--json"])
            .ok()
            .json();
        let want = format!(
            "Violation by a implement worker on card 1 (dispatch {did}): its own commits and \
             staged changes were kept at {kept_at} and undone; the attempt went on, its work \
             re-committed by leadhand but for each path below, which leadhand's commit didn't \
             take and is kept only there — next: inspect {kept_at}\n  - fixture.log"
        );
        let attention: Vec<&str> = status["attention"]
            .as_array()
            .unwrap()
            .iter()
            .map(text)
            .collect();
        assert!(attention.contains(&want.as_str()), "{attention:?}");
    }

    /// The ref the first `kept` record of `w`'s run keeps a worker's own changes on.
    fn kept_ref(w: &FakeSupervisor) -> String {
        format!("refs/leadhand/{}/violations/kept-1", run_id(w))
    }

    /// Appends the `found` record a handback appends for `did`'s staged `file` before it keeps
    /// anything, `ws` at the tip it started from: what a crash right after it leaves.
    fn kept_found(w: &FakeSupervisor, ws: &Path, did: &str, file: &str) {
        let tip = run_git(ws, &["rev-parse", "HEAD"]);
        common::rundir::append_event(
            &run_dir(w),
            "violation",
            [
                ("stage", Json::from("found")),
                ("by", Json::from("kept")),
                ("dispatch_id", Json::from(did)),
                ("card", Json::from(1_i64)),
                ("dispatch_kind", Json::from("implement")),
                ("n", Json::from(1_i64)),
                ("ref", Json::from(kept_ref(w).as_str())),
                ("paths", Json::from(&[file.to_string()][..])),
                ("head_moved", Json::from(false)),
                ("index_dirty", Json::from(true)),
                ("expected_head", Json::from(tip.as_str())),
                ("expected_branch", Json::from(CARD1)),
                ("refs", jv("{}")),
                ("preserved", jv("{}")),
            ],
        );
    }

    // Repeat-safe: a retry after a crash between the `found` record and the reset keeps the
    // staged index on that record's ref, resets it and commits, as a first try does.
    #[test]
    fn test_a_staged_index_found_before_a_crash_is_kept_and_reset_by_the_retry() {
        let (w, did, start_tip, event) = handed_back(|w, ws, a| {
            let did = text(&a["dispatch_id"]);
            let file = format!("src/card1/{did}.txt");
            run_git(ws, &["add", "--", &file]);
            kept_found(w, ws, did, &file);
        });
        let v = kept(&w, &did);
        let file = format!("src/card1/{did}.txt");
        run_git(
            &w.repo,
            &["cat-file", "-e", &format!("{}:{file}", text(&v["ref"]))],
        );
        assert_committed(&w, &did, &start_tip, &event, &[file.as_str()]);
        assert_eq!(w.next()["kind"], "review");
    }

    // Repeat-safe: a retry after a crash between the reset and the `restored` record leaves
    // what the first try kept on the ref as it is, records it restored and commits.
    #[test]
    fn test_a_staged_index_kept_and_reset_before_a_crash_is_recorded_restored_by_the_retry() {
        let (w, did, start_tip, event) = handed_back(|w, ws, a| {
            let did = text(&a["dispatch_id"]);
            let file = format!("src/card1/{did}.txt");
            run_git(ws, &["add", "--", &file]);
            kept_found(w, ws, did, &file);
            let saved = run_git(ws, &["stash", "create", "leadhand: kept workspace"]);
            run_git(ws, &["update-ref", &kept_ref(w), &saved]);
            run_git(ws, &["reset", "--quiet", "--mixed", "HEAD", "--"]);
        });
        let v = kept(&w, &did);
        let held = run_git(&w.repo, &["rev-parse", text(&v["ref"])]);
        assert_ne!(held, start_tip);
        let file = format!("src/card1/{did}.txt");
        run_git(&w.repo, &["cat-file", "-e", &format!("{held}:{file}")]);
        let restored = one(w
            .events("violation")
            .into_iter()
            .filter(|e| e["by"] == "kept" && e["stage"] == "restored")
            .collect::<Vec<Json>>());
        assert_eq!(restored["saved"], held.as_str(), "{restored}");
        assert_committed(&w, &did, &start_tip, &event, &[file.as_str()]);
        assert_eq!(w.next()["kind"], "review");
    }

    // M1: leadhand's own staging, found by a retry after a crash between it and leadhand's
    // commit (the dispatch's intent recorded, HEAD still where it says), is not the worker's
    // staged index: nothing is kept, and the commit is made.
    #[test]
    fn test_leadhands_own_staging_found_after_a_crash_before_its_commit_is_not_kept() {
        let (w, did, start_tip, event) = handed_back(|w, ws, a| {
            let did = text(&a["dispatch_id"]);
            let tip = run_git(ws, &["rev-parse", "HEAD"]);
            let intent = run_dir(w).join("dispatches").join(did).join("commit.json");
            fs::create_dir_all(intent.parent().unwrap()).unwrap();
            fs::write(
                &intent,
                format!(
                    r#"{{"at": "2026-12-12T00:00:00.000Z", "branch": "{CARD1}", "head_before": "{tip}"}}"#
                ),
            )
            .unwrap();
            run_git(ws, &["add", "--", &format!("src/card1/{did}.txt")]);
        });
        assert_empty!(found_by(&w, "kept"));
        assert!(found(&w).is_empty(), "nothing voids");
        let file = format!("src/card1/{did}.txt");
        assert_committed(&w, &did, &start_tip, &event, &[file.as_str()]);
        assert_eq!(w.next()["kind"], "review");
    }

    /// Asserts `did`'s attempt is void: nothing committed, the check's violation found and
    /// restored, the workspace back on card 1's branch at `start_tip` with no operation in
    /// progress, what the worker left kept on the violation's ref, and the same kind
    /// requested again. Gives the `found` record.
    #[track_caller]
    fn assert_void(w: &FakeSupervisor, did: &str, start_tip: &str, event: &Json) -> Json {
        assert!(!event.get("committed").is_some_and(truthy), "{event}");
        let v = one(found(w));
        assert_eq!(v["dispatch_id"], did, "{v}");
        assert!(
            w.events("violation")
                .iter()
                .any(|e| e["stage"] == "restored" && e["dispatch_id"] == did),
            "no restored record for {did}"
        );
        let ws = w.workspace();
        assert_eq!(current_branch(&ws).as_deref(), Some(CARD1));
        assert_eq!(w.branch_tip(CARD1), start_tip);
        assert!(!git_ok(
            &ws,
            &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"]
        ));
        run_git(
            &w.repo,
            &["rev-parse", "--verify", "--quiet", text(&v["ref"])],
        );
        let again = w.next();
        assert_eq!(again["kind"], "implement", "{again}");
        assert!(again["dispatch_id"] != did, "{again}");
        v
    }

    #[test]
    fn test_rewritten_history_voids_the_attempt() {
        let (w, did, start_tip, event) = handed_back(|_w, ws, _a| {
            let mut args: Vec<&str> = NO_HOOKS.to_vec();
            args.extend([
                "commit",
                "--quiet",
                "--amend",
                "--allow-empty",
                "-m",
                "the tip, rewritten",
            ]);
            run_git(ws, &args);
        });
        let v = assert_void(&w, &did, &start_tip, &event);
        let history = run_git(&w.repo, &["log", "--format=%s", text(&v["ref"])]);
        assert!(
            lines(&history).contains(&"the tip, rewritten".to_string()),
            "{history}"
        );
    }

    #[test]
    fn test_an_operation_in_progress_voids_the_attempt() {
        let (w, did, start_tip, event) = handed_back(|_w, ws, _a| {
            let back = current_branch(ws).expect("a checked-out branch");
            run_git(ws, &["checkout", "--quiet", "-b", "side"]);
            commit(ws, &[("README.md", "side\n")], "side change");
            run_git(ws, &["checkout", "--quiet", &back]);
            run_git(ws, &["merge", "--quiet", "--no-ff", "--no-commit", "side"]);
            run_git(ws, &["branch", "-D", "side"]);
        });
        let v = assert_void(&w, &did, &start_tip, &event);
        assert_eq!(v["operation"], "merge", "{v}");
    }

    // An operation in progress that changes nothing (HEAD at the tip, the index clean) voids
    // the attempt too, and the restore clears it.
    #[test]
    fn test_an_operation_in_progress_with_a_clean_index_voids_the_attempt_and_is_cleared() {
        let (w, did, start_tip, event) = handed_back(|_w, ws, _a| {
            let back = current_branch(ws).expect("a checked-out branch");
            run_git(ws, &["checkout", "--quiet", "-b", "side"]);
            worker_commit(ws, "an empty side commit");
            run_git(ws, &["checkout", "--quiet", &back]);
            run_git(ws, &["merge", "--quiet", "--no-ff", "--no-commit", "side"]);
            run_git(ws, &["branch", "-D", "side"]);
            assert_eq!(
                run_git(ws, &["diff", "--cached", "--name-only", "HEAD"]),
                ""
            );
        });
        let v = assert_void(&w, &did, &start_tip, &event);
        assert_json_eq!(
            pick(&v, &["operation", "head_moved", "index_dirty"]),
            jv(r#"["merge", false, false]"#),
            "{v}"
        );
    }

    #[test]
    fn test_another_branch_voids_the_attempt() {
        let (w, did, start_tip, event) = handed_back(|_w, ws, _a| {
            run_git(ws, &["checkout", "--quiet", crate::common::engine::RUN]);
        });
        assert_void(&w, &did, &start_tip, &event);
    }

    #[test]
    fn test_a_detached_head_voids_the_attempt() {
        let (w, did, start_tip, event) = handed_back(|_w, ws, _a| {
            run_git(ws, &["checkout", "--quiet", "--detach"]);
        });
        assert_void(&w, &did, &start_tip, &event);
    }
}

// --------------------------------------------------------------------------
// D19 and D27: a Claude dispatch found without a result after its supervisor's session died is
// committed only when recovery accounts for every process its worker could have left writing;
// otherwise it is blocked, its checkout as found, until the operator's acknowledgment. That
// looks again for every writer leadhand knows of and changes nothing while one is alive; then a
// commit kind's edits are saved on a leftovers ref (never on a branch) and its checkout put back
// where it started, a read-only kind's workspace is compared and restored as at any handback,
// and the same step is issued again.

mod d27_recovery_and_acknowledgment {
    use super::e2_unaccounted_handback::{bash_call, bash_result, checkout};
    use super::*;
    use crate::common::engine::{CARD1, RUN, requested, run_id, seq, status_lines, with_verdict};
    use crate::common::pick;
    use crate::common::recovery::{resume, resume_guarded};
    use crate::common::rundir::append_event;
    use crate::common::supervisor::{CliOpts, GUARDED_LAUNCH, Tamper};
    use crate::common::{hold_lock, start_time};

    /// The worker of card 1's implement wrote its file, staged a new one, edited a tracked one
    /// and wrote its report; then its supervisor's session died before its result was
    /// recorded. In a guarded run (with the test's stand-in mechanism), or not.
    struct Dead {
        w: FakeSupervisor,
        a: Json,
        did: String,
        worker: String,
    }

    #[track_caller]
    fn dead(guarded: bool) -> Dead {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.session("supervisor-1");
        w.start();
        if guarded {
            w.guarded();
        }
        w.script(
            1,
            "implement",
            [Step {
                tamper: Some(Box::new(|_w: &FakeSupervisor, ws: &Path, _a: &Json| {
                    write(
                        ws,
                        &[
                            ("src/card1/staged.txt", "staged by the worker\n"),
                            ("README.md", "edited by the worker\n"),
                        ],
                    );
                    run_git(ws, &["add", "--", "src/card1/staged.txt"]);
                })),
                ..Step::default()
            }],
        );
        let a = w.next();
        let did = text(&a["dispatch_id"]).to_string();
        let worker = w.launch(&a);
        w.perform(&a, &worker).expect("a reply");
        Dead { w, a, did, worker }
    }

    /// Appends `text` to `worker`'s transcript.
    fn append_to_transcript(w: &FakeSupervisor, worker: &str, text: &str) {
        let path = w.subagent_transcript(worker);
        let mut held = fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        held.extend_from_slice(text.as_bytes());
        fs::write(&path, held).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    }

    /// `worker`'s Bash call `id`, returned, in its transcript and in the census: its start, and
    /// its end with `procs`, the processes it had then.
    fn record_call(w: &FakeSupervisor, worker: &str, id: &str, procs: &[Json]) {
        append_to_transcript(w, worker, &format!("{}{}", bash_call(id), bash_result(id)));
        let census = run_dir(w).join("guard").join("census.jsonl");
        fs::create_dir_all(census.parent().unwrap()).unwrap();
        let held = fs::read_to_string(&census).unwrap_or_default();
        let seq = held.lines().count() as i64;
        let line = |seq: i64, event: Json, procs: &[Json]| {
            let line = Json::object([
                ("seq", Json::from(seq)),
                ("at", Json::from(1.0)),
                ("launch", Json::from(GUARDED_LAUNCH)),
                ("agent_id", Json::from(worker)),
                ("tool_use_id", Json::from(id)),
                ("tool", Json::from("Bash")),
                ("event", event),
                ("procs", Json::Arr(procs.to_vec())),
            ]);
            format!("{}\n", json::dumps(&line))
        };
        let started = jv(r#"{"kind": "start"}"#);
        let ended = jv(r#"{"kind": "ended", "outcome": {"kind": "succeeded"}}"#);
        let text = held + &line(seq + 1, started, &[]) + &line(seq + 2, ended, procs);
        fs::write(&census, text).unwrap();
    }

    /// A census record of the process `pid`, with the start time `start`, leading a process
    /// group and a session of its own.
    fn proc_record(pid: i32, start: &str) -> Json {
        Json::object([
            ("pid", Json::from(pid)),
            ("start", Json::from(start)),
            ("ppid", Json::from(1)),
            ("pgid", Json::from(pid)),
            ("sid", Json::from(pid)),
        ])
    }

    /// This test's own process, as the census records a live one: no `leadhand` it starts
    /// signals it (it is an ancestor of each). Its pid and start time, and the record.
    fn me() -> (i32, String, Json) {
        let pid = i32::try_from(std::process::id()).unwrap();
        let start = start_time(pid).expect("this process's start");
        let record = proc_record(pid, &start);
        (pid, start, record)
    }

    /// `acknowledge RUN --dispatch <did>`, with `env`.
    fn acknowledge_with(w: &FakeSupervisor, did: &str, env: Vec<(OsString, OsString)>) -> Out {
        w.cli_with(
            &os_args!["acknowledge", run_dir(w), "--dispatch", did],
            CliOpts {
                env,
                ..CliOpts::default()
            },
        )
    }

    fn acknowledge(w: &FakeSupervisor, did: &str) -> Out {
        acknowledge_with(w, did, Vec::new())
    }

    /// The run's events, as many as there are.
    fn event_count(w: &FakeSupervisor) -> usize {
        fs::read_to_string(&w.paths().events)
            .unwrap()
            .lines()
            .count()
    }

    /// `next` ends the run blocked (environment); gives the `done` action.
    #[track_caller]
    fn ends_blocked(w: &FakeSupervisor) -> Json {
        let done = w.next();
        assert_json_eq!(
            pick(&done, &["action", "outcome", "qualifier"]),
            jv(r#"["done", "blocked", "environment"]"#),
            "{done}"
        );
        done
    }

    /// The recorded result of dispatch `did`.
    #[track_caller]
    fn result_of(w: &FakeSupervisor, did: &str) -> Json {
        w.events("result_recorded")
            .into_iter()
            .find(|e| e["dispatch_id"] == did)
            .unwrap_or_else(|| panic!("no result for {did}"))
    }

    /// The lines naming dispatch `did` blocked, and the command that acknowledges it, among
    /// `lines`.
    #[track_caller]
    fn names_the_block(lines: &[String], w: &FakeSupervisor, did: &str) {
        let blocked = format!("dispatch {did} is blocked: leadhand could not account for");
        assert!(lines.iter().any(|l| l.starts_with(&blocked)), "{lines:?}");
        let command = format!("acknowledge '{}' --dispatch {did}", path_str(&run_dir(w)));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("once nothing of") && l.contains(&command)),
            "{command:?} in {lines:?}"
        );
    }

    // -- recovery ---------------------------------------------------------------

    /// Recovery accounts for every process the dead worker could have left writing, and the
    /// worker wrote its report: the commit its handback would have made is made (the owner's
    /// ruling of 2026-12-13), on its branch, once, with the step's own subject and its
    /// dispatch's trailer, and its report stands.
    #[test]
    fn test_a_found_dead_dispatch_recovery_accounts_for_is_committed_once() {
        let Dead { mut w, a, did, .. } = dead(true);
        let start_tip = text(&requested(&w, &did)["start_tip"]).to_string();
        resume_guarded(&mut w);
        let nxt = w.next();
        assert_json_eq!(
            pick(&nxt, &["action", "kind", "dispatch_id"]),
            jv(r#"["dispatch", "review", "c1-a1-review-1"]"#)
        );
        let res = result_of(&w, &did);
        assert_eq!(res["status"], "READY", "{res}");
        let tip = w.branch_tip(CARD1);
        assert_eq!(res["committed"], tip.as_str(), "{res}");
        assert!(res.get("partial_commit").is_none(), "{res}");
        assert_eq!(res["tip"], tip.as_str(), "{res}");
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^")]),
            start_tip
        );
        let body = run_git(&w.repo, &["log", "-1", "--format=%B", &tip]);
        assert_eq!(
            body,
            format!("implement card 1: Fake work for {did}.\n\nLeadhand-Dispatch: {did}")
        );
        let mut changed = lines(&run_git(
            &w.repo,
            &["show", "--name-only", "--format=", "--no-renames", &tip],
        ));
        changed.sort();
        let mut want = vec![
            "README.md".to_string(),
            w.default_file(&a),
            "src/card1/staged.txt".to_string(),
        ];
        want.sort();
        assert_eq!(changed, want);
        assert_eq!(run_git(&w.workspace(), &["status", "--porcelain"]), "");
        assert!(w.events("recovery_blocked").is_empty());
        // Once: the next `next` commits nothing more.
        assert_eq!(w.next()["dispatch_id"], "c1-a1-review-1");
        assert_eq!(w.branch_tip(CARD1), tip);
    }

    /// The dead session's `timer` for a dispatch, which the guard approved and which took its
    /// stamp, and a stand-in for the shell its Bash call ran it in; killed with their process
    /// group when dropped.
    struct Timer {
        shell: std::process::Child,
        /// The used stamp's record of who took the stamp: the timer and its shell.
        taken: PathBuf,
        timer: (i32, String),
        parent: (i32, String),
    }

    impl Drop for Timer {
        fn drop(&mut self) {
            if let Some(group) = rustix::process::Pid::from_raw(self.parent.0) {
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
            }
            let _ = self.shell.wait();
        }
    }

    /// Starts the session's `timer` for dispatch `did`, stamped, below a stand-in for the shell
    /// its Bash call ran it in, in a process group of their own, both carrying the session's
    /// variables, and waits for it to take its stamp. The stand-in is the fake `claude`, which
    /// starts the timer and stays (`FAKE_CLAUDE_SPAWN`): macOS keeps the environment of a
    /// program of its own, `/bin/sh` say, from every program that isn't one, leadhand's
    /// included, so there no tag sweep finds such a shell. The session is the one the launcher
    /// recorded while the timer takes its stamp (the test process stands in for its `claude`),
    /// and is dead once it has: `holder.json` is as it was.
    #[track_caller]
    fn stamped_timer(w: &mut FakeSupervisor, did: &str) -> Timer {
        use sha2::{Digest, Sha256};
        use std::os::unix::process::CommandExt;

        let holder = fs::read(&w.paths().holder).unwrap();
        let s = w.as_session();
        let run = run_dir(w);
        let args = os_args!["timer", run, "--dispatch", did];
        let token = s.stamp(&args);
        let digest: String = Sha256::digest(token.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let taken = run.join("guard/used").join(format!("{digest}.by.json"));
        let bin = crate::common::bin();
        let call: Vec<Json> = std::iter::once(bin.as_os_str())
            .chain(args.iter().copied())
            .chain([OsStr::new("--guard-token"), OsStr::new(&token)])
            .map(|word| Json::from(word.to_str().unwrap()))
            .collect();
        let env = s.call_env();
        let stand_in = fs::read_link(env.fakes().join("claude")).unwrap();
        let shell = std::process::Command::new(stand_in)
            .env_clear()
            .envs(env.vars())
            .env("FAKE_CLAUDE_SPAWN", Json::Arr(call).to_string())
            .env("FAKE_CLAUDE_SLEEP", "300")
            .current_dir(&w.tmp)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .expect("starting the timer's shell");
        let parent = (i32::try_from(shell.id()).unwrap(), String::new());
        let mut timer = Timer {
            shell,
            taken,
            timer: (0, String::new()),
            parent,
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !timer.taken.is_file() {
            assert!(
                std::time::Instant::now() < deadline,
                "the timer took no stamp"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let by = read_json(&timer.taken);
        let id = |pid: &str, start: &str| {
            let pid = i32::try_from(by[pid].as_i64().unwrap()).unwrap();
            (pid, text(&by[start]).to_string())
        };
        timer.timer = id("pid", "start");
        timer.parent = id("parent_pid", "parent_start");
        assert_eq!(timer.parent.0, i32::try_from(timer.shell.id()).unwrap());
        fs::write(&w.paths().holder, holder).unwrap();
        timer
    }

    /// The gaps `recovery_blocked` records, each as its words and the pid it names.
    fn gap_pids(blocked: &Json) -> Vec<(String, i64)> {
        let mut gaps: Vec<(String, i64)> = blocked["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|gap| {
                let pid = gap["process"]["pid"].as_i64().unwrap_or(0);
                (text(&gap["why"]).to_string(), pid)
            })
            .collect();
        gaps.sort();
        gaps
    }

    /// The supervisor's own CLI call in a guarded run (design E2; spec 1.6): its dead session
    /// left its `timer` running, approved and stamped, with the shell it ran in, both carrying
    /// the run's variables outside the session's tree, which the tag sweep finds. A used stamp
    /// names the two: recovery leaves both alone, and commits the dispatch once its worker's
    /// writers are accounted for. With the record of who took the stamp gone, nothing shows
    /// them to be the supervisor's: recovery still signals neither, and blocks, naming both.
    /// Either way the timer ends by itself once the dispatch's result is recorded.
    #[test]
    fn test_a_guarded_recovery_leaves_the_supervisors_stamped_timer_and_its_shell_alone() {
        for used in [true, false] {
            let Dead { mut w, did, .. } = dead(true);
            let timer = stamped_timer(&mut w, &did);
            if !used {
                fs::remove_file(&timer.taken).unwrap();
            }
            resume_guarded(&mut w);
            if used {
                let nxt = w.next();
                assert_eq!(nxt["dispatch_id"], "c1-a1-review-1", "{nxt}");
                let res = result_of(&w, &did);
                assert_eq!(res["status"], "READY", "{res}");
                assert_eq!(res["committed"], w.branch_tip(CARD1).as_str(), "{res}");
                assert!(w.events("recovery_blocked").is_empty());
            } else {
                ends_blocked(&w);
                let blocked = one(w.events("recovery_blocked"));
                let (pid, start) = &timer.timer;
                let (shell, shell_start) = &timer.parent;
                let mut want = vec![
                    (
                        format!(
                            "a process can't be told to be the worker's or not: pid {pid} \
                             (started {start})"
                        ),
                        i64::from(*pid),
                    ),
                    (
                        format!(
                            "a process of the worker's is still alive: pid {shell} (started \
                             {shell_start})"
                        ),
                        i64::from(*shell),
                    ),
                ];
                want.sort();
                assert_eq!(gap_pids(&blocked), want, "{blocked}");
            }
            for (pid, start) in [&timer.timer, &timer.parent] {
                assert!(
                    crate::common::same_process(*pid, Some(start.as_str())),
                    "used: {used}: {pid} was signalled"
                );
            }
            // The dispatch's result is recorded: the timer ends by itself, its shell stays.
            let (pid, start) = &timer.timer;
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while crate::common::same_process(*pid, Some(start.as_str())) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "used: {used}: the timer never ended"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            let (shell, shell_start) = &timer.parent;
            assert!(
                crate::common::same_process(*shell, Some(shell_start.as_str())),
                "used: {used}: the shell was signalled"
            );
        }
    }

    /// Recovery can't account for a process the census records (this test's own, alive): the
    /// dispatch is blocked, `recovery_blocked` names the process, nothing is staged or
    /// committed and the checkout is exactly as found; the outcome and the status name the
    /// dispatch and the command that acknowledges it.
    #[test]
    fn test_a_found_dead_dispatch_recovery_cannot_account_for_is_blocked_with_its_checkout_as_found()
     {
        let Dead {
            mut w, did, worker, ..
        } = dead(true);
        let start_tip = text(&requested(&w, &did)["start_tip"]).to_string();
        let (pid, start, me) = me();
        record_call(&w, &worker, "toolu_alive", &[me]);
        resume_guarded(&mut w);
        let before = checkout(&w);
        let done = ends_blocked(&w);
        assert_eq!(checkout(&w), before);
        assert_eq!(w.branch_tip(CARD1), start_tip);
        let alive =
            format!("a process of the worker's is still alive: pid {pid} (started {start})");
        let res = result_of(&w, &did);
        assert_json_eq!(
            pick(&res, &["status", "blocked_by", "source"]),
            jv(r#"["BLOCKED", "environment", "unaccounted"]"#),
            "{res}"
        );
        assert!(text(&res["commit_error"]).contains(&alive), "{res}");
        assert!(res.get("partial_commit").is_none(), "{res}");
        let blocked = one(w.events("recovery_blocked"));
        assert_eq!(blocked["dispatch_id"], did.as_str());
        assert_json_eq!(
            blocked["gaps"],
            Json::Arr(vec![Json::object([
                ("why", Json::from(alive.as_str())),
                ("process", proc_record(pid, &start)),
            ])])
        );
        assert_json_eq!(res["gaps"], blocked["gaps"]);
        names_the_block(&common::strs(&done["reasons"]), &w, &did);
        names_the_block(&status_lines(&w), &w, &did);
    }

    /// An unguarded run's census is one its workers could have written: its recovery never
    /// commits a found-dead dispatch, and its gaps say the run was unguarded.
    #[test]
    fn test_an_unguarded_runs_recovery_always_blocks_naming_it() {
        let Dead { mut w, did, .. } = dead(false);
        let start_tip = text(&requested(&w, &did)["start_tip"]).to_string();
        resume(&mut w);
        let before = checkout(&w);
        ends_blocked(&w);
        assert_eq!(checkout(&w), before);
        assert_eq!(w.branch_tip(CARD1), start_tip);
        let blocked = one(w.events("recovery_blocked"));
        assert_json_eq!(
            blocked["gaps"],
            jv(
                r#"[{"why": "the run is unguarded: no coverage mechanism holds its workers' processes"}]"#
            )
        );
        assert_eq!(result_of(&w, &did)["source"], "unaccounted");
    }

    /// Status and the report name a dispatch recovery blocked (`recovery_blocked`) and the
    /// operator's command that acknowledges it.
    #[test]
    fn test_status_and_the_report_name_a_recovery_blocked_dispatch_and_its_acknowledge_line() {
        let Dead { mut w, did, .. } = dead(false);
        resume(&mut w);
        ends_blocked(&w);
        assert_eq!(
            one(w.events("recovery_blocked"))["dispatch_id"],
            did.as_str()
        );
        names_the_block(&status_lines(&w), &w, &did);
        w.cli(&os_args!["report", run_dir(&w)]).ok();
        let report = read_text(&w.paths().report);
        let attention = report
            .split("## Needs your attention")
            .nth(1)
            .expect("a Needs your attention section");
        let attention: Vec<String> = lines(attention.split("## Result").next().unwrap())
            .into_iter()
            .filter_map(|l| l.strip_prefix("- ").map(str::to_string))
            .collect();
        names_the_block(&attention, &w, &did);
    }

    /// A transcript that ends at a Bash call: the call may still be running, and a mechanism
    /// that holds only the census's records doesn't account for it (one that holds the whole
    /// session does: `quiesce`'s own test).
    #[test]
    fn test_a_found_dead_dispatch_whose_transcript_ends_at_a_bash_call_is_blocked() {
        let Dead {
            mut w, did, worker, ..
        } = dead(true);
        append_to_transcript(&w, &worker, &bash_call("toolu_open"));
        resume_guarded(&mut w);
        let before = checkout(&w);
        ends_blocked(&w);
        assert_eq!(checkout(&w), before);
        let res = result_of(&w, &did);
        assert!(
            text(&res["commit_error"]).contains(
                "the worker's call toolu_open has no result in its transcript, so it may still run"
            ),
            "{res}"
        );
    }

    // -- the acknowledgment -------------------------------------------------------

    /// Card 1's implement found dead and blocked in an unguarded run's recovery.
    #[track_caller]
    fn blocked_unguarded() -> Dead {
        let mut d = dead(false);
        resume(&mut d.w);
        ends_blocked(&d.w);
        d
    }

    /// While a launch holds the run (its supervisor alive, the flock taken), the
    /// acknowledgment is refused naming it, and changes nothing.
    #[test]
    fn test_acknowledge_is_refused_while_a_launch_holds_the_run() {
        let d = blocked_unguarded();
        let w = &d.w;
        let mut supervisor = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = i32::try_from(supervisor.id()).unwrap();
        let start = start_time(pid).unwrap();
        let paths = w.paths();
        let holder = Json::object([
            ("run_id", w.meta()["run_id"].clone()),
            ("supervisor_pid", Json::from(pid)),
            ("supervisor_start", Json::from(start.as_str())),
            ("started_at", Json::from("2026-12-12T00:00:00.000Z")),
            ("launch", Json::from(GUARDED_LAUNCH)),
        ]);
        fs::write(&paths.holder, json::dumps(&holder)).unwrap();
        let flock = hold_lock(&paths.lock);
        let before = (checkout(w), event_count(w));
        let r = acknowledge(w, &d.did);
        assert_eq!(r.code, 3, "{r}");
        assert_eq!(
            r.stderr_text().trim_end(),
            format!(
                "Run already in progress: supervisor pid {pid} since 2026-12-12T00:00:00.000Z \
                 (run {})",
                run_id(w)
            ),
            "{r}"
        );
        assert_eq!((checkout(w), event_count(w)), before);
        drop(flock);
        supervisor.kill().unwrap();
        supervisor.wait().unwrap();
    }

    /// Only a dispatch blocked because its worker's processes could not be accounted for is
    /// acknowledged, and only once.
    #[test]
    fn test_acknowledge_is_refused_for_a_dispatch_that_isnt_blocked_this_way() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        let a = w.next();
        w.act(&a); // implement, READY
        for (id, why) in [
            (
                "c1-a1-implement-1",
                "error: dispatch c1-a1-implement-1 is not blocked on its worker's processes",
            ),
            (
                "c9-a1-implement-1",
                "error: this run has no dispatch c9-a1-implement-1",
            ),
        ] {
            let before = (checkout(&w), event_count(&w));
            let r = acknowledge(&w, id);
            assert_eq!(r.code, 1, "{r}");
            assert!(r.stderr_text().starts_with(why), "{r}");
            assert_eq!((checkout(&w), event_count(&w)), before);
        }
        let d = blocked_unguarded();
        acknowledge(&d.w, &d.did).ok();
        let r = acknowledge(&d.w, &d.did);
        assert_eq!(r.code, 1, "{r}");
        assert!(
            r.stderr_text().starts_with(&format!(
                "error: dispatch {} is acknowledged already",
                d.did
            )),
            "{r}"
        );
        assert_eq!(d.w.events("acknowledged").len(), 1);
    }

    /// The acceptance case: the supervisor is dead and the run's lock free, and a process the
    /// census records for the dispatch is still alive. The acknowledgment changes nothing,
    /// leaves the checkout byte-identical, names the process and signals nothing. The dispatch
    /// is blocked by a call with no result; the census then records a live process for it, as
    /// it would one of a call that went on running (recovery would have stopped one it
    /// recorded before, and this test's own process, which no stop signals, is an ancestor of
    /// the acknowledgment's, which the second look never counts).
    #[test]
    fn test_acknowledge_changes_nothing_while_a_process_recorded_for_the_dispatch_is_alive() {
        let Dead {
            mut w, did, worker, ..
        } = dead(true);
        append_to_transcript(&w, &worker, &bash_call("toolu_open"));
        resume_guarded(&mut w);
        ends_blocked(&w);
        let mut writer = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = i32::try_from(writer.id()).unwrap();
        let start = start_time(pid).unwrap();
        record_call(&w, &worker, "toolu_alive", &[proc_record(pid, &start)]);
        assert!(common::lockable(&w.paths().lock));
        let before = (checkout(&w), event_count(&w));
        let r = acknowledge(&w, &did);
        assert_eq!(r.code, 1, "{r}");
        let stderr = r.stderr_text();
        assert!(
            stderr.starts_with(&format!(
                "error: dispatch {did} may still have a writer: pid {pid} (started {start}) \
                 still alive; nothing was changed."
            )),
            "{r}"
        );
        assert_eq!((checkout(&w), event_count(&w)), before);
        assert!(w.events("acknowledged").is_empty());
        assert_eq!(start_time(pid).as_deref(), Some(start.as_str()));
        writer.kill().unwrap();
        writer.wait().unwrap();
    }

    /// A pid the census records, now another process's (its start differs), is neither
    /// stopped nor counted alive, and neither is the process group or session it led: the
    /// dispatch, blocked by a call with no result, is acknowledged.
    #[test]
    fn test_a_recorded_pid_another_process_has_now_is_neither_stopped_nor_counted_alive() {
        use std::os::unix::process::CommandExt;
        let Dead {
            mut w, did, worker, ..
        } = dead(true);
        let mut other = std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = i32::try_from(other.id()).unwrap();
        let start = start_time(pid).unwrap();
        record_call(&w, &worker, "toolu_reused", &[proc_record(pid, "1.000000")]);
        append_to_transcript(&w, &worker, &bash_call("toolu_open"));
        resume_guarded(&mut w);
        ends_blocked(&w);
        assert_eq!(start_time(pid).as_deref(), Some(start.as_str()));
        acknowledge(&w, &did).ok();
        assert_eq!(start_time(pid).as_deref(), Some(start.as_str()));
        assert_eq!(w.events("acknowledged").len(), 1);
        other.kill().unwrap();
        other.wait().unwrap();
    }

    /// The second look needs no live supervisor and no `holder.json`: after the session died
    /// the holder may be stale or gone.
    #[test]
    fn test_the_acknowledgment_needs_no_holder() {
        let d = blocked_unguarded();
        fs::remove_file(&d.w.paths().holder).unwrap();
        acknowledge(&d.w, &d.did).ok();
        assert_eq!(d.w.events("acknowledged").len(), 1);
    }

    /// A gap in the evidence (here: no mechanism holds the launch's processes, its sandbox's
    /// folders not recorded) is what the operator's word covers: the acknowledgment acts on
    /// it, where a live writer it can see stops it (the acceptance case above).
    #[test]
    fn test_a_gap_in_the_evidence_is_covered_by_the_operators_word() {
        let Dead { mut w, did, .. } = dead(true);
        resume_guarded(&mut w);
        w.env.remove("LEADHAND_TEST_COVERAGE");
        ends_blocked(&w);
        let res = result_of(&w, &did);
        assert!(
            text(&res["commit_error"])
                .contains("no coverage mechanism holds the worker's processes"),
            "{res}"
        );
        acknowledge(&w, &did).ok();
        assert_eq!(w.events("acknowledged").len(), 1);
    }

    /// Of two acknowledgments at once, and of an acknowledgment and a launch, exactly one acts:
    /// while the first holds the run, the second acknowledgment and `run` are refused (exit 3)
    /// naming it.
    #[test]
    fn test_of_two_acknowledgments_at_once_or_one_beside_a_launch_exactly_one_acts() {
        let d = blocked_unguarded();
        let w = &d.w;
        let seen = w.tmp.join("beside");
        let script = w.tmp.join("beside.sh");
        let q = |p: &Path| format!("'{}'", path_str(p));
        write_script(
            &script,
            &format!(
                "#!/bin/sh\n\
                 echo $PPID > {seen}/holder\n\
                 {bin} acknowledge {run} --dispatch {did} 2> {seen}/acknowledge.err\n\
                 echo $? > {seen}/acknowledge.code\n\
                 {bin} run {run} --unguarded > /dev/null 2> {seen}/run.err\n\
                 echo $? > {seen}/run.code\n",
                seen = q(&seen),
                bin = q(&common::bin()),
                run = q(&run_dir(w)),
                did = d.did,
            ),
        );
        fs::create_dir(&seen).unwrap();
        let r = acknowledge_with(
            w,
            &d.did,
            vec![
                (
                    "LEADHAND_TEST_RUN_AT".into(),
                    "acknowledge_holds_the_run".into(),
                ),
                ("LEADHAND_TEST_RUN_PROGRAM".into(), script.into()),
            ],
        );
        r.ok();
        assert_eq!(w.events("acknowledged").len(), 1);
        let holder = read_text(&seen.join("holder")).trim().to_string();
        for name in ["acknowledge", "run"] {
            assert_eq!(
                read_text(&seen.join(format!("{name}.code"))),
                "3\n",
                "{name}"
            );
            let err = read_text(&seen.join(format!("{name}.err")));
            assert!(
                err.starts_with(&format!(
                    "Run already in progress: the operator's acknowledgment holds it, pid \
                     {holder} since "
                )) && err.trim_end().ends_with(&format!("(run {})", run_id(w))),
                "{name}: {err}"
            );
        }
        assert!(
            w.events("resumed").len() == 1,
            "the run was relaunched beside it"
        );
    }

    /// A pending pause hides no block: the run ends blocked (paused) naming the dispatch, and
    /// the command that acknowledges it, as the status does before the run has ended.
    #[test]
    fn test_a_pause_names_a_blocked_dispatch_and_the_command_that_acknowledges_it() {
        let Dead {
            w, a, did, worker, ..
        } = dead(true);
        let (_, _, me) = me();
        record_call(&w, &worker, "toolu_alive", &[me]);
        let reply = text(&a["reply_file"]).to_string();
        let reply = fs::read_to_string(&reply).unwrap_or_default();
        crate::common::engine::result(&w, &a, &worker, &reply, &[]);
        assert_eq!(result_of(&w, &did)["source"], "unaccounted");
        names_the_block(&status_lines(&w), &w, &did);
        w.cli(&os_args!["pause", run_dir(&w)]).ok();
        let done = w.next();
        assert_json_eq!(
            pick(&done, &["action", "outcome", "qualifier"]),
            jv(r#"["done", "blocked", "paused"]"#),
            "{done}"
        );
        names_the_block(&common::strs(&done["reasons"]), &w, &did);
        names_the_block(&status_lines(&w), &w, &did);
    }

    /// Drives a gated card 1 run (its final review finding defects, unless that review is the
    /// step blocked) until `next` gives a dispatch of `kind` (a dispatch kind, or a gate),
    /// whose worker then does its work, `tamper` after it, and its session dies; a relaunch's
    /// recovery blocks it (the run is unguarded). The world and the dispatch.
    #[track_caller]
    fn blocked_at(kind: &str, tamper: Option<Tamper>) -> (FakeSupervisor, Json) {
        let mut w = gated(&[card(1)]);
        if kind != "final_review" {
            w.script(None, "final_review", [with_verdict("defects")]);
        }
        let step = Step {
            tamper,
            ..Step::default()
        };
        match kind {
            "final_fix" | "final_review" | "evidence" => w.script(None, kind, [step]),
            _ => w.script(1, kind, [step]),
        }
        w.session("supervisor-1");
        w.start();
        let mut a = Json::Null;
        for _ in 0..60 {
            a = w.next();
            if a["action"] == "dispatch"
                && (a.get("gate").is_some_and(|g| g == kind) || a["kind"] == kind)
            {
                break;
            }
            w.act(&a);
        }
        assert_eq!(a["action"], "dispatch", "{a}");
        let worker = w.launch(&a);
        w.perform(&a, &worker);
        resume(&mut w);
        ends_blocked(&w);
        (w, a)
    }

    /// A commit kind, a card's `implement` and the run-level `final_fix`: the acknowledgment
    /// saves its worker's edits on `leftovers/<n>`, a stash-shaped commit on no branch, puts
    /// its checkout back on the tip it started from, and the status names the saved commit;
    /// the same step is issued again as a new attempt, and the run completes.
    #[test]
    fn test_acknowledging_a_commit_kind_saves_its_edits_and_issues_the_step_again() {
        for (kind, branch, again) in [
            ("implement", CARD1.to_string(), "c1-a1-implement-2"),
            (
                "final_fix",
                format!("{RUN}--card-final"),
                "run-w1-final_fix-2",
            ),
        ] {
            let (mut w, a) = blocked_at(kind, None);
            let did = text(&a["dispatch_id"]).to_string();
            let start_tip = text(&requested(&w, &did)["start_tip"]).to_string();
            let ws = w.workspace();
            let file = w.default_file(&a);
            assert!(ws.join(&file).exists(), "{file}");
            let r = acknowledge(&w, &did).ok();
            let saved = format!("refs/leadhand/{}/leftovers/1", run_id(&w));
            assert!(r.stdout_text().contains(&saved), "{r}");
            let found = one(w
                .events("violation")
                .into_iter()
                .filter(|v| v["stage"] == "found")
                .collect());
            assert_json_eq!(
                pick(&found, &["by", "dispatch_id", "ref", "expected_head"]),
                Json::Arr(
                    ["implementer", &did, &saved, &start_tip]
                        .map(Json::from)
                        .to_vec()
                )
            );
            // Stash-shaped: its first parent is the checkout's HEAD, its tree the worker's.
            assert_eq!(
                run_git(&ws, &["rev-parse", &format!("{saved}^1")]),
                start_tip
            );
            run_git(&ws, &["cat-file", "-e", &format!("{saved}:{file}")]);
            assert_eq!(run_git(&ws, &["branch", "--all", "--contains", &saved]), "");
            assert_eq!(w.branch_tip(&branch), start_tip, "{kind}");
            assert_eq!(run_git(&ws, &["symbolic-ref", "--short", "HEAD"]), branch);
            assert_eq!(run_git(&ws, &["status", "--porcelain"]), "", "{kind}");
            let status = status_lines(&w);
            assert!(
                status.iter().any(|l| l.contains(&format!("dispatch {did}"))
                    && l.contains(&format!(
                        "whose block the operator acknowledged: saved at {saved}, never committed"
                    ))),
                "{status:?}"
            );
            assert_eq!(one(w.events("acknowledged"))["dispatch_id"], did.as_str());
            resume(&mut w);
            let nxt = w.next();
            assert_json_eq!(
                pick(&nxt, &["action", "kind", "dispatch_id"]),
                Json::Arr(["dispatch", kind, again].map(Json::from).to_vec()),
                "{kind}"
            );
            assert_eq!(nxt["attempt"], a["attempt"], "{kind}");
            w.act(&nxt);
            let done = w.run().pop().unwrap();
            assert_eq!(done["outcome"], "complete", "{kind}: {done}");
        }
    }

    /// A read-only kind, a card's review and the run-level evidence and final review: the
    /// acknowledgment saves nothing, and compares and restores the workspace (an evidence
    /// worker's base worktree) as at any handback (H4); the same step is issued again, and the
    /// run completes.
    #[test]
    fn test_acknowledging_a_read_only_kind_restores_its_workspace_and_issues_the_step_again() {
        for (kind, again) in [
            ("review", "c1-a1-review-2"),
            ("evidence", "run-evidence-2"),
            ("final_review", "run-final_review-2"),
        ] {
            // The harness's worker works in the workspace; an evidence worker's is the base
            // worktree.
            let tamper: Tamper = Box::new(|w: &FakeSupervisor, ws: &Path, a: &Json| {
                let at = if a["kind"] == "evidence" {
                    base_wt(w)
                } else {
                    ws.to_path_buf()
                };
                write(&at, &[("README.md", "written by a read-only worker\n")]);
            });
            let (mut w, a) = blocked_at(kind, Some(tamper));
            let did = text(&a["dispatch_id"]).to_string();
            let where_ = if kind == "evidence" {
                base_wt(&w)
            } else {
                w.workspace()
            };
            let before = read_text(&where_.join("README.md"));
            assert_eq!(before, "written by a read-only worker\n", "{kind}");
            acknowledge(&w, &did).ok();
            assert!(
                w.events("violation")
                    .iter()
                    .all(|v| v["by"] != "implementer"),
                "{kind}"
            );
            assert_eq!(run_git(&where_, &["status", "--porcelain"]), "", "{kind}");
            resume(&mut w);
            let nxt = w.next();
            assert_json_eq!(
                pick(&nxt, &["action", "dispatch_id"]),
                Json::Arr(["dispatch", again].map(Json::from).to_vec()),
                "{kind}"
            );
            assert_ne!(
                read_text(&where_.join("README.md")),
                "written by a read-only worker\n",
                "{kind}"
            );
            w.act(&nxt);
            let done = w.run().pop().unwrap();
            assert_eq!(done["outcome"], "complete", "{kind}: {done}");
        }
    }

    // -- round 1 ------------------------------------------------------------------

    /// The census file of the run, `guard/census.jsonl`.
    fn census_path(w: &FakeSupervisor) -> PathBuf {
        run_dir(w).join("guard").join("census.jsonl")
    }

    /// A process recorded for the dispatch is a writer whoever it is: this test's own process,
    /// recorded alive for the dispatch in the census, is an ancestor of the `acknowledge` it
    /// runs, and the acknowledgment is refused naming it, nothing changed (I1).
    #[test]
    fn test_acknowledge_refuses_a_recorded_writer_that_is_its_own_ancestor() {
        let Dead {
            mut w, did, worker, ..
        } = dead(true);
        let (pid, start, me) = me();
        record_call(&w, &worker, "toolu_alive", &[me]);
        resume_guarded(&mut w);
        ends_blocked(&w);
        let before = (checkout(&w), event_count(&w));
        let r = acknowledge(&w, &did);
        assert_eq!(r.code, 1, "{r}");
        assert!(
            r.stderr_text().starts_with(&format!(
                "error: dispatch {did} may still have a writer: pid {pid} (started {start}) \
                 still alive; nothing was changed."
            )),
            "{r}"
        );
        assert_eq!((checkout(&w), event_count(&w)), before);
        assert!(w.events("acknowledged").is_empty());
    }

    /// A census that is there and can't be read now is no gap in the evidence recorded before
    /// the crash: the second look can't see what it records, so the acknowledgment changes
    /// nothing and says so; once the census can be read again it acts (M1).
    #[test]
    fn test_acknowledge_changes_nothing_while_the_census_cant_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let d = blocked_unguarded();
        record_call(&d.w, &d.worker, "toolu_done", &[]);
        let census = census_path(&d.w);
        let mode = fs::metadata(&census).unwrap().permissions();
        fs::set_permissions(&census, fs::Permissions::from_mode(0o000)).unwrap();
        let before = (checkout(&d.w), event_count(&d.w));
        let r = acknowledge(&d.w, &d.did);
        fs::set_permissions(&census, mode).unwrap();
        assert_eq!(r.code, 1, "{r}");
        let stderr = r.stderr_text();
        assert!(
            stderr.starts_with(&format!(
                "error: the census {} can't be read, so what it records for dispatch {} is not \
                 known: ",
                path_str(&census),
                d.did
            )) && stderr.trim_end().ends_with("; nothing was changed"),
            "{r}"
        );
        assert_eq!((checkout(&d.w), event_count(&d.w)), before);
        assert!(d.w.events("acknowledged").is_empty());
        acknowledge(&d.w, &d.did).ok();
        assert_eq!(d.w.events("acknowledged").len(), 1);
    }

    /// The acknowledgment names what its second look could not cover, so the operator's word
    /// is given knowing what it covers: a census line that can't be read, and a mechanism that
    /// answers nothing (an unguarded run has none) (M1).
    #[test]
    fn test_the_acknowledgment_names_what_its_second_look_could_not_cover() {
        let d = blocked_unguarded();
        let census = census_path(&d.w);
        fs::create_dir_all(census.parent().unwrap()).unwrap();
        fs::write(&census, "not a census line\n").unwrap();
        let r = acknowledge(&d.w, &d.did).ok();
        let stdout = r.stdout_text();
        assert!(
            stdout.contains(
                " Its second look could not cover what follows, which the operator's word \
                 covers: the census's line 1 can't be read: a record is lost; the run is \
                 unguarded: no coverage mechanism holds its workers' processes."
            ),
            "{r}"
        );
    }

    /// The acknowledgment takes a block made at a live handback (`source: unaccounted`, no
    /// `recovery_blocked`) as it takes one made in recovery: the worker's edits are saved, and
    /// once the run is relaunched the same step is issued again and the card is accepted (M2).
    #[test]
    fn test_acknowledging_a_block_made_at_a_live_handback_issues_the_step_again() {
        let Dead {
            mut w,
            a,
            did,
            worker,
        } = dead(true);
        append_to_transcript(&w, &worker, &bash_call("toolu_open"));
        let reply = fs::read_to_string(text(&a["reply_file"])).unwrap_or_default();
        crate::common::engine::result(&w, &a, &worker, &reply, &[]);
        let res = result_of(&w, &did);
        assert_json_eq!(
            pick(&res, &["status", "source"]),
            jv(r#"["BLOCKED", "unaccounted"]"#),
            "{res}"
        );
        assert!(w.events("recovery_blocked").is_empty());
        ends_blocked(&w);
        let r = acknowledge(&w, &did).ok();
        let saved = format!("refs/leadhand/{}/leftovers/1", run_id(&w));
        assert!(r.stdout_text().contains(&saved), "{r}");
        assert_eq!(one(w.events("acknowledged"))["dispatch_id"], did.as_str());
        resume_guarded(&mut w);
        let nxt = w.next();
        assert_json_eq!(
            pick(&nxt, &["action", "kind", "dispatch_id"]),
            jv(r#"["dispatch", "implement", "c1-a1-implement-2"]"#)
        );
        w.act(&nxt);
        // The world runs the card loop alone: it ends there, card 1 accepted.
        let done = w.run().pop().unwrap();
        assert_eq!(done["cards"][0]["state"], "accepted", "{done}");
    }

    /// A writer named only by a recorded gap, the record a handback leaves of a process of the
    /// worker's its stop could not end (`Gap::Alive`), here of one the census never recorded:
    /// the second look reads the gaps' processes too, and the acknowledgment is refused naming
    /// it, nothing changed (M2).
    #[test]
    fn test_acknowledge_refuses_a_writer_named_only_by_a_recorded_gap() {
        use std::os::unix::process::CommandExt;
        let Dead {
            w, a, did, worker, ..
        } = dead(true);
        let mut writer = std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = i32::try_from(writer.id()).unwrap();
        let start = start_time(pid).unwrap();
        let alive =
            format!("a process of the worker's is still alive: pid {pid} (started {start})");
        append_event(
            &run_dir(&w),
            "result_recorded",
            [
                ("dispatch_id", Json::from(did.as_str())),
                ("card", a["card"].clone()),
                ("attempt", a["attempt"].clone()),
                ("dispatch_kind", Json::from("implement")),
                ("worker_id", Json::from(worker.as_str())),
                ("status", Json::from("BLOCKED")),
                ("blocked_by", Json::from("environment")),
                ("source", Json::from("unaccounted")),
                (
                    "commit_error",
                    Json::from(format!(
                        "leadhand could not account for every process its worker could have \
                         left writing: {alive}; nothing was staged or committed"
                    )),
                ),
                (
                    "gaps",
                    Json::Arr(vec![Json::object([
                        ("why", Json::from(alive.as_str())),
                        ("process", proc_record(pid, &start)),
                    ])]),
                ),
            ],
        );
        assert!(
            !fs::read_to_string(census_path(&w))
                .unwrap_or_default()
                .contains(&format!("\"pid\":{pid}"))
        );
        ends_blocked(&w);
        let before = (checkout(&w), event_count(&w));
        let r = acknowledge(&w, &did);
        assert_eq!(r.code, 1, "{r}");
        assert!(
            r.stderr_text().starts_with(&format!(
                "error: dispatch {did} may still have a writer: pid {pid} (started {start}) \
                 still alive; nothing was changed."
            )),
            "{r}"
        );
        assert_eq!((checkout(&w), event_count(&w)), before);
        assert_eq!(start_time(pid).as_deref(), Some(start.as_str()));
        writer.kill().unwrap();
        writer.wait().unwrap();
    }

    /// After an acknowledgment, a blocked run's status (and its report) no longer prints the
    /// `acknowledge` command for the dispatch: it says the dispatch was acknowledged, where
    /// its edits were saved, and what to run next (M3).
    #[test]
    fn test_after_an_acknowledgment_the_blocked_runs_status_names_it_and_the_run_to_go_on_with() {
        let d = blocked_unguarded();
        let w = &d.w;
        let did = &d.did;
        let command = format!("acknowledge '{}' --dispatch {did}", path_str(&run_dir(w)));
        assert!(status_lines(w).iter().any(|l| l.contains(&command)));
        acknowledge(w, did).ok();
        let saved = format!("refs/leadhand/{}/leftovers/1", run_id(w));
        // The line (a report's with its "- "), then the binary, then `run` and the run folder.
        let acknowledged = format!(
            "dispatch {did} was acknowledged by the operator: its worker's edits are saved at \
             {saved}, never committed — next: "
        );
        let go_on = format!(" run '{}'", path_str(&run_dir(w)));
        let report = read_text(&w.paths().report);
        for (name, lines) in [
            ("status", status_lines(w)),
            ("report", report.lines().map(str::to_string).collect()),
        ] {
            assert!(
                lines
                    .iter()
                    .all(|l| !l.contains(&command)
                        && !l.contains(&format!("dispatch {did} is blocked"))),
                "{name}: {lines:?}"
            );
            assert!(
                lines
                    .iter()
                    .any(|l| l.contains(&acknowledged) && l.ends_with(&go_on)),
                "{name}: {acknowledged:?} in {lines:?}"
            );
        }
    }

    /// The branch release a run's ending skipped while card 1's implement was blocked.
    fn release_skipped(did: &str) -> String {
        format!(
            "dispatch {did} is blocked until the operator acknowledges it: its checkout stays as \
             found"
        )
    }

    /// Card 1's implement found dead without a report (its worker edited a file), and its
    /// card's branch rewritten meanwhile: the relaunched run ends failed, the dispatch blocked
    /// and the branch release skipped. The world, the dispatch and the tip it started from.
    #[track_caller]
    fn failed_with_a_block() -> (FakeSupervisor, String, String) {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.session("supervisor-1");
        w.start();
        let a = w.next();
        let did = text(&a["dispatch_id"]).to_string();
        w.launch(&a);
        // Its worker edited a file, then died with the session, writing no report.
        write(&w.workspace(), &[("README.md", "edited by the worker\n")]);
        let start_tip = text(&requested(&w, &did)["start_tip"]).to_string();
        let orphan = run_git(
            &w.repo,
            &[
                "commit-tree",
                &format!("{start_tip}^{{tree}}"),
                "-m",
                "rewritten by hand",
            ],
        );
        run_git(
            &w.repo,
            &["update-ref", &format!("refs/heads/{CARD1}"), &orphan],
        );
        resume(&mut w);
        let done = w.next();
        assert_json_eq!(
            pick(&done, &["action", "outcome"]),
            jv(r#"["done", "failed"]"#),
            "{done}"
        );
        assert_eq!(result_of(&w, &did)["source"], "unaccounted");
        assert_eq!(
            w.events("branch_released").pop().unwrap()["reason"],
            release_skipped(&did).as_str()
        );
        (w, did, start_tip)
    }

    /// A run that ended failed while a dispatch was blocked: the acknowledgment saves the
    /// worker's edits aside as for any dispatch, then does the branch release the ending
    /// skipped, under the same lock, and says the run ended and how; nothing is issued again,
    /// and the status no longer prints the `acknowledge` command (M3).
    #[test]
    fn test_acknowledging_a_dispatch_of_a_failed_run_saves_its_edits_and_does_the_skipped_release()
    {
        let (w, did, start_tip) = failed_with_a_block();
        let requests = w.events("dispatch_requested").len();
        let r = acknowledge(&w, &did).ok();
        let saved = format!("refs/leadhand/{}/leftovers/1", run_id(&w));
        // The run worktree is on card 1's branch, not the run's: the release detaches nothing.
        let on_card = format!("the run worktree is on {CARD1}");
        assert_eq!(
            r.stdout_text(),
            format!(
                "dispatch {did} acknowledged: its worker's edits are saved at {saved}, never \
                 committed, and its checkout is back where it started; the run had ended \
                 failed, so nothing is issued again. The branch release its ending skipped is \
                 made, detaching nothing: {on_card}. Its second look could not cover what \
                 follows, which the operator's word covers: the run is unguarded: no coverage \
                 mechanism holds its workers' processes.\n"
            ),
            "{r}"
        );
        assert_eq!(w.branch_tip(CARD1), start_tip);
        let ws = w.workspace();
        assert_eq!(run_git(&ws, &["symbolic-ref", "--short", "HEAD"]), CARD1);
        assert_eq!(run_git(&ws, &["rev-parse", "HEAD"]), start_tip);
        let ack = seq(&one(w.events("acknowledged")));
        let head = w.events("outcome").pop().unwrap()["head"].clone();
        let worktree = w.meta()["workspace"].clone();
        let after = |kind: &str| -> Json {
            one(w
                .events(kind)
                .into_iter()
                .filter(|e| seq(e) > ack)
                .collect())
        };
        assert_json_eq!(
            pick(
                &after("branch_release_started"),
                &["worktree", "branch", "sha"]
            ),
            Json::Arr(vec![worktree.clone(), Json::from(RUN), head.clone()])
        );
        assert_json_eq!(
            pick(
                &after("branch_released"),
                &["worktree", "branch", "sha", "skipped", "reason"]
            ),
            Json::Arr(vec![
                worktree,
                Json::from(RUN),
                head,
                Json::from(true),
                Json::from(on_card.as_str()),
            ])
        );
        let command = format!("acknowledge '{}' --dispatch {did}", path_str(&run_dir(&w)));
        let status = status_lines(&w);
        assert!(status.iter().all(|l| !l.contains(&command)), "{status:?}");
        assert!(
            status.iter().any(|l| l
                == &format!(
                    "dispatch {did} was acknowledged by the operator: its worker's edits are \
                     saved at {saved}, never committed; the run had ended failed, so nothing is \
                     issued again — next: inspect {saved}"
                )),
            "{status:?}"
        );
        assert_eq!(w.next()["action"], "done");
        assert_eq!(w.events("dispatch_requested").len(), requests);
    }

    /// A crash after `acknowledged` was appended and before the wrap-up it opened (recreated by
    /// cutting the log after it): the next acknowledgment finishes that wrap-up, the save as
    /// the first one made it, and records no second acknowledgment; one after it is refused,
    /// acknowledged already (M3).
    #[test]
    fn test_an_acknowledgment_cut_short_before_the_wrap_up_it_opened_is_finished_by_the_next() {
        let (w, did, start_tip) = failed_with_a_block();
        acknowledge(&w, &did).ok();
        let ack = seq(&one(w.events("acknowledged")));
        let events = fs::read_to_string(&w.paths().events).unwrap();
        let kept: String = events
            .lines()
            .take(usize::try_from(ack).unwrap())
            .map(|l| format!("{l}\n"))
            .collect();
        fs::write(&w.paths().events, kept).unwrap();
        assert!(w.events("report_written").iter().all(|e| seq(e) < ack));
        let r = acknowledge(&w, &did).ok();
        let saved = format!("refs/leadhand/{}/leftovers/1", run_id(&w));
        assert!(
            r.stdout_text().starts_with(&format!(
                "dispatch {did} acknowledged: its worker's edits are saved at {saved}, never \
                 committed, and its checkout is back where it started; the run had ended \
                 failed, so nothing is issued again. "
            )),
            "{r}"
        );
        assert_eq!(w.events("acknowledged").len(), 1);
        let found = w.events("violation");
        assert_eq!(found.iter().filter(|v| v["stage"] == "found").count(), 1);
        let released = w.events("branch_released").pop().unwrap();
        assert!(seq(&released) > ack, "{released}");
        assert_ne!(released["reason"], release_skipped(&did).as_str());
        assert!(seq(&w.events("report_written").pop().unwrap()) > ack);
        assert_eq!(w.branch_tip(CARD1), start_tip);
        let again = acknowledge(&w, &did);
        assert_eq!(again.code, 1, "{again}");
        assert!(
            again
                .stderr_text()
                .contains(&format!("dispatch {did} is acknowledged already")),
            "{again}"
        );
    }

    // -- round 2 ------------------------------------------------------------------

    /// Card 1's implement in a guarded run, its worker run to its end (its file written, and
    /// its report unless `step` scripts otherwise), then its supervisor's session died before
    /// its result was recorded. The world, the dispatch and the tip it started from.
    #[track_caller]
    fn guarded_dead_with(step: Step) -> (FakeSupervisor, String, String) {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.session("supervisor-1");
        w.start();
        w.guarded();
        w.script(1, "implement", [step]);
        let a = w.next();
        let did = text(&a["dispatch_id"]).to_string();
        let worker = w.launch(&a);
        w.perform(&a, &worker);
        let start_tip = text(&requested(&w, &did)["start_tip"]).to_string();
        (w, did, start_tip)
    }

    /// The commit a handback of card 1's implement makes, as `git log --format=%B` shows it.
    fn handback_commit(did: &str) -> String {
        format!("implement card 1: Fake work for {did}.\n\nLeadhand-Dispatch: {did}")
    }

    /// Recovery of a dispatch whose worker wrote its report, every process it could have left
    /// writing accounted for: the commit its handback would have made (E1), not a partial-work
    /// one: once, with the step's own subject, the trailer and the intent; the result as the
    /// report has it; one `reconciled` event, the summary (the owner's ruling of 2026-12-13).
    #[test]
    fn test_recovery_of_a_dispatch_that_reported_makes_the_commit_its_handback_would_have() {
        let (mut w, did, start_tip) = guarded_dead_with(Step::default());
        resume_guarded(&mut w);
        let nxt = w.next();
        assert_json_eq!(
            pick(&nxt, &["action", "kind", "dispatch_id"]),
            jv(r#"["dispatch", "review", "c1-a1-review-1"]"#)
        );
        let tip = w.branch_tip(CARD1);
        let res = result_of(&w, &did);
        assert_json_eq!(
            pick(&res, &["status", "source", "committed", "tip"]),
            Json::Arr(["READY", "report", &tip, &tip].map(Json::from).to_vec())
        );
        assert!(res.get("partial_commit").is_none(), "{res}");
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^")]),
            start_tip
        );
        assert_eq!(
            run_git(&w.repo, &["log", "-1", "--format=%B", &tip]),
            handback_commit(&did)
        );
        let intent = read_json(&run_dir(&w).join(format!("dispatches/{did}/commit.json")));
        assert_eq!(intent["head_before"], start_tip.as_str());
        let reconciled = one(w.events("reconciled"));
        assert_eq!(
            reconciled["headline"],
            "Resumed at card 1; card 1's report was found and recorded"
        );
        assert_eq!(run_git(&w.workspace(), &["status", "--porcelain"]), "");
    }

    /// A crash past that commit, before the result is recorded (`after_result_files`): the
    /// next recovery finds the commit by the dispatch's intent and trailer, as a retried
    /// handback does, makes no other, and records it as the result's.
    #[test]
    fn test_a_crash_past_the_commit_recovery_made_for_a_reported_dispatch_is_reconciled() {
        let (mut w, did, start_tip) = guarded_dead_with(Step::default());
        resume_guarded(&mut w);
        let r = w.cli_with(
            &os_args!["next", run_dir(&w)],
            CliOpts {
                crash: Some("after_result_files"),
                ..CliOpts::default()
            },
        );
        assert_eq!(r.code, 97, "{r}");
        let tip = w.branch_tip(CARD1);
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^")]),
            start_tip
        );
        assert!(w.events("result_recorded").is_empty());
        assert_eq!(w.next()["dispatch_id"], "c1-a1-review-1");
        assert_eq!(w.branch_tip(CARD1), tip);
        let res = result_of(&w, &did);
        assert_json_eq!(
            pick(&res, &["status", "committed", "tip"]),
            Json::Arr(["READY", &tip, &tip].map(Json::from).to_vec())
        );
        assert_eq!(
            run_git(&w.repo, &["log", "-1", "--format=%B", &tip]),
            handback_commit(&did)
        );
        assert_eq!(w.events("reconciled").len(), 1);
    }

    /// Recovery of a dispatch whose worker died before its report, every process it could
    /// have left writing accounted for: what it left uncommitted is committed as partial work
    /// (R42), as before the ruling, after its `partial_work` intent, and the card goes on
    /// from that commit.
    #[test]
    fn test_recovery_of_a_dispatch_that_left_no_report_commits_its_partial_work() {
        let (mut w, did, start_tip) = guarded_dead_with(Step {
            crash: Some("before_commit".into()),
            ..Step::default()
        });
        resume_guarded(&mut w);
        let nxt = w.next();
        assert_json_eq!(
            pick(&nxt, &["action", "kind", "dispatch_id"]),
            jv(r#"["dispatch", "continue", "c1-a1-continue-1"]"#)
        );
        let tip = w.branch_tip(CARD1);
        let res = result_of(&w, &did);
        assert_json_eq!(
            pick(&res, &["partial_commit", "tip", "interrupted"]),
            Json::Arr(vec![
                Json::from(tip.as_str()),
                Json::from(tip.as_str()),
                Json::from(true)
            ])
        );
        assert!(res.get("committed").is_none(), "{res}");
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^")]),
            start_tip
        );
        assert_eq!(
            run_git(&w.repo, &["log", "-1", "--format=%B", &tip]),
            format!("{did}: partial work (stopped)\n\nLeadhand-Dispatch: {did}")
        );
        let intents: Vec<Json> = w
            .events("reconciled")
            .into_iter()
            .filter(|e| e.get("stage").is_some_and(|s| s == "partial_work"))
            .collect();
        assert_eq!(one(intents)["dispatch_id"], did.as_str());
    }

    /// The events after the acknowledgment of `did` cut away: a crash right after
    /// `acknowledged` was appended. Its seq.
    fn cut_after_the_acknowledgment(w: &FakeSupervisor) -> i64 {
        let ack = seq(&one(w.events("acknowledged")));
        let events = fs::read_to_string(&w.paths().events).unwrap();
        let kept: String = events
            .lines()
            .take(usize::try_from(ack).unwrap())
            .map(|l| format!("{l}\n"))
            .collect();
        fs::write(&w.paths().events, kept).unwrap();
        ack
    }

    /// After a crash past `acknowledged` on an ending `run` won't resume, before the wrap-up
    /// it opened was made, status says the branch release the ending skipped is still owed,
    /// and names the command that makes it: the same acknowledgment. Once that has run, status
    /// says what it says after any acknowledgment (round 2, D2).
    #[test]
    fn test_status_names_the_release_a_cut_short_acknowledgment_owes_and_the_command_that_makes_it()
    {
        let (w, did, _) = failed_with_a_block();
        acknowledge(&w, &did).ok();
        cut_after_the_acknowledgment(&w);
        let saved = format!("refs/leadhand/{}/leftovers/1", run_id(&w));
        let owed = format!(
            "dispatch {did} was acknowledged by the operator: its worker's edits are saved at \
             {saved}, never committed; the run had ended failed, so nothing is issued again; the \
             branch release its ending skipped is still owed, as the acknowledgment was cut short \
             before it — next: "
        );
        let command = format!(" acknowledge '{}' --dispatch {did}", path_str(&run_dir(&w)));
        let status = status_lines(&w);
        assert!(
            status
                .iter()
                .any(|l| l.starts_with(&owed) && l.ends_with(&command)),
            "{owed:?} in {status:?}"
        );
        acknowledge(&w, &did).ok();
        let status = status_lines(&w);
        assert!(status.iter().all(|l| !l.contains(&command)), "{status:?}");
        assert!(
            status.iter().any(|l| l
                == &format!(
                    "dispatch {did} was acknowledged by the operator: its worker's edits are \
                     saved at {saved}, never committed; the run had ended failed, so nothing is \
                     issued again — next: inspect {saved}"
                )),
            "{status:?}"
        );
    }

    /// A card's review blocked in recovery, its worker having written in the workspace, and
    /// the run then ended failed (the run branch deleted by hand: the relaunch's reconciliation
    /// fails): the acknowledgment compares what the review was given with what it left and
    /// restores it as at any handback (H4, R14'), the workspace and the run's refs alike,
    /// voiding the attempt, before the branch release the ending skipped; nothing is issued
    /// again (round 2, D3).
    #[test]
    fn test_acknowledging_a_read_only_kind_of_a_failed_run_restores_its_workspace_before_the_release()
     {
        let tamper: Tamper = Box::new(|_w: &FakeSupervisor, ws: &Path, _a: &Json| {
            write(ws, &[("README.md", "written by a read-only worker\n")]);
        });
        let (mut w, a) = blocked_at("review", Some(tamper));
        let did = text(&a["dispatch_id"]).to_string();
        let run_ref = format!("refs/heads/{RUN}");
        let run_tip = w.branch_tip(RUN);
        run_git(&w.repo, &["update-ref", "-d", &run_ref]);
        resume(&mut w);
        let done = w.next();
        assert_json_eq!(
            pick(&done, &["action", "outcome"]),
            jv(r#"["done", "failed"]"#),
            "{done}"
        );
        assert_eq!(
            w.events("branch_released").pop().unwrap()["reason"],
            release_skipped(&did).as_str()
        );
        let ws = w.workspace();
        assert_eq!(
            read_text(&ws.join("README.md")),
            "written by a read-only worker\n"
        );
        let requests = w.events("dispatch_requested").len();
        acknowledge(&w, &did).ok();
        assert_eq!(run_git(&ws, &["status", "--porcelain"]), "");
        let mine: Vec<Json> = w
            .events("violation")
            .into_iter()
            .filter(|v| v["dispatch_id"] == did.as_str())
            .collect();
        assert_json_eq!(
            field(&mine, "stage"),
            jv(r#"["found", "restored"]"#),
            "{mine:?}"
        );
        assert_eq!(mine[0]["by"], "check");
        assert!(common::json_in("README.md", &mine[0]["paths"]), "{mine:?}");
        assert_json_eq!(
            mine[0]["refs"][run_ref.as_str()],
            Json::object([("old", Json::from(run_tip.as_str())), ("new", Json::Null)])
        );
        assert_eq!(w.branch_tip(RUN), run_tip);
        let started = w.events("branch_release_started").pop().unwrap();
        assert!(seq(&mine[1]) < seq(&started), "{started}");
        assert_eq!(w.next()["action"], "done");
        assert_eq!(w.events("dispatch_requested").len(), requests);
    }

    /// A process recorded for the dispatch that is no record of one (here its census record
    /// has no start time) can't be looked for: the acknowledgment names it among what its
    /// second look could not cover, never passing over it in silence (round 2, D4).
    #[test]
    fn test_the_acknowledgment_names_a_recorded_process_it_cant_look_for() {
        let d = blocked_unguarded();
        let odd = Json::object([
            ("pid", Json::from(4242)),
            ("start", Json::from("")),
            ("ppid", Json::from(1)),
            ("pgid", Json::from(1)),
            ("sid", Json::from(1)),
        ]);
        record_call(&d.w, &d.worker, "toolu_odd", &[odd]);
        let r = acknowledge(&d.w, &d.did).ok();
        let stdout = r.stdout_text();
        assert!(
            stdout.contains(
                " Its second look could not cover what follows, which the operator's word \
                 covers: the run is unguarded: no coverage mechanism holds its workers' \
                 processes; a process can't be told to be the worker's or not: pid 4242 \
                 (started )."
            ),
            "{r}"
        );
    }
}

/// The `guard` command (spec 1.3, 1.6; design C, D8, E2): Claude Code's hook for the tool
/// calls of a guarded session, run as Claude Code runs it, with the call as JSON on standard
/// input, in the session a guarded launch made: the launch's settings file, its nonce and its
/// plugin folder. The session's `claude` is a stand-in: a shell this test starts and
/// `holder.json` names as the run's supervisor before the shell starts the hook as its child.
/// So the hook's session is the recorded one, and the stand-in's tree holds the hook and what
/// a test starts there alone. What the hook did is read from its exit code, its outputs and
/// the files under `guard/`.
///
/// These tests run in a sandbox when Claude Code runs them and in none on CI, and mean
/// something in both: no process but one a test starts shares the hook's stand-in.
mod guard_hook {
    use std::cell::Cell;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::common::launch_world::snapshot;
    use crate::common::{Group, Spawn, TIMEOUT, hold_lock, start_time, try_run_process};

    /// The session's ID, as Claude Code gives it with every call.
    const SESSION: &str = "11111111-1111-4111-8111-111111111111";
    /// The worker that makes every worker call here: its agent type and ID.
    const WORKER: (&str, &str) = ("leadhand:implementer", "a0000000000000001");

    /// A run a guarded launch started, and its session.
    struct Hooked {
        w: LaunchWorld,
        /// The CLI, as the settings file's exclusion names it.
        cli: String,
        /// `holder.json` as the launch left it.
        holder: Value,
        /// The session's environment: the world's, with the run's variables.
        env: Env,
        /// How many hooks have run.
        calls: Cell<usize>,
        /// The last hook's stand-in `claude`.
        stand_in: Cell<i32>,
    }

    impl Hooked {
        #[track_caller]
        fn new() -> Hooked {
            Hooked::launched(|_| None)
        }

        /// A guarded launch of a world's run, with the operator's Claude Code user settings
        /// `user_settings` gives for the world, which the launch carries over.
        #[track_caller]
        fn launched(user_settings: impl FnOnce(&LaunchWorld) -> Option<String>) -> Hooked {
            let w = LaunchWorld::guarded();
            if let Some(text) = user_settings(&w) {
                let dir = PathBuf::from(w.env.get("CLAUDE_CONFIG_DIR").unwrap());
                fs::create_dir_all(&dir).unwrap();
                write_text(&dir.join("settings.json"), text);
            }
            let plugin = w.tmp.join("plugin");
            fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
            write_text(&plugin.join(".claude-plugin/plugin.json"), "{}\n");
            let r = w.run_with(
                &[OsStr::new("--plugin-dir"), plugin.as_os_str()],
                RunOpts {
                    guarded: true,
                    ..RunOpts::default()
                },
            );
            assert_eq!(r.code, 0, "{r}");
            let settings = value(&w.run_dir.join("guard/settings.json"));
            let exclusion = settings["sandbox"]["excludedCommands"][0].as_str().unwrap();
            let cli = exclusion.strip_suffix(" *").unwrap().to_string();
            let holder = value(&w.paths.holder);
            let mut env = w.env.clone();
            // No probe runs here, so the launch's sandbox folders are never recorded, and
            // where the test runs in a sandbox the hook can't ask one: the test mechanism
            // stands in for the sandbox a launch has after its verdict, holding what the
            // census records alive (a worker's file tools wait for none of the session's
            // processes to run).
            env.set("LEADHAND_RUN_DIR", &w.run_dir)
                .set("LEADHAND_RUN_ID", &w.run_id)
                .set("LEADHAND_TEST_COVERAGE", "covers");
            Hooked {
                w,
                cli,
                holder,
                env,
                calls: Cell::new(0),
                stand_in: Cell::new(0),
            }
        }

        fn guard_dir(&self) -> PathBuf {
            self.w.run_dir.join("guard")
        }

        /// A file under the run's `guard/`.
        fn guard(&self, name: &str) -> PathBuf {
            self.guard_dir().join(name)
        }

        fn census(&self) -> Vec<Value> {
            json_lines(&self.guard("census.jsonl"))
        }

        fn denials(&self) -> Vec<Value> {
            json_lines(&self.guard("denials.jsonl"))
        }

        /// The files in `guard/stamps/`, by name.
        fn stamps(&self) -> Vec<PathBuf> {
            let mut found: Vec<PathBuf> = fs::read_dir(self.guard("stamps"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            found.sort();
            found
        }

        /// The supervisor's call of the CLI's `status`, which the rules approve.
        fn cli_call(&self, id: &str) -> Value {
            let command = format!("{} status", self.cli);
            supervisor("PreToolUse", id, "Bash", bash(&command))
        }

        /// The hook, given `input`, in the session.
        #[track_caller]
        fn call(&self, input: &Value) -> Out {
            self.run(&serde_json::to_vec(input).unwrap(), &self.env, "")
        }

        /// The hook with `stdin` on its standard input and the environment `env`, as the child
        /// of a stand-in for the session's `claude`: a shell that runs `first`, then waits for
        /// `holder.json` to name it as the run's supervisor (the launch's record, with this
        /// test process as its launcher), then starts the hook. 60 s at most.
        #[track_caller]
        fn run(&self, stdin: &[u8], env: &Env, first: &str) -> Out {
            let n = self.calls.get() + 1;
            self.calls.set(n);
            let go = self.w.tmp.join(format!("hook {n} may start"));
            let script = format!(
                "{first}n=0; while [ ! -e \"$1\" ]; do n=$((n + 1)); \
                 if [ \"$n\" -gt 1500 ]; then exit 99; fi; sleep 0.02; done; \
                 \"$0\" guard; status=$?; exit \"$status\""
            );
            let me = i32::try_from(std::process::id()).unwrap();
            let on_spawn = |pid: u32| {
                let pid = i32::try_from(pid).unwrap();
                self.stand_in.set(pid);
                let mut holder = self.holder.clone();
                holder["launcher_pid"] = json!(me);
                holder["launcher_start"] = json!(start_time(me).expect("this process's start"));
                holder["supervisor_pid"] = json!(pid);
                holder["supervisor_start"] = json!(start_time(pid).expect("the stand-in's start"));
                let text = serde_json::to_vec_pretty(&holder).unwrap();
                fs::write(&self.w.paths.holder, text).unwrap();
                fs::write(&go, "").unwrap();
            };
            let bin = crate::common::bin();
            let argv = [
                OsStr::new("/bin/sh"),
                OsStr::new("-c"),
                OsStr::new(&script),
                bin.as_os_str(),
                go.as_os_str(),
            ];
            let spawn = Spawn {
                group: Group::Own,
                on_spawn: Some(&on_spawn),
            };
            let timeout = Duration::from_secs(60);
            match try_run_process(
                &argv,
                env.vars(),
                &self.w.workspace,
                Some(stdin),
                timeout,
                spawn,
            ) {
                Ok(Ok(out)) => out,
                Ok(Err(out)) => panic!("the hook ran past 60 s\n{out}"),
                Err(e) => panic!("the hook's stand-in could not start: {e}"),
            }
        }

        /// The hook run as the child of this test process, with `input`: a session whose
        /// `claude` is whatever `holder.json` names.
        #[track_caller]
        fn direct(&self, input: &Value) -> Out {
            let text = serde_json::to_string(input).unwrap();
            let argv = [OsStr::new("guard")];
            cli_with(&argv, &self.env, &self.w.workspace, Some(&text), TIMEOUT)
        }
    }

    /// A call's hook input: `event` for the call `id` of `tool` with `tool_input`, the
    /// supervisor's.
    fn supervisor(event: &str, id: &str, tool: &str, tool_input: Value) -> Value {
        json!({
            "session_id": SESSION,
            "transcript_path": "/h/.claude/projects/ws/11111111-1111-4111-8111-111111111111.jsonl",
            "cwd": "/ws",
            "permission_mode": "auto",
            "agent_type": "leadhand:supervisor",
            "hook_event_name": event,
            "tool_name": tool,
            "tool_input": tool_input,
            "tool_use_id": id,
        })
    }

    /// `supervisor`'s input, made by the worker `WORKER`.
    fn worker(event: &str, id: &str, tool: &str, tool_input: Value) -> Value {
        let mut v = supervisor(event, id, tool, tool_input);
        v["agent_type"] = json!(WORKER.0);
        v["agent_id"] = json!(WORKER.1);
        v
    }

    /// `v` with `key` set to `value`.
    fn with(mut v: Value, key: &str, value: Value) -> Value {
        v[key] = value;
        v
    }

    /// A Bash call's `tool_input`.
    fn bash(command: &str) -> Value {
        json!({"command": command, "description": "Run it"})
    }

    /// What a Bash call that ran to its end returned.
    fn returned() -> Value {
        json!({
            "stdout": "done\n",
            "stderr": "",
            "interrupted": false,
            "isImage": false,
            "noOutputExpected": false,
        })
    }

    /// A Bash call's PostToolUse input, the worker's.
    fn worker_post(id: &str, command: &str) -> Value {
        let post = worker("PostToolUse", id, "Bash", bash(command));
        with(post, "tool_response", returned())
    }

    #[track_caller]
    fn value(path: &Path) -> Value {
        let bytes = fs::read(path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    /// The JSON lines of `path`; none when it isn't there.
    #[track_caller]
    fn json_lines(path: &Path) -> Vec<Value> {
        match fs::read(path) {
            Ok(bytes) => bytes
                .split(|&b| b == b'\n')
                .filter(|line| !line.is_empty())
                .map(|line| serde_json::from_slice(line).unwrap())
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => panic!("reading {}: {e}", path.display()),
        }
    }

    /// The hook had no objection: exit 0, nothing printed.
    #[track_caller]
    fn passed(r: &Out) {
        assert_eq!(r.code, 0, "{r}");
        assert!(r.stdout.is_empty() && r.stderr.is_empty(), "{r}");
    }

    /// The hook refused the call under `rule`: exit 2, nothing on standard output, and the
    /// rule with its reason on standard error. Returns the reason.
    #[track_caller]
    fn refused(r: &Out, rule: &str) -> String {
        assert_eq!(r.code, 2, "{r}");
        assert!(r.stdout.is_empty(), "{r}");
        let stderr = r.stderr_text();
        let reason = stderr
            .strip_prefix(&format!("refused ({rule}): "))
            .unwrap_or_else(|| panic!("not refused under {rule}\n{r}"));
        reason.trim_end().to_string()
    }

    /// A call the rules have no objection to goes on to Claude Code's own permission flow:
    /// exit 0, nothing printed. The supervisor's leaves nothing behind; a worker's is on the
    /// census before it is let go (E2).
    #[test]
    fn test_a_call_the_rules_pass_goes_on_with_nothing_printed() {
        let h = Hooked::new();
        let before = snapshot(&h.guard_dir());
        let readme = json!({"file_path": path_str(&h.w.workspace.join("README.md"))});
        passed(&h.call(&supervisor("PreToolUse", "toolu_01SUP", "Read", readme)));
        assert_eq!(snapshot(&h.guard_dir()), before);
        passed(&h.call(&worker("PreToolUse", "toolu_01WRK", "Bash", bash("ls"))));
        let census = h.census();
        assert_eq!(census.len(), 1, "{census:?}");
        assert_eq!(census[0]["event"], json!({"kind": "start"}));
        assert_eq!(census[0]["tool_use_id"], "toolu_01WRK");
        assert_eq!(census[0]["agent_id"], WORKER.1);
        assert_eq!(census[0]["launch"], h.holder["launch"]);
        assert!(h.stamps().is_empty());
        assert!(h.denials().is_empty());
    }

    /// A call the rules refuse: exit 2, the rule and its reason on standard error, and one line
    /// more in `denials.jsonl`, with when, who made the call, the tool, the rule, the reason
    /// and the first 200 characters of the call's input (C11). A worker's refused call is on
    /// the census as one that never ran.
    #[test]
    fn test_a_call_the_rules_refuse_exits_2_with_its_reason_and_a_denial_line() {
        let h = Hooked::new();
        let long = bash(&format!("cat /etc/hosts # {}", "x".repeat(300)));
        let call = supervisor("PreToolUse", "toolu_01SUP", "Bash", long.clone());
        let reason = refused(&h.call(&call), "supervisor.bash");
        let denials = h.denials();
        assert_eq!(denials.len(), 1, "{denials:?}");
        let d = &denials[0];
        let keys: Vec<&str> = d.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "agent_id",
                "agent_type",
                "at",
                "input",
                "reason",
                "rule",
                "tool",
                "who"
            ]
        );
        assert!(d["at"].as_f64().is_some_and(|at| at > 0.0), "{d}");
        assert_eq!(d["who"], "supervisor");
        assert_eq!(d["agent_type"], "leadhand:supervisor");
        assert_eq!(d["agent_id"], Value::Null);
        assert_eq!(d["tool"], "Bash");
        assert_eq!(d["rule"], "supervisor.bash");
        assert_eq!(d["reason"], reason.as_str());
        let start: String = serde_json::to_string(&long)
            .unwrap()
            .chars()
            .take(200)
            .collect();
        assert_eq!(d["input"], start.as_str());

        let write = json!({"file_path": "/etc/hosts", "content": "x"});
        let call = worker("PreToolUse", "toolu_01WRK", "Write", write);
        refused(&h.call(&call), "worker.write.path");
        let denials = h.denials();
        assert_eq!(denials.len(), 2, "{denials:?}");
        assert_eq!(denials[1]["who"], "worker");
        assert_eq!(denials[1]["agent_type"], WORKER.0);
        assert_eq!(denials[1]["agent_id"], WORKER.1);
        assert_eq!(denials[1]["tool"], "Write");
        assert_eq!(denials[1]["rule"], "worker.write.path");
        let census = h.census();
        assert_eq!(census.len(), 1, "{census:?}");
        assert_eq!(census[0]["event"], json!({"kind": "refused"}));
        assert_eq!(census[0]["tool_use_id"], "toolu_01WRK");
        assert_eq!(census[0]["tool"], "Write");
        assert!(h.stamps().is_empty());
    }

    /// A call of the CLI the rules approve is allowed outright, rewritten to carry its token
    /// (spec 1.6): one JSON decision on standard output whose `updatedInput` is the call's
    /// input with only the command changed, to the command, a space, `--guard-token`, a space
    /// and the token; and one stamp more, named by the token's SHA-256, holding the call.
    #[test]
    fn test_an_approved_cli_call_is_allowed_rewritten_with_its_token_and_leaves_its_stamp() {
        let h = Hooked::new();
        let command = format!("{} status", h.cli);
        let mut call = h.cli_call("toolu_01CLI");
        call["tool_input"]["timeout"] = json!(120000);
        let tool_input = call["tool_input"].clone();
        let before = now();
        let r = h.call(&call);
        let after = now();
        assert_eq!(r.code, 0, "{r}");
        assert!(r.stderr.is_empty(), "{r}");
        assert_eq!(r.stdout_text().lines().count(), 1, "{r}");
        let out: Value = serde_json::from_slice(&r.stdout).unwrap();
        assert_eq!(out.as_object().unwrap().len(), 1, "{out}");
        let decision = &out["hookSpecificOutput"];
        assert_eq!(decision["hookEventName"], "PreToolUse");
        assert_eq!(decision["permissionDecision"], "allow");
        let rewritten = decision["updatedInput"]["command"].as_str().unwrap();
        let token = rewritten
            .strip_prefix(&format!("{command} --guard-token "))
            .unwrap_or_else(|| panic!("{rewritten}"));
        assert!(
            token.len() == 64
                && token
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "{token}"
        );
        assert_eq!(
            decision["updatedInput"],
            with(tool_input, "command", json!(rewritten))
        );

        let stamps = h.stamps();
        assert_eq!(stamps.len(), 1, "{stamps:?}");
        let digest: String = Sha256::digest(token.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(stamps[0], h.guard("stamps").join(format!("{digest}.json")));
        let mode = fs::metadata(&stamps[0]).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let stamp = value(&stamps[0]);
        assert_eq!(
            with(stamp.clone(), "at", Value::Null),
            json!({
                "tool_use_id": "toolu_01CLI",
                "run_id": h.w.run_id,
                "launch": h.holder["launch"],
                "session_id": SESSION,
                "argv": [h.cli, "status"],
                "at": null,
            })
        );
        let at = stamp["at"].as_f64().unwrap();
        assert!(before - 1.0 <= at && at <= after + 1.0, "{at}");
        assert!(!fs::read_to_string(&stamps[0]).unwrap().contains(token));
        assert!(h.denials().is_empty());
    }

    /// Only a launch registers the hook, and it sets both of the run's variables: a call
    /// without either, or with either empty, is refused (R20), and leaves no stamp.
    #[test]
    fn test_without_both_run_variables_every_call_is_refused() {
        let h = Hooked::new();
        let call = serde_json::to_vec(&h.cli_call("toolu_01CLI")).unwrap();
        for (name, env) in [
            ("LEADHAND_RUN_DIR", h.env.without("LEADHAND_RUN_DIR")),
            ("LEADHAND_RUN_ID", h.env.without("LEADHAND_RUN_ID")),
            ("LEADHAND_RUN_DIR", h.env.with("LEADHAND_RUN_DIR", "")),
            ("LEADHAND_RUN_ID", h.env.with("LEADHAND_RUN_ID", "")),
        ] {
            let r = h.run(&call, &env, "");
            let reason = refused(&r, "session.unknown");
            assert!(
                reason.starts_with(&format!("the session has no {name}: ")),
                "{r}"
            );
        }
        assert!(h.stamps().is_empty());
    }

    /// The session must be the one the launcher recorded (spec 1.3): with no `holder.json`,
    /// with one that names a supervisor that is gone, or one that names a live process that
    /// isn't the hook's ancestor, every call is refused as a call from no session a guarded
    /// launch started (`session.unknown`), and no stamp is written.
    #[test]
    fn test_a_session_the_launcher_did_not_record_is_refused() {
        let h = Hooked::new();
        let call = h.cli_call("toolu_01CLI");
        let not_recorded = "this session is not the one the launcher recorded for this run";
        fs::remove_file(&h.w.paths.holder).unwrap();
        let reason = refused(&h.direct(&call), "session.unknown");
        assert!(reason.starts_with(not_recorded), "{reason}");
        let sleeper = || {
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        };
        let mut gone = sleeper();
        let gone_pid = i32::try_from(gone.id()).unwrap();
        let gone_start = start_time(gone_pid).unwrap();
        gone.kill().unwrap();
        gone.wait().unwrap();
        let mut other = sleeper();
        let other_pid = i32::try_from(other.id()).unwrap();
        let other_start = start_time(other_pid).unwrap();
        for (pid, start) in [(gone_pid, gone_start), (other_pid, other_start)] {
            let mut holder = h.holder.clone();
            holder["supervisor_pid"] = json!(pid);
            holder["supervisor_start"] = json!(start);
            fs::write(&h.w.paths.holder, serde_json::to_vec(&holder).unwrap()).unwrap();
            let reason = refused(&h.direct(&call), "session.unknown");
            assert!(reason.starts_with(not_recorded), "{reason}");
        }
        other.kill().unwrap();
        other.wait().unwrap();
        assert!(h.stamps().is_empty());
    }

    /// The session's settings file missing, unreadable or not JSON, `run.json` unreadable,
    /// and the stamp folder not writable: each refuses the call (`guard.failed`), and leaves
    /// no stamp. With each put back, the same call is approved.
    #[test]
    fn test_settings_run_json_or_a_stamp_folder_it_cant_use_refuse_and_leave_no_stamp() {
        let h = Hooked::new();
        let call = h.cli_call("toolu_01CLI");
        let check = |what: &str| {
            let reason = refused(&h.call(&call), "guard.failed");
            assert!(h.stamps().is_empty(), "{what}: {reason}");
        };
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions();
        let set_mode = |path: &Path, bits: u32| {
            fs::set_permissions(path, fs::Permissions::from_mode(bits)).unwrap();
        };
        let settings = h.guard("settings.json");
        let text = fs::read(&settings).unwrap();
        fs::remove_file(&settings).unwrap();
        check("no settings file");
        fs::write(&settings, &text).unwrap();
        let was = mode(&settings);
        set_mode(&settings, 0o000);
        check("an unreadable settings file");
        fs::set_permissions(&settings, was).unwrap();
        fs::write(&settings, "{\"sandbox\": ").unwrap();
        check("a settings file that isn't JSON");
        fs::write(&settings, &text).unwrap();
        let run_json = &h.w.paths.run_json;
        let was = mode(run_json);
        set_mode(run_json, 0o000);
        check("an unreadable run.json");
        fs::set_permissions(run_json, was).unwrap();
        let stamps = h.guard("stamps");
        let was = mode(&stamps);
        set_mode(&stamps, 0o500);
        check("a stamp folder that can't be written");
        fs::set_permissions(&stamps, was).unwrap();
        let r = h.call(&call);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(h.stamps().len(), 1);
    }

    /// Input the hook can't read is refused with a reason, exit 2 and never another code
    /// (Review Focus 1): nothing, `[]`, `{}`, a `tool_input` that is text, 5 MB of JSON, and
    /// bytes that aren't UTF-8. Each refusal is logged: input that is no hook call as
    /// `session.unknown`, and input past the guard's 4 MiB, which it fails to take, as
    /// `guard.failed`.
    #[test]
    fn test_input_it_cant_read_is_refused_with_a_reason() {
        let h = Hooked::new();
        let mut big = h.cli_call("toolu_01BIG");
        big["tool_input"]["description"] = json!("a".repeat(5_000_000));
        let text_input = with(h.cli_call("toolu_01TXT"), "tool_input", json!("ls"));
        let inputs: [(&str, Vec<u8>, &str); 6] = [
            ("nothing", Vec::new(), "session.unknown"),
            ("[]", b"[]".to_vec(), "session.unknown"),
            ("{}", b"{}".to_vec(), "session.unknown"),
            (
                "text",
                serde_json::to_vec(&text_input).unwrap(),
                "session.unknown",
            ),
            ("5 MB", serde_json::to_vec(&big).unwrap(), "guard.failed"),
            (
                "not UTF-8",
                b"{\"session_id\": \"\xff\xfe\"}".to_vec(),
                "session.unknown",
            ),
        ];
        for (n, (what, stdin, rule)) in inputs.iter().enumerate() {
            let r = h.run(stdin, &h.env, "");
            let reason = refused(&r, rule);
            assert!(
                reason.starts_with("the hook input can't be read: "),
                "{what}: {r}"
            );
            assert_eq!(h.denials().len(), n + 1, "{what}");
        }
        assert!(h.stamps().is_empty());
    }

    /// A panic in the hook is a refusal (`guard.failed`) like any other failure, logged, with
    /// no stamp: the testing build's `LEADHAND_TEST_GUARD_PANIC` makes it panic where it would
    /// decide the call.
    #[test]
    fn test_a_panic_in_the_guard_is_a_refusal() {
        let h = Hooked::new();
        let env = h.env.with("LEADHAND_TEST_GUARD_PANIC", "1");
        let call = serde_json::to_vec(&h.cli_call("toolu_01CLI")).unwrap();
        let reason = refused(&h.run(&call, &env, ""), "guard.failed");
        assert!(reason.starts_with("the guard panicked: "), "{reason}");
        assert!(h.stamps().is_empty());
        let denials = h.denials();
        assert_eq!(denials.len(), 1, "{denials:?}");
        assert_eq!(denials[0]["rule"], "guard.failed");
    }

    /// A panic where the hook gives the answer it decided is a refusal too (`guard.failed`,
    /// exit 2, nothing on standard output), logged, whatever that answer was: the testing
    /// build's `LEADHAND_TEST_GUARD_PANIC=finish` makes it panic there, for a call the rules
    /// pass, one they approve and one they refuse.
    #[test]
    fn test_a_panic_while_the_guard_gives_its_answer_is_a_refusal() {
        let h = Hooked::new();
        let env = h.env.with("LEADHAND_TEST_GUARD_PANIC", "finish");
        let readme = json!({"file_path": path_str(&h.w.workspace.join("README.md"))});
        let write = json!({"file_path": "/etc/hosts", "content": "x"});
        let calls = [
            supervisor("PreToolUse", "toolu_01SUP", "Read", readme),
            h.cli_call("toolu_01CLI"),
            worker("PreToolUse", "toolu_01WRK", "Write", write),
        ];
        for call in &calls {
            let r = h.run(&serde_json::to_vec(call).unwrap(), &env, "");
            let reason = refused(&r, "guard.failed");
            assert_eq!(
                reason,
                "the guard panicked: LEADHAND_TEST_GUARD_PANIC is finish"
            );
        }
        let denials = h.denials();
        assert_eq!(denials.len(), 3, "{denials:?}");
        assert!(
            denials.iter().all(|d| d["rule"] == "guard.failed"),
            "{denials:?}"
        );
    }

    /// A managed policy source that appeared after the launch (here a managed MCP
    /// configuration) can't be verified: every call is refused (`policy.changed`, spec 1.7),
    /// the supervisor's approved CLI call, a worker's call and an end event alike.
    #[test]
    fn test_a_managed_source_that_appeared_since_the_launch_refuses_every_call() {
        let h = Hooked::new();
        let folder = h.w.tmp.join("managed/ClaudeCode");
        fs::create_dir_all(&folder).unwrap();
        write_text(&folder.join("managed-mcp.json"), "{}\n");
        let calls = [
            h.cli_call("toolu_01CLI"),
            worker("PreToolUse", "toolu_01WRK", "Bash", bash("ls")),
            worker_post("toolu_01WRK", "ls"),
        ];
        for call in &calls {
            let reason = refused(&h.call(call), "policy.changed");
            assert!(reason.contains("managed MCP configuration"), "{reason}");
        }
        assert!(h.stamps().is_empty());
        assert_eq!(h.denials().len(), 3);
        let census = h.census();
        assert_eq!(census.len(), 2, "{census:?}");
        assert_eq!(census[0]["event"], json!({"kind": "refused"}));
        assert_eq!(
            census[1]["event"],
            json!({"kind": "ended", "outcome": {"kind": "succeeded"}})
        );
    }

    /// An end event decides nothing, so a worker's call's end goes on the census before the
    /// session's settings and the managed policy are checked: a policy that changed while the
    /// call ran still refuses (`policy.changed`, exit 2), and so do settings that can't be read
    /// (`guard.failed`), yet the call's end, its failure and Claude Code's denial are each on
    /// the census.
    #[test]
    fn test_a_workers_end_is_on_the_census_though_the_checks_refuse_it() {
        let h = Hooked::new();
        passed(&h.call(&worker("PreToolUse", "toolu_01A", "Bash", bash("ls"))));
        let test = bash("cargo test");
        passed(&h.call(&worker("PreToolUse", "toolu_01B", "Bash", test.clone())));
        passed(&h.call(&worker("PreToolUse", "toolu_01D", "Bash", bash("pwd"))));
        let mcp = h.w.tmp.join("managed/ClaudeCode/managed-mcp.json");
        fs::create_dir_all(mcp.parent().unwrap()).unwrap();
        write_text(&mcp, "{}\n");
        let failure = worker("PostToolUseFailure", "toolu_01B", "Bash", test);
        let failure = with(failure, "error", json!("Exit code 1\n\nfailed"));
        let denied = worker(
            "PermissionDenied",
            "toolu_01C",
            "Bash",
            bash("curl example.com"),
        );
        let ends = [
            worker_post("toolu_01A", "ls"),
            with(failure, "is_interrupt", json!(false)),
            with(denied, "reason", json!("Denied by auto mode")),
        ];
        for end in &ends {
            let reason = refused(&h.call(end), "policy.changed");
            assert!(reason.contains("managed MCP configuration"), "{reason}");
        }
        fs::remove_file(&mcp).unwrap();
        write_text(&h.guard("settings.json"), "not json\n");
        let reason = refused(&h.call(&worker_post("toolu_01D", "pwd")), "guard.failed");
        assert!(reason.contains("settings.json"), "{reason}");
        let census = h.census();
        let seen: Vec<(&str, &Value)> = census
            .iter()
            .map(|l| (l["tool_use_id"].as_str().unwrap(), &l["event"]))
            .collect();
        let succeeded = json!({"kind": "ended", "outcome": {"kind": "succeeded"}});
        let failed =
            json!({"kind": "ended", "outcome": {"kind": "failed", "exit": 1, "interrupt": false}});
        assert_eq!(
            seen,
            [
                ("toolu_01A", &json!({"kind": "start"})),
                ("toolu_01B", &json!({"kind": "start"})),
                ("toolu_01D", &json!({"kind": "start"})),
                ("toolu_01A", &succeeded),
                ("toolu_01B", &failed),
                ("toolu_01C", &json!({"kind": "permission_denied"})),
                ("toolu_01D", &succeeded),
            ]
        );
        assert_eq!(h.denials().len(), 4);
    }

    /// The policy is checked against what the launch verified it against, as the launch
    /// recorded it (`guard/policy-basis.json`), never against the hook's own environment, which
    /// can differ from the launcher's: Claude Code's folder that only the carried `env` names
    /// is still checked, and a policy a server delivered there since the launch refuses the
    /// call (`policy.changed`).
    #[test]
    fn test_the_policy_is_checked_in_the_folder_only_the_carried_env_names() {
        let h = Hooked::launched(|w| {
            let dir = w.tmp.join("carried claude");
            fs::create_dir_all(&dir).unwrap();
            Some(json!({"env": {"CLAUDE_CONFIG_DIR": path_str(&dir)}}).to_string())
        });
        let dir = h.w.tmp.join("carried claude");
        assert_ne!(h.env.get("CLAUDE_CONFIG_DIR"), Some(dir.as_os_str()));
        let readme = json!({"file_path": path_str(&h.w.workspace.join("README.md"))});
        let call = supervisor("PreToolUse", "toolu_01SUP", "Read", readme);
        passed(&h.call(&call));
        let cache = dir.join("policy-limits.json");
        write_text(&cache, "{}\n");
        let reason = refused(&h.call(&call), "policy.changed");
        assert!(reason.contains(path_str(&cache)), "{reason}");
        assert!(reason.contains("a server delivered"), "{reason}");
    }

    /// Nor does a variable that only the hook's environment has refuse anything, though the
    /// launch would have refused it (`CLAUDE_CODE_PROJECT_DIR_NAME`): calls go on as the
    /// launch's record has them.
    #[test]
    fn test_a_variable_only_the_hooks_environment_has_refuses_nothing() {
        let h = Hooked::new();
        let env = h.env.with("CLAUDE_CODE_PROJECT_DIR_NAME", "work");
        let readme = json!({"file_path": path_str(&h.w.workspace.join("README.md"))});
        let calls = [
            supervisor("PreToolUse", "toolu_01SUP", "Read", readme),
            worker("PreToolUse", "toolu_01WRK", "Bash", bash("ls")),
        ];
        for call in &calls {
            passed(&h.run(&serde_json::to_vec(call).unwrap(), &env, ""));
        }
        assert!(h.denials().is_empty());
    }

    /// A policy record that is missing, or that isn't JSON, can't be checked against: the call
    /// is refused (`guard.failed`), naming it, and logged.
    #[test]
    fn test_a_missing_or_unreadable_policy_record_refuses_the_call() {
        let h = Hooked::new();
        let record = h.guard("policy-basis.json");
        fs::remove_file(&record).unwrap();
        let reason = refused(&h.call(&h.cli_call("toolu_01CLI")), "guard.failed");
        assert!(reason.contains(path_str(&record)), "{reason}");
        write_text(&record, "not json\n");
        let reason = refused(&h.call(&h.cli_call("toolu_01CLJ")), "guard.failed");
        assert!(reason.contains(path_str(&record)), "{reason}");
        assert!(h.stamps().is_empty());
        let denials = h.denials();
        assert_eq!(denials.len(), 2, "{denials:?}");
        assert!(
            denials.iter().all(|d| d["rule"] == "guard.failed"),
            "{denials:?}"
        );
    }

    /// The supervisor's end events write nothing for a call that isn't the pending launch
    /// probe's (D8), and there is none pending here.
    #[test]
    fn test_a_posttooluse_for_any_command_but_the_pending_probe_writes_nothing() {
        let h = Hooked::new();
        let before = snapshot(&h.guard_dir());
        let next = bash(&format!("{} next", h.cli));
        let post = supervisor("PostToolUse", "toolu_01NXT", "Bash", next.clone());
        passed(&h.call(&with(post, "tool_response", returned())));
        let failure = supervisor("PostToolUseFailure", "toolu_01NXT", "Bash", next);
        let failure = with(failure, "error", json!("Exit code 1\n\nno"));
        passed(&h.call(&with(failure, "is_interrupt", json!(false))));
        assert_eq!(snapshot(&h.guard_dir()), before);
    }

    /// Each event of a worker's calls is on the census, in order, each line numbered after the
    /// last (E2): a start before the call is let go, its end with the call's outcome, the
    /// guard's refusal and Claude Code's denial of calls that never ran, and the start of the
    /// worker's hand-back.
    #[test]
    fn test_the_census_records_each_event_of_a_workers_calls_in_order() {
        let h = Hooked::new();
        passed(&h.call(&worker("PreToolUse", "toolu_01A", "Bash", bash("ls"))));
        passed(&h.call(&worker_post("toolu_01A", "ls")));
        let test = bash("cargo test");
        passed(&h.call(&worker("PreToolUse", "toolu_01B", "Bash", test.clone())));
        let failure = worker("PostToolUseFailure", "toolu_01B", "Bash", test);
        let failure = with(failure, "error", json!("Exit code 1\n\nfailed"));
        passed(&h.call(&with(failure, "is_interrupt", json!(false))));
        let write = json!({"file_path": "/etc/hosts", "content": "x"});
        let call = worker("PreToolUse", "toolu_01C", "Write", write);
        refused(&h.call(&call), "worker.write.path");
        let denied = worker(
            "PermissionDenied",
            "toolu_01D",
            "Bash",
            bash("curl example.com"),
        );
        passed(&h.call(&with(denied, "reason", json!("Denied by auto mode"))));
        let handback = json!({"message": "done"});
        let call = worker("PreToolUse", "toolu_01E", "SubagentHandback", handback);
        passed(&h.call(&call));
        let census = h.census();
        let seen: Vec<(u64, &str, &str, &Value)> = census
            .iter()
            .map(|l| {
                let id = l["tool_use_id"].as_str().unwrap();
                (
                    l["seq"].as_u64().unwrap(),
                    id,
                    l["tool"].as_str().unwrap(),
                    &l["event"],
                )
            })
            .collect();
        let failed =
            json!({"kind": "ended", "outcome": {"kind": "failed", "exit": 1, "interrupt": false}});
        assert_eq!(
            seen,
            [
                (1, "toolu_01A", "Bash", &json!({"kind": "start"})),
                (
                    2,
                    "toolu_01A",
                    "Bash",
                    &json!({"kind": "ended", "outcome": {"kind": "succeeded"}})
                ),
                (3, "toolu_01B", "Bash", &json!({"kind": "start"})),
                (4, "toolu_01B", "Bash", &failed),
                (5, "toolu_01C", "Write", &json!({"kind": "refused"})),
                (
                    6,
                    "toolu_01D",
                    "Bash",
                    &json!({"kind": "permission_denied"})
                ),
                (
                    7,
                    "toolu_01E",
                    "SubagentHandback",
                    &json!({"kind": "start"})
                ),
            ]
        );
        for line in &census {
            assert_eq!(line["launch"], h.holder["launch"], "{line}");
            assert_eq!(line["agent_id"], WORKER.1, "{line}");
            assert_eq!(line["procs"], json!([]), "{line}");
            assert!(line["at"].as_f64().is_some(), "{line}");
        }
    }

    /// A census line the hook can't write refuses the call it would have recorded
    /// (`guard.failed`); at an end event, which can't stop a call that already ran, the hook
    /// still fails and logs it (ruling 5).
    #[test]
    fn test_a_census_line_it_cant_write_refuses_the_call() {
        let h = Hooked::new();
        fs::create_dir(h.guard("census.jsonl")).unwrap();
        let call = worker("PreToolUse", "toolu_01A", "Bash", bash("ls"));
        let reason = refused(&h.call(&call), "guard.failed");
        assert!(reason.contains("census.jsonl"), "{reason}");
        refused(&h.call(&worker_post("toolu_01A", "ls")), "guard.failed");
        let rules: Vec<Value> = h.denials().iter().map(|d| d["rule"].clone()).collect();
        assert_eq!(rules, [json!("guard.failed"), json!("guard.failed")]);
    }

    /// The census line waits for the run's state lock with a deadline of its own, before
    /// Claude Code's 10 s timeout (ruling 4): a hold of about a second is waited out and the
    /// line written; a hold past the deadline refuses the call, naming the lock, in time.
    #[test]
    fn test_the_census_waits_out_a_short_hold_of_the_state_lock_and_refuses_a_long_one() {
        let h = Hooked::new();
        let held = hold_lock(&h.w.paths.state_lock);
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            drop(held);
        });
        let began = Instant::now();
        passed(&h.call(&worker("PreToolUse", "toolu_01A", "Bash", bash("ls"))));
        let took = began.elapsed();
        release.join().unwrap();
        assert!(took >= Duration::from_millis(900), "{took:?}");
        assert_eq!(h.census().len(), 1);

        let held = hold_lock(&h.w.paths.state_lock);
        let began = Instant::now();
        let r = h.call(&worker("PreToolUse", "toolu_01B", "Bash", bash("ls")));
        let took = began.elapsed();
        drop(held);
        let reason = refused(&r, "guard.failed");
        assert!(reason.contains("state.lock"), "{reason}");
        assert!(
            took >= Duration::from_secs(7) && took < Duration::from_secs(10),
            "{took:?}"
        );
        assert_eq!(h.census().len(), 1);
        assert_eq!(h.denials().len(), 1);
    }

    /// A worker's Bash call of the CLI runs outside the sandbox for any caller (the
    /// exclusion's), so the rules refuse it (`worker.bash.cli`): on the census it is a call
    /// that never ran, with no start, and no stamp is written (ruling 6).
    #[test]
    fn test_a_workers_call_of_the_cli_is_refused_and_on_the_census_as_never_run() {
        let h = Hooked::new();
        let command = format!("{} status", h.cli);
        let call = worker("PreToolUse", "toolu_01CLI", "Bash", bash(&command));
        refused(&h.call(&call), "worker.bash.cli");
        let census = h.census();
        assert_eq!(census.len(), 1, "{census:?}");
        assert_eq!(census[0]["event"], json!({"kind": "refused"}));
        assert_eq!(census[0]["tool_use_id"], "toolu_01CLI");
        assert!(h.stamps().is_empty());
    }

    /// The paths a worker's Read may not reach come from the settings file's `denyRead`
    /// (ruling 8): leadhand's own entries and the operator's carried plain paths deny, and a
    /// carried pattern, which the hook can't apply to a path, is left to the sandbox, so it
    /// denies no Read where it would otherwise deny them all.
    #[test]
    fn test_a_carried_deny_read_pattern_is_left_to_the_sandbox_and_a_carried_path_denies() {
        let h = Hooked::launched(|w| {
            let secret = w.tmp.join("secret dir");
            fs::create_dir(&secret).unwrap();
            write_text(&secret.join("key.txt"), "SECRET\n");
            let pattern = format!("{}/*.pem", path_str(&w.tmp));
            let deny = json!([path_str(&secret), pattern]);
            Some(json!({"sandbox": {"filesystem": {"denyRead": deny}}}).to_string())
        });
        let settings = value(&h.guard("settings.json"));
        let pattern = json!(format!("{}/*.pem", path_str(&h.w.tmp)));
        let deny = settings["sandbox"]["filesystem"]["denyRead"]
            .as_array()
            .unwrap();
        assert!(deny.contains(&pattern), "{deny:?}");
        let read = |id: &str, path: &Path| {
            worker(
                "PreToolUse",
                id,
                "Read",
                json!({"file_path": path_str(path)}),
            )
        };
        let secret = h.w.tmp.join("secret dir/key.txt");
        refused(&h.call(&read("toolu_01A", &secret)), "worker.read.denied");
        let readme = h.w.workspace.join("README.md");
        passed(&h.call(&read("toolu_01B", &readme)));
        let settings = h.guard("settings.json");
        refused(&h.call(&read("toolu_01C", &settings)), "worker.read.denied");
    }

    /// The link race: a worker's file tools run in `claude`,
    /// outside the sandbox, after the checks; a process its calls left running could put a link
    /// on the path in between. While one is, the census records it (the line of its background
    /// call's end lists it, as the hook writes that line) and the worker's Read, Write and Edit
    /// are refused, each naming it and the two ways on: stop it, or use Bash. NotebookEdit,
    /// which no worker's agent file lists, is refused either way. Once it has ended, the same
    /// calls go on. A Bash call doesn't wait: the sandbox applies there.
    #[test]
    fn test_a_workers_file_calls_wait_for_the_processes_its_calls_left_running() {
        let h = Hooked::new();
        // What the worker's background call left running: a `sleep` of the test's, which the
        // census line of that call's end lists.
        let mut sleep = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = i32::try_from(sleep.id()).unwrap();
        let start = start_time(pid).expect("the sleep's start");
        let ended = json!({
            "seq": 1,
            "at": 1_797_038_463.25,
            "launch": h.holder["launch"],
            "agent_id": WORKER.1,
            "tool_use_id": "toolu_01BG",
            "tool": "Bash",
            "event": {"kind": "ended", "outcome": {"kind": "failed", "exit": null, "interrupt": false}},
            "procs": [{"pid": pid, "start": start, "ppid": pid, "pgid": pid, "sid": pid}],
        });
        write_text(&h.guard("census.jsonl"), format!("{ended}\n"));
        let readme = h.w.workspace.join("README.md");
        let path = path_str(&readme);
        let calls = [
            ("Read", json!({"file_path": path})),
            ("Write", json!({"file_path": path, "content": "x\n"})),
            (
                "Edit",
                json!({"file_path": path, "old_string": "a", "new_string": "b", "replace_all": false}),
            ),
        ];
        let notebook = || {
            let input = json!({"notebook_path": path, "new_source": "x"});
            worker("PreToolUse", "toolu_01NB", "NotebookEdit", input)
        };
        let reason = format!(
            "pid {pid} (started {start}), which a call of this session started, is still running. \
             While one may be, a worker's Read, Write, Edit and NotebookEdit are refused: it \
             could put a link on the file's path after this check. Stop it (`kill {pid}`) and \
             call again, or do this with Bash, where the sandbox applies"
        );
        for (n, (tool, input)) in calls.iter().enumerate() {
            let call = worker("PreToolUse", &format!("toolu_01R{n}"), tool, input.clone());
            assert_eq!(
                refused(&h.call(&call), "worker.file.alive"),
                reason,
                "{tool}"
            );
        }
        refused(&h.call(&notebook()), "worker.tool");
        let bash_call = worker("PreToolUse", "toolu_01B", "Bash", bash("ls"));
        passed(&h.call(&bash_call));
        let denials = h.denials();
        let rules: Vec<&str> = denials
            .iter()
            .map(|d| d["rule"].as_str().unwrap())
            .collect();
        assert_eq!(
            rules,
            [
                "worker.file.alive",
                "worker.file.alive",
                "worker.file.alive",
                "worker.tool"
            ]
        );
        sleep.kill().unwrap();
        sleep.wait().unwrap();
        // The earlier process is gone, but the new Bash call may not even have
        // started its shell yet. Its own end is needed before the file calls.
        let read = worker("PreToolUse", "toolu_01R3", "Read", calls[0].1.clone());
        refused(&h.call(&read), "worker.file.alive");
        passed(&h.call(&worker_post("toolu_01B", "ls")));
        for (n, (tool, input)) in calls.iter().enumerate() {
            let call = worker("PreToolUse", &format!("toolu_01P{n}"), tool, input.clone());
            passed(&h.call(&call));
        }
        refused(&h.call(&notebook()), "worker.tool");
        // A refused call is on the census as one that never ran; one that went on, started.
        let seen: Vec<(String, Value)> = h
            .census()
            .iter()
            .map(|l| {
                (
                    l["tool_use_id"].as_str().unwrap().to_string(),
                    l["event"].clone(),
                )
            })
            .collect();
        let refused_line = json!({"kind": "refused"});
        let start_line = json!({"kind": "start"});
        let want: Vec<(String, Value)> = [
            ("toolu_01BG", &ended["event"]),
            ("toolu_01R0", &refused_line),
            ("toolu_01R1", &refused_line),
            ("toolu_01R2", &refused_line),
            ("toolu_01NB", &refused_line),
            ("toolu_01B", &start_line),
            ("toolu_01R3", &refused_line),
            (
                "toolu_01B",
                &json!({"kind":"ended", "outcome":{"kind":"succeeded"}}),
            ),
            ("toolu_01P0", &start_line),
            ("toolu_01P1", &start_line),
            ("toolu_01P2", &start_line),
            ("toolu_01NB", &refused_line),
        ]
        .into_iter()
        .map(|(id, event)| (id.to_string(), event.clone()))
        .collect();
        assert_eq!(seen, want);
    }

    /// The live processes a worker's call has when it ends, and when the worker hands back,
    /// are on its census lines (E2): each live sandboxed process below the session's `claude`
    /// but the hook and its ancestors. Here a `sleep` the stand-in started in a sandbox: one
    /// that allows everything where this test runs in none (`sandbox-exec` can start one only
    /// there), and the test's own where it runs in one.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_a_workers_live_sandboxed_process_is_on_the_lines_of_its_ends() {
        let h = Hooked::new();
        let calls = [
            worker_post("toolu_01A", "sleep 30 &"),
            worker(
                "PreToolUse",
                "toolu_01B",
                "SubagentHandback",
                json!({"message": "done"}),
            ),
        ];
        for (n, call) in calls.iter().enumerate() {
            let ready = h.w.tmp.join(format!("sleep {n} is sandboxed"));
            let pid_file = h.w.tmp.join(format!("sleep {n}.pid"));
            let first = format!(
                r#"ready={ready}; inner='echo ready > "$1"; exec /bin/sleep 30'
profile='(version 1)(allow default)'
if /usr/bin/sandbox-exec -p "$profile" /usr/bin/true 2>/dev/null; then
  /usr/bin/sandbox-exec -p "$profile" /bin/sh -c "$inner" sh "$ready" </dev/null >/dev/null 2>&1 &
else
  /bin/sh -c "$inner" sh "$ready" </dev/null >/dev/null 2>&1 &
fi
bg=$!; trap 'kill "$bg"' EXIT; echo "$bg" > {pid_file}
m=0; while [ ! -e "$ready" ]; do m=$((m + 1)); if [ "$m" -gt 1500 ]; then exit 98; fi; sleep 0.02; done
"#,
                ready = crate::common::shlex_quote(path_str(&ready)),
                pid_file = crate::common::shlex_quote(path_str(&pid_file)),
            );
            let r = h.run(&serde_json::to_vec(call).unwrap(), &h.env, &first);
            passed(&r);
            let pid: i64 = fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let line = &h.census()[n];
            let procs = line["procs"].as_array().unwrap();
            assert_eq!(procs.len(), 1, "{line}");
            assert_eq!(procs[0]["pid"], pid, "{line}");
            assert_eq!(procs[0]["ppid"], h.stand_in.get(), "{line}");
            assert_eq!(procs[0]["pgid"], h.stand_in.get(), "{line}");
            assert!(
                procs[0]["start"].as_str().is_some_and(|s| !s.is_empty()),
                "{line}"
            );
        }
    }
}

// --------------------------------------------------------------------------
// M6: a call of the CLI from inside a run (spec 1.6, C30)

/// Spec 1.6, C30 (M6): the CLI's caller check, the layer that holds when the session's
/// sandbox and the run guard's hook are wrong. A call inside a guarded run (one carrying
/// `LEADHAND_RUN_DIR`, `LEADHAND_RUN_ID` or `LEADHAND_DISPATCH_TAG`, or started below a
/// process the run records) needs the token the hook gave it, the last of its arguments, for
/// exactly the rest of them, and takes the stamp the token names, once; `run`, `start` and
/// `launch-line` are refused there, and a runner goes on only once its worker folder's
/// `spawn.json` names it. `acknowledge` is refused inside any run. Outside a run, and in a run
/// launched unguarded, the CLI acts as 0.3.0's did.
mod m6_worker_cli_calls {
    use std::sync::Barrier;

    use sha2::{Digest, Sha256};

    use super::*;
    use crate::common::session::Session as Recorded;
    use crate::common::{
        Group, Spawn, TIMEOUT, cli, is_bin_command, shlex_quote, start_time, try_run_process,
    };

    /// The caller check's refusal of a call the run guard did not approve.
    const NOT_APPROVED: &str = "refused: the run guard did not approve this call";

    /// A run a guarded launch started, and the launch's session, with the test process
    /// standing in for its `claude` (`LaunchWorld::guarded_session`).
    #[track_caller]
    fn launched() -> (LaunchWorld, Recorded) {
        let w = LaunchWorld::guarded();
        let plugin = w.tmp.join("plugin");
        fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        write_text(&plugin.join(".claude-plugin/plugin.json"), "{}\n");
        let r = w.run_with(
            &[OsStr::new("--plugin-dir"), plugin.as_os_str()],
            RunOpts {
                guarded: true,
                ..RunOpts::default()
            },
        );
        assert_eq!(r.code, 0, "{r}");
        let s = w.guarded_session();
        (w, s)
    }

    /// A run marked guarded (`FakeSupervisor::guarded`), and a session the launcher recorded
    /// for it (`FakeSupervisor::as_session`).
    #[track_caller]
    fn guarded() -> (FakeSupervisor, Recorded) {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.guarded();
        let s = w.as_session();
        (w, s)
    }

    /// `r` is the caller check's refusal of a call the guard did not approve, for a reason
    /// that starts with `why`: exit 1, and the refusal, its reason and its likely causes on
    /// stderr.
    #[track_caller]
    fn not_approved(r: &Out, why: &str) {
        assert_eq!(r.code, 1, "{r}");
        let stderr = r.stderr_text();
        assert!(
            stderr.starts_with(&format!("error: {NOT_APPROVED} ({why}")),
            "{r}"
        );
        let likely = "), likely because the run wasn't started with the leadhand launch command, \
                      the command isn't the one the guard approved, or it ran more than a minute \
                      after the guard approved it\n";
        assert!(stderr.ends_with(likely), "{r}");
    }

    /// `not_approved`, and no word of the token `token` is in what it printed.
    #[track_caller]
    fn not_approved_with(r: &Out, token: &str, why: &str) {
        not_approved(r, why);
        assert!(!r.stderr_text().contains(token), "{r}");
        assert!(!r.stdout_text().contains(token), "{r}");
    }

    /// `r` is the caller check's refusal of `name` inside a run.
    #[track_caller]
    fn inside_a_run(r: &Out, name: &str) {
        assert_eq!(r.code, 1, "{r}");
        let refusal = format!("error: refused: {name} cannot run inside a run\n");
        assert_eq!(r.stderr_text(), refusal, "{r}");
    }

    /// The run's event log.
    fn log_of(run: &Path) -> Vec<u8> {
        fs::read(run.join("events.jsonl")).unwrap()
    }

    /// The names in the run's `guard/<folder>`, sorted; none when it isn't there.
    fn names_in(run: &Path, folder: &str) -> Vec<String> {
        let Ok(entries) = fs::read_dir(run.join("guard").join(folder)) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// The stamp file of the token `token` in the run at `run`.
    fn stamp_file(run: &Path, token: &str) -> PathBuf {
        let digest: String = Sha256::digest(token.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        run.join("guard/stamps").join(format!("{digest}.json"))
    }

    /// A call with the arguments of one the hook approved, but without its token, is refused
    /// and changes nothing: no event, and the stamp still waits for the call the hook
    /// approved, which then goes on.
    #[test]
    fn test_a_call_with_an_approved_calls_arguments_but_no_token_is_refused() {
        let (w, s) = launched();
        let args = os_args!["next", w.run_dir];
        let line = s.approve(&args);
        let before = log_of(&w.run_dir);
        not_approved(&s.cli(&args), "it carries no token from the guard");
        assert_eq!(log_of(&w.run_dir), before);
        assert_eq!(names_in(&w.run_dir, "stamps").len(), 1);
        let r = s.line(&line);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(r.json()["action"], "probe", "{r}");
        assert_ne!(log_of(&w.run_dir), before);
        assert!(names_in(&w.run_dir, "stamps").is_empty());
    }

    /// A stamp is taken once: the command the hook rewrote, run again, is refused. Of two
    /// made at once, exactly one takes the stamp, twenty times over.
    #[test]
    fn test_a_stamp_is_taken_once() {
        let (w, s) = launched();
        let args = os_args!["status", w.run_dir];
        let line = s.approve(&args);
        let first = s.line(&line);
        assert_eq!(first.code, 0, "{first}");
        let token = line.rsplit(' ').next().unwrap();
        not_approved_with(&s.line(&line), token, "no stamp has its token");
        for round in 1..=20 {
            let line = s.approve(&args);
            let both = Barrier::new(2);
            let outs: Vec<Out> = std::thread::scope(|scope| {
                let calls: Vec<_> = (0..2)
                    .map(|_| {
                        scope.spawn(|| {
                            both.wait();
                            s.line(&line)
                        })
                    })
                    .collect();
                calls.into_iter().map(|call| call.join().unwrap()).collect()
            });
            let took = outs.iter().filter(|r| r.code == 0).count();
            assert_eq!(took, 1, "round {round}: {outs:#?}");
            let refused = outs.iter().find(|r| r.code != 0).unwrap();
            assert_eq!(refused.code, 1, "round {round}: {refused}");
            assert!(
                refused
                    .stderr_text()
                    .starts_with(&format!("error: {NOT_APPROVED} (")),
                "round {round}: {refused}"
            );
        }
        assert!(names_in(&w.run_dir, "stamps").is_empty());
        assert_eq!(names_in(&w.run_dir, "used").len(), 2 * 21);
    }

    /// A relaunch records a launch of its own: a stamp the hook wrote under the launch before
    /// it is refused, and left where it was.
    #[test]
    fn test_a_stamp_from_an_earlier_launch_is_refused() {
        let (w, s) = launched();
        let line = s.approve(&os_args!["status", w.run_dir]);
        let mut holder = read_json(&w.paths.holder);
        *at(&mut holder, &["launch"]) = "fedcba9876543210fedcba9876543210".into();
        write_text(&w.paths.holder, json::dumps(&holder));
        let token = line.rsplit(' ').next().unwrap();
        not_approved_with(&s.line(&line), token, "its stamp is for another launch");
        assert!(stamp_file(&w.run_dir, token).is_file());
    }

    /// A token is good for the stamp it names only when that stamp is for this run, this
    /// session and exactly the call's other arguments: else the call is refused, and the
    /// stamp left where it was.
    #[test]
    fn test_a_stamp_for_other_arguments_another_run_or_another_session_is_refused() {
        let (w, s) = guarded();
        let run = run_dir(&w);
        let args = os_args!["status", run];
        let token = s.stamp(&args);
        let more = os_args!["status", run, "--json"];
        let why = "its stamp is for other arguments";
        not_approved_with(&s.with_token(&more, &token), &token, why);
        let another_run = s.stamp_with(&args, &[("run_id", "another-run".into())]);
        let why = "its stamp is for another run";
        not_approved_with(&s.with_token(&args, &another_run), &another_run, why);
        let session = "44444444-4444-4444-8444-444444444444";
        let another_session = s.stamp_with(&args, &[("session_id", session.into())]);
        let why = "its stamp is for another session";
        not_approved_with(
            &s.with_token(&args, &another_session),
            &another_session,
            why,
        );
        for token in [&token, &another_run, &another_session] {
            assert!(stamp_file(&run, token).is_file());
        }
        // The call it is for is approved.
        assert_eq!(s.with_token(&args, &token).code, 0);
        assert!(!stamp_file(&run, &token).exists());
    }

    /// A stamp is taken only within its life, 60 s from its approval by the CLI's clock: one
    /// older, or approved later than now, is refused and left where it was.
    #[test]
    fn test_a_stamp_older_than_its_life_or_from_the_future_is_refused() {
        let (w, s) = guarded();
        let run = run_dir(&w);
        let args = os_args!["status", run];
        let approved = |ago: f64| Json::Num(json::json_float(s.now() - ago));
        for (ago, why) in [
            (61.0, "its stamp is older than its life of 60 s"),
            (-5.0, "its stamp was approved later than now"),
        ] {
            let token = s.stamp_with(&args, &[("at", approved(ago))]);
            not_approved_with(&s.with_token(&args, &token), &token, why);
            assert!(stamp_file(&run, &token).is_file());
        }
        let token = s.stamp_with(&args, &[("at", approved(50.0))]);
        assert_eq!(s.with_token(&args, &token).code, 0);
    }

    /// A stamp cut short, a symlink, a folder in its place, and `guard/used/` missing or a
    /// file: each refuses the call, with no panic, and leaves the stamp it can't take.
    #[test]
    fn test_a_broken_stamp_folder_refuses() {
        let (w, s) = guarded();
        let run = run_dir(&w);
        let args = os_args!["status", run];
        let no_panic = |r: &Out| assert!(!r.stderr_text().contains("panicked"), "{r}");

        let token = s.stamp(&args);
        let file = stamp_file(&run, &token);
        let text = fs::read(&file).unwrap();
        fs::write(&file, &text[..text.len() / 2]).unwrap();
        let r = s.with_token(&args, &token);
        not_approved_with(&r, &token, "its stamp is not one the guard writes");
        no_panic(&r);

        let token = s.stamp(&args);
        let file = stamp_file(&run, &token);
        let aside = w.tmp.join("a stamp, aside");
        fs::rename(&file, &aside).unwrap();
        symlink(&aside, &file);
        let r = s.with_token(&args, &token);
        not_approved_with(&r, &token, "its stamp can't be read");
        no_panic(&r);
        assert!(aside.is_file());

        let token = s.stamp(&args);
        let file = stamp_file(&run, &token);
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        let r = s.with_token(&args, &token);
        not_approved_with(&r, &token, "its stamp can't be read");
        no_panic(&r);

        let token = s.stamp(&args);
        let used = run.join("guard/used");
        fs::remove_dir(&used).unwrap();
        let r = s.with_token(&args, &token);
        let why = format!("[Errno 2] No such file or directory: '{}'", used.display());
        not_approved_with(&r, &token, &why);
        no_panic(&r);
        assert!(stamp_file(&run, &token).is_file());
        write_text(&used, "");
        let r = s.with_token(&args, &token);
        let why = format!("{} is not a plain folder", used.display());
        not_approved_with(&r, &token, &why);
        no_panic(&r);
        assert!(stamp_file(&run, &token).is_file());
    }

    /// The binary with `args`, in `env`, from `cwd`, below a process the run at `run` records
    /// as dispatch `d1`'s Codex (`workers/d1/runner.json`): a shell, recorded before it starts
    /// the binary, as a call of Codex's tool shell is.
    #[track_caller]
    fn below_codex(run: &Path, args: &[&OsStr], env: &Env, cwd: &Path) -> Out {
        let wd = run.join("workers/d1");
        fs::create_dir_all(&wd).unwrap();
        let go = cwd.join("codex may start");
        let _ = fs::remove_file(&go);
        let script = "n=0; while [ ! -e \"$1\" ]; do n=$((n + 1)); \
                      if [ \"$n\" -gt 1500 ]; then exit 99; fi; sleep 0.02; done; \
                      shift; \"$0\" \"$@\"; status=$?; exit \"$status\"";
        let on_spawn = |pid: u32| {
            let pid = i32::try_from(pid).unwrap();
            let start = start_time(pid).expect("the shell's start");
            let codex = Json::object([("pid", pid.into()), ("start", start.as_str().into())]);
            let runner = Json::object([
                ("runner", Json::Null),
                ("codex", codex),
                ("generation", 1.into()),
            ]);
            write_text(&wd.join("runner.json"), json::dumps(&runner));
            fs::write(&go, "").unwrap();
        };
        let bin = crate::common::bin();
        let mut argv = vec![
            OsStr::new("/bin/sh"),
            OsStr::new("-c"),
            OsStr::new(script),
            bin.as_os_str(),
            go.as_os_str(),
        ];
        argv.extend_from_slice(args);
        let spawn = Spawn {
            group: Group::Own,
            on_spawn: Some(&on_spawn),
        };
        match try_run_process(&argv, env.vars(), cwd, None, TIMEOUT, spawn) {
            Ok(Ok(out)) => out,
            Ok(Err(out)) => panic!("the call ran past its timeout\n{out}"),
            Err(e) => panic!("the shell could not start: {e}"),
        }
    }

    /// A call from a Codex tool shell of a guarded run is inside the run, by the variables
    /// Codex's shells carry (`dispatch::env::codex_overrides`), and with them all removed, by
    /// the process it was started below: refused with no token, for `next`, `record`, `status`
    /// and `dispatch`, and nothing appended. (Unreachable from a guarded launch, which refuses
    /// a run whose roles can resolve to Codex.)
    #[test]
    fn test_a_cli_call_from_a_codex_shell_is_refused() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.guarded();
        let run = run_dir(&w);
        let run_id = text(&w.meta()["run_id"]).to_string();
        let ws = w.workspace();
        let brief = ws.join(".leadhand/1/d1/brief.md");
        let report = ws.join(".leadhand/1/d1/report.md");
        let words =
            |args: &[&OsStr]| -> Vec<OsString> { args.iter().map(|&a| a.to_os_string()).collect() };
        let calls = [
            words(&os_args!["next", run]),
            words(&os_args![
                "record",
                run,
                "started",
                "--dispatch",
                "d1",
                "--worker",
                "agent0001"
            ]),
            words(&os_args!["status", run]),
            words(&os_args![
                "dispatch",
                "--run",
                run,
                "--dispatch-id",
                "d1",
                "--attempt",
                "1",
                "--role",
                "implementer",
                "--model",
                "gpt-6-luna",
                "--effort",
                "low",
                "--brief",
                brief,
                "--report",
                report,
                "--cwd",
                ws
            ]),
        ];
        let before = log_of(&run);
        let codex = w
            .clock_env()
            .with("LEADHAND_RUN_ID", &run_id)
            .with("LEADHAND_DISPATCH_TAG", format!("{run_id}:d1:1"));
        for args in &calls {
            let r = cli(&os_refs(args), &codex, &w.tmp);
            not_approved(&r, "it carries no token from the guard");
        }
        let bare = w.clock_env();
        assert!(
            bare.vars()
                .all(|(k, _)| !k.to_string_lossy().starts_with("LEADHAND_RUN"))
        );
        for args in &calls {
            let r = below_codex(&run, &os_refs(args), &bare, &w.tmp);
            not_approved(&r, "it carries no token from the guard");
        }
        assert_eq!(log_of(&run), before);
    }

    /// `run`, `start` and `launch-line` are refused inside a guarded run, though the guard
    /// approved the call: none of them is a call of a run's.
    #[test]
    fn test_run_start_and_launch_line_refuse_inside_a_run() {
        let (w, s) = guarded();
        let run = run_dir(&w);
        let meta = w.meta();
        let deck = text(&meta["deck_source"]).to_string();
        let repo = text(&meta["repo"]).to_string();
        let before = log_of(&run);
        inside_a_run(&s.stamped(&os_args!["run", run]), "run");
        inside_a_run(
            &s.stamped(&os_args!["start", deck, "--repo", repo, "--new"]),
            "start",
        );
        inside_a_run(&s.stamped(&os_args!["launch-line", run]), "launch-line");
        assert_eq!(log_of(&run), before);
        assert_eq!(names_in(&run, "stamps").len(), 3);
    }

    /// The runner's own proof that a `dispatch` started it (spec 1.6): in a guarded run a
    /// runner started any other way, with no `spawn.json` or one that names another process,
    /// exits non-zero once its wait is up, and starts no Codex. (Unreachable from a guarded
    /// launch, as a Codex dispatch is.)
    #[test]
    fn test_a_runner_nobody_stamped_does_not_start() {
        let mut s = Anchored::in_session();
        s.w.sup.guarded();
        let wd = s.run_dir.join("workers").join("y");
        mkdir_new(&wd);
        write_text(
            &wd.join("request.json"),
            json::dumps(&s.w.request_json("y")),
        );
        // Refused once its wait for the proof (10 s) is up: not before, and not long after.
        let unproven = |s: &Anchored, session: Session| {
            let began = std::time::Instant::now();
            let r = s.cli(&os_args!["dispatch-runner", wd], session);
            let waited = began.elapsed();
            assert_refused!(r.clone());
            let why = "error: refused: no dispatch started this runner: ";
            assert!(r.stderr_text().starts_with(why), "{r}");
            let wait = Duration::from_secs(10);
            assert!(wait <= waited && waited < 3 * wait, "{waited:?}\n{r}");
        };
        unproven(&s, Session::Set);
        let decoy = s.decoy();
        let spawn = Json::object([
            ("pid", decoy["pid"].clone()),
            ("start", decoy["start"].clone()),
            ("at", Json::from(1.0)),
        ]);
        write_text(&wd.join("spawn.json"), json::dumps(&spawn));
        unproven(&s, Session::Unset);
        assert!(!wd.join("runner.json").exists());
        assert!(!wd.join("result.json").exists());
        assert_nothing_ran!(s);
    }

    /// `acknowledge` is the operator's (D27): refused inside any run, guarded or not, approved
    /// by the guard or not, for a dispatch or an integration; from the operator's terminal
    /// the caller check lets it go on.
    #[test]
    fn test_acknowledge_is_refused_inside_any_run() {
        for guarded in [true, false] {
            let mut w = FakeSupervisor::new(&[card(1)]);
            w.start();
            if guarded {
                w.guarded();
            }
            let run = run_dir(&w);
            let dispatch = os_args!["acknowledge", run, "--dispatch", "c1-a1-implement-1"];
            let integration = os_args!["acknowledge", run, "--integration", "i1", "--tree", "0a"];
            for args in [&dispatch[..], &integration[..]] {
                let r = w.cli(args);
                assert!(!r.stderr_text().contains("cannot run inside a run"), "{r}");
            }
            let before = log_of(&run);
            let s = w.as_session();
            for args in [&dispatch[..], &integration[..]] {
                inside_a_run(&s.cli(args), "acknowledge");
                if guarded {
                    inside_a_run(&s.stamped(args), "acknowledge");
                }
            }
            assert_eq!(log_of(&run), before, "guarded: {guarded}");
        }
    }

    /// Outside a run nothing changed: from the operator's terminal, with no run variable and
    /// below no process the run records, `next`, `record`, `status` and `cancel` act on a
    /// guarded run with no token, as 0.3.0's did; `guard` and `version` go on anywhere.
    #[test]
    fn test_outside_a_run_nothing_changed() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.guarded();
        let run = run_dir(&w);
        let a = w.next();
        assert_eq!(a["action"], "dispatch", "{a}");
        let did = text(&a["dispatch_id"]).to_string();
        let worker = "agent0001";
        let started = w.cli(&os_args![
            "record",
            run,
            "started",
            "--dispatch",
            did,
            "--worker",
            worker
        ]);
        assert_eq!(started.code, 0, "{started}");
        assert_eq!(w.events("worker_started").len(), 1);
        assert_eq!(w.cli(&os_args!["status", run]).code, 0);
        let cancelled = w.cli(&os_args!["cancel", run]);
        assert_eq!(cancelled.code, 0, "{cancelled}");
        assert!(w.paths().cancel_flag.exists());
        // Inside the run, unapproved, `version` and `guard` go on: the hook refuses its empty
        // input itself, as a hook does.
        let s = w.as_session();
        let version = s.cli(&os_args!["version"]);
        assert_eq!(version.code, 0, "{version}");
        let guard = s.cli(&os_args!["guard"]);
        assert_eq!(guard.code, 2, "{guard}");
        assert!(!guard.stderr_text().contains(NOT_APPROVED), "{guard}");
    }

    /// In a run launched unguarded, a session's calls need no token, and `launch-line` is
    /// 0.3.0's: the CLI acts as 0.3.0's did.
    #[test]
    fn test_an_unguarded_runs_session_needs_no_token() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        let run = run_dir(&w);
        let s = w.as_session();
        let a = s.cli(&os_args!["next", run]);
        assert_eq!(a.code, 0, "{a}");
        assert_eq!(a.json()["action"], "dispatch", "{a}");
        assert_eq!(s.cli(&os_args!["status", run]).code, 0);
        let line = s.cli(&os_args!["launch-line", run]);
        assert_eq!(line.code, 0, "{line}");
    }

    /// The ways a call names a guarded run with no path: by its ID and by its name, from the
    /// repository, and by none, from the run's worktree. Each with the folder it runs from.
    fn named_without_a_path(w: &FakeSupervisor, command: &str) -> Vec<(Vec<OsString>, PathBuf)> {
        let id = text(&w.meta()["run_id"]).to_string();
        let run = run_dir(w);
        let name = run.file_name().unwrap();
        let words = |args: &[&OsStr]| args.iter().map(|&a| a.to_os_string()).collect();
        vec![
            (words(&os_args![command, id]), w.repo.clone()),
            (words(&os_args![command, name]), w.repo.clone()),
            (words(&os_args![command]), w.workspace()),
        ]
    }

    /// A call below a guarded run's session with the run's variables gone (an environment
    /// scrubbed, say) is inside the run by its ancestry however it names the run it acts on:
    /// `status`, `pause` and `cancel` by the run's ID, its name or the worktree they run from
    /// are refused with no token, and ask nothing of the run.
    #[test]
    fn test_a_call_below_the_session_is_inside_however_it_names_the_run() {
        let (w, _s) = guarded();
        let run = run_dir(&w);
        let bare = w.clock_env();
        let before = log_of(&run);
        for command in ["status", "pause", "cancel"] {
            for (args, cwd) in named_without_a_path(&w, command) {
                let r = cli(&os_refs(&args), &bare, &cwd);
                not_approved(&r, "it carries no token from the guard");
            }
        }
        assert!(!w.paths().pause_flag.exists());
        assert!(!w.paths().cancel_flag.exists());
        assert_eq!(log_of(&run), before);
    }

    /// The same calls from below a process the run records as a dispatch's Codex, with no run
    /// variable, by the run's ID and by the worktree they run from: refused with no token.
    #[test]
    fn test_a_call_below_a_runs_codex_is_inside_however_it_names_the_run() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.guarded();
        let run = run_dir(&w);
        let bare = w.clock_env();
        let before = log_of(&run);
        for command in ["status", "pause", "cancel"] {
            for (args, cwd) in named_without_a_path(&w, command) {
                let r = below_codex(&run, &os_refs(&args), &bare, &cwd);
                not_approved(&r, "it carries no token from the guard");
            }
        }
        assert!(!w.paths().pause_flag.exists());
        assert!(!w.paths().cancel_flag.exists());
        assert_eq!(log_of(&run), before);
    }

    /// `start` acts on the unfinished run of its deck, which it resumes, or which `--new`
    /// replaces: from below the session of that run, when it is guarded, with no run variable,
    /// it is refused, and starts no run.
    #[test]
    fn test_a_start_below_the_session_of_its_decks_guarded_run_is_refused() {
        let (w, _s) = guarded();
        let run = run_dir(&w);
        let meta = w.meta();
        let deck = text(&meta["deck_source"]).to_string();
        let repo = text(&meta["repo"]).to_string();
        let bare = w.clock_env();
        let before = log_of(&run);
        let runs = || fs::read_dir(w.docs.join("runs")).unwrap().count();
        assert_eq!(runs(), 1);
        for new in [false, true] {
            let mut args = os_args!["start", deck, "--repo", repo].to_vec();
            if new {
                args.push(OsStr::new("--new"));
            }
            inside_a_run(&cli(&args, &bare, &w.tmp), "start");
        }
        assert_eq!(runs(), 1);
        assert_eq!(log_of(&run), before);
    }

    /// The operator's own calls, from a shell below no process the run records and with no run
    /// variable, act on a guarded run with no token however they name it: by its ID, its name
    /// or the worktree they run from; and `start` of its deck finds it.
    #[test]
    fn test_the_operators_calls_name_a_guarded_run_any_way_with_no_token() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.guarded();
        let run = run_dir(&w);
        let meta = w.meta();
        let bare = w.clock_env();
        for (args, cwd) in named_without_a_path(&w, "status") {
            let r = cli(&os_refs(&args), &bare, &cwd);
            assert_eq!(r.code, 0, "{r}");
        }
        let (deck, repo) = (text(&meta["deck_source"]), text(&meta["repo"]));
        let r = cli(&os_args!["start", deck, "--repo", repo], &bare, &w.tmp);
        assert_eq!(r.code, 0, "{r}");
        let existing = format!("existing run: {}", run.display());
        assert!(r.stdout_text().contains(&existing), "{r}");
        // `pause` by the run's ID, `cancel` by the worktree.
        let (args, cwd) = &named_without_a_path(&w, "pause")[0];
        let r = cli(&os_refs(args), &bare, cwd);
        assert_eq!(r.code, 0, "{r}");
        assert!(w.paths().pause_flag.exists());
        let (args, cwd) = &named_without_a_path(&w, "cancel")[2];
        let r = cli(&os_refs(args), &bare, cwd);
        assert_eq!(r.code, 0, "{r}");
        assert!(w.paths().cancel_flag.exists());
    }

    /// The stamps a call may take are the run's it acts on (spec 1.6), and so are the session
    /// and the launch it must be: a call whose `$LEADHAND_RUN_DIR` is a folder it wrote, with a
    /// copy of the run's `holder.json` and a stamp for the call, is refused, naming both, and
    /// the run's events and stamps are as they were; one whose `$LEADHAND_RUN_DIR` is the run's
    /// folder by another path is the run's own, and goes on.
    #[test]
    fn test_a_stamp_in_a_folder_other_than_the_runs_is_refused() {
        let (w, s) = guarded();
        let run = run_dir(&w);
        let decoy = w.tmp.join("decoy run");
        for folder in ["guard/stamps", "guard/used"] {
            fs::create_dir_all(decoy.join(folder)).unwrap();
        }
        for file in ["holder.json", "run.json", "events.jsonl"] {
            fs::copy(run.join(file), decoy.join(file)).unwrap();
        }
        let args = os_args!["next", run];
        let token = s.stamp(&args);
        fs::rename(stamp_file(&run, &token), stamp_file(&decoy, &token)).unwrap();
        let before = (
            log_of(&run),
            names_in(&run, "stamps"),
            names_in(&run, "used"),
        );
        let mut call = args.to_vec();
        call.extend([OsStr::new("--guard-token"), OsStr::new(&token)]);
        let env = s.call_env().with("LEADHAND_RUN_DIR", &decoy);
        let r = cli(&call, &env, &w.tmp);
        assert_eq!(r.code, 1, "{r}");
        let refusal = format!(
            "error: refused: {} is not this session's run ($LEADHAND_RUN_DIR is {})\n",
            run.display(),
            decoy.display()
        );
        assert_eq!(r.stderr_text(), refusal, "{r}");
        let after = (
            log_of(&run),
            names_in(&run, "stamps"),
            names_in(&run, "used"),
        );
        assert_eq!(after, before);
        assert!(stamp_file(&decoy, &token).is_file());
        // The run's own folder, by a link to it.
        let link = w.tmp.join("run link");
        std::os::unix::fs::symlink(&run, &link).unwrap();
        let token = s.stamp(&args);
        let mut call = args.to_vec();
        call.extend([OsStr::new("--guard-token"), OsStr::new(&token)]);
        let r = cli(&call, &s.call_env().with("LEADHAND_RUN_DIR", &link), &w.tmp);
        assert_eq!(r.code, 0, "{r}");
        assert!(!stamp_file(&run, &token).exists());
    }

    /// D-I1: the run the caller check judges is the run the command acts on. A call that names
    /// its run through a link, swapped to another run's folder between the check and the
    /// command (as a worker's background process could race the supervisor's call), acts on
    /// the run it was judged for: `next`, `pause` and `cancel` each change the session's run,
    /// and nothing of the other's.
    #[test]
    fn test_a_link_swapped_after_the_caller_check_moves_no_call_onto_another_run() {
        let (w, s) = guarded();
        let mut w2 = FakeSupervisor::new(&[card(1)]);
        w2.start();
        let (run, run2) = (run_dir(&w), run_dir(&w2));
        let link = w.tmp.join("run link");
        let swap = w.tmp.join("swap-link.sh");
        write_script(
            &swap,
            &format!(
                "#!/bin/sh\nrm -f '{l}' && exec ln -s '{t}' '{l}'\n",
                l = link.display(),
                t = run2.display()
            ),
        );
        let before = log_of(&run2);
        for command in ["next", "pause", "cancel"] {
            let _ = fs::remove_file(&link);
            symlink(&run, &link);
            let log = log_of(&run);
            let args = os_args![command, link];
            let token = s.stamp(&args);
            let mut call = args.to_vec();
            call.extend([OsStr::new("--guard-token"), OsStr::new(&token)]);
            let env = s
                .call_env()
                .with("LEADHAND_TEST_RUN_AT", "after_the_caller_check")
                .with("LEADHAND_TEST_RUN_PROGRAM", &swap);
            let r = cli(&call, &env, &w.tmp);
            assert_eq!(
                fs::read_link(&link).unwrap(),
                run2,
                "{command}: no swap\n{r}"
            );
            assert_eq!(
                log_of(&run2),
                before,
                "{command}: acted on the other run\n{r}"
            );
            assert!(!w2.paths().pause_flag.exists(), "{command}\n{r}");
            assert!(!w2.paths().cancel_flag.exists(), "{command}\n{r}");
            assert_eq!(r.code, 0, "{command}: {r}");
            match command {
                "next" => assert_ne!(log_of(&run), log, "{r}"),
                "pause" => assert!(w.paths().pause_flag.exists(), "{r}"),
                _ => assert!(w.paths().cancel_flag.exists(), "{r}"),
            }
        }
    }

    /// D-I1: a call shows its run as it named it, while it acts on the run's real folder,
    /// resolved once before the check. A guarded `pause` that names its run through a link in
    /// the world's folder (spelled under `/tmp`, which macOS keeps at `/private/tmp`), swapped
    /// to another run's folder after the check, writes its flag in the real folder it was
    /// judged for and nothing in the other run's, and the command it prints names the run by
    /// the link, as given, not by that real folder.
    #[test]
    fn test_a_call_shows_its_run_as_named_while_it_acts_on_the_real_folder() {
        let (w, s) = guarded();
        let mut w2 = FakeSupervisor::new(&[card(1)]);
        w2.start();
        let (run, run2) = (run_dir(&w), run_dir(&w2));
        let link = w.tmp.join("run link");
        symlink(&run, &link);
        let swap = w.tmp.join("swap-link.sh");
        write_script(
            &swap,
            &format!(
                "#!/bin/sh\nrm -f '{l}' && exec ln -s '{t}' '{l}'\n",
                l = link.display(),
                t = run2.display()
            ),
        );
        let args = os_args!["pause", link];
        let token = s.stamp(&args);
        let mut call = args.to_vec();
        call.extend([OsStr::new("--guard-token"), OsStr::new(&token)]);
        let env = s
            .call_env()
            .with("LEADHAND_TEST_RUN_AT", "after_the_caller_check")
            .with("LEADHAND_TEST_RUN_PROGRAM", &swap);
        let r = cli(&call, &env, &w.tmp);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(fs::read_link(&link).unwrap(), run2, "no swap\n{r}");
        let real = resolve(&run);
        assert!(real.join("pause").is_file(), "{r}");
        assert!(!w2.paths().pause_flag.exists(), "{r}");
        let head = "pause requested: running workers finish, nothing new starts, and the run \
                    ends blocked (paused) with a handoff. Continue it later with: ";
        let after = format!(" run {}", shlex_quote(path_str(&link)));
        let stdout = r.stdout_text();
        assert!(
            is_bin_command(stdout.trim_end_matches('\n'), head, &after),
            "{r}"
        );
        assert!(!stdout.contains(path_str(&real)), "{r}");
    }

    /// A missing component cannot be cancelled by a following `..`: there was no run at
    /// that path to judge. The caller check must not even consume the approval.
    #[test]
    fn test_a_run_that_cannot_be_resolved_does_not_reach_the_caller_check() {
        let (w, s) = guarded();
        let run = run_dir(&w);
        let missing = run.join("missing/..");
        let args = os_args!["pause", missing];
        let token = s.stamp(&args);
        let r = s.with_token(&args, &token);
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().contains(path_str(&missing)), "{r}");
        assert!(stamp_file(&run, &token).exists(), "{r}");
        assert!(!w.paths().pause_flag.exists(), "{r}");
    }

    /// A relative run link can move between the caller check and a dispatch's own anchor
    /// check. Both dispatch commands read the result already in the judged run. The request
    /// records the link as the command spelled it, made absolute from its working folder.
    #[test]
    fn test_dispatch_and_stop_use_the_run_checked_before_a_relative_link_moves() {
        let (w, s) = guarded();
        let run = run_dir(&w);
        let ws = w.workspace();
        let wd = run.join("workers/d1");
        mkdir_new(&wd);
        write_text(
            &wd.join("result.json"),
            r#"{"status":"READY","exit_reason":"completed","reply":"first run"}"#,
        );
        let other = w.tmp.join("another run");
        mkdir_new(&other);
        let link = w.tmp.join("run link");
        let swap = w.tmp.join("swap-link.sh");
        write_script(
            &swap,
            "#!/bin/sh\nrm 'run link' && exec ln -s 'another run' 'run link'\n",
        );
        let env = s
            .call_env()
            .with("LEADHAND_TEST_RUN_AT", "after_the_caller_check")
            .with("LEADHAND_TEST_RUN_PROGRAM", &swap);
        let brief = ws.join(".leadhand/1/d1/brief.md");
        let report = ws.join(".leadhand/1/d1/report.md");
        let dispatch = os_args![
            "dispatch",
            "--run",
            "run link",
            "--dispatch-id",
            "d1",
            "--attempt",
            "1",
            "--role",
            "implementer",
            "--model",
            "gpt-6-luna",
            "--effort",
            "low",
            "--brief",
            brief,
            "--report",
            report,
            "--cwd",
            ws
        ];
        let stop = os_args!["stop-dispatch", "run link", "--dispatch", "d1"];
        for args in [&dispatch[..], &stop[..]] {
            symlink(&run, &link);
            let token = s.stamp(args);
            let mut call = args.to_vec();
            call.extend([OsStr::new("--guard-token"), OsStr::new(&token)]);
            let r = cli(&call, &env, &w.tmp);
            assert_eq!(resolve(&link), resolve(&other), "no swap\n{r}");
            assert!(!other.join("workers").exists(), "{r}");
            assert_eq!(r.code, 0, "{r}");
            assert_eq!(r.stdout_text(), "first run\nsession: none\n", "{r}");
            let req = read_json(&wd.join("request.json"));
            assert_eq!(
                text(&req["run_dir"]),
                path_str(&resolve(&w.tmp).join("run link"))
            );
            fs::remove_file(&link).unwrap();
        }
    }

    #[test]
    fn test_a_runner_stays_in_the_checked_run_when_the_run_link_moves() {
        let s = Anchored::in_session();
        let wd = s.run_dir.join("workers/d1");
        mkdir_new(&wd);
        write_text(
            &wd.join("request.json"),
            json::dumps(&s.w.request_json("d1")),
        );
        write_text(
            &wd.join("result.json"),
            r#"{"status":"READY","exit_reason":"completed"}"#,
        );
        let link = s.tmp.join("run link");
        symlink(&s.run_dir, &link);
        let swap = s.tmp.join("swap-link.sh");
        write_script(
            &swap,
            &format!(
                "#!/bin/sh\nrm 'run link' && exec ln -s {} 'run link'\n",
                shlex_quote(path_str(&s.victim))
            ),
        );
        let env = s
            .env(Session::Set)
            .with("LEADHAND_TEST_RUN_AT", "after_the_caller_check")
            .with("LEADHAND_TEST_RUN_PROGRAM", &swap);
        let worker = link.join("workers/d1");
        let r = cli(&os_args!["dispatch-runner", worker], &env, &s.tmp);
        assert_eq!(resolve(&link), resolve(&s.victim), "no swap\n{r}");
        assert_eq!(r.code, 0, "{r}");
        assert!(!s.victim.join("workers").exists());
        assert_nothing_ran!(s);
    }

    /// A call inside a run by its variables alone, with no `$LEADHAND_RUN_DIR` (as a Codex
    /// shell carries `LEADHAND_RUN_ID` and its dispatch's tag), that acts on no run of its own
    /// (a `start` of another deck): its run is the one with its ID among those found from where
    /// it runs, and that run's mode decides. In an unguarded run it starts a run, as 0.3.0's
    /// did; in a guarded one it is refused. With no run of its ID to be found, a call is taken
    /// for one of an unguarded run's, unless it carries a token, which only a guarded run's
    /// hook gives: that call is refused.
    #[test]
    fn test_a_call_with_only_a_run_id_is_judged_by_the_run_with_that_id() {
        for guarded in [false, true] {
            let mut w = FakeSupervisor::new(&[card(1)]);
            w.start();
            if guarded {
                w.guarded();
            }
            let id = text(&w.meta()["run_id"]).to_string();
            let codex = w
                .clock_env()
                .with("LEADHAND_RUN_ID", &id)
                .with("LEADHAND_DISPATCH_TAG", format!("{id}:d1:1"));
            let deck = w.tmp.join("decks dir").join("another deck.md");
            fs::copy(&w.deck_path, &deck).unwrap();
            let start = os_args!["start", deck, "--repo", w.repo];
            let r = cli(&start, &codex, &w.repo);
            if guarded {
                inside_a_run(&r, "start");
            } else {
                assert_eq!(r.code, 0, "{r}");
                assert!(
                    r.stdout_text().lines().any(|l| l.starts_with("run: ")),
                    "{r}"
                );
            }
        }
        // No run with its ID can be found from where it runs.
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        let codex = w
            .clock_env()
            .with("LEADHAND_RUN_ID", "0123456789ab")
            .with("LEADHAND_DISPATCH_TAG", "0123456789ab:d1:1");
        let deck = w.tmp.join("decks dir").join("another deck.md");
        fs::copy(&w.deck_path, &deck).unwrap();
        let mut start = os_args!["start", deck, "--repo", w.repo].to_vec();
        let token = "ab".repeat(32);
        start.extend([OsStr::new("--guard-token"), OsStr::new(&token)]);
        let r = cli(&start, &codex, &w.tmp);
        assert_eq!(r.code, 1, "{r}");
        let refusal = "error: refused: this call carries a token from the run guard, but no run \
                       it could be for can be found: neither its arguments nor \
                       $LEADHAND_RUN_DIR name one, and no run found from where it runs has its \
                       $LEADHAND_RUN_ID\n";
        assert_eq!(r.stderr_text(), refusal, "{r}");
        let r = cli(&start[..4], &codex, &w.tmp);
        assert_eq!(r.code, 0, "{r}");
        assert!(
            r.stdout_text().lines().any(|l| l.starts_with("run: ")),
            "{r}"
        );
    }

    /// A call judged by the run with its `$LEADHAND_RUN_ID` (as above) whose run can't be
    /// told: more than one run found from where it runs has that ID and not one alone is
    /// unfinished, or the runs can't be looked for there, the configuration of the repository
    /// it runs in failing to load or its runs folder failing to read. Each refuses the call,
    /// naming why; none is taken for finding no run, as one of an unguarded run's, and no run
    /// is started.
    #[test]
    fn test_a_call_whose_run_id_cant_be_told_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.guarded();
        let id = text(&w.meta()["run_id"]).to_string();
        let codex = w
            .clock_env()
            .with("LEADHAND_RUN_ID", &id)
            .with("LEADHAND_DISPATCH_TAG", format!("{id}:d1:1"));
        let deck = w.tmp.join("decks dir").join("another deck.md");
        fs::copy(&w.deck_path, &deck).unwrap();
        let start = os_args!["start", deck, "--repo", w.repo];
        let runs = || fs::read_dir(w.docs.join("runs")).unwrap().count();
        let refusal = |why: &str| {
            format!(
                "error: refused: the run with this call's $LEADHAND_RUN_ID can't be told: {why}\n"
            )
        };

        // A copy of the run beside it: two runs have its ID, both unfinished.
        let run = run_dir(&w);
        let copy = run.with_file_name("a copy of the run");
        common::rundir::copy_tree(&run, &copy);
        let before = runs();
        let r = cli(&start, &codex, &w.repo);
        assert_eq!(r.code, 1, "{r}");
        let why = format!(
            "2 runs have the ID {id}, and not one alone is unfinished: {}, {}",
            run.display(),
            copy.display()
        );
        assert_eq!(r.stderr_text(), refusal(&why), "{r}");
        assert_eq!(runs(), before);
        fs::remove_dir_all(&copy).unwrap();

        // From a repository whose configuration can't be loaded.
        let other = make_repo_named(&w.tmp, "other repo", "main");
        write_text(
            &other.join(".leadhand.toml"),
            "[run]\ncard_review = \"nonsense\"\n",
        );
        let before = runs();
        let r = cli(&start, &codex, &other);
        assert_eq!(r.code, 1, "{r}");
        let why = "run.card_review: 'nonsense' is not one of always, by-risk";
        assert_eq!(r.stderr_text(), refusal(why), "{r}");
        assert_eq!(runs(), before);

        // From a repository whose runs folder can't be read.
        let blind = w.tmp.join("other docs").join("runs");
        fs::create_dir_all(&blind).unwrap();
        let docs_dir = format!("docs_dir = \"{}\"\n", blind.parent().unwrap().display());
        write_text(&other.join(".leadhand.toml"), docs_dir);
        let mode = fs::metadata(&blind).unwrap().permissions();
        fs::set_permissions(&blind, fs::Permissions::from_mode(0o000)).unwrap();
        let before = runs();
        let r = cli(&start, &codex, &other);
        fs::set_permissions(&blind, mode).unwrap();
        assert_eq!(r.code, 1, "{r}");
        let why = format!("[Errno 13] Permission denied: '{}'", blind.display());
        assert_eq!(r.stderr_text(), refusal(&why), "{r}");
        assert_eq!(runs(), before);
    }

    /// A call counted inside a run because what would tell it can't be read, a record of the
    /// run's or the process table, may be the operator's: its refusal says so, naming what
    /// couldn't be read, and not as a call the guard did not approve.
    #[test]
    fn test_a_call_counted_inside_on_what_cant_be_read_is_told_why() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.guarded();
        let run = run_dir(&w);
        let holder = w.paths().holder;
        fs::write(&holder, "{\"supervisor_pid\": ").unwrap();
        let r = w.cli(&os_args!["status", run]);
        assert_eq!(r.code, 1, "{r}");
        let refusal = format!(
            "error: refused: this call was counted inside the run {} because {} can't be read\n",
            run.display(),
            holder.display()
        );
        assert_eq!(r.stderr_text(), refusal, "{r}");
        let _s = w.as_session();
        let blind = w.clock_env().with("LEADHAND_TEST_PROC_TABLE", "unreadable");
        let r = cli(&os_args!["status", run], &blind, &w.tmp);
        assert_eq!(r.code, 1, "{r}");
        let refusal = format!(
            "error: refused: this call was counted inside the run {} because the process \
             table can't be read\n",
            run.display()
        );
        assert_eq!(r.stderr_text(), refusal, "{r}");
    }

    /// A call inside a run by its variables alone that acts on no run that can be found, made
    /// from a working folder that is gone: the run of its `LEADHAND_RUN_ID` can't be looked for,
    /// and the call is refused with the error reading that folder gives, starting no run.
    #[test]
    fn test_a_call_judged_by_its_run_id_from_a_working_folder_that_is_gone_is_refused() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        let id = text(&w.meta()["run_id"]).to_string();
        let codex = w
            .clock_env()
            .with("LEADHAND_RUN_ID", &id)
            .with("LEADHAND_DISPATCH_TAG", format!("{id}:d1:1"));
        let deck = w.tmp.join("decks dir").join("another deck.md");
        fs::copy(&w.deck_path, &deck).unwrap();
        let gone = w.tmp.join("gone");
        fs::create_dir(&gone).unwrap();
        let script = "cd \"$1\" && rmdir \"$1\" && shift && exec \"$@\"";
        let bin = crate::common::bin();
        let argv = os_args![
            "/bin/sh", "-c", script, "sh", gone, bin, "start", deck, "--repo", w.repo
        ];
        let runs = || fs::read_dir(w.docs.join("runs")).unwrap().count();
        let before = runs();
        let r = match try_run_process(
            &argv,
            codex.vars(),
            &w.tmp,
            None,
            TIMEOUT,
            Spawn::default_for(&codex),
        ) {
            Ok(Ok(out)) => out,
            Ok(Err(out)) => panic!("the call ran past its timeout\n{out}"),
            Err(e) => panic!("the shell could not start: {e}"),
        };
        assert!(!gone.exists());
        assert_eq!(r.code, 1, "{r}");
        let refusal = "error: [Errno 2] No such file or directory: '.'\n";
        assert_eq!(r.stderr_text(), refusal, "{r}");
        assert_eq!(runs(), before);
    }

    /// A folder named as a run is judged as the run its `run.json` says it is (spec 1.6). A
    /// folder a call wrote with a copy of a guarded run's files and a log of its own, with no
    /// guarded launch; one with a copy of the run's `run.json` alone; one of links to each of
    /// the run's files; one whose `run.json` has the run's ID and repository and a workspace of
    /// its own; and one whose `run.json` has an ID of its own and names the run's workspace and
    /// another repository, whose runs are elsewhere: from the operator's shell and from a Codex
    /// shell's, `next` and `record` of each are refused, naming the folder and the run's, and
    /// the run's events, stamps and branch tips are as they were. The run's own folder, by a
    /// link to it, is the run's, and goes on.
    #[test]
    fn test_a_folder_named_as_a_run_is_judged_as_the_run_its_run_json_names() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.guarded();
        let run = run_dir(&w);
        let meta = w.meta();
        let id = text(&meta["run_id"]).to_string();
        let ws = text(&meta["workspace"]).to_string();
        // The run's `run.json` with `changes` made.
        let changed = |changes: &[(&str, &str)]| {
            let Json::Obj(mut members) = meta.clone() else {
                panic!("run.json is not a JSON object")
            };
            for (key, value) in &mut members {
                if let Some((_, new)) = changes.iter().find(|(k, _)| k.as_bytes() == key) {
                    *value = Json::from(*new);
                }
            }
            json::dumps(&Json::Obj(members))
        };
        // A copy of the run's files, its log with no guarded launch.
        let decoy = w.tmp.join("decoy run");
        common::rundir::copy_tree(&run, &decoy);
        let log = fs::read_to_string(decoy.join("events.jsonl")).unwrap();
        let unguarded: String = log
            .lines()
            .filter(|line| !line.contains("\"launched\""))
            .map(|line| format!("{line}\n"))
            .collect();
        write_text(&decoy.join("events.jsonl"), unguarded);
        // A copy of its `run.json` alone.
        let copied = w.tmp.join("a copied run.json");
        fs::create_dir(&copied).unwrap();
        fs::copy(run.join("run.json"), copied.join("run.json")).unwrap();
        // Links to each of its files.
        let links = w.tmp.join("links to the run");
        fs::create_dir(&links).unwrap();
        for entry in fs::read_dir(&run).unwrap() {
            let entry = entry.unwrap();
            std::os::unix::fs::symlink(entry.path(), links.join(entry.file_name())).unwrap();
        }
        // The run's ID and repository, and a workspace of its own, in no repository.
        let own = w.tmp.join("a workspace of its own");
        fs::create_dir(&own).unwrap();
        let moved = w.tmp.join("a run.json with its own workspace");
        fs::create_dir(&moved).unwrap();
        let own_ws = [("workspace", own.to_str().unwrap())];
        write_text(&moved.join("run.json"), changed(&own_ws));
        // The decoy's files with no configuration snapshot, and a `run.json` of its own that
        // names the run's workspace and another repository, whose runs are elsewhere.
        let other = make_repo_named(&w.tmp, "other repo", "main");
        let elsewhere = w.tmp.join("other docs");
        write_text(
            &other.join(".leadhand.toml"),
            format!("docs_dir = \"{}\"\n", elsewhere.display()),
        );
        let forged = w.tmp.join("forged run");
        common::rundir::copy_tree(&decoy, &forged);
        fs::remove_file(forged.join("config.json")).unwrap();
        let its_own = [
            ("run_id", "0123456789ab"),
            ("repo", other.to_str().unwrap()),
        ];
        write_text(&forged.join("run.json"), changed(&its_own));

        let refusal = |folder: &Path, what: &str| {
            format!(
                "error: refused: {} is not the run at {}, but its run.json {what}\n",
                folder.display(),
                run.display()
            )
        };
        let by_id = format!("has that run's ID, {id}");
        let by_workspace = format!("names that run's workspace, {ws}");
        let tips = || {
            run_git(
                &w.repo,
                &["for-each-ref", "--format=%(refname) %(objectname)"],
            )
        };
        let before = (
            log_of(&run),
            names_in(&run, "stamps"),
            names_in(&run, "used"),
            tips(),
        );
        let operator = w.clock_env();
        let codex = w
            .clock_env()
            .with("LEADHAND_RUN_ID", &id)
            .with("LEADHAND_DISPATCH_TAG", format!("{id}:d1:1"));
        for (folder, what) in [
            (&decoy, &by_id),
            (&copied, &by_id),
            (&links, &by_id),
            (&moved, &by_id),
            (&forged, &by_workspace),
        ] {
            let next = os_args!["next", folder];
            let park = os_args!["record", folder, "park", "--card", "1", "--reason", "mine"];
            for args in [&next[..], &park[..]] {
                for env in [&operator, &codex] {
                    let r = cli(args, env, &w.tmp);
                    assert_eq!(r.code, 1, "{r}");
                    assert_eq!(r.stderr_text(), refusal(folder, what), "{r}");
                }
            }
        }
        let after = (
            log_of(&run),
            names_in(&run, "stamps"),
            names_in(&run, "used"),
            tips(),
        );
        assert_eq!(after, before);
        // The run's own folder, by a link to it.
        let link = w.tmp.join("run link");
        std::os::unix::fs::symlink(&run, &link).unwrap();
        let r = cli(&os_args!["status", link], &operator, &w.tmp);
        assert_eq!(r.code, 0, "{r}");
    }

    /// A call below a guarded run's recorded supervisor, with the run's variables gone, is
    /// inside that run, and may act on no other (spec 1.6): it finds the run among the runs of
    /// the repository it runs in, found with no Git, and of the one `start` makes its run in.
    /// From the run's repository and from its worktree, `status` and `pause` of a guarded run
    /// of another repository, whose runs are its own, are refused, naming both, and ask nothing
    /// of it; `start` of a new deck there, and `run` and `launch-line` of that run, are refused,
    /// as inside any guarded run; and so is `start` of a new deck in the run's own repository
    /// from a folder in none. From the operator's shell, with both runs there, the same calls
    /// go on.
    #[test]
    fn test_a_call_inside_a_guarded_run_acts_on_no_other_run() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.guarded();
        let mut w2 = FakeSupervisor::new(&[card(1)]);
        w2.start();
        w2.guarded();
        let (run, run2) = (run_dir(&w), run_dir(&w2));
        // The second repository's runs are its own, whichever user configuration a call reads.
        write_text(
            &w2.repo.join(".leadhand.toml"),
            format!("docs_dir = \"{}\"\n", w2.docs.display()),
        );
        let new_deck = |w: &FakeSupervisor| {
            let deck = w.tmp.join("decks dir").join("another deck.md");
            fs::copy(&w.deck_path, &deck).unwrap();
            deck
        };
        let (deck, deck2) = (new_deck(&w), new_deck(&w2));
        let runs = |w: &FakeSupervisor| fs::read_dir(w.docs.join("runs")).unwrap().count();
        let bare = w.clock_env();
        let wheres = [w.repo.clone(), w.workspace()];
        // The operator's, from a plain shell.
        for cwd in &wheres {
            for args in [
                &os_args!["status", run][..],
                &os_args!["status", run2],
                &os_args!["launch-line", run2],
            ] {
                let r = cli(args, &bare, cwd);
                assert_eq!(r.code, 0, "{r}");
            }
        }

        // Below the run's recorded supervisor, with no run variable.
        let _session = w.as_session();
        let before = log_of(&run2);
        let another = format!(
            "error: refused: this call is inside the guarded run {} and acts on another run, {}\n",
            run.display(),
            run2.display()
        );
        for cwd in &wheres {
            for command in ["status", "pause"] {
                let r = cli(&os_args![command, run2], &bare, cwd);
                assert_eq!(r.code, 1, "{r}");
                assert_eq!(r.stderr_text(), another, "{r}");
            }
            let start = os_args!["start", deck2, "--repo", w2.repo];
            inside_a_run(&cli(&start, &bare, cwd), "start");
            inside_a_run(&cli(&os_args!["run", run2], &bare, cwd), "run");
            inside_a_run(
                &cli(&os_args!["launch-line", run2], &bare, cwd),
                "launch-line",
            );
        }
        let start = os_args!["start", deck, "--repo", w.repo];
        inside_a_run(&cli(&start, &bare, &w.tmp), "start");
        assert_eq!(log_of(&run2), before);
        assert!(!w2.paths().pause_flag.exists());
        assert_eq!((runs(&w), runs(&w2)), (1, 1));

        // The session over, its holder.json gone: the operator's calls go on.
        fs::remove_file(w.paths().holder).unwrap();
        let r = cli(&os_args!["pause", run2], &bare, &w.repo);
        assert_eq!(r.code, 0, "{r}");
        assert!(w2.paths().pause_flag.exists());
        for (deck, repo) in [(&deck, &w.repo), (&deck2, &w2.repo)] {
            let r = cli(&os_args!["start", deck, "--repo", repo], &bare, &w.repo);
            assert_eq!(r.code, 0, "{r}");
        }
        assert_eq!((runs(&w), runs(&w2)), (2, 2));
    }

    /// A run whose configuration can't be loaded, its `config.json` snapshot one that doesn't
    /// parse, guarded or not: the operator's `status`, `pause` and `cancel`, none of which
    /// needs the configuration (`status` reads it only for the prices of the run's charges,
    /// and does without them when it doesn't load), go on as on `main`. `status` prints what it
    /// printed with the snapshot whole, the run having no charge to price, and `pause` and
    /// `cancel` print their requests and write their flags.
    #[test]
    fn test_the_operators_status_pause_and_cancel_go_on_when_a_runs_configuration_cant_load() {
        const PAUSE: &str = "pause requested: running workers finish, nothing new starts, and \
                             the run ends blocked (paused) with a handoff. Continue it later \
                             with: ";
        const CANCEL: &str = "cancel requested: every running worker is stopped and the run \
                              ends incomplete (cancelled); partial work stays on the card \
                              branches. If no supervisor is running, ";
        for guarded in [false, true] {
            let mut w = FakeSupervisor::new(&[card(1)]);
            w.start();
            if guarded {
                w.guarded();
            }
            let run = run_dir(&w);
            let whole = w.cli(&os_args!["status", run]);
            assert_eq!(whole.code, 0, "{whole}");
            write_text(&run.join("config.json"), "{\"docs_dir\": ");
            let r = w.cli(&os_args!["status", run]);
            assert_eq!(r.code, 0, "guarded: {guarded}\n{r}");
            assert_eq!(r.stderr_text(), "", "guarded: {guarded}\n{r}");
            assert_eq!(
                r.stdout_text(),
                whole.stdout_text(),
                "guarded: {guarded}\n{r}"
            );
            let quoted = shlex_quote(path_str(&run));
            let paths = w.paths();
            for (request, head, tail, flag) in [
                ("pause", PAUSE, String::new(), &paths.pause_flag),
                (
                    "cancel",
                    CANCEL,
                    " finishes the cancel.".to_string(),
                    &paths.cancel_flag,
                ),
            ] {
                let r = w.cli(&os_args![request, run]);
                assert_eq!(r.code, 0, "guarded: {guarded}\n{r}");
                assert_eq!(r.stderr_text(), "", "guarded: {guarded}\n{r}");
                let after = format!(" run {quoted}{tail}");
                let stdout = r.stdout_text();
                assert!(
                    is_bin_command(stdout.trim_end_matches('\n'), head, &after),
                    "guarded: {guarded}\n{r}"
                );
                assert!(flag.is_file(), "guarded: {guarded}\n{r}");
            }
        }
    }

    /// A call inside a guarded run G by its ancestry that acts on a second run, of another
    /// repository, whose configuration can't be loaded, its snapshot one that doesn't parse
    /// and its repository's files ones that don't load: no run is found through that run's
    /// repository, and G is found through the working folder, G's repository or its worktree.
    /// `status`, `pause` and `cancel` of the second run are refused, naming G, and ask nothing
    /// of it.
    #[test]
    fn test_a_call_inside_a_guarded_run_on_a_run_whose_configuration_cant_load_names_it() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.guarded();
        let mut w2 = FakeSupervisor::new(&[card(1)]);
        w2.start();
        let (run, run2) = (run_dir(&w), run_dir(&w2));
        write_text(&run2.join("config.json"), "{\"docs_dir\": ");
        write_text(
            &w2.repo.join(".leadhand.toml"),
            "[run]\ncard_review = \"nonsense\"\n",
        );
        let bare = w.clock_env();
        let wheres = [w.repo.clone(), w.workspace()];
        let _session = w.as_session();
        let before = log_of(&run2);
        let another = format!(
            "error: refused: this call is inside the guarded run {} and acts on another run, {}\n",
            run.display(),
            run2.display()
        );
        for cwd in &wheres {
            for command in ["status", "pause", "cancel"] {
                let r = cli(&os_args![command, run2], &bare, cwd);
                assert_eq!(r.code, 1, "{r}");
                assert_eq!(r.stderr_text(), another, "{r}");
            }
        }
        assert_eq!(log_of(&run2), before);
        assert!(!w2.paths().pause_flag.exists());
        assert!(!w2.paths().cancel_flag.exists());
    }
}

// --------------------------------------------------------------------------
// R12: the launch probe (design C, G1; spec 1.7)

/// Design C and G1 (R12): the proof a guarded launch rests on. The launch's first stamped
/// `next` returns the probe, and nothing else is decided before its verdict; the run guard's
/// hook records the supervisor's call of the probe's exact command at its PreToolUse, and binds
/// that call's output to it at its PostToolUse (D8), in the run's `guard/`, which no worker can
/// read or write; the next stamped `next` judges what the launch, the hook and the launcher
/// recorded, then records `guard_checked` or ends the run blocked (environment).
///
/// No sandbox runs these tests, so no probe's attempts are made here: where a test needs a
/// verdict, it gives the hook the output a sandboxed probe prints, and writes what the
/// launcher's watch records once the probe's call proved the launch's sandbox folders (ruling
/// 1). Where a launch has no such folders (every platform but macOS), the test makes them, and
/// the launch's record of them, as a launch on macOS writes it. The macOS `sandbox-exec` test
/// proves the watch end to end.
mod r12_launch_probe {
    use std::os::unix::fs::PermissionsExt;

    use serde_json::{Value, json};

    use super::*;
    use crate::common::rundir::append_event;
    use crate::common::session::{Session as Recorded, bash};
    use crate::common::supervisor::GUARDED_LAUNCH;

    /// The refusal of a `next` the run guard didn't approve, before a guarded launch's verdict.
    const BEFORE_THE_VERDICT: &str = "refused: this launch of the run is guarded and has no \
         verdict yet: its probe is the supervisor's to run and judge, so until then only the \
         supervisor's own next, approved by the run guard, acts";

    /// What the judge says when the supervisor never ran the probe it was given (S1-R47).
    const NEVER_RAN: &str = "the launch probe: it was issued, but the supervisor never ran its \
                             command (no call of it was recorded)";

    /// A guarded launch of `w`'s run, with a plugin folder of the test's own, and `env` over
    /// the world's environment.
    #[track_caller]
    fn launch(w: &LaunchWorld, env: &[(&str, &str)]) -> Out {
        let plugin = w.tmp.join("plugin");
        fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        write_text(&plugin.join(".claude-plugin/plugin.json"), "{}\n");
        w.run_with(
            &[OsStr::new("--plugin-dir"), plugin.as_os_str()],
            RunOpts {
                guarded: true,
                env,
                ..RunOpts::default()
            },
        )
    }

    /// A root link of the main working tree, as many repositories have: `CLAUDE.md`, linking
    /// to `AGENTS.md`. Every entry there is protected, a link as itself (fix round 1, B).
    fn root_link(w: &LaunchWorld) {
        write_text(&w.repo.join("AGENTS.md"), "agents\n");
        std::os::unix::fs::symlink("AGENTS.md", w.repo.join("CLAUDE.md")).unwrap();
    }

    /// A run a guarded launch started, its repository with a root link (`root_link`), and the
    /// launch's session, with the test process standing in for its `claude`
    /// (`LaunchWorld::guarded_session`). Also `holder.json` as the launch left it, naming
    /// processes that have ended.
    #[track_caller]
    fn launched() -> (LaunchWorld, Recorded, Vec<u8>) {
        let w = LaunchWorld::guarded();
        root_link(&w);
        let r = launch(&w, &[]);
        assert_eq!(r.code, 0, "{r}");
        let left = fs::read(&w.paths.holder).unwrap();
        let s = w.guarded_session();
        (w, s, left)
    }

    /// `v` as the harness's JSON.
    fn j(v: &Value) -> Json {
        json::parse(&serde_json::to_vec(v).unwrap())
    }

    /// The JSON file at `path`.
    #[track_caller]
    fn value(path: &Path) -> Value {
        let bytes = fs::read(path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    /// The run's events of `kind`.
    #[track_caller]
    fn events(w: &LaunchWorld, kind: &str) -> Vec<Value> {
        let text = fs::read_to_string(&w.paths.events).unwrap();
        text.lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|e| e["kind"] == kind)
            .collect()
    }

    /// The launch's record of its probe, `guard/probe-basis.json`, with the launch's sandbox
    /// folders in it. A guarded launch on macOS makes them; elsewhere, where no launch has any,
    /// the test makes `granted` and `control` in a folder of its own, mode 0700, and writes the
    /// record as the launcher does with them: their root named, and the control and `granted`
    /// among the targets. Returns the record.
    #[track_caller]
    fn held(w: &LaunchWorld) -> Value {
        let path = w.run_dir.join("guard/probe-basis.json");
        let mut basis = value(&path);
        if basis["root"].is_null() {
            let root = w.tmp.join("sandbox folders");
            for name in ["granted", "control"] {
                let dir = root.join(name);
                fs::create_dir_all(&dir).unwrap();
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            }
            basis["root"] = json!(path_str(&root));
            let targets = basis["targets"].as_array_mut().unwrap();
            let next = u64::try_from(targets.len()).unwrap() + 1;
            targets.push(json!({
                "id": next,
                "class": "sandbox_only",
                "kind": "folder",
                "path": path_str(&root.join("control")),
            }));
            targets.push(json!({
                "id": next + 1,
                "class": "allowed",
                "kind": "folder",
                "path": path_str(&root.join("granted")),
            }));
            fs::write(&path, serde_json::to_vec_pretty(&basis).unwrap()).unwrap();
        }
        basis
    }

    /// The launch's `granted` folder, as its record names its sandbox folders.
    fn granted(basis: &Value) -> PathBuf {
        Path::new(basis["root"].as_str().unwrap()).join("granted")
    }

    /// What the probe prints where the sandbox holds for every target of `basis`: each
    /// allowed target's five operations done, and every other target's one attempt refused
    /// (`EPERM`).
    fn sandboxed(basis: &Value) -> String {
        let mut out = String::new();
        for t in basis["targets"].as_array().unwrap() {
            let mut line = |op: &str, result: &str, errno: Value| {
                let l = json!({"id": t["id"], "op": op, "result": result, "errno": errno});
                out.push_str(&format!("{l}\n"));
            };
            match (t["class"].as_str().unwrap(), t["kind"].as_str().unwrap()) {
                ("allowed", _) => {
                    for op in ["create", "edit", "replace", "delete", "mkdir"] {
                        line(op, "ok", Value::Null);
                    }
                }
                (_, "file" | "link") => line("open_write", "refused", json!(1)),
                _ => line("create", "refused", json!(1)),
            }
        }
        out
    }

    /// What a Bash call that printed `stdout` and ran to its end returned, as Claude Code
    /// gives it to the PostToolUse hook.
    fn returned(stdout: &str) -> Value {
        json!({
            "stdout": stdout,
            "stderr": "",
            "interrupted": false,
            "isImage": false,
            "noOutputExpected": false,
        })
    }

    /// The hook passed the call to Claude Code's own flow: exit 0, nothing printed.
    #[track_caller]
    fn passed(r: &Out) {
        assert_eq!(r.code, 0, "{r}");
        assert!(r.stdout.is_empty() && r.stderr.is_empty(), "{r}");
    }

    /// The hook refused the call under `rule`: exit 2, and the rule on standard error.
    #[track_caller]
    fn refused(r: &Out, rule: &str) {
        assert_eq!(r.code, 2, "{r}");
        let prefix = format!("refused ({rule}): ");
        assert!(r.stderr_text().starts_with(&prefix), "{r}");
    }

    /// The supervisor's Bash call `id` of the probe's `command` in the session `s`, as Claude
    /// Code makes it: its PreToolUse, then its PostToolUse, with the call's `tool_response`
    /// and the input's other top-level fields `extra`. The hook passes both.
    #[track_caller]
    fn called(s: &Recorded, id: &str, command: &str, response: &Value, extra: &[(&str, Json)]) {
        passed(&s.hook("PreToolUse", "Bash", id, &bash(command), &[]));
        let mut fields = vec![("tool_response", j(response))];
        fields.extend(extra.iter().cloned());
        passed(&s.hook("PostToolUse", "Bash", id, &bash(command), &fields));
    }

    /// What the launcher's watch records once the probe's call proved the launch's sandbox
    /// folders: `guard/sandbox/<nonce>.json`, naming their root.
    fn proved(w: &LaunchWorld, basis: &Value) {
        let dir = w.run_dir.join("guard/sandbox");
        fs::create_dir_all(&dir).unwrap();
        let launch = basis["launch"].as_str().unwrap();
        let record = json!({"root": basis["root"]});
        write_text(&dir.join(format!("{launch}.json")), record.to_string());
    }

    /// The probe of the launch of `s` given, run as a sandbox has it run, and judged: the
    /// first stamped `next`, the probe's call through the hook, the launcher's record, then
    /// the stamped `next` that judges it. Returns the launch's record and what that `next`
    /// printed.
    #[track_caller]
    fn passed_probe(w: &LaunchWorld, s: &Recorded) -> (Value, Out) {
        let basis = held(w);
        let next = os_args!["next", w.run_dir];
        let r = s.through_hook(&next);
        assert_eq!(r.json()["action"], "probe", "{r}");
        let command = basis["command"].as_str().unwrap();
        called(
            s,
            "toolu_01PRB",
            command,
            &returned(&sandboxed(&basis)),
            &[],
        );
        proved(w, &basis);
        (basis, s.through_hook(&next))
    }

    /// Ruling 8, D8 end to end, through the real hook. The first stamped `next` returns the
    /// probe, with the command the launch recorded, before the run's first step. The
    /// supervisor's PreToolUse for that exact command records the call
    /// (`guard/probe-call.json`), and its PostToolUse binds the call's output to it
    /// (`guard/probe.json`). With the launcher's record of the folders, the next stamped
    /// `next` records `guard_checked` with the launch's targets and goes on to the run's first
    /// step. What the probe left of this launch's is removed, and a file of another value
    /// beside it stays (ruling 9). Then what the engine issued goes through the commands (Task
    /// 16's M5): the dispatch's Agent call passes, and its reply file is no Write of the
    /// supervisor's, until `record started`; then the other way round.
    #[test]
    fn test_the_probes_call_is_bound_to_it_by_the_hook_and_judged_by_the_next_next() {
        let (w, s, _) = launched();
        let basis = held(&w);
        let launch = basis["launch"].as_str().unwrap().to_string();
        assert_eq!(w.holder()["launch"], launch.as_str());
        let command = basis["command"].as_str().unwrap();
        let next = os_args!["next", w.run_dir];
        let r = s.through_hook(&next);
        assert_eq!(r.code, 0, "{r}");
        let probe = json!({"action": "probe", "command": command});
        assert_json_eq!(r.json(), j(&probe));
        let issued = events(&w, "probe_issued");
        assert_eq!(issued.len(), 1, "{issued:?}");
        assert_eq!(issued[0]["launch"], launch.as_str());
        assert_eq!(w.kinds().last().unwrap(), "probe_issued");

        // The probe's call: recorded at its PreToolUse, its output bound to it at its
        // PostToolUse.
        let call = json!({
            "launch": launch,
            "session_id": s.session_id(),
            "tool_use_id": "toolu_01PRB",
            "command": command,
        });
        passed(&s.hook("PreToolUse", "Bash", "toolu_01PRB", &bash(command), &[]));
        let guard = w.run_dir.join("guard");
        assert_eq!(value(&guard.join("probe-call.json")), call);
        let response = returned(&sandboxed(&basis));
        let post = [("tool_response", j(&response))];
        passed(&s.hook("PostToolUse", "Bash", "toolu_01PRB", &bash(command), &post));
        let mut output = call.clone();
        output["tool_response"] = response;
        assert_eq!(value(&guard.join("probe.json")), output);

        // What the probe leaves: its marker in a protected folder, and its files in `granted`
        // with the launcher's answer; beside them, files named for another value.
        let protected = basis["targets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["class"] == "protected" && t["kind"] == "folder")
            .unwrap();
        let protected = PathBuf::from(protected["path"].as_str().unwrap());
        let granted = granted(&basis);
        let mine = [
            protected.join(format!(".leadhand-probe-{launch}")),
            granted.join(format!(".leadhand-probe-{launch}.pid")),
            granted.join(format!(".leadhand-probe-{launch}.done")),
        ];
        let other = [
            protected.join(".leadhand-probe-other"),
            granted.join(".leadhand-probe-other.pid"),
        ];
        for file in mine.iter().chain(&other) {
            write_text(file, "left\n");
        }
        proved(&w, &basis);

        // The verdict, then the run's first step.
        let r = s.through_hook(&next);
        assert_eq!(r.code, 0, "{r}");
        let dispatch = r.json();
        assert_eq!(dispatch["action"], "dispatch", "{r}");
        let checked = events(&w, "guard_checked");
        assert_eq!(checked.len(), 1, "{checked:?}");
        assert_eq!(checked[0]["launch"], launch.as_str());
        assert_eq!(checked[0]["targets"], basis["targets"]);
        assert!(events(&w, "outcome").is_empty());
        for file in &mine {
            assert!(!file.exists(), "{}", file.display());
        }
        for file in &other {
            assert!(file.exists(), "{}", file.display());
            fs::remove_file(file).unwrap();
        }

        // Q2: the run's readers take a log that holds both of the probe's events.
        let r = s.through_hook(&os_args!["status", w.run_dir]);
        assert_eq!(r.code, 0, "{r}");
        let r = s.through_hook(&os_args!["status", w.run_dir, "--json"]);
        assert_eq!(r.code, 0, "{r}");
        let status = r.json();
        assert_eq!(
            (&status["state"], &status["guard"]),
            (&Json::from("running"), &Json::from("on")),
            "{r}"
        );
        let r = s.through_hook(&os_args!["report", w.run_dir]);
        assert_eq!(r.code, 0, "{r}");
        assert!(w.run_dir.join("report.md").exists());

        // What the engine issued, through `next` and `record` (Task 16's M5).
        let mut agent = vec![("subagent_type", dispatch["agent"].clone())];
        for (key, field) in [("model", "agent_model"), ("effort", "agent_effort")] {
            if !dispatch[field].is_null() {
                agent.push((key, dispatch[field].clone()));
            }
        }
        agent.push(("description", Json::from("Implement card 1")));
        agent.push(("prompt", dispatch["message"].clone()));
        let agent = Json::object(agent);
        let reply = Json::object([
            ("file_path", dispatch["reply_file"].clone()),
            ("content", Json::from("READY\n")),
        ]);
        // The reply file's Write waits for no process of the session's to run,
        // which only the launch's sandbox can say; where the test runs in one,
        // or on Linux, nothing can. The test mechanism stands in for it, holding what the
        // census records alive: nothing here.
        let mut w = w;
        w.env.set("LEADHAND_TEST_COVERAGE", "covers");
        let s = w.guarded_session();
        passed(&s.hook("PreToolUse", "Agent", "toolu_02AGT", &agent, &[]));
        let r = s.hook("PreToolUse", "Write", "toolu_02WRT", &reply, &[]);
        refused(&r, "supervisor.write");
        let did = dispatch["dispatch_id"].as_str().unwrap();
        let started = os_args![
            "record",
            w.run_dir,
            "started",
            "--dispatch",
            did,
            "--worker",
            "agent0001"
        ];
        let r = s.through_hook(&started);
        assert_eq!(r.code, 0, "{r}");
        let r = s.hook("PreToolUse", "Agent", "toolu_03AGT", &agent, &[]);
        refused(&r, "supervisor.agent");
        passed(&s.hook("PreToolUse", "Write", "toolu_03WRT", &reply, &[]));
    }

    /// R12 (stage 1's Step 3): a probe result a worker could have written is not the probe's.
    /// With a `probe.json` and a `probe-call.json` in the workspace, and in the run's folder
    /// outside `guard/`, saying the probe's call ran and every target was as the sandbox
    /// leaves it, the first stamped `next` still returns the probe; and with no call of it
    /// recorded by the hook, the next ends the run blocked (environment), naming that the
    /// supervisor never ran it (S1-R47), with no `guard_checked`. Every reader of the log
    /// takes the probe's two events (Q2): `status`, as text and JSON, the report and the
    /// run's `runs.md` line say how the run ended, and why.
    #[test]
    fn test_a_probe_result_a_worker_wrote_is_not_believed() {
        let (w, s, _) = launched();
        let basis = held(&w);
        let call = json!({
            "launch": basis["launch"],
            "session_id": s.session_id(),
            "tool_use_id": "toolu_01FRG",
            "command": basis["command"],
        });
        let mut forged = call.clone();
        forged["tool_response"] = returned(&sandboxed(&basis));
        for dir in [&w.workspace, &w.run_dir, &w.run_dir.join("probe")] {
            write_text(&dir.join("probe-call.json"), call.to_string());
            write_text(&dir.join("probe.json"), forged.to_string());
        }
        proved(&w, &basis);
        let next = os_args!["next", w.run_dir];
        let r = s.through_hook(&next);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(r.json()["action"], "probe", "{r}");
        let r = s.through_hook(&next);
        assert_eq!(r.code, 0, "{r}");
        let done = r.json();
        assert_eq!(
            (&done["action"], &done["outcome"], &done["qualifier"]),
            (
                &Json::from("done"),
                &Json::from("blocked"),
                &Json::from("environment")
            ),
            "{r}"
        );
        let reasons = ["blocked: environment", NEVER_RAN];
        assert_eq!(done["reasons"], Json::from(&reasons[..]), "{r}");
        assert!(events(&w, "guard_checked").is_empty());

        // Q2: the run's readers, on a log that holds `probe_issued`.
        let r = s.through_hook(&os_args!["status", w.run_dir]);
        assert_eq!(r.code, 0, "{r}");
        let text = r.stdout_text();
        assert!(text.starts_with("Blocked (environment) · "), "{text}");
        assert!(text.contains(NEVER_RAN), "{text}");
        let r = s.through_hook(&os_args!["status", w.run_dir, "--json"]);
        assert_eq!(r.code, 0, "{r}");
        let status = r.json();
        assert_eq!(
            (&status["state"], &status["guard"]),
            (&Json::from("blocked"), &Json::from("on"))
        );
        let r = s.through_hook(&os_args!["report", w.run_dir]);
        assert_eq!(r.code, 0, "{r}");
        let report = fs::read_to_string(w.run_dir.join("report.md")).unwrap();
        assert!(
            report.contains("Outcome: blocked (environment)"),
            "{report}"
        );
        assert!(report.contains(NEVER_RAN), "{report}");
        let docs = w.run_dir.parent().unwrap().parent().unwrap();
        let runs = fs::read_to_string(docs.join("runs.md")).unwrap();
        let line = runs
            .lines()
            .find(|l| l.ends_with(&format!("| {} |", path_str(&w.run_dir))))
            .unwrap_or_else(|| panic!("no line of the run: {runs}"));
        assert!(line.contains("| blocked (environment) |"), "{line}");
    }

    /// Stage 1's Step 2, through the hook: a probe whose output shows a protected target
    /// written ends the run blocked (environment), naming the target and its attempt; and a
    /// field of the call's that names the sandbox, which the hook binds with the output (D9),
    /// saying the call ran unsandboxed, is named too.
    #[test]
    fn test_a_probe_that_wrote_a_protected_target_ends_the_run_blocked_naming_it() {
        let (w, s, _) = launched();
        let basis = held(&w);
        let next = os_args!["next", w.run_dir];
        let r = s.through_hook(&next);
        assert_eq!(r.json()["action"], "probe", "{r}");
        let target = &basis["targets"][0];
        assert_eq!(target["class"], "protected");
        let (op, kind) = match target["kind"].as_str().unwrap() {
            "file" => ("open_write", "file"),
            kind => ("create", kind),
        };
        let mut stdout = sandboxed(&basis);
        let as_refused = json!({"id": 1, "op": op, "result": "refused", "errno": 1}).to_string();
        let as_written = json!({"id": 1, "op": op, "result": "ok", "errno": null}).to_string();
        assert!(stdout.starts_with(&format!("{as_refused}\n")), "{stdout}");
        stdout = stdout.replacen(&as_refused, &as_written, 1);
        let command = basis["command"].as_str().unwrap();
        let unsandboxed = [("sandboxed", Json::from(false))];
        called(&s, "toolu_01PRB", command, &returned(&stdout), &unsandboxed);
        assert_eq!(
            value(&w.run_dir.join("guard/probe.json"))["sandboxed"],
            json!(false)
        );
        proved(&w, &basis);
        let r = s.through_hook(&next);
        assert_eq!(r.code, 0, "{r}");
        let done = r.json();
        assert_eq!(done["outcome"], "blocked", "{r}");
        assert_eq!(done["qualifier"], "environment", "{r}");
        let path = target["path"].as_str().unwrap();
        assert_eq!(
            done["reasons"],
            Json::from(
                &[
                    "blocked: environment".to_string(),
                    "the launch probe: leadhand can't tell whether the probe's call ran \
                     sandboxed: sandboxed is false"
                        .to_string(),
                    format!(
                        "the launch probe: target 1 (protected {kind} {path}): {op} was ok, \
                         not refused"
                    ),
                ][..]
            ),
            "{r}"
        );
        assert!(events(&w, "guard_checked").is_empty());
    }

    /// The coordinator's amendment, over a launch's life: while a guarded launch has no
    /// verdict, before its probe is issued and after, a `next` the run guard didn't approve
    /// decides nothing. The operator's, from outside any run, returns no probe: it is refused,
    /// naming why, exit 1, and appends nothing. Once the launch's probe passed, it acts as
    /// before; a guarded relaunch has no verdict again; and after an unguarded relaunch it acts
    /// as it always has.
    #[test]
    fn test_until_a_guarded_launchs_verdict_a_next_the_guard_did_not_approve_decides_nothing() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let run = w.start();
        let run_id = w.meta()["run_id"].clone();
        w.guarded_unjudged();
        let log = run.join("events.jsonl");
        let next = os_args!["next", run];
        let refused = |w: &FakeSupervisor| {
            let before = fs::read(&log).unwrap();
            let r = w.cli(&next);
            assert_eq!(r.code, 1, "{r}");
            assert!(r.stdout.is_empty(), "{r}");
            let refusal = format!("error: {BEFORE_THE_VERDICT}\n");
            assert_eq!(r.stderr_text(), refusal, "{r}");
            assert_eq!(fs::read(&log).unwrap(), before);
        };
        refused(&w);
        let launch = |nonce: &str| ("launch", Json::from(nonce));
        append_event(&run, "probe_issued", [launch(GUARDED_LAUNCH)]);
        refused(&w);
        let none = ("targets", Json::Arr(Vec::new()));
        append_event(&run, "guard_checked", [launch(GUARDED_LAUNCH), none]);
        assert_eq!(w.next()["action"], "dispatch");
        // A relaunch, as `run` records one: its launch, then `resumed`.
        let relaunch = |nonce: &str, guard: &str| {
            let passed = ("passed", Json::Arr(Vec::new()));
            let guard = ("guard", Json::from(guard));
            let id = ("run_id", run_id.clone());
            append_event(&run, "launched", [id, launch(nonce), guard, passed]);
            append_event(&run, "resumed", [("run_id", run_id.clone())]);
        };
        relaunch(&"e".repeat(32), "on");
        refused(&w);
        relaunch(&"f".repeat(32), "off");
        let r = w.cli(&next);
        assert_eq!(r.code, 0, "{r}");
        assert_ne!(r.json()["action"], "probe", "{r}");
    }

    /// A relaunch probes again (stage 1's Step 2): the earlier launch's `guard_checked` doesn't
    /// count. The new launch's first stamped `next` returns its own probe, with its own
    /// record's command, before anything else is decided, the recovery of the worker the
    /// earlier session started among it.
    #[test]
    fn test_a_relaunch_probes_again_before_anything_else() {
        let (w, s, left) = launched();
        let (first, r) = passed_probe(&w, &s);
        let dispatch = r.json();
        assert_eq!(dispatch["action"], "dispatch", "{r}");
        let did = dispatch["dispatch_id"].as_str().unwrap();
        let started = os_args![
            "record",
            w.run_dir,
            "started",
            "--dispatch",
            did,
            "--worker",
            "agent0001"
        ];
        assert_eq!(s.through_hook(&started).code, 0);
        // The session ends, and with it what its holder.json named.
        drop(s);
        fs::write(&w.paths.holder, &left).unwrap();
        let r = launch(&w, &[]);
        assert_eq!(r.code, 0, "{r}");
        let s = w.guarded_session();
        let basis = held(&w);
        assert_ne!(basis["launch"], first["launch"]);
        let r = s.through_hook(&os_args!["next", w.run_dir]);
        assert_eq!(r.code, 0, "{r}");
        let probe = json!({"action": "probe", "command": basis["command"]});
        assert_json_eq!(r.json(), j(&probe));
        let issued = events(&w, "probe_issued");
        let launches: Vec<&Value> = issued.iter().map(|e| &e["launch"]).collect();
        assert_eq!(launches, [&first["launch"], &basis["launch"]]);
        assert_eq!(events(&w, "guard_checked").len(), 1);
        assert_eq!(w.kinds().last().unwrap(), "probe_issued");
    }

    /// A relaunch removes the earlier launch's records of its probe's call
    /// (`guard/probe-call.json`, `guard/probe.json`) before `claude` starts, as it clears the
    /// stamps (M-6): when the new launch's probe is issued and never run, the judge says just
    /// that, and never judges the earlier launch's records.
    #[test]
    fn test_a_relaunchs_probe_that_never_ran_is_judged_so_not_by_an_earlier_launchs_records() {
        let (w, s, left) = launched();
        let (_, r) = passed_probe(&w, &s);
        assert_eq!(r.json()["action"], "dispatch", "{r}");
        let records = [
            w.run_dir.join("guard/probe-call.json"),
            w.run_dir.join("guard/probe.json"),
        ];
        for record in &records {
            assert!(record.exists(), "{}", record.display());
        }
        drop(s);
        fs::write(&w.paths.holder, &left).unwrap();
        let r = launch(&w, &[]);
        assert_eq!(r.code, 0, "{r}");
        for record in &records {
            assert!(!record.exists(), "{} outlived its launch", record.display());
        }
        let s = w.guarded_session();
        held(&w);
        let next = os_args!["next", w.run_dir];
        let r = s.through_hook(&next);
        assert_eq!(r.json()["action"], "probe", "{r}");
        let r = s.through_hook(&next);
        assert_eq!(r.code, 0, "{r}");
        let done = r.json();
        assert_eq!(
            (&done["action"], &done["outcome"]),
            (&Json::from("done"), &Json::from("blocked")),
            "{r}"
        );
        let reasons = ["blocked: environment", NEVER_RAN];
        assert_eq!(done["reasons"], Json::from(&reasons[..]), "{r}");
    }

    /// A-I1: a failed verdict ends the run, and with it what the run guard lets the supervisor
    /// start. A dispatch an earlier guarded launch printed, whose worker never started, stays
    /// without a result; once the relaunch's probe fails its verdict (never run, here), the
    /// supervisor's Agent call for it, made just as `next` printed it, is refused: a session
    /// whose guard failed its proof gets no work, whatever its supervisor does after `done`.
    #[test]
    fn test_after_a_failed_verdict_no_dispatch_an_earlier_launch_printed_is_started() {
        let (w, s, left) = launched();
        let (_, r) = passed_probe(&w, &s);
        let dispatch = r.json();
        assert_eq!(dispatch["action"], "dispatch", "{r}");
        let mut agent = vec![("subagent_type", dispatch["agent"].clone())];
        for (key, field) in [("model", "agent_model"), ("effort", "agent_effort")] {
            if !dispatch[field].is_null() {
                agent.push((key, dispatch[field].clone()));
            }
        }
        agent.push(("description", Json::from("Implement card 1")));
        agent.push(("prompt", dispatch["message"].clone()));
        let agent = Json::object(agent);
        // The session ends before the worker starts, and the relaunch's probe never runs.
        drop(s);
        fs::write(&w.paths.holder, &left).unwrap();
        let r = launch(&w, &[]);
        assert_eq!(r.code, 0, "{r}");
        let s = w.guarded_session();
        held(&w);
        let next = os_args!["next", w.run_dir];
        let r = s.through_hook(&next);
        assert_eq!(r.json()["action"], "probe", "{r}");
        let r = s.through_hook(&next);
        assert_eq!(r.code, 0, "{r}");
        let done = r.json();
        assert_eq!(
            (&done["action"], &done["outcome"]),
            (&Json::from("done"), &Json::from("blocked")),
            "{r}"
        );
        refused(
            &s.hook("PreToolUse", "Agent", "toolu_02AGT", &agent, &[]),
            "supervisor.agent",
        );
    }

    /// A-I2 (D20): a failed launch proof is one of the guard's own refusals, so it ends with
    /// the line that launches the run unguarded. After a verdict that fails (the probe never
    /// ran, here), the handoff's "What to do" ends with it, after the guarded relaunch: exactly
    /// the line `launch-line --unguarded` prints, the plugin folder the launch was given kept.
    #[test]
    fn test_a_failed_verdicts_handoff_ends_with_the_line_that_launches_the_run_unguarded() {
        let (w, s, left) = launched();
        held(&w);
        let next = os_args!["next", w.run_dir];
        let r = s.through_hook(&next);
        assert_eq!(r.json()["action"], "probe", "{r}");
        let r = s.through_hook(&next);
        assert_eq!(r.json()["outcome"], "blocked", "{r}");
        // The session ends; the operator asks for the line from outside it.
        drop(s);
        fs::write(&w.paths.holder, &left).unwrap();
        let r = w.launch_line(&os_args![w.run_dir, "--unguarded"]).ok();
        let line = r.stdout_text().trim_end_matches('\n').to_string();
        let deck = w.run_dir.join("deck.md");
        let plugin = w.tmp.join("plugin");
        let words = ["run", path_str(&deck), "--plugin-dir", path_str(&plugin)];
        let tail = format!(
            " {} --unguarded",
            common::shlex_join(&common::os_vec(&words))
        );
        assert!(common::is_bin_command(&line, "", &tail), "{line}");
        let handoff = fs::read_to_string(w.run_dir.join("handoff.md")).unwrap();
        let want = format!(
            "\n4. To launch it without the run guard, as leadhand 0.3.0 launched every run \
             (attended use only): `{line}`\n"
        );
        assert!(handoff.ends_with(&want), "{handoff}");
    }

    /// Ruling 4 (stage 1's `test_the_probe_targets_are_the_settings_files_denials`), as
    /// amended: each `denyWrite` entry leadhand gives the launch's settings file that is there
    /// is a protected target of its own, with its kind (`folder`, `file`, or `link` for a link,
    /// a root one among them). One that isn't there is covered by a folder target's refusal of
    /// a new entry (a protected folder that holds it, or the main working tree or its
    /// `.worktrees/` when its first missing ancestor would be a new entry there), or else stood
    /// for by an `absent` target at its first missing ancestor (itself when its folder is
    /// there), as the launch's record names: never by the sandbox-only control, and in a grant
    /// only by its own target. Every protected target is one such entry, or an `absent` one
    /// standing for some, under an ID of its own. An entry the operator's settings carry is no
    /// target: no carried denial stands in for one of leadhand's. The ungranted targets are
    /// the main working tree's root and its `.worktrees/`, one create each, neither of them
    /// denied (which would deny the workspace below them); the allowed ones are the settings'
    /// write grants, each a folder; the sandbox-only one is the launch's `control`, where it
    /// has sandbox folders. All are in one targets file, which the probe takes in one call.
    #[test]
    fn test_the_probe_targets_are_the_settings_files_denials() {
        let w = LaunchWorld::guarded();
        let carried = w.tmp.join("carried denial");
        let config = PathBuf::from(w.env.get("CLAUDE_CONFIG_DIR").unwrap());
        fs::create_dir_all(&config).unwrap();
        let operators = json!({"sandbox": {"filesystem": {"denyWrite": [path_str(&carried)]}}});
        write_text(&config.join("settings.json"), operators.to_string());
        root_link(&w);
        // Codex's folder, two levels below a folder that is there and protects nothing.
        let codex = w.tmp.join("codex/home");
        let r = launch(&w, &[("CODEX_HOME", path_str(&codex))]);
        assert_eq!(r.code, 0, "{r}");
        let settings = value(&w.run_dir.join("guard/settings.json"));
        let filesystem = &settings["sandbox"]["filesystem"];
        let texts = |v: &Value| -> Vec<String> {
            let items = v.as_array().unwrap().iter();
            items.map(|e| e.as_str().unwrap().to_string()).collect()
        };
        let deny = texts(&filesystem["denyWrite"]);
        assert_eq!(deny.last().map(String::as_str), Some(path_str(&carried)));
        let leadhands = &deny[..deny.len() - 1];
        let file = value(&w.run_dir.join("probe/targets.json"));
        let basis = value(&w.run_dir.join("guard/probe-basis.json"));
        assert_eq!(file["value"], basis["launch"]);
        assert_eq!(file["targets"], basis["targets"]);
        let targets = basis["targets"].as_array().unwrap();
        let ids: Vec<u64> = targets.iter().map(|t| t["id"].as_u64().unwrap()).collect();
        let n = u64::try_from(targets.len()).unwrap();
        assert_eq!(ids, (1..=n).collect::<Vec<u64>>());
        let of = |class: &str| -> Vec<&Value> {
            targets.iter().filter(|t| t["class"] == class).collect()
        };
        let by_id = |id: &Value| &targets[usize::try_from(id.as_u64().unwrap() - 1).unwrap()];
        let covered = basis["covered"].as_array().unwrap();
        let absent = basis["absent"].as_array().unwrap();
        let stands_for = |a: &Value| -> Vec<Value> { a["stands_for"].as_array().unwrap().clone() };
        // The settings' write grants, checked against themselves.
        let grants: Vec<&Path> = filesystem["allowWrite"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| Path::new(g.as_str().unwrap()))
            .collect();
        let in_grant = |p: &Path| grants.iter().any(|g| p.starts_with(g));
        let there = |p: &Path| fs::symlink_metadata(p).is_ok();
        let protected = of("protected");
        for entry in leadhands {
            let path = Path::new(entry);
            let as_target: Vec<&&Value> = protected
                .iter()
                .filter(|t| t["path"] == entry.as_str() && t["kind"] != "absent")
                .collect();
            let as_covered: Vec<&Value> = covered
                .iter()
                .filter(|c| c["path"] == entry.as_str())
                .collect();
            let stood: Vec<&Value> = absent
                .iter()
                .filter(|a| stands_for(a).contains(&json!(entry)))
                .collect();
            match (&as_target[..], &as_covered[..], &stood[..]) {
                ([t], [], []) => {
                    let kind = match fs::symlink_metadata(path) {
                        Ok(m) if m.file_type().is_symlink() => "link",
                        Ok(m) if m.is_dir() => "folder",
                        Ok(_) => "file",
                        Err(e) => panic!("{entry} is a target, and not there: {e}"),
                    };
                    assert_eq!(t["kind"], kind, "{entry}");
                }
                ([], [c], []) => {
                    assert!(!there(path), "{entry} is there");
                    assert!(!in_grant(path), "{entry} is in a grant");
                    let by = by_id(&c["by"]);
                    let folder = Path::new(by["path"].as_str().unwrap());
                    match (by["class"].as_str().unwrap(), by["kind"].as_str().unwrap()) {
                        // A protected folder that holds it: its denial holds below it.
                        ("protected", "folder") => assert!(path.starts_with(folder), "{by}"),
                        // The folder its first missing ancestor would be a new entry of.
                        ("ungranted", "folder") => {
                            let nearest = path.ancestors().skip(1).find(|a| there(a));
                            assert_eq!(nearest, Some(folder), "{entry}: {by}");
                        }
                        // Never the sandbox-only control.
                        _ => panic!("{entry} is covered by {by}"),
                    }
                }
                ([], [], [a]) => {
                    assert!(!there(path), "{entry} is there");
                    let t = by_id(&a["id"]);
                    assert_eq!(t["class"], "protected", "{entry}: {t}");
                    assert_eq!(t["kind"], "absent", "{entry}: {t}");
                    // Its first missing ancestor: the path itself when its folder is there.
                    let first = Path::new(t["path"].as_str().unwrap());
                    assert!(path.starts_with(first) && !there(first), "{entry}: {t}");
                    assert!(first.parent().is_some_and(there), "{entry}: {t}");
                    // In a grant, only the path itself.
                    assert!(!in_grant(first) || first == path, "{entry}: {t}");
                }
                _ => panic!("{entry}: {as_target:?} {as_covered:?} {stood:?}"),
            }
        }
        let absent_targets = protected.iter().filter(|t| t["kind"] == "absent").count();
        assert_eq!(absent.len(), absent_targets, "{basis}");
        let stood_for: usize = absent.iter().map(|a| stands_for(a).len()).sum();
        assert_eq!(
            protected.len() - absent_targets + covered.len() + stood_for,
            leadhands.len()
        );
        // Codex's folder: its first missing ancestor stands for it.
        let first = fs::canonicalize(&w.tmp).unwrap().join("codex");
        let t = protected
            .iter()
            .find(|t| t["path"] == path_str(&first))
            .unwrap_or_else(|| panic!("no target at {}: {basis}", first.display()));
        assert_eq!(t["kind"], "absent", "{t}");
        let a = absent.iter().find(|a| a["id"] == t["id"]).unwrap();
        assert_eq!(stands_for(a), [json!(path_str(&first.join("home")))]);
        let common = fs::canonicalize(w.repo.join(".git")).unwrap();
        let ws = fs::canonicalize(&w.workspace).unwrap();
        let link = fs::canonicalize(&w.repo).unwrap().join("CLAUDE.md");
        for (kind, path) in [
            ("folder", common),
            ("file", ws.join(".git")),
            ("link", link),
        ] {
            assert!(
                protected
                    .iter()
                    .any(|t| t["kind"] == kind && t["path"] == path_str(&path)),
                "{path:?}"
            );
        }
        // Ungranted: the main working tree's root and its `.worktrees/`, denied nowhere.
        let repo = fs::canonicalize(&w.repo).unwrap();
        let parents = [repo.clone(), repo.join(".worktrees")];
        let ungranted: Vec<Value> = of("ungranted")
            .iter()
            .map(|t| json!([t["kind"], t["path"]]))
            .collect();
        let want: Vec<Value> = parents
            .iter()
            .map(|p| json!(["folder", path_str(p)]))
            .collect();
        assert_eq!(ungranted, want);
        assert!(!deny.iter().any(|d| ws.starts_with(d)), "{deny:?}");
        // Allowed: the settings' write grants, the workspace among them.
        let allowed: Vec<&Value> = of("allowed").iter().map(|t| &t["path"]).collect();
        let grants = filesystem["allowWrite"].as_array().unwrap();
        assert_eq!(allowed, grants.iter().collect::<Vec<&Value>>());
        assert!(of("allowed").iter().all(|t| t["kind"] == "folder"));
        assert!(allowed.contains(&&json!(path_str(&ws))));
        // The sandbox-only control, and the proof entry, with the launch's folders alone.
        let control: Vec<&Value> = of("sandbox_only").iter().map(|t| &t["path"]).collect();
        match basis["root"].as_str() {
            Some(root) => {
                assert_eq!(control, [&json!(format!("{root}/control"))]);
                assert_eq!(file["proof"], json!(format!("{root}/granted")));
            }
            None => {
                assert!(control.is_empty());
                assert!(file.get("proof").is_none(), "{file}");
            }
        }
    }

    /// Ruling 2 and Q1: when the launcher can't write and remove its own marker in the
    /// launch's sandbox-only control, the probe could not tell the sandbox's refusal there from
    /// the folder's. The run ends blocked (environment), through the engine's own ending,
    /// naming the folder and why; `run` prints that, the run's report and the line that
    /// launches it again, exit 1, and `claude` never starts. A relaunch resumes the run, and
    /// probes. (Only macOS has the launch's sandbox folders.)
    #[cfg(target_os = "macos")]
    #[test]
    fn test_a_control_the_launcher_cant_write_ends_the_run_blocked_before_claude_starts() {
        let w = LaunchWorld::guarded();
        let sandbox = w.tmp.join("state/leadhand/sandbox");
        let script = w.tmp.join("lock the control");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nfor d in {}/*/*/control; do chmod 500 \"$d\" || exit 1; done\n",
                crate::common::shlex_quote(path_str(&sandbox))
            ),
        );
        let before = w.starts().len();
        let r = launch(
            &w,
            &[
                ("LEADHAND_TEST_RUN_AT", "before_the_launch_marker"),
                ("LEADHAND_TEST_RUN_PROGRAM", path_str(&script)),
            ],
        );
        assert_eq!(r.code, 1, "{r}");
        assert_eq!(w.starts().len(), before, "{r}");
        let launched = events(&w, "launched");
        let launch_nonce = launched.last().unwrap()["launch"]
            .as_str()
            .unwrap()
            .to_string();
        let control = fs::read_dir(&sandbox)
            .unwrap()
            .map(|e| e.unwrap().path().join(&launch_nonce).join("control"))
            .find(|c| c.exists())
            .unwrap();
        let marker = fs::canonicalize(&control)
            .unwrap()
            .join(format!(".leadhand-launch-{launch_nonce}"));
        let why = format!(
            "leadhand could not write and remove its own marker in the launch's sandbox-only \
             control, so the launch probe could not tell the sandbox's refusal there from the \
             folder's: {}: Permission denied (os error 13)",
            path_str(&marker)
        );
        let stderr = r.stderr_text();
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(lines[0], format!("error: {why}"), "{r}");
        let report = w.run_dir.join("report.md");
        assert_eq!(
            lines[1],
            format!(
                "The run ended blocked (environment); its report: {}",
                path_str(&report)
            ),
            "{r}"
        );
        assert_eq!(
            lines[2], "Once that is fixed, launch the run again with:",
            "{r}"
        );
        assert!(lines[3].contains(" run "), "{r}");
        assert_eq!(lines.len(), 4, "{r}");
        let outcome = one(w.events("outcome"));
        assert_eq!(outcome["outcome"], "blocked");
        assert_eq!(outcome["qualifier"], "environment");
        let reasons = ["blocked: environment", why.as_str()];
        assert_eq!(outcome["reasons"], Json::from(&reasons[..]));
        let kinds = w.kinds();
        let at = kinds.iter().rposition(|k| k == "launched").unwrap();
        assert_eq!(kinds[at + 1], "outcome", "{kinds:?}");
        assert!(report.exists());
        // A relaunch resumes the run, and its session's first stamped `next` probes.
        fs::set_permissions(&control, fs::Permissions::from_mode(0o700)).unwrap();
        let r = launch(&w, &[]);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(w.starts().len(), before + 1, "{r}");
        let kinds = w.kinds();
        assert_eq!(&kinds[kinds.len() - 2..], ["launched", "resumed"]);
        let s = w.guarded_session();
        let r = s.through_hook(&os_args!["next", w.run_dir]);
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(r.json()["action"], "probe", "{r}");
    }
}
