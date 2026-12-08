//! The run worktree, recognised by identity before leadhand runs Git there (ruling S2-R54;
//! spec, bug classes 1 and 4). Rust-only while the Python reference existed.
//!
//! The Rust form of the Python contract suite's `contract_rust_worktree_identity`. The run worktree
//! `<repo>/.worktrees/<slug>` lies inside the operator's checkout. Once its `.git` file is gone,
//! Git run there finds the operator's repository, so every write meant for the workspace would
//! land in the operator's checkout. Bug class 1: leadhand never checks out, resets, cleans,
//! stashes or stages in the operator's working tree. Bug class 4: the run worktree is
//! recognised by identity, so a folder is acted on as the run's worktree only while Git's top
//! there is the folder itself and the run's repository lists it as a linked worktree.
//!
//! Otherwise the command refuses before it writes anything: exit 1, `error:` naming the
//! workspace and the top Git found, and the one command that fixes it alone on the last line.
//! A fresh run is required: replacing a pointer cannot re-authorize its recorded inode.
//! The scenario is the final review's probe. The Python
//! reference acted on the operator's checkout there, so every test here was Rust-only.

#[macro_use]
mod common;

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use common::git::run_git;
use common::json::Json;
use common::launch_world::World;
use common::supervisor::{FakeSupervisor, card, run_dir, text};
use common::{TIMEOUT, lines, read_text, realpath, run_argv, shlex_split, write_text};

/// What the operator sees of their checkout: branch, HEAD, index (with its flags), status and
/// the tracked file they edited.
#[derive(Debug, PartialEq)]
struct Checkout {
    branch: String,
    head: String,
    index: String,
    flags: String,
    status: String,
    file: String,
}

#[track_caller]
fn checkout(repo: &Path, tracked: &str) -> Checkout {
    Checkout {
        branch: run_git(repo, &["symbolic-ref", "HEAD"]),
        head: run_git(repo, &["rev-parse", "HEAD"]),
        index: run_git(repo, &["ls-files", "--stage"]),
        flags: run_git(repo, &["ls-files", "-v"]),
        status: run_git(repo, &["status", "--porcelain", "--untracked-files=all"]),
        file: read_text(&repo.join(tracked)),
    }
}

fn refusal_head(ws: &Path, repo: &Path) -> String {
    format!(
        "error: the run worktree {} is not a worktree top (Git's top there is {}); leadhand \
         will not run Git there. ",
        ws.display(),
        realpath(repo).display()
    )
}

/// The operator remedy must explicitly bypass the affected unfinished run.
fn fresh_run_command(line: &str, world: &FakeSupervisor) -> Vec<String> {
    let argv = shlex_split(line).expect("a shell line");
    let meta = world.meta();
    assert_eq!(
        argv[1..],
        [
            "start",
            text(&meta["deck_source"]),
            "--repo",
            text(&meta["repo"]),
            "--new"
        ]
    );
    argv
}

/// The run's worktree with its `.git` file gone, and an uncommitted edit of the operator's to a
/// tracked file in their own checkout: the workspace, that file, and the checkout as it is now.
#[track_caller]
fn broken(w: &FakeSupervisor) -> (PathBuf, String, Checkout) {
    let ws = w.workspace();
    let tracked = lines(&run_git(&w.repo, &["ls-files"]))
        .into_iter()
        .next()
        .expect("a tracked file");
    write_text(&w.repo.join(&tracked), "the operator's uncommitted edit\n");
    fs::remove_file(ws.join(".git")).unwrap_or_else(|e| panic!("removing the .git file: {e}"));
    let before = checkout(&w.repo, &tracked);
    (ws, tracked, before)
}

mod missing_git_file {
    use super::*;

