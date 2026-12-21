//! Card branches, integration and acceptance (`gitops`: `card_branch_name`, `cut_card_branch`,
//! `needs_integration`, `rebase_onto`, `fast_forward`, `changed_paths`, `is_ancestor`,
//! `is_test_or_doc_path`), and the reads of the run's workspace the card loop makes before it
//! moves anything (`engine._current_branch`, `_operation`, `_ref_sha`, `_ref_snapshot`;
//! `gitops._git_path`, `_rebase_in_progress`).
//!
//! Runs happen only in worktrees (deliberate change 1), so nothing here protects ignored files:
//! the Python's `protect_ignored` is always false for a worktree run, and `rebase_onto` never
//! looks for files in the way. Branch and ref names are text as the Python holds them
//! (`PyStr`), given to Git as their OS bytes.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use super::workspace::{head, ref_exists, worktrees};
use super::{Git, split_nul};
use crate::error::{Error, Result};
use crate::pytext::py_splitlines_bytes;
use crate::wire::{PyMap, PyStr};

/// Prepended to the Git calls that make leadhand's own commits (a rebase, `stash create`,
/// `commit-tree`): never signed, since signing may prompt (`gitops.NO_SIGN`).
pub(super) const NO_SIGN: [&str; 2] = ["-c", "commit.gpgsign=false"];

/// Between a run branch and a card number in a card branch's name (`gitops.CARD_INFIX`).
pub const CARD_INFIX: &str = "--card-";

/// The Git operations a workspace can be left in, by the file that marks each
/// (`engine.OPERATIONS`).
pub const OPERATIONS: [(&str, &str); 6] = [
    ("rebase-merge", "rebase"),
    ("rebase-apply", "rebase"),
    ("MERGE_HEAD", "merge"),
    ("CHERRY_PICK_HEAD", "cherry-pick"),
    ("REVERT_HEAD", "revert"),
    ("sequencer", "sequencer"),
];

pub(super) fn os(s: &str) -> &OsStr {
    OsStr::new(s)
}

/// Git's output without its trailing newlines (`gitops.git`'s `rstrip("\n")`).
pub(super) fn trim_newlines(out: &[u8]) -> &[u8] {
    let end = out.iter().rposition(|b| *b != b'\n').map_or(0, |i| i + 1);
    &out[..end]
}

/// Text Git printed, as the Python decodes it (`surrogateescape`).
pub(super) fn text(bytes: &[u8]) -> PyStr {
    PyStr::from_os(OsStr::from_bytes(bytes))
}

/// `prefix` then `name`'s OS bytes: a ref or argument built from carried text.
fn joined(prefix: &str, name: &PyStr) -> Result<OsString> {
    let mut out = OsString::from(prefix);
    out.push(name.to_os()?);
    Ok(out)
}

/// `refs/heads/<branch>`.
pub fn branch_ref(branch: &PyStr) -> Result<OsString> {
    joined("refs/heads/", branch)
}

/// A command whose exit status answers yes (0) or no (1); any other exit is an error
/// (`gitops._test`).
pub(super) fn yes_or_no(git: &Git, argv: &[&OsStr]) -> Result<bool> {
    let out = git.output(argv)?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(git.failure(argv, &out)),
    }
}

/// `<run branch>--card-<card>` (`gitops.card_branch_name`).
pub fn card_branch_name(run_branch: &PyStr, card: &str) -> PyStr {
    let mut out = run_branch.clone();
    out.push_str(CARD_INFIX);
    out.push_str(card);
    out
}

/// Refuses a name Git does not take as a branch, or one that would read as an option
/// (`gitops._check_branch_name`).
pub(super) fn check_branch_name(git: &Git, name: &PyStr) -> Result<()> {
    let refused = || Error::msg(format!("not a valid branch name: {}", name.repr()));
    let Ok(os_name) = name.to_os() else {
        return Err(refused());
    };
    if name.starts_with("-")
        || !git
            .output(&[os("check-ref-format"), os("--branch"), &os_name])?
            .status
            .success()
    {
        return Err(refused());
    }
    Ok(())
}

/// The branch checked out in `git`'s directory, as `gitops._current_branch` reads it: `None`
/// when HEAD is detached or not on a `refs/heads/` branch.
pub fn checked_out_branch(git: &Git) -> Result<Option<PyStr>> {
    let argv = [os("symbolic-ref"), os("--quiet"), os("HEAD")];
    let out = git.output(&argv)?;
    match out.status.code() {
        Some(0) => {}
        Some(1) => return Ok(None),
        _ => return Err(git.failure(&argv, &out)),
    }
    let name = out.stdout.trim_ascii();
    Ok(name.strip_prefix(b"refs/heads/").map(text))
}

/// The branch checked out in the workspace, or None for a detached HEAD.
pub fn current_branch(git: &Git) -> Result<Option<PyStr>> {
    let argv = [os("symbolic-ref"), os("--quiet"), os("--short"), os("HEAD")];
    let out = git.output(&argv)?;
    match out.status.code() {
        Some(0) => Ok(Some(text(trim_newlines(&out.stdout)))),
        Some(1) => Ok(None),
        _ => Err(git.failure(&argv, &out)),
    }
}

/// Checks out the card branch, creating it at the run tip when missing; the branch and its
/// base, which for a branch that already exists is its merge base with the run branch
/// (`gitops.cut_card_branch` in a worktree run).
///
/// `recorded` says whether the run's events record cutting this branch: an existing branch
/// they do not record is not the run's and is refused (R54'), unless it is exactly at the run
/// tip (a cut whose record a crash lost: it holds nothing of its own). A card branch that is a
/// symbolic ref, dangling or not, is refused, naming it, and nothing is made or checked out
/// (S1-R94).
pub fn cut_card_branch(
    git: &Git,
    run_branch: &PyStr,
    card: &str,
    recorded: bool,
) -> Result<(PyStr, String)> {
    let branch = card_branch_name(run_branch, card);
    check_branch_name(git, &branch)?;
    let card_ref = branch_ref(&branch)?;
    let run_ref = branch_ref(run_branch)?;
    // Before the existence check, which a dangling one passes as no branch (S1-R94).
    refuse_symbolic(git, &card_ref)?;
    let base = if ref_exists(git, &card_ref)? {
        if !recorded && head(git, &card_ref)? != head(git, &run_ref)? {
            return Err(Error::msg(format!(
                "the card branch {} already exists but this run did not cut it; rename or delete \
                 it, or start a new run",
                branch.shown()
            )));
        }
        merge_base(git, &run_ref, &card_ref)?
    } else {
        let base = head(git, &run_ref)?;
        // Empty old value: create only, and never through a symbolic ref made meanwhile.
        git.run(&[
            os("update-ref"),
            os("-m"),
            os("leadhand: cut card branch"),
            os("--no-deref"),
            &card_ref,
            os(&base),
            os(""),
        ])?;
        base
    };
    if checked_out_branch(git)?.as_ref() != Some(&branch) {
        git.run(&[os("checkout"), os("--quiet"), &branch.to_os()?, os("--")])?;
    }
    Ok((branch, base))
}

/// `git merge-base a b`.
pub fn merge_base(git: &Git, a: &OsStr, b: &OsStr) -> Result<String> {
    let out = git.run(&[os("merge-base"), a, b])?;
    Ok(String::from_utf8_lossy(trim_newlines(&out)).into_owned())
}

/// Whether commit `ancestor` is in the history of `descendant`, or is it
/// (`gitops.is_ancestor`).
pub fn is_ancestor(git: &Git, ancestor: &OsStr, descendant: &OsStr) -> Result<bool> {
    yes_or_no(
        git,
        &[os("merge-base"), os("--is-ancestor"), ancestor, descendant],
    )
}

/// Whether the run tip is not in the card branch's history, so the card has to be integrated
/// before it can be accepted (`gitops.needs_integration`).
pub fn needs_integration(git: &Git, run_branch: &PyStr, card_branch: &PyStr) -> Result<bool> {
    Ok(!is_ancestor(
        git,
        &branch_ref(run_branch)?,
        &branch_ref(card_branch)?,
    )?)
}

