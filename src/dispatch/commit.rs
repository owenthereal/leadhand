//! The runner's commit of a Codex worker's work (ruling R39; `dispatch._commit_work`,
//! `untracked_to_take`, `_commit_subject`, `_scratch_text`).
//!
//! Codex's workspace-write sandbox keeps the Git directory read-only, so Codex workers never
//! commit: the runner commits their work for the commit kinds once Codex is confirmed stopped,
//! outside every sandbox. So it never commits outside the run's own workspace, off the expected
//! branch or during a Git operation; never a file the workspace had when Codex launched, a
//! nested repository, or anything under the run's folders; and it is two-phase: `commit.json`
//! records the intent and HEAD before, and a restart that finds HEAD moved to a commit carrying
//! this dispatch's `Leadhand-Dispatch:` trailer does not commit again. Every Git call goes
//! through the Git runner; the commit is unsigned and runs no hook.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::value::RawValue;

use super::caller::{Anchor, check_request, py_parent, relpath};
use super::finalize::{CommitOutcome, Commits};
use super::own::COMMIT_INTENT;
use super::{DispatchRequest, UNTRACKED, field, read_json_object};
use crate::briefs::{SCRATCH, scratch_dir};
use crate::engine::cards::{Dispatch, Log, Run, work_branch};
use crate::error::{Error, Result};
use crate::git::cards::{branch_ref, refuse_symbolic};
use crate::git::preserve::{hide_again, sparse_removed_entries};
use crate::git::stage::{Scratch, refuse_tracked_scratch};
use crate::git::{
    Git, Tree, stage_exactly, stage_work, status_entries, top_and_prefix, unhide_index_entries,
    unstage_exactly, workspace,
};
use crate::pytext::{pure_path, py_isspace, py_splitlines, py_strip, real_path};
use crate::safedir::SafeDir;
use crate::state::{run_paths, utc_now};
use crate::store::write_json_atomic;
use crate::testing::crash_point;
use crate::wire::{PyMap, PyStr};

/// The trailer naming the dispatch whose work a commit holds.
pub const TRAILER: &str = "Leadhand-Dispatch";
/// How long one of the commit's Git calls may take (`COMMIT_TIMEOUT`).
pub const COMMIT_TIMEOUT: Duration = Duration::from_secs(120);
/// In the run directory: the workspace's untracked files when the run started (the
/// operator's, in an in-place run). Never swept or committed (ruling R48').
pub const UNTRACKED_AT_START: &str = "untracked-at-start.json";
/// The Git operations no commit is made during.
const GIT_OPERATIONS: [&str; 6] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "rebase-merge",
    "rebase-apply",
];

/// The runner's commits (R39), for `run_runner_with`, a cancel and a dead runner's finalize.
pub struct RunnerCommits;

impl Commits for RunnerCommits {
    fn commit_work(
        &self,
        wd: &Path,
        req: &DispatchRequest,
        deadline: Option<Instant>,
    ) -> CommitOutcome {
        commit_work(wd, req, deadline)
    }
}

/// What a commit stages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Staging {
    /// The worker's eligible changes, by the runner's rules (R39): every tracked change and
    /// each untracked file that appeared during the dispatch; never a file the workspace had
    /// when it was dispatched, a nested repository, a gitlink or anything under the run's
    /// folders.
    Eligible,
    /// Exactly these paths, named from the checkout's top, and nothing else (never a gitlink):
    /// an integration's resolution, whose paths leadhand chose (design E4).
    Exactly(Vec<PyStr>),
}

/// Commits a Claude worker's work for dispatch `d` of `run`, by the runner's rules, trailer
/// and intent (design E1, D6): on the dispatch's branch in the run's own workspace, never off
/// it or during a Git operation, after `dispatches/<id>/commit.json` records the intent and
/// HEAD before; a retry that finds HEAD moved to a commit carrying the dispatch's trailer does
/// not commit again. The untracked files the workspace had when the dispatch was issued are
/// its request's (`untracked`). The caller has accounted for every process of the worker's.
pub fn commit_dispatch(run: &Run, d: &Dispatch, staging: Staging) -> CommitOutcome {
    commit_dispatch_checked(run, d, staging, None)
}

/// `commit_dispatch` of exactly `paths`, made only on the replay's `run_tip` and with
/// `tree` staged: an integration's commit, of the tree leadhand compared before it, or the one the
/// operator acknowledged (design E4, D27). When another is staged, the paths are unstaged
/// again, nothing is committed, and `CommitOutcome::staged_tree` names the tree that was.
pub fn commit_dispatch_at(
    run: &Run,
    d: &Dispatch,
    paths: Vec<PyStr>,
    run_tip: &str,
    tree: &str,
) -> CommitOutcome {
    commit_dispatch_checked(run, d, Staging::Exactly(paths), Some((run_tip, tree)))
}

/// `commit_dispatch`, and with the replay's (parent, tree), `commit_dispatch_at`.
fn commit_dispatch_checked(
    run: &Run,
    d: &Dispatch,
    staging: Staging,
    integration: Option<(&str, &str)>,
) -> CommitOutcome {
    let failed = |e: Error| CommitOutcome {
        changes: true,
        commit_error: Some(PyStr::from(e.message)),
        ..CommitOutcome::default()
    };
    let req = match dispatch_request(run, d) {
        Ok(req) => req,
        Err(e) => return failed(e),
    };
    let intent = run.paths.dispatch_commit(d.id());
    if let Some(dir) = intent.parent()
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        return failed(Error::io(dir, e));
    }
    let untracked = d.req.untracked.clone();
    let records = Records {
        untracked: &|| Ok(untracked.clone()),
        intent,
        sparse_removed: run.paths.dispatch_sparse_removed(d.id()),
    };
    commit_checked(
        &req,
        &records,
        &staging,
        None,
        &|git, args| git.output_or_timeout(args),
        integration,
    )
}

/// Dispatch `d` of `run` as the runner's commit reads a request: its workspace, run, kind,
/// card, brief, report and branch.
fn dispatch_request(run: &Run, d: &Dispatch) -> Result<DispatchRequest> {
    let path = |p: &Option<PyStr>| -> Result<PathBuf> {
        Ok(pure_path(&p.clone().unwrap_or_default().to_os()?))
    };
    let card = d.req.card.as_ref().and_then(|c| c.number());
    let log = Log::read(&run.paths)?;
    let branch = work_branch(run, &log.cards(&run.numbers()), d)?;
    Ok(DispatchRequest {
        model: PyStr::default(),
        effort: PyStr::default(),
        role: d.role().to_string(),
        brief: path(&d.req.brief)?,
        report: path(&d.req.report)?,
        cwd: run.ws.clone(),
        run_dir: run.root.clone(),
        card,
        attempt: d.attempt(),
        dispatch_id: d.id().to_string(),
        steps: 0,
        minutes: 0,
        network: false,
        writable_dirs: Vec::new(),
        resume: None,
        kind: Some(d.kind().to_string()),
        branch: Some(branch),
    })
}

/// Where a commit's records are: the untracked files the workspace had when the dispatch was
/// issued (`untracked_record`'s answer, read when the commit needs it), the intent's file, and
/// the file beside it that keeps what the worker's sparse checkout removed
/// (`sparse_removed_kept`).
struct Records<'a> {
    untracked: &'a dyn Fn() -> Result<Option<Option<Vec<PyStr>>>>,
    intent: PathBuf,
    sparse_removed: PathBuf,
}

/// Beside a commit's intent: what the worker's sparse checkout took out of the worktree,
/// `{"paths": [...]}` named from the checkout's top.
pub const SPARSE_REMOVED: &str = "sparse-removed.json";

/// `{"paths": [...]}`.
#[derive(Serialize)]
struct Paths<'a> {
    paths: &'a [PyStr],
}

/// What the worker's sparse checkout took out of the worktree (`sparse_removed_entries`), kept
/// in `record` before anything clears the marks, so that a retry after a crash between
/// clearing them and marking them again (`hide_again`), which finds them unmarked, still leaves
/// them out of the commit: those found now, and those `record` keeps that are still absent from
/// the worktree. `record` (and its folder) is written only when there are any, and removed by
/// `sparse_removed_done` once the span it guards is over. A record that is there and can't be
/// read whole is an error (`sparse_removed_record`).
pub(crate) fn sparse_removed_kept(git: &Git, record: &Path) -> Result<Vec<Vec<u8>>> {
    let mut removed = sparse_removed_entries(git)?;
    if let Some(kept) = sparse_removed_record(record)? {
        let (top, _) = top_and_prefix(git)?;
        for path in kept {
            let bytes = path.to_os()?.as_bytes().to_vec();
            if removed.contains(&bytes) {
                continue;
            }
            let at = top.join(OsStr::from_bytes(&bytes));
            match std::fs::symlink_metadata(&at) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => removed.push(bytes),
                Err(e) => return Err(Error::io(&at, e)),
            }
        }
    }
    if !removed.is_empty() {
        if let Some(dir) = record.parent() {
            std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        }
        let paths: Vec<PyStr> = removed
            .iter()
            .map(|p| PyStr::from_os(OsStr::from_bytes(p)))
            .collect();
        write_json_atomic(record, &Paths { paths: &paths })?;
    }
    Ok(removed)
}

/// The paths `record` keeps, `None` when there is no record. One that is there and is not
/// UTF-8, not a JSON object or has no `paths` list of strings is an error, never taken for no
/// record: a retry that ignored it would commit the paths it names as deletions.
fn sparse_removed_record(record: &Path) -> Result<Option<Vec<PyStr>>> {
    let bytes = match std::fs::read(record) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io(record, e)),
    };
    let damaged = |why: &str| {
        Error::msg(format!(
            "{}: can't be read as the record of what the worker's sparse checkout removed: \
             {why}",
            crate::paths::shown_absolute(record).display()
        ))
    };
    let text = String::from_utf8(bytes).map_err(|_| damaged("not UTF-8"))?;
    let kept: PyMap<Box<RawValue>> =
        serde_json::from_str(&text).map_err(|_| damaged("not a JSON object"))?;
    let paths = kept
        .get(&PyStr::from("paths"))
        .ok_or_else(|| damaged("no paths"))?;
    serde_json::from_str(paths.get())
        .map(Some)
        .map_err(|_| damaged("paths is not a list of strings"))
}

