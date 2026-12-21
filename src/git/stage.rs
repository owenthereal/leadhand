//! What a worker left in its workspace, and staging it for the runner's own commit (ruling
//! R39; `gitops.top_and_prefix`, `untracked_files`, `status_entries`, `stage_work`). Clearing
//! the index flags that hide an edit is `preserve`'s.
//!
//! Git names paths from the checkout's top (`--full-name`, status and diff output), and a
//! workspace can be a subdirectory of it (an in-place run started with `--repo
//! <checkout>/<dir>`): such paths are used from the top, and only those under the workspace's
//! prefix belong to it. Paths are text as the Python holds them: Git's bytes decoded with
//! `surrogateescape` (`PyStr::from_os`), so they compare with, and are stored as, the Python's.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::preserve::ScratchIndex;
use super::{GIT_TIMEOUT, Git, split_nul};
use crate::briefs::SCRATCH;
use crate::error::{Error, Failure, Result};
use crate::wire::PyStr;

fn os(s: &str) -> &OsStr {
    OsStr::new(s)
}

fn text(bytes: &[u8]) -> PyStr {
    PyStr::from_os(OsStr::from_bytes(bytes))
}

/// Git can report a different spelling of the workspace's scratch directory on a
/// case-insensitive volume. Ignore rules and core.ignoreCase are both overridable.
pub(crate) struct Scratch {
    fold_case: bool,
}