/// Rebases `card_branch` onto `onto` (`gitops.rebase_onto` in a worktree run): `None` once it
/// has; on a conflict the rebase is aborted, which leaves the branch as it was, and the
/// conflicted paths are returned, sorted. The list is empty when the rebase stopped part way
/// with no unmerged file: a conflict Git names no file for, as some directory renames are
/// (design E4, D23). Any other failure, a rebase that never started among them, is an error.
/// The rebase's commits are never signed, never update other branches, and never autostash. A
/// card branch or an `ORIG_HEAD` that is a symbolic ref is refused, naming it, before anything
/// is written (S1-R94).
pub fn rebase_onto(git: &Git, card_branch: &PyStr, onto: &str) -> Result<Option<Vec<PyStr>>> {
    if let Some(op) = operation(git)? {
        return Err(Error::msg(format!(
            "integration refused: unregistered {op} operation in the card worktree"
        )));
    }
    let branch = card_branch.to_os()?;
    // The rebase writes ORIG_HEAD through a symbolic one (S1-R94).
    refuse_symbolic(git, &branch_ref(card_branch)?)?;
    refuse_symbolic(git, os("ORIG_HEAD"))?;
    let mut args: Vec<&OsStr> = NO_SIGN.iter().map(|a| os(a)).collect();
    args.extend([
        os("-c"),
        os("rebase.updateRefs=false"),
        os("rebase"),
        os("--quiet"),
        os("--no-autostash"),
        os(onto),
        &branch,
    ]);
    let out = git.output(&args)?;
    if out.status.success() {
        return Ok(None);
    }
    // Whatever its exit, as the Python's `_run` reads it.
    let unmerged = git.output(&[
        os("diff"),
        os("--name-only"),
        os("-z"),
        os("--diff-filter=U"),
    ])?;
    let mut conflicts: Vec<PyStr> = split_nul(&unmerged.stdout)
        .iter()
        .map(|p| text(p))
        .collect();
    let stopped = rebase_in_progress(git)?;
    if stopped {
        git.run(&[os("rebase"), os("--abort")])?;
    }
    if conflicts.is_empty() && !stopped {
        return Err(git.failure(&args, &out));
    }
    // `sorted(set(...))`: WTF-8 order is code point order.
    conflicts.sort();
    conflicts.dedup();
    Ok(Some(conflicts))
}

/// Moves the run branch forward to `to_sha` and returns the run tip (`gitops.fast_forward`).
/// Idempotent: a run branch that already contains `to_sha` is left where it is. An error when
/// it is not a fast-forward, or when the run branch is checked out in another worktree. A run
/// branch that is a symbolic ref, or where the run branch is checked out an `ORIG_HEAD` that is
/// one, is refused, naming it, and nothing is moved (S1-R94).
pub fn fast_forward(git: &Git, run_branch: &PyStr, to_sha: &str) -> Result<String> {
    let run_ref = branch_ref(run_branch)?;
    refuse_symbolic(git, &run_ref)?;
    let target = head(git, os(to_sha))?;
    let current = head(git, &run_ref)?;
    if current == target || is_ancestor(git, os(&target), os(&current))? {
        return Ok(current);
    }
    if !is_ancestor(git, os(&current), os(&target))? {
        return Err(Error::msg(format!(
            "not a fast-forward: {} is at {current}, which {target} does not contain",
            run_branch.shown()
        )));
    }
    if checked_out_branch(git)?.as_ref() == Some(run_branch) {
        // The merge writes ORIG_HEAD through a symbolic one (S1-R94).
        refuse_symbolic(git, os("ORIG_HEAD"))?;
        git.run(&[os("merge"), os("--quiet"), os("--ff-only"), os(&target)])?;
        return head(git, &run_ref);
    }
    for w in worktrees(git)? {
        if w.get(&b"branch"[..]).map(Vec::as_slice) == Some(run_ref.as_bytes()) {
            let held = w.get(&b"worktree"[..]).cloned().unwrap_or_default();
            return Err(Error::msg(format!(
                "{} is checked out in {}; cannot move it from {}",
                run_branch.shown(),
                String::from_utf8_lossy(&held),
                git.cwd().display()
            )));
        }
    }
    git.run(&[
        os("update-ref"),
        os("-m"),
        os("leadhand: fast-forward"),
        os("--no-deref"),
        &run_ref,
        os(&target),
        os(&current),
    ])?;
    Ok(target)
}

/// The paths that differ between commits `a` and `b`, renames as a delete and an add
/// (`gitops.changed_paths`), a gitlink added, removed or moved to another commit included:
/// `--ignore-submodules=none` overrides the pinned `diff.ignoreSubmodules=all`, which is there
/// so no nested repository in a work tree is looked into, and a diff of two commits opens none.
pub fn changed_paths(git: &Git, a: &str, b: &str) -> Result<Vec<PyStr>> {
    let out = git.run(&[
        os("diff"),
        os("--name-only"),
        os("-z"),
        os("--no-renames"),
        os("--no-ext-diff"),
        os("--ignore-submodules=none"),
        os(a),
        os(b),
        os("--"),
    ])?;
    Ok(split_nul(trim_newlines(&out))
        .iter()
        .map(|p| text(p))
        .collect())
}

/// The patch between two commits, as a test-only fix's diff check shows it
/// (`git diff --no-ext-diff --no-textconv --no-color a b --`, trailing newlines dropped): no
/// external diff and no textconv driver runs, whatever the repository's attributes and config
/// name, so each file's own bytes are diffed.
pub fn diff_text(git: &Git, a: &str, b: &str) -> Result<Vec<u8>> {
    let out = git.run(&[
        os("diff"),
        os("--no-ext-diff"),
        os("--no-textconv"),
        os("--no-color"),
        os(a),
        os(b),
        os("--"),
    ])?;
    Ok(trim_newlines(&out).to_vec())
}

/// The commit a ref names. A missing ref returns None; inability to inspect the repository is an error.
pub fn ref_sha(git: &Git, name: &OsStr) -> Result<Option<String>> {
    let mut spec = name.to_os_string();
    spec.push("^{commit}");
    let argv = [os("rev-parse"), os("--verify"), os("--quiet"), &spec];
    let out = git.output(&argv)?;
    match out.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(trim_newlines(&out.stdout)).into_owned(),
        )),
        Some(1) => Ok(None),
        _ => Err(git.failure(&argv, &out)),
    }
}

/// Where Git keeps `name` for this worktree (`gitops._git_path`:
/// `rev-parse --path-format=absolute --git-path <name>`).
pub fn git_path(git: &Git, name: &str) -> Result<PathBuf> {
    let out = git.run(&[
        os("rev-parse"),
        os("--path-format=absolute"),
        os("--git-path"),
        os(name),
    ])?;
    Ok(PathBuf::from(OsStr::from_bytes(trim_newlines(&out))))
}

/// Git's absolute --git-path resolves a final symlink. Inspect the registered entry
/// itself too: a dangling operation marker is present, and inspection errors block.
pub(crate) fn operation_marker_present(registered: &Path, reported: &Path) -> Result<bool> {
    for path in [registered, reported] {
        match std::fs::symlink_metadata(path) {
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io(path, e)),
        }
    }
    Ok(false)
}

/// Whether a rebase is in progress (`gitops._rebase_in_progress`).
pub fn rebase_in_progress(git: &Git) -> Result<bool> {
    for name in ["rebase-merge", "rebase-apply"] {
        let reported = git_path(git, name)?;
        let registered = git.registered_git_dir()?.join(name);
        if operation_marker_present(&registered, &reported)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The Git operation left in progress in the workspace (rebase, merge, …), if any
/// (`engine._operation`).
pub fn operation(git: &Git) -> Result<Option<&'static str>> {
    let mut argv = vec![os("rev-parse"), os("--path-format=absolute")];
    for (name, _) in OPERATIONS {
        argv.extend([os("--git-path"), os(name)]);
    }
    let out = git.run(&argv)?;
    let found = py_splitlines_bytes(trim_newlines(&out));
    if found.len() != OPERATIONS.len() {
        return Err(Error::msg("Git did not identify all operation paths"));
    }
    let registered = git.registered_git_dir()?;
    for ((name, op), path) in OPERATIONS.iter().zip(found) {
        let path = Path::new(OsStr::from_bytes(path));
        if operation_marker_present(&registered.join(name), path)? {
            return Ok(Some(op));
        }
    }
    Ok(None)
}

/// ref → value for the run branch, its card branches and the run's `refs/leadhand/<run_id>/`
/// (`engine._ref_snapshot`, R14'): a ref's object, or for a symbolic ref, a dangling one
/// included, `ref:` and the ref it names (S1-R91), as `refs_with_symbolic` reads them.
pub fn ref_snapshot(git: &Git, run_branch: &PyStr, run_id: &str) -> Result<PyMap<String>> {
    let store = format!("refs/leadhand/{run_id}/");
    refs_with_symbolic(
        git,
        &[
            &branch_ref(run_branch)?,
            &joined("refs/heads/", &{
                let mut cards = run_branch.clone();
                cards.push_str("--card-*");
                cards
            })?,
            os(&store),
        ],
        &["refs/heads/", &store],
        run_own(run_branch, run_id)?,
    )
}

/// ref → object for every ref outside the run's own (spec 1.8, "External ref changes"): one
/// `for-each-ref` over the whole store, less the refs `ref_snapshot` lists, matched as Git
/// matches its patterns there.
pub fn outside_refs(git: &Git, run_branch: &PyStr, run_id: &str) -> Result<PyMap<String>> {
    let own = run_own(run_branch, run_id)?;
    let out = git.run(&[os("for-each-ref"), os("--format=%(objectname) %(refname)")])?;
    Ok(ref_listing(&out, |name| !own(name)))
}

/// ref → value for every ref outside the run's own (D21), as `ref_snapshot` reads the run's: a
/// ref's object, or a symbolic one's `ref:<target>`, never followed. A dangling symbolic ref
/// under `refs/replace/` is listed too (`git replace -l`, S1-R92), and one there that Git can't
/// read is an error, as `start` refuses it.
pub fn shared_refs(git: &Git, run_branch: &PyStr, run_id: &str) -> Result<PyMap<String>> {
    let own = run_own(run_branch, run_id)?;
    let all = refs_with_symbolic(git, &[], &["refs/replace/"], |_| true)?;
    let mut out = PyMap::default();
    for (name, value) in all.0 {
        if !own(name.to_os()?.as_bytes()) {
            out.0.push((name, value));
        }
    }
    Ok(out)
}

/// Whether a ref is one of the run's own, as `ref_snapshot`'s `for-each-ref` patterns match
/// it: a name is the pattern or under it as a folder, and the card glob's `*` takes no `/`.
pub fn run_own(run_branch: &PyStr, run_id: &str) -> Result<impl Fn(&[u8]) -> bool> {
    let branch = branch_ref(run_branch)?.into_vec();
    let cards = [branch.as_slice(), CARD_INFIX.as_bytes()].concat();
    let own_store = format!("refs/leadhand/{run_id}/");
    Ok(move |name: &[u8]| {
        name.strip_prefix(branch.as_slice())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
            || name
                .strip_prefix(cards.as_slice())
                .is_some_and(|rest| !rest.contains(&b'/'))
            || name.starts_with(own_store.as_bytes())
    })
}

/// How a symbolic ref's value is written where leadhand records a ref's value (S1-R91): `ref:`
/// and the ref it names, read without following it.
pub const SYMBOLIC: &str = "ref:";

/// The ref a recorded value names when it is a symbolic ref's (`ref:<target>`), else `None`.
pub fn symbolic_target(value: &str) -> Option<&str> {
    value.strip_prefix(SYMBOLIC)
}

/// The ref `name` names when it is a symbolic ref, read without following it
/// (`symbolic-ref --no-recurse`, so a chain's first link only); `None` for a direct ref or no
/// ref. Any other answer from Git is an error.
pub fn symbolic(git: &Git, name: &OsStr) -> Result<Option<String>> {
    let argv = [os("symbolic-ref"), os("--quiet"), os("--no-recurse"), name];
    let out = git.output(&argv)?;
    match out.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(trim_newlines(&out.stdout)).into_owned(),
        )),
        Some(1) => Ok(None),
        _ => Err(git.failure(&argv, &out)),
    }
}