/// Ends the span `sparse_removed_kept` guards: removes `record`, once the marks are set again
/// (`hide_again`) and before the commit is made, so that no later commit in the same folder
/// leaves out a deletion its own worker made, a removal that fails commits nothing, and a
/// commit that fails leaves no record behind. A crash on either side of the removal leaves the
/// paths marked and absent, which a retry finds by their marks and keeps again before it clears
/// them.
pub(crate) fn sparse_removed_done(record: &Path) -> Result<()> {
    match std::fs::remove_file(record) {
        Ok(()) => crate::store::fsync_dir(crate::store::parent(record)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(record, e)),
    }
}

/// `commit.json`: the intent, in the Python's key order. Only integrations pin a tree.
#[derive(Serialize, serde::Deserialize)]
struct Intent {
    at: String,
    branch: Option<PyStr>,
    head_before: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tree: Option<String>,
}

/// Unlike an ordinary worker commit, an integration with an intent and a moved tip
/// must either match the intent or stop. It must never reach the worker's keep and undo.
/// Check the same object after committing and on restart, before touching the index.
pub(crate) fn exact_commit(
    git: &Git,
    path: &Path,
    branch: &PyStr,
    dispatch: &str,
    parent: &str,
    candidate: Option<&str>,
) -> Result<Option<String>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io(path, e)),
    };
    let damaged = || {
        Error::msg(format!(
            "dispatch {dispatch}: {} does not identify the integration's branch, run tip and tree",
            path.display()
        ))
    };
    let intent: Intent = serde_json::from_slice(&bytes).map_err(|_| damaged())?;
    let tree = intent.tree.filter(|t| !t.is_empty()).ok_or_else(damaged)?;
    if intent.branch.as_ref() != Some(branch)
        || intent.head_before.is_empty()
        || parent != intent.head_before
    {
        return Err(damaged());
    }
    let tip = integration_tip(git, branch)?;
    if tip == intent.head_before {
        // Nothing committed yet. A fresh comparison can admit a new candidate.
        return Ok(None);
    }
    // Read the object itself: a history walk can hide parents. Leadhand writes the
    // dispatch trailer as its own final paragraph, never a line in the body.
    let raw = git.run(&[
        OsStr::new("cat-file"),
        OsStr::new("commit"),
        OsStr::new(&tip),
    ])?;
    let raw = String::from_utf8_lossy(&raw);
    let (headers, message) = raw.split_once("\n\n").unwrap_or_default();
    let mut parents = headers
        .lines()
        .filter_map(|line| line.strip_prefix("parent "));
    if candidate.is_some_and(|c| c != tree)
        || headers
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("tree "))
            != Some(&tree)
        || parents.next() != Some(&intent.head_before)
        || parents.next().is_some()
        || !message.ends_with(&format!("\n\n{TRAILER}: {dispatch}\n"))
    {
        return Err(Error::msg(format!(
            "dispatch {dispatch}: {} at {tip} is not the integration commit with sole parent {}, \
             tree {} and trailer {TRAILER}: {dispatch}",
            branch.shown(),
            intent.head_before,
            candidate.unwrap_or(&tree)
        )));
    }
    Ok(Some(tip))
}

fn integration_tip(git: &Git, branch: &PyStr) -> Result<String> {
    let name = branch_ref(branch)?;
    let on = git.run(&[
        OsStr::new("symbolic-ref"),
        OsStr::new("--no-recurse"),
        OsStr::new("HEAD"),
    ])?;
    if on.trim_ascii() != name.as_bytes() {
        return Err(Error::msg(format!(
            "the integration's branch {} is not checked out",
            branch.shown()
        )));
    }
    refuse_symbolic(git, &name)?;
    workspace::head(git, &name)
}

fn require_integration_parent(git: &Git, branch: &PyStr, parent: &str) -> Result<()> {
    let tip = integration_tip(git, branch)?;
    if tip != parent {
        return Err(Error::msg(format!(
            "the integration's branch {} moved from {parent} to {tip}",
            branch.shown()
        )));
    }
    Ok(())
}

/// When the resolution kept the run side everywhere, no new commit or trailer
/// is due. Only the original tip at the compared tree can settle the integration.
fn unchanged_integration(git: &Git, branch: &PyStr, before: &str, tree: &str) -> Result<()> {
    let tip = integration_tip(git, branch)?;
    let actual = git.run(&[
        OsStr::new("rev-parse"),
        OsStr::new("--verify"),
        OsStr::new(&format!("{tip}^{{tree}}")),
    ])?;
    if tip != before || stripped(&actual) != tree {
        return Err(Error::msg(format!(
            "the integration made no commit but {} is not at {before} with tree {tree}",
            branch.shown()
        )));
    }
    Ok(())
}

/// How the commit runs its own Git calls (`dispatch._git`): the command's output whatever its
/// exit, `None` when it missed its deadline. Tests put a failing Git in its place.
type RunGit<'a> = &'a dyn Fn(&Git, &[&OsStr]) -> Result<Option<Output>>;

/// `_commit_work` for a commit kind with a branch (the first rule is `finalize`'s): commit what
/// the Codex worker left in the workspace, on `req.branch`. `deadline` bounds every Git call,
/// for a cancel.
pub fn commit_work(wd: &Path, req: &DispatchRequest, deadline: Option<Instant>) -> CommitOutcome {
    commit_work_with(wd, req, deadline, &|git, args| git.output_or_timeout(args))
}

fn commit_work_with(
    wd: &Path,
    req: &DispatchRequest,
    deadline: Option<Instant>,
    git: RunGit<'_>,
) -> CommitOutcome {
    let records = Records {
        untracked: &|| untracked_record(wd),
        intent: wd.join(COMMIT_INTENT),
        sparse_removed: wd.join(SPARSE_REMOVED),
    };
    commit_with(req, &records, &Staging::Eligible, deadline, git)
}

/// The commit of `req`'s work, staged as `staging` says, with its records where `records`
/// says: the runner's (`commit_work_with`) and leadhand's for a Claude worker
/// (`commit_dispatch`) alike. Of `req` it reads only `cwd`, `run_dir`, `branch`,
/// `dispatch_id`, `card`, `kind`, `brief` and `report`: the rest of `dispatch_request`'s are
/// defaults.
fn commit_with(
    req: &DispatchRequest,
    records: &Records<'_>,
    staging: &Staging,
    deadline: Option<Instant>,
    git: RunGit<'_>,
) -> CommitOutcome {
    commit_checked(req, records, staging, deadline, git, None)
}

/// `commit_with`, with the integration's expected (parent, tree) for `commit_dispatch_at`.
fn commit_checked(
    req: &DispatchRequest,
    records: &Records<'_>,
    staging: &Staging,
    deadline: Option<Instant>,
    git: RunGit<'_>,
    integration: Option<(&str, &str)>,
) -> CommitOutcome {
    // Never commit outside the run's own workspace, whatever request.json says (M1). Changes
    // unknown: reported as uncommitted work, so the result cannot pass for finished.
    if let Err(e) = check_in_run(req) {
        return CommitOutcome {
            changes: true,
            commit_error: Some(PyStr::from(e.message)),
            ..CommitOutcome::default()
        };
    }
    // Nor in a workspace that is not the run's own worktree (S2-R54): one whose `.git` is gone
    // lies inside the operator's checkout, where Git would unhide, stage and commit the
    // operator's work. Refused the same way, before anything is unhidden or staged.
    if let Some(why) = not_the_runs_worktree(req) {
        return CommitOutcome {
            changes: true,
            commit_error: Some(why),
            ..CommitOutcome::default()
        };
    }
    let mut changes = false;
    let calls = Calls {
        tree: Tree::load(&req.run_dir, &req.cwd),
        deadline,
        git,
    };
    match commit_steps(req, records, staging, &calls, &mut changes, integration) {
        Ok(outcome) => outcome,
        Err(e) => CommitOutcome {
            changes,
            commit_error: Some(PyStr::from(e.message)),
            ..CommitOutcome::default()
        },
    }
}

/// `check_request` against the run the request names, as the Python's `_commit_work` reads it:
/// a run with no `run.json` (or an empty one) names a workspace nothing is.
fn check_in_run(req: &DispatchRequest) -> Result<()> {
    let real = real_path(&pure_path(req.run_dir.as_os_str()));
    let meta = read_json_object(&run_paths(&req.run_dir).run_json)?;
    let anchor = match meta {
        Some(meta) if !meta.is_empty() => Anchor::read(&real)?,
        _ => Anchor {
            real,
            run_id: None,
            workspace: Some(PyStr::from("/nonexistent run.json")),
            repo: None,
        },
    };
    check_request(req, &anchor)
}

/// `refused: <why>` when the workspace `req.cwd` is a folder that fails the run worktree's
/// identity check against run.json's `repo` (`git::workspace::not_a_run_worktree`), or when
/// run.json names no repository; `None` when it passes, or when the folder is gone (the
/// commit's own Git calls then fail as before).
fn not_the_runs_worktree(req: &DispatchRequest) -> Option<PyStr> {
    if !req.cwd.is_dir() {
        return None;
    }
    let meta = read_json_object(&run_paths(&req.run_dir).run_json)
        .ok()
        .flatten()
        .unwrap_or_default();
    let mut why = PyStr::from("refused: ");
    match workspace::meta_path(&meta, "repo") {
        Some(repo) => {
            why.push(&workspace::recorded_worktree_problem(&meta, &repo, &req.cwd)?.problem)
        }
        None => why.push_str("run.json names no repository"),
    }
    Some(why)
}

/// The commit's own Git calls, bounded by the cancel's deadline.
struct Calls<'a> {
    tree: Result<Tree>,
    deadline: Option<Instant>,
    git: RunGit<'a>,
}

