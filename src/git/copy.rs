//! leadhand's own copy of the history a run trusts (spec 1.8, "Verified history", C32, R13, R18): a
//! bare repository at `<common>/leadhand/<run id>`, made at `start` with the base; leadhand puts
//! commits in it only by fetch, and otherwise writes there only the objects of a conflicting
//! card's replay (`replay`), which Git hashes itself. It isn't write-protected, so a worker who
//! can write the common folder can write it too (`docs/compatibility.md`'s known limit for the
//! copy). Everything leadhand later reads of a run's commits comes from it, never from the
//! shared store again.
//!
//! - **Commits enter only by fetch.** `git fetch` from `<common>`, named by its path
//!   (never a remote the repository's config names), with the sealed environment and the pinned
//!   settings of every leadhand Git call. A fetch re-hashes every object it receives, so each
//!   object leadhand takes is checked against its ID; one already in the copy is not checked
//!   again. A fetch never borrows the shared store: no alternates, no hard links. Every Git call
//!   on the copy is `Git::own`, so an inherited `GIT_ALTERNATE_OBJECT_DIRECTORIES` never lends
//!   it another store's objects either (reads of the shared store stay `Git::bare`), and,
//!   whatever the copy's `config` says, none fetches a missing object lazily from a promisor
//!   remote (`GIT_NO_LAZY_FETCH=1`, on a Git that knows it: see `Git::own`) or uses a transport
//!   but Git's local one (`GIT_ALLOW_PROTOCOL=file`). Replacement refs are ignored on both sides:
//!   `GIT_NO_REPLACE_OBJECTS` on this side; Git's local transport strips that variable from
//!   upload-pack's environment, and upload-pack and pack-objects ignore replacement refs
//!   themselves.
//! - **The replay's own objects.** `replay::merge` writes merge-tree's blobs and trees into the
//!   copy's objects (from a scratch repository of leadhand's own), and `replay::candidate_tree`
//!   the checkout's files (`hash-object -w`) and the candidate's tree. Git hashes each itself,
//!   so each is the object its ID names, and none is a commit the run trusts: `has` takes only
//!   a commit a ref under `refs/leadhand/` reaches, and the replay writes no commit and no ref.
//! - **What it holds (R18).** The base, under `refs/leadhand/base`, and every commit from the base
//!   to each commit taken, each with its trees and files, under `refs/leadhand/taken/<id>`. When a
//!   remote-tracking ref of `origin` in `<common>` already contains the base, the base comes
//!   without its older history; when none does, with the base's ancestors those refs lack. No
//!   network call.
//! - **A commit that can't be fetched whole** fails with `OBJECTS_CHANGED`: a commit is the
//!   copy's only once a ref of the copy reaches it (a failed fetch can leave objects behind,
//!   which no ref reaches).
//! - **Made and removed in two phases.** `create` builds the copy in a folder of its own,
//!   `<run id>.creating`, and publishes it with one rename; `remove` moves it aside to
//!   `<run id>.removing` with one rename, then deletes it. So a crash leaves the whole copy at its
//!   path or none, and the next `create` or `remove` finishes what the crash left.
//! - **Not trusted blindly.** The folder isn't write-protected yet, so no path under
//!   `<common>/leadhand` is followed through a symlink: each folder is opened relative to the one
//!   before, without following one, and the removal deletes through those descriptors. `open`
//!   refuses anything but the bare repository `create` made, and never initialises or repairs
//!   it. A run ID is 12 hex digits; anything else is refused, never joined to a path.
//! - **The checkout comparison (H4).** `differences` lists what in a tree isn't a commit's
//!   checkout, byte for byte, against a checkout made from the copy alone in a folder of its
//!   own (`leadhand-checkout`), deleted afterwards; `restore` puts listed paths back the same
//!   way. Both check out through a bare repository made empty there that reads the copy's
//!   objects and the commit's own attributes (`GIT_ATTR_SOURCE`), never the copy's `config` or
//!   `info/attributes`, so no filter driver a worker plants there runs. The engine calls them
//!   at each point spec 1.8 lists (`engine::violations`).
//! - **Its pins (design E3, D13).** `create` writes `fetch.bundleURI` and
//!   `core.alternateRefsCommand` empty into the copy's `config`, and every Git call on the copy
//!   repeats both on its command line (`OWN_CONFIG`), which wins over what the file says later:
//!   no fetch into the copy fetches a bundle first, and none runs an alternate-refs command.

use std::collections::BTreeSet;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, fchmod, fstat, mkdirat, openat, readlinkat, renameat,
    statat, unlinkat,
};
use rustix::io::Errno;

use super::{FETCH_TIMEOUT, Git, Tree};
use crate::briefs::SCRATCH;
use crate::error::{Error, Kind, Result};
use crate::wire::PyStr;

/// Why a commit could not be taken whole (spec 1.8, "What a difference means").
pub const OBJECTS_CHANGED: &str = "the repository's objects no longer match their IDs";
/// A run whose copy is missing when one is needed: followed by `: <path>`.
pub const COPY_MISSING: &str = "leadhand's copy of this run's commits is missing";

/// `OBJECTS_CHANGED`, of its kind (`Kind::ObjectsChanged`).
pub fn objects_changed() -> Error {
    Error::msg(OBJECTS_CHANGED).with_kind(Kind::ObjectsChanged)
}

/// `COPY_MISSING` with the copy's path, of its kind (`Kind::CopyMissing`, the path's bytes kept).
fn missing(path: &Path) -> Error {
    let text =
        PyStr::from_os_parts(&[OsStr::new(COPY_MISSING), OsStr::new(": "), path.as_os_str()]);
    Error::msg(format!("{COPY_MISSING}: {}", path.display())).with_kind(Kind::CopyMissing(text))
}

/// The folder in `<common>` that holds every run's copy.
const FOLDER: &str = "leadhand";
/// The copy's ref for the base.
const BASE_REF: &str = "refs/leadhand/base";
/// The prefix of the copy's ref for each commit taken.
const TAKEN: &str = "refs/leadhand/taken/";
/// `origin`'s remote-tracking refs in `<common>`.
const ORIGIN: &str = "refs/remotes/origin/";
/// The suffixes of a copy being built, and of one being removed.
const CREATING: &str = ".creating";
const REMOVING: &str = ".removing";
/// The folder in the copy where `differences` checks a commit out, deleted afterwards.
const CHECKOUT: &str = "leadhand-checkout";
/// The bare repository a checkout from the copy runs in, inside `CHECKOUT`.
const REPO: &str = "repo";

/// Every fetch into the copy: no tags followed, no `FETCH_HEAD`, no maintenance started in the
/// background, no submodule fetched.
const FETCH: [&str; 6] = [
    "fetch",
    "--quiet",
    "--no-tags",
    "--no-write-fetch-head",
    "--no-auto-maintenance",
    "--no-recurse-submodules",
];

/// The settings `create` writes off (empty) in the copy's `config` (D13), as every Git call in
/// the copy also sets them on its command line (`runner::OWN_CONFIG`).
const PINS: [&str; 2] = ["fetch.bundleURI", "core.alternateRefsCommand"];

/// How a folder under `<common>` is opened: never through a symlink.
pub(super) const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// A run's copy: a bare repository leadhand puts commits in only by fetch (the replay adds
/// objects of its own, which Git hashes itself; see the module's doc).
#[derive(Debug)]
pub struct Copy {
    common: PathBuf,
    run_id: String,
    git: Git,
}