impl Scratch {
    pub(crate) fn at(ws: &Path) -> Result<Self> {
        let identity = |name: &OsStr| {
            let path = ws.join(name);
            match std::fs::symlink_metadata(&path) {
                Ok(m) => Ok(Some((m.dev(), m.ino()))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(Error::io(&path, e)),
            }
        };
        // A deletion can leave a tracked spelling in the index or HEAD with no
        // scratch folder to inspect. Test another name in the same directory.
        for name in [os(SCRATCH), os(".git")] {
            if let Some(id) = identity(name)? {
                return Ok(Self {
                    fold_case: identity(&name.to_ascii_uppercase())? == Some(id),
                });
            }
        }
        // A workspace below the checkout's top has no .git of its own.
        for entry in std::fs::read_dir(ws).map_err(|e| Error::io(ws, e))? {
            let name = entry.map_err(|e| Error::io(ws, e))?.file_name();
            if !name.as_bytes().is_ascii() {
                continue;
            }
            let other = if name.as_bytes().iter().any(u8::is_ascii_lowercase) {
                name.to_ascii_uppercase()
            } else {
                name.to_ascii_lowercase()
            };
            if other != name
                && let Some(id) = identity(&name)?
            {
                return Ok(Self {
                    fold_case: identity(&other)? == Some(id),
                });
            }
        }
        // Without a witness, refuse a possible collision.
        Ok(Self { fold_case: true })
    }

    pub(super) fn contains(&self, relative: &[u8]) -> bool {
        let first = relative.split(|&b| b == b'/').next().unwrap_or_default();
        first == SCRATCH.as_bytes()
            || self.fold_case && first.eq_ignore_ascii_case(SCRATCH.as_bytes())
    }

    /// Git names files from the checkout's top and nested repositories with a trailing slash.
    pub(crate) fn workspace_file(&self, path: &PyStr, prefix: &PyStr) -> bool {
        let bytes = path.as_wtf8();
        !bytes.ends_with(b"/")
            && bytes
                .strip_prefix(prefix.as_wtf8())
                .is_some_and(|relative| !self.contains(relative))
    }
}

/// Refuse before writing a brief or staging work. A path already in the index can enter a
/// commit without being added, and a staged deletion can hide a collision in HEAD.
pub(crate) fn refuse_tracked_scratch(ws: &Git) -> Result<Scratch> {
    let scratch = Scratch::at(ws.cwd())?;
    let paths = ws.run(&[
        os(if scratch.fold_case {
            "--icase-pathspecs"
        } else {
            "--literal-pathspecs"
        }),
        os("ls-files"),
        os("-z"),
        os("--cached"),
        os("--with-tree=HEAD"),
        os("--"),
        os(SCRATCH),
    ])?;
    if !paths.is_empty() {
        return Err(Error::msg(format!(
            "refused: the workspace's reserved scratch path {SCRATCH} is tracked or staged"
        )));
    }
    Ok(scratch)
}

/// Git's output without its trailing newlines (`gitops.git`'s `rstrip("\n")`).
fn strip_newlines(out: &[u8]) -> &[u8] {
    let end = out.iter().rposition(|b| *b != b'\n').map_or(0, |i| i + 1);
    &out[..end]
}

/// `top_and_prefix`: the top of the checkout `git`'s directory lies in, and that directory's
/// place below it as Git names paths (empty at the top, else `<dir>/`). An error rather than a
/// guess when Git cannot say.
pub fn top_and_prefix(git: &Git) -> Result<(PathBuf, PyStr)> {
    let out = git.run(&[os("rev-parse"), os("--show-toplevel"), os("--show-prefix")])?;
    let out = strip_newlines(&out);
    let (top, prefix) = match out.iter().position(|b| *b == b'\n') {
        Some(at) => (&out[..at], &out[at + 1..]),
        None => (out, &b""[..]),
    };
    Ok((PathBuf::from(OsStr::from_bytes(top)), text(prefix)))
}

/// `untracked_files`: the untracked paths Git does not ignore, named from the checkout's top;
/// a nested repository is its folder with a trailing slash (Git never looks inside).
pub fn untracked_files(git: &Git) -> std::result::Result<Vec<PyStr>, Failure> {
    let args = [
        "ls-files",
        "--others",
        "--exclude-standard",
        "-z",
        "--full-name",
        "--",
        ":/",
    ]
    .map(OsStr::new);
    let out = git.try_output(&args)?;
    if !out.status.success() {
        return Err(git.failure_text(&args, &out));
    }
    Ok(split_nul(&out.stdout).iter().map(|p| text(p)).collect())
}

/// `status_entries`: whether any tracked file changed, and the untracked paths Git does not
/// ignore.
pub fn status_entries(git: &Git) -> Result<(bool, Vec<PyStr>)> {
    let out = git.run(&[
        os("status"),
        os("--porcelain=v1"),
        os("-z"),
        os("--untracked-files=all"),
        os("--no-renames"),
    ])?;
    let (mut tracked, mut untracked) = (false, Vec::new());
    for entry in split_nul(strip_newlines(&out)) {
        match entry.strip_prefix(b"?? ") {
            Some(path) => untracked.push(text(path)),
            None => tracked = true,
        }
    }
    Ok((tracked, untracked))
}

/// The deadline of each Git call of a staging bounded by `deadline` (`stage_work`'s
/// `timeout()`).
fn call_deadline(deadline: Option<Instant>) -> Result<Duration> {
    let Some(deadline) = deadline else {
        return Ok(GIT_TIMEOUT);
    };
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Error::msg("no time left before the deadline"));
    }
    Ok(left.min(GIT_TIMEOUT))
}

/// The paths as a NUL-separated pathspec list, for `--pathspec-from-file=- --pathspec-file-nul`
/// (the argument vector stays short).
pub(super) fn pathspecs(paths: &[PyStr]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for p in paths {
        out.extend_from_slice(p.to_os()?.as_bytes());
        out.push(0);
    }
    Ok(out)
}