impl Calls<'_> {
    /// `bound()`: the deadline of the next Git call.
    fn bound(&self) -> Result<Duration> {
        let Some(deadline) = self.deadline else {
            return Ok(COMMIT_TIMEOUT);
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::msg("no time left before the cancel deadline"));
        }
        Ok(left.min(COMMIT_TIMEOUT))
    }

    /// Git in the workspace, with the next call's deadline.
    fn at(&self) -> Result<Git> {
        Ok(Git::in_tree(self.tree.as_ref().map_err(Clone::clone)?)?.with_deadline(self.bound()?))
    }

    /// `run(*args, ok=...)`: a Git call; with `ok`, a non-zero exit is an error naming it.
    fn run(&self, args: &[&str], ok: bool) -> Result<Output> {
        let git = self.at()?;
        let argv: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        let Some(out) = (self.git)(&git, &argv)? else {
            let before = if self.deadline.is_some() {
                " before the cancel deadline"
            } else {
                ""
            };
            return Err(Error::msg(format!("git {} timed out{before}", args[0])));
        };
        if ok && !out.status.success() {
            let detail = if out.stderr.is_empty() {
                &out.stdout
            } else {
                &out.stderr
            };
            return Err(Error::msg(format!(
                "git {} failed: {}",
                args.join(" "),
                py_strip(&String::from_utf8_lossy(detail))
            )));
        }
        Ok(out)
    }
}

/// Git's output as the Python's `_git` reads it (undecodable bytes replaced), stripped.
fn stripped(out: &[u8]) -> String {
    py_strip(&String::from_utf8_lossy(out)).to_string()
}

fn skipped(changes: bool, why: impl Into<PyStr>) -> CommitOutcome {
    CommitOutcome {
        changes,
        commit_skipped: Some(why.into()),
        ..CommitOutcome::default()
    }
}

/// `untracked.json`'s paths: `None` when there is no record (a direct call, before any launch);
/// `Some(None)` for a record without paths (the listing failed at launch, so no untracked file
/// is taken).
fn untracked_record(wd: &Path) -> Result<Option<Option<Vec<PyStr>>>> {
    let Some(snap) = read_json_object(&wd.join(UNTRACKED))? else {
        return Ok(None);
    };
    Ok(Some(paths_field(&snap, &wd.join(UNTRACKED))?))
}

/// A record's `paths`: `None` when missing or `null`; else its list of strings.
fn paths_field(map: &PyMap<Box<RawValue>>, file: &Path) -> Result<Option<Vec<PyStr>>> {
    match map.get(&PyStr::from("paths")) {
        None => Ok(None),
        Some(raw) => serde_json::from_str::<Option<Vec<PyStr>>>(raw.get()).map_err(|e| {
            Error::msg(format!(
                "{}: paths: {e}",
                crate::paths::shown_absolute(file).display()
            ))
        }),
    }
}

/// An already-refused workspace is inspected without refreshing or unhiding its index.
/// A hidden entry leaves its contents unknown, so it conservatively counts as changes.
fn skipped_without_mutation(
    req: &DispatchRequest,
    calls: &Calls<'_>,
    snap: &Option<Option<Vec<PyStr>>>,
    why: impl Into<PyStr>,
) -> Result<CommitOutcome> {
    let out = calls.run(
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ],
        true,
    )?;
    let (mut tracked, mut loose) = (false, Vec::new());
    for entry in crate::git::split_nul(&out.stdout) {
        match entry.strip_prefix(b"?? ") {
            Some(path) => loose.push(PyStr::from_os(OsStr::from_bytes(path))),
            None => tracked = true,
        }
    }
    let earlier = snap.clone().flatten().unwrap_or_default();
    let new = match snap {
        None | Some(Some(_)) => {
            untracked_to_take(&req.run_dir, &calls.at()?, &loose, calls.bound()?)?
                .iter()
                .any(|p| !earlier.contains(p))
        }
        Some(None) => false,
    };
    let hidden = crate::git::preserve::hidden_index_entries(&calls.at()?)?;
    Ok(skipped(tracked || new || !hidden.is_empty(), why))
}

fn commit_steps(
    req: &DispatchRequest,
    records: &Records<'_>,
    staging: &Staging,
    calls: &Calls<'_>,
    changes: &mut bool,
    integration: Option<(&str, &str)>,
) -> Result<CommitOutcome> {
    // Tracked changes, and the untracked files that were not there when the worker launched.
    let snap = (records.untracked)()?;
    // Establish branch and operation state before any index flags can be cleared. If a
    // validation fails, the edits are unknown and must not pass for committed work.
    *changes = true;
    let branch = req.branch.clone().unwrap_or_default();
    if let Some((parent, tree)) = integration {
        if let Some(sha) = exact_commit(
            &calls.at()?,
            &records.intent,
            &branch,
            &req.dispatch_id,
            parent,
            Some(tree),
        )? {
            return Ok(CommitOutcome {
                committed: Some(sha),
                changes: true,
                ..CommitOutcome::default()
            });
        }
        require_integration_parent(&calls.at()?, &branch, parent)?;
    }
    let r = calls.run(&["symbolic-ref", "--quiet", "--short", "HEAD"], false)?;
    let current = r.status.success().then(|| PyStr::from(stripped(&r.stdout)));
    if current.as_ref() != Some(&branch) {
        let mut why = PyStr::from("workspace is on ");
        match current.filter(|c| !c.is_empty()) {
            Some(c) => why.push(&c),
            None => why.push_str("a detached HEAD"),
        }
        why.push_str(", not ");
        why.push(&branch);
        if integration.is_some() {
            return Err(Error::msg(why.lossy().into_owned()));
        }
        let out = skipped_without_mutation(req, calls, &snap, why)?;
        *changes = out.changes;
        return Ok(out);
    }
    for name in GIT_OPERATIONS {
        let out = calls.run(
            &["rev-parse", "--path-format=absolute", "--git-path", name],
            true,
        )?;
        let at = stripped(&out.stdout);
        if at.is_empty() {
            return Err(Error::msg(format!(
                "git rev-parse --git-path {name} gave no path"
            )));
        }
        let registered = calls
            .tree
            .as_ref()
            .map_err(Clone::clone)?
            .git_dir
            .join(name);
        if crate::git::cards::operation_marker_present(&registered, Path::new(&at))? {
            if integration.is_some() {
                return Err(Error::msg(format!(
                    "a Git operation is in progress ({name})"
                )));
            }
            let out = skipped_without_mutation(
                req,
                calls,
                &snap,
                format!("a Git operation is in progress ({name})"),
            )?;
            *changes = out.changes;
            return Ok(out);
        }
    }
    refuse_tracked_scratch(&calls.at()?)?;
    let earlier: Vec<PyStr> = snap.clone().flatten().unwrap_or_default();
    // A path the worker's sparse checkout took out of the worktree is no deletion of its: the
    // commit leaves it out, it is marked skip-worktree again once staged (Git stages nothing
    // while any entry is so marked), and the engine's leftovers rule (R30) sets it aside and
    // puts the file back, as anything else a commit leaves out. Kept beside the intent first,
    // for a retry after a crash before it is marked again.
    let mut removed = sparse_removed_kept(&calls.at()?, &records.sparse_removed)?;
    if let Staging::Exactly(paths) = staging {
        // A path leadhand chose is staged as it stands, its absence included; any other is
        // left out as the eligible changes leave it out.
        removed.retain(|p| !paths.contains(&PyStr::from_os(OsStr::from_bytes(p))));
    }
    // An edit the worker hid behind assume-unchanged or skip-worktree is its work too.
    unhide_index_entries(&calls.at()?)?;
    if !removed.is_empty() {
        crash_point("after_sparse_marks_cleared");
    }
    let (tracked, loose) = status_entries(&calls.at()?)?;
    let new: Vec<PyStr> = match &snap {
        None | Some(Some(_)) => {
            untracked_to_take(&req.run_dir, &calls.at()?, &loose, calls.bound()?)?
                .into_iter()
                .filter(|p| !earlier.contains(p))
                .collect()
        }
        Some(None) => Vec::new(),
    };
    *changes = match staging {
        Staging::Eligible => tracked || !new.is_empty(),
        // An integration's paths are leadhand's choice: a file that was untracked when the
        // dispatch started counts too, since the replay wrote it (D22), and so does one an
        // ignore rule matches, which Git's status never lists. What the staging takes says
        // whether anything changed.
        Staging::Exactly(paths) => !paths.is_empty(),
    };
    let (head_now, intent) = if let Some((parent, _)) = integration {
        // The exact intent was checked before any index change. Only an unmoved
        // branch can get here, with a newly compared candidate to record.
        require_integration_parent(&calls.at()?, &branch, parent)?;
        (parent.to_owned(), None)
    } else {
        let head = stripped(&calls.run(&["rev-parse", "--verify", "HEAD"], false)?.stdout);
        (head, read_json_object(&records.intent)?)
    };
    if let Some(intent) = &intent {
        let before = field::<PyStr>(intent, "head_before");
        if !head_now.is_empty() && before != Some(PyStr::from(head_now.as_str())) {
            let body = calls.run(&["log", "-1", "--format=%B", "HEAD"], true)?;
            let body = String::from_utf8_lossy(&body.stdout).into_owned();
            let trailer = format!("{TRAILER}: {}", req.dispatch_id);
            if py_splitlines(&body).contains(&trailer.as_str()) {
                // Committed before a restart.
                hide_again(&calls.at()?, &removed)?;
                sparse_removed_done(&records.sparse_removed)?;
                return Ok(CommitOutcome {
                    committed: Some(head_now),
                    changes: *changes,
                    ..CommitOutcome::default()
                });
            }
        }
    }
    if !*changes {
        if let Some((parent, tree)) = integration {
            hide_again(&calls.at()?, &removed)?;
            sparse_removed_done(&records.sparse_removed)?;
            unchanged_integration(&calls.at()?, &branch, parent, tree)?;
        }
        return Ok(skipped(false, "no changes"));
    }
    if intent.is_none() {
        let record = Intent {
            at: utc_now(),
            branch: req.branch.clone(),
            head_before: head_now,
            tree: integration.map(|(_, tree)| tree.to_owned()),
        };
        write_json_atomic(&records.intent, &record)?;
    }
    let (staged, gitlinks) = match staging {
        Staging::Eligible => stage_work(&calls.at()?, &new, &removed, calls.deadline)?,
        Staging::Exactly(paths) => stage_exactly(&calls.at()?, paths, calls.deadline)?,
    };
    hide_again(&calls.at()?, &removed)?;
    sparse_removed_done(&records.sparse_removed)?;
    if let (Some((parent, tree)), Staging::Exactly(paths)) = (integration, staging) {
        // The tree committed is the tree the caller compared: what is staged now is read
        // back, and another is unstaged again, with nothing committed.
        let now = stripped(&calls.run(&["write-tree"], true)?.stdout);
        if now != tree {
            unstage_exactly(&calls.at()?, paths, calls.deadline)?;
            return Ok(CommitOutcome {
                changes: true,
                commit_skipped: Some(PyStr::from(format!(
                    "Git staged the tree {now}, not {tree}"
                ))),
                staged_tree: Some(now),
                ..CommitOutcome::default()
            });
        }
        require_integration_parent(&calls.at()?, &branch, parent)?;
    }
    let gitlinks_skipped = (!gitlinks.is_empty()).then(|| gitlinks.clone());
    if !staged {
        if let Some((parent, tree)) = integration {
            unchanged_integration(&calls.at()?, &branch, parent, tree)?;
        }
        let why = if gitlinks.is_empty() {
            PyStr::from("no changes")
        } else {
            let mut why =
                PyStr::from("only nested repositories changed, and gitlinks are never committed: ");
            for (i, g) in gitlinks.iter().enumerate() {
                if i > 0 {
                    why.push_str(", ");
                }
                why.push(g);
            }
            why
        };
        return Ok(CommitOutcome {
            changes: false,
            commit_skipped: Some(why),
            gitlinks_skipped,
            ..CommitOutcome::default()
        });
    }
    // Unsigned (signing may prompt) and without hooks: this is leadhand's own bookkeeping.
    let subject = commit_subject(req);
    let trailer = format!("{TRAILER}: {}", req.dispatch_id);
    calls.run(
        &[
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "--no-verify",
            "-m",
            &subject,
            "-m",
            &trailer,
        ],
        true,
    )?;
    let committed = if let Some((parent, tree)) = integration {
        exact_commit(
            &calls.at()?,
            &records.intent,
            &branch,
            &req.dispatch_id,
            parent,
            Some(tree),
        )?
        .ok_or_else(|| Error::msg("cannot verify the integration's commit against its intent"))?
    } else {
        stripped(&calls.run(&["rev-parse", "--verify", "HEAD"], true)?.stdout)
    };
    Ok(CommitOutcome {
        committed: Some(committed),
        changes: true,
        gitlinks_skipped,
        ..CommitOutcome::default()
    })
}