/// Refuses `name` when it is a symbolic ref, a dangling one included (S1-R94): leadhand writes
/// and deletes no ref through one, since Git would write to the ref it names, which a worker
/// can point at an operator's branch, or make the branch a dangling one names. An error naming
/// it and the ref it names (and, for a worktree's own ref such as `ORIG_HEAD`, the worktree);
/// nothing is changed.
pub fn refuse_symbolic(git: &Git, name: &OsStr) -> Result<()> {
    refuse_symbolic_at(git, name, None)
}

/// `refuse_symbolic`, for a branch the run recorded a tip for (S1-R99): with `tip`, the error
/// says to make it a branch again at that tip, with the command that does, rather than to
/// remove it, which would leave a worktree that has it checked out on no branch.
pub fn refuse_symbolic_at(git: &Git, name: &OsStr, tip: Option<&str>) -> Result<()> {
    let Some(target) = symbolic(git, name)? else {
        return Ok(());
    };
    let place = if name.as_bytes().starts_with(b"refs/") {
        String::new()
    } else {
        format!(" in the worktree {}", git.cwd().display())
    };
    let shown = text(name.as_bytes()).shown();
    let advice = match tip {
        Some(tip) => format!(
            "make it a branch again by hand at the tip the run recorded for it (git update-ref \
             --no-deref {shown} {tip})"
        ),
        None => "remove it by hand".to_string(),
    };
    Err(Error::msg(format!(
        "{shown} is a symbolic ref to {target}{place}; leadhand writes and deletes no ref through \
         one: {advice}"
    )))
}

/// The object direct ref `name` (a full name under `refs/`) holds, read exactly: `None` when
/// there is no ref of that name. A symbolic one is to be refused first (`refuse_symbolic`):
/// `for-each-ref` lists it with the object of the ref it names.
pub fn direct_value(git: &Git, name: &OsStr) -> Result<Option<String>> {
    let listed = git.run(&[
        os("for-each-ref"),
        os("--format=%(objectname)%00%(refname)"),
        name,
    ])?;
    Ok(listed.split(|b| *b == b'\n').find_map(|line| {
        let at = line.iter().position(|b| *b == 0)?;
        (line[at + 1..] == *name.as_bytes())
            .then(|| String::from_utf8_lossy(&line[..at]).into_owned())
    }))
}

/// Keeps `value` on `keep` (S1-R91, S1-R94): the ref is made only where no ref is, with
/// `--no-deref` and the empty old value Git reads as "none there". On a retry after a crash,
/// one already direct and holding `value` is left as it is. A symbolic ref there, dangling or
/// not, or one holding another value, is an error naming it: nothing is written through one or
/// over one.
pub fn keep_ref(git: &Git, keep: &PyStr, value: &str, why: &str) -> Result<()> {
    let keep_os = keep.to_os()?;
    if let Some(target) = symbolic(git, &keep_os)? {
        return Err(Error::msg(format!(
            "{} is a symbolic ref to {target}, where leadhand keeps {value}; it writes nothing \
             through one: remove it by hand",
            keep.shown()
        )));
    }
    match direct_value(git, &keep_os)? {
        Some(held) if held == value => Ok(()),
        Some(held) => Err(Error::msg(format!(
            "{} holds {held}, where leadhand keeps {value}; it overwrites no ref: remove it by \
             hand",
            keep.shown()
        ))),
        None => git
            .run(&[
                os("update-ref"),
                os("-m"),
                os(why),
                os("--no-deref"),
                &keep_os,
                os(value),
                os(""),
            ])
            .map(drop),
    }
}

/// ref → value for every ref `patterns` match, as `for-each-ref` matches them, and every ref
/// under `bases` that `own` takes (S1-R91, S1-R92): a direct ref's object, or a symbolic one's
/// `ref:<target>`, read by `symbolic` without following it. `for-each-ref` leaves out a
/// symbolic ref whose target does not exist; `git replace -l`, with `GIT_REPLACE_REF_BASE` set
/// to a base (which ends in `/`), lists every ref under it by name, so such a ref is found
/// there and listed after the others. A name only `git replace -l` lists that is not a valid
/// ref name and a symbolic ref is one Git cannot read: an error naming its folder, so no ref
/// goes unseen. A symbolic ref whose target is not a valid ref name is an error naming it.
pub fn refs_with_symbolic(
    git: &Git,
    patterns: &[&OsStr],
    bases: &[&str],
    own: impl Fn(&[u8]) -> bool,
) -> Result<PyMap<String>> {
    let mut argv = vec![
        os("for-each-ref"),
        os("--format=%(objectname)%00%(refname)%00%(symref)"),
    ];
    argv.extend_from_slice(patterns);
    let out = git.run(&argv)?;
    let mut refs = PyMap::default();
    // `for-each-ref` lists no ref whose name Git does not take (one holding a newline among
    // them), so its lines are split at `\n` alone.
    for line in trim_newlines(&out).split(|b| *b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&[u8]> = line.split(|b| *b == 0).collect();
        let [sha, name, symref] = fields[..] else {
            return Err(Error::msg(format!(
                "unexpected ref listing: {}",
                String::from_utf8_lossy(line)
            )));
        };
        let value = if symref.is_empty() {
            String::from_utf8_lossy(sha).into_owned()
        } else {
            symbolic_value(git, name)?
        };
        *refs.entry(&text(name), String::new) = value;
    }
    for base in bases {
        let listed = git.run_env(
            &[os("replace"), os("--list")],
            &[("GIT_REPLACE_REF_BASE", os(base))],
        )?;
        // A name holding a newline is listed in parts, each read as a name of its own (H2's
        // re-review, gap 2). A part that names a ref already listed is that ref, so it is not
        // listed twice; any other must be a valid ref name and a symbolic ref, or it is an
        // error naming `base`. So a part is never read as some other ref's value.
        for rest in trim_newlines(&listed).split(|b| *b == b'\n') {
            let name = [base.as_bytes(), rest].concat();
            if rest.is_empty() || !own(&name) || refs.get(&text(&name)).is_some() {
                continue;
            }
            let unlisted = || {
                Error::msg(format!(
                    "{}, a ref under {base} that Git lists as {}, cannot be read or is not a \
                     valid ref name (Git lists a name holding a newline in parts): find it \
                     under {base} and remove it by hand",
                    text(&name).shown(),
                    text(rest).repr()
                ))
            };
            let target = if valid_ref_name(git, &name)? {
                symbolic(git, OsStr::from_bytes(&name)).ok().flatten()
            } else {
                None
            };
            let Some(target) = target else {
                return Err(unlisted());
            };
            refs.0
                .push((text(&name), symbolic_record(git, &name, target)?));
        }
    }
    Ok(refs)
}

