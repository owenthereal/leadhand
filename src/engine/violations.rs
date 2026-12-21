//! Violations: what the shell does for `decide` when a worker changed what its dispatch guards,
//! or an implementer left something in the workspace (the Python `engine` module:
//! `_find_violation`, `_engine_writes`, `_violation_paths`, `_void`, `_restore_violation`,
//! `_ensure_clean`, `_finish_leftovers`; R14', R30, R33).
//!
//! - A check (review, rereview, verify) must leave the card tip, a clean workspace and every
//!   ref of the run as it found them; an implementer-side worker the run branch. A change is
//!   recorded `violation{stage: found}` before anything moves, so a crash part way still voids
//!   the result; it is then kept under `refs/leadhand/<run id>/violations/<n>` (with its
//!   siblings, and each moved ref's new tip on a ref of its own), put back, and recorded
//!   `restored`.
//! - Every ref outside the run's own (a replacement ref, the stash, a branch or tag that isn't
//!   the run's, any other) is shared by every worktree of the repository, so it may be the
//!   operator's (D21). Each dispatch's handback compares them with the snapshot taken when it
//!   was issued (`dispatches/<id>/refs.json`): in an unguarded run one that moved is a
//!   violation of the same kind, named in `shared_refs`, and kept as found; nothing here puts
//!   one back or keeps a ref for it. One under `refs/remotes/`, `refs/prefetch/`,
//!   `refs/heads/leadhand/` or `refs/leadhand/` voids nothing (`voids_nothing`, the owner's
//!   ruling B, including `refs/prefetch/`). In a guarded run
//!   the worker can't write them, so a move is left to `status` and the report, and voids
//!   nothing.
//! - A symbolic ref among the run's own refs compared, a dangling one included, is always a
//!   change (S1-R91), recorded as `ref:<target>`. Nothing here follows one: every `update-ref`
//!   passes `--no-deref`, a symbolic ref is removed only while it names the target recorded, and
//!   a keep ref is made only where no ref is (or, on a retry, left where it already holds its
//!   value).
//! - Before a check is dispatched and before the engine switches branches or rebases, whatever
//!   an implementer left (a dirty tree or index, HEAD off the branch tip, an operation in
//!   progress, untracked files it may sweep) is kept under
//!   `refs/leadhand/<run id>/leftovers/<n>` and cleared, as `violation{by: implementer}`. It
//!   voids nothing.
//!
//! - After an evidence result, the evidence base worktree must still be at the base commit with
//!   no tracked change; otherwise the result is void too (`violation{base_worktree}`), its moved
//!   HEAD kept on `refs/leadhand/<run id>/violations/<n>-base` and the base worktree put back.
//! - A tree something reads or runs must be its commit's checkout, byte for byte (H4, spec
//!   1.8), compared with a checkout made from the run's copy (`Copy::differences`); a path Git
//!   itself shows as changed is left to the rules above. At a check's handback a difference
//!   voids the check like any other change (`copy_differs`). Before a check is given the
//!   workspace, after the evidence reset, when a card's or a fix wave's tip is accepted and when
//!   the outcome's head is recorded (`copy_check`), it is recorded `violation{by: unattributed}`,
//!   which voids nothing. Either way each path is put back from the copy, never from the shared
//!   store, and the tree compared again: one still differing is an error, never passed over.
//!
//! Every Git call runs in the run's worktree (`Run::git`), or in the run's evidence base
//! worktree, never in the operator's checkout. The one exception is the refs outside the run,
//! read with Git admitted for the main tree, as `start` reads them: ref commands only, none
//! that reads or writes the checkout's files or index. Deciding what follows a void (a re-run,
//! the card parked at the cap, or the run ended blocked at a run-level cap) is `next`'s.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use super::cards::{Dispatch, Log, Run, by, heads, os};
use super::next::RunState;
use super::shell::{holding, recorded_tip};
use crate::dispatch::untracked_to_take;
use crate::error::{Error, Result};
use crate::git::cards::{
    branch_ref, card_branch_name, keep_ref, operation, ref_sha, ref_snapshot, refuse_symbolic_at,
    run_own, shared_refs, symbolic_target,
};
use crate::git::preserve::{
    checkout_top, detect_violation, lexists, preserve_and_restore, violation_paths,
};
use crate::git::workspace::{head, start_new_command};
use crate::git::{Copy, GIT_TIMEOUT, Git, Tree, split_nul, untracked_files};
use crate::launch::history::{GuardMode, marked, run_mode};
use crate::pytext::path_text;
use crate::state::events::{self, RefMove, given};
use crate::state::{Event, append_event};
use crate::store::{state_lock, write_json_atomic};
use crate::wire::{PyMap, PyStr};

/// `why` of a check violation whose dispatch a leadhand before 0.4.0 issued, in a run one
/// started: it has no snapshot of the refs outside the run, so they can't be compared, and the
/// attempt is voided as unaccounted (D21).
const NO_SNAPSHOT: &str =
    "issued by a leadhand before 0.4.0: refs outside the run could not be compared";

/// `by` of a violation no dispatch is charged with: a tree that differed from its commit's
/// checkout where no dispatch was handing it back (H4, `copy_check`). It voids nothing.
pub(crate) const UNATTRIBUTED: &str = "unattributed";

/// `by` of a Claude worker's own Git change that leadhand kept and undid at its handback
/// before committing the work itself (G5, `handback`): commits on top of the dispatch's start
/// tip on its branch, or a staged index. Kept on `refs/leadhand/<run id>/violations/kept-<n>`;
/// it voids nothing.
pub(crate) const KEPT: &str = "kept";

/// The run's ID, which every leadhand ref of the run is named under (`ctx.meta["run_id"]`).
pub(super) fn run_id(run: &Run) -> Result<&str> {
    run.run_id
        .as_deref()
        .ok_or_else(|| Error::msg("KeyError: 'run_id'"))
}

/// The Python's `KeyError` on a field a record lacks, as an error line (S2-R43).
fn key_error(field: &str) -> Error {
    Error::msg(format!("KeyError: '{field}'"))
}

// --------------------------------------------------------------------------
// A check's violation

/// Compares the workspace and the run's refs with what dispatch `d` recorded
/// (`_find_violation`), and the refs outside the run with the snapshot taken when it was issued
/// (`shared_ref_moves`, D21): the `found` record when its worker changed what the dispatch
/// guards, else `None`. Moves the engine recorded after the dispatch are its own, not the
/// worker's. A ref outside the run that moved counts only in an unguarded run (`run_mode`), and
/// there voids the attempt only outside the namespaces `voids_nothing` names; one there is
/// named in `shared_refs` only beside a change that voids. They are read in either mode, so a
/// ref leadhand can't read stops `next` in either. Nothing is recorded or
/// moved here; the one write is `detect_violation`'s, which clears an index flag that hid an
/// edit, as every check does.
pub(super) fn find_violation(
    run: &Run,
    log: &Log,
    d: &Dispatch,
) -> Result<Option<events::Violation>> {
    let req = d.req;
    let git = run.git()?;
    // `if req.get("expected_head")`: an empty head is none, as the Python's truthiness reads it.
    let v = match given(&req.expected_head).filter(|h| !h.is_empty()) {
        Some(expected) => {
            let branch = given(&req.expected_branch).cloned().unwrap_or_default();
            // A HEAD that names no commit cannot be compared. Where that is because the branch
            // the worker had checked out is a symbolic ref naming no branch, it is refused here,
            // naming it, before anything is recorded (S1-R100).
            if ref_sha(&git, os("HEAD"))?.is_none() {
                refuse_symbolic_at(&git, &branch_ref(&branch)?, Some(expected))?;
            }
            detect_violation(&git, expected, &branch)?
        }
        None => None,
    };
    let before = given(&req.refs).cloned().unwrap_or_default();
    let now = ref_snapshot(&git, &run.branch, run_id(run)?)?;
    let (latest, owned) = engine_writes(run, log, req.seq);
    let run_ref = run.run_ref();
    // An acceptance whose fast-forward happened but whose `accepted` is not recorded yet moved
    // the run branch to its target: the engine's move too.
    let targets: HashSet<Option<&str>> = log
        .events
        .iter()
        .filter_map(|e| match e {
            Event::AcceptStarted(a) if a.seq > req.seq => Some(a.target.as_deref()),
            _ => None,
        })
        .collect();
    // `sorted(names - owned)`: WTF-8 order is code point order.
    let names: BTreeSet<PyStr> = match given(&req.ref_scope) {
        Some(scope) if !scope.is_empty() => scope.iter().cloned().collect(),
        _ => before
            .0
            .iter()
            .map(|(k, _)| k.clone())
            .chain(now.0.iter().map(|(k, _)| k.clone()))
            .collect(),
    };
    let mut moved: PyMap<RefMove> = PyMap::default();
    for name in names.iter().filter(|name| !owned.contains(*name)) {
        let expected: Option<String> = match latest.get(name) {
            Some(value) => value.clone(),
            None => before.get(name).cloned().flatten(),
        };
        // A symbolic value is never put back (S1-R91): one recorded is read as no ref, so a
        // symbolic ref now always differs.
        let expected = expected.filter(|v| symbolic_target(v).is_none());
        let current = now.get(name).cloned();
        if *name == run_ref && targets.contains(&current.as_deref()) {
            continue;
        }
        if current != expected {
            moved.0.push((
                name.clone(),
                RefMove {
                    old: expected,
                    new: current,
                },
            ));
        }
    }
    // A run a leadhand before 0.4.0 started may have a dispatch that leadhand issued, with no
    // snapshot: nothing can be compared, so its attempt is void.
    let unsnapshotted = !marked(&log.events) && !lexists(&run.paths.dispatch_refs(d.id()));
    let mut shared = if unsnapshotted {
        PyMap::default()
    } else {
        shared_ref_moves(run, d)?
    };
    if run_mode(&log.events) == GuardMode::On {
        shared = PyMap::default();
    }
    let shared_voids = shared.0.iter().any(|(name, _)| !voids_nothing(name));
    // H4: compared only while HEAD still names the head the check was given; a moved HEAD is
    // put back first, and the restore compares again.
    let differs = match given(&req.expected_head).filter(|h| !h.is_empty()) {
        Some(expected) if ref_sha(&git, os("HEAD"))?.as_deref() == Some(expected.as_str()) => {
            copy_differs(
                &holding(run, &[expected])?,
                &run.tree(&run.ws)?,
                expected,
                false,
            )?
        }
        _ => Vec::new(),
    };
    if v.is_none() && moved.is_empty() && !shared_voids && differs.is_empty() && !unsnapshotted {
        return Ok(None);
    }
    let n = 1 + log
        .check_violations()
        .filter(|e| e.stage.as_deref() == Some("found"))
        .count();
    let saved_ref = PyStr::from(format!("refs/leadhand/{}/violations/{n}", run_id(run)?));
    let mut preserved: PyMap<PyStr> = PyMap::default();
    // A ref outside the run is kept as found, so nothing is kept for it.
    for (name, m) in &moved.0 {
        // Deleted: restoring it brings it back. Symbolic: it names a ref, no object to keep.
        if m.new
            .as_deref()
            .is_none_or(|v| symbolic_target(v).is_some())
        {
            continue;
        }
        let mut keep = saved_ref.clone();
        keep.push_str(&format!("-{}", ref_slug(name)));
        let (stem, mut k) = (keep.clone(), 1);
        while preserved.values().any(|kept| *kept == keep) {
            k += 1;
            keep = stem.clone();
            keep.push_str(&format!("-{k}"));
        }
        preserved.0.push((name.clone(), keep));
    }
    let hidden = v.as_ref().map(|v| v.hidden.clone()).unwrap_or_default();
    Ok(Some(events::Violation {
        stage: Some("found".into()),
        by: Some("check".into()),
        dispatch_id: Some(Some(d.id().to_string())),
        card: Some(req.card.clone()),
        dispatch_kind: Some(Some(d.kind().to_string())),
        n: Some(i64::try_from(n).unwrap_or(i64::MAX)),
        r#ref: v.is_some().then_some(saved_ref),
        paths: Some(Some(violation_paths(&git, v.as_ref())?)),
        head_moved: Some(Some(v.as_ref().is_some_and(|v| v.head_moved))),
        index_dirty: Some(Some(v.as_ref().is_some_and(|v| v.index_dirty))),
        expected_head: Some(given(&req.expected_head).cloned()),
        expected_branch: Some(given(&req.expected_branch).cloned()),
        refs: Some(Some(moved)),
        preserved: Some(Some(preserved)),
        hidden: (!hidden.is_empty()).then_some(Some(hidden)),
        copy_differs: (!differs.is_empty()).then_some(Some(differs)),
        shared_refs: (!shared.is_empty()).then_some(Some(shared)),
        why: unsnapshotted.then(|| Some(PyStr::from(NO_SNAPSHOT))),
        ..events::Violation::default()
    }))
}