/// `untracked_to_take`: of the workspace's untracked `paths` (named from the checkout's top),
/// the ones leadhand may sweep or commit: never scratch, a nested repository, a file the workspace had
/// when the run started, anything under the run directory or its docs folder when they lie
/// inside the checkout (R48'), or anything outside the workspace when it is a subdirectory of
/// its checkout. An error when the checkout's top cannot be found (`timeout` bounds the call).
pub fn untracked_to_take(
    run_dir: &Path,
    git: &Git,
    paths: &[PyStr],
    timeout: Duration,
) -> Result<Vec<PyStr>> {
    let at_start = read_json_object(&run_dir.join(UNTRACKED_AT_START))?.unwrap_or_default();
    let start = paths_field(&at_start, &run_dir.join(UNTRACKED_AT_START))?.unwrap_or_default();
    let (root, prefix) = top_and_prefix(&git.with_deadline(timeout))?;
    let scratch = Scratch::at(git.cwd())?;
    let top = real_path(&root);
    let mut fenced: Vec<PyStr> = Vec::new();
    // <docs_dir>/runs/<run>
    for d in [run_dir.to_path_buf(), py_parent(&py_parent(run_dir))] {
        let rel = relpath(&real_path(&d), &top);
        let rel = rel.as_os_str();
        let bytes = std::os::unix::ffi::OsStrExt::as_bytes(rel);
        if bytes != b".." && !bytes.starts_with(b"../") {
            let mut f = PyStr::from("");
            if bytes != b"." {
                f = PyStr::from_os(rel);
                f.push_str("/");
            }
            fenced.push(f);
        }
    }
    Ok(paths
        .iter()
        .filter(|p| {
            let b = p.as_wtf8();
            scratch.workspace_file(p, &prefix)
                && !start.contains(p)
                && !fenced.iter().any(|f| b.starts_with(f.as_wtf8()))
        })
        .cloned()
        .collect())
}

