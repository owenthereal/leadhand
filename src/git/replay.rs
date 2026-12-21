//! The replay's Git core (design E4, G4, D22, D23): what leadhand records, checks and builds
//! when a card's branch conflicts with the run branch and one replay integrates it. The engine
//! wires these in; nothing here moves a branch, and only `write_tree` writes the checkout.
//!
//! - **The record.** `merge` keeps `git merge-tree --write-tree --messages -z`'s result as Git
//!   gives it: the exit status, the conflicted-file information and the informational records,
//!   with no conflict type inferred. It runs in an empty bare repository of leadhand's own that
//!   reads and writes the copy's objects (`Copy::checkout_git`), so no merge driver the copy's
//!   `config` or `info/attributes` names ever runs; the attributes are the run tip's
//!   (`GIT_ATTR_SOURCE`), as a merge in a checkout of the run tip reads them. `replay_set` lists
//!   every path where the merge's tree differs from the run tip: the card's whole change, new
//!   files included. `write_record` keeps both, with the commits and the sides' scratch paths,
//!   in `<run>/integrations/<id>.json` before anything changes.
//! - **The replay.** `write_tree` writes the replay set into the checkout as
//!   `git checkout-index` writes a tree, each blob's bytes as they are; `side` gives a conflict
//!   stage's bytes, for the worker to read beside the checkout.
//! - **The worker's lines.** `parse_resolutions` reads the `## Resolutions` section of the
//!   integrate worker's report (its syntax is on `parse_resolutions`).
//! - **The classification (D22).** `classify` sorts every path the replay wrote, that
//!   conflicted, or that differs from the run tip into replayed, resolved, an admitted worker
//!   edit, or refused, comparing the checkout's bytes with the record's objects by hashing them
//!   in the copy (`hash-object --stdin`, nothing written, no filter), never with the sides'
//!   scratch files, which a worker can rewrite. A path is read without following a symlink. At
//!   a gitlink, or a nested repository, only the run tip's entry is taken, as the candidate tree
//!   keeps it there, and nothing beneath one is (`Reason::Gitlink`).
//! - **Unverifiable conflicts (D23).** `unverifiable` names, from the classification, each
//!   reported conflict leadhand can't check: an informational record whose paths aren't all
//!   conflicted paths resolved by a line the checkout agrees with, and an exit status of 1 with
//!   no conflicted file.
//! - **The candidate tree.** `candidate_tree` is the run tip with exactly the classified paths
//!   as the checkout holds them, built in the copy; a gitlink is never staged.
//!
//! Every path is Git's bytes from `-z` output, kept as `PyStr` (`surrogateescape`), never a
//! lossy string. A Git call that fails is an error, never a pass.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

use rustix::fs::Mode;
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use super::copy::{DIR_FLAGS, Found, entry};
use super::{Copy, Git, split_nul};
use crate::error::{Error, Result};
use crate::state::RunPaths;
use crate::store::{fsync_dir, write_json_atomic};
use crate::wire::PyStr;

/// What `git merge-tree --write-tree --messages -z` reported, as Git gave it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeRecord {
    /// Git's exit status: 0 for a clean merge, 1 for one with conflicts.
    pub exit: i32,
    /// The merge's tree: conflicts as Git's merged tree holds them (content conflicts with
    /// markers, any other as Git left it).
    pub tree: String,
    /// The conflicted-file information: each path with each of its higher-order stages.
    pub conflicted: Vec<ConflictedEntry>,
    /// The informational records, in Git's order.
    pub messages: Vec<InfoRecord>,
}

/// One stage of one conflicted path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConflictedEntry {
    pub mode: u32,
    pub object: String,
    /// 1 for the merge base, 2 for the run tip, 3 for the card.
    pub stage: u8,
    pub path: PyStr,
}

/// One informational record: the paths it names, its type and its message, as Git wrote them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InfoRecord {
    pub paths: Vec<PyStr>,
    pub kind: PyStr,
    pub message: PyStr,
}

/// A path where the merge's tree differs from the run tip: its mode and blob there, or, with
/// mode 0 and no blob, its deletion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayEntry {
    pub path: PyStr,
    pub mode: u32,
    pub blob: Option<String>,
}

/// One side of a conflicted path, written to the dispatch's scratch folder for the worker to
/// read: never compared, since the worker can rewrite it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Side {
    pub path: PyStr,
    pub stage: u8,
    pub scratch: PyStr,
}

/// An integration, recorded before its replay changes anything (`write_record`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntegrationRecord {
    /// The merge base, the run tip and the card's recorded tip: the merge's three commits,
    /// whose IDs label its conflict markers.
    pub base: String,
    pub run_tip: String,
    pub card_tip: String,
    pub merge: MergeRecord,
    pub replay: Vec<ReplayEntry>,
    pub sides: Vec<Side>,
}

/// One line of the `## Resolutions` section (`parse_resolutions`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolution {
    Edited(PyStr),
    KeptBase(PyStr),
    KeptRun(PyStr),
    KeptCard(PyStr),
    Deleted(PyStr),
    /// What the worker did about informational record `n` (counted from 0).
    Message(usize),
    WorkerEdit(PyStr),
}

/// The card's allowed paths, as `classify` admits a worker edit inside them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AllowedPaths(Vec<PathBuf>);

impl AllowedPaths {
    /// A card entry names a relative path, optionally ending in `/` or `/**`. Ignore redundant
    /// separators and `.` components. Only an explicit root such as `.` yields an empty prefix.
    pub fn new(entries: &[String]) -> AllowedPaths {
        AllowedPaths(
            entries
                .iter()
                .filter_map(|entry| {
                    let entry = entry.strip_suffix("/**").unwrap_or(entry);
                    if entry.is_empty() || entry.contains(['*', '?', '[', '\0']) {
                        return None;
                    }
                    let mut prefix = PathBuf::new();
                    for part in Path::new(entry).components() {
                        match part {
                            Component::CurDir => {}
                            Component::Normal(name) => prefix.push(name),
                            _ => return None,
                        }
                    }
                    Some(prefix)
                })
                .collect(),
        )
    }

    /// Whether `path` is inside an entry: its bytes equal it, or it lies under it as a folder.
    pub fn contains(&self, path: &PyStr) -> bool {
        let Ok(path) = path.to_os() else {
            return false;
        };
        // Git paths must already be relative and in their tree spelling.
        if path.as_bytes().split(|&b| b == b'/').any(|part| {
            matches!(part, b"" | b"." | b"..")
                || part.contains(&0)
                || part.eq_ignore_ascii_case(b".git")
        }) {
            return false;
        }
        self.0
            .iter()
            .any(|entry| Path::new(&path).starts_with(entry))
    }
}

/// What `classify` made of each path, each list in path order. `refused` holds the refused
/// paths first, then the lines that apply to nothing: resolution lines on a path that didn't
/// conflict and `worker edit` lines on a path that isn't a worker edit, each kind in path
/// order, then `record <n>` lines that name no record, in line order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Classification {
    /// Replay paths that didn't conflict and are still as the replay wrote them.
    pub replayed: Vec<PyStr>,
    /// The resolution line of each conflicted path whose content agrees with it.
    pub resolved: Vec<Resolution>,
    /// Worker edits inside the card's allowed paths, each with a `worker edit` line.
    pub admitted_edits: Vec<PyStr>,
    pub refused: Vec<Refused>,
}

impl Classification {
    /// The paths it admits, each once, in path order: the replayed, the resolved and the
    /// admitted worker edits. They are what the integration's commit stages (D22, ruling 9),
    /// whether or not Git's status lists them (an ignore rule can match a file of the card's),
    /// and what the candidate tree holds as the checkout has them.
    pub fn admitted(&self) -> Vec<PyStr> {
        let paths: BTreeSet<&PyStr> = self
            .replayed
            .iter()
            .chain(self.resolved.iter().filter_map(resolved_path))
            .chain(&self.admitted_edits)
            .collect();
        paths.into_iter().cloned().collect()
    }
}

/// A path, or a line, that `classify` refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    /// `None` only for a `record <n>` line that names no record.
    pub path: Option<PyStr>,
    pub reason: Reason,
}

/// Why `classify` refused a path or a line. A worker edit refused (`NoLine`, `OutsideAllowed`)
/// voids the attempt through the violation path; anything else leaves the integration open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    /// A conflicted path with no resolution line.
    Unresolved,
    /// A conflicted path with two different resolution lines.
    Ambiguous,
    /// The checkout doesn't hold what the path's line says: not absent for `deleted`, not that
    /// side's bytes and mode for `kept …`, absent or no file for `edited`.
    Disagrees,
    /// `edited`, with the content and mode the replay wrote.
    SameAsReplay,
    /// `edited`, still holding one of this integration's conflict markers.
    MarkerLeft,
    /// A worker edit with no `worker edit` line.
    NoLine,
    /// A worker edit with a line, outside the card's allowed paths (or the card names none).
    OutsideAllowed,
    /// A resolution line for a path that isn't conflicted.
    NotConflicted,
    /// A `worker edit` line for a path that isn't a worker edit.
    NotAWorkerEdit,
    /// A `record <n>` line for a record Git didn't write: its index, counted from 0.
    NoSuchRecord(usize),
    /// A path where a conflict stage, the replay or the run tip holds a gitlink, or where the
    /// checkout holds a nested repository. The candidate tree never stages a gitlink and keeps
    /// the run tip's entry there, so nothing else is taken: not a line whose outcome isn't the
    /// run tip's entry (`kept run`, or a side the same as it), not the card's change there, and
    /// not a worker edit there. Beneath such a path (at a folder above it), nothing is taken.
    Gitlink,
}

/// A reported conflict leadhand can't verify (D23).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unverifiable {
    /// Informational record `i` (counted from 0).
    Record(usize),
    /// Git's exit status is 1 and its conflicted-file list is empty.
    ExitOnly,
}

/// The merge of `run_tip` and `card_tip` from `base`, in the copy (all three are to be commits
/// the copy holds), as `git merge-tree --write-tree --messages -z --merge-base` reports it. An
/// exit other than 0 or 1 is an error.
pub fn merge(copy: &Copy, base: &str, run_tip: &str, card_tip: &str) -> Result<MergeRecord> {
    in_copy(copy, "merge base", base)?;
    in_copy(copy, "run tip", run_tip)?;
    in_copy(copy, "card's tip", card_tip)?;
    let mut merge_base = OsString::from("--merge-base=");
    merge_base.push(base);
    let args = [
        os("merge-tree"),
        os("--write-tree"),
        os("--messages"),
        os("-z"),
        &merge_base,
        os(run_tip),
        os(card_tip),
    ];
    copy.with_scratch(|at, scratch| {
        // A repository of leadhand's own, made empty: the copy's `config` and
        // `info/attributes` are never read, so no merge driver they name runs.
        let (git, objects) = copy.checkout_git(at, scratch)?;
        let env = [
            ("GIT_OBJECT_DIRECTORY", objects.as_os_str()),
            ("GIT_ATTR_SOURCE", os(run_tip)),
        ];
        let out = git.output_env(&args, &env)?;
        match out.status.code() {
            Some(exit @ (0 | 1)) => parse_merge(exit, &out.stdout),
            _ => Err(git.failure(&args, &out)),
        }
    })
}

/// An error unless `sha` is a commit the copy holds.
fn in_copy(copy: &Copy, what: &str, sha: &str) -> Result<()> {
    if copy.has(sha) {
        Ok(())
    } else {
        Err(Error::msg(format!(
            "the {what} {sha:?} is not a commit in leadhand's copy of this run's commits"
        )))
    }
}

/// `merge-tree -z`'s output with `--messages`, exit `exit`: the tree, the conflicted-file
/// entries up to an empty field, then the records (a count, that many paths, the type, the
/// message), and nothing after the final NUL. Anything else is an error.
fn parse_merge(exit: i32, out: &[u8]) -> Result<MergeRecord> {
    if !matches!(exit, 0 | 1) {
        return Err(Error::msg(format!(
            "git merge-tree: exit {exit} is neither a clean merge nor one with conflicts"
        )));
    }
    let bad = |what: &str| Error::msg(format!("git merge-tree: output Git doesn't write ({what})"));
    let body = out.strip_suffix(b"\0").ok_or_else(|| bad("no final NUL"))?;
    let mut fields = body.split(|b| *b == 0);
    let tree = fields
        .next()
        .filter(|f| object_id(f))
        .ok_or_else(|| bad("no tree"))?;
    let mut conflicted = Vec::new();
    loop {
        match fields.next() {
            None => return Err(bad("no end to the conflicted-file list")),
            Some([]) => break,
            Some(field) => conflicted
                .push(conflicted_entry(field).ok_or_else(|| bad("a conflicted-file entry"))?),
        }
    }
    let mut messages = Vec::new();
    while let Some(count) = fields.next() {
        let count = decimal(count).ok_or_else(|| bad("a record's count of paths"))?;
        let mut next = || fields.next().ok_or_else(|| bad("a record cut short"));
        let mut paths = Vec::new();
        for _ in 0..count {
            paths.push(text(next()?));
        }
        let kind = text(next()?);
        let message = text(next()?);
        messages.push(InfoRecord {
            paths,
            kind,
            message,
        });
    }
    Ok(MergeRecord {
        exit,
        tree: String::from_utf8_lossy(tree).into_owned(),
        conflicted,
        messages,
    })
}

/// One conflicted-file entry, `<mode> <object> <stage>\t<path>`.
fn conflicted_entry(field: &[u8]) -> Option<ConflictedEntry> {
    let tab = field.iter().position(|b| *b == b'\t')?;
    let (meta, path) = (std::str::from_utf8(&field[..tab]).ok()?, &field[tab + 1..]);
    let mut parts = meta.split(' ');
    let (mode, object, stage) = (parts.next()?, parts.next()?, parts.next()?);
    let stage = match stage {
        "1" => 1,
        "2" => 2,
        "3" => 3,
        _ => return None,
    };
    if parts.next().is_some() || path.is_empty() || !object_id(object.as_bytes()) {
        return None;
    }
    Some(ConflictedEntry {
        mode: octal(mode)?,
        object: object.to_string(),
        stage,
        path: text(path),
    })
}

/// A mode as Git writes it, in octal.
fn octal(digits: &str) -> Option<u32> {
    if digits.is_empty() || !digits.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return None;
    }
    u32::from_str_radix(digits, 8).ok()
}