/// The `found` record of a Claude handback whose worker's own Git changes can't be undone
/// safely (G5): history rewritten below `tip`, a Git operation in progress, another branch than
/// `branch` or a detached HEAD. It is `find_violation`'s for the dispatch as though it had been
/// given `tip` on `branch` to leave as it found them (the run's own refs and the refs outside
/// the run compared as at any handback), and always keeps the workspace on its
/// `violations/<n>` ref, so the restore puts the branch back at `tip` from what it saved.
/// Nothing is recorded or moved here.
pub(super) fn handback_found(
    run: &Run,
    log: &Log,
    d: &Dispatch,
    tip: &str,
    branch: &PyStr,
) -> Result<events::Violation> {
    let mut req = d.req.clone();
    req.expected_head = Some(Some(tip.to_string()));
    req.expected_branch = Some(Some(branch.clone()));
    let given_tip = Dispatch { req: &req, ..*d };
    let found = find_violation(run, log, &given_tip)?;
    let n = 1 + log
        .check_violations()
        .filter(|e| e.stage.as_deref() == Some("found"))
        .count();
    let saved_ref = PyStr::from(format!("refs/leadhand/{}/violations/{n}", run_id(run)?));
    let mut found = found.unwrap_or_else(|| events::Violation {
        stage: Some("found".into()),
        by: Some("check".into()),
        dispatch_id: Some(Some(d.id().to_string())),
        card: Some(req.card.clone()),
        dispatch_kind: Some(Some(d.kind().to_string())),
        n: Some(i64::try_from(n).unwrap_or(i64::MAX)),
        paths: Some(Some(Vec::new())),
        head_moved: Some(Some(false)),
        index_dirty: Some(Some(false)),
        expected_head: Some(Some(tip.to_string())),
        expected_branch: Some(Some(branch.clone())),
        refs: Some(Some(PyMap::default())),
        preserved: Some(Some(PyMap::default())),
        ..events::Violation::default()
    });
    found.r#ref = Some(saved_ref);
    let git = run.git()?;
    if let Some(op) = operation(&git)? {
        found.operation = Some(Some(op.to_string()));
    }
    if log.integration_of(d).is_some() {
        // An open integration's checkout holds new files in no commit (E4): the ones its
        // replay wrote and the worker's. They are kept with the rest and removed, so the
        // replay written again starts from the run tip's checkout.
        let paths = untracked_files(&git).map_err(Error::from)?;
        let loose = untracked_to_take(&run.root, &git, &paths, GIT_TIMEOUT)?;
        found.untracked = (!loose.is_empty()).then_some(Some(loose));
    }
    Ok(found)
}

/// The paths the index of `git`'s workspace changes from `tip`, sorted: what a Claude worker's
/// own commits on top of it and its staged changes hold together (G5).
pub(super) fn staged_paths(git: &Git, tip: &str) -> Result<Vec<PyStr>> {
    let out = git.run(&[
        os("diff"),
        os("--cached"),
        os("--name-only"),
        os("-z"),
        os("--no-renames"),
        os("--no-ext-diff"),
        os(tip),
        os("--"),
    ])?;
    let mut paths: Vec<PyStr> = split_nul(&out)
        .iter()
        .map(|p| PyStr::from_os(OsStr::from_bytes(p)))
        .collect();
    paths.sort();
    Ok(paths)
}

/// Whether a ref outside the run that moved during an unguarded attempt voids nothing (D21,
/// the owner's ruling B), decided by its name alone, never by who moved it: one under
/// `refs/remotes/` (a fetch, an editor's or cron's among them), `refs/prefetch/` (Git's
/// background maintenance's prefetch), `refs/heads/leadhand/` or
/// `refs/leadhand/` (another run's branches and records; this run's own never reach here). No
/// honest worker puts its work there, and fetches, maintenance and other runs move them while
/// a worker runs. It is kept as found and reported as any is (`status`, the report); a `found`
/// record for a change that voids names it too. Every other ref outside the run voids the
/// attempt.
pub(crate) fn voids_nothing(name: &PyStr) -> bool {
    let name = name.as_wtf8();
    [
        b"refs/remotes/".as_slice(),
        b"refs/prefetch/",
        b"refs/heads/leadhand/",
        b"refs/leadhand/",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
}

/// Git admitted for the run's main tree (Task 9's selection), where `start` reads the refs
/// outside the run: they are read there.
fn main_git(run: &Run) -> Result<Git> {
    Git::in_tree(&run.tree(&run.repo)?)
}

/// `dispatches/<id>/refs.json` (`RunPaths::dispatch_refs`): every ref outside the run's own,
/// with what it held, when the dispatch was issued.
#[derive(serde::Serialize, serde::Deserialize)]
struct SharedRefs {
    refs: PyMap<String>,
}

/// Writes dispatch `dispatch_id`'s snapshot of the refs outside the run (D21), before its
/// `dispatch_requested` is appended. A crash before the event leaves one the next try rewrites,
/// as no worker has started for it.
pub(super) fn snapshot_shared_refs(run: &Run, dispatch_id: &str) -> Result<()> {
    let refs = shared_refs(&main_git(run)?, &run.branch, run_id(run)?)?;
    let path = run.paths.dispatch_refs(dispatch_id);
    let dir = path.parent().unwrap_or(&run.paths.root);
    std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    write_json_atomic(&path, &SharedRefs { refs })
}

/// Each ref outside the run's own that differs from dispatch `d`'s snapshot (D21), in byte
/// order of its name, with what it held then and what it holds now (`None`: no ref). A symbolic
/// one is compared by its target, as recorded, and never followed. A snapshot that is missing
/// or unreadable is an error naming it, with the command that starts a new run of the deck:
/// nothing then shows which of those refs the worker moved.
fn shared_ref_moves(run: &Run, d: &Dispatch) -> Result<PyMap<RefMove>> {
    let path = run.paths.dispatch_refs(d.id());
    let unusable = |why: String| {
        let fix = start_new_command(&run.meta, &crate::testing::self_path());
        Error::msg(format!(
            "{}: the snapshot of the refs outside the run taken when {} was issued {why}, so \
             nothing shows which of them its worker moved; start a new run of the deck with:",
            crate::paths::shown_absolute(&path).display(),
            d.id()
        ))
        .with_fix(fix.to_string_lossy().into_owned())
    };
    let bytes = std::fs::read(&path).map_err(|e| unusable(format!("can't be read ({e})")))?;
    let then: SharedRefs =
        serde_json::from_slice(&bytes).map_err(|e| unusable(format!("is not one ({e})")))?;
    let now = shared_refs(&main_git(run)?, &run.branch, run_id(run)?)?;
    let names: BTreeSet<&PyStr> = then.refs.0.iter().chain(&now.0).map(|(n, _)| n).collect();
    let mut moves = PyMap::default();
    for name in names {
        let (old, new) = (then.refs.get(name).cloned(), now.get(name).cloned());
        if old != new {
            moves.0.push((name.clone(), RefMove { old, new }));
        }
    }
    Ok(moves)
}

/// A 0.3.0 record's `replace_refs` line read back: `None` unless it is two object IDs, the new
/// one or a symbolic ref's `ref:<target>`, and a ref under `refs/replace/`, so nothing outside
/// that namespace is ever named or kept from it.
fn parse_replace_line(line: &PyStr) -> Option<(PyStr, RefMove)> {
    let id = |raw: &[u8]| -> Option<Option<String>> {
        let well_formed = matches!(raw.len(), 40 | 64)
            && raw.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        let text = std::str::from_utf8(raw).ok().filter(|_| well_formed)?;
        Some(text.bytes().any(|b| b != b'0').then(|| text.to_string()))
    };
    let new_side = |raw: &[u8]| -> Option<Option<String>> {
        let text = std::str::from_utf8(raw).ok();
        match text.and_then(symbolic_target) {
            Some("") => None,
            Some(_) => Some(text.map(str::to_string)),
            None => id(raw),
        }
    };
    let mut parts = line.as_wtf8().splitn(3, |b| *b == b' ');
    let (old, new) = (id(parts.next()?)?, new_side(parts.next()?)?);
    let name = PyStr::from_wtf8(parts.next()?.to_vec())?;
    let under = name
        .as_wtf8()
        .strip_prefix(b"refs/replace/")
        .is_some_and(|rest| !rest.is_empty());
    under.then_some((name, RefMove { old, new }))
}

/// The refs outside the run a `found` record names, for the reason a person reads when the cap
/// is reached (S1-R90): its `shared_refs` but those that void nothing (`voids_nothing`), which
/// are never a cause, and a 0.3.0 record's `replace_refs` (a line that is not one is left out).
pub(super) fn outside_ref_names(v: &events::Violation) -> Vec<PyStr> {
    given(&v.shared_refs)
        .into_iter()
        .flat_map(|m| m.0.iter().map(|(name, _)| name.clone()))
        .filter(|name| !voids_nothing(name))
        .chain(
            given(&v.replace_refs)
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .filter_map(parse_replace_line)
                .map(|(name, _)| name),
        )
        .collect()
}

/// The replacement refs a 0.3.0 `found` record lists, read back, for the refs its `preserved`
/// keeps their objects on: an error for a line that is not one, so nothing is kept from a
/// record leadhand did not write.
fn recorded_replacements(found: &events::Violation) -> Result<PyMap<RefMove>> {
    let lines = given(&found.replace_refs)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut out = PyMap::default();
    for line in lines {
        let parsed = parse_replace_line(line).ok_or_else(|| {
            Error::msg(format!(
                "violation record: invalid replace_refs line {}",
                line.repr()
            ))
        })?;
        out.0.push(parsed);
    }
    Ok(out)
}

/// A ref's name as a keep ref's suffix: `refs/` dropped, every run of characters but ASCII
/// letters, digits and `_` one `-`, and `-` trimmed at either end; `ref` when nothing is left
/// (`re.sub(r"[^A-Za-z0-9_]+", "-", name.removeprefix("refs/")).strip("-") or "ref"`). A
/// character outside ASCII is all bytes of 0x80 and above in WTF-8, so a byte-wise run is a
/// run of characters.
fn ref_slug(name: &PyStr) -> String {
    let bytes = name.as_wtf8();
    let rest = bytes.strip_prefix(b"refs/").unwrap_or(bytes);
    let mut out = String::new();
    let mut in_run = false;
    for &b in rest {
        if b.is_ascii_alphanumeric() || b == b'_' {
            out.push(char::from(b));
            in_run = false;
        } else if !in_run {
            out.push('-');
            in_run = true;
        }
    }
    match out.trim_matches('-') {
        "" => "ref".to_string(),
        slug => slug.to_string(),
    }
}

/// What the engine itself recorded moving after event `after` (`_engine_writes`): branch →
/// the value it last set, and the leadhand refs it wrote (owned outright).
fn engine_writes(
    run: &Run,
    log: &Log,
    after: u64,
) -> (HashMap<PyStr, Option<String>>, HashSet<PyStr>) {
    let mut latest: HashMap<PyStr, Option<String>> = HashMap::new();
    let mut owned: HashSet<PyStr> = HashSet::new();
    for e in log.events.iter().filter(|e| e.seq() > after) {
        match e {
            Event::Accepted(a) => {
                latest.insert(run.run_ref(), a.sha.clone());
            }
            Event::CardCut(c) => {
                if let Some(branch) = c.branch.as_ref().filter(|b| !b.is_empty()) {
                    latest.insert(heads(branch), c.base.clone());
                }
            }
            Event::Rebased(r) => {
                if let Some(card) = &r.card {
                    let branch = card_branch_name(&run.branch, &card.text().lossy());
                    latest.insert(heads(&branch), r.tip.clone());
                }
            }
            Event::IntegrationStarted(i) => {
                if let Some(keep) = i.keep.as_ref().filter(|k| !k.is_empty()) {
                    owned.insert(keep.clone());
                }
            }
            Event::Violation(v) => {
                if let Some(r) = v.r#ref.as_ref().filter(|r| !r.is_empty()) {
                    for suffix in ["", "-branch", "-autostash"] {
                        let mut name = r.clone();
                        name.push_str(suffix);
                        owned.insert(name);
                    }
                }
                if let Some(preserved) = given(&v.preserved) {
                    owned.extend(preserved.values().cloned());
                }
                if v.stage.as_deref() == Some("found") && by(v) == "implementer" {
                    let branch = given(&v.expected_branch).cloned().unwrap_or_default();
                    latest.insert(heads(&branch), given(&v.expected_head).cloned());
                } else if v.stage.as_deref() == Some("found") {
                    for (name, m) in given(&v.refs).map(|r| r.0.as_slice()).unwrap_or_default() {
                        latest.insert(name.clone(), m.old.clone());
                    }
                }
            }
            _ => {}
        }
    }
    (latest, owned)
}