impl Copy {
    /// `<common>/leadhand/<run id>`. A run ID that isn't 12 hex digits, or a `common` that isn't
    /// absolute, is refused.
    pub fn path(common: &Path, run_id: &str) -> Result<PathBuf> {
        if run_id.len() != 12
            || !run_id
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(Error::msg(format!(
                "refused: {run_id:?} is not a run ID (12 hex digits)"
            )));
        }
        if !common.is_absolute() {
            return Err(Error::msg(format!(
                "refused: the Git common folder {} is not absolute",
                common.display()
            )));
        }
        Ok(common.join(FOLDER).join(run_id))
    }

    /// Makes the run's copy holding `base` (and the base's ancestors `origin` lacks), fetched from
    /// `<common>`. A copy already at the path is refused, never reused; what an interrupted
    /// `create` left is removed first. The folder is made with mode 0700.
    pub fn create(common: &Path, run_id: &str, base: &str) -> Result<Copy> {
        let path = Copy::path(common, run_id)?;
        object_id(base)?;
        let parent = folder(common, true)?.ok_or_else(|| Error::io(&path, Errno::NOENT.into()))?;
        match statat(&parent, run_id, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => {}
            Ok(_) => {
                return Err(Error::msg(format!(
                    "refused: {} already exists; leadhand makes its copy of a run's commits once",
                    path.display()
                )));
            }
            Err(e) => return Err(Error::io(&path, e.into())),
        }
        let name = format!("{run_id}{CREATING}");
        let building = path.with_file_name(&name);
        // Never published, so never read: an interrupted `create` is begun again.
        discard(&parent, &name, &building)?;
        mkdirat(&parent, name.as_str(), Mode::RWXU).map_err(|e| Error::io(&building, e.into()))?;
        let built = openat(&parent, name.as_str(), DIR_FLAGS, Mode::empty())
            .map_err(|e| refusal(&parent, &name, &building, e))
            .and_then(|dir| build(common, &dir, &building, base));
        if let Err(e) = built {
            let _ = discard(&parent, &name, &building);
            return Err(e);
        }
        crate::testing::crash_point("before_copy_publish");
        renameat(&parent, name.as_str(), &parent, run_id)
            .map_err(|e| Error::io(&path, e.into()))?;
        Copy::open(common, run_id)
    }

    /// The run's copy, as `create` made it; `COPY_MISSING` with its path when there is none.
    /// Anything else at the path is refused, never initialised or repaired.
    pub fn open(common: &Path, run_id: &str) -> Result<Copy> {
        match Copy::find(common, run_id)? {
            Some(copy) => Ok(copy),
            None => Err(missing(&Copy::path(common, run_id)?)),
        }
    }

    /// As `open`, with `None` when no copy is at the path.
    pub(crate) fn find(common: &Path, run_id: &str) -> Result<Option<Copy>> {
        let path = Copy::path(common, run_id)?;
        let Some(parent) = folder(common, false)? else {
            return Ok(None);
        };
        let dir = match openat(&parent, run_id, DIR_FLAGS, Mode::empty()) {
            Ok(dir) => dir,
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(refusal(&parent, run_id, &path, e)),
        };
        inspect(&dir).map_err(|why| not_the_copy(&path, &why))?;
        let git = Git::own(&path)?;
        let bare = git
            .run(&[os("rev-parse"), os("--is-bare-repository")])
            .is_ok_and(|out| out.trim_ascii_end() == b"true");
        let base = format!("{BASE_REF}^{{commit}}");
        if !bare || !git.ok(&[os("rev-parse"), os("--verify"), os("--quiet"), os(&base)]) {
            return Err(not_the_copy(&path, "Git does not read it as one"));
        }
        Ok(Some(Copy {
            common: common.to_path_buf(),
            run_id: run_id.to_string(),
            git,
        }))
    }

    /// Fetches `sha` from `<common>`, unless the copy already has it. Afterwards the copy has
    /// it, and every commit from the base to it with its trees and files; else `OBJECTS_CHANGED`.
    /// The folder at the copy's path is checked again first, as `open` checks it: one that
    /// changed since is refused, not written.
    pub fn take(&self, sha: &str) -> Result<()> {
        object_id(sha)?;
        Copy::open(&self.common, &self.run_id)?;
        if self.has(sha) {
            return Ok(());
        }
        let to = format!("{TAKEN}{sha}");
        fetch(&self.git, &self.common, sha, &to, &[])?;
        // Every object from the base to `sha`, its trees and files included, is in the copy.
        let whole = self.git.ok(&[
            os("rev-list"),
            os("--objects"),
            os("--quiet"),
            os(sha),
            os("--not"),
            os(BASE_REF),
        ]);
        if !whole || !self.has(sha) {
            return Err(objects_changed());
        }
        Ok(())
    }

    /// Whether `sha` is a commit the copy holds: one a ref of the copy reaches.
    pub fn has(&self, sha: &str) -> bool {
        object_id(sha).is_ok() && reached(&self.git, sha)
    }

    /// Git in the copy, for reads; never the shared store again.
    pub fn git(&self) -> &Git {
        &self.git
    }

    /// The repository-relative paths whose bytes or mode in `tree.work` differ from a checkout
    /// of `sha` made from the copy, under that commit's own attributes (spec 1.8, "A tree that
    /// something reads or runs must be the commit's checkout"), in byte order. A file that
    /// cleans back to its blob but isn't its checkout is listed; a symlink is compared by its
    /// target and never followed; a path behind a symlink or a file is listed. With
    /// `pristine`, anything else in the tree is listed too, ignored files included (an
    /// untracked folder once, by its own path), apart from the worktree's `.git` and
    /// leadhand's scratch folder.
    ///
    /// The reference is checked out from the copy alone (`checkout_git`: none of the copy's
    /// settings or `info/attributes` apply), in Git's environment for every leadhand call
    /// (`SAFE_ENV`: a file stored through LFS is its pointer on both sides), into a folder of
    /// the copy's own that is deleted afterwards. It reads the tree and restores nothing. A
    /// commit the copy doesn't hold is refused, never taken.
    pub fn differences(&self, sha: &str, tree: &Tree, pristine: bool) -> Result<Vec<PyStr>> {
        object_id(sha)?;
        Copy::open(&self.common, &self.run_id)?;
        if !self.has(sha) {
            return Err(Error::msg(format!(
                "{sha} is not in leadhand's copy of this run's commits"
            )));
        }
        let listed =
            self.with_scratch(|at, scratch| self.compare(sha, at, scratch, &tree.work, pristine))?;
        Ok(listed
            .iter()
            .map(|p| PyStr::from_os(OsStr::from_bytes(p)))
            .collect())
    }

    /// Puts each of `paths` (repository-relative, as `differences` lists them) in `tree.work`
    /// back as a checkout of `sha` made from the copy produces it: a path `sha` tracks is checked
    /// out over whatever is there (`checkout-index --force`, which replaces a folder, a file or
    /// a symlink in its way, and never writes through a symlink on the way to it); any other is
    /// deleted, a folder with everything in it, never following a symlink. Nothing else in the
    /// tree is touched, the tree's index included. The checkout is `differences`' own
    /// (`checkout_git`). It does not compare again: the caller does. A commit the copy doesn't
    /// hold is refused.
    pub fn restore(&self, sha: &str, tree: &Tree, paths: &[PyStr]) -> Result<()> {
        object_id(sha)?;
        Copy::open(&self.common, &self.run_id)?;
        if !self.has(sha) {
            return Err(Error::msg(format!(
                "{sha} is not in leadhand's copy of this run's commits"
            )));
        }
        let listed = self.git.run(&[
            os("ls-tree"),
            os("-r"),
            os("-z"),
            os("--name-only"),
            os(sha),
        ])?;
        let tracked: BTreeSet<Vec<u8>> = super::split_nul(&listed).into_iter().collect();
        let mut checkout = Vec::new();
        let root = rustix::fs::open(&tree.work, DIR_FLAGS, Mode::empty())
            .map_err(|e| Error::io(&tree.work, e.into()))?;
        for path in paths {
            let rel = path.to_os()?.as_bytes().to_vec();
            if tracked.contains(&rel) {
                checkout.extend_from_slice(&rel);
                checkout.push(0);
            } else {
                remove(&root, &rel, &tree.work)?;
            }
        }
        if checkout.is_empty() {
            return Ok(());
        }
        self.with_scratch(|at, scratch| {
            let (git, objects) = self.checkout_git(at, scratch)?;
            let index = scratch.join("index");
            let env = checkout_env(sha, &objects, &index);
            git.run_env(&[os("read-tree"), os(sha)], &env)?;
            let mut env = env.to_vec();
            env.push(("GIT_WORK_TREE", tree.work.as_os_str()));
            git.run_env_input(
                &[os("checkout-index"), os("--force"), os("--stdin"), os("-z")],
                &env,
                &checkout,
            )?;
            Ok(())
        })
    }

    /// Git for a checkout from the copy that reads none of the copy's own settings: a bare
    /// repository of leadhand's own, made empty in `scratch` (open as `at`) with no template,
    /// whose calls read the copy's objects (`GIT_OBJECT_DIRECTORY`, set by `checkout_env`).
    /// The copy's `config` (a filter driver it names, say) and its `info/attributes` are never
    /// read; only the object format is, so the two agree. The path of the copy's objects.
    pub(super) fn checkout_git(&self, at: &OwnedFd, scratch: &Path) -> Result<(Git, PathBuf)> {
        let format = self
            .git
            .run(&[os("rev-parse"), os("--show-object-format")])?;
        let format = String::from_utf8_lossy(format.trim_ascii_end()).into_owned();
        let repo = scratch.join(REPO);
        mkdirat(at, REPO, Mode::RWXU).map_err(|e| Error::io(&repo, e.into()))?;
        let git = Git::own(&repo)?;
        git.run(&[
            os("init"),
            os("--bare"),
            os("--quiet"),
            os("--template="),
            os(&format!("--object-format={format}")),
        ])?;
        Ok((git, Copy::path(&self.common, &self.run_id)?.join("objects")))
    }

    /// `act` with the copy's scratch folder (`leadhand-checkout`, open, and its path) made empty
    /// first and deleted afterwards, whatever `act` returned.
    pub(super) fn with_scratch<T>(
        &self,
        act: impl FnOnce(&OwnedFd, &Path) -> Result<T>,
    ) -> Result<T> {
        let path = Copy::path(&self.common, &self.run_id)?;
        let parent = folder(&self.common, false)?.ok_or_else(|| missing(&path))?;
        let dir = openat(&parent, self.run_id.as_str(), DIR_FLAGS, Mode::empty())
            .map_err(|e| refusal(&parent, &self.run_id, &path, e))?;
        let scratch = path.join(CHECKOUT);
        discard(&dir, CHECKOUT, &scratch)?;
        mkdirat(&dir, CHECKOUT, Mode::RWXU).map_err(|e| Error::io(&scratch, e.into()))?;
        let out = openat(&dir, CHECKOUT, DIR_FLAGS, Mode::empty())
            .map_err(|e| refusal(&dir, CHECKOUT, &scratch, e))
            .and_then(|at| act(&at, &scratch));
        let removed = discard(&dir, CHECKOUT, &scratch);
        let out = out?;
        removed?;
        Ok(out)
    }

    /// `differences` once `scratch` (open as `at`) is an empty folder of the copy's own: `sha`
    /// read into an index there and checked out from it into `tree/`, so the checkout reads the
    /// commit's own `.gitattributes`, then each path compared.
    fn compare(
        &self,
        sha: &str,
        at: &OwnedFd,
        scratch: &Path,
        work: &Path,
        pristine: bool,
    ) -> Result<Vec<Vec<u8>>> {
        let index = scratch.join("index");
        let reference = scratch.join("tree");
        mkdirat(at, "tree", Mode::RWXU).map_err(|e| Error::io(&reference, e.into()))?;
        let (git, objects) = self.checkout_git(at, scratch)?;
        let env = checkout_env(sha, &objects, &index);
        git.run_env(&[os("read-tree"), os(sha)], &env)?;
        let mut env = env.to_vec();
        env.push(("GIT_WORK_TREE", reference.as_os_str()));
        git.run_env(&[os("checkout-index"), os("--all"), os("--force")], &env)?;
        let listed = self
            .git
            .run(&[os("ls-tree"), os("-r"), os("-z"), os(sha)])?;
        let mut entries = Vec::new();
        for record in super::split_nul(&listed) {
            let (Some(tab), Some(space)) = (
                record.iter().position(|b| *b == b'\t'),
                record.iter().position(|b| *b == b' '),
            ) else {
                return Err(Error::msg(format!(
                    "git ls-tree: unexpected output for {sha}"
                )));
            };
            entries.push((record[..space].to_vec(), record[tab + 1..].to_vec()));
        }
        let theirs = openat(at, "tree", DIR_FLAGS, Mode::empty())
            .map_err(|e| refusal(at, "tree", &reference, e))?;
        let ours = rustix::fs::open(work, DIR_FLAGS, Mode::empty())
            .map_err(|e| Error::io(work, e.into()))?;
        let mut out = Vec::new();
        for (mode, name) in &entries {
            let want = entry(&theirs, name)
                .map_err(|e| Error::io(&reference.join(OsStr::from_bytes(name)), e.into()))?;
            if !same(mode, &want, entry(&ours, name).ok().as_ref()) {
                out.push(name.clone());
            }
        }
        if pristine {
            let tracked: BTreeSet<&[u8]> = entries.iter().map(|(_, n)| n.as_slice()).collect();
            let mut parents = BTreeSet::new();
            for name in tracked.iter().copied() {
                for (i, b) in name.iter().enumerate() {
                    if *b == b'/' {
                        parents.insert(&name[..i]);
                    }
                }
            }
            extras(&ours, b"", &tracked, &parents, work, &mut out)?;
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// Deletes the copy.
    pub fn remove(self) -> Result<()> {
        Copy::remove_at(&self.common, &self.run_id)
    }

    /// Deletes the real directory at `<common>/leadhand/<run id>`, whatever it holds, and
    /// finishes a removal a crash interrupted; nothing when neither is there (a run started
    /// before the copy existed). The copy first leaves its path in one rename, so a crash never
    /// leaves part of one there. A symlinked `leadhand` or run folder is refused.
    pub(crate) fn remove_at(common: &Path, run_id: &str) -> Result<()> {
        let path = Copy::path(common, run_id)?;
        let Some(parent) = folder(common, false)? else {
            return Ok(());
        };
        let name = format!("{run_id}{REMOVING}");
        let aside = path.with_file_name(&name);
        discard(&parent, &name, &aside)?;
        match openat(&parent, run_id, DIR_FLAGS, Mode::empty()) {
            Ok(_) => {}
            Err(Errno::NOENT) => return Ok(()),
            Err(e) => return Err(refusal(&parent, run_id, &path, e)),
        }
        renameat(&parent, run_id, &parent, name.as_str())
            .map_err(|e| Error::io(&path, e.into()))?;
        discard(&parent, &name, &aside)
    }
}

/// The environment of a checkout from the copy (`Copy::checkout_git`): the copy's `objects`,
/// an index of the scratch folder's own, and `sha`'s attributes as the only attributes the
/// commits give (`GIT_ATTR_SOURCE`), never a `.gitattributes` in the tree written to.
fn checkout_env<'a>(
    sha: &'a str,
    objects: &'a Path,
    index: &'a Path,
) -> [(&'static str, &'a OsStr); 3] {
    [
        ("GIT_OBJECT_DIRECTORY", objects.as_os_str()),
        ("GIT_INDEX_FILE", index.as_os_str()),
        ("GIT_ATTR_SOURCE", OsStr::new(sha)),
    ]
}