/// A count as Git writes it, in decimal.
fn decimal(digits: &[u8]) -> Option<usize> {
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// A full object ID: 40 or 64 lowercase hex digits.
fn object_id(id: &[u8]) -> bool {
    matches!(id.len(), 40 | 64) && id.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Git's bytes, kept as `surrogateescape` keeps them.
fn text(bytes: &[u8]) -> PyStr {
    PyStr::from_os(OsStr::from_bytes(bytes))
}

/// Every path where `record`'s tree differs from `run_tip`, in Git's order: the files the
/// replay writes, the card's whole change, new files included.
pub fn replay_set(copy: &Copy, run_tip: &str, record: &MergeRecord) -> Result<Vec<ReplayEntry>> {
    in_copy(copy, "run tip", run_tip)?;
    if !object_id(record.tree.as_bytes()) {
        return Err(Error::msg(format!(
            "the merge's tree {:?} is not an object ID",
            record.tree
        )));
    }
    let out = copy.git().run(&[
        os("diff-tree"),
        os("-r"),
        os("-z"),
        os("--no-renames"),
        os("--no-abbrev"),
        os("--ignore-submodules=none"),
        os(run_tip),
        os(&record.tree),
    ])?;
    let fields = split_nul(&out);
    let (pairs, rest) = fields.as_chunks::<2>();
    let bad = || Error::msg("git diff-tree: output Git doesn't write");
    if !rest.is_empty() {
        return Err(bad());
    }
    let mut set = Vec::new();
    for [meta, path] in pairs {
        // `:<old mode> <new mode> <old object> <new object> <status>`
        let meta = std::str::from_utf8(meta).map_err(|_| bad())?;
        let parts: Vec<&str> = meta.strip_prefix(':').ok_or_else(bad)?.split(' ').collect();
        let [_, mode, _, object, _] = parts.as_slice() else {
            return Err(bad());
        };
        let mode = octal(mode).ok_or_else(bad)?;
        if !object_id(object.as_bytes()) {
            return Err(bad());
        }
        set.push(ReplayEntry {
            path: text(path),
            mode,
            blob: (mode != 0).then(|| object.to_string()),
        });
    }
    Ok(set)
}

/// Writes integration `id`'s record to `<run>/integrations/<id>.json`, replacing it whole. An
/// ID that isn't a plain file name is refused.
pub fn write_record(paths: &RunPaths, id: &str, record: &IntegrationRecord) -> Result<()> {
    let path = record_path(paths, id)?;
    let dir = path.parent().unwrap_or(Path::new("."));
    match std::fs::create_dir(dir) {
        // The folder's own entry is made durable before the record in it.
        Ok(()) => fsync_dir(match dir.parent() {
            Some(up) if !up.as_os_str().is_empty() => up,
            _ => Path::new("."),
        })?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(Error::io(dir, e)),
    }
    write_json_atomic(&path, record)
}

/// Integration `id`'s record, as `write_record` wrote it; an error when it is missing or isn't
/// one.
pub fn read_record(paths: &RunPaths, id: &str) -> Result<IntegrationRecord> {
    let path = record_path(paths, id)?;
    let bytes = std::fs::read(&path).map_err(|e| Error::io(&path, e))?;
    serde_json::from_slice(&bytes).map_err(|e| {
        Error::msg(format!(
            "{}: not an integration record ({e})",
            path.display()
        ))
    })
}

/// `integrations/<id>.json`, for an ID that is a plain file name.
fn record_path(paths: &RunPaths, id: &str) -> Result<PathBuf> {
    if id.is_empty() || id.starts_with('.') || id.contains(['/', '\0']) {
        return Err(Error::msg(format!(
            "refused: {id:?} is not an integration ID (a plain file name)"
        )));
    }
    Ok(paths.integration(id))
}

/// A recorded replay path is part of the card. Refuse a collision instead of silently
/// dropping it or treating a dispatch's private files as the resolution.
fn refuse_scratch<'a>(work: &Path, paths: impl Iterator<Item = &'a PyStr>) -> Result<()> {
    let scratch = super::stage::Scratch::at(work)?;
    for path in paths {
        if scratch.contains(path.as_wtf8()) {
            return Err(Error::msg(format!(
                "refused: integration path {} conflicts with the workspace's scratch folder",
                path.shown()
            )));
        }
    }
    Ok(())
}

/// Writes `record`'s replay set into the checkout at `work` (design E4, "The replay"): every
/// path where the merge's tree differs from the run tip, as `git checkout-index --force` writes
/// it from that tree. A deleted path is removed first (a folder with everything in it, never
/// following a symlink); then each other path is written over whatever is in its way: a file
/// with its mode, a symlink, or, for a gitlink, a folder. The bytes are each blob's own: the
/// checkout reads the copy's objects in an empty repository of leadhand's own, with an empty
/// tree as its only source of attributes, so no filter, line-ending or encoding conversion
/// applies and `classify` finds an untouched path as the replay wrote it. Nothing else in the
/// checkout is touched, its index and its branch included. Repeat-safe: writing it again gives
/// the same files.
pub fn write_tree(copy: &Copy, record: &IntegrationRecord, work: &Path) -> Result<()> {
    refuse_scratch(work, record.replay.iter().map(|e| &e.path))?;
    let root =
        rustix::fs::open(work, DIR_FLAGS, Mode::empty()).map_err(|e| Error::io(work, e.into()))?;
    let mut written = Vec::new();
    for entry in &record.replay {
        let rel = entry.path.to_os()?.as_bytes().to_vec();
        if entry.mode == 0 {
            super::copy::remove(&root, &rel, work)?;
        } else {
            written.extend_from_slice(&rel);
            written.push(0);
        }
    }
    if written.is_empty() {
        return Ok(());
    }
    copy.with_scratch(|at, scratch| {
        let (git, objects) = copy.checkout_git(at, scratch)?;
        let index = scratch.join("index");
        let objects_env = [("GIT_OBJECT_DIRECTORY", objects.as_os_str())];
        let empty = git.run_env_input(&[os("mktree")], &objects_env, b"")?;
        let empty = String::from_utf8_lossy(empty.trim_ascii_end()).into_owned();
        let env = [
            ("GIT_OBJECT_DIRECTORY", objects.as_os_str()),
            ("GIT_INDEX_FILE", index.as_os_str()),
            ("GIT_ATTR_SOURCE", os(&empty)),
        ];
        git.run_env(&[os("read-tree"), os(&record.merge.tree)], &env)?;
        let mut env = env.to_vec();
        env.push(("GIT_WORK_TREE", work.as_os_str()));
        git.run_env_input(
            &[os("checkout-index"), os("--force"), os("--stdin"), os("-z")],
            &env,
            &written,
        )?;
        Ok(())
    })
}

/// The bytes of one stage of a conflicted path (a blob's content, a symlink's target), for
/// the worker to read beside the checkout; `None` for a gitlink, which holds a commit.
pub fn side(copy: &Copy, entry: &ConflictedEntry) -> Result<Option<Vec<u8>>> {
    if entry.mode == GITLINK {
        return Ok(None);
    }
    copy.git()
        .run(&[os("cat-file"), os("blob"), os(&entry.object)])
        .map(Some)
}

/// The lines of the `## Resolutions` section of an integrate worker's report, in order; none
/// when the report has no such section.
///
/// The syntax (the integrate brief and the handback contract quote it word for word):
///
/// > Write a `## Resolutions` section in your report. It starts at a line that reads
/// > `## Resolutions` and ends at the next line that starts with `# ` or `## `, or at the end of
/// > the report. Every line in it is blank or one of these, one item per line:
/// >
/// > - `- edited: <path>`: a conflicted path you resolved by editing it;
/// > - `- kept base: <path>`, `- kept run: <path>` or `- kept card: <path>`: a conflicted path
/// >   you resolved by keeping that side exactly, its bytes and mode, or its absence where that
/// >   side deleted it;
/// > - `- deleted: <path>`: a conflicted path you resolved by deleting it;
/// > - `- record <n>: <what was done>`: for each of Git's informational records that names no
/// >   conflicted path, what you did about it, where `<n>` counts the records from 1 in the
/// >   order the brief lists them;
/// > - `- worker edit: <path>: <why>`: each path you changed that is neither a conflicted path
/// >   nor the card's own change as the replay wrote it, and why.
/// >
/// > Write `<path>` as `git status` writes it: as it is, or in double quotes with Git's C
/// > escapes (`\n`, `\t`, `\"`, `\\`, and three octal digits for a byte, as in `"a\nb"` or
/// > `"\377x"`) where Git would quote it. A path with a newline or a byte that isn't UTF-8 must
/// > be quoted, as must one that starts with `"`, and one that holds `: ` on a `worker edit`
/// > line. A path as it is runs to the end of the line, except on a `worker edit` line, where
/// > it ends at the first `: `. Anything else in the section is an error: an unknown action, a
/// > line in another form, or a quote that isn't closed or holds an escape Git doesn't write.
pub fn parse_resolutions(report: &str) -> Result<Vec<Resolution>> {
    let (mut seen, mut inside) = (false, false);
    let mut lines = Vec::new();
    for (n, line) in report.lines().enumerate() {
        if line.trim_end() == "## Resolutions" {
            if seen {
                return Err(Error::msg(format!(
                    "line {}: a second ## Resolutions section",
                    n + 1
                )));
            }
            (seen, inside) = (true, true);
        } else if inside && (line.starts_with("# ") || line.starts_with("## ")) {
            inside = false;
        } else if inside && !line.trim().is_empty() {
            let read = resolution(line).map_err(|why| {
                Error::msg(format!("## Resolutions, line {}: {why}: {line:?}", n + 1))
            })?;
            lines.push(read);
        }
    }
    Ok(lines)
}

/// What the report's `- record <n>: <what was done>` lines say, by record (counted from 0), in
/// the section `parse_resolutions` reads; the last line for a record stands. For the status,
/// which names the worker's line beside Git's message: nothing is checked against it.
pub fn record_lines(report: &str) -> BTreeMap<usize, String> {
    let mut inside = false;
    let mut out = BTreeMap::new();
    for line in report.lines() {
        if line.trim_end() == "## Resolutions" {
            inside = true;
        } else if inside && (line.starts_with("# ") || line.starts_with("## ")) {
            inside = false;
        } else if inside
            && let Some((action, rest)) = line.strip_prefix("- ").and_then(|i| i.split_once(": "))
            && let Some(n) = action
                .strip_prefix("record ")
                .and_then(|n| decimal(n.as_bytes()))
                .filter(|n| *n >= 1)
        {
            out.insert(n - 1, rest.trim().to_string());
        }
    }
    out
}

/// `path` as a resolution line holds it, for the brief: as it is where `parse_resolutions`
/// reads it back as it is on any line, else in Git's C quotes (a control character, a
/// backslash, a leading `"`, a `: `, a space at either end, a byte that isn't UTF-8).
pub fn quoted(path: &PyStr) -> String {
    let bytes = match path.to_os() {
        Ok(os) => os.into_vec(),
        Err(_) => path.as_wtf8().to_vec(),
    };
    let plain = std::str::from_utf8(&bytes).is_ok_and(|s| {
        !s.is_empty()
            && !s.starts_with('"')
            && !s.contains(": ")
            && s.trim() == s
            && !s.chars().any(|c| c.is_control() || c == '\\')
    });
    if plain {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    let mut out = String::from("\"");
    for &b in &bytes {
        match b {
            b'\n' => out.push_str("\\n"),
            b'\t' => out.push_str("\\t"),
            b'\r' => out.push_str("\\r"),
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7e => out.push(char::from(b)),
            _ => out.push_str(&format!("\\{b:03o}")),
        }
    }
    out.push('"');
    out
}

/// One item of the `## Resolutions` section.
fn resolution(line: &str) -> std::result::Result<Resolution, String> {
    let item = line.strip_prefix("- ").ok_or("not a `- ` item")?;
    let (action, rest) = item.split_once(": ").ok_or("no `: ` after the action")?;
    let path = || whole_path(rest);
    Ok(match action {
        "edited" => Resolution::Edited(path()?),
        "kept base" => Resolution::KeptBase(path()?),
        "kept run" => Resolution::KeptRun(path()?),
        "kept card" => Resolution::KeptCard(path()?),
        "deleted" => Resolution::Deleted(path()?),
        "worker edit" => {
            let (path, why) = path_then_why(rest)?;
            if why.trim().is_empty() {
                return Err("no reason after the path".into());
            }
            Resolution::WorkerEdit(path)
        }
        _ => {
            let n = action
                .strip_prefix("record ")
                .and_then(|n| decimal(n.as_bytes()))
                .filter(|n| *n >= 1)
                .ok_or("an unknown action")?;
            if rest.trim().is_empty() {
                return Err("nothing said about the record".into());
            }
            Resolution::Message(n - 1)
        }
    })
}

/// A path that runs to the end of the line: as it is, or quoted.
fn whole_path(rest: &str) -> std::result::Result<PyStr, String> {
    if rest.starts_with('"') {
        let (bytes, after) = unquote(rest)?;
        if !after.is_empty() {
            return Err("text after the closing quote".into());
        }
        Ok(text(&bytes))
    } else if rest.is_empty() {
        Err("no path".into())
    } else {
        Ok(text(rest.as_bytes()))
    }
}

/// A `worker edit` line's path, as it is up to the first `: ` or quoted, and its reason.
fn path_then_why(rest: &str) -> std::result::Result<(PyStr, &str), String> {
    let (path, why) = if rest.starts_with('"') {
        let (bytes, after) = unquote(rest)?;
        let why = after
            .strip_prefix(": ")
            .ok_or("no `: ` after the quoted path")?;
        (bytes, why)
    } else {
        let (path, why) = rest.split_once(": ").ok_or("no `: ` after the path")?;
        (path.as_bytes().to_vec(), why)
    };
    if path.is_empty() {
        return Err("no path".into());
    }
    Ok((text(&path), why))
}

/// A path in Git's C quotes at the start of `s`: its bytes, and what follows the closing quote.
fn unquote(s: &str) -> std::result::Result<(Vec<u8>, &str), String> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 1;
    loop {
        match b.get(i) {
            None => return Err("a quote that isn't closed".into()),
            Some(b'"') => break,
            Some(b'\\') => {
                let byte = match b.get(i + 1) {
                    Some(b'a') => 7,
                    Some(b'b') => 8,
                    Some(b't') => b'\t',
                    Some(b'n') => b'\n',
                    Some(b'v') => 11,
                    Some(b'f') => 12,
                    Some(b'r') => b'\r',
                    Some(b'"') => b'"',
                    Some(b'\\') => b'\\',
                    Some(d @ b'0'..=b'3') => {
                        let digits = [Some(d), b.get(i + 2), b.get(i + 3)];
                        let mut value = 0;
                        for digit in digits {
                            match digit {
                                Some(d @ b'0'..=b'7') => value = value * 8 + (d - b'0'),
                                _ => return Err("an octal escape without three digits".into()),
                            }
                        }
                        out.push(value);
                        i += 4;
                        continue;
                    }
                    _ => return Err("an escape Git doesn't write".into()),
                };
                out.push(byte);
                i += 2;
            }
            Some(&byte) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    if out.is_empty() {
        return Err("an empty quoted path".into());
    }
    Ok((out, &s[i + 1..]))
}

/// Classifies every path that conflicted (`record.merge.conflicted`), that the replay wrote
/// (`record.replay`), or that differs from the run tip in `checkout` (`changed`, as the
/// caller lists it with the commit's exclusions), exactly once (D22):
///
/// - **resolved:** a conflicted path with exactly one resolution line (`edited`, `kept …`,
///   `deleted`) that the checkout agrees with: `deleted`, absent (or a plain folder); `kept …`,
///   that stage's bytes and mode, or absent where that side has none; `edited`, a file or
///   symlink whose content or mode differs from what the replay wrote, holding none of this
///   integration's conflict markers (a line that starts with a run of `<`, `|` or `>`, a space
///   and the ID of the run tip, the card or the merge base). A gitlink stage is held by a
///   folder, nested repository or not; its commit isn't checked.
/// - **replayed:** a replay path that didn't conflict and is still as the replay wrote it.
/// - **a worker edit:** anything else; admitted only with a `worker edit` line and inside
///   `allowed`.
///
/// At a gitlink path (a conflict stage, the replay or the run tip holds a gitlink there, or the
/// checkout holds a nested repository), the candidate tree keeps the run tip's entry, so only
/// that entry is taken: a conflicted path resolves only by a line whose outcome is the run tip's
/// entry (`kept run`, or a side the same as it). Beneath one (such a gitlink, or nested
/// repository, is at a folder above the path), nothing is taken, whatever the caller's
/// `changed` leaves out. At or beneath one, any other line is refused as `Reason::Gitlink`, as
/// are the card's change as the replay wrote it and a worker edit that has its line inside
/// `allowed`; a worker edit without them is refused as any other is (`NoLine`,
/// `OutsideAllowed`).
///
/// A line that applies to nothing is refused too. A Git call or a read that fails is an error.
pub fn classify(
    copy: &Copy,
    record: &IntegrationRecord,
    checkout: &Path,
    changed: &[PyStr],
    resolutions: &[Resolution],
    allowed: &AllowedPaths,
) -> Result<Classification> {
    let look = Checkout::open(copy, checkout)?;
    let mut stages: BTreeMap<&PyStr, [Option<Object>; 3]> = BTreeMap::new();
    for e in &record.merge.conflicted {
        let side = match e.stage {
            1..=3 => usize::from(e.stage - 1),
            _ => return Err(Error::msg(format!("the record holds stage {}", e.stage))),
        };
        stages.entry(&e.path).or_default()[side] = Some((e.mode, e.object.clone()));
    }
    let replay: BTreeMap<&PyStr, &ReplayEntry> =
        record.replay.iter().map(|e| (&e.path, e)).collect();
    let mut lines: BTreeMap<&PyStr, Vec<&Resolution>> = BTreeMap::new();
    let mut edit_lines = BTreeSet::new();
    let mut record_lines = Vec::new();
    for line in resolutions {
        if let Some(path) = resolved_path(line) {
            let said = lines.entry(path).or_default();
            if !said.contains(&line) {
                said.push(line);
            }
        } else if let Resolution::WorkerEdit(path) = line {
            edit_lines.insert(path);
        } else if let Resolution::Message(n) = line {
            record_lines.push(*n);
        }
    }
    let labels = [
        record.run_tip.as_str(),
        record.card_tip.as_str(),
        record.base.as_str(),
    ];
    let paths: BTreeSet<&PyStr> = stages
        .keys()
        .chain(replay.keys())
        .copied()
        .chain(changed)
        .collect();
    let mut out = Classification::default();
    let mut edits = BTreeSet::new();
    let mut refuse = |path: &PyStr, reason| {
        out.refused.push(Refused {
            path: Some(path.clone()),
            reason,
        })
    };
    let is_gitlink = |entry: Option<&Object>| entry.is_some_and(|(mode, _)| *mode == GITLINK);
    // The paths where the record holds a gitlink: a conflict's stage, or the replay's entry.
    let mut recorded = BTreeSet::new();
    for (path, sides) in &stages {
        if sides.iter().any(|side| is_gitlink(side.as_ref())) {
            recorded.insert(path.to_os()?.into_vec());
        }
    }
    for e in record.replay.iter().filter(|e| e.mode == GITLINK) {
        recorded.insert(e.path.to_os()?.into_vec());
    }
    // Whether a folder above `path` is a gitlink (in the record or the run tip) or a nested
    // repository (in the checkout); each folder is looked at once.
    let mut linked: BTreeMap<Vec<u8>, bool> = BTreeMap::new();
    let mut linked_above = |path: &PyStr| -> Result<bool> {
        let rel = path.to_os()?.into_vec();
        let folders = rel.iter().enumerate().filter(|&(i, &b)| b == b'/' && i > 0);
        for folder in folders.map(|(i, _)| &rel[..i]) {
            let found = match linked.get(folder) {
                Some(&found) => found,
                None => {
                    let at = text(folder);
                    let found = recorded.contains(folder)
                        || matches!(look.held(&at)?, Held::Nested)
                        || is_gitlink(tree_entry(copy.git(), &record.run_tip, &at)?.as_ref());
                    linked.insert(folder.to_vec(), found);
                    found
                }
            };
            if found {
                return Ok(true);
            }
        }
        Ok(false)
    };
    let (mut replayed, mut resolved, mut admitted) = (Vec::new(), Vec::new(), Vec::new());
    for path in paths {
        let under = linked_above(path)?;
        let held = look.held(path)?;
        let run = tree_entry(copy.git(), &record.run_tip, path)?;
        let run_gitlink = is_gitlink(run.as_ref());
        let entry = replay.get(path);
        let entry_gitlink = entry.is_some_and(|e| e.mode == GITLINK);
        if let Some(sides) = stages.get(path) {
            let gitlink = run_gitlink
                || matches!(held, Held::Nested)
                || sides.iter().any(|side| is_gitlink(side.as_ref()))
                || entry_gitlink;
            let said = lines.get(path).map_or(&[][..], Vec::as_slice);
            let why = match said {
                [] => Some(Reason::Unresolved),
                // The candidate tree keeps the run tip's entry at a gitlink and stages nothing
                // beneath one: nothing else is taken.
                [line] if under || (gitlink && outcome(line, sides) != Some(run.as_ref())) => {
                    Some(Reason::Gitlink)
                }
                [line] => look.check(record, path, &held, sides, line, labels)?,
                _ => Some(Reason::Ambiguous),
            };
            match why {
                None => resolved.push(said[0].clone()),
                Some(why) => refuse(path, why),
            }
            continue;
        }
        if let Some(entry) = entry {
            let wrote = entry.blob.clone().map(|blob| (entry.mode, blob));
            if look.agrees(&held, wrote.as_ref())? {
                // The card's change at or beneath a gitlink, which the candidate tree never
                // stages.
                if entry_gitlink || run_gitlink || under {
                    refuse(path, Reason::Gitlink);
                } else {
                    replayed.push(path.clone());
                }
                continue;
            }
        }
        // Neither a conflict nor the card's change as the replay wrote it: a worker edit.
        edits.insert(path);
        if !edit_lines.contains(path) {
            refuse(path, Reason::NoLine);
        } else if !allowed.contains(path) {
            refuse(path, Reason::OutsideAllowed);
        } else if under || run_gitlink || entry_gitlink || matches!(held, Held::Nested) {
            refuse(path, Reason::Gitlink);
        } else {
            admitted.push(path.clone());
        }
    }
    // Lines that apply to nothing.
    for path in lines.keys().filter(|path| !stages.contains_key(*path)) {
        refuse(path, Reason::NotConflicted);
    }
    for path in edit_lines.iter().filter(|path| !edits.contains(*path)) {
        refuse(path, Reason::NotAWorkerEdit);
    }
    for n in record_lines {
        if n >= record.merge.messages.len() {
            out.refused.push(Refused {
                path: None,
                reason: Reason::NoSuchRecord(n),
            });
        }
    }
    out.replayed = replayed;
    out.resolved = resolved;
    out.admitted_edits = admitted;
    Ok(out)
}

/// The paths where `checkout` isn't the replay of `record` as recorded: of those the replay
/// wrote (`record.replay`), that conflicted, or that differ from the run tip in `checkout`
/// (`changed`, as the caller lists it with the commit's exclusions), each that doesn't hold
/// the merge's tree's entry, as the replay wrote it (`Checkout::agrees`: its bytes, with no
/// filter, and its mode). Empty when the checkout is the replay as recorded (spec E4's crash
/// safety, before anything is dispatched to the integration).
pub fn not_as_written(
    copy: &Copy,
    record: &IntegrationRecord,
    checkout: &Path,
    changed: &[PyStr],
) -> Result<Vec<PyStr>> {
    let look = Checkout::open(copy, checkout)?;
    let replay: BTreeMap<&PyStr, &ReplayEntry> =
        record.replay.iter().map(|e| (&e.path, e)).collect();
    let paths: BTreeSet<&PyStr> = replay
        .keys()
        .copied()
        .chain(record.merge.conflicted.iter().map(|e| &e.path))
        .chain(changed)
        .collect();
    let mut out = Vec::new();
    for path in paths {
        let wrote = match replay.get(path) {
            Some(e) => e.blob.clone().map(|blob| (e.mode, blob)),
            None => tree_entry(copy.git(), &record.merge.tree, path)?,
        };
        if !look.agrees(&look.held(path)?, wrote.as_ref())? {
            out.push(path.clone());
        }
    }
    Ok(out)
}

/// The path a resolution line (`edited`, `kept …`, `deleted`) names; `None` for another line.
fn resolved_path(line: &Resolution) -> Option<&PyStr> {
    match line {
        Resolution::Edited(path)
        | Resolution::KeptBase(path)
        | Resolution::KeptRun(path)
        | Resolution::KeptCard(path)
        | Resolution::Deleted(path) => Some(path),
        Resolution::Message(_) | Resolution::WorkerEdit(_) => None,
    }
}

/// What a `kept …` or `deleted` line says a conflicted path holds, given its stages: that
/// side's entry, or none; `None` for any other line.
fn outcome<'s>(line: &Resolution, sides: &'s [Option<Object>; 3]) -> Option<Option<&'s Object>> {
    match line {
        Resolution::KeptBase(_) => Some(sides[0].as_ref()),
        Resolution::KeptRun(_) => Some(sides[1].as_ref()),
        Resolution::KeptCard(_) => Some(sides[2].as_ref()),
        Resolution::Deleted(_) => Some(None),
        Resolution::Edited(_) | Resolution::Message(_) | Resolution::WorkerEdit(_) => None,
    }
}

/// A mode and object ID, as Git records them at a path.
type Object = (u32, String);

const REGULAR: u32 = 0o100644;
const EXECUTABLE: u32 = 0o100755;
const SYMLINK: u32 = 0o120000;
const GITLINK: u32 = 0o160000;

/// What the checkout holds at a path, read without following a symlink.
enum Held {
    /// Nothing, or something reached only through a symlink or a file on the way.
    Absent,
    /// A folder with nothing named `.git` in it.
    Folder,
    /// A folder with something named `.git` in it: a nested repository.
    Nested,
    File {
        exec: bool,
        bytes: Vec<u8>,
    },
    Link(Vec<u8>),
    /// A FIFO, a socket or a device.
    Other,
}

/// The checkout, opened once without following a symlink, and the copy that hashes what it
/// holds.
struct Checkout<'a> {
    copy: &'a Copy,
    root: OwnedFd,
    path: &'a Path,
}