/// `_void`'s I/O for a check dispatch whose worker changed what it guards: records the `found`
/// violation `decide` found (when it is new), then, unless one is recorded, keeps what the
/// worker changed and puts it back (`_restore_violation`) and records `restored`. Repeat-safe
/// after a crash between the two phases.
pub(super) fn void(run: &Run, dispatch_id: &str, found: Option<events::Violation>) -> Result<()> {
    if let Some(found) = found {
        append_event(&run.paths, Event::Violation(found))?;
    }
    let log = Log::read(&run.paths)?;
    let d = log
        .dispatch(Some(dispatch_id))
        .ok_or_else(|| Error::msg(format!("no dispatch {dispatch_id} was requested")))?;
    let mine: Vec<&events::Violation> = log
        .check_violations()
        .filter(|v| given(&v.dispatch_id).map(String::as_str) == Some(dispatch_id))
        .collect();
    let Some(found) = mine.iter().find(|v| v.stage.as_deref() == Some("found")) else {
        return Err(Error::msg("StopIteration"));
    };
    if mine.iter().any(|v| v.stage.as_deref() == Some("restored")) {
        return Ok(());
    }
    if found.base_worktree.is_some() {
        // An evidence worker that changed the base worktree.
        return restore_base(run, found);
    }
    let preserved = given(&found.preserved)
        .cloned()
        .ok_or_else(|| key_error("preserved"))?;
    let (saved, siblings) = restore_violation(run, found, &preserved)?;
    append_event(
        &run.paths,
        Event::Violation(events::Violation {
            stage: Some("restored".into()),
            by: Some("check".into()),
            dispatch_id: Some(Some(dispatch_id.to_string())),
            card: Some(d.req.card.clone()),
            n: found.n,
            r#ref: found.r#ref.clone(),
            saved: Some(saved),
            siblings: Some(Some(siblings)),
            preserved: Some(Some(preserved)),
            ..events::Violation::default()
        }),
    )?;
    Ok(())
}

/// Keeps every moved ref's new tip (and, for a 0.3.0 record, each added or changed replacement
/// ref's object) and the workspace on side refs, then puts the workspace and the run's own refs
/// back (`_restore_violation`). A ref outside the run, a replacement ref included, is never put
/// back (D21): one the record lists among `refs` is an error, before anything is written.
/// Repeat-safe after a crash at any point. The saved commit and the siblings it set.
fn restore_violation(
    run: &Run,
    found: &events::Violation,
    preserved: &PyMap<PyStr>,
) -> Result<(Option<String>, Vec<PyStr>)> {
    let git = run.git()?;
    let refs = given(&found.refs).ok_or_else(|| key_error("refs"))?;
    let id = run_id(run)?;
    let own = run_own(&run.branch, id)?;
    for (name, _) in &refs.0 {
        if !own(name.to_os()?.as_bytes()) {
            return Err(Error::msg(format!(
                "violation record: {} is not one of the run's own refs; leadhand puts back \
                 only those",
                name.shown()
            )));
        }
    }
    let replaced = recorded_replacements(found)?;
    for (name, keep) in &preserved.0 {
        let new = refs
            .get(name)
            .or_else(|| replaced.get(name))
            .ok_or_else(|| Error::msg(format!("KeyError: {}", name.repr())))?
            .new
            .clone()
            .unwrap_or_default();
        keep_ref(&git, keep, &new, "leadhand: preserve a ref a worker moved")?;
    }
    let (mut saved, mut siblings) = (None, Vec::new());
    if let Some(saved_ref) = found.r#ref.as_ref().filter(|r| !r.is_empty()) {
        let expected_head = given(&found.expected_head).cloned().unwrap_or_default();
        let expected_branch = given(&found.expected_branch).cloned().unwrap_or_default();
        // Before HEAD is read, which a symbolic branch naming no branch leaves naming no commit
        // (S1-R100); `preserve_and_restore` refuses it too.
        refuse_symbolic_at(&git, &branch_ref(&expected_branch)?, Some(&expected_head))?;
        // The untracked files the record names (an integration's void, `handback_found`) are
        // kept with the rest and removed; Git names them from the checkout's top.
        let top = checkout_top(&git, &run.ws);
        let loose: Vec<PyStr> = given(&found.untracked)
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter(|p| p.to_os().is_ok_and(|rel| lexists(&top.join(rel))))
            .cloned()
            .collect();
        // An operation left in progress is cleared with the rest, whatever else it shows (G5).
        if detect_violation(&git, &expected_head, &expected_branch)?.is_some()
            || operation(&git)?.is_some()
            || !loose.is_empty()
        {
            saved = Some(preserve_and_restore(
                &git,
                saved_ref,
                &expected_head,
                &expected_branch,
                &loose,
            )?);
        }
        let now = ref_snapshot(&git, &run.branch, id)?;
        saved = saved.or_else(|| now.get(saved_ref).cloned());
        siblings = present_siblings(saved_ref, &now);
    }
    // H4: with the workspace back on its head, whatever still isn't that commit's checkout is
    // put back from the copy (what the record lists, and what a moved HEAD hid from it).
    let tree_changed = found.r#ref.as_ref().is_some_and(|r| !r.is_empty());
    if tree_changed || given(&found.copy_differs).is_some_and(|p| !p.is_empty()) {
        let expected_head = given(&found.expected_head).cloned().unwrap_or_default();
        put_back_from_copy(run, &run.ws, &expected_head, false, None)?;
    }
    put_back(&git, refs, &ref_snapshot(&git, &run.branch, id)?, found)?;
    Ok((saved, siblings))
}

/// Puts each ref of `moved` back to its old value, as `now` lists the refs: one already back
/// is left; one changed again since the violation was found is an error, for a person to put
/// back. Nothing is followed (S1-R91): every `update-ref` passes `--no-deref`, and a ref the
/// worker made symbolic is removed only while it names the recorded target
/// (`symref-delete`), then made again at its old value only where no ref is. Git takes one
/// update of a ref per transaction, so these are two: after a crash between them the ref is
/// gone, and the next try makes it.
fn put_back(
    git: &Git,
    moved: &PyMap<RefMove>,
    now: &PyMap<String>,
    found: &events::Violation,
) -> Result<()> {
    for (name, m) in &moved.0 {
        let current = now.get(name);
        if current == m.old.as_ref() {
            continue;
        }
        let target = m.new.as_deref().and_then(symbolic_target);
        let removed = target.is_some() && current.is_none();
        if current != m.new.as_ref() && !removed {
            let shown = |s: Option<&String>| s.map_or_else(|| "None".to_string(), String::clone);
            return Err(Error::msg(format!(
                "{} changed again after the violation by {} (recorded {}, now {}); restore it \
                 by hand",
                name.shown(),
                given(&found.dispatch_id).map_or("None", String::as_str),
                shown(m.new.as_ref()),
                shown(current)
            )));
        }
        let name_os = name.to_os()?;
        if let Some(target) = target {
            if !removed {
                let mut line = b"symref-delete ".to_vec();
                line.extend_from_slice(name_os.as_bytes());
                line.push(0);
                line.extend_from_slice(target.as_bytes());
                line.push(0);
                git.run_input(
                    &[
                        os("update-ref"),
                        os("-m"),
                        os("leadhand: remove a symbolic ref a worker made"),
                        os("--no-deref"),
                        os("--stdin"),
                        os("-z"),
                    ],
                    &line,
                )?;
            }
            if let Some(old) = &m.old {
                // Made only where no ref is.
                git.run(&[
                    os("update-ref"),
                    os("-m"),
                    os("leadhand: restore a ref a worker moved"),
                    os("--no-deref"),
                    &name_os,
                    os(old),
                    os(""),
                ])?;
            }
            continue;
        }
        let current = current.cloned().unwrap_or_default();
        match &m.old {
            None => git.run(&[
                os("update-ref"),
                os("-m"),
                os("leadhand: remove a ref a worker created"),
                os("--no-deref"),
                os("-d"),
                &name_os,
                os(&current),
            ])?,
            // The moved value is the expected current value: a ref changed meanwhile is not
            // overwritten.
            Some(old) => git.run(&[
                os("update-ref"),
                os("-m"),
                os("leadhand: restore a ref a worker moved"),
                os("--no-deref"),
                &name_os,
                os(old),
                os(&current),
            ])?,
        };
    }
    Ok(())
}

// --------------------------------------------------------------------------
// A tree that isn't its commit's checkout (H4)

/// The paths in `tree` whose bytes or mode differ from a checkout of `sha` made from the run's
/// copy (`Copy::differences`; with `pristine`, anything else in the folder too), but for those
/// Git itself shows as changed against HEAD, which the other rules keep and clear.
fn copy_differs(copy: &Copy, tree: &Tree, sha: &str, pristine: bool) -> Result<Vec<PyStr>> {
    let shown = Git::in_tree(tree)?.run(&[
        os("diff"),
        os("--name-only"),
        os("-z"),
        os("--no-renames"),
        os("--no-ext-diff"),
        os("HEAD"),
        os("--"),
    ])?;
    let visible: HashSet<PyStr> = split_nul(&shown)
        .iter()
        .map(|p| PyStr::from_os(OsStr::from_bytes(p)))
        .collect();
    Ok(copy
        .differences(sha, tree, pristine)?
        .into_iter()
        .filter(|p| !visible.contains(p))
        .collect())
}

/// Puts back from the run's copy whatever in the tree at `path` isn't `sha`'s checkout (as
/// `copy_differs` lists it), then compares again. An error, with nothing put back, unless the
/// tree's HEAD names `sha`; an error too for a path still differing afterwards, never passed
/// over. With `only`, restore and verify just those paths, leaving any other differences
/// for the evidence reset's comparison to record.
pub(super) fn put_back_from_copy(
    run: &Run,
    path: &Path,
    sha: &str,
    pristine: bool,
    only: Option<&[PyStr]>,
) -> Result<()> {
    let tree = run.tree(path)?;
    let at = ref_sha(&Git::in_tree(&tree)?, os("HEAD"))?;
    if at.as_deref() != Some(sha) {
        return Err(Error::msg(format!(
            "{}: HEAD is at {}, not {sha}, so it can't be put back as that commit's checkout; \
             put it back by hand",
            path.display(),
            at.as_deref().unwrap_or("no commit")
        )));
    }
    let copy = holding(run, &[sha])?;
    let listed = only.map(|paths| paths.iter().collect::<HashSet<_>>());
    let differences = || -> Result<Vec<PyStr>> {
        let mut paths = copy_differs(&copy, &tree, sha, pristine)?;
        if let Some(listed) = &listed {
            paths.retain(|p| listed.contains(p));
        }
        Ok(paths)
    };
    let differs = differences()?;
    if differs.is_empty() {
        return Ok(());
    }
    copy.restore(sha, &tree, &differs)?;
    let left = differences()?;
    if !left.is_empty() {
        return Err(Error::msg(format!(
            "{} still differs from {sha} in leadhand's copy after it was put back: {}",
            path.display(),
            PyStr::join(&left, ", ").shown()
        )));
    }
    refresh_index(&tree, &differs)
}

/// After a restore: records in the tree's own index the stat of each path put back whose
/// entry is still HEAD's and whose bytes Git reads back as that entry (`update-index`). Git
/// reads a file whose size changed as modified until its stat is recorded, even when its bytes
/// clean to the same blob. A path Git reads otherwise is left as Git shows it, for the other
/// rules; nothing is staged.
fn refresh_index(tree: &Tree, paths: &[PyStr]) -> Result<()> {
    let git = Git::in_tree(tree)?;
    let mut wanted = HashSet::new();
    for p in paths {
        wanted.insert(p.to_os()?.as_bytes().to_vec());
    }
    let staged = git.run(&[os("ls-files"), os("--stage"), os("-z")])?;
    let changed = git.run(&[
        os("diff"),
        os("--cached"),
        os("--name-only"),
        os("-z"),
        os("--no-renames"),
        os("--no-ext-diff"),
        os("HEAD"),
        os("--"),
    ])?;
    let changed: HashSet<Vec<u8>> = split_nul(&changed).into_iter().collect();
    let mut refresh = Vec::new();
    // `<mode> <blob> <stage>\t<path>`; a path in conflict (stage 1 to 3), and a submodule, is
    // left.
    for record in split_nul(&staged) {
        let Some(tab) = record.iter().position(|b| *b == b'\t') else {
            return Err(Error::msg("git ls-files: unexpected output"));
        };
        let (meta, name) = (&record[..tab], &record[tab + 1..]);
        let fields: Vec<&[u8]> = meta.split(|b| *b == b' ').collect();
        let [mode, blob, b"0"] = fields.as_slice() else {
            continue;
        };
        if !wanted.contains(name) || changed.contains(name) || *mode == b"160000" {
            continue;
        }
        // A symlink's blob is its target, which the comparison found to be the commit's; a
        // file's bytes are read back through the tree's own settings, as Git reads them.
        if *mode != b"120000" {
            let mut at = b"--path=".to_vec();
            at.extend_from_slice(name);
            let read = git.run(&[
                os("hash-object"),
                OsStr::from_bytes(&at),
                os("--"),
                OsStr::from_bytes(name),
            ])?;
            if read.trim_ascii_end() != *blob {
                continue;
            }
        }
        refresh.extend_from_slice(name);
        refresh.push(0);
    }
    if !refresh.is_empty() {
        git.run_input(&[os("update-index"), os("-z"), os("--stdin")], &refresh)?;
    }
    Ok(())
}

