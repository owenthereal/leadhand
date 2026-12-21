//! `start` in Rust: in-place runs refused and the repository taken from the main working tree
//! (deliberate change 1), the run record in the run worktree's admin folder (spec, "Which
//! repository and run a directory belongs to"), and the conventions for the commands a person
//! types (`--json`, the fix command alone on the last line). Rust-only while the Python
//! reference existed.
//!
//! The Rust form of the Python contract suite's `contract_rust_start`. `start` keeps its contract
//! output: `run: <dir>` for a new run, or its note naming the existing unfinished run. The
//! reference-only test `contract_layouts.InPlace` pinned the Python's acceptance of
//! `run.worktree = false`, and was not converted.

#[macro_use]
mod common;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use common::engine::run_line;
use common::git::{branches, run_git};
use common::supervisor::{FakeSupervisor, Options, card};
use common::{Out, lines, path_str as s, read_json, realpath};

const NOT_SUPPORTED: &str = "not supported in this version: ";
const RUN_RECORD: &str = "leadhand-run-dir";
const BASE_MARKER: &str = "leadhand-run";

/// The linked worktree's admin folder in the common directory (`<common>/worktrees/<name>`).
#[track_caller]
fn admin_dir(ws: &Path) -> PathBuf {
    PathBuf::from(run_git(ws, &["rev-parse", "--absolute-git-dir"]))
}

/// `start` the world's deck in `repo` (default the world's repo) with `flags`.
#[track_caller]
fn start(w: &FakeSupervisor, flags: &[&str], repo: Option<&Path>) -> Out {
    let mut args: Vec<&OsStr> = vec![
        OsStr::new("start"),
        w.deck_path.as_os_str(),
        OsStr::new("--repo"),
        repo.unwrap_or(&w.repo).as_os_str(),
    ];
    args.extend(flags.iter().map(OsStr::new));
    w.cli(&args)
}