/// `stage_work`: stages a worker's changes for leadhand's own commit: every tracked change
/// (`add -u`) and the untracked files in `new_paths` (those that appeared during the dispatch),
/// never any other untracked file, never a gitlink (a nested repository or submodule pointer:
/// one that got staged is unstaged again, R45), never a new file outside the workspace when it
/// is a subdirectory of its checkout, and never the paths in `left_out` (named from the top:
/// what a sparse checkout took out of the worktree, `preserve::sparse_removed_entries`, which
/// is no deletion of the worker's). `deadline` bounds every Git call but the last, as in the
/// Python. Whether anything is staged, and the gitlinks left out (sorted).
pub fn stage_work(
    ws: &Git,
    new_paths: &[PyStr],
    left_out: &[Vec<u8>],
    deadline: Option<Instant>,
) -> Result<(bool, Vec<PyStr>)> {
    let at = |git: &Git| -> Result<Git> { Ok(git.with_deadline(call_deadline(deadline)?)) };
    // `new_paths` and the gitlinks below are named from the top; only the workspace's are taken.
    let scratch = refuse_tracked_scratch(&at(ws)?)?;
    let (top, prefix) = top_and_prefix(&at(ws)?)?;
    let top = ws.in_dir(&top)?.with_deadline(GIT_TIMEOUT);
    at(&top)?.run(&[os("add"), os("-u"), os("--"), os(":/")])?;
    let files: Vec<PyStr> = new_paths
        .iter()
        .filter(|p| scratch.workspace_file(p, &prefix))
        .cloned()
        .collect();
    if !files.is_empty() {
        at(&top)?.run_input(
            &[
                os("--literal-pathspecs"),
                os("add"),
                os("--pathspec-from-file=-"),
                os("--pathspec-file-nul"),
            ],
            &pathspecs(&files)?,
        )?;
    }
    if !left_out.is_empty() {
        let mut input = Vec::new();
        for p in left_out {
            input.extend_from_slice(p);
            input.push(0);
        }
        at(&top)?.run_input(
            &[
                os("--literal-pathspecs"),
                os("reset"),
                os("--quiet"),
                os("--pathspec-from-file=-"),
                os("--pathspec-file-nul"),
                os("HEAD"),
            ],
            &input,
        )?;
    }
    staged_but_gitlinks(&top, &at)
}

/// Stages exactly `paths` (named from the checkout's top; those outside the workspace, when it
/// is a subdirectory of its checkout, are left out), each as the worktree has it, a deletion
/// included, whatever ignore rule matches it, and nothing else: an integration's resolution
/// (design E4), whose paths leadhand chose. A path in neither the worktree nor the index has
/// nothing to stage. Never a gitlink, as `stage_work`. `deadline` bounds every Git call but
/// the last. Whether anything is staged, and the gitlinks left out (sorted).
pub fn stage_exactly(
    ws: &Git,
    paths: &[PyStr],
    deadline: Option<Instant>,
) -> Result<(bool, Vec<PyStr>)> {
    let at = |git: &Git| -> Result<Git> { Ok(git.with_deadline(call_deadline(deadline)?)) };
    let scratch = refuse_tracked_scratch(&at(ws)?)?;
    let (root, prefix) = top_and_prefix(&at(ws)?)?;
    let top = ws.in_dir(&root)?.with_deadline(GIT_TIMEOUT);
    let named: Vec<PyStr> = paths
        .iter()
        .filter(|p| scratch.workspace_file(p, &prefix))
        .cloned()
        .collect();
    let files = to_stage(&root, &top, &at, named)?;
    if !files.is_empty() {
        // `--force`: a path named is staged though an ignore rule matches it (a file of the
        // card's that a `.gitignore` of the run tip's matches, say); a path not named never is.
        at(&top)?.run_input(
            &[
                os("--literal-pathspecs"),
                os("add"),
                os("--all"),
                os("--force"),
                os("--pathspec-from-file=-"),
                os("--pathspec-file-nul"),
            ],
            &pathspecs(&files)?,
        )?;
    }
    staged_but_gitlinks(&top, &at)
}

