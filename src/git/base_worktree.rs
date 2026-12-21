//! The run's evidence base worktree, `<repo>/.worktrees/<workspace name>--base` (the Python
//! `engine` module: `_base_worktree`, R60): detached at the run's base commit, so an evidence
//! worker can check that what the run's tests prove did not hold before the run.
//!
//! Before every evidence request it is put back exactly: stale worktree records pruned
//! (`git worktree prune`, as the Python prunes: the branch release, which never prunes, is
//! another matter), created when missing, then detached at the base, hard-reset and cleaned of
//! every untracked and ignored file. This is the one place leadhand resets and cleans, and it
//! does so only in a worktree this run added (bug class 4): `base_worktree_added` is recorded
//! before `git worktree add`; after it, the run's ID is written to the worktree's admin folder
//! (`leadhand-run`, which `git worktree remove` deletes, so a worktree that later replaces it
//! lacks the marker), the run directory beside it (`leadhand-run-dir`, the run record a person's
//! commands look up), and `base_worktree_ready` is recorded. A worktree at the path is the run's
//! only when its registered identity and marker match. Between add and `base_worktree_ready`,
//! recovery requires a saved creation record or a registered checkout. It also checks the
//! detached base commit, clean status including ignored files, and absence of hidden entries.
//! An empty plain folder at the path, which a guarded launch makes so its settings can grant
//! the base worktree by its real path (D24), is no worktree yet: it is added there.
//! Anything else is refused, and so is a path that is a symlink or lies behind one (security
//! review M3), checked again right after the add, since a guarded session may write the path:
//! one that is then no plain folder in place is refused before anything there is used. The
//! operator's checkout is never reset: its only writes here are the prune, the add and the
//! `.worktrees/` exclude (bug class 1).
//!
//! An `ORIG_HEAD` in the base worktree that is a symbolic ref, which the reset would write
//! through, is refused, naming it, before anything there is written (S1-R94).
//!
//! The engine records the two events; this module tells it when (`Record`).

use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use super::cards::{os, refuse_symbolic, text, trim_newlines};
use super::preserve::{hidden_index_entries, lexists, unhide_index_entries};
use super::tree::creation::Creation;
use super::workspace::{ensure_excluded, resolves_in_place, worktrees, write_run_record};
use super::{Git, Tree};
use crate::error::{Error, Result};
use crate::pytext::{py_splitlines_bytes, py_strip, real_path};
use crate::wire::PyStr;

/// The marker in the base worktree's admin folder: the ID of the run that added it (R60).
pub const BASE_MARKER: &str = "leadhand-run";

/// A step of the preparation the engine records, when it is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Record {
    /// `base_worktree_added`: before `git worktree add`.
    Added,
    /// `base_worktree_ready`: after the marker is written.
    Ready,
}

/// What the preparation is given: the run's repository, the base worktree's path, the base
/// commit, the run's ID and directory, and whether the run is in the crash window (an add
/// recorded without its `base_worktree_ready`).
#[derive(Clone, Copy, Debug)]
pub struct BaseWorktree<'a> {
    pub repo: &'a Path,
    pub path: &'a Path,
    pub base: &'a str,
    pub run_id: &'a str,
    pub run_dir: &'a Path,
    pub crash_window: bool,
}