/// H4 where no dispatch hands the tree back (spec 1.8): before a check is given the workspace,
/// after the evidence reset (`base`: the tree is the evidence base worktree, compared whole,
/// ignored files included), when a card's or a fix wave's tip is accepted, and when the
/// outcome's head is recorded. When the tree at `path` has HEAD at `sha` and differs from that
/// commit's checkout made from the run's copy (`copy_differs`), records
/// `violation{stage: found, by: unattributed}` naming the paths, puts the tree back from the
/// copy, and records `restored`. It voids nothing. A tree whose HEAD names another commit is
/// not compared here. A `found` recorded without its `restored` (a crash came between) is
/// finished first. Whether anything was found.
pub(super) fn copy_check(
    run: &Run,
    path: &Path,
    sha: &str,
    base: bool,
    why: &PyStr,
) -> Result<bool> {
    finish_unattributed(run)?;
    let tree = run.tree(path)?;
    if ref_sha(&Git::in_tree(&tree)?, os("HEAD"))?.as_deref() != Some(sha) {
        return Ok(false);
    }
    let differs = copy_differs(&holding(run, &[sha])?, &tree, sha, base)?;
    if differs.is_empty() {
        return Ok(false);
    }
    let n = 1 + Log::read(&run.paths)?
        .violations()
        .filter(|e| by(e) == UNATTRIBUTED && e.stage.as_deref() == Some("found"))
        .count();
    let found = events::Violation {
        stage: Some("found".into()),
        by: Some(UNATTRIBUTED.into()),
        n: Some(i64::try_from(n).unwrap_or(i64::MAX)),
        expected_head: Some(Some(sha.to_string())),
        base_worktree: base.then(|| Some(path_text(path))),
        why: Some(Some(why.clone())),
        copy_differs: Some(Some(differs)),
        ..events::Violation::default()
    };
    append_event(&run.paths, Event::Violation(found))?;
    finish_unattributed(run)?;
    Ok(true)
}

/// H4 before a check is given a tree: the run's worktree before a card's or a run-level check
/// (`base` false), or the evidence base worktree after its reset (`base` true, `path` that
/// worktree, compared whole), each against `sha`, the commit the check examines. The leftovers
/// clearing, or the reset, has just put HEAD there, so a HEAD that names anything else is an
/// error, never a skip: the check would be handed a tree nobody compared. Nothing is recorded
/// then. Otherwise `copy_check`.
pub(super) fn copy_check_before_check(
    run: &Run,
    path: &Path,
    sha: &str,
    base: bool,
    why: &PyStr,
) -> Result<bool> {
    let at = ref_sha(&Git::in_tree(&run.tree(path)?)?, os("HEAD"))?;
    if at.as_deref() != Some(sha) {
        return Err(Error::msg(format!(
            "{}: HEAD is at {}, not {sha}, the commit the check examines ({}); it moved after \
             the tree was {}, so the tree can't be compared with that commit's checkout. Put \
             HEAD back, then run next again",
            path.display(),
            at.as_deref().unwrap_or("no commit"),
            why.shown(),
            if base { "reset" } else { "cleared" },
        )));
    }
    copy_check(run, path, sha, base, why)
}

/// Puts back and records `restored` for every `unattributed` violation recorded `found` and not
/// yet restored. Repeat-safe: a path already put back is its checkout again. A tree whose HEAD
/// has moved since is an error, for a person to put back.
fn finish_unattributed(run: &Run) -> Result<()> {
    let log = Log::read(&run.paths)?;
    let mine: Vec<&events::Violation> =
        log.violations().filter(|v| by(v) == UNATTRIBUTED).collect();
    let restored: HashSet<Option<i64>> = mine
        .iter()
        .filter(|v| v.stage.as_deref() == Some("restored"))
        .map(|v| v.n)
        .collect();
    for f in mine
        .iter()
        .filter(|v| v.stage.as_deref() == Some("found") && !restored.contains(&v.n))
    {
        let sha = given(&f.expected_head)
            .cloned()
            .ok_or_else(|| key_error("expected_head"))?;
        let base = given(&f.base_worktree).filter(|p| !p.is_empty());
        let path = match base {
            Some(p) => PathBuf::from(p.to_os()?),
            None => run.ws.clone(),
        };
        put_back_from_copy(run, &path, &sha, base.is_some(), None)?;
        append_event(
            &run.paths,
            Event::Violation(events::Violation {
                stage: Some("restored".into()),
                by: Some(UNATTRIBUTED.into()),
                n: f.n,
                expected_head: Some(Some(sha)),
                base_worktree: f.base_worktree.clone(),
                copy_differs: f.copy_differs.clone(),
                ..events::Violation::default()
            }),
        )?;
    }
    Ok(())
}

/// What the operator's acknowledgment (D27) does for a check it lets go on, whatever the run's
/// ending: what `next` does at any handback (H4, R14'), done now. A change of its worker's to
/// what dispatch `d` guards, found now (`find_violation`, and for evidence `base_violation`),
/// or recorded and not restored yet, is recorded, kept and undone (`void`), so the result is
/// void as `next` would make it. Nothing for a dispatch that guards nothing, or whose change is
/// restored already.
pub(super) fn restore_check(run: &Run, log: &Log, d: &Dispatch) -> Result<()> {
    if d.req.refs.is_none() {
        return Ok(());
    }
    let mine: Vec<&events::Violation> = log
        .check_violations()
        .filter(|v| given(&v.dispatch_id).map(String::as_str) == Some(d.id()))
        .collect();
    if mine.is_empty() {
        let found = match find_violation(run, log, d)? {
            None if d.kind() == "evidence" => base_violation(run, log, d)?,
            found => found,
        };
        return match found {
            Some(found) => void(run, d.id(), Some(found)),
            None => Ok(()),
        };
    }
    let stage = |s: &str| mine.iter().any(|v| v.stage.as_deref() == Some(s));
    if stage("found") && !stage("restored") {
        return void(run, d.id(), None);
    }
    Ok(())
}

// --------------------------------------------------------------------------
// The evidence base worktree

/// After an evidence result, whether the base worktree is still at the base commit with no
/// tracked change (`_base_violation`'s check): the `found` record to void the result with when
/// it is not, else `None`. Nothing is recorded here; an edit hidden behind an index flag shows
/// again (the flag is cleared), as every check does. A moved HEAD is to be kept on
/// `refs/leadhand/<run id>/violations/<n>-base`.
pub(super) fn base_violation(
    run: &Run,
    log: &Log,
    d: &Dispatch,
) -> Result<Option<events::Violation>> {
    let req = d.req;
    let path = super::gates::base_worktree_at(run, d);
    let base = &run.base_sha;
    let git = Git::in_tree(&run.tree(&path)?)?;
    let (hidden, now, dirty) = base_state(&git, &path)?;
    // H4, as at a check's handback: what the evidence worker built and Git ignores is not
    // compared here (the next reset cleans it, and compares the whole folder).
    let differs = if now.as_deref() == Some(base.as_str()) {
        copy_differs(&holding(run, &[base])?, &run.tree(&path)?, base, false)?
    } else {
        Vec::new()
    };
    if now.as_deref() == Some(base.as_str())
        && dirty.is_empty()
        && hidden.is_empty()
        && differs.is_empty()
    {
        return Ok(None);
    }
    let n = 1 + log
        .check_violations()
        .filter(|e| e.stage.as_deref() == Some("found"))
        .count();
    let keep = PyStr::from(format!(
        "refs/leadhand/{}/violations/{n}-base",
        run_id(run)?
    ));
    let moved = now.as_deref() != Some(base.as_str());
    let mut preserved = PyMap::default();
    if now.is_some() && moved {
        preserved.0.push((PyStr::from("base"), keep));
    }
    Ok(Some(events::Violation {
        stage: Some("found".into()),
        by: Some("check".into()),
        dispatch_id: Some(Some(d.id().to_string())),
        card: Some(None),
        dispatch_kind: Some(Some(d.kind().to_string())),
        n: Some(i64::try_from(n).unwrap_or(i64::MAX)),
        r#ref: None,
        base_worktree: Some(Some(path_text(&path))),
        base_head: Some(now),
        paths: Some(Some(dirty)),
        head_moved: Some(Some(moved)),
        index_dirty: Some(Some(false)),
        expected_head: Some(given(&req.expected_head).cloned()),
        expected_branch: Some(given(&req.expected_branch).cloned()),
        refs: Some(Some(PyMap::default())),
        preserved: Some(Some(preserved)),
        copy_differs: (!differs.is_empty()).then_some(Some(differs)),
        ..events::Violation::default()
    }))
}

/// The base worktree's hidden entries (now cleared), HEAD and changed tracked paths, as
/// `_base_violation` reads them (`status --porcelain` lines from their fourth character on,
/// sorted). An error, with nothing read or unhidden, unless the folder is its own Git top
/// (S2-R54): one whose `.git` is gone lies inside the operator's checkout, whose index
/// entries Git would unhide.
fn base_state(git: &Git, path: &Path) -> Result<(Vec<PyStr>, Option<String>, Vec<PyStr>)> {
    if !std::fs::symlink_metadata(path.join(".git")).is_ok_and(|m| m.file_type().is_file()) {
        return Err(Error::msg(format!(
            "the evidence base worktree {} is not a worktree top",
            path.display()
        )));
    }
    let hidden = crate::git::unhide_index_entries(git)?;
    let (now, dirty) = crate::git::base_worktree::head_and_status(git)?;
    Ok((hidden, Some(now), dirty))
}

/// Keeps the base HEAD an evidence worker moved on its ref, puts the base worktree back (and
/// what the violation lists under `copy_differs` from the run's copy, H4) and records
/// `restored` (`_restore_base`). Repeat-safe: after a crash in between, `void` calls it again.
fn restore_base(run: &Run, found: &events::Violation) -> Result<()> {
    let preserved = given(&found.preserved).cloned().unwrap_or_default();
    let base_head = given(&found.base_head).cloned();
    if let (Some(keep), Some(head)) = (
        preserved
            .get(&PyStr::from("base"))
            .filter(|k| !k.is_empty()),
        base_head.as_ref().filter(|h| !h.is_empty()),
    ) {
        keep_ref(
            &run.git()?,
            keep,
            head,
            "leadhand: keep a base worktree a verifier moved",
        )?;
    }
    let listed = given(&found.copy_differs)
        .map(Vec::as_slice)
        .unwrap_or_default();
    super::gates::base_worktree(run, listed)?;
    let preserved = given(&found.preserved)
        .cloned()
        .ok_or_else(|| key_error("preserved"))?;
    append_event(
        &run.paths,
        Event::Violation(events::Violation {
            stage: Some("restored".into()),
            by: Some("check".into()),
            dispatch_id: Some(given(&found.dispatch_id).cloned()),
            card: Some(None),
            n: found.n,
            r#ref: None,
            saved: Some(base_head),
            siblings: Some(Some(Vec::new())),
            preserved: Some(Some(preserved)),
            ..events::Violation::default()
        }),
    )?;
    Ok(())
}

/// The siblings of `saved_ref` the snapshot lists: `<ref>-branch`, `<ref>-autostash`.
fn present_siblings(saved_ref: &PyStr, now: &PyMap<String>) -> Vec<PyStr> {
    ["-branch", "-autostash"]
        .iter()
        .map(|suffix| {
            let mut name = saved_ref.clone();
            name.push_str(suffix);
            name
        })
        .filter(|name| now.get(name).is_some())
        .collect()
}

// --------------------------------------------------------------------------
// An implementer's leftovers (R30)