/// `start` created nothing: no runs folder, no branch, no worktree (`assert_nothing_created`).
macro_rules! assert_nothing_created {
    ($w:expr, $before:expr) => {{
        let w: &FakeSupervisor = &$w;
        let before: &[String] = &$before;
        assert!(!w.docs.join("runs").exists());
        assert_eq!(branches(&w.repo), before);
        assert!(!w.repo.join(".worktrees").exists());
        assert_eq!(
            run_git(&w.repo, &["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            1
        );
    }};
}

mod start {
    use super::*;
    use crate::common::git::commit;
    use crate::common::json::Json;
    use crate::common::supervisor::CliOpts;
    use crate::common::{TIMEOUT, cli, run_argv, shlex_quote, shlex_split};

    #[test]
    fn test_start_refuses_run_worktree_false() {
        let w = FakeSupervisor::with_options(
            &[card(1)],
            Options {
                config: "[run]\nworktree = false\n",
                ..Options::default()
            },
        );
        let before = branches(&w.repo);
        let r = start(&w, &[], None);
        assert_eq!(r.code, 1, "{r}");
        assert_eq!(r.stdout_text(), "", "{r}");
        // The first line is the error, worded as every other unsupported setting is.
        let lines = lines(&r.stderr_text());
        assert!(lines[0].starts_with("error: "), "{r}");
        assert!(
            lines[0].contains(&format!("{NOT_SUPPORTED}run.worktree = false")),
            "{r}"
        );
        // No single command fixes a setting: nothing follows the error.
        assert_eq!(lines.len(), 1, "{r}");
        assert_nothing_created!(w, before);
    }

    #[test]
    fn test_start_repo_subdirectory_resolves_to_top() {
        let w = FakeSupervisor::new(&[card(1)]);
        commit(&w.repo, &[("src/deep/a.txt", "a\n")], "src");
        fs::write(
            &w.config_file,
            format!(
                "docs_dir = \"{}\"\n",
                s(&w.tmp.join("docs dir").join("{repo}"))
            ),
        )
        .unwrap();
        let top = realpath(&w.repo);
        let r = start(&w, &[], Some(&w.repo.join("src/deep"))).ok();
        let run_dir = run_line(&r);
        assert!(
            lines(&r.stdout_text()).contains(&format!("run: {}", s(&run_dir))),
            "{r}"
        );
        // {repo} is the top's folder name, and the run belongs to the top.
        assert_eq!(
            run_dir.parent().unwrap(),
            w.docs.join(top.file_name().unwrap()).join("runs")
        );
        let meta = read_json(&run_dir.join("run.json"));
        assert_eq!(meta["repo"].as_os(), Some(top.clone().into_os_string()));
        // The run's worktree sits at the top's .worktrees/, never under the subdirectory.
        let ws = PathBuf::from(meta["workspace"].as_os().unwrap());
        assert_eq!(
            ws,
            top.join(".worktrees").join(run_dir.file_name().unwrap())
        );
        assert_eq!(
            run_git(&ws, &["symbolic-ref", "--short", "HEAD"]),
            meta["branch"].as_str().unwrap()
        );
        assert!(!w.repo.join("src/.worktrees").exists());
        assert!(!w.repo.join("src/deep/.worktrees").exists());
        // The same deck from the top is the same run.
        let again = start(&w, &[], None).ok();
        assert!(
            lines(&again.stdout_text()).contains(&format!("existing run: {}", s(&run_dir))),
            "{again}"
        );
    }

    #[test]
    fn test_start_repo_linked_worktree_resolves_to_main_working_tree() {
        let w = FakeSupervisor::new(&[card(1)]);
        let linked = w.tmp.join("elsewhere/linked wt");
        run_git(
            &w.repo,
            &["worktree", "add", "--quiet", "-b", "side", s(&linked)],
        );
        // Config comes from the main working tree, never from a worktree's copy: this one
        // would be refused.
        fs::write(
            linked.join(".leadhand.toml"),
            "[after_run]\nstep = \"pr\"\n",
        )
        .unwrap();
        fs::write(
            &w.config_file,
            format!(
                "docs_dir = \"{}\"\n",
                s(&w.tmp.join("docs dir").join("{repo}"))
            ),
        )
        .unwrap();
        let top = realpath(&w.repo);
        let r = start(&w, &[], Some(&linked)).ok();
        assert!(!r.stderr_text().contains(NOT_SUPPORTED), "{r}");
        let run_dir = run_line(&r);
        assert_eq!(
            run_dir.parent().unwrap(),
            w.docs.join(top.file_name().unwrap()).join("runs")
        );
        let meta = read_json(&run_dir.join("run.json"));
        assert_eq!(meta["repo"].as_os(), Some(top.clone().into_os_string()));
        assert_eq!(
            PathBuf::from(meta["workspace"].as_os().unwrap()),
            top.join(".worktrees").join(run_dir.file_name().unwrap())
        );
        assert!(!linked.join(".worktrees").exists());
        assert!(!w.tmp.join("elsewhere/.worktrees").exists());
        // The excludes go to the common directory's info/exclude.
        let exclude = lines(&fs::read_to_string(w.repo.join(".git/info/exclude")).unwrap());
        let count = |line: &str| exclude.iter().filter(|l| *l == line).count();
        assert_eq!((count(".worktrees/"), count(".leadhand/")), (1, 1));
        // From a subdirectory of the linked worktree too: the same run.
        fs::create_dir(linked.join("sub dir")).unwrap();
        let again = start(&w, &[], Some(&linked.join("sub dir"))).ok();
        assert!(
            lines(&again.stdout_text()).contains(&format!("existing run: {}", s(&run_dir))),
            "{again}"
        );
    }

    #[test]
    fn test_worktree_records_run_dir_separately_from_leadhand_run() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let first = w.start();
        let second = w.start_new();
        assert_ne!(first, second);
        for run_dir in [&first, &second] {
            let ws = PathBuf::from(
                read_json(&run_dir.join("run.json"))["workspace"]
                    .as_os()
                    .unwrap(),
            );
            let admin = admin_dir(&ws);
            assert_eq!(
                admin.parent().unwrap(),
                realpath(&w.repo.join(".git/worktrees"))
            );
            // The run directory, in its own file beside Git's: the path's bytes and a newline.
            let mut want = run_dir.as_os_str().as_bytes().to_vec();
            want.push(b'\n');
            assert_eq!(fs::read(admin.join(RUN_RECORD)).unwrap(), want);
            // The ownership marker (the evidence base worktree's, holding a run ID) is another
            // file, and the run worktree has none.
            assert!(!admin.join(BASE_MARKER).exists());
            assert!(admin.join("gitdir").is_file());
        }
        // Nothing in the operator's own .git folder or the worktree itself.
        assert!(!w.repo.join(".git").join(RUN_RECORD).exists());
        let ws = PathBuf::from(
            read_json(&first.join("run.json"))["workspace"]
                .as_os()
                .unwrap(),
        );
        assert!(!ws.join(RUN_RECORD).exists());
    }

    #[test]
    fn test_status_inside_worktree_finds_no_run_after_docs_dir_changes() {
        let mut w = FakeSupervisor::new(&[crate::common::supervisor::card_with(
            1,
            crate::common::supervisor::CardOpts {
                title: Some("Recorded run"),
                ..Default::default()
            },
        )]);
        let run_dir = w.start();
        let ws = w.workspace();
        cli(&os_args!["status", run_dir], &w.env, &w.tmp).ok();
        // docs_dir moves after the start: no run under it names the worktree, so there is no
        // candidate, and the worktree's record, which only chooses among candidates, is not
        // read (spec 1.9). `status` says it found no unfinished run under the new runs folder,
        // and nothing more.
        fs::write(
            &w.config_file,
            format!("docs_dir = \"{}\"\n", s(&w.tmp.join("other docs"))),
        )
        .unwrap();
        let deep = ws.join("deep dir");
        fs::create_dir(&deep).unwrap();
        let want = format!(
            "error: no unfinished run of {} under {}\n",
            s(&realpath(&w.repo)),
            s(&w.tmp.join("other docs").join("runs"))
        );
        for cwd in [&ws, &deep] {
            let r = cli(&os_args!["status"], &w.env, cwd);
            assert_eq!(
                (r.code, r.stdout_text(), r.stderr_text()),
                (1, String::new(), want.clone()),
                "cwd={}: {r}",
                cwd.display()
            );
        }
        // The record was there all along (start wrote it); without it, the run is not found
        // either.
        let record = admin_dir(&ws).join(RUN_RECORD);
        fs::remove_file(&record).unwrap_or_else(|e| panic!("removing {}: {e}", record.display()));
        let r = cli(&os_args!["status"], &w.env, &ws);
        assert_eq!(r.code, 1, "{r}");
    }

    #[test]
    fn test_start_json() {
        let w = FakeSupervisor::new(&[card(1)]);
        let r = start(&w, &["--json"], None).ok();
        assert_eq!(r.stdout_text().matches('\n').count(), 1, "{r}");
        let report = r.json();
        assert_eq!(
            common::key_set(&report),
            common::set_of(&["run", "existing", "note"]),
            "{r}"
        );
        let run_dir = PathBuf::from(report["run"].as_os().unwrap());
        assert_json_eq!(
            common::pick(&report, &["existing", "note"]),
            common::jv("[false, null]"),
            "{r}"
        );
        assert!(run_dir.join("run.json").is_file());
        // The same information as the text output: the existing run, with its note.
        let text = start(&w, &[], None).ok();
        let r = start(&w, &["--json"], None).ok();
        assert_json_eq!(
            r.json(),
            common::json::Json::object([
                ("run", s(&run_dir).into()),
                ("existing", true.into()),
                ("note", format!("existing run: {}", s(&run_dir)).into()),
            ]),
            "{r}"
        );
        assert_eq!(
            text.stdout_text(),
            format!("existing run: {}\n", s(&run_dir)),
            "{text}"
        );
        // A new run on a suffixed branch: its note too.
        let r = start(&w, &["--new", "--json"], None).ok();
        let fresh = r.json();
        assert_json_eq!(
            common::pick(&fresh, &["existing", "note"]),
            common::jv(
                r#"[false, "run branch: leadhand/demo-2 (leadhand/demo belongs to another run)"]"#
            ),
            "{r}"
        );
        let fresh_run = PathBuf::from(fresh["run"].as_os().unwrap());
        assert_eq!(
            read_json(&fresh_run.join("run.json"))["branch"],
            "leadhand/demo-2"
        );
    }

    /// A commit no branch holds, with the base's tree and the base as its parent: one a
    /// replacement ref can name.
    #[track_caller]
    fn loose_commit(w: &FakeSupervisor, message: &str) -> String {
        let tree = format!("{}^{{tree}}", w.base);
        run_git(
            &w.repo,
            &["commit-tree", "-p", &w.base, "-m", message, &tree],
        )
    }

    /// run.json's `replace_refs`, when it has one.
    #[track_caller]
    fn replace_refs(run_dir: &Path) -> Option<Json> {
        read_json(&run_dir.join("run.json"))
            .get("replace_refs")
            .cloned()
    }

    #[test]
    fn test_start_records_the_replacement_refs_present_at_start() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let other = loose_commit(&w, "a replacement for the base");
        run_git(&w.repo, &["replace", &w.base, &other]);
        let run_dir = w.start();
        let name = format!("refs/replace/{}", w.base);
        assert_eq!(
            replace_refs(&run_dir),
            Some(Json::object([(name.as_str(), other.as_str().into())]))
        );
    }

    #[test]
    fn test_start_records_no_replacement_refs_as_an_empty_object() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let run_dir = w.start();
        assert_eq!(replace_refs(&run_dir), Some(Json::object([])));
    }

    #[test]
    fn test_a_resumed_start_keeps_the_replacement_refs_the_first_recorded() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let first = loose_commit(&w, "the replacement at start");
        run_git(&w.repo, &["replace", &w.base, &first]);
        let interrupted = w.cli_with(
            &os_args!["start", w.deck_path, "--repo", w.repo],
            CliOpts {
                crash: Some("after_run_worktree_add"),
                ..CliOpts::default()
            },
        );
        assert_eq!(interrupted.code, 97, "{interrupted}");
        // The replacement changes before the second `start` finishes the setup.
        let later = loose_commit(&w, "a later replacement");
        run_git(&w.repo, &["replace", "-f", &w.base, &later]);
        let run_dir = w.start();
        assert!(
            read_json(&run_dir.join("run.json"))
                .get("initializing")
                .is_none()
        );
        let name = format!("refs/replace/{}", w.base);
        assert_eq!(
            replace_refs(&run_dir),
            Some(Json::object([(name.as_str(), first.as_str().into())]))
        );
    }

    /// Every ref in `repo` with the object it names, as `for-each-ref` lists them.
    #[track_caller]
    fn all_refs(repo: &Path) -> Vec<(String, String)> {
        run_git(repo, &["for-each-ref", "--format=%(refname) %(objectname)"])
            .lines()
            .map(|l| {
                let (name, sha) = l.split_once(' ').unwrap();
                (name.to_string(), sha.to_string())
            })
            .collect()
    }

    /// refs-at-start.json's refs, in its order; it must exist.
    #[track_caller]
    fn refs_at_start(run_dir: &Path) -> Vec<(String, String)> {
        let path = run_dir.join("refs-at-start.json");
        assert!(path.is_file(), "start wrote no {}", path.display());
        let Json::Obj(refs) = read_json(&path)["refs"].clone() else {
            panic!("{} has no refs object", path.display())
        };
        refs.into_iter()
            .map(|(k, v)| (String::from_utf8(k).unwrap(), v.as_str().unwrap().into()))
            .collect()
    }

    #[test]
    fn test_start_records_every_ref_outside_the_run() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let other = loose_commit(&w, "another line of work");
        run_git(&w.repo, &["branch", "other", &other]);
        run_git(&w.repo, &["tag", "v1", &w.base]);
        run_git(
            &w.repo,
            &["update-ref", "refs/leadhand/0123456789ab/kept", &other],
        );
        run_git(&w.repo, &["replace", &w.base, &other]);
        let run_dir = w.start();
        let branch = read_json(&run_dir.join("run.json"))["branch"]
            .as_str()
            .unwrap()
            .to_string();
        let run_ref = format!("refs/heads/{branch}");
        let recorded = refs_at_start(&run_dir);
        // Every ref but the run branch (the run has no other yet), with its object.
        let want: Vec<(String, String)> = all_refs(&w.repo)
            .into_iter()
            .filter(|(name, _)| *name != run_ref)
            .collect();
        assert_eq!(recorded, want);
        for name in [
            "refs/heads/main",
            "refs/heads/other",
            "refs/tags/v1",
            "refs/leadhand/0123456789ab/kept",
        ] {
            assert!(
                recorded.iter().any(|(n, _)| n == name),
                "{name}: {recorded:?}"
            );
        }
        let replace = format!("refs/replace/{}", w.base);
        assert!(recorded.contains(&(replace, other.clone())), "{recorded:?}");
        assert!(!recorded.iter().any(|(n, _)| *n == run_ref), "{recorded:?}");
    }

    #[test]
    fn test_a_resumed_start_records_the_refs_when_the_run_starts() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        let interrupted = w.cli_with(
            &os_args!["start", w.deck_path, "--repo", w.repo],
            CliOpts {
                crash: Some("after_run_worktree_add"),
                ..CliOpts::default()
            },
        );
        assert_eq!(interrupted.code, 97, "{interrupted}");
        // A branch made before the second `start` finishes the setup is there when it starts.
        run_git(&w.repo, &["branch", "made-in-between", &w.base]);
        let run_dir = w.start();
        assert!(
            refs_at_start(&run_dir)
                .iter()
                .any(|(n, _)| n == "refs/heads/made-in-between")
        );
    }

    #[test]
    fn test_start_sparse_refusal_ends_with_fix_command() {
        let w = FakeSupervisor::new(&[card(1)]);
        commit(
            &w.repo,
            &[("src/operator.txt", "the operator's tracked content\n")],
            "operator content outside the sparse set",
        );
        fs::write(
            w.repo.join("README.md"),
            "the operator's uncommitted edit\n",
        )
        .unwrap();
        let checkout = || {
            (
                run_git(&w.repo, &["symbolic-ref", "HEAD"]),
                run_git(&w.repo, &["rev-parse", "HEAD"]),
                run_git(&w.repo, &["ls-files", "--stage"]),
                run_git(&w.repo, &["ls-files", "-v"]),
                run_git(&w.repo, &["status", "--porcelain", "--untracked-files=all"]),
                fs::read(w.repo.join("README.md")).unwrap(),
                fs::read(w.repo.join("src/operator.txt")).unwrap(),
            )
        };
        let original_checkout = checkout();
        let before = branches(&w.repo);
        run_git(&w.repo, &["config", "extensions.worktreeConfig", "true"]);
        run_git(
            &w.repo,
            &["sparse-checkout", "set", "--no-cone", "/README.md"],
        );
        let r = start(&w, &[], None);
        assert_eq!(r.code, 1, "{r}");
        let lines = lines(&r.stderr_text());
        assert!(lines[0].starts_with("error: "), "{r}");
        let repo = realpath(&w.repo);
        assert!(
            lines[0].contains(&format!("{NOT_SUPPORTED}{} is a sparse checkout", s(&repo))),
            "{r}"
        );
        assert_nothing_created!(w, before);
        // The last line is the one command that turns it off, alone, and it works as printed.
        assert_eq!(
            lines[1..],
            [format!(
                "git -C {} sparse-checkout disable",
                shlex_quote(s(&repo))
            )],
            "{r}"
        );
        let words = shlex_split(lines.last().unwrap()).expect("shell words");
        let argv: Vec<&OsStr> = words.iter().map(OsStr::new).collect();
        let done = run_argv(&argv, &w.env, &w.tmp, None, TIMEOUT);
        assert_eq!(done.code, 0, "{done}");
        let r = start(&w, &[], None);
        assert_eq!(r.code, 1, "{r}");
        let extension_lines = common::lines(&r.stderr_text());
        assert_eq!(
            extension_lines,
            [
                format!("error: the deck has errors: {NOT_SUPPORTED}extensions.worktreeConfig"),
                format!(
                    "git -C {} config --unset extensions.worktreeConfig",
                    shlex_quote(s(&repo))
                ),
            ],
            "{r}"
        );
        assert_nothing_created!(w, before);
        let words = shlex_split(extension_lines.last().unwrap()).expect("shell words");
        let argv: Vec<&OsStr> = words.iter().map(OsStr::new).collect();
        let done = run_argv(&argv, &w.env, &w.tmp, None, TIMEOUT);
        assert_eq!(done.code, 0, "{done}");
        start(&w, &[], None).ok();
        assert_ne!(branches(&w.repo), before);
        assert_eq!(checkout(), original_checkout);
    }

    /// The one run folder a `start` interrupted by `crash` left.
    #[track_caller]
    fn interrupted_start(w: &FakeSupervisor, crash: &str) -> PathBuf {
        let r = w.cli_with(
            &os_args!["start", w.deck_path, "--repo", w.repo],
            CliOpts {
                crash: Some(crash),
                ..CliOpts::default()
            },
        );
        assert_eq!(r.code, 97, "{r}");
        let mut runs: Vec<PathBuf> = fs::read_dir(w.docs.join("runs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(runs.len(), 1, "{runs:?}");
        runs.pop().unwrap()
    }

    /// leadhand's folder of copies in the world's repository, and its entries' names.
    #[track_caller]
    fn copies(w: &FakeSupervisor) -> (PathBuf, Vec<String>) {
        let folder = w.repo.join(".git").join("leadhand");
        let mut names: Vec<String> = fs::read_dir(&folder)
            .map(|entries| {
                entries
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        (folder, names)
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

    #[test]
    fn test_start_makes_the_runs_copy_with_the_base_before_its_worktree() {
        use std::os::unix::fs::PermissionsExt;
        let w = FakeSupervisor::new(&[card(1)]);
        let before = branches(&w.repo);
        let root = interrupted_start(&w, "after_copy_create");
        let run_id = read_json(&root.join("run.json"))["run_id"]
            .as_str()
            .unwrap()
            .to_string();
        let (folder, names) = copies(&w);
        assert_eq!(names, [run_id.as_str()]);
        let copy = folder.join(&run_id);
        let mode = fs::metadata(&copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o700);
        assert_eq!(
            in_copy(&copy, &["rev-parse", "--is-bare-repository"]),
            "true"
        );
        assert_eq!(in_copy(&copy, &["cat-file", "-t", &w.base]), "commit");
        assert_eq!(
            in_copy(&copy, &["show", &format!("{}:README.md", w.base)]),
            "hello"
        );
        // No worktree yet, and no run branch.
        assert!(!w.repo.join(".worktrees").exists());
        assert_eq!(branches(&w.repo), before);
        let listed = run_git(&w.repo, &["worktree", "list", "--porcelain"]);
        assert_eq!(listed.matches("worktree ").count(), 1, "{listed}");
    }

    #[test]
    fn test_a_start_interrupted_on_either_side_of_the_copy_ends_with_one_copy() {
        for crash in ["before_copy_publish", "after_copy_create"] {
            let mut w = FakeSupervisor::new(&[card(1)]);
            let root = interrupted_start(&w, crash);
            let run_id = read_json(&root.join("run.json"))["run_id"]
                .as_str()
                .unwrap()
                .to_string();
            let published = copies(&w).1.contains(&run_id);
            assert_eq!(published, crash == "after_copy_create", "{crash}");
            assert_eq!(w.start(), root, "{crash}");
            let (folder, names) = copies(&w);
            assert_eq!(names, [run_id.as_str()], "{crash}");
            let copy = folder.join(&run_id);
            assert_eq!(in_copy(&copy, &["cat-file", "-t", &w.base]), "commit");
            let events = fs::read_to_string(root.join("events.jsonl")).unwrap();
            assert_eq!(events.lines().count(), 2, "{crash}: {events}");
            let kinds: Vec<String> = history(&root).into_iter().map(|(k, _, _)| k).collect();
            assert_eq!(
                kinds,
                ["run_started", "requires_leadhand_0_4"],
                "{crash}: {events}"
            );
            let next = w.cli(&os_args!["next", root]);
            assert_eq!(next.json()["action"], "dispatch", "{crash}: {next}");
        }
    }

    /// The kinds, seqs and run IDs of the run's events.
    #[track_caller]
    fn history(root: &Path) -> Vec<(String, i64, Json)> {
        common::read_jsonl(&root.join("events.jsonl"))
            .iter()
            .map(|e| {
                (
                    e["kind"].as_str().unwrap().to_string(),
                    e["seq"].as_i64().unwrap(),
                    e["run_id"].clone(),
                )
            })
            .collect()
    }

    #[test]
    fn test_start_marks_the_run_for_leadhand_0_4_right_after_run_started() {
        // D20: the mark is 0.3.0's `unknown event kind`, so no 0.3.0 launcher opens the run.
        let mut w = FakeSupervisor::new(&[card(1)]);
        let root = w.start();
        let run_id = Json::from(
            read_json(&root.join("run.json"))["run_id"]
                .as_str()
                .unwrap(),
        );
        assert_eq!(
            history(&root),
            [
                ("run_started".to_string(), 1, run_id.clone()),
                ("requires_leadhand_0_4".to_string(), 2, run_id),
            ]
        );
    }

    #[test]
    fn test_a_start_interrupted_after_the_mark_leaves_a_run_no_launcher_takes() {
        // The mark comes before run.json records the workspace, which is when a launcher can
        // first take the run: interrupted between the two, it has none, and no `run` takes it.
        let mut w = FakeSupervisor::new(&[card(1)]);
        let root = interrupted_start(&w, "after_requires_leadhand_0_4");
        let meta = read_json(&root.join("run.json"));
        assert_eq!(meta["initializing"], Json::from(true), "{meta}");
        assert_eq!(meta["workspace"], Json::Null, "{meta}");
        let kinds =
            |root: &Path| -> Vec<String> { history(root).into_iter().map(|e| e.0).collect() };
        assert_eq!(kinds(&root), ["run_started", "requires_leadhand_0_4"]);
        for flags in [&[][..], &["--unguarded"][..]] {
            let mut args = vec![OsStr::new("run"), root.as_os_str()];
            args.extend(flags.iter().map(OsStr::new));
            let r = w.cli(&args);
            assert_eq!(r.code, 1, "{flags:?}: {r}");
            assert!(
                r.stderr_text()
                    .contains("error: run.json: workspace is not an existing absolute directory"),
                "{flags:?}: {r}"
            );
            assert_eq!(kinds(&root), ["run_started", "requires_leadhand_0_4"]);
        }
        // A repeated start completes the same run, keeping its one mark.
        assert_eq!(w.start(), root);
        let meta = read_json(&root.join("run.json"));
        assert!(meta.get("initializing").is_none(), "{meta}");
        assert!(
            common::supervisor::os_path(&meta["workspace"]).is_dir(),
            "{meta}"
        );
        assert_eq!(kinds(&root), ["run_started", "requires_leadhand_0_4"]);
        let next = w.cli(&os_args!["next", root]);
        assert_eq!(next.json()["action"], "dispatch", "{next}");
    }
}