/// Puts the base worktree back exactly, creating it when missing (`_base_worktree`): see the
/// module's comment. Idempotent. `record` is called for each event as it is due. Returns the
/// worktree's path.
pub fn prepare(b: &BaseWorktree, record: &mut dyn FnMut(Record) -> Result<()>) -> Result<PathBuf> {
    let _lock = crate::store::state_lock(b.run_dir)?;
    let path = b.path;
    in_place(b)?;
    let repo_tree = Tree::load(b.run_dir, b.repo)?;
    let repo = Git::in_tree(&repo_tree)?;
    let mut creation = Creation::load(b.run_dir, path, &repo_tree.common, b.base, None)?;
    if lexists(path) {
        if Tree::has_registration(b.run_dir, path)? {
            Tree::load(b.run_dir, path)?;
        } else if let Some(pending) = creation.as_ref().filter(|_| b.crash_window) {
            pending.register(b.run_dir)?;
        } else if empty_folder(path) {
            // The folder a guarded launch makes, so the session's settings can grant it by
            // its real path (D24): no worktree yet, so it is added there.
            std::fs::remove_dir(path).map_err(|e| Error::io(path, e))?;
            Tree::retire_missing(b.run_dir, path)?;
        } else {
            return Err(Error::msg(format!(
                "{} is a worktree this run did not add; it is never reset for the evidence gate; no attributable saved creation record exists. Move it aside (git worktree move or remove), then run next again",
                path.display()
            )));
        }
    } else {
        Tree::retire_missing(b.run_dir, path)?;
    }
    repo.run(&[os("worktree"), os("prune")])?;
    let registered: HashSet<PathBuf> = worktrees(&repo)?
        .iter()
        .filter_map(|w| w.get(&b"worktree"[..]))
        .map(|p| real_path(Path::new(OsStr::from_bytes(p))))
        .collect();
    if lexists(path) && !registered.contains(&real_path(path)) {
        return Err(Error::msg(format!(
            "{} exists but is not a worktree of {}; move it aside",
            path.display(),
            b.repo.display()
        )));
    }
    if lexists(path) && !mine(b) {
        if !(b.crash_window && holds_nothing(b)) {
            return Err(Error::msg(format!(
                "{} is a worktree this run did not add; it is never reset for the evidence gate. \
                 Move it aside (git worktree move or remove), then run next again",
                path.display()
            )));
        }
        claim(b, record)?;
    }
    if !lexists(path) {
        let common = &repo_tree.common;
        ensure_excluded(common, ".worktrees/")?;
        creation = Some(Creation::begin(b.run_dir, path, common, b.base, None)?);
        let pending = creation.as_ref().expect("creation just recorded");
        record(Record::Added)?;
        crate::testing::run_point("before_base_worktree_add");
        repo.run(&[
            os("worktree"),
            os("add"),
            os("--lock"),
            os("--reason"),
            pending.reason(),
            os("--quiet"),
            os("--detach"),
            path.as_os_str(),
            os(b.base),
        ])?;
        crate::testing::crash_point("after_base_worktree_add");
        added_in_place(b)?;
        pending.register(b.run_dir)?;
        claim(b, record)?;
    }
    if let Some(creation) = creation {
        creation.finish(b.run_dir, &repo, &Tree::load(b.run_dir, path)?)?;
    }
    in_place(b)?;
    let git = Git::in_tree(&Tree::load(b.run_dir, path)?)?;
    // The reset writes ORIG_HEAD through a symbolic one, which an evidence worker can leave
    // (S1-R94); the checkout before it writes HEAD itself, never through it.
    refuse_symbolic(&git, OsStr::new("ORIG_HEAD"))?;
    // Or a skip-worktree edit would survive the reset.
    unhide_index_entries(&git)?;
    git.run(&[
        os("checkout"),
        os("--quiet"),
        os("--force"),
        os("--detach"),
        os(b.base),
        os("--"),
    ])?;
    git.run(&[os("reset"), os("--quiet"), os("--hard"), os(b.base)])?;
    // Forced twice, or an untracked nested repository would survive the clean (R6).
    git.run(&[
        os("clean"),
        os("-q"),
        os("-f"),
        os("-f"),
        os("-d"),
        os("-x"),
    ])?;
    Ok(path.to_path_buf())
}

/// The worktree's HEAD and the tracked paths `git status --porcelain --untracked-files=no`
/// lists, each line from its fourth character on, sorted and without repeats
/// (`_base_violation`'s reads).
pub fn head_and_status(git: &Git) -> Result<(String, Vec<PyStr>)> {
    let now = git.run(&[os("rev-parse"), os("--verify"), os("HEAD")])?;
    let now = String::from_utf8_lossy(trim_newlines(&now)).into_owned();
    let dirty = git.run(&[os("status"), os("--porcelain"), os("--untracked-files=no")])?;
    let mut paths: Vec<PyStr> = py_splitlines_bytes(trim_newlines(&dirty))
        .into_iter()
        .filter(|ln| ln.len() > 3)
        .map(|ln| text(&ln[3..]))
        .collect();
    // `sorted({...})`: WTF-8 order is code point order.
    paths.sort();
    paths.dedup();
    Ok((now, paths))
}

/// Refuses a base worktree path that is a symlink or lies behind one below the repository: a
/// symlink there would aim the reset at another worktree (security review M3).
fn in_place(b: &BaseWorktree) -> Result<()> {
    if resolves_in_place(b.repo, b.path) {
        return Ok(());
    }
    Err(Error::msg(format!(
        "{} is a symlink or lies behind one; refusing to reset it. Move it aside",
        b.path.display()
    )))
}