    #[test]
    fn test_next_refuses_and_leaves_the_operators_checkout_untouched() {
        // Bug classes 1 and 4: the review's probe. Before the fix, `next` switched the
        // operator's checkout to the card branch and moved the edit onto a leftovers ref.
        let mut w = FakeSupervisor::new(&[card(1), card(2)]);
        w.start();
        let run_id = text(&w.meta()["run_id"]).to_string();
        let (ws, tracked, before) = broken(&w);
        let events = w.events(None);

        let r = w.cli(&os_args!["next", run_dir(&w)]);
        assert_eq!(r.code, 1, "{r}");
        assert_eq!(r.stdout_text(), "", "{r}");
        let lines = lines(&r.stderr_text());
        assert_eq!(lines.len(), 2, "{r}");
        assert_eq!(
            lines[0],
            refusal_head(&ws, &w.repo) + "Start a new run of the deck with:",
            "{r}"
        );
        fresh_run_command(&lines[1], &w);

        // Nothing was written: the operator's checkout, their edit included, is as it was, no
        // leftovers ref holds it, and no event was appended (no `violation` among them).
        assert_eq!(checkout(&w.repo, &tracked), before);
        assert_eq!(
            run_git(
                &w.repo,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    &format!("refs/leadhand/{run_id}/")
                ]
            ),
            ""
        );
        assert_json_eq!(Json::Arr(w.events(None)), Json::Arr(events));
        assert_empty!(w.events("violation"));

        // The fix line creates a new registered checkout, leaves the affected run intact,
        // and lets ordinary work continue without touching the operator's checkout.
        let argv = fresh_run_command(&lines[1], &w);
        let argv: Vec<&OsStr> = argv.iter().map(OsStr::new).collect();
        let fix = run_argv(&argv, &w.env, &w.tmp, None, TIMEOUT);
        if fix.code != 0 {
            panic!("the fresh-run line failed (check=True)\n{fix}");
        }
        let replacement = PathBuf::from(
            fix.stdout_text()
                .lines()
                .find_map(|line| line.strip_prefix("run: "))
                .expect("a new run"),
        );
        assert_ne!(replacement, run_dir(&w));
        assert!(!ws.join(".git").exists());
        let next = w.cli(&os_args!["next", replacement]);
        assert_eq!(next.code, 0, "{next}");
        assert_eq!(next.json()["action"], "dispatch");
        assert_eq!(checkout(&w.repo, &tracked), before);
    }

    #[test]
    fn test_next_names_a_new_run_once_the_worktree_record_is_pruned() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        let (ws, tracked, _) = broken(&w);
        run_git(&w.repo, &["worktree", "prune"]);
        let before = checkout(&w.repo, &tracked);
        let events = w.events(None);

        let r = w.cli(&os_args!["next", run_dir(&w)]);
        assert_eq!(r.code, 1, "{r}");
        let lines = lines(&r.stderr_text());
        assert_eq!(
            lines[0],
            refusal_head(&ws, &w.repo) + "Start a new run of the deck with:",
            "{r}"
        );
        // Alone on the last line: the command that starts a new run of the same deck.
        fresh_run_command(&lines[1], &w);
        assert_eq!(checkout(&w.repo, &tracked), before);
        assert_json_eq!(Json::Arr(w.events(None)), Json::Arr(events));
    }
}

mod run_refuses {
    use super::*;

    #[test]
    fn test_run_refuses_before_the_supervisor_starts() {
        // `run` would start the supervisor in the folder, where every command it runs acts.
        let w = World::new();
        let (ws, tracked, before) = broken(&w.sup);
        let events = w.sup.events(None);

        let r = w.run(&[]);
        assert_eq!(r.code, 1, "{r}");
        let lines = lines(&r.stderr_text());
        assert_eq!(
            lines[0],
            refusal_head(&ws, &w.repo) + "Start a new run of the deck with:",
            "{r}"
        );
        fresh_run_command(lines.last().expect("a last line"), &w.sup);
        assert!(!w.log.exists(), "the supervisor started");
        assert_json_eq!(Json::Arr(w.sup.events(None)), Json::Arr(events));
        assert_eq!(checkout(&w.repo, &tracked), before);
    }
}