/// Of `named` (named from the checkout's top, `root`), the paths there is anything to stage
/// at: those the worktree has, and those it hasn't that the selected index has (a
/// deletion). One that is in neither (a file a worker removed that the index never had) has
/// nothing to stage, and `git add` would refuse every path named for it.
fn to_stage(
    root: &std::path::Path,
    top: &Git,
    at: &dyn Fn(&Git) -> Result<Git>,
    named: Vec<PyStr>,
) -> Result<Vec<PyStr>> {
    let (mut files, mut absent) = (Vec::new(), Vec::new());
    for path in named {
        let at_path = root.join(path.to_os()?);
        match std::fs::symlink_metadata(&at_path) {
            Ok(_) => files.push(path),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                absent.push(path);
            }
            Err(e) => return Err(Error::io(&at_path, e)),
        }
    }
    if !absent.is_empty() {
        let listed = at(top)?.run(&[os("ls-files"), os("-z"), os("--cached")])?;
        let index: std::collections::HashSet<Vec<u8>> = split_nul(&listed).into_iter().collect();
        for path in absent {
            if index.contains(path.to_os()?.as_bytes()) {
                files.push(path);
            }
        }
    }
    Ok(files)
}

/// Undoes `stage_exactly` of `paths` (named from the checkout's top, those outside the
/// workspace left out as there): each one's index entry back at HEAD's, or none where HEAD has
/// none, the worktree left as it is. A path in neither is passed over. `deadline` bounds every
/// Git call.
pub fn unstage_exactly(ws: &Git, paths: &[PyStr], deadline: Option<Instant>) -> Result<()> {
    let at = |git: &Git| -> Result<Git> { Ok(git.with_deadline(call_deadline(deadline)?)) };
    let scratch = Scratch::at(ws.cwd())?;
    let (root, prefix) = top_and_prefix(&at(ws)?)?;
    let top = ws.in_dir(&root)?;
    let named: Vec<PyStr> = paths
        .iter()
        .filter(|p| scratch.workspace_file(p, &prefix))
        .cloned()
        .collect();
    if !named.is_empty() {
        at(&top)?.run_input(
            &[
                os("--literal-pathspecs"),
                os("reset"),
                os("--quiet"),
                os("--pathspec-from-file=-"),
                os("--pathspec-file-nul"),
                os("HEAD"),
            ],
            &pathspecs(&named)?,
        )?;
    }
    Ok(())
}

/// The tree `stage_exactly` would leave staged for `paths`, with nothing staged: the same
/// steps taken in a copy of the checkout's index, made beside it and removed afterwards. So an
/// integration's commit can be compared with the tree leadhand computed for it before
/// anything is staged: Git's own staging applies the checkout's filters and line-ending
/// conversions, which that tree knows nothing of.
pub fn tree_of_exactly(ws: &Git, paths: &[PyStr]) -> Result<String> {
    CandidateIndex::copy(ws)?.tree(paths)
}

/// Inspection, status and the staging comparison all use this one private index.
pub(crate) struct CandidateIndex {
    git: Git,
    _scratch: ScratchIndex,
}

impl CandidateIndex {
    pub(crate) fn copy(ws: &Git) -> Result<Self> {
        let scratch = ScratchIndex::copy(ws)?;
        Ok(Self {
            git: ws.with_candidate_index(scratch.path()),
            _scratch: scratch,
        })
    }

    pub(crate) fn git(&self) -> &Git {
        &self.git
    }

    pub(crate) fn tree(self, paths: &[PyStr]) -> Result<String> {
        stage_exactly(&self.git, paths, None)?;
        let out = self.git.run(&[os("write-tree")])?;
        Ok(String::from_utf8_lossy(strip_newlines(&out)).into_owned())
    }
}