/// R30, before a check is dispatched and before the engine rebases or switches branches
/// (`_ensure_clean`): anything an implementer left in the workspace (a dirty tree or index,
/// HEAD off `branch`'s tip, an operation in progress) is kept under
/// `refs/leadhand/<run id>/leftovers/<n>` with `preserve_and_restore`'s siblings and cleared,
/// putting the workspace on `branch` at its tip. Recorded as `violation{by: implementer}`; it
/// voids nothing. With `operations_only`, only an operation in progress counts. With
/// `untracked` (before the engine switches cards or rebases), the untracked files Git does not
/// ignore count too, but for a nested repository's and those the operator had at start (R48'):
/// they are kept in the leftovers commit and removed, so no later card's commit sweeps them in
/// (I3). A `branch` that is a symbolic ref is neither read nor recorded through: it is refused
/// first, with the command that makes it a branch again at the tip the run recorded for it,
/// where there is one (S1-R99). Whether anything was found.
///
/// The look, the number and the keep are one hold of the state lock. No run issues two `next`s
/// at once, and nothing stops it: without the lock two that found the same leftovers each took
/// the same number and each kept what the other was clearing. The second now waits, and finds
/// the workspace clean.
pub(super) fn ensure_clean(
    run: &Run,
    branch: &PyStr,
    why: &PyStr,
    after_dispatch: Option<&str>,
    operations_only: bool,
    untracked: bool,
) -> Result<bool> {
    let _lock = state_lock(&run.root)?;
    let git = run.git()?;
    let op = operation(&git)?;
    if operations_only && op.is_none() {
        return Ok(false);
    }
    let branch_os = branch_ref(branch)?;
    let recorded = recorded_tip(&RunState::new(run, Log::read(&run.paths)?), branch);
    refuse_symbolic_at(&git, &branch_os, recorded.as_deref())?;
    let tip = head(&git, &branch_os)?;
    let v = detect_violation(&git, &tip, branch)?;
    let loose = if untracked {
        let paths = untracked_files(&run.git()?).map_err(Error::from)?;
        untracked_to_take(&run.root, &git, &paths, GIT_TIMEOUT)?
    } else {
        Vec::new()
    };
    if op.is_none() && v.is_none() && loose.is_empty() {
        return Ok(false);
    }
    let n = 1 + Log::read(&run.paths)?
        .violations()
        .filter(|e| by(e) == "implementer" && e.stage.as_deref() == Some("found"))
        .count();
    let hidden = v.as_ref().map(|v| v.hidden.clone()).unwrap_or_default();
    let found = events::Violation {
        stage: Some("found".into()),
        by: Some("implementer".into()),
        n: Some(i64::try_from(n).unwrap_or(i64::MAX)),
        r#ref: Some(format!("refs/leadhand/{}/leftovers/{n}", run_id(run)?).into()),
        paths: Some(Some(violation_paths(&git, v.as_ref())?)),
        operation: Some(op.map(str::to_string)),
        head_moved: Some(Some(v.as_ref().is_some_and(|v| v.head_moved))),
        index_dirty: Some(Some(v.as_ref().is_some_and(|v| v.index_dirty))),
        expected_head: Some(Some(tip)),
        expected_branch: Some(Some(branch.clone())),
        after_dispatch: Some(after_dispatch.map(str::to_string)),
        why: Some(Some(why.clone())),
        untracked: (!loose.is_empty()).then_some(Some(loose)),
        hidden: (!hidden.is_empty()).then_some(Some(hidden)),
        ..events::Violation::default()
    };
    let (found, _) = append_event(&run.paths, Event::Violation(found))?;
    let Event::Violation(found) = found else {
        unreachable!("append_event returns the event it appended");
    };
    finish_leftovers(run, &[&found])?;
    Ok(true)
}

/// The operator's acknowledgment of commit-kind dispatch `d` (D27): what its worker left in
/// the workspace (edits, a staged index, its own commits, an operation in progress, the
/// untracked files Git does not ignore) is kept as an implementer's leftovers,
/// `refs/leadhand/<run id>/leftovers/<n>` with `preserve_and_restore`'s siblings, never on a
/// branch, and the workspace is put back on `branch` at `tip`, the tip the dispatch started
/// from. The `found` record is marked `acknowledged`, names the dispatch (`dispatch_id`,
/// `card`, `dispatch_kind`) and no `after_dispatch`, so it voids nothing and counts as no
/// failure of the worker's. The saved ref, or `None` when the workspace was already as the
/// dispatch started.
///
/// The look, the number and the keep are one hold of the state lock, as `ensure_clean`'s are.
/// Repeat-safe: the dispatch's record found already (`acknowledged_save`) is finished
/// (`finish_leftovers`), never made again.
pub(super) fn keep_acknowledged(
    run: &Run,
    d: &super::cards::Dispatch,
    branch: &PyStr,
    tip: &str,
    why: &PyStr,
) -> Result<Option<PyStr>> {
    let _lock = state_lock(&run.root)?;
    let log = Log::read(&run.paths)?;
    if let Some(found) = acknowledged_save(&log, d.id()) {
        finish_leftovers(run, &[found])?;
        return Ok(found.r#ref.clone());
    }
    let git = run.git()?;
    refuse_symbolic_at(&git, &branch_ref(branch)?, Some(tip))?;
    let op = operation(&git)?;
    let v = detect_violation(&git, tip, branch)?;
    let paths = untracked_files(&git).map_err(Error::from)?;
    let loose = untracked_to_take(&run.root, &git, &paths, GIT_TIMEOUT)?;
    if op.is_none() && v.is_none() && loose.is_empty() {
        return Ok(None);
    }
    let n = 1 + log
        .violations()
        .filter(|e| by(e) == "implementer" && e.stage.as_deref() == Some("found"))
        .count();
    let hidden = v.as_ref().map(|v| v.hidden.clone()).unwrap_or_default();
    let saved_ref = PyStr::from(format!("refs/leadhand/{}/leftovers/{n}", run_id(run)?));
    let found = events::Violation {
        stage: Some("found".into()),
        by: Some("implementer".into()),
        dispatch_id: Some(Some(d.id().to_string())),
        card: Some(d.req.card.clone()),
        dispatch_kind: Some(Some(d.kind().to_string())),
        n: Some(i64::try_from(n).unwrap_or(i64::MAX)),
        r#ref: Some(saved_ref.clone()),
        paths: Some(Some(violation_paths(&git, v.as_ref())?)),
        operation: Some(op.map(str::to_string)),
        head_moved: Some(Some(v.as_ref().is_some_and(|v| v.head_moved))),
        index_dirty: Some(Some(v.as_ref().is_some_and(|v| v.index_dirty))),
        expected_head: Some(Some(tip.to_string())),
        expected_branch: Some(Some(branch.clone())),
        after_dispatch: Some(None),
        why: Some(Some(why.clone())),
        untracked: (!loose.is_empty()).then_some(Some(loose)),
        hidden: (!hidden.is_empty()).then_some(Some(hidden)),
        acknowledged: Some(Some(true)),
        ..events::Violation::default()
    };
    let (found, _) = append_event(&run.paths, Event::Violation(found))?;
    let Event::Violation(found) = found else {
        unreachable!("append_event returns the event it appended");
    };
    finish_leftovers(run, &[&found])?;
    Ok(Some(saved_ref))
}

/// The `found` record of the leftovers the operator's acknowledgment of dispatch `id` kept
/// (`keep_acknowledged`), by its mark.
pub(super) fn acknowledged_save<'a>(log: &'a Log, id: &str) -> Option<&'a events::Violation> {
    log.violations()
        .find(|v| is_acknowledged_save(v) && given(&v.dispatch_id).map(String::as_str) == Some(id))
}

/// Whether `v` is the `found` record of leftovers an acknowledgment kept: its mark.
pub(crate) fn is_acknowledged_save(v: &events::Violation) -> bool {
    by(v) == "implementer"
        && v.stage.as_deref() == Some("found")
        && given(&v.acknowledged) == Some(&true)
}