/// `ref:<target>` for symbolic ref `name`, as `symbolic_record` takes it; an error naming it
/// when it is not one, or Git cannot read it.
fn symbolic_value(git: &Git, name: &[u8]) -> Result<String> {
    let cannot_read = |why: String| {
        Error::msg(format!(
            "{}: a ref Git lists but cannot read{why}; remove it by hand",
            text(name).shown()
        ))
    };
    match symbolic(git, OsStr::from_bytes(name)) {
        Ok(Some(target)) => symbolic_record(git, name, target),
        Ok(None) => Err(cannot_read(String::new())),
        Err(e) => Err(cannot_read(format!(" ({e})"))),
    }
}

/// `ref:<target>` for symbolic ref `name`; an error naming it when `target` is not a valid ref
/// name (H2's re-review, gap 1): a record of it could not be read back.
fn symbolic_record(git: &Git, name: &[u8], target: String) -> Result<String> {
    if !valid_ref_name(git, target.as_bytes())? {
        return Err(Error::msg(format!(
            "{} holds {SYMBOLIC}{target}, which is not a valid ref name; leadhand records no \
             such ref: remove it by hand",
            text(name).shown()
        )));
    }
    Ok(format!("{SYMBOLIC}{target}"))
}

/// Whether `name` is a full ref name Git takes (`git check-ref-format`); one that starts with
/// `-` is not, and is never given to Git as an option.
fn valid_ref_name(git: &Git, name: &[u8]) -> Result<bool> {
    if name.starts_with(b"-") {
        return Ok(false);
    }
    let argv = [os("check-ref-format"), OsStr::from_bytes(name)];
    Ok(git.output(&argv)?.status.success())
}

/// `<object> <ref>` lines, as `for-each-ref --format='%(objectname) %(refname)'` prints them, as
/// a map; a line with no ref name is skipped, and so is a ref `keep` refuses.
fn ref_listing(out: &[u8], keep: impl Fn(&[u8]) -> bool) -> PyMap<String> {
    let mut snap = PyMap::default();
    for line in py_splitlines_bytes(trim_newlines(out)) {
        let (sha, name) = match line.iter().position(|b| *b == b' ') {
            Some(at) => (&line[..at], &line[at + 1..]),
            None => (line, &b""[..]),
        };
        if !name.is_empty() && keep(name) {
            *snap.entry(&text(name), String::new) = String::from_utf8_lossy(sha).into_owned();
        }
    }
    snap
}

/// The test and doc folders that count at the top level only.
const TEST_DOC_DIRS: [&str; 4] = ["tests", "test", "spec", "docs"];
/// Test file names, anywhere (`fnmatchcase`).
const TEST_NAMES: [&str; 4] = ["test_*", "*_test.*", "*.test.*", "*.spec.*"];
/// Doc file suffixes, matched lowercased.
const DOC_SUFFIXES: [&str; 3] = [".md", ".rst", ".txt"];
/// Dependency and build inputs: production anywhere, matched lowercased.
const PRODUCTION_NAMES: [&str; 3] = ["requirements*.txt", "constraints*.txt", "cmakelists.txt"];

/// Whether a changed path is a test or a doc, so a fix touching only such paths gets the
/// supervisor's diff check instead of a re-review (`gitops.is_test_or_doc_path`, ruling R13):
/// under a top-level `tests/`, `test/`, `spec/` or `docs/`; or named `test_*`, `*_test.*`,
/// `*.test.*` or `*.spec.*`; or a `*.md`, `*.rst` or `*.txt` file. Dependency and build
/// inputs (`requirements*.txt`, `constraints*.txt`, `CMakeLists.txt`) are production anywhere.
/// Narrow on purpose: a wrong "test or doc" verdict skips re-review.
pub fn is_test_or_doc_path(path: &PyStr) -> bool {
    // Only ASCII patterns are matched, so a surrogate escape (shown as U+FFFD, one character
    // either way) matches as it does in the Python.
    let path = path.lossy();
    let parts = posix_parts(&path);
    let Some(name) = parts.last() else {
        return false;
    };
    let lower = name.to_lowercase();
    if PRODUCTION_NAMES.iter().any(|p| fnmatch(&lower, p)) {
        return false;
    }
    if parts.len() > 1 && TEST_DOC_DIRS.contains(&parts[0]) {
        return true;
    }
    DOC_SUFFIXES.iter().any(|s| lower.ends_with(s)) || TEST_NAMES.iter().any(|p| fnmatch(name, p))
}

/// `PurePosixPath(path).parts`: the components, empty ones and `.` dropped, a leading `/` (or
/// `//`, which POSIX keeps apart) as a part of its own.
fn posix_parts(path: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let rest = if let Some(rest) = path.strip_prefix("//").filter(|r| !r.starts_with('/')) {
        parts.push("//");
        rest
    } else if path.starts_with('/') {
        parts.push("/");
        path.trim_start_matches('/')
    } else {
        path
    };
    parts.extend(rest.split('/').filter(|p| !p.is_empty() && *p != "."));
    parts
}