/// Initialises the copy in the empty folder `dir` (at `path`) and fetches the base into it.
fn build(common: &Path, dir: &OwnedFd, path: &Path, base: &str) -> Result<()> {
    let shared = Git::bare(common)?;
    let format = shared.run(&[os("rev-parse"), os("--show-object-format")])?;
    let mut object_format = OsString::from("--object-format=");
    object_format.push(OsStr::from_bytes(format.trim_ascii_end()));
    let git = Git::own(path)?;
    git.run(&[
        os("init"),
        os("--quiet"),
        os("--bare"),
        os("--template="),
        &object_format,
    ])?;
    // Exactly 0700, whatever the umask or a `core.sharedRepository` setting made of it.
    fchmod(dir, Mode::RWXU).map_err(|e| Error::io(path, e.into()))?;
    // The copy's pins (D13), off in its own `config` too; every call also sets them on its
    // command line (`OWN_CONFIG`), which wins over this file.
    for key in PINS {
        git.run(&[os("config"), os(key), os("")])?;
    }
    let history = history(&shared, base)?;
    fetch(&git, common, base, BASE_REF, &history)?;
    if !reached(&git, base) {
        return Err(objects_changed());
    }
    Ok(())
}

/// How much of the base's history the copy fetches (R18), judged from `origin`'s
/// remote-tracking refs in `<common>`, with no network call: none of it when one of them
/// contains the base (`--depth=1`); else the ancestors none of them reaches
/// (`--shallow-exclude` for each), which is all of them when there are no such refs.
fn history(shared: &Git, base: &str) -> Result<Vec<OsString>> {
    let mut contains = OsString::from("--contains=");
    contains.push(base);
    let holders = shared
        .run(&[
            os("for-each-ref"),
            &contains,
            os("--count=1"),
            os("--format=%(refname)"),
            os(ORIGIN),
        ])
        .map_err(|_| objects_changed())?;
    if !holders.trim_ascii().is_empty() {
        return Ok(vec![OsString::from("--depth=1")]);
    }
    let refs = shared.run(&[os("for-each-ref"), os("--format=%(refname)"), os(ORIGIN)])?;
    Ok(refs
        .split(|b| *b == b'\n')
        .filter(|name| !name.is_empty())
        .map(|name| {
            let mut arg = OsString::from("--shallow-exclude=");
            arg.push(OsStr::from_bytes(name));
            arg
        })
        .collect())
}

/// `git fetch <common> <sha>:<to>`, with `extra` before the repository; `OBJECTS_CHANGED` when
/// Git fails. `git` is the copy's `Git::own`, so only Git's local transport may run
/// (`GIT_ALLOW_PROTOCOL=file`, which wins over any `protocol.*.allow` setting): a
/// `url.<x>.insteadOf` planted in the copy's `config` can point the fetch at another local
/// repository but never at another transport.
fn fetch(git: &Git, common: &Path, sha: &str, to: &str, extra: &[OsString]) -> Result<()> {
    let refspec = OsString::from(format!("{sha}:{to}"));
    let mut args: Vec<&OsStr> = FETCH.iter().map(OsStr::new).collect();
    args.extend(extra.iter().map(OsString::as_os_str));
    args.extend([common.as_os_str(), refspec.as_os_str()]);
    git.with_deadline(FETCH_TIMEOUT)
        .run(&args)
        .map(drop)
        .map_err(|_| objects_changed())
}

/// Whether a ref of the copy reaches the commit `sha`.
fn reached(git: &Git, sha: &str) -> bool {
    let mut contains = OsString::from("--contains=");
    contains.push(sha);
    git.run(&[
        os("for-each-ref"),
        &contains,
        os("--count=1"),
        os("--format=%(refname)"),
        os("refs/leadhand/"),
    ])
    .is_ok_and(|out| !out.trim_ascii().is_empty())
}

/// What is at a path in a tree, reached without following a symlink.
pub(super) enum Found {
    /// A regular file, open, and whether its owner may execute it.
    File(File, bool),
    /// A symlink, by its target.
    Link(Vec<u8>),
    Folder,
    /// Anything else.
    Other,
}