impl<'a> Checkout<'a> {
    fn open(copy: &'a Copy, path: &'a Path) -> Result<Checkout<'a>> {
        let root = rustix::fs::open(path, DIR_FLAGS, Mode::empty())
            .map_err(|e| Error::io(path, e.into()))?;
        Ok(Checkout { copy, root, path })
    }

    /// What the checkout holds at `path`.
    fn held(&self, path: &PyStr) -> Result<Held> {
        let mut rel = path.to_os()?.into_vec();
        let held = self.held_at(&rel)?;
        if !matches!(held, Held::Folder) {
            return Ok(held);
        }
        rel.extend_from_slice(b"/.git");
        Ok(match self.held_at(&rel)? {
            Held::Absent => Held::Folder,
            _ => Held::Nested,
        })
    }

    fn held_at(&self, rel: &[u8]) -> Result<Held> {
        let shown = || self.path.join(OsStr::from_bytes(rel));
        match entry(&self.root, rel) {
            Ok(Found::File(mut file, exec)) => {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)
                    .map_err(|e| Error::io(&shown(), e))?;
                Ok(Held::File { exec, bytes })
            }
            Ok(Found::Link(target)) => Ok(Held::Link(target)),
            Ok(Found::Folder) => Ok(Held::Folder),
            Ok(Found::Other) => Ok(Held::Other),
            Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => Ok(Held::Absent),
            Err(e) => Err(Error::io(&shown(), e.into())),
        }
    }

    /// The blob ID of `bytes` in the copy, with no filter; written there with `write`.
    fn blob(&self, bytes: &[u8], write: bool) -> Result<String> {
        let mut args = vec![os("hash-object"), os("--stdin")];
        if write {
            args.push(os("-w"));
        }
        let out = self.copy.git().run_input(&args, bytes)?;
        let id = out.trim_ascii_end();
        if !object_id(id) {
            return Err(Error::msg("git hash-object: output Git doesn't write"));
        }
        Ok(String::from_utf8_lossy(id).into_owned())
    }

    /// Whether `held` is `want`: absent, or a plain folder, for no entry; a folder, nested
    /// repository or not, for a gitlink (its commit unchecked); else a file with that executable
    /// bit, or a symlink, whose bytes hash to its ID. A nested repository is nothing else.
    fn agrees(&self, held: &Held, want: Option<&Object>) -> Result<bool> {
        Ok(match (want, held) {
            (None, Held::Absent | Held::Folder) => true,
            (Some((GITLINK, _)), Held::Folder | Held::Nested) => true,
            (Some((mode, id)), Held::File { exec, bytes }) if mode & 0o170000 == 0o100000 => {
                *exec == (*mode == EXECUTABLE) && self.blob(bytes, false)? == *id
            }
            (Some((SYMLINK, id)), Held::Link(target)) => self.blob(target, false)? == *id,
            _ => false,
        })
    }

    /// Why `line` doesn't resolve the conflicted `path`, whose stages are `sides` and where the
    /// checkout holds `held`; `None` when the checkout agrees with it.
    fn check(
        &self,
        record: &IntegrationRecord,
        path: &PyStr,
        held: &Held,
        sides: &[Option<Object>; 3],
        line: &Resolution,
        labels: [&str; 3],
    ) -> Result<Option<Reason>> {
        if let Some(want) = outcome(line, sides) {
            return Ok((!self.agrees(held, want)?).then_some(Reason::Disagrees));
        }
        // Past `kept …` and `deleted`, only `edited` resolves a path.
        let Resolution::Edited(_) = line else {
            return Ok(Some(Reason::Disagrees));
        };
        let content = match held {
            Held::File { bytes, .. } => bytes,
            Held::Link(target) => target,
            _ => return Ok(Some(Reason::Disagrees)),
        };
        if has_marker(content, labels) {
            return Ok(Some(Reason::MarkerLeft));
        }
        let wrote = tree_entry(self.copy.git(), &record.merge.tree, path)?;
        Ok(self
            .agrees(held, wrote.as_ref())?
            .then_some(Reason::SameAsReplay))
    }
}

/// Whether `bytes` holds one of this integration's conflict markers: a line that starts with a
/// run of `<`, `|` or `>` (any length, as `conflict-marker-size` sets it), a space and one of
/// `labels`, followed by the line's end or a `:` (Git's `<label>:<path>` for a renamed path).
fn has_marker(bytes: &[u8], labels: [&str; 3]) -> bool {
    bytes.split(|b| *b == b'\n').any(|line| {
        let Some(&mark @ (b'<' | b'|' | b'>')) = line.first() else {
            return false;
        };
        let run = line.iter().take_while(|b| **b == mark).count();
        let Some(rest) = line[run..].strip_prefix(b" ") else {
            return false;
        };
        labels.iter().any(|label| {
            rest.strip_prefix(label.as_bytes())
                .is_some_and(|end| matches!(end, [] | [b'\r'] | [b':', ..]))
        })
    })
}

/// The entry `ls-tree` lists for exactly `path` in `treeish`: its mode and object ID; `None`
/// when there is none.
fn tree_entry(git: &Git, treeish: &str, path: &PyStr) -> Result<Option<Object>> {
    let rel = path.to_os()?;
    let out = git.run(&[
        os("--literal-pathspecs"),
        os("ls-tree"),
        os("-z"),
        os(treeish),
        os("--"),
        &rel,
    ])?;
    let bad = || {
        Error::msg(format!(
            "git ls-tree: output Git doesn't write for {treeish}"
        ))
    };
    for listed in split_nul(&out) {
        let tab = listed.iter().position(|b| *b == b'\t').ok_or_else(bad)?;
        if listed[tab + 1..] != *rel.as_bytes() {
            continue;
        }
        let meta = std::str::from_utf8(&listed[..tab]).map_err(|_| bad())?;
        let parts: Vec<&str> = meta.split(' ').collect();
        let [mode, _, id] = parts.as_slice() else {
            return Err(bad());
        };
        if !object_id(id.as_bytes()) {
            return Err(bad());
        }
        return Ok(Some((octal(mode).ok_or_else(bad)?, id.to_string())));
    }
    Ok(None)
}

/// The reported conflicts leadhand can't verify (D23), given `classify`'s classification of
/// the checkout: `Record(i)` for each informational record other than `Auto-merging` (so a type
/// a later Git spells differently still counts as a conflict) that names no path, or any path
/// that isn't a conflicted path the classification resolved (by a line the checkout agrees
/// with); then `ExitOnly` when Git's exit status is 1 and its conflicted-file list is empty,
/// whatever records there are.
pub fn unverifiable(
    record: &IntegrationRecord,
    classification: &Classification,
) -> Vec<Unverifiable> {
    let conflicted: BTreeSet<&PyStr> = record.merge.conflicted.iter().map(|e| &e.path).collect();
    let resolved: BTreeSet<&PyStr> = classification
        .resolved
        .iter()
        .filter_map(resolved_path)
        .collect();
    let verified = |paths: &[PyStr]| {
        !paths.is_empty()
            && paths
                .iter()
                .all(|path| conflicted.contains(path) && resolved.contains(path))
    };
    let mut out: Vec<Unverifiable> = record
        .merge
        .messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.kind.as_wtf8() != AUTO_MERGING && !verified(&m.paths))
        .map(|(i, _)| Unverifiable::Record(i))
        .collect();
    if record.merge.exit == 1 && record.merge.conflicted.is_empty() {
        out.push(Unverifiable::ExitOnly);
    }
    out
}

/// The type of Git's informational record that reports no conflict.
const AUTO_MERGING: &[u8] = b"Auto-merging";