/// `fnmatchcase(name, pattern)` for a pattern whose only wildcard is `*`.
fn fnmatch(name: &str, pattern: &str) -> bool {
    let name: Vec<char> = name.chars().collect();
    let pattern: Vec<char> = pattern.chars().collect();
    let (mut n, mut p) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while n < name.len() {
        if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            mark = n;
            p += 1;
        } else if p < pattern.len() && pattern[p] == name[n] {
            n += 1;
            p += 1;
        } else if let Some(s) = star {
            p = s + 1;
            mark += 1;
            n = mark;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::git::fixture::{Fixture, git_at};
    use crate::git::preserve::detect_violation;
    use crate::git::{prepare_worktree, repo_identity};

    const RUN: &str = "leadhand/run-1";

    /// A repository and its run worktree on `RUN` at the base (`GitopsTests.workspace`).
    fn workspace(f: &Fixture) -> (PathBuf, PathBuf, String) {
        let repo = f.make_repo("my repo");
        let base = f.git(&repo, &["rev-parse", "HEAD"]);
        let id = repo_identity(&repo).unwrap();
        let run_dir = f.root().join("run dir");
        crate::git::fixture::record_tree(&run_dir, &repo).unwrap();
        let ws = prepare_worktree(&id, RUN, &base, "run-1", &run_dir).unwrap();
        (repo, ws, base)
    }

    /// Cuts card `n` and commits `files` on it (`GitopsTests.card`): its branch, base and tip.
    fn card(f: &Fixture, ws: &Path, n: u32, files: &[(&str, &str)]) -> (PyStr, String, String) {
        let git = git_at(ws).unwrap();
        let (branch, base) = cut_card_branch(&git, &RUN.into(), &n.to_string(), true).unwrap();
        let tip = f.commit(ws, files, &format!("card {n}"));
        (branch, base, tip)
    }

    // CATALOG: test_gitops::GitopsTests::test_is_ancestor
    #[test]
    fn is_ancestor_follows_history() {
        let f = Fixture::new();
        let (_, ws, x) = workspace(&f);
        let (_, _, tip_a) = card(&f, &ws, 1, &[("a.txt", "a\n")]);
        let git = git_at(&ws).unwrap();
        assert!(is_ancestor(&git, os(&x), os(&tip_a)).unwrap());
        assert!(is_ancestor(&git, os(&tip_a), os(&tip_a)).unwrap());
        assert!(!is_ancestor(&git, os(&tip_a), os(&x)).unwrap());
    }

    #[test]
    fn needs_integration_after_an_independent_accept_then_rebases_onto_the_run_tip() {
        let f = Fixture::new();
        let (repo, ws, _) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let (a, _, _) = card(&f, &ws, 1, &[("a.txt", "a\n")]);
        let (b, _, tip_b) = card(&f, &ws, 2, &[("b.txt", "b\n")]);
        assert!(!needs_integration(&git, &RUN.into(), &a).unwrap());
        fast_forward(&git, &RUN.into(), &tip_b).unwrap();
        assert!(needs_integration(&git, &RUN.into(), &a).unwrap());
        assert!(!needs_integration(&git, &RUN.into(), &b).unwrap());
        // Every commit made with the repository's own settings tries to sign, and fails: the
        // rebase's are never signed.
        f.git(&repo, &["config", "commit.gpgsign", "true"]);
        f.git(&repo, &["config", "gpg.program", "false"]);
        assert_eq!(rebase_onto(&git, &a, RUN).unwrap(), None);
        assert!(!needs_integration(&git, &RUN.into(), &a).unwrap());
        let tip_a = f.git(&ws, &["rev-parse", &format!("refs/heads/{}", a.lossy())]);
        assert_eq!(f.git(&ws, &["rev-parse", &format!("{tip_a}^")]), tip_b);
        assert_eq!(f.git(&ws, &["log", "-1", "--format=%G?", &tip_a]), "N");
        assert_eq!(f.git(&ws, &["symbolic-ref", "--short", "HEAD"]), a.lossy());
    }

    // The rebase never moves another branch, whatever the repository's `rebase.updateRefs`
    // says: a branch at a commit inside the rebased range stays where it was.
    #[test]
    fn rebase_onto_never_moves_a_branch_inside_the_rebased_range() {
        let f = Fixture::new();
        let (repo, ws, _) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let (a, _, first) = card(&f, &ws, 1, &[("a.txt", "a\n")]);
        let second = f.commit(&ws, &[("a2.txt", "a2\n")], "card 1, second commit");
        f.git(&ws, &["branch", "inside", &first]);
        let (_, _, tip_b) = card(&f, &ws, 2, &[("b.txt", "b\n")]);
        fast_forward(&git, &RUN.into(), &tip_b).unwrap();
        f.git(&repo, &["config", "rebase.updateRefs", "true"]);
        assert_eq!(rebase_onto(&git, &a, RUN).unwrap(), None);
        let tip_a = f.git(&ws, &["rev-parse", &format!("refs/heads/{}", a.lossy())]);
        assert_ne!(tip_a, second, "card 1 was rebased");
        assert_eq!(f.git(&ws, &["rev-parse", &format!("{tip_a}~2")]), tip_b);
        assert_eq!(f.git(&ws, &["rev-parse", "refs/heads/inside"]), first);
    }

    #[test]
    fn host_rebase_refuses_an_unregistered_operation_before_moving_refs() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let git = git_at(&repo).unwrap();
        let tip = f.git(&repo, &["rev-parse", "HEAD"]);
        let branch = f.git(&repo, &["symbolic-ref", "--short", "HEAD"]);
        let operation_file = repo.join(".git/MERGE_HEAD");
        let marker = format!("{tip}\n");
        std::fs::write(&operation_file, &marker).unwrap();
        let before = f.checkout_state(&repo);

        let error = rebase_onto(&git, &branch.into(), &tip).unwrap_err();
        assert!(error.message.contains("unregistered merge"), "{error}");
        assert_eq!(std::fs::read_to_string(operation_file).unwrap(), marker);
        assert_eq!(f.checkout_state(&repo), before);
    }

    #[test]
    fn operation_recognizes_dangling_markers_without_mutating_the_checkout() {
        for linked in [false, true] {
            for (name, expected) in OPERATIONS {
                let f = Fixture::new();
                let (repo, ws, _) = workspace(&f);
                let work = if linked { &ws } else { &repo };
                let git = git_at(work).unwrap();
                let admin = PathBuf::from(f.git(work, &["rev-parse", "--absolute-git-dir"]));
                let marker = admin.join(name);
                std::os::unix::fs::symlink("missing-operation-state", &marker).unwrap();
                f.git(work, &["update-index", "--assume-unchanged", "README.md"]);
                f.write(work, &[("README.md", "hidden worker edit\n")]);
                let index = std::fs::read(admin.join("index")).unwrap();
                let flags = f.git(work, &["ls-files", "-v"]);
                let refs = f.git(work, &["for-each-ref", "--format=%(refname) %(objectname)"]);

                assert_eq!(
                    operation(&git).unwrap(),
                    Some(expected),
                    "{name}, linked={linked}"
                );
                if expected == "rebase" {
                    assert!(rebase_in_progress(&git).unwrap());
                }
                assert_eq!(std::fs::read(admin.join("index")).unwrap(), index);
                assert_eq!(f.git(work, &["ls-files", "-v"]), flags);
                assert_eq!(
                    f.git(work, &["for-each-ref", "--format=%(refname) %(objectname)"]),
                    refs
                );
                assert_eq!(
                    std::fs::read_to_string(work.join("README.md")).unwrap(),
                    "hidden worker edit\n"
                );
                assert_eq!(
                    std::fs::read_link(marker).unwrap(),
                    Path::new("missing-operation-state")
                );
            }
        }
    }

    #[test]
    fn host_rebase_refuses_a_dangling_operation_before_mutating_checkout() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let git = git_at(&repo).unwrap();
        let tip = f.git(&repo, &["rev-parse", "HEAD"]);
        let branch = f.git(&repo, &["symbolic-ref", "--short", "HEAD"]);
        let marker = repo.join(".git/MERGE_HEAD");
        std::os::unix::fs::symlink("missing-operation-state", &marker).unwrap();
        f.git(&repo, &["update-index", "--assume-unchanged", "README.md"]);
        f.write(&repo, &[("README.md", "hidden worker edit\n")]);
        let index = std::fs::read(repo.join(".git/index")).unwrap();
        let flags = f.git(&repo, &["ls-files", "-v"]);

        let error = rebase_onto(&git, &branch.into(), &tip).unwrap_err();

        assert!(error.message.contains("unregistered merge"), "{error}");
        assert_eq!(std::fs::read(repo.join(".git/index")).unwrap(), index);
        assert_eq!(f.git(&repo, &["ls-files", "-v"]), flags);
        assert_eq!(f.git(&repo, &["rev-parse", "HEAD"]), tip);
        assert_eq!(
            std::fs::read_to_string(repo.join("README.md")).unwrap(),
            "hidden worker edit\n"
        );
        assert_eq!(
            std::fs::read_link(marker).unwrap(),
            Path::new("missing-operation-state")
        );
    }

    #[test]
    fn rebase_onto_a_conflict_returns_the_paths_and_leaves_the_branch_unchanged() {
        let f = Fixture::new();
        let (_, ws, _) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let (a, _, tip_a) = card(
            &f,
            &ws,
            1,
            &[("shared.txt", "card one\n"), ("z.txt", "z one\n")],
        );
        let (_, _, tip_b) = card(
            &f,
            &ws,
            2,
            &[("z.txt", "z two\n"), ("shared.txt", "card two\n")],
        );
        fast_forward(&git, &RUN.into(), &tip_b).unwrap();
        let conflicts = rebase_onto(&git, &a, RUN).unwrap();
        assert_eq!(
            conflicts,
            Some(vec![PyStr::from("shared.txt"), PyStr::from("z.txt")])
        );
        assert!(!rebase_in_progress(&git).unwrap());
        assert_eq!(
            f.git(&ws, &["rev-parse", &format!("refs/heads/{}", a.lossy())]),
            tip_a
        );
        assert_eq!(
            f.git(&ws, &["status", "--porcelain", "--untracked-files=no"]),
            ""
        );
        // Any other failure is an error, not an empty list: an `onto` that names nothing.
        let e = rebase_onto(&git, &a, &"0".repeat(40)).unwrap_err();
        assert!(e.message.starts_with("git -c commit.gpgsign=false -c rebase.updateRefs=false rebase --quiet --no-autostash "), "{e}");
        assert_eq!(
            git_path(&git, "rebase-merge").unwrap(),
            PathBuf::from(f.git(
                &ws,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-path",
                    "rebase-merge"
                ]
            ))
        );
    }

    #[test]
    fn card_branches_are_cut_at_the_run_tip_and_fast_forwarded() {
        let f = Fixture::new();
        let (repo, ws, base) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let (branch, cut_base, tip) = card(&f, &ws, 1, &[("a.txt", "a\n")]);
        assert_eq!(
            (branch.lossy().into_owned(), cut_base.as_str()),
            ("leadhand/run-1--card-1".to_string(), base.as_str())
        );
        assert_eq!(
            f.git(&ws, &["symbolic-ref", "--short", "HEAD"]),
            branch.lossy()
        );
        assert_eq!(
            changed_paths(&git, &base, &tip).unwrap(),
            [PyStr::from("a.txt")]
        );
        assert_eq!(fast_forward(&git, &RUN.into(), &tip).unwrap(), tip);
        assert_eq!(f.git(&repo, &["rev-parse", RUN]), tip);
        // Idempotent; an older target leaves the run tip where it is.
        assert_eq!(fast_forward(&git, &RUN.into(), &tip).unwrap(), tip);
        assert_eq!(fast_forward(&git, &RUN.into(), &base).unwrap(), tip);
        // A recut reuses the branch, its base its merge base with the run branch.
        let again = cut_card_branch(&git, &RUN.into(), "1", true).unwrap();
        assert_eq!(again, (branch, tip.clone()));
        // A card branch the run did not record is refused unless it is at the run tip.
        f.git(&repo, &["branch", "leadhand/run-1--card-2", &tip]);
        let (two, two_base) = cut_card_branch(&git, &RUN.into(), "2", false).unwrap();
        assert_eq!(
            (two.lossy().into_owned(), two_base),
            ("leadhand/run-1--card-2".into(), tip.clone())
        );
        f.git(&repo, &["branch", "leadhand/run-1--card-3", &base]);
        let e = cut_card_branch(&git, &RUN.into(), "3", false).unwrap_err();
        assert!(
            e.message
                .contains("already exists but this run did not cut it"),
            "{e}"
        );
        // Not a fast-forward: a commit beside the run tip.
        f.git(&ws, &["checkout", "--quiet", "--detach", &base]);
        let diverged = f.commit(&ws, &[("f.txt", "f\n")], "diverged");
        let e = fast_forward(&git, &RUN.into(), &diverged).unwrap_err();
        assert!(
            e.message
                .starts_with("not a fast-forward: leadhand/run-1 is at "),
            "{e}"
        );
        assert_eq!(f.git(&repo, &["rev-parse", RUN]), tip);
    }

    #[test]
    fn workspace_reads_name_the_branch_operation_and_refs() {
        let f = Fixture::new();
        let (_, ws, base) = workspace(&f);
        let git = git_at(&ws).unwrap();
        assert_eq!(current_branch(&git).unwrap(), Some(PyStr::from(RUN)));
        assert_eq!(operation(&git).unwrap(), None);
        assert_eq!(
            ref_sha(&git, os(&format!("refs/heads/{RUN}"))).unwrap(),
            Some(base.clone())
        );
        assert_eq!(ref_sha(&git, os("refs/heads/missing")).unwrap(), None);
        let (_, _, tip) = card(&f, &ws, 1, &[("a.txt", "a\n")]);
        f.git(&ws, &["update-ref", "refs/leadhand/abc123/keep", &base]);
        f.git(&ws, &["update-ref", "refs/leadhand/other/keep", &base]);
        let snap = ref_snapshot(&git, &RUN.into(), "abc123").unwrap();
        let want = [
            ("refs/heads/leadhand/run-1", &base),
            ("refs/heads/leadhand/run-1--card-1", &tip),
            ("refs/leadhand/abc123/keep", &base),
        ];
        assert_eq!(
            snap.0,
            want.map(|(k, v)| (PyStr::from(k), v.clone())).to_vec()
        );
        assert_eq!(
            detect_violation(&git, &tip, &card_branch_name(&RUN.into(), "1")).unwrap(),
            None
        );
        f.write(&ws, &[("a.txt", "changed\n")]);
        let v = detect_violation(&git, &tip, &card_branch_name(&RUN.into(), "1"))
            .unwrap()
            .unwrap();
        assert_eq!(
            (v.head_moved, v.index_dirty, v.tracked_changes),
            (false, false, vec![PyStr::from("a.txt")])
        );
        f.git(&ws, &["checkout", "--quiet", "--", "a.txt"]);
        let v = detect_violation(&git, &base, &card_branch_name(&RUN.into(), "1")).unwrap();
        assert!(v.is_some_and(|v| v.head_moved));
        // A merge left in progress is an operation.
        std::fs::write(
            ws.join(f.git(&ws, &["rev-parse", "--git-path", "MERGE_HEAD"])),
            format!("{tip}\n"),
        )
        .unwrap();
        assert_eq!(operation(&git).unwrap(), Some("merge"));
    }

    #[test]
    fn outside_refs_are_every_ref_but_the_runs_own() {
        let f = Fixture::new();
        let (_, ws, base) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let (_, _, tip) = card(&f, &ws, 1, &[("a.txt", "a\n")]);
        for (name, at) in [
            // The run's own, as `ref_snapshot` lists them.
            ("refs/leadhand/abc123/keep", &base),
            // Outside it: another run's, names that only start like the run's, a tag, a
            // replacement ref, and a card-like name one folder down.
            ("refs/leadhand/abc1234/keep", &base),
            ("refs/leadhand/other/keep", &tip),
            ("refs/heads/leadhand/run-10", &base),
            ("refs/heads/leadhand/run-1--card-x/y", &tip),
            ("refs/tags/v1", &tip),
            (&format!("refs/replace/{base}"), &tip),
        ] {
            f.git(&ws, &["update-ref", name, at]);
        }
        let all = ref_listing(
            &f.git(&ws, &["for-each-ref", "--format=%(objectname) %(refname)"])
                .into_bytes(),
            |_| true,
        );
        let own = ref_snapshot(&git, &RUN.into(), "abc123").unwrap();
        let outside = outside_refs(&git, &RUN.into(), "abc123").unwrap();
        let names = |m: &PyMap<String>| -> Vec<String> {
            m.0.iter().map(|(k, _)| k.lossy().into_owned()).collect()
        };
        assert_eq!(
            names(&own),
            [
                "refs/heads/leadhand/run-1",
                "refs/heads/leadhand/run-1--card-1",
                "refs/leadhand/abc123/keep"
            ]
        );
        let mut want: Vec<String> = names(&all)
            .into_iter()
            .filter(|n| !names(&own).contains(n))
            .collect();
        want.sort();
        assert_eq!(names(&outside), want);
        for name in [
            "refs/heads/leadhand/run-10",
            "refs/heads/leadhand/run-1--card-x/y",
            "refs/leadhand/abc1234/keep",
            "refs/leadhand/other/keep",
            "refs/tags/v1",
        ] {
            assert!(want.iter().any(|n| n == name), "{name} is not outside");
        }
        // Each with the object it names.
        assert_eq!(
            outside.get(&PyStr::from(format!("refs/replace/{base}"))),
            Some(&tip)
        );
        assert_eq!(outside.get(&PyStr::from("refs/tags/v1")), Some(&tip));
    }

    // S1-R91: a symbolic ref among the run's refs is listed as `ref:` and the ref it names,
    // read without following it (a chain's first link only), a dangling one included; one
    // outside the run's refs is left out; nothing is followed, moved or made.
    #[test]
    fn ref_snapshot_names_a_symbolic_ref_by_its_target() {
        let f = Fixture::new();
        let (_, ws, base) = workspace(&f);
        let git = git_at(&ws).unwrap();
        f.git(&ws, &["update-ref", "refs/heads/topic", &base]);
        for (name, target) in [
            ("refs/leadhand/abc123/to-topic", "refs/heads/topic"),
            (
                "refs/leadhand/abc123/chain",
                "refs/leadhand/abc123/to-topic",
            ),
            ("refs/heads/leadhand/run-1--card-2", "refs/heads/not-yet"),
            ("refs/leadhand/abc123/a/dangling", "refs/heads/not-yet"),
            // Outside the run's refs.
            ("refs/heads/leadhand/run-10", "refs/heads/not-yet"),
            ("refs/heads/leadhand/run-1--card-x/y", "refs/heads/not-yet"),
            ("refs/leadhand/other/x", "refs/heads/topic"),
        ] {
            f.git(&ws, &["symbolic-ref", name, target]);
        }
        let snap = ref_snapshot(&git, &RUN.into(), "abc123").unwrap();
        let want = [
            ("refs/heads/leadhand/run-1", base.clone()),
            (
                "refs/leadhand/abc123/chain",
                "ref:refs/leadhand/abc123/to-topic".to_string(),
            ),
            (
                "refs/leadhand/abc123/to-topic",
                "ref:refs/heads/topic".to_string(),
            ),
            (
                "refs/heads/leadhand/run-1--card-2",
                "ref:refs/heads/not-yet".to_string(),
            ),
            (
                "refs/leadhand/abc123/a/dangling",
                "ref:refs/heads/not-yet".to_string(),
            ),
        ];
        assert_eq!(snap.0, want.map(|(k, v)| (PyStr::from(k), v)).to_vec());
        assert_eq!(f.git(&ws, &["rev-parse", "refs/heads/topic"]), base);
        let made = f.git(
            &ws,
            &["for-each-ref", "--format=%(refname)", "refs/heads/not-yet"],
        );
        assert_eq!(made, "");
    }

    // S1-R91: a ref among the run's that Git lists by name but cannot read (a loose ref file
    // holding neither an object ID nor a symbolic ref's target) is an error naming it, not a
    // ref left unseen.
    #[test]
    fn ref_snapshot_refuses_a_ref_git_cannot_read() {
        let f = Fixture::new();
        let (repo, ws, _) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let folder = repo.join(".git/refs/leadhand/abc123");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("junk"), "not a ref\n").unwrap();
        let r = ref_snapshot(&git, &RUN.into(), "abc123");
        assert!(
            r.as_ref()
                .is_err_and(|e| e.message.contains("refs/leadhand/abc123/junk")),
            "{r:?}"
        );
    }

    #[test]
    fn test_or_doc_paths_match_python() {
        let paths = [
            "tests/test_x.py",
            "test/a.c",
            "spec/a_spec.rb",
            "docs/guide.html",
            "tests/deep/helper.py",
            "test_foo.py",
            "src/foo_test.go",
            "src/foo.test.ts",
            "src/foo.spec.js",
            "README.md",
            "notes/usage.rst",
            "notes/todo.txt",
            "src/main.py",
            "scripts/build.sh",
            "src/contest.py",
            "src/latest.py",
            "docs",
            "tests",
            "src/tester.py",
            "pkg/tests/helper.py",
            "pkg/spec/x.py",
            "app/docs/views.py",
            "requirements.txt",
            "requirements-dev.txt",
            "tests/requirements.txt",
            "constraints.txt",
            "CMakeLists.txt",
            "src/CMakeLists.txt",
            "NOTES.MD",
            "src/Test_x.py",
            "./tests//a.py",
            "/tests/a.py",
            "tests/",
            "",
            "src/caf\u{e9}.TXT",
            "src/x.spec",
            "a.test.",
        ];
        // `git.json`: the reference's `is_test_or_doc_path` of each path.
        let theirs: Vec<bool> =
            crate::wire::tests::reference_for("git.json", "test_or_doc_path", &paths);
        let ours: Vec<bool> = paths
            .iter()
            .map(|p| is_test_or_doc_path(&PyStr::from(*p)))
            .collect();
        assert_eq!(ours, theirs);
        // A surrogate escape in a name is one character, as in the Python.
        let odd = PyStr::from_os(OsStr::from_bytes(b"tests/a\xff.py"));
        assert!(is_test_or_doc_path(&odd));
        assert!(!is_test_or_doc_path(&PyStr::from_os(OsStr::from_bytes(
            b"src/\xff.py"
        ))));
    }

    // S1-R94: what a symbolic ref's name, an operator's branch `topic`, and a branch that does
    // not exist, `not-yet`, must hold after leadhand wrote nowhere through them.

    const TOPIC: &str = "refs/heads/topic";
    const NOT_YET: &str = "refs/heads/not-yet";

    /// What `name` holds, read without following it: `ref:<target>`, its object, or `None`.
    fn held(git: &Git, name: &str) -> Option<String> {
        if let Some(target) = symbolic(git, os(name)).unwrap() {
            return Some(format!("ref:{target}"));
        }
        let out = git
            .run(&[
                os("for-each-ref"),
                os("--format=%(refname) %(objectname)"),
                os(name),
            ])
            .unwrap();
        let prefix = format!("{name} ");
        String::from_utf8_lossy(&out)
            .lines()
            .find_map(|l| l.strip_prefix(prefix.as_str()).map(str::to_string))
    }

    /// The operator's `topic`, at a commit of its own with no parent; that commit.
    fn topic(f: &Fixture, repo: &Path) -> String {
        let tip = f.git(
            repo,
            &["commit-tree", "-m", "the operator's topic", "HEAD^{tree}"],
        );
        f.git(repo, &["update-ref", TOPIC, &tip]);
        tip
    }

    /// The worktree's own `name` (`ORIG_HEAD`, `AUTO_MERGE`, …) written as a symbolic ref to
    /// `target`, as a worker can write it in the worktree's admin folder.
    fn plant(f: &Fixture, ws: &Path, name: &str, target: &str) {
        let admin = PathBuf::from(f.git(ws, &["rev-parse", "--absolute-git-dir"]));
        std::fs::write(admin.join(name), format!("ref: {target}\n")).unwrap();
    }

    // Pin (S1-R94): green when written; a temporary mutant of the helper fails it (fix round 1).
    // S1-R94, moved from the violation path unchanged: a keep ref is made only where no ref is;
    // on a retry one direct and holding the value is left; a symbolic one, dangling or not, or
    // one holding another commit, is refused, naming it, and nothing is written.
    #[test]
    fn keep_ref_makes_only_where_none_is_and_refuses_anything_else() {
        let f = Fixture::new();
        let (_, ws, base) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let operator = topic(&f, &ws);
        let keep = "refs/leadhand/abc123/keep";
        let why = "leadhand: keep";
        keep_ref(&git, &keep.into(), &base, why).unwrap();
        assert_eq!(held(&git, keep), Some(base.clone()));
        keep_ref(&git, &keep.into(), &base, why).unwrap();
        assert_eq!(held(&git, keep), Some(base.clone()));
        let e = keep_ref(&git, &keep.into(), &operator, why).unwrap_err();
        let want = format!("{keep} holds {base}, where leadhand keeps {operator}");
        assert!(e.message.contains(&want), "{e}");
        assert_eq!(held(&git, keep), Some(base.clone()));
        for target in [TOPIC, NOT_YET] {
            f.git(&ws, &["symbolic-ref", keep, target]);
            let e = keep_ref(&git, &keep.into(), &base, why).unwrap_err();
            let want = format!("{keep} is a symbolic ref to {target}, where leadhand keeps {base}");
            assert!(e.message.contains(&want), "{e}");
            assert_eq!(held(&git, keep), Some(format!("ref:{target}")));
        }
        assert_eq!(held(&git, TOPIC), Some(operator));
        assert_eq!(held(&git, NOT_YET), None);
    }

    // Pin (S1-R94): green when written; a temporary mutant of the helper fails it (fix round 1).
    // S1-R94: a symbolic ref, dangling or not, is refused, naming it and the ref it names, and
    // a worktree's own one names the worktree too; a direct ref or none passes. `direct_value`
    // reads exactly the name given, never a ref under it as a folder.
    #[test]
    fn refuse_symbolic_and_direct_value_read_without_following() {
        let f = Fixture::new();
        let (_, ws, base) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let name = "refs/leadhand/abc123/x";
        refuse_symbolic(&git, os(name)).unwrap();
        assert_eq!(direct_value(&git, os(name)).unwrap(), None);
        f.git(&ws, &["update-ref", &format!("{name}/under"), &base]);
        assert_eq!(direct_value(&git, os(name)).unwrap(), None);
        f.git(&ws, &["update-ref", "-d", &format!("{name}/under")]);
        f.git(&ws, &["update-ref", name, &base]);
        refuse_symbolic(&git, os(name)).unwrap();
        assert_eq!(direct_value(&git, os(name)).unwrap(), Some(base.clone()));
        f.git(&ws, &["update-ref", "-d", name]);
        for target in [TOPIC, NOT_YET] {
            f.git(&ws, &["symbolic-ref", name, target]);
            let e = refuse_symbolic(&git, os(name)).unwrap_err();
            let want = format!("{name} is a symbolic ref to {target}; leadhand writes");
            assert!(e.message.contains(&want), "{e}");
        }
        plant(&f, &ws, "ORIG_HEAD", TOPIC);
        let e = refuse_symbolic(&git, os("ORIG_HEAD")).unwrap_err();
        let want = format!(
            "ORIG_HEAD is a symbolic ref to {TOPIC} in the worktree {}",
            ws.display()
        );
        assert!(e.message.contains(&want), "{e}");
        assert_eq!(held(&git, NOT_YET), None);
    }

    // S1-R94: the next card's branch, left as a symbolic ref to a branch that does not exist,
    // is never cut through: Git would make that branch. The cut is refused, naming it, and
    // nothing is made or checked out.
    #[test]
    fn cut_card_branch_refuses_a_dangling_symbolic_card_branch() {
        let f = Fixture::new();
        let (_, ws, _) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let card = "refs/heads/leadhand/run-1--card-1";
        f.git(&ws, &["symbolic-ref", card, NOT_YET]);
        let r = cut_card_branch(&git, &RUN.into(), "1", false);
        assert_eq!(held(&git, NOT_YET), None);
        assert_eq!(held(&git, card), Some(format!("ref:{NOT_YET}")));
        let e = r.unwrap_err();
        assert!(
            e.message
                .contains(&format!("{card} is a symbolic ref to {NOT_YET}")),
            "{e}"
        );
        assert_eq!(
            f.git(&ws, &["symbolic-ref", "HEAD"]),
            format!("refs/heads/{RUN}")
        );
    }

    // S1-R94: a card branch that is a symbolic ref to an operator's branch at the run tip is
    // never checked out, so nothing a later commit or reset writes through HEAD reaches that
    // branch: the cut is refused, naming it.
    #[test]
    fn cut_card_branch_refuses_a_symbolic_card_branch() {
        let f = Fixture::new();
        let (_, ws, base) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let card = "refs/heads/leadhand/run-1--card-1";
        f.git(&ws, &["update-ref", TOPIC, &base]);
        f.git(&ws, &["symbolic-ref", card, TOPIC]);
        let r = cut_card_branch(&git, &RUN.into(), "1", true);
        assert!(
            r.as_ref().is_err_and(|e| e
                .message
                .contains(&format!("{card} is a symbolic ref to {TOPIC}"))),
            "{r:?}"
        );
        assert_eq!(
            f.git(&ws, &["symbolic-ref", "HEAD"]),
            format!("refs/heads/{RUN}")
        );
        assert_eq!(held(&git, TOPIC), Some(base));
    }

    // S1-R94: a run branch made a symbolic ref to an operator's branch at the run tip is never
    // moved through: the fast-forward is refused, naming it, and the branch it names stays.
    #[test]
    fn fast_forward_refuses_a_symbolic_run_branch() {
        let f = Fixture::new();
        let (_, ws, base) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let (_, _, tip) = card(&f, &ws, 1, &[("a.txt", "a\n")]);
        let run_ref = format!("refs/heads/{RUN}");
        f.git(&ws, &["update-ref", TOPIC, &base]);
        f.git(&ws, &["symbolic-ref", &run_ref, TOPIC]);
        let r = fast_forward(&git, &RUN.into(), &tip);
        assert_eq!(held(&git, TOPIC), Some(base));
        assert_eq!(held(&git, &run_ref), Some(format!("ref:{TOPIC}")));
        let e = r.unwrap_err();
        assert!(
            e.message
                .contains(&format!("{run_ref} is a symbolic ref to {TOPIC}")),
            "{e}"
        );
    }

    // S1-R94: `git merge` writes ORIG_HEAD through a symbolic one. With the run branch checked
    // out, the fast-forward is refused, naming ORIG_HEAD, and the branch it names stays.
    #[test]
    fn fast_forward_refuses_a_symbolic_orig_head_where_it_merges() {
        let f = Fixture::new();
        let (_, ws, _) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let (_, _, tip) = card(&f, &ws, 1, &[("a.txt", "a\n")]);
        f.git(&ws, &["checkout", "--quiet", RUN]);
        let operator = topic(&f, &ws);
        plant(&f, &ws, "ORIG_HEAD", TOPIC);
        let r = fast_forward(&git, &RUN.into(), &tip);
        assert_eq!(held(&git, TOPIC), Some(operator));
        let e = r.unwrap_err();
        assert!(
            e.message
                .contains(&format!("ORIG_HEAD is a symbolic ref to {TOPIC}")),
            "{e}"
        );
    }

    // S1-R94: `git rebase` writes ORIG_HEAD through a symbolic one. The rebase is refused,
    // naming ORIG_HEAD, and the branch it names stays.
    #[test]
    fn rebase_onto_refuses_a_symbolic_orig_head() {
        let f = Fixture::new();
        let (_, ws, _) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let (a, _, _) = card(&f, &ws, 1, &[("a.txt", "a\n")]);
        let (_, _, tip_b) = card(&f, &ws, 2, &[("b.txt", "b\n")]);
        fast_forward(&git, &RUN.into(), &tip_b).unwrap();
        let operator = topic(&f, &ws);
        plant(&f, &ws, "ORIG_HEAD", TOPIC);
        let r = rebase_onto(&git, &a, RUN);
        assert_eq!(held(&git, TOPIC), Some(operator));
        let e = r.unwrap_err();
        assert!(
            e.message
                .contains(&format!("ORIG_HEAD is a symbolic ref to {TOPIC}")),
            "{e}"
        );
    }

    // S1-R94: a card branch that is a symbolic ref is never rebased: the rebase is refused,
    // naming it, and the branch it names stays. (Git's rebase writes the branch itself, not
    // through it, which `rebase_onto` does not rely on.)
    #[test]
    fn rebase_onto_refuses_a_symbolic_card_branch() {
        let f = Fixture::new();
        let (_, ws, _) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let (a, _, tip_a) = card(&f, &ws, 1, &[("a.txt", "a\n")]);
        let (_, _, tip_b) = card(&f, &ws, 2, &[("b.txt", "b\n")]);
        fast_forward(&git, &RUN.into(), &tip_b).unwrap();
        f.git(&ws, &["update-ref", TOPIC, &tip_a]);
        let card_ref = format!("refs/heads/{}", a.lossy());
        f.git(&ws, &["symbolic-ref", &card_ref, TOPIC]);
        let r = rebase_onto(&git, &a, RUN);
        assert!(
            r.as_ref().is_err_and(|e| e
                .message
                .contains(&format!("{card_ref} is a symbolic ref to {TOPIC}"))),
            "{r:?}"
        );
        assert_eq!(held(&git, TOPIC), Some(tip_a));
        assert_eq!(held(&git, &card_ref), Some(format!("ref:{TOPIC}")));
    }

    // Pin (S1-R94): the rebase and its abort write and delete AUTO_MERGE and REBASE_HEAD
    // themselves, never through a symbolic one a worker left, so `rebase_onto` checks only
    // ORIG_HEAD and the card branch. Git 2.56.1, re-checked under $TMPDIR.
    #[test]
    fn rebase_onto_writes_no_other_pseudoref_through_a_symbolic_one() {
        let f = Fixture::new();
        let (_, ws, _) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let (a, _, _) = card(&f, &ws, 1, &[("shared.txt", "card one\n")]);
        let (_, _, tip_b) = card(&f, &ws, 2, &[("shared.txt", "card two\n")]);
        fast_forward(&git, &RUN.into(), &tip_b).unwrap();
        let operator = topic(&f, &ws);
        for name in ["AUTO_MERGE", "REBASE_HEAD"] {
            plant(&f, &ws, name, TOPIC);
        }
        assert_eq!(
            rebase_onto(&git, &a, RUN).unwrap(),
            Some(vec![PyStr::from("shared.txt")])
        );
        assert_eq!(held(&git, TOPIC), Some(operator));
    }

    // S1-R94: `checkout` writes no ORIG_HEAD, so cutting and checking out a card branch writes
    // nothing through a symbolic one. Pinned: Git 2.56.1, re-checked under $TMPDIR.
    #[test]
    fn cut_card_branch_writes_nothing_through_a_symbolic_orig_head() {
        let f = Fixture::new();
        let (_, ws, _) = workspace(&f);
        let git = git_at(&ws).unwrap();
        let operator = topic(&f, &ws);
        plant(&f, &ws, "ORIG_HEAD", TOPIC);
        cut_card_branch(&git, &RUN.into(), "1", false).unwrap();
        assert_eq!(held(&git, TOPIC), Some(operator));
    }

    // Gap 1 of H2's re-review: a symbolic ref whose target is not a valid ref name (a loose ref
    // file naming `refs/heads/a b`, which Git's own commands never make) is refused when it is
    // read, naming it, so no record of it that can't be read back is ever made.
    #[test]
    fn a_symbolic_ref_to_an_invalid_name_is_refused_when_read() {
        let f = Fixture::new();
        let (repo, ws, _) = workspace(&f);
        let git = git_at(&ws).unwrap();
        for (folder, name) in [
            ("refs/leadhand/abc123", "refs/leadhand/abc123/x"),
            ("refs/replace", "refs/replace/x"),
        ] {
            let dir = repo.join(".git").join(folder);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("x"), "ref: refs/heads/a b\n").unwrap();
            let r = if folder == "refs/replace" {
                refs_with_symbolic(&git, &[os("refs/replace/")], &["refs/replace/"], |_| true)
            } else {
                ref_snapshot(&git, &RUN.into(), "abc123")
            };
            let want = format!("{name} holds ref:refs/heads/a b, which is not a valid ref name");
            assert!(
                r.as_ref().is_err_and(|e| e.message.contains(&want)),
                "{want}: {r:?}"
            );
            std::fs::remove_file(dir.join("x")).unwrap();
        }
    }

    // Gap 2 of H2's re-review: `git replace --list` lists a ref name holding a newline in
    // parts, and a name Git does not take (one holding a space) as it is. The error names the
    // folder the name is in, so a person can find it from a part; and a part is never read as
    // another ref's name: one that names a ref of its own is that ref, listed once, and one that
    // names none is the error.
    #[test]
    fn a_listed_name_that_cannot_be_read_is_refused_naming_its_folder() {
        let f = Fixture::new();
        let (repo, ws, base) = workspace(&f);
        let git = git_at(&ws).unwrap();
        for (folder, base_name, file) in [
            ("refs/replace", "refs/replace/", "a\nb"),
            ("refs/replace", "refs/replace/", "a b"),
            ("refs/leadhand/abc123", "refs/leadhand/abc123/", "a\nb"),
        ] {
            let dir = repo.join(".git").join(folder);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(file), format!("{base}\n")).unwrap();
            let r = if folder == "refs/replace" {
                refs_with_symbolic(&git, &[os("refs/replace/")], &["refs/replace/"], |_| true)
            } else {
                ref_snapshot(&git, &RUN.into(), "abc123")
            };
            let want = format!("a ref under {base_name} that Git lists as ");
            assert!(
                r.as_ref().is_err_and(|e| e.message.contains(&want)),
                "{file:?}: {r:?}"
            );
            std::fs::remove_file(dir.join(file)).unwrap();
        }
        // Each part names a ref of its own: listed once each, with its own object.
        let dir = repo.join(".git/refs/replace");
        for name in ["a", "b"] {
            f.git(&ws, &["update-ref", &format!("refs/replace/{name}"), &base]);
        }
        std::fs::write(dir.join("a\nb"), format!("{base}\n")).unwrap();
        let listed =
            refs_with_symbolic(&git, &[os("refs/replace/")], &["refs/replace/"], |_| true).unwrap();
        let want = [("refs/replace/a", &base), ("refs/replace/b", &base)];
        assert_eq!(
            listed.0,
            want.map(|(k, v)| (PyStr::from(k), v.clone())).to_vec()
        );
    }
}