/// `_scratch_text`: the dispatch's scratch file `path` (its brief or report), read through the
/// scratch folder's checked descriptors: never through a symlink, and never anything but a
/// regular file (a FIFO would block the runner). Empty when missing or refused.
fn scratch_text(req: &DispatchRequest, path: &Path) -> String {
    let path = pure_path(path.as_os_str());
    // `<ws>/.leadhand/<card or run>/<dispatch id>/<name>`
    let parts: Vec<Component> = path.components().collect();
    let Some(Component::Normal(name)) = parts.last().copied() else {
        return String::new();
    };
    let named = parts
        .iter()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count();
    if named < 4 {
        return String::new();
    }
    let ws: PathBuf = parts[..parts.len() - 4].iter().collect();
    let Ok(folder) = scratch_dir(&ws, req.card, &req.dispatch_id) else {
        return String::new();
    };
    if folder.join(name) != path {
        return String::new();
    }
    let card = req
        .card
        .map_or_else(|| "run".to_string(), |n| n.to_string());
    let rel = [
        OsStr::new(SCRATCH),
        OsStr::new(&card),
        OsStr::new(&req.dispatch_id),
    ];
    match SafeDir::open_under(&ws, &rel) {
        Ok(Some(dir)) => match dir.read_file(name, u64::MAX) {
            Ok(Some(data)) => String::from_utf8_lossy(&data).into_owned(),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

/// The Unicode decimal digits' zeros (category Nd, each a run of ten), for Python's `\d`.
const DECIMAL_ZEROS: [u32; 68] = [
    0x30, 0x660, 0x6F0, 0x7C0, 0x966, 0x9E6, 0xA66, 0xAE6, 0xB66, 0xBE6, 0xC66, 0xCE6, 0xD66,
    0xDE6, 0xE50, 0xED0, 0xF20, 0x1040, 0x1090, 0x17E0, 0x1810, 0x1946, 0x19D0, 0x1A80, 0x1A90,
    0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0, 0xA9F0, 0xAA50, 0xABF0, 0xFF10,
    0x104A0, 0x10D30, 0x11066, 0x110F0, 0x11136, 0x111D0, 0x112F0, 0x11450, 0x114D0, 0x11650,
    0x116C0, 0x11730, 0x118E0, 0x11950, 0x11C50, 0x11D50, 0x11DA0, 0x11F50, 0x16A60, 0x16AC0,
    0x16B50, 0x1D7CE, 0x1D7D8, 0x1D7E2, 0x1D7EC, 0x1D7F6, 0x1E140, 0x1E2F0, 0x1E4F0, 0x1E950,
    0x1FBF0,
];

pub(crate) fn is_decimal(c: char) -> bool {
    let c = u32::from(c);
    DECIMAL_ZEROS.iter().any(|z| (*z..*z + 10).contains(&c))
}

/// `re.search(r"^## Card \d+: (.+)$", brief, re.MULTILINE)`: the first such line's title.
fn card_title(brief: &str) -> Option<&str> {
    brief.split('\n').find_map(|line| {
        let rest = line.strip_prefix("## Card ")?;
        let digits = rest.len() - rest.trim_start_matches(is_decimal).len();
        if digits == 0 {
            return None;
        }
        rest[digits..].strip_prefix(": ").filter(|t| !t.is_empty())
    })
}

/// `_commit_subject`: the first line of the report's `## Summary`, else the card title from the
/// brief, after `<kind> card <n>: `; at most 100 characters.
fn commit_subject(req: &DispatchRequest) -> String {
    let report = scratch_text(req, &req.report);
    let lines = py_splitlines(&report);
    let mut subject = String::new();
    for (i, line) in lines.iter().enumerate() {
        if py_strip(line).to_lowercase() == "## summary" {
            subject = lines[i + 1..]
                .iter()
                .map(|l| py_strip(l))
                .find(|l| !l.is_empty())
                .unwrap_or("")
                .to_string();
            if subject.starts_with('#') {
                subject.clear();
            }
            break;
        }
    }
    if subject.is_empty() {
        let brief = scratch_text(req, &req.brief);
        subject = match card_title(&brief) {
            Some(title) => py_strip(title).to_string(),
            None => format!("leadhand dispatch {}", req.dispatch_id),
        };
    }
    let kind = req.kind.as_deref().unwrap_or("None");
    let prefix = match req.card {
        Some(card) => format!("{kind} card {card}"),
        None => kind.to_string(),
    };
    let text = format!("{prefix}: {subject}");
    if text.chars().count() <= 100 {
        return text;
    }
    let head: String = text.chars().take(99).collect();
    format!("{}…", head.trim_end_matches(py_isspace))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    use super::*;
    use crate::git::fixture::Fixture;

    const CARD_BRANCH: &str = "leadhand/demo--card-1";

    /// A run (outside the repository) whose workspace `ws` is a worktree of the repository
    /// `repo` at `<repo>/.worktrees/ws` on the card branch, as `start` puts it, with
    /// `.leadhand/` and `.worktrees/` excluded, and an implement dispatch `d1`'s worker folder.
    struct World {
        f: Fixture,
        repo: PathBuf,
        ws: PathBuf,
        run_dir: PathBuf,
        base: String,
    }

    impl World {
        fn new() -> World {
            let f = Fixture::new();
            let repo = f.make_repo("repo");
            let ws = repo.join(".worktrees").join("ws");
            f.git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    CARD_BRANCH,
                    ws.to_str().unwrap(),
                ],
            );
            let base = f.git(&ws, &["rev-parse", "HEAD"]);
            fs::write(repo.join(".git/info/exclude"), ".leadhand/\n.worktrees/\n").unwrap();
            let run_dir = f.root().join("runs").join("r1");
            fs::create_dir_all(run_dir.join("workers").join("d1")).unwrap();
            let meta = format!(
                "{{\"run_id\": \"r1\", \"repo\": {repo:?}, \"workspace\": {ws:?}}}",
                repo = repo.to_str().unwrap(),
                ws = ws.to_str().unwrap()
            );
            fs::write(run_dir.join("run.json"), meta).unwrap();
            crate::git::fixture::record_tree(&run_dir, &ws).unwrap();
            World {
                f,
                repo,
                ws,
                run_dir,
                base,
            }
        }

        fn wd(&self) -> PathBuf {
            self.run_dir.join("workers").join("d1")
        }

        fn request(&self) -> DispatchRequest {
            let folder = self.ws.join(".leadhand").join("1").join("d1");
            fs::create_dir_all(&folder).unwrap();
            fs::write(
                folder.join("brief.md"),
                "# Brief\n## Card 1: Widget card\n- Card branch: leadhand/demo--card-1\n",
            )
            .unwrap();
            DispatchRequest {
                model: "gpt-6-luna".into(),
                effort: "low".into(),
                role: "implementer".into(),
                brief: folder.join("brief.md"),
                report: folder.join("report.md"),
                cwd: self.ws.clone(),
                run_dir: self.run_dir.clone(),
                card: Some(1),
                attempt: 1,
                dispatch_id: "d1".into(),
                steps: 50,
                minutes: 5,
                network: false,
                writable_dirs: vec![],
                resume: None,
                kind: Some("implement".into()),
                branch: Some(CARD_BRANCH.into()),
            }
        }

        fn head(&self) -> String {
            self.f.git(&self.ws, &["rev-parse", "HEAD"])
        }
    }

    // CATALOG: test_dispatch::RunnerCommitTests::test_untracked_to_take_fails_closed_when_the_checkout_top_is_unknown
    #[test]
    fn untracked_to_take_fails_closed_when_the_checkout_top_is_unknown() {
        let w = World::new();
        let outside = w.f.root().join("not a checkout");
        fs::create_dir(&outside).unwrap();
        let got = untracked_to_take(
            &w.run_dir,
            &Git::in_tree(&Tree {
                work: outside.clone(),
                git_dir: outside.clone(),
                common: outside,
            })
            .unwrap(),
            &["new.py".into()],
            COMMIT_TIMEOUT,
        );
        assert!(got.is_err(), "{got:?}");
    }

    // CATALOG: test_dispatch::RunnerCommitTests::test_unlocatable_git_path_is_an_error_not_an_operation
    #[test]
    fn unlocatable_git_path_is_an_error_not_an_operation() {
        let w = World::new();
        let req = w.request();
        w.f.write(&w.ws, &[("src/widget.py", "WIDGET = 1\n")]);
        let failing = |git: &Git, args: &[&OsStr]| -> Result<Option<Output>> {
            if args.contains(&OsStr::new("--git-path")) {
                return Ok(Some(Output {
                    status: ExitStatus::from_raw(128 << 8),
                    stdout: Vec::new(),
                    stderr: b"fatal: broken repository\n".to_vec(),
                }));
            }
            git.output_or_timeout(args)
        };
        let out = commit_work_with(&w.wd(), &req, None, &failing);
        assert_eq!(out.committed, None);
        assert!(
            !out.commit_skipped
                .as_ref()
                .is_some_and(|s| s.contains("in progress"))
        );
        let error = out.commit_error.expect("an error");
        assert!(error.contains("broken repository"), "{error:?}");
        assert_eq!(w.head(), w.base);
    }

    #[test]
    fn commits_the_work_with_the_trailer_once() {
        let w = World::new();
        let req = w.request();
        w.f.write(&w.ws, &[("src/widget.py", "WIDGET = 1\n")]);
        let first = commit_work(&w.wd(), &req, None);
        let sha = w.head();
        assert_eq!(first.committed.as_deref(), Some(sha.as_str()), "{first:?}");
        assert!(w.wd().join(COMMIT_INTENT).exists());
        assert_eq!(
            w.f.git(&w.ws, &["log", "-1", "--format=%s%n%b"]),
            "implement card 1: Widget card\nLeadhand-Dispatch: d1"
        );
        // A restart after the commit (intent there, HEAD carries the trailer): nothing new.
        let again = commit_work(&w.wd(), &req, None);
        assert_eq!(again.committed.as_deref(), Some(sha.as_str()));
        assert_eq!(w.head(), sha);
        // A restart after the intent but before the commit: it commits.
        w.f.git(&w.ws, &["reset", "--quiet", "--soft", &w.base]);
        let late = commit_work(&w.wd(), &req, None);
        assert_ne!(late.committed.as_deref(), Some(w.base.as_str()));
        let count = w.f.git(
            &w.ws,
            &["rev-list", "--count", &format!("{}..HEAD", w.base)],
        );
        assert_eq!(count, "1");
    }

    #[test]
    fn staging_exactly_commits_the_paths_named_and_nothing_else() {
        let w = World::new();
        let req = w.request();
        w.f.write(
            &w.ws,
            &[
                ("src/chosen.py", "CHOSEN = 1\n"),
                ("src/other.py", "OTHER = 1\n"),
            ],
        );
        let records = Records {
            untracked: &|| Ok(Some(Some(Vec::new()))),
            intent: w.wd().join(COMMIT_INTENT),
            sparse_removed: w.wd().join(SPARSE_REMOVED),
        };
        let staging = Staging::Exactly(vec!["src/chosen.py".into()]);
        let out = commit_with(&req, &records, &staging, None, &|git, args| {
            git.output_or_timeout(args)
        });
        assert_eq!(out.committed.as_deref(), Some(w.head().as_str()), "{out:?}");
        assert_eq!(
            w.f.git(&w.ws, &["show", "--name-only", "--format=", "HEAD"]),
            "src/chosen.py"
        );
        assert_eq!(
            w.f.git(&w.ws, &["status", "--porcelain"]),
            "?? src/other.py"
        );
    }

    #[test]
    fn exact_integration_checks_the_commit_it_returns_and_finds_on_retry() {
        let w = World::new();
        let req = w.request();
        w.f.write(&w.ws, &[("README.md", "approved\n")]);
        let records = Records {
            untracked: &|| Ok(Some(Some(Vec::new()))),
            intent: w.wd().join(COMMIT_INTENT),
            sparse_removed: w.wd().join(SPARSE_REMOVED),
        };
        let paths = vec!["README.md".into()];
        let tree =
            crate::git::tree_of_exactly(&crate::git::fixture::git_at(&w.ws).unwrap(), &paths)
                .unwrap();
        let staging = Staging::Exactly(paths);
        // The ref changes between Git's successful commit and leadhand's read of HEAD.
        let change = |git: &Git, args: &[&OsStr]| {
            let out = git.output_or_timeout(args)?;
            if args.contains(&OsStr::new("commit")) {
                w.f.write(&w.ws, &[("README.md", "different\n")]);
                w.f.git(&w.ws, &["commit", "-qa", "--amend", "--no-edit"]);
            }
            Ok(out)
        };
        let out = commit_checked(
            &req,
            &records,
            &staging,
            None,
            &change,
            Some((&w.base, &tree)),
        );
        assert_ne!(w.f.git(&w.ws, &["rev-parse", "HEAD^{tree}"]), tree);
        assert!(
            out.commit_error.is_some() && out.committed.is_none(),
            "{out:?}"
        );
        let before = w.f.checkout_state(&w.ws);
        let retry = commit_checked(
            &req,
            &records,
            &staging,
            None,
            &change,
            Some((&w.base, &tree)),
        );
        assert!(
            retry.commit_error.is_some() && retry.committed.is_none(),
            "{retry:?}"
        );
        assert_eq!(w.f.checkout_state(&w.ws), before);
    }

    #[test]
    fn exact_integration_rejects_another_parent_on_the_first_commit() {
        another_parent_on_first_attempt(true);
    }

    #[test]
    fn exact_integration_rejects_another_parent_on_the_first_unchanged_resolution() {
        another_parent_on_first_attempt(false);
    }

    fn another_parent_on_first_attempt(changed: bool) {
        let w = World::new();
        let req = w.request();
        let records = Records {
            untracked: &|| Ok(Some(Some(Vec::new()))),
            intent: w.wd().join(COMMIT_INTENT),
            sparse_removed: w.wd().join(SPARSE_REMOVED),
        };
        let mut paths = Vec::new();
        if changed {
            w.f.write(&w.ws, &[("README.md", "approved\n")]);
            paths.push("README.md".into());
        }
        let tree =
            crate::git::tree_of_exactly(&crate::git::fixture::git_at(&w.ws).unwrap(), &paths)
                .unwrap();
        // The branch moves after the engine checked the replay tip, before dispatch starts.
        let other =
            w.f.git(&w.ws, &["commit-tree", "-m", "other", "HEAD^{tree}"]);
        w.f.git(&w.ws, &["update-ref", "HEAD", &other, &w.base]);
        let before = w.f.checkout_state(&w.ws);
        let out = commit_checked(
            &req,
            &records,
            &Staging::Exactly(paths),
            None,
            &|git, args| git.output_or_timeout(args),
            Some((&w.base, &tree)),
        );
        assert!(
            out.commit_error.is_some() && out.committed.is_none(),
            "{out:?}"
        );
        assert!(!records.intent.exists());
        assert_eq!(w.f.checkout_state(&w.ws), before);
    }

    #[test]
    fn exact_integration_does_not_replace_the_parent_if_the_branch_moves_during_a_retry() {
        let w = World::new();
        let req = w.request();
        w.f.write(&w.ws, &[("README.md", "approved\n")]);
        let records = Records {
            untracked: &|| Ok(Some(Some(Vec::new()))),
            intent: w.wd().join(COMMIT_INTENT),
            sparse_removed: w.wd().join(SPARSE_REMOVED),
        };
        let staging = Staging::Exactly(vec!["README.md".into()]);
        let other =
            w.f.git(&w.ws, &["commit-tree", "-m", "other", "HEAD^{tree}"]);
        let before = w.f.git(&w.ws, &["rev-parse", "HEAD^{tree}"]);
        let first = commit_checked(
            &req,
            &records,
            &staging,
            None,
            &|git, args| git.output_or_timeout(args),
            Some((&w.base, &before)),
        );
        let tree = first.staged_tree.unwrap();
        let intent = fs::read(&records.intent).unwrap();
        let change = |git: &Git, args: &[&OsStr]| {
            if args.contains(&OsStr::new("MERGE_HEAD")) {
                w.f.git(&w.ws, &["update-ref", "HEAD", &other]);
            }
            git.output_or_timeout(args)
        };
        let out = commit_checked(
            &req,
            &records,
            &staging,
            None,
            &change,
            Some((&w.base, &tree)),
        );
        assert!(
            out.commit_error.is_some() && out.committed.is_none(),
            "{out:?}"
        );
        assert_eq!(w.head(), other);
        assert_eq!(fs::read(&records.intent).unwrap(), intent);
        assert_eq!(w.f.git(&w.ws, &["diff", "--cached", "--name-only"]), "");
    }

    #[test]
    fn exact_integration_without_paths_requires_the_run_tips_tree() {
        let w = World::new();
        let req = w.request();
        let records = Records {
            untracked: &|| Ok(Some(Some(Vec::new()))),
            intent: w.wd().join(COMMIT_INTENT),
            sparse_removed: w.wd().join(SPARSE_REMOVED),
        };
        let at = |tree: &str| {
            commit_checked(
                &req,
                &records,
                &Staging::Exactly(Vec::new()),
                None,
                &|git, args| git.output_or_timeout(args),
                Some((&w.base, tree)),
            )
        };
        let tree = w.f.git(&w.ws, &["rev-parse", "HEAD^{tree}"]);
        let matching = at(&tree);
        assert!(
            !matching.changes && matching.committed.is_none() && matching.commit_error.is_none()
        );
        let wrong = at(&"0".repeat(tree.len()));
        assert!(
            wrong.commit_error.is_some() || wrong.staged_tree.is_some(),
            "{wrong:?}"
        );
        assert_eq!(w.head(), w.base);
    }

    /// M1: a commit of exactly the paths named, to be made at a tree, is made only when what
    /// is then staged is that tree; otherwise the paths are unstaged again, nothing is
    /// committed, and the tree that was staged is named.
    #[test]
    fn staging_exactly_at_a_tree_commits_only_that_tree_and_unstages_any_other() {
        let w = World::new();
        let req = w.request();
        w.f.write(&w.ws, &[("src/chosen.py", "CHOSEN = 1\n")]);
        let records = Records {
            untracked: &|| Ok(Some(Some(Vec::new()))),
            intent: w.wd().join(COMMIT_INTENT),
            sparse_removed: w.wd().join(SPARSE_REMOVED),
        };
        let staging = Staging::Exactly(vec!["src/chosen.py".into()]);
        let before = w.head();
        let other = w.f.git(&w.ws, &["rev-parse", "HEAD^{tree}"]);
        let commit_at = |tree: &str| {
            commit_checked(
                &req,
                &records,
                &staging,
                None,
                &|git, args| git.output_or_timeout(args),
                Some((&w.base, tree)),
            )
        };
        let out = commit_at(&other);
        assert_eq!(out.committed, None, "{out:?}");
        let staged = out.staged_tree.clone().expect("the tree staged");
        assert_ne!(staged, other);
        assert!(out.changes);
        assert_eq!(w.head(), before);
        assert_eq!(w.f.git(&w.ws, &["diff", "--cached", "--name-only"]), "");
        assert_eq!(
            w.f.git(&w.ws, &["status", "--porcelain", "--untracked-files=all"]),
            "?? src/chosen.py"
        );
        // at the tree that staging gives, the commit is made
        let out = commit_at(&staged);
        assert_eq!(out.committed.as_deref(), Some(w.head().as_str()), "{out:?}");
        assert_eq!(out.staged_tree, None);
        assert_eq!(w.f.git(&w.ws, &["rev-parse", "HEAD^{tree}"]), staged);
    }

    /// D22: an integration's paths are leadhand's choice, so a file that was untracked when
    /// the dispatch started (the replay wrote it) is committed, alone or not.
    #[test]
    fn staging_exactly_takes_a_file_that_was_untracked_when_the_dispatch_started() {
        let w = World::new();
        let req = w.request();
        w.f.write(&w.ws, &[("src/chosen.py", "CHOSEN = 1\n")]);
        let records = Records {
            untracked: &|| Ok(Some(Some(vec!["src/chosen.py".into()]))),
            intent: w.wd().join(COMMIT_INTENT),
            sparse_removed: w.wd().join(SPARSE_REMOVED),
        };
        let staging = Staging::Exactly(vec!["src/chosen.py".into()]);
        let out = commit_with(&req, &records, &staging, None, &|git, args| {
            git.output_or_timeout(args)
        });
        assert_eq!(out.committed.as_deref(), Some(w.head().as_str()), "{out:?}");
        assert_eq!(
            w.f.git(&w.ws, &["show", "--name-only", "--format=", "HEAD"]),
            "src/chosen.py"
        );
    }

    /// The sparse-checkout ruling, for a commit of exactly the paths named: what the worker's
    /// sparse checkout took out of the worktree is left out and marked again, unless leadhand
    /// named it, whose absence is then the deletion it chose.
    #[test]
    fn staging_exactly_leaves_what_a_sparse_checkout_hid_marked_unless_it_is_named() {
        for named in [false, true] {
            let w = World::new();
            let req = w.request();
            w.f.git(&w.ws, &["sparse-checkout", "set", "--no-cone", "/src/"]);
            assert!(!w.ws.join("README.md").exists());
            w.f.write(&w.ws, &[("src/chosen.py", "CHOSEN = 1\n")]);
            let records = Records {
                untracked: &|| Ok(Some(Some(Vec::new()))),
                intent: w.wd().join(COMMIT_INTENT),
                sparse_removed: w.wd().join(SPARSE_REMOVED),
            };
            let mut paths: Vec<PyStr> = vec!["src/chosen.py".into()];
            if named {
                paths.push("README.md".into());
            }
            let out = commit_with(
                &req,
                &records,
                &Staging::Exactly(paths),
                None,
                &|git, args| git.output_or_timeout(args),
            );
            assert_eq!(out.committed.as_deref(), Some(w.head().as_str()), "{out:?}");
            let (changed, marks) = if named {
                ("D\tREADME.md\nA\tsrc/chosen.py", "")
            } else {
                ("A\tsrc/chosen.py", "S README.md")
            };
            assert_eq!(
                w.f.git(&w.ws, &["show", "--name-status", "--format=", "HEAD"]),
                changed,
                "{named}"
            );
            assert_eq!(
                w.f.git(&w.ws, &["ls-files", "-v", "README.md"]),
                marks,
                "{named}"
            );
            assert!(!w.wd().join(SPARSE_REMOVED).exists(), "{named}");
        }
    }

    /// R64 with the ruling of 2026-12-12: a worker's sparse checkout takes README.md out of
    /// the worktree (skip-worktree, the file removed). The runner's commit takes the worker's
    /// own file and not that deletion: README.md stays on the branch, and is left marked and
    /// absent, for the engine's leftovers rule (R30) to set aside and put back. The sparse
    /// checkout is off again.
    #[test]
    fn a_workers_sparse_checkout_deletes_nothing_it_hid_from_the_branch() {
        let w = World::new();
        let req = w.request();
        w.f.git(&w.ws, &["sparse-checkout", "set", "--no-cone", "/src/"]);
        assert!(!w.ws.join("README.md").exists());
        w.f.write(&w.ws, &[("src/widget.py", "WIDGET = 1\n")]);
        let out = commit_work(&w.wd(), &req, None);
        assert_eq!(out.committed.as_deref(), Some(w.head().as_str()), "{out:?}");
        assert_eq!(
            w.f.git(&w.ws, &["show", "--name-status", "--format=", "HEAD"]),
            "A\tsrc/widget.py"
        );
        assert_eq!(
            w.f.git(&w.ws, &["ls-tree", "--name-only", "HEAD", "README.md"]),
            "README.md"
        );
        assert_eq!(
            w.f.git(&w.ws, &["ls-files", "-v", "--", "README.md"]),
            "S README.md"
        );
        assert!(!w.ws.join("README.md").exists());
        let sparse = w.f.git(&w.ws, &["config", "--bool", "core.sparseCheckout"]);
        assert_eq!(sparse, "false");
    }

    /// After a crash between clearing the marks and setting them again, README.md, which the
    /// sparse checkout removed, is unmarked and absent, and only the record still says so. A
    /// record that is there and can't be read whole is no record: the commit fails naming it,
    /// with nothing unmarked, staged or committed, and the record left as it is.
    #[test]
    fn a_damaged_sparse_removed_record_fails_the_commit_with_nothing_staged() {
        let shapes: [(&[u8], &str); 5] = [
            (b"{\"paths\": [\"README.md\xff\"]}", "not UTF-8"),
            (b"{\"paths\": [\"READ", "not a JSON object"),
            (b"[\"README.md\"]", "not a JSON object"),
            (b"{}", "no paths"),
            (b"{\"paths\": null}", "paths is not a list of strings"),
        ];
        for (damaged, why) in shapes {
            let w = World::new();
            let req = w.request();
            fs::remove_file(w.ws.join("README.md")).unwrap();
            w.f.write(&w.ws, &[("src/widget.py", "WIDGET = 1\n")]);
            let record = w.wd().join(SPARSE_REMOVED);
            fs::write(&record, damaged).unwrap();
            let out = commit_work(&w.wd(), &req, None);
            assert_eq!(out.committed, None, "{why}");
            assert_eq!(
                out.commit_error,
                Some(PyStr::from(format!(
                    "{}: can't be read as the record of what the worker's sparse checkout \
                     removed: {why}",
                    record.display()
                ))),
                "{why}"
            );
            assert_eq!(w.head(), w.base, "{why}");
            assert_eq!(w.f.git(&w.ws, &["diff", "--cached", "--name-only"]), "");
            assert_eq!(
                w.f.git(&w.ws, &["ls-files", "-v", "--", "README.md"]),
                "H README.md"
            );
            assert!(!w.ws.join("README.md").exists());
            assert_eq!(fs::read(&record).unwrap(), damaged, "{why}");
        }
    }

    /// The record lives only for the span it guards: once the commit that used it is made, it
    /// is gone, so a later attempt in the same worker folder (a runner that replaced this one)
    /// that really deletes README.md has that deletion committed.
    #[test]
    fn a_later_attempts_real_deletion_of_a_path_a_sparse_checkout_removed_is_committed() {
        let w = World::new();
        let req = w.request();
        w.f.git(&w.ws, &["sparse-checkout", "set", "--no-cone", "/src/"]);
        w.f.write(&w.ws, &[("src/widget.py", "WIDGET = 1\n")]);
        let first = commit_work(&w.wd(), &req, None);
        assert_eq!(
            w.f.git(&w.ws, &["show", "--name-status", "--format=", "HEAD"]),
            "A\tsrc/widget.py",
            "{first:?}"
        );
        // README.md is put back, as the engine's leftovers rule puts it back, and the next
        // attempt, with the commit's intent moved aside as a replaced runner's is, deletes it.
        w.f.git(
            &w.ws,
            &["update-index", "--no-skip-worktree", "--", "README.md"],
        );
        w.f.git(&w.ws, &["checkout", "--", "README.md"]);
        fs::rename(w.wd().join(COMMIT_INTENT), w.wd().join("commit.json.1")).unwrap();
        fs::remove_file(w.ws.join("README.md")).unwrap();
        w.f.write(&w.ws, &[("src/other.py", "OTHER = 1\n")]);
        let second = commit_work(&w.wd(), &req, None);
        assert_eq!(
            second.committed.as_deref(),
            Some(w.head().as_str()),
            "{second:?}"
        );
        assert_eq!(
            w.f.git(&w.ws, &["show", "--name-status", "--format=", "HEAD"]),
            "D\tREADME.md\nA\tsrc/other.py"
        );
        assert!(!w.wd().join(SPARSE_REMOVED).exists());
    }

    /// The record is removed once the marks are set again, before the commit is made. A removal
    /// that fails (a folder takes the record's place here when Git is asked for HEAD, which is
    /// after the record is written) fails the commit: nothing is committed and nothing is
    /// reported committed. With the folder gone, a retry finds README.md by its mark and
    /// commits the worker's file once, without that deletion.
    #[test]
    fn a_sparse_removed_record_that_cant_be_removed_commits_nothing_and_a_retry_commits_once() {
        let w = World::new();
        let req = w.request();
        w.f.git(&w.ws, &["sparse-checkout", "set", "--no-cone", "/src/"]);
        w.f.write(&w.ws, &[("src/widget.py", "WIDGET = 1\n")]);
        let record = w.wd().join(SPARSE_REMOVED);
        let in_the_way = |git: &Git, args: &[&OsStr]| -> Result<Option<Output>> {
            if args.contains(&OsStr::new("--verify")) && record.is_file() {
                fs::remove_file(&record).unwrap();
                fs::create_dir(&record).unwrap();
            }
            git.output_or_timeout(args)
        };
        let out = commit_work_with(&w.wd(), &req, None, &in_the_way);
        assert_eq!(out.committed, None, "{out:?}");
        let error = out.commit_error.expect("an error");
        assert!(error.contains(SPARSE_REMOVED), "{error:?}");
        assert_eq!(w.head(), w.base);
        fs::remove_dir(&record).unwrap();
        let again = commit_work(&w.wd(), &req, None);
        assert_eq!(
            again.committed.as_deref(),
            Some(w.head().as_str()),
            "{again:?}"
        );
        assert_eq!(w.f.git(&w.ws, &["rev-parse", "HEAD^"]), w.base);
        assert_eq!(
            w.f.git(&w.ws, &["show", "--name-status", "--format=", "HEAD"]),
            "A\tsrc/widget.py"
        );
        assert_eq!(
            w.f.git(&w.ws, &["ls-files", "-v", "--", "README.md"]),
            "S README.md"
        );
        assert!(!record.exists());
    }

    #[test]
    fn no_time_left_commits_nothing() {
        let w = World::new();
        let req = w.request();
        w.f.write(&w.ws, &[("src/widget.py", "WIDGET = 1\n")]);
        let past = Instant::now() - Duration::from_secs(1);
        let out = commit_work(&w.wd(), &req, Some(past));
        assert_eq!(out.committed, None);
        assert_eq!(
            out.commit_error,
            Some("no time left before the cancel deadline".into())
        );
        assert_eq!(w.head(), w.base);
    }

    #[test]
    fn branch_and_operation_refusals_preserve_hidden_index_entries() {
        for wrong_branch in [false, true] {
            for edited in [false, true] {
                let w = World::new();
                let req = w.request();
                if wrong_branch {
                    w.f.git(&w.ws, &["switch", "-q", "-c", "other"]);
                } else {
                    let git_dir = w.f.git(&w.ws, &["rev-parse", "--absolute-git-dir"]);
                    fs::write(
                        Path::new(&git_dir).join("MERGE_HEAD"),
                        format!("{}\n", w.base),
                    )
                    .unwrap();
                }
                w.f.git(&w.ws, &["update-index", "--assume-unchanged", "README.md"]);
                if edited {
                    w.f.write(&w.ws, &[("README.md", "hidden worker edit\n")]);
                }
                let flags = w.f.git(&w.ws, &["ls-files", "-v"]);
                let index_path = PathBuf::from(w.f.git(
                    &w.ws,
                    &["rev-parse", "--path-format=absolute", "--git-path", "index"],
                ));
                let index = fs::read(&index_path).unwrap();
                let out = commit_work(&w.wd(), &req, None);
                assert!(out.committed.is_none(), "{out:?}");
                assert!(out.commit_error.is_none(), "{out:?}");
                assert!(out.commit_skipped.is_some(), "{out:?}");
                assert_eq!(w.f.git(&w.ws, &["ls-files", "-v"]), flags);
                assert_eq!(fs::read(&index_path).unwrap(), index);
                assert!(
                    out.changes,
                    "a hidden entry leaves the edit unknown: {out:?}"
                );
                assert_eq!(w.head(), w.base);
                assert!(!w.wd().join(COMMIT_INTENT).exists());
            }
        }
    }

    #[test]
    fn a_dangling_operation_marker_preserves_the_index_and_refuses_commit() {
        let w = World::new();
        let req = w.request();
        let git_dir = w.f.git(&w.ws, &["rev-parse", "--absolute-git-dir"]);
        let marker = Path::new(&git_dir).join("MERGE_HEAD");
        std::os::unix::fs::symlink("missing-operation-state", &marker).unwrap();
        w.f.git(&w.ws, &["update-index", "--assume-unchanged", "README.md"]);
        w.f.write(&w.ws, &[("README.md", "hidden worker edit\n")]);
        let flags = w.f.git(&w.ws, &["ls-files", "-v"]);
        let index_path = Path::new(&git_dir).join("index");
        let index = fs::read(&index_path).unwrap();

        let out = commit_work(&w.wd(), &req, None);

        assert_eq!(fs::read(&index_path).unwrap(), index);
        assert_eq!(w.f.git(&w.ws, &["ls-files", "-v"]), flags);
        assert_eq!(out.committed, None, "{out:?}");
        assert_eq!(out.commit_error, None, "{out:?}");
        assert_eq!(
            out.commit_skipped,
            Some("a Git operation is in progress (MERGE_HEAD)".into())
        );
        assert!(out.changes);
        assert_eq!(w.head(), w.base);
        assert!(!w.wd().join(COMMIT_INTENT).exists());
        assert!(
            fs::symlink_metadata(marker)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn an_operation_metadata_error_preserves_the_index_and_refuses_commit() {
        let w = World::new();
        let req = w.request();
        w.f.git(&w.ws, &["update-index", "--assume-unchanged", "README.md"]);
        w.f.write(&w.ws, &[("README.md", "hidden worker edit\n")]);
        let invalid_path = w.ws.join("README.md/MERGE_HEAD");
        let git_dir = w.f.git(&w.ws, &["rev-parse", "--absolute-git-dir"]);
        let index_path = Path::new(&git_dir).join("index");
        let index = fs::read(&index_path).unwrap();
        let invalid_marker = |git: &Git, args: &[&OsStr]| -> Result<Option<Output>> {
            if args.contains(&OsStr::new("--git-path")) {
                let mut stdout = invalid_path.as_os_str().as_bytes().to_vec();
                stdout.push(b'\n');
                return Ok(Some(Output {
                    status: ExitStatus::from_raw(0),
                    stdout,
                    stderr: Vec::new(),
                }));
            }
            git.output_or_timeout(args)
        };

        let out = commit_work_with(&w.wd(), &req, None, &invalid_marker);

        assert_eq!(fs::read(&index_path).unwrap(), index);
        assert_eq!(out.committed, None, "{out:?}");
        assert!(
            out.commit_error
                .as_ref()
                .is_some_and(|e| e.contains("Not a directory")),
            "{out:?}"
        );
        assert_eq!(out.commit_skipped, None);
        assert!(out.changes);
        assert_eq!(w.head(), w.base);
        assert!(!w.wd().join(COMMIT_INTENT).exists());
    }

    #[test]
    fn clean_branch_and_operation_refusals_report_no_changes() {
        for wrong_branch in [false, true] {
            let w = World::new();
            let req = w.request();
            if wrong_branch {
                w.f.git(&w.ws, &["switch", "-q", "-c", "other"]);
            } else {
                let git_dir = w.f.git(&w.ws, &["rev-parse", "--absolute-git-dir"]);
                fs::write(
                    Path::new(&git_dir).join("MERGE_HEAD"),
                    format!("{}\n", w.base),
                )
                .unwrap();
            }
            let out = commit_work(&w.wd(), &req, None);
            assert_eq!(
                (out.committed, out.changes, out.commit_error),
                (None, false, None)
            );
            assert!(out.commit_skipped.is_some());
            assert_eq!(w.head(), w.base);
            assert!(!w.wd().join(COMMIT_INTENT).exists());
        }
    }

    #[test]
    fn valid_branch_still_commits_hidden_edits_and_keeps_no_change_semantics() {
        for edited in [false, true] {
            let w = World::new();
            let req = w.request();
            w.f.git(&w.ws, &["update-index", "--assume-unchanged", "README.md"]);
            if edited {
                w.f.write(&w.ws, &[("README.md", "hidden worker edit\n")]);
            }
            let out = commit_work(&w.wd(), &req, None);
            assert_eq!(out.commit_error, None, "{out:?}");
            assert_eq!(out.changes, edited, "{out:?}");
            assert_eq!(out.committed.is_some(), edited, "{out:?}");
            assert!(
                w.f.git(&w.ws, &["ls-files", "-v"])
                    .starts_with("H README.md")
            );
            if edited {
                assert_eq!(commit_work(&w.wd(), &req, None).committed, out.committed);
            } else {
                assert_eq!(out.commit_skipped, Some("no changes".into()));
            }
        }
    }

    #[test]
    fn a_request_outside_the_run_is_refused_as_changes() {
        let w = World::new();
        let mut req = w.request();
        let victim = w.f.make_repo("victim");
        req.cwd = victim;
        let out = commit_work(&w.wd(), &req, None);
        assert!(out.changes);
        assert!(out.commit_error.unwrap().starts_with("refused: --cwd "));
        // No run.json at all: no workspace matches.
        let req = w.request();
        fs::remove_file(w.run_dir.join("run.json")).unwrap();
        let error = commit_work(&w.wd(), &req, None).commit_error.unwrap();
        assert!(error.contains("(/nonexistent run.json)"), "{error:?}");
    }

    // S2-R54, bug classes 1 and 4 (deferred minor 285's write half): the commit runs Git in
    // the workspace only once Git's top there is the workspace itself and the run's repository
    // lists it as a linked worktree. A workspace whose `.git` file is gone lies inside the
    // operator's checkout, so Git there would unhide, stage and commit the operator's own work:
    // refused as uncommitted changes, before anything is unhidden, staged or committed.
    #[test]
    fn a_workspace_that_is_not_the_runs_own_worktree_is_refused_as_changes() {
        let w = World::new();
        let req = w.request();
        w.f.write(&w.ws, &[("src/widget.py", "WIDGET = 1\n")]);
        fs::remove_file(w.ws.join(".git")).unwrap();
        let refused = |w: &World| {
            let out = commit_work(&w.wd(), &req, None);
            assert!(out.changes, "{out:?}");
            assert_eq!(
                (out.committed.clone(), out.commit_skipped.clone()),
                (None, None)
            );
            assert!(!w.wd().join(COMMIT_INTENT).exists());
            out.commit_error.expect("a refusal").lossy().into_owned()
        };
        // Its record kept: the operator hides an edit of their own behind assume-unchanged.
        w.f.write(&w.repo, &[("README.md", "the operator's edit\n")]);
        w.f.git(
            &w.repo,
            &["update-index", "--assume-unchanged", "README.md"],
        );
        let before = w.f.checkout_state(&w.repo);
        assert_eq!(
            refused(&w),
            format!(
                "refused: the run worktree {} is not a worktree top (Git's top there is {})",
                w.ws.display(),
                w.repo.display()
            )
        );
        assert_eq!(w.f.checkout_state(&w.repo), before);
        // Its record pruned, and the operator's checkout on the card branch with their edit:
        // nothing is staged or committed there.
        w.f.git(
            &w.repo,
            &["update-index", "--no-assume-unchanged", "README.md"],
        );
        w.f.git(&w.repo, &["worktree", "prune"]);
        w.f.git(&w.repo, &["switch", "-q", CARD_BRANCH]);
        let before = w.f.checkout_state(&w.repo);
        assert!(refused(&w).contains("is not a worktree top"));
        assert_eq!(w.f.checkout_state(&w.repo), before);
        // The repository's main working tree is never the run's worktree either.
        let meta = format!(
            "{{\"run_id\": \"r1\", \"repo\": {repo:?}, \"workspace\": {repo:?}}}",
            repo = w.repo.to_str().unwrap()
        );
        fs::write(w.run_dir.join("run.json"), meta).unwrap();
        let req = DispatchRequest {
            cwd: w.repo.clone(),
            brief: w.repo.join(".leadhand/1/d1/brief.md"),
            report: w.repo.join(".leadhand/1/d1/report.md"),
            ..w.request()
        };
        w.f.write(&w.repo, &[(".leadhand/1/d1/brief.md", "# Brief\n")]);
        let out = commit_work(&w.wd(), &req, None);
        assert!(out.changes, "{out:?}");
        assert_eq!(
            out.commit_error.map(|e| e.lossy().into_owned()),
            Some(format!(
                "refused: the run worktree {} is the repository's main working tree",
                w.repo.display()
            ))
        );
        assert_eq!(w.f.checkout_state(&w.repo), before);
    }

    // S2-R54: the run's own worktree passes the identity check however the request spells it,
    // here through a symlink, and the work is committed there.
    #[test]
    fn a_workspace_reached_through_a_symlink_is_committed() {
        let w = World::new();
        let link = w.f.root().join("ws link");
        std::os::unix::fs::symlink(&w.ws, &link).unwrap();
        let req = w.request();
        let req = DispatchRequest {
            cwd: link.clone(),
            brief: link.join(".leadhand/1/d1/brief.md"),
            report: link.join(".leadhand/1/d1/report.md"),
            ..req
        };
        w.f.write(&w.ws, &[("src/widget.py", "WIDGET = 1\n")]);
        let operator = |w: &World| {
            let at = |args: &[&str]| w.f.git(&w.repo, args);
            (at(&["symbolic-ref", "HEAD"]), at(&["rev-parse", "HEAD"]))
        };
        let before = operator(&w);
        let out = commit_work(&w.wd(), &req, None);
        assert_eq!(out.committed, Some(w.head()), "{out:?}");
        assert_ne!(w.head(), w.base);
        assert_eq!(operator(&w), before);
    }

    #[test]
    fn subject_from_the_summary_else_the_card_title_truncated() {
        let w = World::new();
        let req = w.request();
        assert_eq!(commit_subject(&req), "implement card 1: Widget card");
        fs::write(
            &req.report,
            "Status: READY\n## Summary\n\n  Added it.  \nMore.\n",
        )
        .unwrap();
        assert_eq!(commit_subject(&req), "implement card 1: Added it.");
        fs::write(&req.report, "## SUMMARY\n# heading\n").unwrap();
        assert_eq!(commit_subject(&req), "implement card 1: Widget card");
        let long = format!("## Summary\n{} tail\n", "x".repeat(95));
        fs::write(&req.report, long).unwrap();
        let subject = commit_subject(&req);
        assert_eq!(subject.chars().count(), 100);
        assert!(subject.ends_with('…'));
        // A report that is not a regular file is no report.
        fs::remove_file(&req.report).unwrap();
        std::os::unix::fs::symlink(w.ws.join("README.md"), &req.report).unwrap();
        assert_eq!(commit_subject(&req), "implement card 1: Widget card");
        assert_eq!(
            card_title("## Card \u{663}: Arabic three\n"),
            Some("Arabic three")
        );
        assert_eq!(card_title("## Card \u{bd}: half\n## Card x: no\n"), None);
        assert_eq!(
            card_title("x\n## Card 12: \n## Card 7: seven\r\n"),
            Some("seven\r")
        );
    }

    #[test]
    fn visible_scratch_is_never_a_worker_edit() {
        let w = World::new();
        let sub = w.ws.join("src");
        fs::create_dir(&sub).unwrap();
        let git = crate::git::fixture::git_at(&sub).unwrap();
        let name = PyStr::from_os(OsStr::from_bytes(b"src/.leadhand\xff"));
        let paths = [
            PyStr::from("src/.leadhand"),
            PyStr::from("src/.leadhand/1/d1/reply.md"),
            PyStr::from("src/pkg/.leadhand/other"),
            name.clone(),
        ];
        assert_eq!(
            untracked_to_take(&w.run_dir, &git, &paths, COMMIT_TIMEOUT).unwrap(),
            [PyStr::from("src/pkg/.leadhand/other"), name]
        );
    }

    #[test]
    fn untracked_to_take_fences_the_run_folder_from_the_checkout_top() {
        let w = World::new();
        let sub = w.ws.join("src");
        fs::create_dir(&sub).unwrap();
        let run_dir = w.ws.join("notes").join("runs").join("2026-11-10-demo run");
        fs::create_dir_all(&run_dir).unwrap();
        let paths: Vec<PyStr> = [
            "notes/runs/2026-11-10-demo run/run.json",
            "notes/runs.md",
            "src/new.py",
        ]
        .map(PyStr::from)
        .to_vec();
        assert_eq!(
            untracked_to_take(
                &run_dir,
                &crate::git::fixture::git_at(&sub).unwrap(),
                &paths,
                COMMIT_TIMEOUT
            )
            .unwrap(),
            vec![PyStr::from("src/new.py")]
        );
        let paths: Vec<PyStr> = [
            "other/user notes.txt",
            "srcx/near.py",
            "src/new.py",
            "src/pkg/deep.py",
        ]
        .map(PyStr::from)
        .to_vec();
        assert_eq!(
            untracked_to_take(
                &w.run_dir,
                &crate::git::fixture::git_at(&sub).unwrap(),
                &paths,
                COMMIT_TIMEOUT
            )
            .unwrap(),
            vec![PyStr::from("src/new.py"), PyStr::from("src/pkg/deep.py")]
        );
        assert_eq!(
            untracked_to_take(
                &w.run_dir,
                &crate::git::fixture::git_at(&w.ws).unwrap(),
                &paths,
                COMMIT_TIMEOUT
            )
            .unwrap(),
            paths
        );
    }
}