/// The tree leadhand would commit: `run_tip`'s, with each of the classification's replayed,
/// resolved and admitted paths as `checkout` holds it now (a file's bytes and executable bit, a
/// symlink's target, never followed, with no filter; absent, or a plain folder, as no entry),
/// written in the copy. A gitlink is never staged: a path the run tip holds a gitlink at, or
/// that the checkout holds a nested repository at, keeps the run tip's entry (`classify` takes
/// nothing else there). Anything else at a path is an error, as is a tree that differs from the
/// run tip anywhere else.
pub fn candidate_tree(
    copy: &Copy,
    run_tip: &str,
    classification: &Classification,
    checkout: &Path,
) -> Result<String> {
    in_copy(copy, "run tip", run_tip)?;
    let look = Checkout::open(copy, checkout)?;
    let git = copy.git();
    let staged: BTreeSet<PyStr> = classification.admitted().into_iter().collect();
    refuse_scratch(checkout, staged.iter())?;
    let zero = "0".repeat(run_tip.len());
    // Removals first, then additions: a folder that a file replaces is gone before it lands.
    let (mut removals, mut additions) = (Vec::new(), Vec::new());
    for path in &staged {
        if tree_entry(git, run_tip, path)?.is_some_and(|(mode, _)| mode == GITLINK) {
            continue;
        }
        let (mode, id) = match look.held(path)? {
            Held::Absent | Held::Folder => (0, zero.clone()),
            Held::Nested => continue,
            Held::File { exec, bytes } => {
                let mode = if exec { EXECUTABLE } else { REGULAR };
                (mode, look.blob(&bytes, true)?)
            }
            Held::Link(target) => (SYMLINK, look.blob(&target, true)?),
            Held::Other => {
                return Err(Error::msg(format!(
                    "{} is neither a file, a symlink nor a folder: Git can't stage it",
                    checkout.join(path.to_os()?).display()
                )));
            }
        };
        let list = if mode == 0 {
            &mut removals
        } else {
            &mut additions
        };
        list.extend_from_slice(format!("{mode:o} {id}\t").as_bytes());
        list.extend_from_slice(path.to_os()?.as_bytes());
        list.push(0);
    }
    let input = [removals, additions].concat();
    let tree = copy.with_scratch(|_, scratch| {
        let index = scratch.join("index");
        let env = [("GIT_INDEX_FILE", index.as_os_str())];
        git.run_env(&[os("read-tree"), os(run_tip)], &env)?;
        if !input.is_empty() {
            git.run_env_input(
                &[os("update-index"), os("-z"), os("--index-info")],
                &env,
                &input,
            )?;
        }
        let tree = git.run_env(&[os("write-tree")], &env)?;
        Ok(String::from_utf8_lossy(tree.trim_ascii_end()).into_owned())
    })?;
    // `--index-info` silently replaces an entry in the way of a new one: each path the tree
    // changes must be one that was classified.
    let out = git.run(&[
        os("diff-tree"),
        os("-r"),
        os("-z"),
        os("--no-renames"),
        os("--name-only"),
        os("--ignore-submodules=none"),
        os(run_tip),
        os(&tree),
    ])?;
    for path in split_nul(&out) {
        let path = text(&path);
        if !staged.contains(&path) {
            return Err(Error::msg(format!(
                "the candidate tree would change {}, which nothing classified",
                path.shown()
            )));
        }
    }
    Ok(tree)
}