/// What is at the repository-relative path `name` under the folder `root`, each folder on the
/// way opened without following a symlink. A component Git never checks out (empty, `.` or
/// `..`) is not found.
pub(super) fn entry(root: &OwnedFd, name: &[u8]) -> rustix::io::Result<Found> {
    let mut parts = name.split(|b| *b == b'/');
    let last = OsStr::from_bytes(parts.next_back().unwrap_or_default());
    let mut opened: Option<OwnedFd> = None;
    let plain = |part: &OsStr| !matches!(part.as_bytes(), b"" | b"." | b"..");
    for part in parts.map(OsStr::from_bytes) {
        if !plain(part) {
            return Err(Errno::NOENT);
        }
        let at = opened.as_ref().unwrap_or(root);
        opened = Some(openat(at, part, DIR_FLAGS, Mode::empty())?);
    }
    if !plain(last) {
        return Err(Errno::NOENT);
    }
    let at = opened.as_ref().unwrap_or(root);
    let st = statat(at, last, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(st.st_mode).is_symlink() {
        return Ok(Found::Link(readlinkat(at, last, Vec::new())?.into_bytes()));
    }
    // Never blocks on a FIFO put in a file's place since.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = openat(at, last, flags, Mode::empty())?;
    let st = fstat(&fd)?;
    let kind = FileType::from_raw_mode(st.st_mode);
    Ok(if kind.is_file() {
        Found::File(File::from(fd), st.st_mode & 0o100 != 0)
    } else if kind.is_dir() {
        Found::Folder
    } else {
        Found::Other
    })
}

/// Whether `got`, what the tree has at a path Git tracks with `mode`, is what the checkout
/// made there, `want`: a file's bytes and executable bit, a symlink's target, a submodule's
/// folder. A file the checkout left as a Git LFS pointer (leadhand never fetches LFS content)
/// may also hold the very object the pointer names (`lfs_object`).
fn same(mode: &[u8], want: &Found, got: Option<&Found>) -> bool {
    match (mode, want, got) {
        (b"100644" | b"100755", Found::File(theirs, _), Some(Found::File(ours, exec))) => {
            *exec == (mode == b"100755")
                && (same_bytes(theirs, ours).unwrap_or(false)
                    || lfs_object(theirs, ours).unwrap_or(false))
        }
        (b"120000", Found::Link(theirs), Some(Found::Link(ours))) => theirs == ours,
        (b"160000", Found::Folder, Some(Found::Folder)) => true,
        _ => false,
    }
}

/// Whether two open files hold the same bytes, read a block at a time.
fn same_bytes(mut a: &File, mut b: &File) -> std::io::Result<bool> {
    const BLOCK: usize = 1 << 16;
    let (mut x, mut y) = (vec![0; BLOCK], vec![0; BLOCK]);
    loop {
        let n = fill(&mut a, &mut x)?;
        let m = fill(&mut b, &mut y)?;
        if x[..n] != y[..m] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
}

/// The first line of a Git LFS pointer.
const LFS_VERSION: &[u8] = b"version https://git-lfs.github.com/spec/v1\n";

/// Whether `ours` is the object the Git LFS pointer `theirs` names, checked by its bytes alone
/// (no filter runs): `theirs` is a pointer exactly as git-lfs writes one (`version …`,
/// `oid sha256:<64 lowercase hex>`, `size <n>`, three lines and nothing else), and `ours`
/// holds `n` bytes whose SHA-256 is that ID. Such a file cleans back to the pointer and nothing
/// else does, so it is the commit's file with its content fetched (`git lfs pull`).
fn lfs_object(theirs: &File, ours: &File) -> std::io::Result<bool> {
    use std::os::unix::fs::FileExt;
    let mut pointer = vec![0; 1024];
    let n = read_full_at(theirs, &mut pointer, 0)?;
    let Some(rest) = pointer[..n].strip_prefix(LFS_VERSION) else {
        return Ok(false);
    };
    let Some(rest) = rest.strip_prefix(b"oid sha256:") else {
        return Ok(false);
    };
    let Some((oid, size)) = rest.split_at_checked(64) else {
        return Ok(false);
    };
    let size = size
        .strip_prefix(b"\nsize ")
        .and_then(|s| s.strip_suffix(b"\n"))
        .and_then(|s| std::str::from_utf8(s).ok())
        .and_then(|s| s.parse::<u64>().ok().filter(|n| n.to_string() == s));
    let (Some(size), true) = (
        size,
        oid.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
    ) else {
        return Ok(false);
    };
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    let mut buf = vec![0; 1 << 16];
    let mut at = 0_u64;
    loop {
        let k = match ours.read_at(&mut buf, at) {
            Ok(0) => break,
            Ok(k) => k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        at += k as u64;
        if at > size {
            return Ok(false);
        }
        sha2::Digest::update(&mut hasher, &buf[..k]);
    }
    let digest = sha2::Digest::finalize(hasher);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok(at == size && hex.as_bytes() == oid)
}

/// Reads into `buf` from `offset` until it is full or the file ends; how much was read.
fn read_full_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    let mut n = 0;
    while n < buf.len() {
        match file.read_at(&mut buf[n..], offset + n as u64) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Reads into `buf` until it is full or the file ends; how much was read.
fn fill(file: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match file.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Into `out`, what `pristine` lists under the folder `dir` (the tree's `prefix`, the tree
/// being at `work`): each entry that isn't tracked and that no tracked path lies under, by its
/// own path, and anything but a folder where tracked paths lie under; the worktree's `.git`
/// and leadhand's scratch folder at the top left out.
fn extras(
    dir: &OwnedFd,
    prefix: &[u8],
    tracked: &BTreeSet<&[u8]>,
    parents: &BTreeSet<&[u8]>,
    work: &Path,
    out: &mut Vec<Vec<u8>>,
) -> Result<()> {
    let shown = work.join(OsStr::from_bytes(prefix));
    let names: Vec<CString> = Dir::read_from(dir)
        .and_then(|entries| {
            entries
                .map(|entry| entry.map(|e| e.file_name().to_owned()))
                .collect()
        })
        .map_err(|e| Error::io(&shown, e.into()))?;
    for name in names
        .iter()
        .map(|n| n.to_bytes())
        .filter(|n| *n != b"." && *n != b"..")
    {
        if prefix.is_empty() && (name == b".git" || name == SCRATCH.as_bytes()) {
            continue;
        }
        let mut rel = prefix.to_vec();
        if !rel.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(name);
        if tracked.contains(rel.as_slice()) {
            continue;
        }
        if parents.contains(rel.as_slice()) {
            match openat(dir, OsStr::from_bytes(name), DIR_FLAGS, Mode::empty()) {
                Ok(sub) => extras(&sub, &rel, tracked, parents, work, out)?,
                Err(_) => out.push(rel),
            }
        } else {
            out.push(rel);
        }
    }
    Ok(())
}

/// Deletes what is at the repository-relative path `name` under the folder `root` (the tree
/// at `work`): a folder with everything in it, anything else by unlinking its name. Each folder
/// on the way is opened without following a symlink, and one that is missing leaves nothing to
/// delete. A component Git never checks out (empty, `.` or `..`) is refused.
pub(super) fn remove(root: &OwnedFd, name: &[u8], work: &Path) -> Result<()> {
    let shown = work.join(OsStr::from_bytes(name));
    let fail = |e: Errno| Error::io(&shown, e.into());
    let mut parts = name.split(|b| *b == b'/');
    let last = parts.next_back().unwrap_or_default();
    let plain = |part: &[u8]| !matches!(part, b"" | b"." | b"..");
    if !plain(last) || !name.split(|b| *b == b'/').all(plain) {
        return Err(Error::msg(format!(
            "refused: {} is not a path in the tree",
            shown.display()
        )));
    }
    let mut opened: Option<OwnedFd> = None;
    for part in parts.map(OsStr::from_bytes) {
        let at = opened.as_ref().unwrap_or(root);
        match openat(at, part, DIR_FLAGS, Mode::empty()) {
            Ok(fd) => opened = Some(fd),
            Err(Errno::NOENT) => return Ok(()),
            Err(e) => {
                let part = CString::new(part.as_bytes()).map_err(|_| fail(e))?;
                return Err(refusal_c(at, &part, &shown, e));
            }
        }
    }
    let at = opened.as_ref().unwrap_or(root);
    let last = OsStr::from_bytes(last);
    let kind = match statat(at, last, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => FileType::from_raw_mode(st.st_mode),
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(fail(e)),
    };
    if kind.is_dir() {
        let dir = openat(at, last, DIR_FLAGS, Mode::empty()).map_err(fail)?;
        clear(&dir, &shown)?;
        unlinkat(at, last, AtFlags::REMOVEDIR).map_err(fail)
    } else {
        unlinkat(at, last, AtFlags::empty()).map_err(fail)
    }
}

/// A full object ID: 40 or 64 lowercase hex digits.
fn object_id(sha: &str) -> Result<()> {
    if matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(())
    } else {
        Err(Error::msg(format!("not a commit ID: {sha:?}")))
    }
}

/// Why the folder `dir` isn't the copy `create` made, if it isn't: its mode, the entries a bare
/// repository has, and none of those that would make Git read another repository's objects or
/// history through it.
fn inspect(dir: &OwnedFd) -> std::result::Result<(), String> {
    let stat = fstat(dir).map_err(|e| e.to_string())?;
    if Mode::from_raw_mode(stat.st_mode) != Mode::RWXU {
        return Err("its mode is not 0700".into());
    }
    for (name, folder) in [
        ("HEAD", false),
        ("config", false),
        ("objects", true),
        ("refs", true),
    ] {
        let kind = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
            .map(|st| FileType::from_raw_mode(st.st_mode));
        let fits = kind.is_ok_and(|t| if folder { t.is_dir() } else { t.is_file() });
        if !fits {
            let what = if folder { "a folder" } else { "a regular file" };
            return Err(format!("its {name} is not {what}"));
        }
    }
    absent(dir, "", &["commondir"])?;
    absent(dir, "info", &["grafts"])?;
    let objects = openat(dir, "objects", DIR_FLAGS, Mode::empty()).map_err(|e| e.to_string())?;
    absent(&objects, "info", &["alternates", "http-alternates"])
}

/// None of `names` is in `dir`'s subfolder `sub` (or in `dir` itself when `sub` is empty).
fn absent(dir: &OwnedFd, sub: &str, names: &[&str]) -> std::result::Result<(), String> {
    let opened;
    let at = if sub.is_empty() {
        dir
    } else {
        match openat(dir, sub, DIR_FLAGS, Mode::empty()) {
            Ok(fd) => {
                opened = fd;
                &opened
            }
            Err(Errno::NOENT) => return Ok(()),
            Err(_) => return Err(format!("its {sub} is not a folder")),
        }
    };
    for name in names {
        match statat(at, *name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => {}
            _ => {
                let shown = if sub.is_empty() {
                    (*name).to_string()
                } else {
                    format!("{sub}/{name}")
                };
                return Err(format!("it has {shown}"));
            }
        }
    }
    Ok(())
}

/// `<common>/leadhand`, opened without following a symlink; made (mode 0700) when `create` and
/// missing, else `None` when it (or `<common>` itself) is missing.
fn folder(common: &Path, create: bool) -> Result<Option<OwnedFd>> {
    let root = match rustix::fs::open(
        common,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(root) => root,
        Err(Errno::NOENT) if !create => return Ok(None),
        Err(e) => return Err(Error::io(common, e.into())),
    };
    let shown = common.join(FOLDER);
    match openat(&root, FOLDER, DIR_FLAGS, Mode::empty()) {
        Ok(fd) => return Ok(Some(fd)),
        Err(Errno::NOENT) if !create => return Ok(None),
        Err(Errno::NOENT) => {}
        Err(e) => return Err(refusal(&root, FOLDER, &shown, e)),
    }
    match mkdirat(&root, FOLDER, Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(Error::io(&shown, e.into())),
    }
    openat(&root, FOLDER, DIR_FLAGS, Mode::empty())
        .map(Some)
        .map_err(|e| refusal(&root, FOLDER, &shown, e))
}

/// Deletes the folder `name` in `parent` (at `shown`) and everything in it, through
/// descriptors, never following a symlink; nothing when it is missing.
fn discard(parent: &OwnedFd, name: &str, shown: &Path) -> Result<()> {
    let dir = match openat(parent, name, DIR_FLAGS, Mode::empty()) {
        Ok(dir) => dir,
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(refusal(parent, name, shown, e)),
    };
    clear(&dir, shown)?;
    unlinkat(parent, name, AtFlags::REMOVEDIR).map_err(|e| Error::io(shown, e.into()))
}

/// Deletes everything in the folder `dir` (at `shown`): a folder through a descriptor of its
/// own, anything else (a symlink included) by unlinking its name.
fn clear(dir: &OwnedFd, shown: &Path) -> Result<()> {
    let names: Vec<CString> = Dir::read_from(dir)
        .and_then(|entries| {
            entries
                .map(|entry| entry.map(|e| e.file_name().to_owned()))
                .collect()
        })
        .map_err(|e| Error::io(shown, e.into()))?;
    for name in names
        .iter()
        .filter(|n| n.to_bytes() != b"." && n.to_bytes() != b"..")
    {
        let at = shown.join(OsStr::from_bytes(name.to_bytes()));
        let fail = |e: Errno| Error::io(&at, e.into());
        let kind = statat(dir, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW).map_err(fail)?;
        if FileType::from_raw_mode(kind.st_mode).is_dir() {
            let sub = openat(dir, name.as_c_str(), DIR_FLAGS, Mode::empty())
                .map_err(|e| refusal_c(dir, name, &at, e))?;
            clear(&sub, &at)?;
            unlinkat(dir, name.as_c_str(), AtFlags::REMOVEDIR).map_err(fail)?;
        } else {
            unlinkat(dir, name.as_c_str(), AtFlags::empty()).map_err(fail)?;
        }
    }
    Ok(())
}

/// Why `name` in `dir` could not be opened as a folder: a symlink or something else in the way
/// is refused; any other error is itself.
fn refusal(dir: &OwnedFd, name: &str, shown: &Path, e: Errno) -> Error {
    match CString::new(name) {
        Ok(name) => refusal_c(dir, &name, shown, e),
        Err(_) => Error::io(shown, e.into()),
    }
}

fn refusal_c(dir: &OwnedFd, name: &CStr, shown: &Path, e: Errno) -> Error {
    if ![Errno::LOOP, Errno::NOTDIR].contains(&e) {
        return Error::io(shown, e.into());
    }
    let symlink = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
        .is_ok_and(|st| FileType::from_raw_mode(st.st_mode).is_symlink());
    let what = if symlink { "a symlink" } else { "not a folder" };
    Error::msg(format!(
        "refused: the path {} is {what}; leadhand never follows it",
        shown.display()
    ))
}

fn not_the_copy(path: &Path, why: &str) -> Error {
    Error::msg(format!(
        "refused: {} is not leadhand's copy of this run's commits ({why}); it is left as it is",
        path.display()
    ))
}

fn os(s: &str) -> &OsStr {
    OsStr::new(s)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    use super::*;
    use crate::git::fixture::Fixture;

    const RUN: &str = "0123456789ab";
    const OTHER_RUN: &str = "ba9876543210";

    /// A repository `repo` with one commit, its common folder and that commit, the base.
    struct World {
        f: Fixture,
        repo: PathBuf,
        common: PathBuf,
        base: String,
    }

    fn world() -> World {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let common = repo.join(".git");
        let base = f.git(&repo, &["rev-parse", "HEAD"]);
        World {
            f,
            repo,
            common,
            base,
        }
    }

    /// A card of three commits on the branch `card`, each adding a file; their IDs in order.
    fn card(f: &Fixture, repo: &Path) -> Vec<String> {
        f.git(repo, &["switch", "--quiet", "-c", "card"]);
        (1..=3)
            .map(|n| {
                let (file, text) = (format!("src/c{n}.txt"), format!("card {n}\n"));
                f.commit(repo, &[(&file, &text)], &format!("card {n}"))
            })
            .collect()
    }

    fn text(out: Vec<u8>) -> String {
        String::from_utf8(out).unwrap().trim_end().to_string()
    }

    /// Every file under `root`, by relative path, with its bytes (a folder as `None`); paths
    /// under `skip` and Git's lock files left out.
    fn listing(root: &Path, skip: Option<&Path>) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        let mut out = BTreeMap::new();
        let mut todo = vec![root.to_path_buf()];
        while let Some(dir) = todo.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if Some(path.as_path()) == skip || path.extension().is_some_and(|ext| ext == "lock")
                {
                    continue;
                }
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                let meta = std::fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    out.insert(rel, None);
                    todo.push(path);
                } else {
                    out.insert(rel, Some(std::fs::read(&path).unwrap()));
                }
            }
        }
        out
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// The loose object file of `id` in the common folder `common`.
    fn loose(common: &Path, id: &str) -> PathBuf {
        common.join("objects").join(&id[..2]).join(&id[2..])
    }

    #[test]
    fn a_card_of_three_commits_is_taken_whole_with_its_trees_and_files() {
        let w = world();
        let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
        assert!(copy.has(&w.base));
        let commits = card(&w.f, &w.repo);
        let tip = commits.last().unwrap();
        assert!(!copy.has(tip));
        copy.take(tip).unwrap();
        assert!(copy.has(tip));
        let range = format!("{}..{tip}", w.base);
        let listed = copy.git().run(&[os("rev-list"), os(&range)]).unwrap();
        let mut want = commits.clone();
        want.reverse();
        assert_eq!(text(listed), want.join("\n"));
        for c in &commits {
            assert!(copy.has(c), "{c}");
            let tree = text(
                copy.git()
                    .run(&[os("ls-tree"), os("-r"), os("--name-only"), os(c)])
                    .unwrap(),
            );
            assert_eq!(tree, w.f.git(&w.repo, &["ls-tree", "-r", "--name-only", c]));
            for file in tree.lines() {
                let spec = format!("{c}:{file}");
                let bytes = copy
                    .git()
                    .run(&[os("cat-file"), os("-p"), os(&spec)])
                    .unwrap();
                assert_eq!(bytes, std::fs::read(w.repo.join(file)).unwrap(), "{spec}");
            }
        }
    }

    #[test]
    fn the_base_on_origin_comes_without_its_parent() {
        let f = Fixture::new();
        let upstream = f.make_repo("upstream");
        f.commit(&upstream, &[("a.txt", "a\n")], "second");
        let repo = f.root().join("repo");
        f.git(
            f.root(),
            &[
                "clone",
                "--quiet",
                upstream.to_str().unwrap(),
                repo.to_str().unwrap(),
            ],
        );
        let base = f.git(&repo, &["rev-parse", "HEAD"]);
        let parent = f.git(&repo, &["rev-parse", "HEAD~1"]);
        assert_eq!(
            f.git(&repo, &["rev-parse", "refs/remotes/origin/main"]),
            base
        );
        let copy = Copy::create(&repo.join(".git"), RUN, &base).unwrap();
        assert!(copy.has(&base));
        assert!(!copy.has(&parent));
        assert!(!copy.git().ok(&[os("cat-file"), os("-e"), os(&parent)]));
    }

    #[test]
    fn a_base_two_commits_ahead_of_origin_comes_with_both() {
        let f = Fixture::new();
        let upstream = f.make_repo("upstream");
        let repo = f.root().join("repo");
        f.git(
            f.root(),
            &[
                "clone",
                "--quiet",
                upstream.to_str().unwrap(),
                repo.to_str().unwrap(),
            ],
        );
        let on_origin = f.git(&repo, &["rev-parse", "HEAD"]);
        let first = f.commit(&repo, &[("a.txt", "a\n")], "ahead 1");
        let base = f.commit(&repo, &[("b.txt", "b\n")], "ahead 2");
        let copy = Copy::create(&repo.join(".git"), RUN, &base).unwrap();
        assert!(copy.has(&base));
        assert!(copy.has(&first));
        assert!(!copy.git().ok(&[os("cat-file"), os("-e"), os(&on_origin)]));
    }

    #[test]
    fn taking_an_id_the_shared_store_does_not_have_fails_with_objects_changed() {
        let w = world();
        let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
        let unknown = "1234567890abcdef1234567890abcdef12345678";
        let e = copy.take(unknown).unwrap_err();
        assert_eq!(e.message, OBJECTS_CHANGED);
        assert!(!copy.has(unknown));
    }

    #[test]
    fn a_second_take_is_a_no_op_and_open_after_remove_fails() {
        let w = world();
        let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
        let tip = card(&w.f, &w.repo).pop().unwrap();
        copy.take(&tip).unwrap();
        let path = Copy::path(&w.common, RUN).unwrap();
        let before = listing(&path, None);
        copy.take(&tip).unwrap();
        assert_eq!(listing(&path, None), before);
        copy.remove().unwrap();
        assert!(std::fs::symlink_metadata(&path).is_err());
        let e = Copy::open(&w.common, RUN).unwrap_err();
        assert_eq!(e.message, format!("{COPY_MISSING}: {}", path.display()));
        assert_eq!(names(&w.common.join(FOLDER)), Vec::<String>::new());
    }

    #[test]
    fn a_missing_copy_and_a_commit_not_taken_whole_are_errors_of_their_kinds() {
        let w = world();
        let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
        let unknown = "1234567890abcdef1234567890abcdef12345678";
        let e = copy.take(unknown).unwrap_err();
        assert_eq!(e.kind.as_deref(), Some(&Kind::ObjectsChanged));
        // The missing copy's text keeps its path byte for byte, a path that isn't UTF-8 too.
        let common = w.common.join(OsStr::from_bytes(b"gone-\xff"));
        let path = Copy::path(&common, RUN).unwrap();
        let e = Copy::open(&common, RUN).unwrap_err();
        assert_eq!(e.message, format!("{COPY_MISSING}: {}", path.display()));
        let Some(Kind::CopyMissing(text)) = e.kind.as_deref() else {
            panic!("not CopyMissing: {e:?}");
        };
        let bytes = [COPY_MISSING.as_bytes(), b": ", path.as_os_str().as_bytes()].concat();
        assert_eq!(text.to_os().unwrap().as_bytes(), bytes);
    }

    #[test]
    fn nothing_under_common_outside_leadhand_changes() {
        let w = world();
        let tip = card(&w.f, &w.repo).pop().unwrap();
        let skip = w.common.join(FOLDER);
        let before = listing(&w.common, Some(&skip));
        let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
        copy.take(&tip).unwrap();
        assert!(copy.has(&tip));
        assert_eq!(listing(&w.common, Some(&skip)), before);
        copy.remove().unwrap();
        assert_eq!(listing(&w.common, Some(&skip)), before);
    }

    #[test]
    fn the_copy_is_a_0700_bare_repository_of_its_own() {
        let w = world();
        let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
        let path = Copy::path(&w.common, RUN).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o700);
        assert_eq!(
            text(
                copy.git()
                    .run(&[os("rev-parse"), os("--is-bare-repository")])
                    .unwrap()
            ),
            "true"
        );
        assert_eq!(
            text(copy.git().run(&[os("rev-parse"), os(BASE_REF)]).unwrap()),
            w.base
        );
        // No template: no hooks, no description.
        assert!(!path.join("hooks").exists());
        assert!(!path.join("description").exists());
        assert_eq!(names(&w.common.join(FOLDER)), [RUN]);
    }

    #[test]
    fn a_blob_whose_bytes_do_not_match_its_id_is_never_taken() {
        let w = world();
        let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
        let commits = card(&w.f, &w.repo);
        let tip = commits.last().unwrap();
        let first = w.f.git(&w.repo, &["rev-parse", "HEAD~2:src/c1.txt"]);
        let other = w.f.git(&w.repo, &["rev-parse", "HEAD:src/c3.txt"]);
        let file = loose(&w.common, &first);
        std::fs::remove_file(&file).unwrap();
        std::fs::copy(loose(&w.common, &other), &file).unwrap();
        let e = copy.take(tip).unwrap_err();
        assert_eq!(e.message, OBJECTS_CHANGED);
        assert!(!copy.has(tip));
        for c in &commits {
            assert!(!copy.has(c), "{c}");
        }
    }

    #[test]
    fn a_replacement_ref_in_the_shared_store_does_not_reach_the_copy() {
        let w = world();
        let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
        let tip = card(&w.f, &w.repo).pop().unwrap();
        let tree = format!("{}^{{tree}}", w.base);
        let fake = w.f.git(
            &w.repo,
            &["commit-tree", "-p", &w.base, "-m", "a replacement", &tree],
        );
        w.f.git(&w.repo, &["replace", &tip, &fake]);
        // Git that honours replacement refs reads the replacement in the shared store.
        assert_eq!(
            w.f.git(&w.repo, &["log", "-1", "--format=%s", &tip]),
            "a replacement"
        );
        copy.take(&tip).unwrap();
        let path = Copy::path(&w.common, RUN).unwrap();
        let dir = format!("--git-dir={}", path.display());
        assert_eq!(
            w.f.git(&path, &[&dir, "log", "-1", "--format=%s", &tip]),
            "card 3"
        );
        assert_eq!(w.f.git(&path, &[&dir, "for-each-ref", "refs/replace/"]), "");
    }

    // A worker who can write under the common Git directory can write the copy's `config`
    // (whole-branch review A2, I1). Inert: the planted URL is `.invalid`, so no transport could
    // reach it, and nothing in it runs a command; Git's trace2 events tell a transport refused
    // before it ran from one that ran and failed.
    #[test]
    fn a_planted_url_rewrite_in_the_copys_config_runs_no_other_transport() {
        let w = world();
        let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
        let tip = card(&w.f, &w.repo).pop().unwrap();
        let path = Copy::path(&w.common, RUN).unwrap();
        let dir = format!("--git-dir={}", path.display());
        w.f.git(
            &path,
            &[
                &dir,
                "config",
                "url.https://example.invalid/r.insteadOf",
                w.common.to_str().unwrap(),
            ],
        );
        let log = w.f.root().join("trace2.json");
        let mut vars = w.f.hermetic_env();
        vars.push((
            "GIT_TRACE2_EVENT".into(),
            Some(log.clone().into_os_string()),
        ));
        crate::git::runner::set_test_env(vars);
        let taken = copy.take(&tip);
        crate::git::runner::set_test_env(w.f.hermetic_env());
        assert!(
            matches!(&taken, Err(e) if e.message == OBJECTS_CHANGED),
            "{taken:?}"
        );
        assert!(!copy.has(&tip));
        let events = std::fs::read_to_string(&log).unwrap();
        let transports: Vec<&str> = events
            .lines()
            .filter(|l| l.contains(r#""event":"child_start""#) && l.contains("remote-https"))
            .collect();
        assert!(transports.is_empty(), "a transport ran: {transports:#?}");
        assert!(
            events.contains(r#""msg":"transport 'https' not allowed""#),
            "{events}"
        );
    }

    // The same, through Git's lazy fetch (the fix wave's re-review, I-1): a promisor remote
    // planted in the copy's `config` makes any read of an object the copy lacks start a fetch
    // from it, outside leadhand's own fetch. Inert as above: an `.invalid` https URL, nothing
    // that runs a command.
    #[test]
    fn a_planted_promisor_remote_in_the_copys_config_starts_no_lazy_fetch() {
        let w = world();
        let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
        let tip = card(&w.f, &w.repo).pop().unwrap();
        let path = Copy::path(&w.common, RUN).unwrap();
        let dir = format!("--git-dir={}", path.display());
        for (key, value) in [
            ("remote.p.url", "https://example.invalid/r"),
            ("remote.p.promisor", "true"),
            ("extensions.partialClone", "p"),
        ] {
            w.f.git(&path, &[&dir, "config", key, value]);
        }
        let log = w.f.root().join("trace2.json");
        let mut vars = w.f.hermetic_env();
        vars.push((
            "GIT_TRACE2_EVENT".into(),
            Some(log.clone().into_os_string()),
        ));
        crate::git::runner::set_test_env(vars);
        let held = copy.has(&tip);
        let taken = copy.take(&tip);
        crate::git::runner::set_test_env(w.f.hermetic_env());
        assert!(!held, "the copy held the card's tip before taking it");
        let events = std::fs::read_to_string(&log).unwrap();
        let started: Vec<&str> = events
            .lines()
            .filter(|l| l.contains(r#""event":"child_start""#))
            .filter(|l| l.contains("fetch.negotiationAlgorithm=noop") || l.contains("remote-https"))
            .collect();
        assert!(
            started.is_empty(),
            "a lazy fetch or a transport started: {started:#?}"
        );
        // The planted remote aside, the commit is taken from the shared store as ever.
        assert_eq!(taken, Ok(()));
        assert!(copy.has(&tip));
    }

    // The same for the diff leadhand writes from the copy (`fix.diff`, `cards::diff_text`): a
    // textconv driver the copy's `info/attributes` and `config` name would run when Git reads a
    // blob to diff it (the fix wave's round 3). Inert: the program named does not exist, so
    // nothing runs; trace2 tells whether Git tried to start it.
    #[test]
    fn a_planted_textconv_driver_in_the_copy_never_runs_for_its_diff() {
        const PROGRAM: &str = "leadhand-probe-no-such-program";
        let w = world();
        let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
        let tip = card(&w.f, &w.repo).pop().unwrap();
        copy.take(&tip).unwrap();
        let path = Copy::path(&w.common, RUN).unwrap();
        std::fs::create_dir_all(path.join("info")).unwrap();
        std::fs::write(path.join("info").join("attributes"), "* diff=probe\n").unwrap();
        let dir = format!("--git-dir={}", path.display());
        w.f.git(&path, &[&dir, "config", "diff.probe.textconv", PROGRAM]);
        let log = w.f.root().join("trace2.json");
        let mut vars = w.f.hermetic_env();
        vars.push((
            "GIT_TRACE2_EVENT".into(),
            Some(log.clone().into_os_string()),
        ));
        crate::git::runner::set_test_env(vars);
        let diff = crate::git::cards::diff_text(copy.git(), &w.base, &tip);
        crate::git::runner::set_test_env(w.f.hermetic_env());
        let events = std::fs::read_to_string(&log).unwrap();
        let started: Vec<&str> = events
            .lines()
            .filter(|l| l.contains(r#""event":"child_start""#) && l.contains(PROGRAM))
            .collect();
        assert!(
            started.is_empty(),
            "a textconv driver started: {started:#?}"
        );
        let diff = String::from_utf8(diff.unwrap()).unwrap();
        for n in 1..=3 {
            let line = format!("\n+card {n}");
            assert!(diff.contains(&line), "{line:?} is not in the diff:\n{diff}");
        }
    }

    #[test]
    fn alternates_in_the_shared_store_are_not_borrowed() {
        let f = Fixture::new();
        let source = f.make_repo("source");
        let repo = f.root().join("repo");
        f.git(
            f.root(),
            &[
                "clone",
                "--quiet",
                "--shared",
                source.to_str().unwrap(),
                repo.to_str().unwrap(),
            ],
        );
        let common = repo.join(".git");
        assert!(common.join("objects/info/alternates").is_file());
        let base = f.git(&repo, &["rev-parse", "HEAD"]);
        let copy = Copy::create(&common, RUN, &base).unwrap();
        let tip = card(&f, &repo).pop().unwrap();
        copy.take(&tip).unwrap();
        let path = Copy::path(&common, RUN).unwrap();
        assert!(!path.join("objects/info/alternates").exists());
        for (rel, bytes) in listing(&path.join("objects"), None) {
            if bytes.is_some() {
                let links = std::fs::metadata(path.join("objects").join(&rel))
                    .unwrap()
                    .nlink();
                assert_eq!(links, 1, "{}", rel.display());
            }
        }
        std::fs::remove_dir_all(source.join(".git/objects")).unwrap();
        std::fs::remove_dir_all(common.join("objects")).unwrap();
        let log = copy
            .git()
            .run(&[os("log"), os("--format=%s"), os(&tip)])
            .unwrap();
        assert_eq!(text(log), "card 3\ncard 2\ncard 1\ninitial");
        let readme = format!("{base}:README.md");
        let bytes = copy.git().run(&[os("cat-file"), os("-p"), os(&readme)]);
        assert_eq!(bytes.unwrap(), b"hello\n");
    }

    #[test]
    fn a_run_id_that_is_not_12_hex_digits_is_refused_never_joined() {
        let w = world();
        for id in [
            "",
            "0123456789a",
            "0123456789abc",
            "0123456789AB",
            "0123456789ag",
            "../012345678",
            "01234/6789ab",
        ] {
            assert!(Copy::path(&w.common, id).is_err(), "{id:?}");
            assert!(Copy::open(&w.common, id).is_err(), "{id:?}");
            assert!(Copy::create(&w.common, id, &w.base).is_err(), "{id:?}");
            assert!(Copy::remove_at(&w.common, id).is_err(), "{id:?}");
        }
        assert!(!w.common.join(FOLDER).exists());
        assert!(Copy::path(Path::new("relative/.git"), RUN).is_err());
    }

    #[test]
    fn open_refuses_what_create_did_not_make_and_never_repairs_it() {
        let w = world();
        let path = Copy::path(&w.common, RUN).unwrap();
        // An empty folder at the path, as `create` would make it.
        std::fs::create_dir_all(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let e = Copy::open(&w.common, RUN).unwrap_err();
        assert!(e.message.contains("is not leadhand's copy"), "{e}");
        assert_eq!(names(&path), Vec::<String>::new());
        assert!(Copy::create(&w.common, RUN, &w.base).is_err());
        std::fs::remove_dir(&path).unwrap();
        // The copy create made, with something planted that would make Git read elsewhere.
        Copy::create(&w.common, RUN, &w.base).unwrap();
        for planted in ["objects/info/alternates", "commondir", "info/grafts"] {
            let file = path.join(planted);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, format!("{}\n", w.common.join("objects").display())).unwrap();
            let e = Copy::open(&w.common, RUN).unwrap_err();
            assert!(
                e.message.contains("is not leadhand's copy"),
                "{planted}: {e}"
            );
            std::fs::remove_file(&file).unwrap();
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Copy::open(&w.common, RUN).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        Copy::open(&w.common, RUN).unwrap();
    }

    /// Every `Git` call on this thread gets the fixture's sealed variables and, when `objects`
    /// is given, `GIT_ALTERNATE_OBJECT_DIRECTORIES` naming it: as if leadhand had inherited the
    /// variable (the runner's thread-local overlay, so no other test sees it).
    fn inherit_alternates(f: &Fixture, objects: Option<&Path>) {
        let mut vars = f.hermetic_env();
        if let Some(objects) = objects {
            vars.push((
                "GIT_ALTERNATE_OBJECT_DIRECTORIES".into(),
                Some(objects.as_os_str().to_os_string()),
            ));
        }
        crate::git::runner::set_test_env(vars);
    }

    /// Whether Git reads the object `sha` in the repository `path` with no alternates variable.
    fn holds_itself(f: &Fixture, path: &Path, sha: &str) -> bool {
        inherit_alternates(f, None);
        Git::bare(path)
            .unwrap()
            .ok(&[os("cat-file"), os("-e"), os(sha)])
    }

    #[test]
    fn an_inherited_alternates_variable_lends_the_copy_nothing() {
        let w = world();
        let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
        // A second disposable repository, holding a commit the shared store lacks.
        let other = w.f.make_repo("other");
        let foreign =
            w.f.commit(&other, &[("o.txt", "only here\n")], "only in other");
        inherit_alternates(&w.f, Some(&other.join(".git").join("objects")));
        assert!(!copy.has(&foreign));
        let taken = copy.take(&foreign);
        assert!(
            matches!(&taken, Err(e) if e.message == OBJECTS_CHANGED),
            "{taken:?}"
        );
        assert!(!copy.has(&foreign));
        assert!(!copy.git().ok(&[os("cat-file"), os("-e"), os(&foreign)]));
        let path = Copy::path(&w.common, RUN).unwrap();
        assert!(!holds_itself(&w.f, &path, &foreign));
    }

    #[test]
    fn a_copy_made_under_an_inherited_alternates_variable_holds_its_base_itself() {
        let w = world();
        let mirror = w.f.root().join("mirror.git");
        w.f.git(
            w.f.root(),
            &[
                "clone",
                "--quiet",
                "--bare",
                "--no-local",
                w.repo.to_str().unwrap(),
                mirror.to_str().unwrap(),
            ],
        );
        inherit_alternates(&w.f, Some(&mirror.join("objects")));
        let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
        assert!(copy.has(&w.base));
        let path = Copy::path(&w.common, RUN).unwrap();
        assert!(
            holds_itself(&w.f, &path, &w.base),
            "the copy borrowed its base"
        );
        let files = listing(&path.join("objects"), None)
            .values()
            .filter(|bytes| bytes.is_some())
            .count();
        assert!(files > 0, "no object file in the copy");
    }

    #[test]
    fn take_refuses_a_copy_changed_since_it_was_opened() {
        let w = world();
        let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
        let tip = card(&w.f, &w.repo).pop().unwrap();
        let path = Copy::path(&w.common, RUN).unwrap();
        // Alternates naming the shared store would let the take borrow its objects.
        let alternates = path.join("objects/info/alternates");
        std::fs::create_dir_all(alternates.parent().unwrap()).unwrap();
        std::fs::write(
            &alternates,
            format!("{}\n", w.common.join("objects").display()),
        )
        .unwrap();
        let e = copy.take(&tip).unwrap_err();
        assert!(e.message.contains("is not leadhand's copy"), "{e}");
        assert!(!copy.has(&tip));
        std::fs::remove_file(&alternates).unwrap();
        // The copy's folder swapped for a symlink to another run's copy.
        let other = Copy::create(&w.common, OTHER_RUN, &w.base).unwrap();
        let aside = path.with_file_name("aside");
        std::fs::rename(&path, &aside).unwrap();
        std::os::unix::fs::symlink(Copy::path(&w.common, OTHER_RUN).unwrap(), &path).unwrap();
        let e = copy.take(&tip).unwrap_err();
        assert!(e.message.contains("is a symlink"), "{e}");
        assert!(!other.has(&tip));
    }

    #[test]
    fn a_symlinked_leadhand_or_run_folder_is_never_followed() {
        let w = world();
        // Another run's copy, elsewhere, behind a symlinked run folder.
        Copy::create(&w.common, OTHER_RUN, &w.base).unwrap();
        let other = Copy::path(&w.common, OTHER_RUN).unwrap();
        let path = Copy::path(&w.common, RUN).unwrap();
        std::os::unix::fs::symlink(&other, &path).unwrap();
        let before = listing(&other, None);
        for e in [
            Copy::open(&w.common, RUN).unwrap_err(),
            Copy::remove_at(&w.common, RUN).unwrap_err(),
            Copy::create(&w.common, RUN, &w.base).unwrap_err(),
        ] {
            assert!(e.message.starts_with("refused: "), "{e}");
        }
        assert_eq!(listing(&other, None), before);
        std::fs::remove_file(&path).unwrap();
        // The whole leadhand folder behind a symlink.
        let elsewhere = w.f.root().join("elsewhere");
        std::fs::rename(w.common.join(FOLDER), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, w.common.join(FOLDER)).unwrap();
        let moved = elsewhere.join(OTHER_RUN);
        let before = listing(&moved, None);
        for e in [
            Copy::open(&w.common, OTHER_RUN).unwrap_err(),
            Copy::remove_at(&w.common, OTHER_RUN).unwrap_err(),
            Copy::create(&w.common, RUN, &w.base).unwrap_err(),
        ] {
            assert!(e.message.contains("is a symlink"), "{e}");
        }
        assert_eq!(listing(&moved, None), before);
    }

    #[test]
    fn an_interrupted_create_or_removal_is_finished_by_the_next_one() {
        let w = world();
        let parent = w.common.join(FOLDER);
        let building = parent.join(format!("{RUN}{CREATING}"));
        std::fs::create_dir_all(building.join("objects/pack")).unwrap();
        std::fs::write(building.join("objects/pack/partial"), "half a pack").unwrap();
        let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
        assert!(copy.has(&w.base));
        assert_eq!(names(&parent), [RUN]);
        // A removal interrupted once the copy left its path.
        let path = Copy::path(&w.common, RUN).unwrap();
        std::fs::rename(&path, parent.join(format!("{RUN}{REMOVING}"))).unwrap();
        assert!(Copy::find(&w.common, RUN).unwrap().is_none());
        Copy::remove_at(&w.common, RUN).unwrap();
        assert_eq!(names(&parent), Vec::<String>::new());
        // With nothing there at all, a removal does nothing.
        Copy::remove_at(&w.common, RUN).unwrap();
        std::fs::remove_dir(&parent).unwrap();
        Copy::remove_at(&w.common, RUN).unwrap();
        assert!(!parent.exists());
        // Nor when the repository's Git folder itself is gone.
        let gone = w.f.root().join("gone").join(".git");
        Copy::remove_at(&gone, RUN).unwrap();
        let e = Copy::open(&gone, RUN).unwrap_err();
        assert!(e.message.starts_with(COPY_MISSING), "{e}");
        assert!(!gone.exists());
    }

    /// `repo` checked out at a commit on the base holding a text file, an executable script, a
    /// symlink to the text file, a `.gitignore` for `*.log` and, unless empty, `attributes` as
    /// its `.gitattributes`; the copy made with that commit as its base, and the repository's
    /// tree.
    struct Checkout {
        w: World,
        sha: String,
        copy: Copy,
        tree: Tree,
    }

    fn checkout(attributes: &str) -> Checkout {
        let w = world();
        let mut files = vec![
            ("src/a.txt", "one\ntwo\n"),
            ("run.sh", "#!/bin/sh\n"),
            (".gitignore", "*.log\n"),
        ];
        if !attributes.is_empty() {
            files.push((".gitattributes", attributes));
        }
        w.f.write(&w.repo, &files);
        chmod(&w.repo.join("run.sh"), 0o755);
        std::os::unix::fs::symlink("src/a.txt", w.repo.join("link")).unwrap();
        w.f.git(&w.repo, &["add", "--all"]);
        w.f.git(&w.repo, &["commit", "--quiet", "-m", "files"]);
        let sha = w.f.git(&w.repo, &["rev-parse", "HEAD"]);
        let copy = Copy::create(&w.common, RUN, &sha).unwrap();
        let tree = Tree {
            work: w.repo.clone(),
            git_dir: w.common.clone(),
            common: w.common.clone(),
        };
        Checkout { w, sha, copy, tree }
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    impl Checkout {
        fn differences(&self, pristine: bool) -> Vec<String> {
            self.copy
                .differences(&self.sha, &self.tree, pristine)
                .unwrap()
                .iter()
                .map(|p| p.lossy().into_owned())
                .collect()
        }
    }

    #[test]
    fn an_untouched_checkout_has_no_differences() {
        let c = checkout("");
        assert_eq!(c.differences(false), Vec::<String>::new());
        assert_eq!(c.differences(true), Vec::<String>::new());
    }

    #[test]
    fn one_changed_byte_is_listed_and_neither_the_tree_nor_the_copy_changes() {
        let c = checkout("");
        let path = Copy::path(&c.w.common, RUN).unwrap();
        let copy_before = listing(&path, None);
        std::fs::write(c.w.repo.join("src/a.txt"), "one\ntwO\n").unwrap();
        let tree_before = listing(&c.w.repo, Some(&c.w.common));
        assert_eq!(c.differences(false), ["src/a.txt"]);
        assert_eq!(listing(&c.w.repo, Some(&c.w.common)), tree_before);
        assert_eq!(listing(&path, None), copy_before);
    }

    #[test]
    fn a_flipped_executable_bit_is_listed() {
        let c = checkout("");
        chmod(&c.w.repo.join("run.sh"), 0o644);
        chmod(&c.w.repo.join("src/a.txt"), 0o755);
        assert_eq!(c.differences(false), ["run.sh", "src/a.txt"]);
    }

    #[test]
    fn a_file_replaced_by_a_symlink_to_itself_is_listed() {
        let c = checkout("");
        let file = c.w.repo.join("src/a.txt");
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink("a.txt", &file).unwrap();
        assert_eq!(c.differences(false), ["src/a.txt"]);
    }

    #[test]
    fn a_symlink_is_compared_by_its_target_and_never_followed() {
        let c = checkout("");
        let link = c.w.repo.join("link");
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("run.sh", &link).unwrap();
        assert_eq!(c.differences(false), ["link"]);
        // A regular file with the target's bytes is not the symlink either.
        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, "src/a.txt").unwrap();
        assert_eq!(c.differences(false), ["link"]);
    }

    #[test]
    fn a_deleted_file_is_listed() {
        let c = checkout("");
        std::fs::remove_file(c.w.repo.join("run.sh")).unwrap();
        assert_eq!(c.differences(false), ["run.sh"]);
    }

    #[test]
    fn a_crlf_file_that_cleans_back_to_its_blob_is_listed() {
        let c = checkout("* text eol=lf\n");
        std::fs::write(c.w.repo.join("src/a.txt"), "one\r\ntwo\r\n").unwrap();
        c.w.f.git(&c.w.repo, &["add", "src/a.txt"]);
        // Git reads the file as its blob: nothing to commit.
        assert_eq!(c.w.f.git(&c.w.repo, &["status", "--porcelain"]), "");
        assert_eq!(c.differences(false), ["src/a.txt"]);
    }

    /// A file the commit holds as a Git LFS pointer: the pointer, or the object it names (its
    /// content fetched, as `git lfs pull` leaves it), is its checkout; other bytes are not,
    /// though they be the same size.
    #[test]
    fn an_lfs_pointer_is_matched_by_the_object_it_names_alone() {
        let w = world();
        let content = "large binary content\n";
        let oid: String = <sha2::Sha256 as sha2::Digest>::digest(content.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n",
            content.len()
        );
        let sha = w.f.commit(&w.repo, &[("big.bin", pointer.as_str())], "lfs");
        let copy = Copy::create(&w.common, RUN, &sha).unwrap();
        let tree = Tree {
            work: w.repo.clone(),
            git_dir: w.common.clone(),
            common: w.common.clone(),
        };
        let differences = |bytes: &str| {
            std::fs::write(w.repo.join("big.bin"), bytes).unwrap();
            copy.differences(&sha, &tree, false)
                .unwrap()
                .iter()
                .map(|p| p.lossy().into_owned())
                .collect::<Vec<String>>()
        };
        assert_eq!(differences(&pointer), Vec::<String>::new());
        assert_eq!(differences(content), Vec::<String>::new());
        assert_eq!(differences("large binary CONTENT\n"), ["big.bin"]);
        assert_eq!(differences("large binary content\n\n"), ["big.bin"]);
        assert_eq!(differences(""), ["big.bin"]);
    }

    #[test]
    fn pristine_lists_untracked_and_ignored_files_and_never_the_scratch_folder() {
        let c = checkout("");
        c.w.f.write(
            &c.w.repo,
            &[
                ("new.txt", "untracked\n"),
                ("build.log", "ignored\n"),
                ("notes/todo.txt", "an untracked folder\n"),
                ("src/extra.txt", "beside a tracked file\n"),
                (".leadhand/card-1/brief.md", "leadhand's scratch\n"),
            ],
        );
        assert_eq!(c.differences(false), Vec::<String>::new());
        assert_eq!(
            c.differences(true),
            ["build.log", "new.txt", "notes", "src/extra.txt"]
        );
    }

    #[test]
    fn a_commit_the_copy_does_not_hold_is_refused() {
        let c = checkout("");
        let later = c.w.f.commit(&c.w.repo, &[("b.txt", "b\n")], "later");
        let e = c.copy.differences(&later, &c.tree, false).unwrap_err();
        assert!(e.message.contains(&later), "{e}");
        assert!(!c.copy.has(&later));
    }

    /// The copy's pins (design E3, D13): `fetch.bundleURI` and `core.alternateRefsCommand` off
    /// in the `config` `create` writes, and again as command-line settings on every Git call in
    /// the copy, so a `config` a worker changed can't turn them back on. Each test plants the
    /// setting in the copy's `config`, as such a worker would, and reads Git's trace2 events.
    mod copy_pins {
        use super::*;

        /// The trace2 event log of every `Git` call `act` makes on this thread.
        fn traced<T>(w: &World, act: impl FnOnce() -> T) -> (T, Vec<serde_json::Value>) {
            let log = w.f.root().join("trace2.json");
            let mut vars = w.f.hermetic_env();
            vars.push((
                "GIT_TRACE2_EVENT".into(),
                Some(log.clone().into_os_string()),
            ));
            crate::git::runner::set_test_env(vars);
            let out = act();
            crate::git::runner::set_test_env(w.f.hermetic_env());
            let events = std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            (out, events)
        }

        #[test]
        fn the_copy_is_made_with_both_pins_off() {
            let w = world();
            Copy::create(&w.common, RUN, &w.base).unwrap();
            let config = Copy::path(&w.common, RUN).unwrap().join("config");
            let file = format!("--file={}", config.display());
            for key in ["fetch.bundleURI", "core.alternateRefsCommand"] {
                // `--get` fails for a key that isn't there; it is, and empty.
                assert_eq!(
                    w.f.git(&w.repo, &["config", &file, "--get", key]),
                    "",
                    "{key}"
                );
            }
        }

        // Inert: the bundle is a local file of a fixture repository's one commit; trace2
        // shows whether Git unbundled it (a child started inside the `fetch-bundle-uri`
        // region), and the copy whether that commit reached it.
        #[test]
        fn test_bundle_uri_in_the_copy_config_is_not_used() {
            let w = world();
            let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
            let tip = card(&w.f, &w.repo).pop().unwrap();
            let other = w.f.make_repo("other");
            let foreign =
                w.f.commit(&other, &[("o.txt", "only here\n")], "only in other");
            let bundle = w.f.root().join("other.bundle");
            w.f.git(
                &other,
                &["bundle", "create", bundle.to_str().unwrap(), "HEAD"],
            );
            let path = Copy::path(&w.common, RUN).unwrap();
            let dir = format!("--git-dir={}", path.display());
            w.f.git(
                &path,
                &[&dir, "config", "fetch.bundleURI", bundle.to_str().unwrap()],
            );
            let (taken, events) = traced(&w, || copy.take(&tip));
            let mut inside = false;
            let mut unbundled = Vec::new();
            for e in &events {
                match (e["event"].as_str(), e["label"].as_str()) {
                    (Some("region_enter"), Some("fetch-bundle-uri")) => inside = true,
                    (Some("region_leave"), Some("fetch-bundle-uri")) => inside = false,
                    (Some("child_start"), _) if inside => unbundled.push(e["argv"].clone()),
                    _ => {}
                }
            }
            assert!(unbundled.is_empty(), "the bundle was used: {unbundled:#?}");
            assert!(!copy.git().ok(&[os("cat-file"), os("-e"), os(&foreign)]));
            // The planted setting aside, the commit is taken from the shared store as ever.
            assert_eq!(taken, Ok(()));
            assert!(copy.has(&tip));
        }

        // Inert: the planted command names a program that does not exist, and trace2 shows
        // whether Git tried to start it. Git runs the command only for a repository with
        // alternates, which `open` refuses; they are planted after it looked, as a worker
        // racing it would, and the copy's fetch run directly.
        #[test]
        fn test_alternate_refs_command_is_not_run() {
            const PROGRAM: &str = "leadhand-probe-no-such-program";
            let w = world();
            let copy = Copy::create(&w.common, RUN, &w.base).unwrap();
            let tip = card(&w.f, &w.repo).pop().unwrap();
            let other = w.f.make_repo("other");
            let path = Copy::path(&w.common, RUN).unwrap();
            let dir = format!("--git-dir={}", path.display());
            w.f.git(
                &path,
                &[&dir, "config", "core.alternateRefsCommand", PROGRAM],
            );
            std::fs::create_dir_all(path.join("objects/info")).unwrap();
            std::fs::write(
                path.join("objects/info/alternates"),
                format!("{}\n", other.join(".git/objects").display()),
            )
            .unwrap();
            let to = format!("{TAKEN}{tip}");
            let (fetched, events) = traced(&w, || fetch(copy.git(), &w.common, &tip, &to, &[]));
            let started: Vec<&serde_json::Value> = events
                .iter()
                .filter(|e| e["event"] == "child_start")
                .filter(|e| e["argv"][0] == PROGRAM)
                .collect();
            assert!(
                started.is_empty(),
                "the planted command started: {started:#?}"
            );
            assert_eq!(fetched, Ok(()));
        }
    }
}