/// The end of a staging in the checkout's `top`, in the selected index, each call but the
/// last bounded by `at`: every gitlink staged is unstaged again (R45). Whether anything is
/// staged, and those gitlinks (sorted).
fn staged_but_gitlinks(top: &Git, at: &dyn Fn(&Git) -> Result<Git>) -> Result<(bool, Vec<PyStr>)> {
    let raw = at(top)?.run(&[
        os("diff"),
        os("--cached"),
        os("--raw"),
        os("-z"),
        os("--no-renames"),
        os("--no-ext-diff"),
        os("--ignore-submodules=none"),
        os("HEAD"),
        os("--"),
    ])?;
    let raw = split_nul(strip_newlines(&raw));
    let mut gitlinks: Vec<PyStr> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .filter(|pair| {
            let meta = String::from_utf8_lossy(&pair[0]);
            let modes: Vec<&str> = meta.trim_start_matches(':').split_whitespace().collect();
            modes.iter().take(2).any(|m| *m == "160000")
        })
        .map(|pair| text(&pair[1]))
        .collect();
    gitlinks.sort_by(|a, b| a.as_wtf8().cmp(b.as_wtf8()));
    gitlinks.dedup();
    if !gitlinks.is_empty() {
        at(top)?.run_input(
            &[
                os("--literal-pathspecs"),
                os("reset"),
                os("--quiet"),
                os("--pathspec-from-file=-"),
                os("--pathspec-file-nul"),
                os("HEAD"),
            ],
            &pathspecs(&gitlinks)?,
        )?;
    }
    // `_test`, with the default deadline: exit 1 is "something is staged".
    let args = [
        os("diff"),
        os("--cached"),
        os("--quiet"),
        os("--no-ext-diff"),
        os("--ignore-submodules=none"),
        os("HEAD"),
        os("--"),
    ];
    let out = top.output(&args)?;
    let staged = match out.status.code() {
        Some(0) => false,
        Some(1) => true,
        _ => return Err(top.failure(&args, &out)),
    };
    Ok((staged, gitlinks))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Tree;
    use crate::git::fixture::{Fixture, git_at};

    fn texts(items: &[&str]) -> Vec<PyStr> {
        items.iter().map(|s| PyStr::from(*s)).collect()
    }

    #[test]
    fn top_and_prefix_names_a_subdirectory_from_the_top() {
        let f = Fixture::new();
        let repo = f.make_repo("my repo");
        std::fs::create_dir_all(repo.join("src/pkg")).unwrap();
        let (top, prefix) = top_and_prefix(&git_at(&repo).unwrap()).unwrap();
        assert_eq!((top, prefix), (repo.clone(), PyStr::from("")));
        let (top, prefix) = top_and_prefix(&git_at(&repo.join("src/pkg")).unwrap()).unwrap();
        assert_eq!((top, prefix), (repo.clone(), PyStr::from("src/pkg/")));
        let outside = f.root().join("not a checkout");
        std::fs::create_dir(&outside).unwrap();
        let outside_git = Git::in_tree(&Tree {
            work: outside.clone(),
            git_dir: outside.clone(),
            common: outside,
        })
        .unwrap();
        assert!(top_and_prefix(&outside_git).is_err());
    }

    #[test]
    fn status_entries_tell_tracked_changes_from_untracked_files() {
        let f = Fixture::new();
        let repo = f.make_repo("my repo");
        let git = git_at(&repo).unwrap();
        assert_eq!(status_entries(&git).unwrap(), (false, vec![]));
        f.write(&repo, &[("new file.txt", "x\n"), ("dir/deep.txt", "y\n")]);
        assert_eq!(
            status_entries(&git).unwrap(),
            (false, texts(&["dir/deep.txt", "new file.txt"]))
        );
        f.write(&repo, &[("README.md", "changed\n")]);
        assert!(status_entries(&git).unwrap().0);
        // Named from the top, whatever the directory.
        let sub = git_at(&repo.join("dir")).unwrap();
        assert!(
            status_entries(&sub)
                .unwrap()
                .1
                .contains(&PyStr::from("new file.txt"))
        );
        assert_eq!(
            untracked_files(&git).unwrap(),
            texts(&["dir/deep.txt", "new file.txt"])
        );
    }

    #[test]
    fn stage_work_takes_tracked_changes_and_only_the_new_paths_given() {
        let f = Fixture::new();
        let repo = f.make_repo("my repo");
        f.write(
            &repo,
            &[
                ("README.md", "changed\n"),
                ("new.py", "NEW = 1\n"),
                ("operator's.txt", "not the worker's\n"),
                ("src/inner.py", "x\n"),
            ],
        );
        let (staged, gitlinks) = stage_work(
            &git_at(&repo).unwrap(),
            &texts(&["new.py", "src/"]),
            &[],
            None,
        )
        .unwrap();
        assert!(staged);
        assert_eq!(gitlinks, Vec::<PyStr>::new());
        assert_eq!(
            f.git(&repo, &["diff", "--cached", "--name-only"]),
            "README.md\nnew.py"
        );
    }

    #[test]
    fn stage_work_in_a_subdirectory_leaves_new_files_outside_it() {
        let f = Fixture::new();
        let repo = f.make_repo("my repo");
        f.write(&repo, &[("src/new.py", "x\n"), ("other/notes.txt", "y\n")]);
        let paths = texts(&["src/new.py", "other/notes.txt"]);
        let (staged, _) =
            stage_work(&git_at(&repo.join("src")).unwrap(), &paths, &[], None).unwrap();
        assert!(staged);
        assert_eq!(
            f.git(&repo, &["diff", "--cached", "--name-only"]),
            "src/new.py"
        );
    }

    #[test]
    fn only_workspace_scratch_is_excluded_from_eligible_and_exact_staging() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let paths = [
            "ws/.leadhand/private",
            "ws/.leadhand.toml",
            "ws/pkg/.leadhand/file",
            "ws/edit",
        ];
        for path in paths {
            f.write(&repo, &[(path, "content\n")]);
        }
        let git = git_at(&repo.join("ws")).unwrap();
        let paths = texts(&paths);
        let candidate = tree_of_exactly(&git, &paths).unwrap();
        assert_eq!(
            f.git(&repo, &["ls-tree", "-r", "--name-only", &candidate]),
            "README.md\nws/.leadhand.toml\nws/edit\nws/pkg/.leadhand/file"
        );
        stage_exactly(&git, &paths, None).unwrap();
        assert_eq!(f.git(&repo, &["write-tree"]), candidate);
        f.git(&repo, &["reset", "--quiet"]);
        stage_work(&git, &paths, &[], None).unwrap();
        assert_eq!(f.git(&repo, &["write-tree"]), candidate);
    }

    #[test]
    fn a_case_variant_is_scratch_only_when_it_names_the_same_folder() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        f.write(&repo, &[(".LEADHAND/private", "private\n")]);
        let alias = repo.join(".leadhand/private").exists();
        let git = git_at(&repo).unwrap();
        let paths = texts(&[".LEADHAND/private"]);
        let (staged, _) = stage_work(&git, &paths, &[], None).unwrap();
        assert_eq!(staged, !alias);
        f.git(&repo, &["add", "-f", ".LEADHAND/private"]);
        assert_eq!(stage_exactly(&git, &[], None).is_err(), alias);
    }

    #[test]
    fn a_removed_case_alias_in_a_subdirectory_is_still_checked_in_the_index() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let ws = repo.join("src");
        f.write(
            &ws,
            &[(".LeadHand/private", "private\n"), ("work", "edit\n")],
        );
        let alias = ws.join(".leadhand/private").exists();
        f.git(&ws, &["add", "-f", ".LeadHand/private"]);
        std::fs::remove_dir_all(ws.join(".LeadHand")).unwrap();
        let git = git_at(&ws).unwrap();
        assert_eq!(refuse_tracked_scratch(&git).is_err(), alias);
    }

    #[test]
    fn scratch_collisions_in_head_or_index_refuse_staging_without_changing_the_index() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let git = git_at(&repo).unwrap();
        let paths = texts(&["new.txt"]);
        let check = || {
            let before = f.checkout_state(&repo);
            assert!(tree_of_exactly(&git, &paths).is_err());
            assert!(stage_exactly(&git, &paths, None).is_err());
            assert!(stage_work(&git, &paths, &[], None).is_err());
            assert_eq!(f.checkout_state(&repo), before);
        };
        f.write(
            &repo,
            &[(".leadhand/brief", "private\n"), ("new.txt", "edit\n")],
        );
        f.git(&repo, &["add", "-f", ".leadhand/brief"]);
        check();
        f.git(&repo, &["commit", "-qm", "collision"]);
        f.git(&repo, &["rm", "--cached", ".leadhand/brief"]);
        check();
    }

    #[test]
    fn stage_work_never_stages_a_gitlink() {
        let f = Fixture::new();
        let repo = f.make_repo("my repo");
        let nested = f.make_repo_in(&repo, "nested");
        f.commit(&nested, &[("n.txt", "n\n")], "n");
        // `git add -A` would stage it as a gitlink: the worker's own `add`.
        f.git(&repo, &["add", "nested"]);
        let (staged, gitlinks) = stage_work(&git_at(&repo).unwrap(), &[], &[], None).unwrap();
        assert!(!staged);
        assert_eq!(gitlinks, texts(&["nested"]));
        assert_eq!(f.git(&repo, &["diff", "--cached", "--name-only"]), "");
    }

    fn preserve_old_index_name(link: bool) {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let old = repo.join(".git/index.leadhand-exactly");
        let target = f.root().join("operator file");
        if link {
            std::os::unix::fs::symlink(&target, &old).unwrap();
        }
        let file = if link { &target } else { &old };
        std::fs::write(file, b"operator data").unwrap();
        f.write(&repo, &[("README.md", "change\n")]);
        let git = git_at(&repo).unwrap();
        let index = || std::fs::read(repo.join(".git/index")).unwrap();
        let entries = || {
            std::fs::read_dir(repo.join(".git"))
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let admin = entries();
        let before = index();
        let tree = tree_of_exactly(&git, &texts(&["README.md"])).unwrap();
        assert_eq!(
            f.git(&repo, &["show", &format!("{tree}:README.md")]),
            "change"
        );
        assert_eq!(index(), before);
        assert_eq!(
            std::fs::read(file).as_deref().ok(),
            Some(&b"operator data"[..])
        );
        if link {
            assert_eq!(std::fs::read_link(old).unwrap(), target);
        }
        assert_eq!(entries(), admin);
    }

    #[test]
    fn candidate_index_leaves_an_existing_file_alone() {
        preserve_old_index_name(false);
    }

    #[test]
    fn candidate_index_leaves_an_existing_link_and_its_target_alone() {
        preserve_old_index_name(true);
    }

    #[test]
    fn tree_of_exactly_captures_a_same_size_edit_at_the_index_mtime() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        f.git(&repo, &["config", "core.checkStat", "minimal"]);
        f.git(&repo, &["config", "core.trustctime", "false"]);

        // Make the edit indistinguishable by stat alone. Git must recheck the bytes
        // because the file and the index have the same modification time.
        let mtime = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let pin = |path: &Path| {
            std::fs::File::open(path)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
        };
        let file = repo.join("shared.txt");
        let index = repo.join(".git/index");
        f.write(&repo, &[("shared.txt", "old\n")]);
        pin(&file);
        f.git(&repo, &["add", "shared.txt"]);
        pin(&index);
        let before = std::fs::read(&index).unwrap();
        f.write(&repo, &[("shared.txt", "new\n")]);
        pin(&file);

        let tree = tree_of_exactly(&git_at(&repo).unwrap(), &texts(&["shared.txt"])).unwrap();
        assert_eq!(
            f.git(&repo, &["show", &format!("{tree}:shared.txt")]),
            "new"
        );
        assert_eq!(std::fs::read(&index).unwrap(), before);
        assert_eq!(
            std::fs::metadata(&index).unwrap().modified().unwrap(),
            mtime
        );
    }

    // The tree an integration's commit would hold is asked of Git before anything is staged:
    // the same tree `stage_exactly` then stages, by Git's own rules (here a line-ending
    // conversion, which leadhand's tree of the checkout's bytes knows nothing of), with the
    // checkout's index untouched and no scratch index left.
    #[test]
    fn tree_of_exactly_is_what_stage_exactly_would_stage_and_stages_nothing() {
        let f = Fixture::new();
        let repo = f.make_repo("my repo");
        f.commit(
            &repo,
            &[
                (".gitattributes", "*.txt text\n"),
                ("a.txt", "a\n"),
                ("gone.txt", "g\n"),
            ],
            "files",
        );
        f.write(
            &repo,
            &[
                ("a.txt", "a\r\nmore\r\n"),
                ("new.txt", "n\n"),
                ("other.txt", "o\n"),
            ],
        );
        std::fs::remove_file(repo.join("gone.txt")).unwrap();
        let git = git_at(&repo).unwrap();
        let paths = texts(&["a.txt", "gone.txt", "new.txt"]);
        let tree = tree_of_exactly(&git, &paths).unwrap();
        assert_eq!(f.git(&repo, &["diff", "--cached", "--name-only"]), "");
        assert!(!repo.join(".git/index.leadhand-exactly").exists());
        // Git's tree: the conversion applied, the deletion taken, the path not named left out.
        assert_eq!(
            f.git(&repo, &["ls-tree", "-r", "--name-only", &tree]),
            ".gitattributes\nREADME.md\na.txt\nnew.txt"
        );
        assert_eq!(
            f.git(&repo, &["cat-file", "-p", &format!("{tree}:a.txt")]),
            "a\nmore"
        );
        assert_ne!(
            f.git(&repo, &["rev-parse", &format!("{tree}:a.txt")]),
            f.git(&repo, &["hash-object", "--no-filters", "a.txt"])
        );
        stage_exactly(&git, &paths, None).unwrap();
        assert_eq!(f.git(&repo, &["write-tree"]), tree);
    }

    /// An integration's paths are leadhand's choice (M2): one an ignore rule matches is staged
    /// as any other named, a deletion is taken, and a path in neither the worktree nor the
    /// index (a file the worker removed that the run tip never had) has nothing to stage and
    /// fails nothing. The tree `tree_of_exactly` gives is the one staged.
    #[test]
    fn stage_exactly_takes_an_ignored_path_named_and_passes_over_one_with_nothing_to_stage() {
        let f = Fixture::new();
        let repo = f.make_repo("my repo");
        f.commit(
            &repo,
            &[(".gitignore", "*.made\n"), ("gone.txt", "g\n")],
            "files",
        );
        f.write(&repo, &[("out.made", "made\n"), ("other.made", "o\n")]);
        std::fs::remove_file(repo.join("gone.txt")).unwrap();
        let git = git_at(&repo).unwrap();
        let paths = texts(&["gone.txt", "never.txt", "out.made"]);
        let tree = tree_of_exactly(&git, &paths).unwrap();
        let (staged, gitlinks) = stage_exactly(&git, &paths, None).unwrap();
        assert!(staged);
        assert!(gitlinks.is_empty());
        assert_eq!(
            f.git(&repo, &["diff", "--cached", "--name-status"]),
            "D\tgone.txt\nA\tout.made"
        );
        assert_eq!(f.git(&repo, &["write-tree"]), tree);
    }

    #[test]
    fn stage_work_with_no_time_left_runs_nothing() {
        let f = Fixture::new();
        let repo = f.make_repo("my repo");
        f.write(&repo, &[("README.md", "changed\n")]);
        let past = Instant::now() - Duration::from_secs(1);
        let e = stage_work(&git_at(&repo).unwrap(), &[], &[], Some(past)).unwrap_err();
        assert_eq!(e.message, "no time left before the deadline");
        assert_eq!(f.git(&repo, &["diff", "--cached", "--name-only"]), "");
    }
}