fn os(s: &str) -> &OsStr {
    OsStr::new(s)
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    use super::*;
    use crate::git::fixture::{Fixture, git_at};
    use crate::state::run_paths;

    const RUN: &str = "0123456789ab";
    const ZERO: &str = "0000000000000000000000000000000000000000";

    fn p(bytes: &[u8]) -> PyStr {
        PyStr::from_os(OsStr::from_bytes(bytes))
    }

    fn ps(s: &str) -> PyStr {
        PyStr::from(s)
    }

    fn trimmed(out: Vec<u8>) -> String {
        String::from_utf8(out).unwrap().trim_end().to_string()
    }

    /// What a commit made in the object store puts at a path.
    enum Put<'a> {
        File(&'a [u8]),
        Exec(&'a [u8]),
        Link(&'a [u8]),
        Gitlink(&'a str),
        Gone,
    }

    /// A repository, the base commit (README.md and the files given), and the run's copy made
    /// with it. Commits are made in the object store alone, so a path needn't fit the file
    /// system (this Mac's refuses a name that isn't UTF-8).
    struct World {
        f: Fixture,
        repo: PathBuf,
        copy: Copy,
        base: String,
    }

    impl World {
        fn new(base: &[(&[u8], Put)]) -> World {
            let f = Fixture::new();
            let repo = f.make_repo("repo");
            let head = f.git(&repo, &["rev-parse", "HEAD"]);
            let base = commit_in(&f, &repo, &head, base);
            let copy = Copy::create(&repo.join(".git"), RUN, &base).unwrap();
            World {
                f,
                repo,
                copy,
                base,
            }
        }

        /// A commit on `parent` with `puts`, taken into the copy.
        fn commit(&self, parent: &str, puts: &[(&[u8], Put)]) -> String {
            let sha = commit_in(&self.f, &self.repo, parent, puts);
            self.copy.take(&sha).unwrap();
            sha
        }

        /// The integration of `card` with `run`, both cut from the base: the merge, its replay
        /// set and the record.
        fn integration(&self, run: &str, card: &str) -> IntegrationRecord {
            let merged = merge(&self.copy, &self.base, run, card).unwrap();
            let replay = replay_set(&self.copy, run, &merged).unwrap();
            IntegrationRecord {
                base: self.base.clone(),
                run_tip: run.to_string(),
                card_tip: card.to_string(),
                merge: merged,
                replay,
                sides: Vec::new(),
            }
        }

        /// A fresh folder holding `tree`, as the replay writes the merge's tree (the engine's
        /// step, done here with Git from the copy).
        fn replayed(&self, tree: &str) -> PathBuf {
            let dir = self.f.root().join("checkout");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir(&dir).unwrap();
            let index = self.f.root().join("replay-index");
            let _ = std::fs::remove_file(&index);
            let env = [
                ("GIT_INDEX_FILE", index.as_os_str()),
                ("GIT_WORK_TREE", dir.as_os_str()),
            ];
            let git = self.copy.git();
            git.run_env(&[os("read-tree"), os(tree)], &env).unwrap();
            git.run_env(&[os("checkout-index"), os("--all"), os("--force")], &env)
                .unwrap();
            dir
        }

        /// The blob or commit at `path` in `treeish`, as `ls-tree` lists it: mode and ID.
        fn at(&self, treeish: &str, path: &[u8]) -> Option<(String, String)> {
            let out = self
                .copy
                .git()
                .run(&[
                    os("--literal-pathspecs"),
                    os("ls-tree"),
                    os("-z"),
                    os(treeish),
                    os("--"),
                    OsStr::from_bytes(path),
                ])
                .unwrap();
            out.split(|b| *b == 0).find_map(|record| {
                let tab = record.iter().position(|b| *b == b'\t')?;
                (&record[tab + 1..] == path).then(|| {
                    let meta = String::from_utf8(record[..tab].to_vec()).unwrap();
                    let mut parts = meta.split(' ');
                    let mode = parts.next().unwrap().to_string();
                    let id = parts.nth(1).unwrap().to_string();
                    (mode, id)
                })
            })
        }

        /// The tree of `commit`.
        fn tree(&self, commit: &str) -> String {
            trimmed(
                self.copy
                    .git()
                    .run(&[os("rev-parse"), os(&format!("{commit}^{{tree}}"))])
                    .unwrap(),
            )
        }

        /// The blob ID of `bytes`.
        fn blob(&self, bytes: &[u8]) -> String {
            trimmed(
                self.copy
                    .git()
                    .run_input(&[os("hash-object"), os("--stdin")], bytes)
                    .unwrap(),
            )
        }

        fn classify(
            &self,
            r: &IntegrationRecord,
            dir: &Path,
            changed: &[PyStr],
            lines: &[Resolution],
            allowed: &[&str],
        ) -> Classification {
            let allowed: Vec<String> = allowed.iter().map(|s| s.to_string()).collect();
            classify(
                &self.copy,
                r,
                dir,
                changed,
                lines,
                &AllowedPaths::new(&allowed),
            )
            .unwrap()
        }
    }

    /// A commit on `parent` with `puts`, made through a temporary index: no checkout changes.
    fn commit_in(f: &Fixture, repo: &Path, parent: &str, puts: &[(&[u8], Put)]) -> String {
        let git = git_at(repo).unwrap();
        let index = f.root().join("build-index");
        let _ = std::fs::remove_file(&index);
        let env = [("GIT_INDEX_FILE", index.as_os_str())];
        git.run_env(&[os("read-tree"), os(parent)], &env).unwrap();
        let blob = |bytes: &[u8]| {
            trimmed(
                git.run_input(&[os("hash-object"), os("-w"), os("--stdin")], bytes)
                    .unwrap(),
            )
        };
        let mut input = Vec::new();
        for (path, put) in puts {
            let (mode, id) = match put {
                Put::File(b) => ("100644", blob(b)),
                Put::Exec(b) => ("100755", blob(b)),
                Put::Link(t) => ("120000", blob(t)),
                Put::Gitlink(c) => ("160000", c.to_string()),
                Put::Gone => ("0", ZERO.to_string()),
            };
            input.extend_from_slice(format!("{mode} {id}\t").as_bytes());
            input.extend_from_slice(path);
            input.push(0);
        }
        if !input.is_empty() {
            git.run_env_input(
                &[os("update-index"), os("-z"), os("--index-info")],
                &env,
                &input,
            )
            .unwrap();
        }
        let tree = trimmed(git.run_env(&[os("write-tree")], &env).unwrap());
        trimmed(
            git.run(&[
                os("commit-tree"),
                os("-p"),
                os(parent),
                os("-m"),
                os("commit"),
                os(&tree),
            ])
            .unwrap(),
        )
    }

    fn write(dir: &Path, path: &str, bytes: &[u8]) {
        std::fs::write(dir.join(path), bytes).unwrap();
    }

    fn refused(path: &str, reason: Reason) -> Refused {
        Refused {
            path: Some(ps(path)),
            reason,
        }
    }

    /// The stages Git lists for `path`.
    fn stages(r: &IntegrationRecord, path: &[u8]) -> Vec<u8> {
        r.merge
            .conflicted
            .iter()
            .filter(|e| e.path == p(path))
            .map(|e| e.stage)
            .collect()
    }

    /// The index of the first informational record of type `kind`.
    fn record_of(r: &IntegrationRecord, kind: &str) -> usize {
        r.merge
            .messages
            .iter()
            .position(|m| m.kind == ps(kind))
            .unwrap_or_else(|| panic!("no {kind} record in {:#?}", r.merge.messages))
    }

    // --- The replay on disk ---

    #[test]
    fn scratch_cannot_be_overwritten_by_replay_or_enter_its_candidate_tree() {
        let w = World::new(&[]);
        let card = w.commit(&w.base, &[(b".leadhand/brief.md", Put::File(b"card\n"))]);
        let r = w.integration(&w.base, &card);
        let dir = w.replayed(&w.tree(&w.base));
        w.f.write(&dir, &[(".leadhand/brief.md", "private\n")]);
        let c = Classification {
            replayed: vec![ps(".leadhand/brief.md")],
            ..Classification::default()
        };
        let candidate = candidate_tree(&w.copy, &w.base, &c, &dir);
        let replay = write_tree(&w.copy, &r, &dir);
        assert!(
            candidate.is_err() && replay.is_err(),
            "{candidate:?} {replay:?}"
        );
        assert_eq!(
            std::fs::read(dir.join(".leadhand/brief.md")).unwrap(),
            b"private\n"
        );
    }

    /// Ruling 8: the replay writes each path of the replay set as `git checkout-index` would,
    /// a gitlink the card added as a folder, with each blob's own bytes whatever the tree's
    /// attributes say, and touches nothing else.
    #[test]
    fn the_replay_writes_each_path_as_checkout_index_would_and_a_gitlink_as_a_folder() {
        let w = World::new(&[
            (b"old.txt", Put::File(b"old\n")),
            (b"thing", Put::File(b"a file\n")),
            (b"keep.txt", Put::File(b"keep\n")),
        ]);
        let run = w.commit(&w.base, &[(b"run.txt", Put::File(b"run\n"))]);
        let card = w.commit(
            &w.base,
            &[
                (b".gitattributes", Put::File(b"*.txt text eol=crlf\n")),
                (b"new.txt", Put::File(b"one\ntwo\n")),
                (b"tool.sh", Put::Exec(b"#!/bin/sh\n")),
                (b"link", Put::Link(b"new.txt")),
                (b"sub", Put::Gitlink(&w.base)),
                (b"old.txt", Put::Gone),
                (b"thing", Put::Gone),
                (b"thing/inner.txt", Put::File(b"inner\n")),
            ],
        );
        let r = w.integration(&run, &card);
        assert_eq!(r.merge.exit, 0);
        let dir = w.replayed(&w.tree(&run));
        write(&dir, "notes.txt", b"untracked\n");
        write_tree(&w.copy, &r, &dir).unwrap();

        let read = |path: &str| std::fs::read(dir.join(path)).unwrap();
        // the blob's own bytes: the tree's `eol=crlf` converts nothing
        assert_eq!(read("new.txt"), b"one\ntwo\n");
        assert_eq!(read("tool.sh"), b"#!/bin/sh\n");
        let mode = std::fs::metadata(dir.join("tool.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
        assert_eq!(
            std::fs::read_link(dir.join("link")).unwrap(),
            PathBuf::from("new.txt")
        );
        // a gitlink is a folder, a deletion is gone, and a file gives way to a folder
        assert!(dir.join("sub").is_dir());
        assert_eq!(std::fs::read_dir(dir.join("sub")).unwrap().count(), 0);
        assert!(!dir.join("old.txt").exists());
        assert_eq!(read("thing/inner.txt"), b"inner\n");
        // nothing else is touched
        assert_eq!(read("run.txt"), b"run\n");
        assert_eq!(read("keep.txt"), b"keep\n");
        assert_eq!(read("notes.txt"), b"untracked\n");

        // `classify` finds every path as the replay wrote it: only the gitlink, which leadhand
        // never stages, is refused, and as that, not as a worker edit
        let changed: Vec<PyStr> = r.replay.iter().map(|e| e.path.clone()).collect();
        let c = w.classify(&r, &dir, &changed, &[], &[]);
        assert_eq!(c.refused, [refused("sub", Reason::Gitlink)]);
        assert_eq!(c.replayed.len(), r.replay.len() - 1);

        // repeat-safe: written again over a changed checkout, the same files
        write(&dir, "new.txt", b"changed\n");
        std::fs::remove_dir(dir.join("sub")).unwrap();
        write(&dir, "sub", b"in the way\n");
        write_tree(&w.copy, &r, &dir).unwrap();
        assert_eq!(read("new.txt"), b"one\ntwo\n");
        assert!(dir.join("sub").is_dir());
        assert_eq!(read("notes.txt"), b"untracked\n");
    }

    #[test]
    fn a_side_is_its_stages_bytes_and_a_gitlinks_is_none() {
        let w = World::new(&[(b"a.bin", Put::File(b"a\0base\n"))]);
        let run = w.commit(
            &w.base,
            &[
                (b"a.bin", Put::File(b"a\0run\n")),
                (b"sub", Put::Gitlink(&w.base)),
            ],
        );
        let card = w.commit(
            &w.base,
            &[
                (b"a.bin", Put::File(b"a\0card\n")),
                (b"sub", Put::File(b"a file\n")),
            ],
        );
        let r = w.integration(&run, &card);
        let of = |path: &[u8], stage: u8| {
            let e = r
                .merge
                .conflicted
                .iter()
                .find(|e| e.path == p(path) && e.stage == stage)
                .unwrap_or_else(|| panic!("no stage {stage} in {:#?}", r.merge.conflicted));
            side(&w.copy, e).unwrap()
        };
        assert_eq!(of(b"a.bin", 1).as_deref(), Some(&b"a\0base\n"[..]));
        assert_eq!(of(b"a.bin", 2).as_deref(), Some(&b"a\0run\n"[..]));
        assert_eq!(of(b"a.bin", 3).as_deref(), Some(&b"a\0card\n"[..]));
        let gitlink = r
            .merge
            .conflicted
            .iter()
            .find(|e| e.mode == GITLINK)
            .expect("a gitlink stage");
        assert_eq!(side(&w.copy, gitlink).unwrap(), None);
    }

    // --- The record and the replay set ---

    #[test]
    fn a_card_without_a_conflict_records_exit_0_and_its_whole_change_as_the_replay_set() {
        let w = World::new(&[
            (b"a.txt", Put::File(b"a\n")),
            (b"gone.txt", Put::File(b"g\n")),
            (b"run.sh", Put::File(b"#!/bin/sh\n")),
        ]);
        let run = w.commit(&w.base, &[(b"r.txt", Put::File(b"run\n"))]);
        let card = w.commit(
            &w.base,
            &[
                (b"a.txt", Put::File(b"card\n")),
                (b"gone.txt", Put::Gone),
                (b"run.sh", Put::Exec(b"#!/bin/sh\n")),
                (b"src/new.txt", Put::File(b"new\n")),
            ],
        );
        let r = w.integration(&run, &card);
        assert_eq!(r.merge.exit, 0);
        assert_eq!(r.merge.conflicted, []);
        let git = w.f.git(
            &w.repo,
            &[
                "merge-tree",
                "--write-tree",
                &format!("--merge-base={}", w.base),
                &run,
                &card,
            ],
        );
        assert_eq!(r.merge.tree, git);
        let entry = |path: &str, mode: u32, bytes: Option<&[u8]>| ReplayEntry {
            path: ps(path),
            mode,
            blob: bytes.map(|b| w.blob(b)),
        };
        assert_eq!(
            r.replay,
            [
                entry("a.txt", 0o100644, Some(b"card\n")),
                entry("gone.txt", 0, None),
                entry("run.sh", 0o100755, Some(b"#!/bin/sh\n")),
                entry("src/new.txt", 0o100644, Some(b"new\n")),
            ]
        );
    }

    #[test]
    fn a_conflict_is_recorded_as_git_gives_it_with_its_stages_and_messages() {
        let w = World::new(&[(b"f.txt", Put::File(b"a\nb\nc\n"))]);
        let run = w.commit(&w.base, &[(b"f.txt", Put::File(b"a\nRUN\nc\n"))]);
        let card = w.commit(&w.base, &[(b"f.txt", Put::File(b"a\nCARD\nc\n"))]);
        let r = w.integration(&run, &card);
        assert_eq!(r.merge.exit, 1);
        let entry = |stage: u8, bytes: &[u8]| ConflictedEntry {
            mode: 0o100644,
            object: w.blob(bytes),
            stage,
            path: ps("f.txt"),
        };
        assert_eq!(
            r.merge.conflicted,
            [
                entry(1, b"a\nb\nc\n"),
                entry(2, b"a\nRUN\nc\n"),
                entry(3, b"a\nCARD\nc\n"),
            ]
        );
        let content = r
            .merge
            .messages
            .iter()
            .find(|m| m.kind == ps("CONFLICT (contents)"))
            .unwrap();
        assert_eq!(content.paths, [ps("f.txt")]);
        assert_eq!(
            content.message,
            ps("CONFLICT (content): Merge conflict in f.txt\n")
        );
        let replayed = &r.replay[..];
        assert_eq!(replayed.len(), 1);
        let markers = format!("a\n<<<<<<< {run}\nRUN\n=======\nCARD\n>>>>>>> {card}\nc\n");
        assert_eq!(replayed[0].blob, Some(w.blob(markers.as_bytes())));
    }

    #[test]
    fn merge_refuses_a_commit_the_copy_does_not_hold_and_any_exit_but_0_or_1() {
        let w = World::new(&[(b"f.txt", Put::File(b"a\n"))]);
        let run = w.commit(&w.base, &[(b"f.txt", Put::File(b"run\n"))]);
        let elsewhere = commit_in(&w.f, &w.repo, &w.base, &[(b"f.txt", Put::File(b"x\n"))]);
        assert!(merge(&w.copy, &w.base, &run, &elsewhere).is_err());
        assert!(merge(&w.copy, &w.base, &run, "not a commit").is_err());
        // The card's blob is lost from the copy: Git can't merge and exits 128.
        let card = w.commit(&w.base, &[(b"f.txt", Put::File(b"card, lost\n"))]);
        let lost = w.blob(b"card, lost\n");
        let copy_path = Copy::path(&w.repo.join(".git"), RUN).unwrap();
        let loose = copy_path.join("objects").join(&lost[..2]).join(&lost[2..]);
        std::fs::remove_file(&loose).expect("the copy keeps a fetched blob loose");
        let e = merge(&w.copy, &w.base, &run, &card).unwrap_err();
        assert!(e.message.contains("merge-tree"), "{e}");
    }

    #[test]
    fn merge_output_git_never_writes_is_an_error() {
        let tree = "a".repeat(40);
        let good = format!("{tree}\0\0");
        assert!(parse_merge(0, good.as_bytes()).is_ok());
        for (exit, out) in [
            (2, good.clone()),
            (-1, good.clone()),
            (0, format!("{tree}\0")),
            (0, tree.clone()),
            (0, "nope\0\0".to_string()),
            (1, format!("{tree}\0100644 x 1\tf\0\0")),
            (1, format!("{tree}\0100644 {tree} 4\tf\0\0")),
            (1, format!("{tree}\0100644 {tree} 1 f\0\0")),
            (1, format!("{tree}\0\0x\0f\0CONFLICT\0m\0")),
            (1, format!("{tree}\0\0002\0f\0CONFLICT\0m\0")),
        ] {
            assert!(parse_merge(exit, out.as_bytes()).is_err(), "{exit} {out:?}");
        }
    }

    #[test]
    fn the_run_tips_attributes_choose_gits_own_merge_driver() {
        let w = World::new(&[(b"log.txt", Put::File(b"a\n"))]);
        let run = w.commit(
            &w.base,
            &[
                (b".gitattributes", Put::File(b"log.txt merge=union\n")),
                (b"log.txt", Put::File(b"a\nrun\n")),
            ],
        );
        let card = w.commit(&w.base, &[(b"log.txt", Put::File(b"a\ncard\n"))]);
        let r = w.integration(&run, &card);
        assert_eq!((r.merge.exit, r.merge.conflicted.len()), (0, 0));
        assert_eq!(
            w.at(&r.merge.tree, b"log.txt").map(|(_, id)| id),
            Some(w.blob(b"a\nrun\ncard\n"))
        );
    }

    // A merge driver the copy's `info/attributes` and `config` name would run when Git merges
    // a file (design E4: the merge runs in a repository of leadhand's own). Inert: the program
    // named does not exist, so nothing runs; trace2 tells whether Git tried to start it.
    #[test]
    fn a_merge_driver_planted_in_the_copy_never_runs() {
        const PROGRAM: &str = "leadhand-probe-no-such-merge-driver";
        let w = World::new(&[(b"f.txt", Put::File(b"a\nb\nc\n"))]);
        let run = w.commit(&w.base, &[(b"f.txt", Put::File(b"a\nRUN\nc\n"))]);
        let card = w.commit(&w.base, &[(b"f.txt", Put::File(b"a\nCARD\nc\n"))]);
        let path = Copy::path(&w.repo.join(".git"), RUN).unwrap();
        std::fs::create_dir_all(path.join("info")).unwrap();
        std::fs::write(path.join("info").join("attributes"), "* merge=probe\n").unwrap();
        let dir = format!("--git-dir={}", path.display());
        let driver = format!("{PROGRAM} %O %A %B");
        w.f.git(&path, &[&dir, "config", "merge.probe.driver", &driver]);
        let log = w.f.root().join("trace2.json");
        let mut vars = w.f.hermetic_env();
        vars.push((
            "GIT_TRACE2_EVENT".into(),
            Some(log.clone().into_os_string()),
        ));
        crate::git::runner::set_test_env(vars);
        let merged = merge(&w.copy, &w.base, &run, &card);
        crate::git::runner::set_test_env(w.f.hermetic_env());
        let events = std::fs::read_to_string(&log).unwrap_or_default();
        let started: Vec<&str> = events
            .lines()
            .filter(|l| l.contains(r#""event":"child_start""#) && l.contains(PROGRAM))
            .collect();
        assert!(started.is_empty(), "a merge driver started: {started:#?}");
        // Git's own text merge ran instead: the conflict, with its markers.
        let merged = merged.unwrap();
        assert_eq!((merged.exit, merged.conflicted.len()), (1, 3));
    }

    // --- The record file ---

    /// A record holding every unusual path: a newline, bytes that aren't UTF-8 (a path, a
    /// type, a message and a scratch path).
    fn unusual_record() -> IntegrationRecord {
        let id = |c: char| c.to_string().repeat(40);
        IntegrationRecord {
            base: id('1'),
            run_tip: id('2'),
            card_tip: id('3'),
            merge: MergeRecord {
                exit: 1,
                tree: id('4'),
                conflicted: vec![
                    ConflictedEntry {
                        mode: 0o100644,
                        object: id('5'),
                        stage: 2,
                        path: p(b"nl\nname"),
                    },
                    ConflictedEntry {
                        mode: 0o120000,
                        object: id('6'),
                        stage: 3,
                        path: p(b"bad\xffname"),
                    },
                ],
                messages: vec![InfoRecord {
                    paths: vec![p(b"bad\xffname"), p(b"nl\nname")],
                    kind: p(b"CONFLICT (\xfe)"),
                    message: p(b"Merge conflict in bad\xffname\n"),
                }],
            },
            replay: vec![
                ReplayEntry {
                    path: p(b"bad\xffname"),
                    mode: 0o160000,
                    blob: Some(id('7')),
                },
                ReplayEntry {
                    path: p(b"gone"),
                    mode: 0,
                    blob: None,
                },
            ],
            sides: vec![Side {
                path: p(b"bad\xffname"),
                stage: 3,
                scratch: p(b"/ws/.leadhand/1/x/sides/bad\xffname.3"),
            }],
        }
    }

    #[test]
    fn the_record_round_trips_byte_exactly() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = run_paths(tmp.path());
        let record = unusual_record();
        write_record(&paths, "c1-i1", &record).unwrap();
        let file = tmp.path().join("integrations").join("c1-i1.json");
        let bytes = std::fs::read(&file).unwrap();
        assert!(bytes.is_ascii());
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains(r#""bad\udcffname""#), "{text}");
        assert!(text.contains(r#""nl\nname""#), "{text}");
        let read = read_record(&paths, "c1-i1").unwrap();
        assert_eq!(read, record);
        assert_eq!(
            read.merge.conflicted[1].path.to_os().unwrap().as_bytes(),
            b"bad\xffname"
        );
        write_record(&paths, "c1-i2", &read).unwrap();
        let again = std::fs::read(tmp.path().join("integrations").join("c1-i2.json")).unwrap();
        assert_eq!(again, bytes);
    }

    #[test]
    fn a_record_id_that_is_not_a_plain_name_is_refused_and_a_missing_record_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = run_paths(tmp.path());
        let record = unusual_record();
        for id in ["", ".", "..", ".hidden", "a/b", "../x", "x\0y"] {
            assert!(write_record(&paths, id, &record).is_err(), "{id:?}");
            assert!(read_record(&paths, id).is_err(), "{id:?}");
        }
        assert!(!tmp.path().join("integrations").exists());
        assert!(read_record(&paths, "c1-i1").is_err());
        std::fs::create_dir(tmp.path().join("integrations")).unwrap();
        std::fs::write(tmp.path().join("integrations").join("c1-i1.json"), "{}\n").unwrap();
        assert!(read_record(&paths, "c1-i1").is_err());
    }

    // --- The worker's lines ---

    #[test]
    fn each_resolution_line_is_read_in_order_from_its_section_alone() {
        let report = "\
# Report

- edited: outside the section
## Resolutions

- edited: src/a.rs
- kept base: b.bin
- kept run: c.png
- kept card: d/e f.txt
- deleted: gone.md
- record 1: renamed nothing; Git's split is fine as it is
- record 12: left it
- worker edit: tests/t.rs: the card's test needed the new name

## Commits
- deleted: not read
";
        assert_eq!(
            parse_resolutions(report).unwrap(),
            [
                Resolution::Edited(ps("src/a.rs")),
                Resolution::KeptBase(ps("b.bin")),
                Resolution::KeptRun(ps("c.png")),
                Resolution::KeptCard(ps("d/e f.txt")),
                Resolution::Deleted(ps("gone.md")),
                Resolution::Message(0),
                Resolution::Message(11),
                Resolution::WorkerEdit(ps("tests/t.rs")),
            ]
        );
        assert_eq!(parse_resolutions("# Report\n\nNo section.\n").unwrap(), []);
        assert_eq!(
            parse_resolutions("## Resolutions\n- deleted: x\n# Next\n- bogus\n").unwrap(),
            [Resolution::Deleted(ps("x"))]
        );
    }

    #[test]
    fn a_path_is_quoted_so_that_any_line_reads_it_back() {
        for path in [
            &b"src/a.txt"[..],
            b"src/caf\xc3\xa9.txt",
            b"a\nb",
            b"\"quoted\"",
            b"why: not",
            b" spaced ",
            b"back\\slash",
            b"\xffx",
            b"tab\there",
        ] {
            let quoted = quoted(&p(path));
            for line in [
                format!("- edited: {quoted}"),
                format!("- worker edit: {quoted}: because"),
            ] {
                let read = parse_resolutions(&format!("## Resolutions\n{line}\n")).unwrap();
                let got = match &read[0] {
                    Resolution::Edited(path) | Resolution::WorkerEdit(path) => path.clone(),
                    other => panic!("{other:?}"),
                };
                assert_eq!(got, p(path), "{line}");
            }
        }
        assert_eq!(quoted(&ps("src/a.txt")), "src/a.txt");
        assert_eq!(quoted(&p(b"a\nb")), r#""a\nb""#);
        assert_eq!(quoted(&p(b"\xffx")), r#""\377x""#);
    }

    #[test]
    fn the_record_lines_are_read_from_the_resolutions_section_alone() {
        let report = "- record 1: outside\n## Resolutions\n- record 2: kept the renamed file \n\
                      - edited: a.txt\n- record 2: both kept\n- record 0: none\n## Concerns\n\
                      - record 3: after\n";
        assert_eq!(
            record_lines(report),
            BTreeMap::from([(1, "both kept".to_string())])
        );
    }

    #[test]
    fn a_quoted_path_is_read_as_git_quotes_it() {
        let report = r#"## Resolutions
- edited: "nl\nname"
- deleted: "bad\377name"
- kept run: "tab\there \"q\" back\\slash"
- kept card: "\a\b\f\r\v\001"
- worker edit: "a: b": it holds a colon
- worker edit: "caf\303\251": a quoted UTF-8 name
- edited: plain "inner" quotes stay
"#;
        assert_eq!(
            parse_resolutions(report).unwrap(),
            [
                Resolution::Edited(p(b"nl\nname")),
                Resolution::Deleted(p(b"bad\xffname")),
                Resolution::KeptRun(p(b"tab\there \"q\" back\\slash")),
                Resolution::KeptCard(p(b"\x07\x08\x0c\r\x0b\x01")),
                Resolution::WorkerEdit(p(b"a: b")),
                Resolution::WorkerEdit(ps("caf\u{e9}")),
                Resolution::Edited(ps("plain \"inner\" quotes stay")),
            ]
        );
    }

    #[test]
    fn a_bare_path_on_a_worker_edit_line_ends_at_the_first_colon_space() {
        assert_eq!(
            parse_resolutions("## Resolutions\n- worker edit: a: b: why\n").unwrap(),
            [Resolution::WorkerEdit(ps("a"))]
        );
        assert_eq!(
            parse_resolutions("## Resolutions\n- edited: a: b\n").unwrap(),
            [Resolution::Edited(ps("a: b"))]
        );
    }

    #[test]
    fn an_unknown_action_a_malformed_line_or_a_bad_quote_is_an_error() {
        for line in [
            "- merged: a",
            "- Edited: a",
            "- edited a",
            "- edited:a",
            "- edited: ",
            "* edited: a",
            "  - edited: a",
            "edited: a",
            "Some prose about the conflicts.",
            "### Notes",
            "- kept ours: a",
            "- record 0: nothing",
            "- record x: nothing",
            "- record 1:",
            "- record 1: ",
            "- record -1: nothing",
            "- worker edit: a",
            "- worker edit: a: ",
            "- worker edit: : why",
            "- edited: \"open",
            "- edited: \"a\" trailing",
            "- edited: \"bad \\q escape\"",
            "- edited: \"bad \\400 octal\"",
            "- edited: \"short \\37\"",
            "- edited: \"\"",
            "- worker edit: \"a\" why",
            "- worker edit: \"a\": ",
        ] {
            let report = format!("## Resolutions\n{line}\n");
            assert!(parse_resolutions(&report).is_err(), "{line:?}");
        }
        let twice = "## Resolutions\n- deleted: a\n## Resolutions\n- deleted: b\n";
        assert!(parse_resolutions(twice).is_err());
    }

    // --- Allowed paths ---

    fn allowed(entries: &[&str]) -> AllowedPaths {
        let entries: Vec<String> = entries.iter().map(|s| s.to_string()).collect();
        AllowedPaths::new(&entries)
    }

    #[test]
    fn an_allowed_entry_admits_itself_and_what_lies_under_it_as_a_folder() {
        let a = allowed(&["src/sync/", "src/widget/**", "tests/test_widget.py", "docs"]);
        for inside in [
            "src/sync",
            "src/sync/a.rs",
            "src/sync/deep/b.rs",
            "src/widget",
            "src/widget/a/b.rs",
            "tests/test_widget.py",
            "docs/x.md",
        ] {
            assert!(a.contains(&ps(inside)), "{inside}");
        }
        for outside in [
            "src/syncx",
            "src/syncx/a.rs",
            "src/sync.rs",
            "src/widgets/a.rs",
            "tests/test_widget.py.bak",
            "tests/test_widget.pyc",
            "documents/x.md",
            "src",
            "x/src/sync/a.rs",
        ] {
            assert!(!a.contains(&ps(outside)), "{outside}");
        }
        assert!(allowed(&["caf\u{e9}"]).contains(&ps("caf\u{e9}/x")));
        assert!(!allowed(&["bad"]).contains(&p(b"bad\xff/x")));
    }

    #[test]
    fn an_entry_with_another_glob_character_or_none_at_all_admits_nothing() {
        for entry in [
            "src/*.rs",
            "src/*",
            "*",
            "**",
            "src/a?.rs",
            "src/[ab].rs",
            "src/**/x",
            "/",
            "",
            "/**",
        ] {
            let a = allowed(&[entry]);
            for path in ["src/a.rs", "src/ab.rs", "src/x", "src/b/x", "x", "a", "src"] {
                assert!(!a.contains(&ps(path)), "{entry:?} admitted {path}");
            }
        }
        assert!(!allowed(&[]).contains(&ps("src/a.rs")));
        // A glob entry admits nothing, while a plain one beside it still admits its own.
        let mixed = allowed(&["src/*.rs", "tests/"]);
        assert!(!mixed.contains(&ps("src/a.rs")));
        assert!(mixed.contains(&ps("tests/a.rs")));
    }

    #[test]
    fn relative_allowances_keep_component_boundaries_and_git_path_bytes() {
        let a = allowed(&["./src//./lib/./**"]);
        assert!(a.contains(&ps("src/lib")));
        assert!(a.contains(&p(b"src/lib/\xff")));
        assert!(!a.contains(&ps("src/library/x")));
        assert!(!a.contains(&p(b"src/lib\xff/x")));
        for root in [".", "./", "./**"] {
            let a = allowed(&[root]);
            assert!(a.contains(&ps("README.md")), "{root}");
            assert!(a.contains(&p(b"src/\xff")), "{root}");
        }
    }

    #[test]
    fn relative_allowances_never_normalize_unsafe_entries_or_git_paths_into_scope() {
        for entry in [
            "/src/",
            "//",
            "/./**",
            "../src",
            "src/../src",
            "src/..",
            "src\0",
            "./src/**/",
            "./src/*",
            "./src/[a]",
            "./src/?",
        ] {
            let a = allowed(&[entry]);
            for path in ["src", "src/a", "src/*", "src/[a]", "src/?", "README.md"] {
                assert!(!a.contains(&ps(path)), "{entry:?} admitted {path}");
            }
        }
        for entry in [".", "src"] {
            let a = allowed(&[entry]);
            for path in [
                "",
                "/src",
                "./src",
                "src/",
                "src//a",
                "src/./a",
                "src/../a",
                "src/\0",
                "src/.git/x",
            ] {
                assert!(!a.contains(&ps(path)), "{entry:?} admitted {path:?}");
            }
        }
    }

    // --- The classification ---

    /// A content conflict in f.txt (run: RUN, card: CARD).
    fn content_conflict() -> (World, IntegrationRecord) {
        let w = World::new(&[(b"f.txt", Put::File(b"a\nb\nc\n"))]);
        let run = w.commit(&w.base, &[(b"f.txt", Put::File(b"a\nRUN\nc\n"))]);
        let card = w.commit(&w.base, &[(b"f.txt", Put::File(b"a\nCARD\nc\n"))]);
        let r = w.integration(&run, &card);
        (w, r)
    }

    #[test]
    fn an_edited_content_conflict_is_resolved_only_once_no_marker_is_left() {
        let (w, r) = content_conflict();
        let dir = w.replayed(&r.merge.tree);
        let edited = [Resolution::Edited(ps("f.txt"))];
        let c = w.classify(&r, &dir, &[], &edited, &[]);
        assert_eq!(c.refused, [refused("f.txt", Reason::MarkerLeft)]);
        assert_eq!(c.resolved, []);
        write(&dir, "f.txt", b"a\nRUN and CARD\nc\n");
        let c = w.classify(&r, &dir, &[], &edited, &[]);
        assert_eq!(c.resolved, edited);
        assert_eq!(
            (c.refused, c.replayed, c.admitted_edits),
            (vec![], vec![], vec![])
        );
        for marker in [
            format!("<<<<<<< {}", r.run_tip),
            format!(">>>>>>> {}", r.card_tip),
            format!("||||||| {}", r.base),
            format!("<<<<<<<<<< {}:old/f.txt", r.run_tip),
        ] {
            write(&dir, "f.txt", format!("a\n{marker}\nboth\nc\n").as_bytes());
            let c = w.classify(&r, &dir, &[], &edited, &[]);
            assert_eq!(
                c.refused,
                [refused("f.txt", Reason::MarkerLeft)],
                "{marker}"
            );
        }
        // Text that only looks like a marker is content.
        write(
            &dir,
            "f.txt",
            b"a\n<<<<<<< HEAD\n=======\n>>>>>>> other\nc\n",
        );
        let c = w.classify(&r, &dir, &[], &edited, &[]);
        assert_eq!(c.resolved, edited);
        // No line at all: unresolved, whatever the file holds.
        let c = w.classify(&r, &dir, &[], &[], &[]);
        assert_eq!(c.refused, [refused("f.txt", Reason::Unresolved)]);
        // Deleted, while it is there.
        let c = w.classify(&r, &dir, &[], &[Resolution::Deleted(ps("f.txt"))], &[]);
        assert_eq!(c.refused, [refused("f.txt", Reason::Disagrees)]);
        // Two different lines for one path.
        let two = [
            Resolution::Edited(ps("f.txt")),
            Resolution::KeptRun(ps("f.txt")),
        ];
        let c = w.classify(&r, &dir, &[], &two, &[]);
        assert_eq!(c.refused, [refused("f.txt", Reason::Ambiguous)]);
    }

    #[test]
    fn binary_and_modify_delete_conflicts_need_a_line_the_checkout_agrees_with() {
        let w = World::new(&[
            (b"b.bin", Put::File(b"\0base")),
            (b"md.txt", Put::File(b"keep\n")),
        ]);
        let run = w.commit(
            &w.base,
            &[
                (b"b.bin", Put::File(b"\0run")),
                (b"md.txt", Put::File(b"run\n")),
            ],
        );
        let card = w.commit(
            &w.base,
            &[(b"b.bin", Put::File(b"\0card")), (b"md.txt", Put::Gone)],
        );
        let r = w.integration(&run, &card);
        assert_eq!(stages(&r, b"b.bin"), [1, 2, 3]);
        assert_eq!(stages(&r, b"md.txt"), [1, 2]);
        let dir = w.replayed(&r.merge.tree);
        // Git leaves neither a marker: the run side's bytes in both.
        assert_eq!(std::fs::read(dir.join("b.bin")).unwrap(), b"\0run");
        assert_eq!(std::fs::read(dir.join("md.txt")).unwrap(), b"run\n");
        let c = w.classify(&r, &dir, &[], &[], &[]);
        assert_eq!(
            c.refused,
            [
                refused("b.bin", Reason::Unresolved),
                refused("md.txt", Reason::Unresolved),
            ]
        );
        let one = |line: Resolution| {
            let c = w.classify(&r, &dir, &[], std::slice::from_ref(&line), &[]);
            let path = match &line {
                Resolution::Edited(p)
                | Resolution::KeptBase(p)
                | Resolution::KeptRun(p)
                | Resolution::KeptCard(p)
                | Resolution::Deleted(p) => p.clone(),
                _ => unreachable!(),
            };
            let mine: Vec<&Refused> = c
                .refused
                .iter()
                .filter(|x| x.path.as_ref() == Some(&path))
                .collect();
            match mine.as_slice() {
                [] => {
                    assert!(c.resolved.contains(&line), "{line:?}: {c:?}");
                    None
                }
                [x] => Some(x.reason.clone()),
                _ => panic!("{line:?}: {c:?}"),
            }
        };
        for path in ["b.bin", "md.txt"] {
            // Untouched: `edited` is the replay; keeping the run side is said as `kept run`.
            assert_eq!(
                one(Resolution::Edited(ps(path))),
                Some(Reason::SameAsReplay)
            );
            assert_eq!(one(Resolution::KeptRun(ps(path))), None);
            assert_eq!(one(Resolution::KeptBase(ps(path))), Some(Reason::Disagrees));
            assert_eq!(one(Resolution::KeptCard(ps(path))), Some(Reason::Disagrees));
            assert_eq!(one(Resolution::Deleted(ps(path))), Some(Reason::Disagrees));
        }
        write(&dir, "b.bin", b"\0base");
        assert_eq!(one(Resolution::KeptBase(ps("b.bin"))), None);
        assert_eq!(one(Resolution::Edited(ps("b.bin"))), None);
        // The base's bytes, but executable: not the base.
        std::fs::set_permissions(dir.join("b.bin"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        assert_eq!(
            one(Resolution::KeptBase(ps("b.bin"))),
            Some(Reason::Disagrees)
        );
        assert_eq!(one(Resolution::Edited(ps("b.bin"))), None);
        std::fs::set_permissions(dir.join("b.bin"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        write(&dir, "b.bin", b"\0card");
        assert_eq!(one(Resolution::KeptCard(ps("b.bin"))), None);
        assert_eq!(
            one(Resolution::KeptRun(ps("b.bin"))),
            Some(Reason::Disagrees)
        );
        std::fs::remove_file(dir.join("b.bin")).unwrap();
        assert_eq!(one(Resolution::Deleted(ps("b.bin"))), None);
        assert_eq!(
            one(Resolution::Edited(ps("b.bin"))),
            Some(Reason::Disagrees)
        );
        // The card deleted md.txt: `kept card` is its absence.
        write(&dir, "md.txt", b"keep\n");
        assert_eq!(one(Resolution::KeptBase(ps("md.txt"))), None);
        std::fs::remove_file(dir.join("md.txt")).unwrap();
        assert_eq!(one(Resolution::KeptCard(ps("md.txt"))), None);
        assert_eq!(one(Resolution::Deleted(ps("md.txt"))), None);
        assert_eq!(
            one(Resolution::KeptRun(ps("md.txt"))),
            Some(Reason::Disagrees)
        );
    }

    #[test]
    fn a_test_the_card_adds_beside_a_conflict_is_replayed_and_in_the_candidate_tree() {
        let w = World::new(&[(b"src/lib.rs", Put::File(b"fn a() {}\n"))]);
        let run = w.commit(&w.base, &[(b"src/lib.rs", Put::File(b"fn a() { run }\n"))]);
        let card = w.commit(
            &w.base,
            &[
                (b"src/lib.rs", Put::File(b"fn a() { card }\n")),
                (b"tests/lib_test.rs", Put::File(b"#[test] fn t() {}\n")),
            ],
        );
        let r = w.integration(&run, &card);
        assert!(r.replay.iter().any(|e| e.path == ps("tests/lib_test.rs")));
        let dir = w.replayed(&r.merge.tree);
        write(&dir, "src/lib.rs", b"fn a() { run; card }\n");
        let lines = [Resolution::Edited(ps("src/lib.rs"))];
        // No allowed paths at all: the card's own change needs none.
        let c = w.classify(&r, &dir, &[], &lines, &[]);
        assert_eq!(c.replayed, [ps("tests/lib_test.rs")]);
        assert_eq!(c.resolved, lines);
        assert_eq!((&c.admitted_edits, &c.refused), (&vec![], &vec![]));
        let tree = candidate_tree(&w.copy, &run, &c, &dir).unwrap();
        assert_eq!(
            w.at(&tree, b"tests/lib_test.rs"),
            Some(("100644".into(), w.blob(b"#[test] fn t() {}\n")))
        );
        assert_eq!(
            w.at(&tree, b"src/lib.rs"),
            Some(("100644".into(), w.blob(b"fn a() { run; card }\n")))
        );
        assert_eq!(w.at(&tree, b"README.md"), w.at(&run, b"README.md"));
    }

    #[test]
    fn relative_allowances_admit_worker_edits_in_the_named_folder_or_at_the_root() {
        let (w, r) = content_conflict();
        let dir = w.replayed(&r.merge.tree);
        write(&dir, "f.txt", b"both\n");
        std::fs::create_dir(dir.join("src")).unwrap();
        write(&dir, "src/a.rs", b"new\n");
        write(&dir, "README.md", b"changed\n");
        let changed = [ps("README.md"), ps("src/a.rs")];
        let lines = [
            Resolution::Edited(ps("f.txt")),
            Resolution::WorkerEdit(ps("README.md")),
            Resolution::WorkerEdit(ps("src/a.rs")),
        ];
        let c = w.classify(&r, &dir, &changed, &lines, &["./src/"]);
        assert_eq!(c.admitted_edits, [ps("src/a.rs")]);
        assert_eq!(c.refused, [refused("README.md", Reason::OutsideAllowed)]);
        let c = w.classify(&r, &dir, &changed, &lines, &["."]);
        assert_eq!(c.admitted_edits, changed);
        assert_eq!(c.refused, []);
    }

    #[test]
    fn a_worker_edit_is_admitted_only_with_a_line_inside_the_allowed_paths() {
        let w = World::new(&[
            (b"f.txt", Put::File(b"a\nb\nc\n")),
            (b"src/a.rs", Put::File(b"a\n")),
            (b"docs/x.md", Put::File(b"x\n")),
        ]);
        let run = w.commit(&w.base, &[(b"f.txt", Put::File(b"a\nRUN\nc\n"))]);
        let card = w.commit(
            &w.base,
            &[
                (b"f.txt", Put::File(b"a\nCARD\nc\n")),
                (b"src/a.rs", Put::File(b"card\n")),
            ],
        );
        let r = w.integration(&run, &card);
        let dir = w.replayed(&r.merge.tree);
        write(&dir, "f.txt", b"a\nboth\nc\n");
        let edited = Resolution::Edited(ps("f.txt"));
        // Untouched, the card's change is replayed.
        let c = w.classify(&r, &dir, &[], std::slice::from_ref(&edited), &[]);
        assert_eq!(c.replayed, [ps("src/a.rs")]);
        // A replayed path the worker changed is a worker edit: no line, refused.
        write(&dir, "src/a.rs", b"card, changed\n");
        let c = w.classify(&r, &dir, &[], std::slice::from_ref(&edited), &["src/"]);
        assert_eq!(c.refused, [refused("src/a.rs", Reason::NoLine)]);
        assert_eq!(c.replayed, []);
        let with_line = [edited.clone(), Resolution::WorkerEdit(ps("src/a.rs"))];
        let c = w.classify(&r, &dir, &[], &with_line, &["src/"]);
        assert_eq!(c.admitted_edits, [ps("src/a.rs")]);
        assert_eq!(c.refused, []);
        let c = w.classify(&r, &dir, &[], &with_line, &["tests/"]);
        assert_eq!(c.refused, [refused("src/a.rs", Reason::OutsideAllowed)]);
        assert_eq!(c.admitted_edits, []);
        let c = w.classify(&r, &dir, &[], &with_line, &[]);
        assert_eq!(c.refused, [refused("src/a.rs", Reason::OutsideAllowed)]);
        // Put back as the run tip had it: still not the card's change, so still a worker edit.
        write(&dir, "src/a.rs", b"a\n");
        let c = w.classify(&r, &dir, &[], std::slice::from_ref(&edited), &["src/"]);
        assert_eq!(c.refused, [refused("src/a.rs", Reason::NoLine)]);
        write(&dir, "src/a.rs", b"card\n");
        // A path outside the replay set that differs from the run tip.
        write(&dir, "docs/x.md", b"x, changed\n");
        let changed = [ps("docs/x.md")];
        let c = w.classify(&r, &dir, &changed, std::slice::from_ref(&edited), &["src/"]);
        assert_eq!(c.refused, [refused("docs/x.md", Reason::NoLine)]);
        let docs = [edited.clone(), Resolution::WorkerEdit(ps("docs/x.md"))];
        let c = w.classify(&r, &dir, &changed, &docs, &["src/"]);
        assert_eq!(c.refused, [refused("docs/x.md", Reason::OutsideAllowed)]);
        let c = w.classify(&r, &dir, &changed, &docs, &["docs/"]);
        assert_eq!(
            (c.admitted_edits, c.refused),
            (vec![ps("docs/x.md")], vec![])
        );
        let tree = candidate_tree(
            &w.copy,
            &run,
            &w.classify(&r, &dir, &changed, &docs, &["docs/"]),
            &dir,
        )
        .unwrap();
        assert_eq!(
            w.at(&tree, b"docs/x.md").map(|(_, id)| id),
            Some(w.blob(b"x, changed\n"))
        );
        // Lines that apply to nothing.
        let stray = [
            edited,
            Resolution::KeptRun(ps("src/a.rs")),
            Resolution::WorkerEdit(ps("README.md")),
            Resolution::WorkerEdit(ps("f.txt")),
            Resolution::Message(0),
            Resolution::Message(7),
        ];
        let c = w.classify(&r, &dir, &[], &stray, &["src/", "README.md", "f.txt"]);
        assert_eq!(c.resolved, [Resolution::Edited(ps("f.txt"))]);
        assert_eq!(c.replayed, [ps("src/a.rs")]);
        assert_eq!(
            c.refused,
            [
                refused("src/a.rs", Reason::NotConflicted),
                refused("README.md", Reason::NotAWorkerEdit),
                refused("f.txt", Reason::NotAWorkerEdit),
                Refused {
                    path: None,
                    reason: Reason::NoSuchRecord(7),
                },
            ]
        );
    }

    // --- Unverifiable conflicts ---

    #[test]
    fn a_directory_rename_conflict_with_no_conflicted_file_is_unverifiable() {
        let w = World::new(&[(b"dir/a", Put::File(b"a\n")), (b"dir/b", Put::File(b"b\n"))]);
        let run = w.commit(
            &w.base,
            &[
                (b"dir/a", Put::Gone),
                (b"dir/b", Put::Gone),
                (b"x/a", Put::File(b"a\n")),
                (b"y/b", Put::File(b"b\n")),
            ],
        );
        let card = w.commit(&w.base, &[(b"dir/c", Put::File(b"c\n"))]);
        let r = w.integration(&run, &card);
        assert_eq!((r.merge.exit, r.merge.conflicted.len()), (1, 0));
        let split = record_of(&r, "CONFLICT(directory rename unclear split)");
        assert_eq!(r.merge.messages[split].paths, [ps("dir")]);
        let mut want: Vec<Unverifiable> = (0..r.merge.messages.len())
            .filter(|&i| r.merge.messages[i].kind != ps("Auto-merging"))
            .map(Unverifiable::Record)
            .collect();
        want.push(Unverifiable::ExitOnly);
        assert!(want.contains(&Unverifiable::Record(split)));
        assert_eq!(unverifiable(&r, &Classification::default()), want);
        let dir = w.replayed(&r.merge.tree);
        let c = w.classify(&r, &dir, &[], &[Resolution::Message(split)], &[]);
        assert_eq!(c.replayed, [ps("dir/c")]);
        assert_eq!(c.refused, []);
        assert_eq!(unverifiable(&r, &c), want);
    }

    #[test]
    fn gits_exit_status_alone_is_an_unverifiable_conflict() {
        let mut r = unusual_record();
        r.merge = MergeRecord {
            exit: 1,
            tree: "4".repeat(40),
            conflicted: Vec::new(),
            messages: Vec::new(),
        };
        assert_eq!(
            unverifiable(&r, &Classification::default()),
            [Unverifiable::ExitOnly]
        );
        r.merge.exit = 0;
        assert_eq!(unverifiable(&r, &Classification::default()), []);
    }

    #[test]
    fn a_record_is_verified_only_when_every_path_it_names_is_a_resolved_conflict() {
        // keep is renamed to kept on the run, deleted on the card; auto merges cleanly.
        let five = b"one\ntwo\nthree\nfour\nfive\n";
        let w = World::new(&[(b"keep", Put::File(b"k\n")), (b"auto", Put::File(five))]);
        let run = w.commit(
            &w.base,
            &[
                (b"keep", Put::Gone),
                (b"kept", Put::File(b"k\n")),
                (b"auto", Put::File(b"ONE\ntwo\nthree\nfour\nfive\n")),
            ],
        );
        let card = w.commit(
            &w.base,
            &[
                (b"keep", Put::Gone),
                (b"auto", Put::File(b"one\ntwo\nthree\nfour\nFIVE\n")),
            ],
        );
        let r = w.integration(&run, &card);
        assert_eq!(stages(&r, b"kept"), [1, 2]);
        let mixed = record_of(&r, "CONFLICT (rename/delete)");
        assert_eq!(r.merge.messages[mixed].paths, [ps("kept"), ps("keep")]);
        let auto = record_of(&r, "Auto-merging");
        assert_eq!(r.merge.messages[auto].paths, [ps("auto")]);
        let dir = w.replayed(&r.merge.tree);
        let c = w.classify(&r, &dir, &[], &[Resolution::KeptRun(ps("kept"))], &[]);
        assert_eq!(c.resolved, [Resolution::KeptRun(ps("kept"))]);
        // The auto-merged path is outside the conflicted list: checked as replayed.
        assert_eq!(c.replayed, [ps("auto")]);
        assert_eq!(c.refused, []);
        // `kept` is resolved, but the record also names `keep`, which no line can resolve.
        assert_eq!(unverifiable(&r, &c), [Unverifiable::Record(mixed)]);
        // Records whose every path is a resolved conflict are verified; any other type counts.
        let mut more = r.clone();
        let record = |paths: &[&str], kind: &str| InfoRecord {
            paths: paths.iter().map(|s| ps(s)).collect(),
            kind: ps(kind),
            message: ps("m\n"),
        };
        more.merge.messages = vec![
            record(&["kept"], "CONFLICT (rename/delete)"),
            record(&["kept"], "CONFLICT (a type Git adds later)"),
            record(&["auto"], "Auto-merging"),
            record(&["auto"], "Auto-merged differently"),
            record(&[], "CONFLICT (no path)"),
            record(&["kept", "kept"], "CONFLICT (twice)"),
        ];
        assert_eq!(
            unverifiable(&more, &c),
            [Unverifiable::Record(3), Unverifiable::Record(4)]
        );
        // Unresolved, even a record naming only conflicted paths is unverified.
        assert_eq!(
            unverifiable(&more, &Classification::default()),
            [0, 1, 3, 4, 5].map(Unverifiable::Record)
        );
        // An informational line is no resolution.
        assert_eq!(
            unverifiable(
                &more,
                &Classification {
                    resolved: vec![Resolution::Message(0)],
                    ..Classification::default()
                }
            ),
            [0, 1, 3, 4, 5].map(Unverifiable::Record)
        );
    }

    #[test]
    fn a_record_is_verified_only_by_a_line_the_checkout_agrees_with() {
        let w = World::new(&[(b"a.txt", Put::File(b"base\n"))]);
        let run = w.commit(&w.base, &[(b"a.txt", Put::File(b"run\n"))]);
        let card = w.commit(&w.base, &[(b"a.txt", Put::File(b"card\n"))]);
        let r = w.integration(&run, &card);
        let content = record_of(&r, "CONFLICT (contents)");
        assert_eq!(r.merge.messages[content].paths, [ps("a.txt")]);
        let dir = w.replayed(&r.merge.tree);
        let lines = [Resolution::KeptCard(ps("a.txt"))];
        // The line says the card's side; the checkout holds the run's.
        write(&dir, "a.txt", b"run\n");
        let c = w.classify(&r, &dir, &[], &lines, &[]);
        assert_eq!(c.refused, [refused("a.txt", Reason::Disagrees)]);
        assert_eq!(unverifiable(&r, &c), [Unverifiable::Record(content)]);
        // The checkout agreeing, the same line verifies the record.
        write(&dir, "a.txt", b"card\n");
        let c = w.classify(&r, &dir, &[], &lines, &[]);
        assert_eq!(c.resolved, lines);
        assert_eq!(unverifiable(&r, &c), []);
    }

    // --- Review Focus 4: unusual paths and modes ---

    #[test]
    fn a_path_with_a_newline_is_recorded_resolved_and_staged_by_its_bytes() {
        let w = World::new(&[(b"nl\nname", Put::File(b"a\nb\n"))]);
        let run = w.commit(&w.base, &[(b"nl\nname", Put::File(b"a\nRUN\n"))]);
        let card = w.commit(&w.base, &[(b"nl\nname", Put::File(b"a\nCARD\n"))]);
        let r = w.integration(&run, &card);
        assert_eq!(stages(&r, b"nl\nname"), [1, 2, 3]);
        assert!(
            r.merge
                .messages
                .iter()
                .any(|m| m.paths == [p(b"nl\nname")] && m.kind == ps("CONFLICT (contents)"))
        );
        assert_eq!(r.replay[0].path, p(b"nl\nname"));
        let dir = w.replayed(&r.merge.tree);
        write(&dir, "nl\nname", b"a\nboth\n");
        let lines = parse_resolutions("## Resolutions\n- edited: \"nl\\nname\"\n").unwrap();
        let c = w.classify(&r, &dir, &[], &lines, &[]);
        assert_eq!(c.resolved, [Resolution::Edited(p(b"nl\nname"))]);
        assert_eq!(c.refused, []);
        let tree = candidate_tree(&w.copy, &run, &c, &dir).unwrap();
        assert_eq!(
            w.at(&tree, b"nl\nname"),
            Some(("100644".into(), w.blob(b"a\nboth\n")))
        );
        assert_eq!(unverifiable(&r, &c), []);
    }

    #[test]
    fn a_path_that_is_not_utf8_keeps_its_bytes_from_the_record_to_the_candidate() {
        // Built in the object store: this Mac's file system refuses such a name (EILSEQ), so
        // the checkout never holds it and the worker deletes it.
        let w = World::new(&[(b"bad\xffname", Put::File(b"1\n"))]);
        let run = w.commit(&w.base, &[(b"bad\xffname", Put::File(b"2\n"))]);
        let card = w.commit(&w.base, &[(b"bad\xffname", Put::File(b"3\n"))]);
        let r = w.integration(&run, &card);
        assert_eq!(stages(&r, b"bad\xffname"), [1, 2, 3]);
        for e in &r.merge.conflicted {
            assert_eq!(e.path.to_os().unwrap().as_bytes(), b"bad\xffname");
        }
        let content = record_of(&r, "CONFLICT (contents)");
        assert_eq!(r.merge.messages[content].paths, [p(b"bad\xffname")]);
        assert_eq!(
            r.merge.messages[content].message,
            p(b"CONFLICT (content): Merge conflict in bad\xffname\n")
        );
        assert_eq!(r.replay.len(), 1);
        assert_eq!(r.replay[0].path.to_os().unwrap().as_bytes(), b"bad\xffname");
        let dir = w.f.root().join("empty checkout");
        std::fs::create_dir(&dir).unwrap();
        let lines = parse_resolutions("## Resolutions\n- deleted: \"bad\\377name\"\n").unwrap();
        let c = w.classify(&r, &dir, &[], &lines, &[]);
        assert_eq!(c.resolved, [Resolution::Deleted(p(b"bad\xffname"))]);
        assert_eq!(c.refused, []);
        assert_eq!(unverifiable(&r, &c), []);
        let tree = candidate_tree(&w.copy, &run, &c, &dir).unwrap();
        assert_eq!(w.at(&tree, b"bad\xffname"), None);
        assert_eq!(w.at(&tree, b"README.md"), w.at(&run, b"README.md"));
        // A new file of that name on a card that doesn't conflict: in the replay set as is.
        let card = w.commit(&w.base, &[(b"new\xfe", Put::File(b"n\n"))]);
        let r = w.integration(&run, &card);
        assert_eq!(r.merge.exit, 0);
        assert_eq!(
            r.replay,
            [ReplayEntry {
                path: p(b"new\xfe"),
                mode: 0o100644,
                blob: Some(w.blob(b"n\n")),
            }]
        );
    }

    #[test]
    fn a_symlink_conflict_is_compared_by_its_target_and_never_followed() {
        let w = World::new(&[
            (b"a.txt", Put::File(b"A\n")),
            (b"b.txt", Put::File(b"B\n")),
            (b"l", Put::Link(b"base.txt")),
        ]);
        let run = w.commit(&w.base, &[(b"l", Put::Link(b"a.txt"))]);
        let card = w.commit(&w.base, &[(b"l", Put::Link(b"b.txt"))]);
        let r = w.integration(&run, &card);
        assert_eq!(stages(&r, b"l"), [1, 2, 3]);
        assert!(r.merge.conflicted.iter().all(|e| e.mode == 0o120000));
        let dir = w.replayed(&r.merge.tree);
        assert_eq!(
            std::fs::read_link(dir.join("l")).unwrap(),
            Path::new("a.txt")
        );
        let kept_card = [Resolution::KeptCard(ps("l"))];
        let c = w.classify(&r, &dir, &[], &kept_card, &[]);
        assert_eq!(c.refused, [refused("l", Reason::Disagrees)]);
        let c = w.classify(&r, &dir, &[], &[Resolution::KeptRun(ps("l"))], &[]);
        assert_eq!(c.resolved, [Resolution::KeptRun(ps("l"))]);
        let c = w.classify(&r, &dir, &[], &[Resolution::Edited(ps("l"))], &[]);
        assert_eq!(c.refused, [refused("l", Reason::SameAsReplay)]);
        // The card's target: kept, and staged as a symlink to it, its target never read.
        std::fs::remove_file(dir.join("l")).unwrap();
        symlink("b.txt", dir.join("l")).unwrap();
        let c = w.classify(&r, &dir, &[], &kept_card, &[]);
        assert_eq!(c.resolved, kept_card);
        let tree = candidate_tree(&w.copy, &run, &c, &dir).unwrap();
        assert_eq!(w.at(&tree, b"l"), Some(("120000".into(), w.blob(b"b.txt"))));
        // A file holding the target's bytes is no symlink; a symlink to a file holding the
        // card's target bytes is the run's target followed.
        std::fs::remove_file(dir.join("l")).unwrap();
        write(&dir, "l", b"b.txt");
        let c = w.classify(&r, &dir, &[], &kept_card, &[]);
        assert_eq!(c.refused, [refused("l", Reason::Disagrees)]);
        std::fs::remove_file(dir.join("l")).unwrap();
        write(&dir, "a.txt", b"b.txt");
        symlink("a.txt", dir.join("l")).unwrap();
        let c = w.classify(&r, &dir, &[], &kept_card, &[]);
        assert_eq!(c.refused, [refused("l", Reason::Disagrees)]);
    }

    #[test]
    fn a_gitlink_path_takes_only_the_run_tips_entry_and_is_never_staged() {
        let g = |c: char| c.to_string().repeat(40);
        let (g1, g2, g3) = (g('1'), g('2'), g('3'));
        let w = World::new(&[
            (b"sub", Put::Gitlink(&g1)),
            (b"sub2", Put::Gitlink(&g1)),
            (b"sub4", Put::Gitlink(&g1)),
            (b"sub5", Put::Gitlink(&g1)),
        ]);
        let run = w.commit(&w.base, &[(b"sub", Put::Gitlink(&g2))]);
        let card = w.commit(
            &w.base,
            &[
                (b"sub", Put::Gitlink(&g3)),
                (b"sub2", Put::Gitlink(&g3)),
                (b"sub3", Put::Gitlink(&g3)),
                (b"sub4", Put::Gone),
            ],
        );
        let r = w.integration(&run, &card);
        assert_eq!(stages(&r, b"sub"), [1, 2, 3]);
        assert!(r.merge.conflicted.iter().all(|e| e.mode == 0o160000));
        // The card changes, adds and deletes a gitlink, with no conflict.
        let replay: Vec<(PyStr, u32)> = r.replay.iter().map(|e| (e.path.clone(), e.mode)).collect();
        assert_eq!(
            replay,
            [
                (ps("sub2"), 0o160000),
                (ps("sub3"), 0o160000),
                (ps("sub4"), 0)
            ]
        );
        let dir = w.replayed(&r.merge.tree);
        for sub in ["sub", "sub2", "sub3"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        // `sub5`, which the card leaves alone, holds a nested repository a worker changed.
        std::fs::create_dir_all(dir.join("sub5/.git")).unwrap();
        let changed = [ps("sub5")];
        let edit = Resolution::WorkerEdit(ps("sub5"));
        let with = |line: &Resolution| {
            w.classify(&r, &dir, &changed, &[line.clone(), edit.clone()], &["sub5"])
        };
        let elsewhere = ["sub2", "sub3", "sub4", "sub5"].map(|path| refused(path, Reason::Gitlink));
        // `kept run` is the run tip's entry: resolved. Nothing else at a gitlink is taken.
        let kept_run = Resolution::KeptRun(ps("sub"));
        let c = with(&kept_run);
        assert_eq!(c.resolved, std::slice::from_ref(&kept_run));
        assert_eq!((c.replayed.len(), c.admitted_edits.len()), (0, 0));
        assert_eq!(c.refused, elsewhere);
        let tree = candidate_tree(&w.copy, &run, &c, &dir).unwrap();
        assert_eq!(w.at(&tree, b"sub"), Some(("160000".into(), g2.clone())));
        assert_eq!(tree, w.tree(&run));
        // A nested repository there is a checkout of the run tip's gitlink too.
        std::fs::create_dir_all(dir.join("sub/.git")).unwrap();
        assert_eq!(with(&kept_run).resolved, std::slice::from_ref(&kept_run));
        // Any other line names an outcome the candidate tree never holds.
        for line in [
            Resolution::KeptCard(ps("sub")),
            Resolution::KeptBase(ps("sub")),
            Resolution::Deleted(ps("sub")),
            Resolution::Edited(ps("sub")),
        ] {
            let c = with(&line);
            assert_eq!(c.resolved, [], "{line:?}");
            let mut want = vec![refused("sub", Reason::Gitlink)];
            want.extend(elsewhere.clone());
            assert_eq!(c.refused, want, "{line:?}");
        }
        // With nothing there, `kept run` disagrees; `deleted` agrees, and is still refused.
        std::fs::remove_dir_all(dir.join("sub")).unwrap();
        let first = |line: &Resolution| with(line).refused[0].clone();
        assert_eq!(first(&kept_run), refused("sub", Reason::Disagrees));
        let deleted = Resolution::Deleted(ps("sub"));
        assert_eq!(first(&deleted), refused("sub", Reason::Gitlink));
        // A worker edit at a gitlink with no line is still one with no line.
        let c = w.classify(&r, &dir, &changed, &[deleted], &["sub5"]);
        assert_eq!(c.refused.last(), Some(&refused("sub5", Reason::NoLine)));
    }

    #[test]
    fn a_file_against_a_gitlink_is_resolved_by_no_line_at_the_gitlink() {
        let g3 = "3".repeat(40);
        let w = World::new(&[]);
        let run = w.commit(&w.base, &[(b"m", Put::File(b"m\n"))]);
        let card = w.commit(&w.base, &[(b"m", Put::Gitlink(&g3))]);
        let r = w.integration(&run, &card);
        // Git keeps the card's gitlink at `m` and moves the run's file aside.
        let moved = format!("m~{run}");
        assert_eq!(stages(&r, b"m"), [3]);
        assert_eq!(stages(&r, moved.as_bytes()), [2]);
        let dir = w.replayed(&r.merge.tree);
        std::fs::create_dir_all(dir.join("m")).unwrap();
        let aside = Resolution::KeptRun(ps(&moved));
        // The run tip holds a file at `m`, which no stage there holds: no line resolves it.
        for line in [
            Resolution::KeptCard(ps("m")),
            Resolution::KeptRun(ps("m")),
            Resolution::KeptBase(ps("m")),
            Resolution::Deleted(ps("m")),
            Resolution::Edited(ps("m")),
        ] {
            let c = w.classify(&r, &dir, &[], &[line.clone(), aside.clone()], &[]);
            assert_eq!(c.resolved, std::slice::from_ref(&aside), "{line:?}");
            assert_eq!(c.refused, [refused("m", Reason::Gitlink)], "{line:?}");
        }
    }

    #[test]
    fn a_nested_repository_is_taken_only_where_the_run_tip_holds_a_gitlink() {
        let w = World::new(&[
            (b"lib", Put::File(b"file\n")),
            (b"a.txt", Put::File(b"base\n")),
        ]);
        let run = w.commit(&w.base, &[(b"a.txt", Put::File(b"run\n"))]);
        let card = w.commit(
            &w.base,
            &[
                (b"a.txt", Put::File(b"card\n")),
                (b"c.txt", Put::File(b"c\n")),
            ],
        );
        let r = w.integration(&run, &card);
        assert_eq!(stages(&r, b"a.txt"), [1, 2, 3]);
        let dir = w.replayed(&r.merge.tree);
        // Nested repositories where the run tip holds a conflicted file, another file, and
        // nothing.
        for path in ["a.txt", "lib", "vendor"] {
            let at = dir.join(path);
            if at.is_file() {
                std::fs::remove_file(&at).unwrap();
            }
            std::fs::create_dir_all(at.join(".git")).unwrap();
        }
        let changed = [ps("lib"), ps("vendor")];
        let edits = [
            Resolution::WorkerEdit(ps("lib")),
            Resolution::WorkerEdit(ps("vendor")),
        ];
        let with = |line: Resolution, edits: &[Resolution]| {
            let mut lines = vec![line];
            lines.extend_from_slice(edits);
            w.classify(&r, &dir, &changed, &lines, &["lib", "vendor"])
        };
        // A folder counts as absent for `deleted`; a nested repository doesn't, as the
        // candidate tree would keep the run tip's file there.
        let c = with(Resolution::Deleted(ps("a.txt")), &edits);
        assert_eq!(c.replayed, [ps("c.txt")]);
        assert_eq!((c.resolved.len(), c.admitted_edits.len()), (0, 0));
        assert_eq!(
            c.refused,
            ["a.txt", "lib", "vendor"].map(|path| refused(path, Reason::Gitlink))
        );
        // `kept run` is the run tip's entry, which the checkout doesn't hold.
        let c = with(Resolution::KeptRun(ps("a.txt")), &edits);
        assert_eq!(c.refused[0], refused("a.txt", Reason::Disagrees));
        // Without a line, such an edit is one with no line, which voids the attempt.
        let c = with(Resolution::Deleted(ps("a.txt")), &[]);
        assert_eq!(
            c.refused[1..],
            ["lib", "vendor"].map(|path| refused(path, Reason::NoLine))
        );
        // Given one such path all the same, the candidate tree keeps the run tip's entry.
        let admitted = Classification {
            admitted_edits: vec![ps("lib")],
            ..Classification::default()
        };
        let tree = candidate_tree(&w.copy, &run, &admitted, &dir).unwrap();
        assert_eq!(tree, w.tree(&run));
        // A plain folder is no entry at its path: the edit is admitted and the file deleted.
        std::fs::remove_dir(dir.join("lib/.git")).unwrap();
        std::fs::remove_dir_all(dir.join("a.txt")).unwrap();
        write(&dir, "a.txt", b"run\n");
        let lines = [
            Resolution::KeptRun(ps("a.txt")),
            Resolution::WorkerEdit(ps("lib")),
        ];
        let c = w.classify(&r, &dir, &[ps("lib")], &lines, &["lib"]);
        assert_eq!(c.admitted_edits, [ps("lib")]);
        assert_eq!(c.refused, []);
        let tree = candidate_tree(&w.copy, &run, &c, &dir).unwrap();
        assert_eq!(w.at(&tree, b"lib"), None);
        assert_eq!(
            w.at(&tree, b"c.txt").map(|(_, id)| id),
            Some(w.blob(b"c\n"))
        );
    }

    #[test]
    fn a_worker_change_at_a_gitlink_the_card_changed_needs_its_line() {
        let g = |c: char| c.to_string().repeat(40);
        let (g1, g3) = (g('1'), g('3'));
        let w = World::new(&[(b"sub2", Put::Gitlink(&g1)), (b"sub4", Put::Gitlink(&g1))]);
        let run = w.commit(&w.base, &[(b"r.txt", Put::File(b"r\n"))]);
        let card = w.commit(
            &w.base,
            &[
                (b"sub2", Put::Gitlink(&g3)),
                (b"sub3", Put::Gitlink(&g3)),
                (b"sub4", Put::Gone),
            ],
        );
        let r = w.integration(&run, &card);
        assert_eq!(r.merge.exit, 0);
        let dir = w.replayed(&r.merge.tree);
        for sub in ["sub2", "sub3"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let gitlink = |path: &str| refused(path, Reason::Gitlink);
        // As the replay left them, the card's gitlink changes are refused as such.
        let c = w.classify(&r, &dir, &[], &[], &[]);
        assert_eq!(
            c.refused,
            [gitlink("sub2"), gitlink("sub3"), gitlink("sub4")]
        );
        // The worker puts a file where the card added a gitlink, and a nested repository where
        // the card deleted one.
        std::fs::remove_dir(dir.join("sub3")).unwrap();
        write(&dir, "sub3", b"a file\n");
        std::fs::create_dir_all(dir.join("sub4/.git")).unwrap();
        let c = w.classify(&r, &dir, &[], &[], &[]);
        assert_eq!(
            c.refused,
            [
                gitlink("sub2"),
                refused("sub3", Reason::NoLine),
                refused("sub4", Reason::NoLine)
            ]
        );
        // With their lines, inside the allowance or not.
        let lines = [
            Resolution::WorkerEdit(ps("sub3")),
            Resolution::WorkerEdit(ps("sub4")),
        ];
        let c = w.classify(&r, &dir, &[], &lines, &["sub3"]);
        assert_eq!(
            c.refused,
            [
                gitlink("sub2"),
                gitlink("sub3"),
                refused("sub4", Reason::OutsideAllowed)
            ]
        );
        assert_eq!((c.replayed.len(), c.admitted_edits.len()), (0, 0));
    }

    #[test]
    fn a_path_beneath_a_gitlink_or_a_nested_repository_is_never_taken() {
        let g = |c: char| c.to_string().repeat(40);
        let (g1, g3) = (g('1'), g('3'));
        let w = World::new(&[
            (b"sub", Put::Gitlink(&g1)),
            (b"s", Put::Gitlink(&g1)),
            (b"vendor/x", Put::File(b"x\n")),
        ]);
        let run = w.commit(&w.base, &[(b"s", Put::Gone)]);
        let card = w.commit(
            &w.base,
            &[
                (b"s", Put::Gitlink(&g3)),
                (b"sub3", Put::Gitlink(&g3)),
                (b"vendor/x", Put::File(b"X\n")),
            ],
        );
        let mut r = w.integration(&run, &card);
        assert_eq!(stages(&r, b"s"), [1, 3]);
        // Git leaves the card's gitlink at `s` in the merge's tree; without it in the replay
        // set, only the conflict's stages say a gitlink is there.
        r.replay.retain(|e| e.path != ps("s"));
        let dir = w.replayed(&r.merge.tree);
        // Files beneath a gitlink of the run tip (`sub`), of a conflict's stages (`s`) and of
        // the replay set (`sub3`), and beneath a nested repository in the checkout (`vendor`).
        for path in ["sub/f", "s/f", "sub3/f", "vendor/y"] {
            let at = dir.join(path);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, b"f\n").unwrap();
        }
        std::fs::create_dir_all(dir.join("vendor/.git")).unwrap();
        let changed = [ps("s/f"), ps("sub/f"), ps("sub3/f"), ps("vendor/y")];
        let lines = changed.clone().map(Resolution::WorkerEdit);
        let allowed = ["s", "sub", "sub3", "vendor"];
        let gitlink = |path: &str| refused(path, Reason::Gitlink);
        let c = w.classify(&r, &dir, &changed, &lines, &allowed);
        assert_eq!((c.replayed.len(), c.admitted_edits.len()), (0, 0));
        assert_eq!(
            c.refused,
            [
                refused("s", Reason::Unresolved),
                gitlink("s/f"),
                gitlink("sub/f"),
                gitlink("sub3"),
                gitlink("sub3/f"),
                gitlink("vendor/x"),
                gitlink("vendor/y"),
            ]
        );
        // Without their lines, the worker's files are edits with no line; the card's change
        // beneath the nested repository, as the replay wrote it, is still refused as such.
        let c = w.classify(&r, &dir, &changed, &[], &allowed);
        assert_eq!(
            c.refused,
            [
                refused("s", Reason::Unresolved),
                refused("s/f", Reason::NoLine),
                refused("sub/f", Reason::NoLine),
                gitlink("sub3"),
                refused("sub3/f", Reason::NoLine),
                gitlink("vendor/x"),
                refused("vendor/y", Reason::NoLine),
            ]
        );
    }

    #[test]
    fn a_file_directory_conflict_renamed_to_path_tilde_rev_is_recorded_and_resolved() {
        let w = World::new(&[(b"d", Put::File(b"x\n"))]);
        let run = w.commit(&w.base, &[(b"d", Put::File(b"RUN\n"))]);
        let card = w.commit(&w.base, &[(b"d", Put::Gone), (b"d/x", Put::File(b"y\n"))]);
        let r = w.integration(&run, &card);
        let moved = format!("d~{run}");
        assert_eq!(stages(&r, moved.as_bytes()), [1, 2]);
        let replay: Vec<(PyStr, u32)> = r.replay.iter().map(|e| (e.path.clone(), e.mode)).collect();
        assert_eq!(
            replay,
            [(ps("d"), 0), (ps("d/x"), 0o100644), (ps(&moved), 0o100644),]
        );
        let fd = record_of(&r, "CONFLICT (file/directory)");
        assert_eq!(r.merge.messages[fd].paths, [ps(&moved), ps("d")]);
        let dir = w.replayed(&r.merge.tree);
        assert!(dir.join("d").is_dir() && dir.join(&moved).is_file());
        std::fs::remove_file(dir.join(&moved)).unwrap();
        let lines = [Resolution::Deleted(ps(&moved))];
        let c = w.classify(&r, &dir, &[], &lines, &[]);
        assert_eq!(c.resolved, lines);
        assert_eq!(c.replayed, [ps("d"), ps("d/x")]);
        assert_eq!(c.refused, []);
        // `d`, named beside the conflicted path, is outside the conflicted-file list.
        assert_eq!(unverifiable(&r, &c), [Unverifiable::Record(fd)]);
        let tree = candidate_tree(&w.copy, &run, &c, &dir).unwrap();
        assert_eq!(
            w.at(&tree, b"d").map(|(mode, _)| mode),
            Some("040000".into())
        );
        assert_eq!(w.at(&tree, b"d/x").map(|(_, id)| id), Some(w.blob(b"y\n")));
        assert_eq!(w.at(&tree, moved.as_bytes()), None);
    }

    #[test]
    fn a_candidate_tree_that_would_change_an_unclassified_path_is_an_error() {
        let w = World::new(&[(b"e/y", Put::File(b"y\n"))]);
        let run = w.commit(&w.base, &[(b"r.txt", Put::File(b"r\n"))]);
        let dir = w.f.root().join("checkout");
        std::fs::create_dir(&dir).unwrap();
        write(&dir, "e", b"a file where a folder was\n");
        let c = Classification {
            admitted_edits: vec![ps("e")],
            ..Classification::default()
        };
        let e = candidate_tree(&w.copy, &run, &c, &dir).unwrap_err();
        assert!(e.message.contains("e/y"), "{e}");
        // Something Git can't stage at a classified path is an error too.
        std::fs::remove_file(dir.join("e")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(dir.join("e"))
            .status()
            .unwrap();
        assert!(made.success());
        assert!(candidate_tree(&w.copy, &run, &c, &dir).is_err());
    }
}