/// Refuses a base worktree path that, right after `git worktree add`, isn't a plain folder in
/// place: a guarded session may write the path (D24), so a worker could have made it a symlink
/// between the check and the add, which then filled the folder the symlink names. Nothing at
/// the path is used: no registration, no marker, no reset. The refusal names what it found, and
/// ends with the command that clears it: the worktree was added with `--lock`, which a plain
/// `git worktree remove` refuses. A path that can't be looked at is named with its error, and
/// no command is offered.
fn added_in_place(b: &BaseWorktree) -> Result<()> {
    let found = std::fs::symlink_metadata(b.path);
    if found.as_ref().is_ok_and(|m| m.is_dir()) && resolves_in_place(b.repo, b.path) {
        return Ok(());
    }
    let word = |w: &OsStr| {
        crate::cli::human::shell_quote(w)
            .to_string_lossy()
            .into_owned()
    };
    let worktree = |action: &str| {
        format!(
            "git -C {} worktree {action} {}",
            word(b.repo.as_os_str()),
            word(b.path.as_os_str())
        )
    };
    let remove = worktree("remove --force --force");
    let path = b.path.display();
    let (head, fix) = match found {
        Ok(m) if m.is_symlink() => {
            let target = std::fs::read_link(b.path).unwrap_or_default();
            (
                format!(
                    "{path} is a symlink to {target}, not the plain folder git worktree add made \
                     there, so nothing in it is used. The command below removes the worktree git \
                     added through it, deleting {target} (git adds only into a folder that is \
                     empty or missing), and then the symlink; then run next again",
                    target = target.display()
                ),
                format!("{remove} && rm {}", word(b.path.as_os_str())),
            )
        }
        Ok(m) if m.is_dir() => match symlinked_ancestor(b.repo, b.path) {
            Some(link) => {
                let target = std::fs::read_link(&link).unwrap_or_default();
                (
                    format!(
                        "{path} lies behind the symlink {} (to {}), so nothing in it is used. The \
                         command below removes the worktree git added there, deleting the folder \
                         it made; then put a plain folder back in the symlink's place and run \
                         next again",
                        link.display(),
                        target.display()
                    ),
                    remove,
                )
            }
            // None found on the way when looked for (one gone by then, say).
            None => (
                format!(
                    "{path} is not in place below {} (it doesn't resolve to itself there), so \
                     nothing in it is used. The command below removes the worktree git added \
                     there, deleting the folder it made; then run next again",
                    b.repo.display()
                ),
                remove,
            ),
        },
        Ok(_) => (
            format!(
                "{path} is no folder, not the plain folder git worktree add made there, so \
                 nothing in it is used. The command below unlocks the worktree git added and \
                 removes what is at the path (next drops the worktree's record itself); then \
                 run next again"
            ),
            format!("{} && rm {}", worktree("unlock"), word(b.path.as_os_str())),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (
            format!(
                "{path} is missing right after git worktree add made it, so nothing is used. \
                 The command below removes the worktree's record; then run next again"
            ),
            remove,
        ),
        // Any other error is named as itself: what is there is unknown, so no command is
        // offered to clear it.
        Err(e) => {
            return Err(Error::msg(format!(
                "{path} can't be looked at right after git worktree add made it ({}), so \
                 nothing in it is used; once it can be, run next again",
                Error::io(b.path, e).message
            )));
        }
    };
    Err(Error::msg(head).with_fix(fix))
}

/// The first folder below `repo` on the way to `path` that is a symlink, if any.
fn symlinked_ancestor(repo: &Path, path: &Path) -> Option<PathBuf> {
    let rel = path.strip_prefix(repo).ok()?;
    let mut at = repo.to_path_buf();
    for part in rel.parent()?.components() {
        at.push(part);
        if std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_symlink()) {
            return Some(at);
        }
    }
    None
}