/// Keeps and clears every recorded leftovers violation not restored yet (`_finish_leftovers`).
/// Repeat-safe: a workspace already clean is not kept again, so the saved state is never
/// replaced.
///
/// One hold of the state lock, and a record restored since `pending` was read is left alone:
/// of two `next`s that come to finish the same record, the second waits for the first, and
/// then keeps nothing and records nothing.
pub(super) fn finish_leftovers(run: &Run, pending: &[&events::Violation]) -> Result<()> {
    let _lock = state_lock(&run.root)?;
    let log = Log::read(&run.paths)?;
    let still: HashSet<Option<i64>> = log.pending_leftovers().iter().map(|f| f.n).collect();
    let git = run.git()?;
    // Git names untracked paths from the checkout's top.
    let top = checkout_top(&git, &run.ws);
    let id = run_id(run)?;
    for f in pending.iter().filter(|f| still.contains(&f.n)) {
        let loose: Vec<PyStr> = given(&f.untracked)
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter(|p| p.to_os().is_ok_and(|rel| lexists(&top.join(rel))))
            .cloned()
            .collect();
        let saved_ref = f.r#ref.clone().ok_or_else(|| key_error("ref"))?;
        let expected_head = given(&f.expected_head).cloned().unwrap_or_default();
        let expected_branch = given(&f.expected_branch).cloned().unwrap_or_default();
        // Before HEAD is read, as in a check's restore (S1-R100).
        refuse_symbolic_at(&git, &branch_ref(&expected_branch)?, Some(&expected_head))?;
        let mut saved = None;
        if operation(&git)?.is_some()
            || detect_violation(&git, &expected_head, &expected_branch)?.is_some()
            || !loose.is_empty()
        {
            saved = Some(preserve_and_restore(
                &git,
                &saved_ref,
                &expected_head,
                &expected_branch,
                &loose,
            )?);
        }
        let now = ref_snapshot(&git, &run.branch, id)?;
        append_event(
            &run.paths,
            Event::Violation(events::Violation {
                stage: Some("restored".into()),
                by: Some("implementer".into()),
                n: f.n,
                r#ref: Some(saved_ref.clone()),
                saved: Some(saved.or_else(|| now.get(&saved_ref).cloned())),
                after_dispatch: Some(given(&f.after_dispatch).cloned()),
                siblings: Some(Some(present_siblings(&saved_ref, &now))),
                ..events::Violation::default()
            }),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::fixture::Fixture;

    /// A replacement ref's change as a 0.3.0 `found` record's `replace_refs` lists it: Git's
    /// line for a ref update, `<old> <new> <ref>`, with zeros for a side that names nothing (as
    /// many as an object ID on the other side has, else 40), and a symbolic new side as
    /// `ref:<target>`.
    fn replace_line(name: &PyStr, m: &RefMove) -> PyStr {
        let width = [&m.old, &m.new]
            .into_iter()
            .flatten()
            .find(|v| symbolic_target(v).is_none())
            .map_or(40, String::len);
        let id = |side: &Option<String>| side.clone().unwrap_or_else(|| "0".repeat(width));
        let mut line = PyStr::from(format!("{} {} ", id(&m.old), id(&m.new)));
        line.push(name);
        line
    }

    // D21, the owner's ruling B, with `refs/prefetch/`: the
    // exemption is the four namespaces as folders, matched by name; a sibling name that only
    // begins like one, or the folder's own name, voids.
    #[test]
    fn only_the_four_namespaces_void_nothing() {
        for name in [
            "refs/remotesx/a",
            "refs/heads/leadhandx/a",
            "refs/leadhandx/a",
            "refs/prefetchx/a",
            "refs/heads/leadhand",
            "refs/prefetch",
            "refs/tags/x",
        ] {
            assert!(!voids_nothing(&PyStr::from(name)), "{name}");
        }
        for name in [
            "refs/remotes/origin/main",
            "refs/heads/leadhand/other--card-1",
            "refs/leadhand/0123456789ab/violations/1",
            "refs/prefetch/remotes/origin/main",
        ] {
            assert!(voids_nothing(&PyStr::from(name)), "{name}");
        }
    }

    // S2-R54, bug class 1: an evidence base worktree folder whose `.git` file is gone lies
    // inside the operator's checkout, where unhiding index entries would clear the operator's
    // own flags. `base_state` reads nothing there unless Git's top is the folder itself.
    #[test]
    fn base_state_reads_only_a_folder_that_is_its_own_git_top() {
        let f = crate::git::fixture::Fixture::new();
        let repo = f.make_repo("repo");
        std::fs::write(repo.join(".git/info/exclude"), ".worktrees/\n").unwrap();
        let base = repo.join(".worktrees").join("demo--base");
        let sha = f.git(&repo, &["rev-parse", "HEAD"]);
        f.git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                base.to_str().unwrap(),
                "HEAD",
            ],
        );
        let git = crate::git::fixture::git_at(&base).unwrap();
        assert_eq!(
            base_state(&git, &base),
            Ok((Vec::new(), Some(sha.clone()), Vec::new()))
        );
        // A genuine one reached through a symlink reads too.
        let link = f.root().join("base link");
        std::os::unix::fs::symlink(&base, &link).unwrap();
        assert_eq!(
            base_state(&git, &link),
            Ok((Vec::new(), Some(sha), Vec::new()))
        );
        std::fs::remove_file(base.join(".git")).unwrap();
        // The operator hides an edit of their own behind assume-unchanged.
        f.write(&repo, &[("README.md", "the operator's edit\n")]);
        f.git(&repo, &["update-index", "--assume-unchanged", "README.md"]);
        let before = f.checkout_state(&repo);
        let e = base_state(&git, &base).unwrap_err();
        assert!(e.message.contains("is not a worktree top"), "{e}");
        assert_eq!(f.checkout_state(&repo), before);
    }

    // A `replace_refs` line is Git's `<old> <new> <ref>`, zeros for a side that names nothing,
    // and reads back as written; a line that is not two object IDs and a ref under
    // `refs/replace/` reads back as none, so it can never steer a put-back elsewhere.
    #[test]
    fn replace_ref_lines_read_back_only_as_written() {
        let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(64));
        let name = PyStr::from(format!("refs/replace/{a}"));
        let moves = [
            (
                None,
                Some(b.clone()),
                format!("{} {b} refs/replace/{a}", "0".repeat(40)),
            ),
            (
                Some(a.clone()),
                Some(b.clone()),
                format!("{a} {b} refs/replace/{a}"),
            ),
            (
                None,
                Some(c.clone()),
                format!("{} {c} refs/replace/{a}", "0".repeat(64)),
            ),
        ];
        for (old, new, text) in moves {
            let m = RefMove { old, new };
            let line = replace_line(&name, &m);
            assert_eq!(line.lossy(), text);
            assert_eq!(parse_replace_line(&line), Some((name.clone(), m)));
        }
        for text in [
            format!("{a} {b} refs/heads/main"),
            format!("{a} {b} refs/replace/"),
            format!("{a} {b}"),
            format!("{a} refs/replace/{a}"),
            format!("{} {b} refs/replace/{a}", a.to_uppercase()),
            format!("{} {b} refs/replace/{a}", &a[..39]),
            format!("{a}  {b} refs/replace/{a}"),
        ] {
            assert_eq!(
                parse_replace_line(&PyStr::from(text.as_str())),
                None,
                "{text}"
            );
        }
    }

    // S1-R91: a replacement ref a worker made symbolic is listed by its target on the new side,
    // `ref:<target>`, with zeros for an old side that names nothing (40 of them when no side is
    // an object ID), and reads back as written. The old side is never symbolic, and `ref:`
    // with no target is no line.
    #[test]
    fn a_symbolic_replacement_ref_line_names_its_target() {
        let (a, b) = ("a".repeat(40), "b".repeat(64));
        let name = PyStr::from(format!("refs/replace/{a}"));
        let moves = [
            (
                None,
                format!("{} ref:refs/heads/topic refs/replace/{a}", "0".repeat(40)),
            ),
            (
                Some(b.clone()),
                format!("{b} ref:refs/heads/topic refs/replace/{a}"),
            ),
        ];
        for (old, text) in moves {
            let m = RefMove {
                old,
                new: Some("ref:refs/heads/topic".to_string()),
            };
            let line = replace_line(&name, &m);
            assert_eq!(line.lossy(), text);
            assert_eq!(parse_replace_line(&line), Some((name.clone(), m)));
        }
        for text in [
            format!("ref:refs/heads/topic {a} refs/replace/{a}"),
            format!("{a} ref: refs/replace/{a}"),
            format!("{a} ref:refs/heads/topic refs/heads/main"),
        ] {
            assert_eq!(
                parse_replace_line(&PyStr::from(text.as_str())),
                None,
                "{text}"
            );
        }
    }

    // S1-R91: a ref a worker made symbolic goes back in two updates, the symbolic ref removed
    // while it names the recorded target, then the ref made where none is. A retry after a crash
    // between the two finds the ref gone and makes it; the target is never touched.
    #[test]
    fn a_ref_made_symbolic_is_put_back_in_two_steps_and_a_retry_finishes_it() {
        let f = crate::git::fixture::Fixture::new();
        let repo = f.make_repo("repo");
        let base = f.git(&repo, &["rev-parse", "HEAD"]);
        let other = f.commit(&repo, &[("other.txt", "other\n")], "other");
        f.git(&repo, &["update-ref", "refs/heads/topic", &other]);
        let git = crate::git::fixture::git_at(&repo).unwrap();
        let name = PyStr::from("refs/leadhand/r/x");
        let moved = PyMap(vec![(
            name.clone(),
            RefMove {
                old: Some(base.clone()),
                new: Some("ref:refs/heads/topic".to_string()),
            },
        )]);
        let found = events::Violation::default();
        let held = |f: &crate::git::fixture::Fixture| {
            f.git(
                &repo,
                &[
                    "for-each-ref",
                    "--format=%(objectname) %(symref)",
                    "refs/leadhand/r/x",
                ],
            )
        };
        // Both steps.
        f.git(
            &repo,
            &["symbolic-ref", "refs/leadhand/r/x", "refs/heads/topic"],
        );
        let now = PyMap(vec![(name.clone(), "ref:refs/heads/topic".to_string())]);
        assert_eq!(put_back(&git, &moved, &now, &found), Ok(()));
        assert_eq!(held(&f), format!("{base} "));
        // The second alone: the symbolic ref was removed before a crash.
        f.git(&repo, &["update-ref", "-d", "refs/leadhand/r/x"]);
        assert_eq!(put_back(&git, &moved, &PyMap::default(), &found), Ok(()));
        assert_eq!(held(&f), format!("{base} "));
        assert_eq!(f.git(&repo, &["rev-parse", "refs/heads/topic"]), other);
    }

    #[test]
    fn keep_ref_suffixes_are_named_as_the_python_names_them() {
        let names = [
            "refs/heads/leadhand/demo",
            "refs/heads/leadhand/demo--card-1",
            "refs/leadhand/abc/elsewhere/note",
            "refs/heads/caf\u{e9}/x",
            "refs/---",
            "refs/",
            "heads/no-prefix",
            "refs/heads/a_b.c",
        ];
        // `engine.json`: the reference's naming of each,
        // `re.sub(r'[^A-Za-z0-9_]+', '-', n.removeprefix('refs/')).strip('-') or 'ref'`.
        let theirs: Vec<String> =
            crate::wire::tests::reference_for("engine.json", "keep_ref_suffix", &names);
        let ours: Vec<String> = names.iter().map(|n| ref_slug(&(*n).into())).collect();
        assert_eq!(ours, theirs);
        // An undecodable byte is a character outside the class too.
        let odd = PyStr::from_os(std::os::unix::ffi::OsStrExt::from_bytes(
            b"refs/heads/a\xffb",
        ));
        assert_eq!(ref_slug(&odd), "heads-a-b");
    }

    const DECK: &str = "# Deck: Demo deck\nSource: docs/plan.md\nBase: main @ BASE\n\
        Branch: leadhand/demo\nBuild: true\nTest: true\n\n\
        ## Card 1: Card number 1\n- Role: implementer\n- Hard: no\n- Risk: low\n\
        - Depends on: none\n- Allowed paths: src/, tests/\n\
        - Done when: the card's file exists and the tests pass\n- Stop if: the design has to change\n";
    const CARD: &str = "leadhand/demo--card-1";
    const LEFTOVERS: &str = "refs/leadhand/abc123abc123/leftovers/1";

    /// A run whose card 1 is cut and checked out in the run's worktree, where README.md is
    /// edited and not committed, as an implementer leaves it. The run folder, the workspace and
    /// the card's tip.
    fn run_with_leftovers(f: &Fixture) -> (PathBuf, PathBuf, String) {
        let repo = f.make_repo("repo");
        let ws = f.root().join("work space");
        f.git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "leadhand/demo",
                ws.to_str().unwrap(),
            ],
        );
        f.git(&ws, &["checkout", "-q", "-b", CARD]);
        let base = f.git(&repo, &["rev-parse", "HEAD"]);
        let root = f.root().join("docs dir/runs/2026-11-14-demo-deck");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("deck.md"), DECK.replace("BASE", &base)).unwrap();
        let user = f.root().join("user.toml");
        std::fs::write(&user, "").unwrap();
        let config = crate::config::load_config_from(&repo, &user).unwrap();
        write_json_atomic(
            &root.join(crate::config::SNAPSHOT),
            &crate::config::ConfigSnapshot(&config),
        )
        .unwrap();
        let meta = serde_json::json!({
            "run_id": "abc123abc123", "repo": repo, "deck_source": root.join("deck.md"),
            "deck_digest": "0", "base_ref": "main", "base_sha": base, "branch": "leadhand/demo",
            "branch_requested": "leadhand/demo", "workspace": ws, "slug": "demo-deck",
            "created_at": "2026-11-14T00:00:00.000Z", "supervisor_sessions": [],
        });
        std::fs::write(root.join("run.json"), meta.to_string()).unwrap();
        crate::git::fixture::record_tree(&root, &ws).unwrap();
        let cut = format!(
            r#"{{"seq":1,"ts":"t","kind":"card_cut","card":1,"branch":"{CARD}","base":"{base}"}}
"#
        );
        std::fs::write(crate::state::run_paths(&root).events, cut).unwrap();
        f.write(&ws, &[("README.md", "hello, left over\n")]);
        (root, ws, base)
    }

    mod exact_integration {
        use super::*;
        use crate::dispatch::commit::commit_dispatch_at;
        use crate::engine::{handback, integrate};
        use crate::state::CardRef;

        const ID: &str = "c1-i1";

        #[test]
        fn candidate_index_preserves_marks_and_sparse_checkout_when_the_tree_changed() {
            use crate::git::replay::{IntegrationRecord, MergeRecord, write_record};

            let f = Fixture::new();
            let (root, ws, _) = run_with_leftovers(&f);
            let run = Run::load(&root).unwrap();
            let tip = f.commit(
                &ws,
                &[
                    ("README.md", "outside\n"),
                    ("src/edit", "old\n"),
                    ("src/other", "other\n"),
                ],
                "run tip",
            );
            let tree = f.git(&ws, &["rev-parse", "HEAD^{tree}"]);
            Copy::create(&run.repo.join(".git"), run_id(&run).unwrap(), &tip).unwrap();
            // A conflict reported only by the exit code, with an acknowledged tree.
            write_record(
                &run.paths,
                ID,
                &IntegrationRecord {
                    base: tip.clone(),
                    run_tip: tip.clone(),
                    card_tip: tip.clone(),
                    merge: MergeRecord {
                        exit: 1,
                        tree: tree.clone(),
                        conflicted: vec![],
                        messages: vec![],
                    },
                    replay: vec![],
                    sides: vec![],
                },
            )
            .unwrap();
            let append = |event| append_event(&run.paths, event).unwrap();
            let card = Some(CardRef::Number(1));
            append(Event::IntegrationRecorded(events::IntegrationRecorded {
                card: card.clone(),
                id: Some(ID.into()),
                ..Default::default()
            }));
            append(Event::DispatchRequested(events::DispatchRequested {
                dispatch_id: Some("resolve".into()),
                dispatch_kind: Some("integrate".into()),
                card: card.clone(),
                brief: Some(path_text(&ws.join(".leadhand/1/resolve/brief.md"))),
                report: Some(path_text(&ws.join(".leadhand/1/resolve/report.md"))),
                ..Default::default()
            }));
            append(Event::IntegrationOpen(events::IntegrationOpen {
                card,
                id: Some(ID.into()),
                dispatch_id: Some("resolve".into()),
                tree: Some(tree.clone()),
                unverifiable: Some(vec![events::UnverifiableRecord::default()]),
                ..Default::default()
            }));
            append(Event::Acknowledged(events::Acknowledged {
                integration_id: Some(Some(ID.into())),
                tree: Some(Some(tree.clone())),
                ..Default::default()
            }));
            f.write(
                &root,
                &[(
                    "cards/1/resolve/report.md",
                    "## Resolutions\n- worker edit: src/edit: repair\n",
                )],
            );
            f.git(&ws, &["sparse-checkout", "set", "--no-cone", "/src/"]);
            f.git(
                &ws,
                &[
                    "update-index",
                    "--assume-unchanged",
                    "src/other",
                    "src/edit",
                ],
            );
            f.write(&ws, &[("src/edit", "changed\n")]);
            let record = run.paths.dispatch_sparse_removed("resolve");
            std::fs::create_dir_all(record.parent().unwrap()).unwrap();
            std::fs::write(&record, b"{\"paths\":[\"README.md\"]}").unwrap();
            let dir = run.tree(&ws).unwrap().git_dir;
            let state = || {
                (
                    f.git(&ws, &["ls-files", "-v"]),
                    f.git(&ws, &["config", "--worktree", "--list"]),
                    std::fs::read(dir.join("index")).unwrap(),
                    std::fs::read(&record).ok(),
                )
            };
            let before = state();
            assert_eq!(before.0, "S README.md\nh src/edit\nh src/other");
            let log = Log::read(&run.paths).unwrap();
            let d = log.dispatch(Some("resolve")).unwrap();
            let now = integrate::candidate_now(&run, &log, 1, ID, &d).unwrap();
            assert_ne!(now, tree);
            assert_eq!(f.git(&ws, &["show", &format!("{now}:src/edit")]), "changed");
            assert_eq!(
                f.git(&ws, &["show", &format!("{now}:README.md")]),
                "outside"
            );
            assert_eq!(state(), before);
            integrate::commit_acknowledged(&run, 1).unwrap();
            assert_eq!(state(), before);
            assert_eq!(f.git(&ws, &["rev-parse", "HEAD"]), tip);
            assert!(!ws.join("README.md").exists());
            let log = Log::read(&run.paths).unwrap();
            assert_eq!(
                log.integration_unverifiable(ID).unwrap().tree.as_ref(),
                Some(&now)
            );

            // A fresh acknowledgment commits that candidate and leaves the absent
            // path marked, without turning it into a deletion.
            append(Event::Acknowledged(events::Acknowledged {
                integration_id: Some(Some(ID.into())),
                tree: Some(Some(now.clone())),
                ..Default::default()
            }));
            integrate::commit_acknowledged(&run, 1).unwrap();
            assert_eq!(f.git(&ws, &["rev-parse", "HEAD^{tree}"]), now);
            assert_eq!(f.git(&ws, &["ls-files", "-v", "README.md"]), "S README.md");
            assert!(!record.exists());
        }

        // Stop after the dispatch's real commit, before integration_resolved.
        fn interrupted(f: &Fixture, acknowledged: bool) -> (Run, String) {
            let (root, ws, base) = run_with_leftovers(f);
            let run = Run::load(&root).unwrap();
            let tip = f.commit(&ws, &[("README.md", "card\n")], "card");
            let onto = f.commit(&run.repo, &[("README.md", "run\n")], "run");
            Copy::create(&run.repo.join(".git"), run_id(&run).unwrap(), &base).unwrap();
            let append = |event| append_event(&run.paths, event).unwrap();
            append(Event::IntegrationStarted(events::IntegrationStarted {
                card: Some(CardRef::Number(1)),
                tip: Some(tip),
                onto: Some(onto),
                ..events::IntegrationStarted::default()
            }));
            let state = || RunState::new(&run, Log::read(&run.paths).unwrap());
            integrate::record_integration(&state(), 1).unwrap();
            integrate::write_replay(&state(), 1).unwrap();
            append(Event::DispatchRequested(events::DispatchRequested {
                dispatch_id: Some("resolve".into()),
                dispatch_kind: Some("integrate".into()),
                card: Some(CardRef::Number(1)),
                brief: Some(path_text(&ws.join(".leadhand/1/resolve/brief.md"))),
                report: Some(path_text(&ws.join(".leadhand/1/resolve/report.md"))),
                ..events::DispatchRequested::default()
            }));
            f.write(&ws, &[("README.md", "resolution\n")]);
            let paths = vec!["README.md".into()];
            let tree = crate::git::tree_of_exactly(&run.git().unwrap(), &paths).unwrap();
            if acknowledged {
                append(Event::IntegrationOpen(events::IntegrationOpen {
                    card: Some(CardRef::Number(1)),
                    id: Some(ID.into()),
                    dispatch_id: Some("resolve".into()),
                    tree: Some(tree.clone()),
                    unverifiable: Some(vec![events::UnverifiableRecord::default()]),
                    ..events::IntegrationOpen::default()
                }));
                append(Event::Acknowledged(events::Acknowledged {
                    integration_id: Some(Some(ID.into())),
                    tree: Some(Some(tree.clone())),
                    ..events::Acknowledged::default()
                }));
            }
            let log = Log::read(&run.paths).unwrap();
            let d = log.dispatch(Some("resolve")).unwrap();
            let record = crate::git::replay::read_record(&run.paths, ID).unwrap();
            let out = commit_dispatch_at(&run, &d, paths, &record.run_tip, &tree);
            assert!(out.committed.is_some(), "{out:?}");
            (run, out.committed.unwrap())
        }

        fn resume(run: &Run, acknowledged: bool) -> Result<()> {
            if acknowledged {
                integrate::commit_acknowledged(run, 1)
            } else {
                let log = Log::read(&run.paths)?;
                let d = log.dispatch(Some("resolve")).unwrap();
                handback::accounted(run, &d).map(|_| ())
            }
        }

        fn refuses_without_changes(f: &Fixture, run: &Run, acknowledged: bool) {
            let before = f.checkout_state(&run.ws);
            let events = Log::read(&run.paths).unwrap().events;
            resume(run, acknowledged).unwrap_err();
            assert_eq!(f.checkout_state(&run.ws), before);
            assert_eq!(Log::read(&run.paths).unwrap().events, events);
        }

        fn amended_tree(acknowledged: bool) {
            let f = Fixture::new();
            let (run, good) = interrupted(&f, acknowledged);
            f.write(&run.ws, &[("README.md", "different bytes\n")]);
            f.git(&run.ws, &["commit", "-qa", "--amend", "--no-edit"]);
            refuses_without_changes(&f, &run, acknowledged);

            // Only the matching resolution can be reconciled, once.
            f.git(&run.ws, &["reset", "--hard", &good]);
            resume(&run, acknowledged).unwrap();
            resume(&run, acknowledged).unwrap();
            let log = Log::read(&run.paths).unwrap();
            let resolutions: Vec<_> = log
                .events
                .iter()
                .filter_map(|e| match e {
                    Event::IntegrationResolved(r) => r.commit.as_ref(),
                    _ => None,
                })
                .collect();
            assert_eq!(resolutions, [&good]);
            assert_eq!(f.git(&run.ws, &["rev-parse", "HEAD"]), good);
        }

        #[test]
        fn acknowledged_commit_rejects_an_amended_tree_after_a_crash() {
            amended_tree(true);
        }

        #[test]
        fn automatic_commit_rejects_an_amended_tree_after_a_crash() {
            amended_tree(false);
        }

        #[test]
        fn an_extra_parent_is_not_the_dispatch_commit() {
            let f = Fixture::new();
            let (run, _) = interrupted(&f, true);
            let merge = f.git(
                &run.ws,
                &[
                    "commit-tree",
                    "HEAD^{tree}",
                    "-p",
                    "HEAD^",
                    "-p",
                    "HEAD",
                    "-m",
                    "merge",
                    "-m",
                    "Leadhand-Dispatch: resolve",
                ],
            );
            f.git(&run.ws, &["update-ref", "HEAD", &merge]);
            refuses_without_changes(&f, &run, true);
        }

        #[test]
        fn another_branch_at_the_same_tip_is_not_the_dispatch_branch() {
            let f = Fixture::new();
            let (run, _) = interrupted(&f, true);
            f.git(&run.ws, &["checkout", "-qb", "elsewhere"]);
            refuses_without_changes(&f, &run, true);
        }

        #[test]
        fn a_branch_redirect_is_not_the_dispatch_branch() {
            let f = Fixture::new();
            let (run, _) = interrupted(&f, true);
            f.git(
                &run.ws,
                &[
                    "symbolic-ref",
                    "refs/heads/other",
                    &format!("refs/heads/{CARD}"),
                ],
            );
            f.git(&run.ws, &["symbolic-ref", "HEAD", "refs/heads/other"]);
            refuses_without_changes(&f, &run, true);
        }

        #[test]
        fn a_message_line_in_the_body_is_not_a_trailer() {
            let f = Fixture::new();
            let (run, _) = interrupted(&f, false);
            f.git(
                &run.ws,
                &[
                    "commit",
                    "-q",
                    "--amend",
                    "-m",
                    "subject\n\nLeadhand-Dispatch: resolve\n\nstill writing",
                ],
            );
            refuses_without_changes(&f, &run, false);
        }

        #[test]
        fn the_intent_alone_cannot_change_the_acknowledged_tree() {
            let f = Fixture::new();
            let (run, _) = interrupted(&f, true);
            f.write(&run.ws, &[("README.md", "different bytes\n")]);
            f.git(&run.ws, &["commit", "-qa", "--amend", "--no-edit"]);
            let path = run.paths.dispatch_commit("resolve");
            let mut intent: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            intent["tree"] = f.git(&run.ws, &["rev-parse", "HEAD^{tree}"]).into();
            write_json_atomic(&path, &intent).unwrap();
            refuses_without_changes(&f, &run, true);
        }

        #[test]
        fn recovery_requires_a_complete_matching_intent() {
            let f = Fixture::new();
            let (run, _) = interrupted(&f, false);
            let path = run.paths.dispatch_commit("resolve");
            let original: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            for key in ["tree", "branch", "head_before"] {
                let mut intent = original.clone();
                intent.as_object_mut().unwrap().remove(key);
                write_json_atomic(&path, &intent).unwrap();
                refuses_without_changes(&f, &run, false);
            }
            std::fs::write(&path, b"{").unwrap();
            refuses_without_changes(&f, &run, false);
        }
    }

    mod reset_safety {
        use super::*;
        use crate::engine::{handback, integrate};
        use crate::state::CardRef;

        const KEEP: &str = "refs/leadhand/abc123abc123/violations/kept-1";

        fn worker(f: &Fixture, commit: bool) -> Run {
            let (root, ws, _) = run_with_leftovers(f);
            let run = Run::load(&root).unwrap();
            append_event(
                &run.paths,
                Event::DispatchRequested(events::DispatchRequested {
                    dispatch_id: Some("work".into()),
                    dispatch_kind: Some("implement".into()),
                    card: Some(CardRef::Number(1)),
                    ..events::DispatchRequested::default()
                }),
            )
            .unwrap();
            f.git(&ws, &["add", "README.md"]);
            if commit {
                f.git(&ws, &["commit", "-qm", "worker"]);
            }
            f.write(&ws, &[("README.md", "working version\n")]);
            run
        }

        fn hand_back(run: &Run) -> Result<Option<events::Violation>> {
            let log = Log::read(&run.paths)?;
            let d = log.dispatch(Some("work")).unwrap();
            handback::own_changes(run, &log, &d, &run.git()?, &CARD.into(), &run.base_sha)
        }

        fn symbolic_orig_head(f: &Fixture, run: &Run) -> PathBuf {
            let admin = PathBuf::from(f.git(&run.ws, &["rev-parse", "--absolute-git-dir"]));
            let topic = f.git(&run.ws, &["commit-tree", "-m", "topic", "HEAD^{tree}"]);
            f.git(&run.ws, &["update-ref", "refs/heads/topic", &topic]);
            f.write(&admin, &[("ORIG_HEAD", "ref: refs/heads/topic\n")]);
            admin.join("ORIG_HEAD")
        }

        fn handback_refuses_symbolic_orig_head(commit: bool) {
            let f = Fixture::new();
            let run = worker(&f, commit);
            symbolic_orig_head(&f, &run);
            let before = f.checkout_state(&run.ws);
            let err = hand_back(&run).unwrap_err();
            assert!(
                err.message
                    .contains("ORIG_HEAD is a symbolic ref to refs/heads/topic"),
                "{err}"
            );
            assert_eq!(f.checkout_state(&run.ws), before);
            assert!(Log::read(&run.paths).unwrap().violations().next().is_none());
        }

        #[test]
        fn staged_handback_refuses_symbolic_orig_head() {
            handback_refuses_symbolic_orig_head(false);
        }

        #[test]
        fn committed_handback_refuses_symbolic_orig_head() {
            handback_refuses_symbolic_orig_head(true);
        }

        #[test]
        fn clean_replay_restart_refuses_symbolic_orig_head_before_checkout_or_reset() {
            let f = Fixture::new();
            let (root, ws, base) = run_with_leftovers(&f);
            let run = Run::load(&root).unwrap();
            let tip = f.commit(&ws, &[("README.md", "card\n")], "card");
            let onto = f.commit(&run.repo, &[("README.md", "run\n")], "run");
            Copy::create(&run.repo.join(".git"), run_id(&run).unwrap(), &base).unwrap();
            append_event(
                &run.paths,
                Event::IntegrationStarted(events::IntegrationStarted {
                    card: Some(CardRef::Number(1)),
                    tip: Some(tip),
                    onto: Some(onto.clone()),
                    ..events::IntegrationStarted::default()
                }),
            )
            .unwrap();
            let state = || RunState::new(&run, Log::read(&run.paths).unwrap());
            integrate::record_integration(&state(), 1).unwrap();
            let orig = symbolic_orig_head(&f, &run);
            let before = f.checkout_state(&ws);
            let err = integrate::write_replay(&state(), 1).unwrap_err();
            assert!(
                err.message
                    .contains("ORIG_HEAD is a symbolic ref to refs/heads/topic"),
                "{err}"
            );
            assert_eq!(f.checkout_state(&ws), before);
            std::fs::remove_file(orig).unwrap();
            integrate::write_replay(&state(), 1).unwrap();
            assert_eq!(f.git(&ws, &["rev-parse", "HEAD"]), onto);
        }

        #[test]
        fn unrelated_keep_ref_never_authorizes_reset_of_distinct_staged_and_working_versions() {
            let f = Fixture::new();
            let run = worker(&f, false);
            f.git(&run.ws, &["update-ref", KEEP, "HEAD"]);
            let before = f.checkout_state(&run.ws);
            let err = hand_back(&run).unwrap_err();
            assert!(err.message.contains(KEEP), "{err}");
            assert_eq!(f.checkout_state(&run.ws), before);
            assert!(Log::read(&run.paths).unwrap().violations().next().is_none());
        }

        #[test]
        fn intent_identifies_the_save_that_keeps_both_versions_and_the_worker_tip() {
            let f = Fixture::new();
            let run = worker(&f, true);
            let tip = f.git(&run.ws, &["rev-parse", "HEAD"]);
            f.write(&run.ws, &[("README.md", "index version\n")]);
            f.git(&run.ws, &["add", "README.md"]);
            f.write(&run.ws, &[("README.md", "working version\n")]);
            assert_eq!(hand_back(&run).unwrap(), None);
            let log = Log::read(&run.paths).unwrap();
            let found = log
                .violations()
                .find(|v| v.stage.as_deref() == Some("found"))
                .unwrap();
            let held = f.git(&run.ws, &["rev-parse", KEEP]);
            assert_eq!(given(&found.saved), Some(&held));
            assert_eq!(f.git(&run.ws, &["rev-parse", &format!("{held}^")]), tip);
            assert_eq!(
                f.git(&run.ws, &["show", &format!("{held}^2:README.md")]),
                "index version"
            );
            assert_eq!(
                f.git(&run.ws, &["show", &format!("{held}:README.md")]),
                "working version"
            );
            assert_eq!(f.git(&run.ws, &["rev-parse", "HEAD"]), run.base_sha);
            assert_eq!(f.git(&run.ws, &["show", ":README.md"]), "hello");
            assert_eq!(
                std::fs::read_to_string(run.ws.join("README.md")).unwrap(),
                "working version\n"
            );
        }

        fn interrupted(f: &Fixture, run: &Run, saved_intent: bool) -> String {
            let saved = f.git(&run.ws, &["stash", "create", "leadhand: kept workspace"]);
            let paths = f.git(&run.ws, &["diff", "--cached", "--name-only"]);
            append_event(
                &run.paths,
                Event::Violation(events::Violation {
                    stage: Some("found".into()),
                    by: Some(KEPT.into()),
                    dispatch_id: Some(Some("work".into())),
                    n: Some(1),
                    r#ref: Some(KEEP.into()),
                    saved: saved_intent.then(|| Some(saved.clone())),
                    paths: Some(Some(paths.lines().map(PyStr::from).collect())),
                    head_moved: Some(Some(false)),
                    index_dirty: Some(Some(true)),
                    expected_head: Some(Some(run.base_sha.clone())),
                    expected_branch: Some(Some(CARD.into())),
                    ..events::Violation::default()
                }),
            )
            .unwrap();
            saved
        }

        #[test]
        fn retry_refuses_a_changed_keep_ref_then_accepts_the_original_save() {
            let f = Fixture::new();
            let run = worker(&f, false);
            let saved = interrupted(&f, &run, true);
            f.git(&run.ws, &["update-ref", KEEP, "HEAD"]);
            let before = f.checkout_state(&run.ws);
            let err = hand_back(&run).unwrap_err();
            assert!(err.message.contains(KEEP), "{err}");
            assert_eq!(f.checkout_state(&run.ws), before);
            f.git(&run.ws, &["update-ref", KEEP, &saved]);
            assert_eq!(hand_back(&run).unwrap(), None);
            assert_eq!(f.git(&run.ws, &["rev-parse", KEEP]), saved);
            assert_eq!(f.git(&run.ws, &["show", ":README.md"]), "hello");
        }

        #[test]
        fn retry_refuses_a_symbolic_orig_head_before_creating_the_keep_ref() {
            let f = Fixture::new();
            let run = worker(&f, false);
            let saved = interrupted(&f, &run, true);
            let orig = symbolic_orig_head(&f, &run);
            let before = f.checkout_state(&run.ws);
            let err = hand_back(&run).unwrap_err();
            assert!(
                err.message
                    .contains("ORIG_HEAD is a symbolic ref to refs/heads/topic"),
                "{err}"
            );
            assert_eq!(f.checkout_state(&run.ws), before);
            std::fs::remove_file(orig).unwrap();
            assert_eq!(hand_back(&run).unwrap(), None);
            assert_eq!(f.git(&run.ws, &["rev-parse", KEEP]), saved);
        }

        #[test]
        fn retry_never_resets_a_newer_index_even_when_the_original_save_is_intact() {
            let f = Fixture::new();
            let run = worker(&f, false);
            let saved = interrupted(&f, &run, true);
            f.git(&run.ws, &["update-ref", KEEP, &saved]);
            f.git(&run.ws, &["add", "README.md"]);
            f.write(&run.ws, &[("README.md", "later edits\n")]);
            let before = f.checkout_state(&run.ws);
            assert!(hand_back(&run).is_err());
            assert_eq!(f.checkout_state(&run.ws), before);
        }

        #[test]
        fn legacy_finding_cannot_use_an_unrelated_ref_to_discard_the_index() {
            let f = Fixture::new();
            let run = worker(&f, false);
            interrupted(&f, &run, false);
            f.git(&run.ws, &["update-ref", KEEP, "HEAD"]);
            let before = f.checkout_state(&run.ws);
            assert!(hand_back(&run).is_err());
            assert_eq!(f.checkout_state(&run.ws), before);
            f.git(&run.ws, &["update-ref", "-d", KEEP]);
            assert_eq!(hand_back(&run).unwrap(), None);
            assert_eq!(
                f.git(&run.ws, &["show", &format!("{KEEP}^2:README.md")]),
                "hello, left over"
            );
        }

        #[test]
        fn missing_save_id_does_not_admit_a_stash_with_the_same_paths_but_other_contents() {
            let f = Fixture::new();
            let run = worker(&f, false);
            // The mixed reset leaves a staged addition untracked. A comparison using
            // only the real index would miss the different contents on this path.
            f.write(&run.ws, &[("new.txt", "new file\n")]);
            f.git(&run.ws, &["add", "new.txt"]);
            let saved = interrupted(&f, &run, false);
            f.write(&run.ws, &[("new.txt", "unrelated contents\n")]);
            let other = f.git(&run.ws, &["stash", "create"]);
            f.git(&run.ws, &["update-ref", KEEP, &other]);
            f.git(&run.ws, &["reset", "--quiet", "--mixed", "HEAD", "--"]);
            f.write(&run.ws, &[("new.txt", "new file\n")]);
            let before = f.checkout_state(&run.ws);
            assert!(hand_back(&run).is_err());
            assert_eq!(f.checkout_state(&run.ws), before);
            f.git(&run.ws, &["update-ref", KEEP, &saved]);
            assert_eq!(hand_back(&run).unwrap(), None);
        }

        #[test]
        fn retry_after_reset_rejects_an_unrelated_commit_and_recognizes_the_real_save() {
            for recorded in [false, true] {
                let f = Fixture::new();
                let run = worker(&f, false);
                let saved = interrupted(&f, &run, recorded);
                f.git(&run.ws, &["reset", "--quiet", "--mixed", "HEAD", "--"]);
                f.git(&run.ws, &["update-ref", KEEP, "HEAD"]);
                let before = f.checkout_state(&run.ws);
                assert!(hand_back(&run).is_err());
                assert_eq!(f.checkout_state(&run.ws), before);
                f.git(&run.ws, &["update-ref", KEEP, &saved]);
                assert_eq!(hand_back(&run).unwrap(), None);
                let log = Log::read(&run.paths).unwrap();
                let restored = log
                    .violations()
                    .find(|v| v.stage.as_deref() == Some("restored"))
                    .unwrap();
                assert_eq!(given(&restored.saved), Some(&saved));
            }
        }
    }

    #[test]
    fn restoring_an_evidence_finding_records_a_later_difference_separately() {
        let f = Fixture::new();
        let (root, _, _) = run_with_leftovers(&f);
        let mut run = Run::load(&root).unwrap();
        crate::git::fixture::record_tree(&root, &run.repo).unwrap();
        run.base_sha = f.commit(
            &run.repo,
            &[
                (".gitattributes", "* text eol=lf\n"),
                ("other.txt", "other\n"),
            ],
            "two files with LF",
        );
        Copy::create(&run.repo.join(".git"), run_id(&run).unwrap(), &run.base_sha).unwrap();
        let base = crate::engine::gates::base_worktree(&run, &[]).unwrap();
        let id = "run-evidence-1";
        append_event(
            &run.paths,
            Event::DispatchRequested(events::DispatchRequested {
                dispatch_id: Some(id.into()),
                dispatch_kind: Some("evidence".into()),
                ..events::DispatchRequested::default()
            }),
        )
        .unwrap();

        // Git sees the same blobs after staging, but the checkout has different bytes.
        let change = |name: &str, contents: &str| {
            f.write(&base, &[(name, contents)]);
            f.git(&base, &["add", "--", name]);
            assert_eq!(f.git(&base, &["status", "--porcelain"]), "");
        };
        change("README.md", "hello\r\n");
        let log = Log::read(&run.paths).unwrap();
        let d = log.dispatch(Some(id)).unwrap();
        let found = base_violation(&run, &log, &d).unwrap().unwrap();
        assert_eq!(
            given(&found.copy_differs).unwrap(),
            &[PyStr::from("README.md")]
        );
        append_event(&run.paths, Event::Violation(found)).unwrap();

        // The restore resumes after a crash, with another difference since the finding.
        change("other.txt", "other\r\n");
        void(&run, id, None).unwrap();
        void(&run, id, None).unwrap();
        let log = Log::read(&run.paths).unwrap();
        let records: Vec<_> = log
            .violations()
            .map(|v| (by(v), v.stage.as_deref().unwrap()))
            .collect();
        assert_eq!(
            records,
            [
                ("check", "found"),
                ("unattributed", "found"),
                ("unattributed", "restored"),
                ("check", "restored"),
            ]
        );
        for v in log.violations().filter(|v| by(v) == UNATTRIBUTED) {
            assert_eq!(given(&v.copy_differs).unwrap(), &[PyStr::from("other.txt")]);
        }
        assert_eq!(std::fs::read(base.join("README.md")).unwrap(), b"hello\n");
        assert_eq!(std::fs::read(base.join("other.txt")).unwrap(), b"other\n");
    }

    /// The run's leftovers records in order, each as its stage and number.
    fn leftovers_records(root: &Path) -> Vec<(String, Option<i64>)> {
        Log::read(&crate::state::run_paths(root))
            .unwrap()
            .violations()
            .map(|v| (v.stage.as_deref().unwrap_or_default().to_string(), v.n))
            .collect()
    }

    /// One `found` and one `restored`, both number 1; the edit is on the leftovers ref, the
    /// only ref the run made; the workspace is clean.
    fn assert_kept_once(f: &Fixture, root: &Path, ws: &Path) {
        assert_eq!(
            leftovers_records(root),
            [
                ("found".to_string(), Some(1)),
                ("restored".to_string(), Some(1))
            ]
        );
        assert_eq!(
            f.git(
                ws,
                &["for-each-ref", "--format=%(refname)", "refs/leadhand/"]
            ),
            LEFTOVERS
        );
        assert_eq!(
            f.git(ws, &["show", &format!("{LEFTOVERS}:README.md")]),
            "hello, left over"
        );
        assert_eq!(f.git(ws, &["status", "--porcelain"]), "");
    }

    // Two `next`s at once each find what an implementer left. No run issues two, and nothing
    // stops it. One takes number 1, keeps the work and records it; the other waits for the
    // state lock and then finds the workspace clean. With no lock each took number 1 and each
    // tried to make its ref.
    #[test]
    fn two_that_find_the_same_leftovers_at_once_number_and_keep_them_once() {
        let f = Fixture::new();
        let (root, ws, _) = run_with_leftovers(&f);
        let together = std::sync::Barrier::new(2);
        let mut found: Vec<Result<bool>> = std::thread::scope(|s| {
            let finders: Vec<_> = (0..2)
                .map(|_| {
                    s.spawn(|| {
                        // A fixture of its own seals this thread's Git calls, as `f` seals the
                        // test's.
                        let _sealed = Fixture::new();
                        let run = Run::load(&root).unwrap();
                        together.wait();
                        ensure_clean(
                            &run,
                            &CARD.into(),
                            &"before the review".into(),
                            None,
                            false,
                            false,
                        )
                    })
                })
                .collect();
            finders.into_iter().map(|t| t.join().unwrap()).collect()
        });
        found.sort_by_key(|found| *found == Ok(true));
        assert_eq!(found, [Ok(false), Ok(true)]);
        assert_kept_once(&f, &root, &ws);
    }

    // Leftovers are recorded found and not restored, as when a `next` stops between the two,
    // and two `next`s at once each read the log and go to finish them. One keeps them; the
    // other waits for the state lock, finds them restored and does nothing. With no lock each
    // tried to make the ref, or the second saved the workspace again while the first cleared
    // it, and each recorded `restored`.
    #[test]
    fn two_that_finish_the_same_recorded_leftovers_at_once_keep_them_once() {
        let f = Fixture::new();
        let (root, ws, tip) = run_with_leftovers(&f);
        append_event(
            &crate::state::run_paths(&root),
            Event::Violation(events::Violation {
                stage: Some("found".into()),
                by: Some("implementer".into()),
                n: Some(1),
                r#ref: Some(LEFTOVERS.into()),
                expected_head: Some(Some(tip)),
                expected_branch: Some(Some(CARD.into())),
                ..events::Violation::default()
            }),
        )
        .unwrap();
        let together = std::sync::Barrier::new(2);
        let finished: Vec<Result<()>> = std::thread::scope(|s| {
            let finishers: Vec<_> = (0..2)
                .map(|_| {
                    s.spawn(|| {
                        // A fixture of its own seals this thread's Git calls, as `f` seals the
                        // test's.
                        let _sealed = Fixture::new();
                        let run = Run::load(&root).unwrap();
                        let log = Log::read(&run.paths).unwrap();
                        together.wait();
                        finish_leftovers(&run, &log.pending_leftovers())
                    })
                })
                .collect();
            finishers.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(finished, [Ok(()), Ok(())]);
        assert_kept_once(&f, &root, &ws);
    }
}