/// Whether `path` is a plain folder holding nothing.
fn empty_folder(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
        && std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

/// The marker's path in the worktree's admin folder.
fn marker(b: &BaseWorktree) -> Result<PathBuf> {
    Ok(Tree::load(b.run_dir, b.path)?.git_dir.join(BASE_MARKER))
}

/// Whether the worktree's marker names this run.
fn mine(b: &BaseWorktree) -> bool {
    let Ok(marker) = marker(b) else {
        return false;
    };
    std::fs::read(marker)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .is_some_and(|t| py_strip(&t) == b.run_id)
}

/// Whether resetting the worktree loses nothing: detached at the base commit, nothing in
/// `status --ignored`, and no entry hiding an edit behind assume-unchanged (the reset would
/// overwrite it) or skip-worktree (the reset would leave the base off its commit).
fn holds_nothing(b: &BaseWorktree) -> bool {
    let Ok(git) = Tree::load(b.run_dir, b.path).and_then(|tree| Git::in_tree(&tree)) else {
        return false;
    };
    let head = git.run(&[os("rev-parse"), os("--verify"), os("HEAD")]);
    if !head.is_ok_and(|h| trim_newlines(&h) == b.base.as_bytes()) {
        return false;
    }
    let status = git.run(&[
        os("status"),
        os("--porcelain"),
        os("--ignored"),
        os("--untracked-files=all"),
    ]);
    if !status.is_ok_and(|s| trim_newlines(&s).is_empty()) {
        return false;
    }
    if !hidden_index_entries(&git).is_ok_and(|h| h.is_empty()) {
        return false;
    }
    // Detached; on a branch it is someone's.
    !git.ok(&[os("symbolic-ref"), os("--quiet"), os("HEAD")])
}

/// Records the run directory in the worktree's admin folder (`leadhand-run-dir`), then marks
/// the worktree as this run's (`leadhand-run`), then has `base_worktree_ready` recorded. The
/// record comes first: once the marker is there, later preparations see the worktree as the
/// run's (`mine`) and never claim it again, so a record that failed after the marker would stay
/// missing.
fn claim(b: &BaseWorktree, record: &mut dyn FnMut(Record) -> Result<()>) -> Result<()> {
    let marker = marker(b)?;
    write_run_record(&Tree::load(b.run_dir, b.path)?, b.run_dir)?;
    std::fs::write(&marker, format!("{}\n", b.run_id)).map_err(|e| Error::io(&marker, e))?;
    record(Record::Ready)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::fixture::Fixture;
    use crate::runsel::RUN_RECORD;

    const RUN_ID: &str = "abc123abc123";

    fn prepared(f: &Fixture, repo: &Path, crash_window: bool) -> (Result<PathBuf>, Vec<Record>) {
        let base = f.git(repo, &["rev-parse", "HEAD"]);
        let path = repo.join(".worktrees").join("ws--base");
        let run_dir = f.root().join("run dir");
        crate::git::fixture::record_tree(&run_dir, repo).unwrap();
        let mut seen = Vec::new();
        let out = prepare(
            &BaseWorktree {
                repo,
                path: &path,
                base: &base,
                run_id: RUN_ID,
                run_dir: &run_dir,
                crash_window,
            },
            &mut |r| {
                seen.push(r);
                Ok(())
            },
        );
        (out, seen)
    }

    #[test]
    fn a_missing_base_worktree_is_added_marked_and_recorded() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let base = f.git(&repo, &["rev-parse", "HEAD"]);
        let (path, seen) = prepared(&f, &repo, false);
        let path = path.unwrap();
        assert_eq!(seen, [Record::Added, Record::Ready]);
        assert_eq!(f.git(&path, &["rev-parse", "HEAD"]), base);
        let admin = PathBuf::from(f.git(&path, &["rev-parse", "--absolute-git-dir"]));
        assert_eq!(
            std::fs::read_to_string(admin.join(BASE_MARKER)).unwrap(),
            format!("{RUN_ID}\n")
        );
        let record = std::fs::read(admin.join(RUN_RECORD)).unwrap();
        assert_eq!(
            record,
            format!("{}\n", f.root().join("run dir").display()).into_bytes()
        );
        // Prepared again, it is reset and cleaned, and nothing more is recorded.
        f.write(&path, &[("README.md", "edited\n"), ("build/out.o", "x\n")]);
        let (again, seen) = prepared(&f, &repo, false);
        assert_eq!(again.unwrap(), path);
        assert!(seen.is_empty());
        assert_eq!(f.git(&path, &["status", "--porcelain", "--ignored"]), "");
        assert_eq!(
            std::fs::read_to_string(path.join("README.md")).unwrap(),
            "hello\n"
        );
    }

    // S1-R94: the evidence reset (`git reset --hard`) writes ORIG_HEAD through a symbolic one,
    // which an evidence worker, working in the base worktree, can leave in its admin folder.
    // The reset is refused, naming it, and the operator's branch it names stays.
    #[test]
    fn the_evidence_reset_refuses_a_symbolic_orig_head() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let (path, _) = prepared(&f, &repo, false);
        let path = path.unwrap();
        let tip = f.git(
            &repo,
            &["commit-tree", "-m", "the operator's topic", "HEAD^{tree}"],
        );
        f.git(&repo, &["update-ref", "refs/heads/topic", &tip]);
        let admin = PathBuf::from(f.git(&path, &["rev-parse", "--absolute-git-dir"]));
        std::fs::write(admin.join("ORIG_HEAD"), "ref: refs/heads/topic\n").unwrap();
        f.write(&path, &[("README.md", "edited\n")]);
        let (again, _) = prepared(&f, &repo, false);
        assert_eq!(f.git(&repo, &["rev-parse", "refs/heads/topic"]), tip);
        let want = "ORIG_HEAD is a symbolic ref to refs/heads/topic";
        assert!(
            again.as_ref().is_err_and(|e| e.message.contains(want)),
            "{again:?}"
        );
        assert_eq!(
            std::fs::read_to_string(path.join("README.md")).unwrap(),
            "edited\n"
        );
    }

    // Pin (S1-R94): `git checkout --detach` writes HEAD itself, never through it, so an
    // evidence worker that points the base worktree's HEAD at an operator's branch moves
    // nothing: the reset detaches it at the base again. (The release's detach of the run
    // worktree relies on this too.) Git 2.56.1, re-checked under $TMPDIR.
    #[test]
    fn the_evidence_reset_detaches_through_no_symbolic_head() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let base = f.git(&repo, &["rev-parse", "HEAD"]);
        let (path, _) = prepared(&f, &repo, false);
        let path = path.unwrap();
        let tip = f.git(
            &repo,
            &["commit-tree", "-m", "the operator's topic", "HEAD^{tree}"],
        );
        f.git(&repo, &["update-ref", "refs/heads/topic", &tip]);
        f.git(&path, &["symbolic-ref", "HEAD", "refs/heads/topic"]);
        let (again, _) = prepared(&f, &repo, false);
        assert_eq!(again.unwrap(), path);
        assert_eq!(f.git(&repo, &["rev-parse", "refs/heads/topic"]), tip);
        assert_eq!(f.git(&path, &["rev-parse", "HEAD"]), base);
        assert!(!holds_symbolic_head(&f, &path));
    }

    /// Whether the worktree at `path` has a symbolic HEAD.
    fn holds_symbolic_head(f: &Fixture, path: &Path) -> bool {
        let admin = PathBuf::from(f.git(path, &["rev-parse", "--absolute-git-dir"]));
        std::fs::read_to_string(admin.join("HEAD"))
            .unwrap()
            .starts_with("ref:")
    }

    #[test]
    fn a_worktree_this_run_did_not_add_is_never_reset() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let path = repo.join(".worktrees").join("ws--base");
        f.git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "notes",
                path.to_str().unwrap(),
            ],
        );
        f.write(&path, &[("valuable.txt", "keep\n")]);
        for crash_window in [false, true] {
            let (out, seen) = prepared(&f, &repo, crash_window);
            let e = out.unwrap_err();
            assert!(
                e.message.contains("is a worktree this run did not add"),
                "{}",
                e.message
            );
            assert!(seen.is_empty());
            assert_eq!(
                std::fs::read_to_string(path.join("valuable.txt")).unwrap(),
                "keep\n"
            );
        }
    }

    #[test]
    fn a_crash_window_worktree_without_a_saved_creation_is_refused() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let base = f.git(&repo, &["rev-parse", "HEAD"]);
        let path = repo.join(".worktrees").join("ws--base");
        f.git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                path.to_str().unwrap(),
                &base,
            ],
        );
        let (out, _) = prepared(&f, &repo, false);
        assert!(out.is_err(), "outside the crash window it is not the run's");
        let admin = PathBuf::from(f.git(&path, &["rev-parse", "--absolute-git-dir"]));
        let index = std::fs::read(admin.join("index")).unwrap();
        let readme = std::fs::read(path.join("README.md")).unwrap();
        let (out, seen) = prepared(&f, &repo, true);
        let error = out.unwrap_err();
        assert!(
            error
                .message
                .contains("no attributable saved creation record"),
            "{error}"
        );
        assert!(seen.is_empty());
        assert_eq!(std::fs::read(admin.join("index")).unwrap(), index);
        assert_eq!(std::fs::read(path.join("README.md")).unwrap(), readme);
        assert_eq!(f.git(&path, &["rev-parse", "HEAD"]), base);
    }

    #[test]
    fn a_saved_creation_recovers_after_add_before_registration() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let base = f.git(&repo, &["rev-parse", "HEAD"]);
        let path = repo.join(".worktrees/ws--base");
        let run = f.root().join("run dir");
        crate::git::fixture::record_tree(&run, &repo).unwrap();
        let creation = Creation::begin(&run, &path, &repo.join(".git"), &base, None).unwrap();
        f.git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                "--lock",
                "--reason",
                creation.reason().to_str().unwrap(),
                path.to_str().unwrap(),
                &base,
            ],
        );
        let (out, seen) = prepared(&f, &repo, true);
        assert_eq!(out.unwrap(), path);
        assert_eq!(seen, [Record::Ready]);
        assert!(!run.join("git-creation.json").exists());
        let (out, seen) = prepared(&f, &repo, true);
        assert_eq!(out.unwrap(), path);
        assert!(seen.is_empty());
    }

    #[test]
    fn registration_before_the_marker_keeps_recovery_attributable() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let base = f.git(&repo, &["rev-parse", "HEAD"]);
        let path = repo.join(".worktrees/ws--base");
        f.git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                path.to_str().unwrap(),
                &base,
            ],
        );
        crate::git::fixture::record_tree(&f.root().join("run dir"), &path).unwrap();
        let (out, seen) = prepared(&f, &repo, true);
        assert_eq!(out.unwrap(), path);
        assert_eq!(seen, [Record::Ready]);
    }

    #[test]
    fn a_removed_registered_base_is_replaced_and_the_replacement_is_reusable() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let (out, _) = prepared(&f, &repo, false);
        let path = out.unwrap();
        let run = f.root().join("run dir");
        let before = crate::state::read_run_meta(&crate::state::run_paths(&run)).unwrap();
        // An open handle keeps the removed folder's inode number in use, so the re-added
        // folder gets another one, on ext4 as on APFS.
        let held = std::fs::File::open(&path).unwrap();
        f.git(&repo, &["worktree", "remove", path.to_str().unwrap()]);
        let (out, seen) = prepared(&f, &repo, false);
        assert_eq!(out.unwrap(), path);
        assert_eq!(seen, [Record::Added, Record::Ready]);
        let after = crate::state::read_run_meta(&crate::state::run_paths(&run)).unwrap();
        assert_ne!(before.git_identities, after.git_identities);
        drop(held);
        let (out, seen) = prepared(&f, &repo, false);
        assert_eq!(out.unwrap(), path);
        assert!(seen.is_empty());
    }

    // The run record is written before the marker: a claim whose record fails leaves no
    // marker, so the next preparation claims the worktree again rather than taking it as the
    // run's without its record.
    #[test]
    fn a_claim_whose_run_record_fails_leaves_no_marker() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let base = f.git(&repo, &["rev-parse", "HEAD"]);
        let path = repo.join(".worktrees").join("ws--base");
        let run = f.root().join("run dir");
        crate::git::fixture::record_tree(&run, &repo).unwrap();
        let creation = Creation::begin(&run, &path, &repo.join(".git"), &base, None).unwrap();
        f.git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                "--lock",
                "--reason",
                creation.reason().to_str().unwrap(),
                path.to_str().unwrap(),
                &base,
            ],
        );
        let admin = PathBuf::from(f.git(&path, &["rev-parse", "--absolute-git-dir"]));
        // A folder where the record goes: writing the record fails.
        std::fs::create_dir(admin.join(RUN_RECORD)).unwrap();
        let (out, seen) = prepared(&f, &repo, true);
        assert!(out.is_err());
        assert!(seen.is_empty());
        assert!(!admin.join(BASE_MARKER).exists());
        std::fs::remove_dir(admin.join(RUN_RECORD)).unwrap();
        let (out, seen) = prepared(&f, &repo, true);
        assert_eq!(out.unwrap(), path);
        assert_eq!(seen, [Record::Ready]);
        assert!(admin.join(RUN_RECORD).is_file());
        assert!(admin.join(BASE_MARKER).is_file());
    }

    #[test]
    fn a_symlinked_base_worktree_path_is_refused() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let other = f.root().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::create_dir_all(repo.join(".worktrees")).unwrap();
        std::os::unix::fs::symlink(&other, repo.join(".worktrees").join("ws--base")).unwrap();
        let (out, seen) = prepared(&f, &repo, true);
        assert!(
            out.unwrap_err()
                .message
                .contains("is a symlink or lies behind one")
        );
        assert!(seen.is_empty());
    }

    // D24: a guarded launch makes the base worktree's folder, empty, before `claude` starts,
    // so the session's settings can grant it by its real path. The preparation takes that
    // folder as no worktree yet, in or out of the crash window, and adds the worktree there.
    #[test]
    fn an_empty_folder_a_guarded_launch_made_is_where_the_base_worktree_is_added() {
        for crash_window in [false, true] {
            let f = Fixture::new();
            let repo = f.make_repo("repo");
            let base = f.git(&repo, &["rev-parse", "HEAD"]);
            let path = repo.join(".worktrees").join("ws--base");
            std::fs::create_dir_all(&path).unwrap();
            let (out, seen) = prepared(&f, &repo, crash_window);
            assert_eq!(out.unwrap(), path);
            assert_eq!(seen, [Record::Added, Record::Ready]);
            assert_eq!(f.git(&path, &["rev-parse", "HEAD"]), base);
            let admin = PathBuf::from(f.git(&path, &["rev-parse", "--absolute-git-dir"]));
            assert_eq!(
                std::fs::read_to_string(admin.join(BASE_MARKER)).unwrap(),
                format!("{RUN_ID}\n")
            );
        }
    }

    // A folder there that holds anything, without the marker, is still refused, and what it
    // holds stays.
    #[test]
    fn a_folder_holding_anything_without_the_marker_is_still_refused() {
        for held in ["notes.txt", "empty folder/"] {
            let f = Fixture::new();
            let repo = f.make_repo("repo");
            let path = repo.join(".worktrees").join("ws--base");
            std::fs::create_dir_all(&path).unwrap();
            match held.strip_suffix('/') {
                Some(dir) => std::fs::create_dir(path.join(dir)).unwrap(),
                None => std::fs::write(path.join(held), "keep\n").unwrap(),
            }
            let (out, seen) = prepared(&f, &repo, false);
            let e = out.unwrap_err();
            assert!(
                e.message.contains("is a worktree this run did not add"),
                "{}",
                e.message
            );
            assert!(seen.is_empty());
            assert!(path.join(held.trim_end_matches('/')).exists(), "{held}");
        }
    }

    // M5: the check right after `git worktree add`. Each thing it can find at the path is
    // refused with its own text, pinned whole here with the command it ends with, and that
    // command, run as printed, clears the path so the next preparation adds the worktree.

    /// The base worktree added at `path` as `prepare` adds it: its creation record saved, then
    /// `git worktree add --lock` with the record's reason. Returns the base commit.
    fn added_at(f: &Fixture, repo: &Path, path: &Path) -> String {
        added_after(f, repo, path, || {})
    }

    /// `added_at`, with `plant` run between the saved record and the add, where a guarded
    /// session can write the path (`before_base_worktree_add`).
    fn added_after(f: &Fixture, repo: &Path, path: &Path, plant: impl FnOnce()) -> String {
        let base = f.git(repo, &["rev-parse", "HEAD"]);
        let run = f.root().join("run dir");
        crate::git::fixture::record_tree(&run, repo).unwrap();
        let creation = Creation::begin(&run, path, &repo.join(".git"), &base, None).unwrap();
        plant();
        f.git(
            repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                "--lock",
                "--reason",
                creation.reason().to_str().unwrap(),
                path.to_str().unwrap(),
                &base,
            ],
        );
        base
    }

    /// What the check after the add says of `path`.
    fn after_add(f: &Fixture, repo: &Path, path: &Path, base: &str) -> Result<()> {
        added_in_place(&BaseWorktree {
            repo,
            path,
            base,
            run_id: RUN_ID,
            run_dir: &f.root().join("run dir"),
            crash_window: true,
        })
    }

    fn quoted(p: &Path) -> String {
        crate::cli::human::shell_quote(p.as_os_str())
            .to_string_lossy()
            .into_owned()
    }

    /// Runs the refusal's command as printed.
    fn run_fix(e: &Error) {
        let fix = e.fix.as_deref().expect("a command that clears it");
        let ran = std::process::Command::new("sh")
            .arg("-c")
            .arg(fix)
            .output()
            .unwrap();
        assert!(ran.status.success(), "{fix}: {ran:?}");
    }

    /// The next preparation, in the crash window the refusal left, adds the worktree in place.
    fn next_adds_it(f: &Fixture, repo: &Path, path: &Path, base: &str) {
        let (out, seen) = prepared(f, repo, true);
        assert_eq!(out.unwrap(), path);
        assert_eq!(seen, [Record::Added, Record::Ready]);
        assert!(std::fs::symlink_metadata(path).unwrap().is_dir());
        assert!(resolves_in_place(repo, path));
        assert_eq!(f.git(path, &["rev-parse", "HEAD"]), base);
    }

    #[test]
    fn a_symlink_after_the_add_is_refused_with_the_command_that_clears_it() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let path = repo.join(".worktrees").join("ws--base");
        let decoy = f.root().join("decoy");
        std::fs::create_dir_all(repo.join(".worktrees")).unwrap();
        // An empty folder: git adds through a symlink only into one (or a missing path).
        let base = added_after(&f, &repo, &path, || {
            std::fs::create_dir(&decoy).unwrap();
            std::os::unix::fs::symlink(&decoy, &path).unwrap();
        });
        let e = after_add(&f, &repo, &path, &base).unwrap_err();
        assert_eq!(
            e.message,
            format!(
                "{p} is a symlink to {d}, not the plain folder git worktree add made there, so \
                 nothing in it is used. The command below removes the worktree git added \
                 through it, deleting {d} (git adds only into a folder that is empty or \
                 missing), and then the symlink; then run next again",
                p = path.display(),
                d = decoy.display()
            )
        );
        assert_eq!(
            e.fix.as_deref(),
            Some(
                format!(
                    "git -C {r} worktree remove --force --force {p} && rm {p}",
                    r = quoted(&repo),
                    p = quoted(&path)
                )
                .as_str()
            )
        );
        run_fix(&e);
        assert!(std::fs::symlink_metadata(&path).is_err());
        assert!(std::fs::symlink_metadata(&decoy).is_err());
        next_adds_it(&f, &repo, &path, &base);
    }

    #[test]
    fn a_folder_behind_a_symlink_after_the_add_is_refused_with_the_command_that_clears_it() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let link = repo.join(".worktrees");
        let path = link.join("ws--base");
        let elsewhere = f.root().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let base = added_after(&f, &repo, &path, || {
            std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        });
        let e = after_add(&f, &repo, &path, &base).unwrap_err();
        assert_eq!(
            e.message,
            format!(
                "{p} lies behind the symlink {l} (to {t}), so nothing in it is used. The command \
                 below removes the worktree git added there, deleting the folder it made; then \
                 put a plain folder back in the symlink's place and run next again",
                p = path.display(),
                l = link.display(),
                t = elsewhere.display()
            )
        );
        assert_eq!(
            e.fix.as_deref(),
            Some(
                format!(
                    "git -C {} worktree remove --force --force {}",
                    quoted(&repo),
                    quoted(&path)
                )
                .as_str()
            )
        );
        run_fix(&e);
        assert!(std::fs::symlink_metadata(elsewhere.join("ws--base")).is_err());
        // A plain folder back in the symlink's place.
        std::fs::remove_file(&link).unwrap();
        std::fs::create_dir(&link).unwrap();
        next_adds_it(&f, &repo, &path, &base);
    }

    #[test]
    fn a_folder_not_in_place_with_no_symlink_found_is_refused_with_the_command_that_clears_it() {
        // A folder that doesn't resolve to itself below the repository, with no symlink found
        // on the way when it is looked for (one gone by then, say): here, one outside it.
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let path = f.root().join("outside--base");
        let base = added_at(&f, &repo, &path);
        let e = after_add(&f, &repo, &path, &base).unwrap_err();
        assert_eq!(
            e.message,
            format!(
                "{p} is not in place below {r} (it doesn't resolve to itself there), so nothing \
                 in it is used. The command below removes the worktree git added there, \
                 deleting the folder it made; then run next again",
                p = path.display(),
                r = repo.display()
            )
        );
        assert_eq!(
            e.fix.as_deref(),
            Some(
                format!(
                    "git -C {} worktree remove --force --force {}",
                    quoted(&repo),
                    quoted(&path)
                )
                .as_str()
            )
        );
        run_fix(&e);
        assert!(std::fs::symlink_metadata(&path).is_err());
        let listed = f.git(&repo, &["worktree", "list", "--porcelain"]);
        assert!(!listed.contains("outside--base"), "{listed}");
    }

    #[test]
    fn no_folder_after_the_add_is_refused_with_the_command_that_clears_it() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let path = repo.join(".worktrees").join("ws--base");
        let base = added_at(&f, &repo, &path);
        std::fs::remove_dir_all(&path).unwrap();
        std::fs::write(&path, "not a folder\n").unwrap();
        let e = after_add(&f, &repo, &path, &base).unwrap_err();
        assert_eq!(
            e.message,
            format!(
                "{p} is no folder, not the plain folder git worktree add made there, so nothing \
                 in it is used. The command below unlocks the worktree git added and removes \
                 what is at the path (next drops the worktree's record itself); then run next \
                 again",
                p = path.display()
            )
        );
        assert_eq!(
            e.fix.as_deref(),
            Some(
                format!(
                    "git -C {r} worktree unlock {p} && rm {p}",
                    r = quoted(&repo),
                    p = quoted(&path)
                )
                .as_str()
            )
        );
        run_fix(&e);
        assert!(std::fs::symlink_metadata(&path).is_err());
        next_adds_it(&f, &repo, &path, &base);
    }

    #[test]
    fn a_path_missing_after_the_add_is_refused_with_the_command_that_clears_it() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let path = repo.join(".worktrees").join("ws--base");
        let base = added_at(&f, &repo, &path);
        std::fs::remove_dir_all(&path).unwrap();
        let e = after_add(&f, &repo, &path, &base).unwrap_err();
        assert_eq!(
            e.message,
            format!(
                "{p} is missing right after git worktree add made it, so nothing is used. The \
                 command below removes the worktree's record; then run next again",
                p = path.display()
            )
        );
        assert_eq!(
            e.fix.as_deref(),
            Some(
                format!(
                    "git -C {} worktree remove --force --force {}",
                    quoted(&repo),
                    quoted(&path)
                )
                .as_str()
            )
        );
        run_fix(&e);
        let listed = f.git(&repo, &["worktree", "list", "--porcelain"]);
        assert!(!listed.contains("ws--base"), "{listed}");
        next_adds_it(&f, &repo, &path, &base);
    }

    #[test]
    fn a_path_that_cant_be_looked_at_after_the_add_is_refused_naming_the_error() {
        // Only a path that isn't there is called missing; any other error is named as itself.
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let folder = repo.join(".worktrees");
        let path = folder.join("ws--base");
        let base = added_at(&f, &repo, &path);
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o000)).unwrap();
        let e = after_add(&f, &repo, &path, &base).unwrap_err();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            e.message,
            format!(
                "{p} can't be looked at right after git worktree add made it ([Errno 13] \
                 Permission denied: '{p}'), so nothing in it is used; once it can be, run next \
                 again",
                p = path.display()
            )
        );
        assert_eq!(e.fix, None);
        next_adds_it_after_recovery(&f, &repo, &path, &base);
    }

    /// The next preparation, in the crash window, takes the worktree the add made as the run's:
    /// nothing at the path was used or changed.
    fn next_adds_it_after_recovery(f: &Fixture, repo: &Path, path: &Path, base: &str) {
        let (out, seen) = prepared(f, repo, true);
        assert_eq!(out.unwrap(), path);
        assert_eq!(seen, [Record::Ready]);
        assert_eq!(f.git(path, &["rev-parse", "HEAD"]), base);
    }

    #[test]
    fn status_paths_are_read_from_the_fourth_character() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        f.commit(&repo, &[("b c.txt", "1\n"), ("a.txt", "1\n")], "two");
        f.write(&repo, &[("b c.txt", "2\n"), ("a.txt", "2\n")]);
        let git = crate::git::fixture::git_at(&repo).unwrap();
        let (now, paths) = head_and_status(&git).unwrap();
        assert_eq!(now, f.git(&repo, &["rev-parse", "HEAD"]));
        let shown: Vec<String> = paths.iter().map(|p| p.lossy().into_owned()).collect();
        assert_eq!(shown, ["\"b c.txt\"", "a.txt"]);
    }
}
