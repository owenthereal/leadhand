//! The trusted locations of a guarded launch (spec 1.1; design B, D10, D24): the one list the
//! session's settings (`settings::compose`), the hook and the launch probe all read, so the
//! three never drift apart.
//!
//! **What the session may write** (`Trusted::writable`): the run's workspace and the evidence
//! base worktree's contents (D24), nothing else. The settings add the launch's own sandbox
//! folder (`granted`, `quiesce::coverage::SandboxFolders`), which no worker is told of.
//!
//! **What it may not** (`Trusted::deny_write`), each by its real path and kind: the docs
//! folder (and with it every run folder); `<repo>`'s entries but `.worktrees/`, and
//! `.worktrees/`'s entries but the two grants; the whole common Git folder, and again by name
//! its entries, Git's own named ones whether or not they exist, every worktree's admin folder
//! (the workspace's own included) and the workspace admin folder's selection files; the
//! workspace's and the base worktree's `.git` entries; the plugin folder, the CLI's folder
//! (where it is named and where the binary is), and the operator's configuration folders
//! (leadhand's, Claude Code's and Codex's). `<repo>` and `.worktrees/` themselves are neither
//! granted nor denied: no grant holds them, so the sandbox's default refuses a new entry
//! there, and a recursive denial of either would deny the grants inside them too. A protected
//! path that doesn't exist yet is covered by its parent's denial, which refuses a new entry
//! there; one inside a grant (the base worktree's `.git` before the evidence gate adds it) has
//! no such parent, so it is also listed apart (`Trusted::absent_in_grant`), for the launch
//! probe to try by its effect.
//!
//! **What the session may not read** (`Trusted::deny_read`): the run's `guard/` folder, and
//! Claude Code's records: its `projects/` and `debug/` folders, and this project's folder in
//! its temporary folders.
//!
//! **What refuses the launch.** Every path is taken by its real path. One that holds a control
//! character, a glob character or a backslash, or isn't UTF-8, refuses the launch naming it:
//! the settings could not name it as itself. So does a layout whose effect the sandbox can't
//! be relied on for:
//! - a denial that is a grant or holds one, which would take the grant away;
//! - a denial inside a folder the session can write (a grant, or one Claude Code's sandbox
//!   grants by default) that isn't that folder's own entry or inside a denied one: renaming the
//!   folder between them would move it out of its denial;
//! - `<repo>`, or a folder a grant sits in, inside a folder the session can write, whose new
//!   entries only the absence of a grant protects;
//! - a symlink where a grant is, at the workspace's `.git`, or among the listed entries
//!   pointing at a grant, into one or above one;
//! - the run folder outside every denial or inside a grant;
//! - the launch's sandbox folders inside or around a denial, or inside a folder the session
//!   can write.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use crate::engine::cards::Run;
use crate::error::{Error, Result};
use crate::paths::{py_parent, resolves_in_place};
use crate::pytext::real_path;

use DeniedKind::{File, Folder};

/// Git's own entries in the common folder, denied by name whether or not they exist, each with
/// the kind it is or would be made as (spec 1.8). Absent, each is covered by the common
/// folder's denial, which refuses a new entry there.
const COMMON_NAMED: [(&str, DeniedKind); 13] = [
    ("objects", Folder),
    ("refs", Folder),
    ("logs", Folder),
    ("worktrees", Folder),
    ("config", File),
    ("hooks", Folder),
    ("info", Folder),
    ("modules", Folder),
    ("shallow", File),
    ("commondir", File),
    ("HEAD", File),
    ("index", File),
    ("leadhand", Folder),
];

/// The workspace admin folder's files that select what the workspace is (F6's selection
/// entry).
const ADMIN_NAMED: [&str; 4] = ["HEAD", "commondir", "gitdir", "index"];

/// The longest project folder name Claude Code makes from a working folder's path as it is;
/// a longer one it shortens in a way not established, so its records there can't be named.
const PROJECT_NAME_MAX: usize = 200;

/// A variable of an environment, by name: `SessionEnv::get` or `SessionEnv::launcher`.
type Var<'e> = &'e dyn Fn(&str) -> Option<OsString>;

/// What a denied path is, or would be made as when it doesn't exist yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeniedKind {
    Folder,
    File,
}

/// One protected path: the settings' `denyWrite` entry and the launch probe's target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Denied {
    pub path: PathBuf,
    pub kind: DeniedKind,
}

/// The environment the session's `claude` starts with: the launcher's own, with the
/// operator's carried `env` set over it (spec 1.2).
#[derive(Clone, Debug, Default)]
pub struct SessionEnv {
    launcher: BTreeMap<OsString, OsString>,
    carried: BTreeMap<OsString, OsString>,
}

impl SessionEnv {
    pub fn new(
        launcher: impl IntoIterator<Item = (OsString, OsString)>,
        carried: &[(OsString, OsString)],
    ) -> SessionEnv {
        SessionEnv {
            launcher: launcher.into_iter().collect(),
            carried: carried.iter().cloned().collect(),
        }
    }

    /// A variable as `claude` gets it.
    pub fn get(&self, name: &str) -> Option<&OsStr> {
        let name = OsStr::new(name);
        self.carried
            .get(name)
            .or_else(|| self.launcher.get(name))
            .map(OsString::as_os_str)
    }

    /// A variable as the launcher has it.
    pub fn launcher(&self, name: &str) -> Option<&OsStr> {
        self.launcher.get(OsStr::new(name)).map(OsString::as_os_str)
    }
}

/// Where this machine keeps what Claude Code's sandbox lets every command write: the system's
/// temporary folder, and the user ID that names Claude Code's own folder in it.
#[derive(Clone, Debug)]
pub(crate) struct Host {
    pub tmp: PathBuf,
    pub uid: u32,
}

/// What `Trusted` is built from: the run's paths as recorded, the tools, and the launch whose
/// sandbox folders it places (`None` where the platform has no such folders).
#[derive(Clone, Debug)]
pub(crate) struct Layout {
    pub run_dir: PathBuf,
    /// The docs folder the configuration names, and the one that holds the run folder.
    pub docs_dirs: Vec<PathBuf>,
    pub repo: PathBuf,
    pub common: PathBuf,
    /// The workspace's admin folder.
    pub admin: PathBuf,
    pub workspace: PathBuf,
    pub base_worktree: PathBuf,
    pub cli: PathBuf,
    pub plugin_dir: PathBuf,
    /// The run's ID and the launch's nonce.
    pub sandbox: Option<(String, String)>,
}

/// The trusted list of one guarded launch, every path real.
#[derive(Clone, Debug)]
pub struct Trusted {
    pub docs_dir: PathBuf,
    pub repo: PathBuf,
    pub common: PathBuf,
    pub workspace: PathBuf,
    /// Every grant: the workspace, then the evidence base worktree (D24).
    pub writable: Vec<PathBuf>,
    /// The CLI as it is named: the one value the settings' exclusion and hook and the first
    /// message all hold.
    pub cli: PathBuf,
    pub plugin_dir: PathBuf,
    pub config_dirs: Vec<PathBuf>,
    pub run_dir: PathBuf,
    pub admin: PathBuf,
    pub base_worktree: PathBuf,
    /// The launch's sandbox folders' root, `<state>/leadhand/sandbox/<run id>/<nonce>`, not
    /// made yet; `None` where the platform has no such folders.
    pub sandbox_root: Option<PathBuf>,
    /// Folders Claude Code's sandbox lets every command write by default.
    ambient: Vec<PathBuf>,
    home: PathBuf,
    denied: Vec<Denied>,
    absent_in_grant: Vec<PathBuf>,
    deny_read: Vec<PathBuf>,
}

impl Trusted {
    /// The trusted list for a guarded launch of `run`, whose supervisor runs `cli` and loads
    /// the plugin in `plugin_dir`, in the environment `env`; `launch` is the launch's nonce
    /// where the platform gives it sandbox folders.
    pub fn for_run(
        run: &Run,
        cli: &Path,
        plugin_dir: &Path,
        env: &SessionEnv,
        launch: Option<&str>,
    ) -> Result<Trusted> {
        let tree = crate::git::Tree::from_meta(&run.meta, &run.ws)?;
        let sandbox = match launch {
            None => None,
            Some(nonce) => {
                let id = run
                    .run_id
                    .as_deref()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| Error::msg("run.json: no run_id"))?;
                Some((id.to_string(), nonce.to_string()))
            }
        };
        let l = Layout {
            run_dir: run.root.clone(),
            docs_dirs: vec![
                crate::config::docs_dir_for(&run.config, &run.repo),
                py_parent(&py_parent(&run.root)),
            ],
            repo: run.repo.clone(),
            common: tree.common,
            admin: tree.git_dir,
            workspace: run.ws.clone(),
            base_worktree: crate::engine::gates::base_worktree_path(run),
            cli: cli.to_path_buf(),
            plugin_dir: plugin_dir.to_path_buf(),
            sandbox,
        };
        Trusted::from_layout(&l, env, &Host::this(env))
    }

    /// The trusted list of the layout `l`, in the environment `env` on the machine `host`.
    pub(crate) fn from_layout(l: &Layout, env: &SessionEnv, host: &Host) -> Result<Trusted> {
        let session = |name: &str| env.get(name).map(OsStr::to_os_string);
        let launcher = |name: &str| env.launcher(name).map(OsStr::to_os_string);
        let home = home_in(&session)?;
        // The configuration the launcher reads, and the one the session's commands read.
        let mut config_dirs = Vec::new();
        for get in [&launcher as Var, &session] {
            for dir in config_dirs_in(get, &home_in(get)?)? {
                push_new(&mut config_dirs, real(&dir));
            }
        }
        if let Some(name) = session("CLAUDE_CODE_PROJECT_DIR_NAME").filter(|v| !v.is_empty()) {
            return Err(Error::msg(format!(
                "CLAUDE_CODE_PROJECT_DIR_NAME is set ({}): where Claude Code then keeps this \
                 session's records is not established, so the session's commands could not be \
                 kept from reading them",
                shown(Path::new(&name))
            )));
        }
        let claude_dir = real(&claude_dir_in(&session, &home)?);
        // Claude Code's temporary folders: `claude-<uid>` in the system's, and in the one
        // `CLAUDE_CODE_TMPDIR` names.
        let own = format!("claude-{}", host.uid);
        let mut claude_tmp = vec![real(&host.tmp.join(&own))];
        if let Some(moved) = path_var(&session, "CLAUDE_CODE_TMPDIR")? {
            push_new(&mut claude_tmp, real(&moved.join(&own)));
        }
        let common = real(&l.common);
        // What Claude Code's sandbox lets every command write with no grant of leadhand's:
        // its temporary folders, `/tmp/claude`, `~/.npm/_logs`, and, from a linked worktree,
        // the main repository's Git folder. Also `debug/` in its configuration folder, left
        // out here: that folder is denied in full, so a grant or the sandbox folders inside it
        // are refused already.
        let mut ambient = claude_tmp.clone();
        for p in [
            host.tmp.join("claude"),
            PathBuf::from("/tmp/claude"),
            home.join(".npm/_logs"),
            common.clone(),
        ] {
            push_new(&mut ambient, real(&p));
        }

        let workspace = real(&l.workspace);
        let repo = real(&l.repo);
        let admin = real(&l.admin);
        let run_dir = real(&l.run_dir);
        let plugin_dir = real(&l.plugin_dir);
        // A link where the boundary is drawn would move it.
        let dot_git = l.workspace.join(".git");
        if std::fs::symlink_metadata(&dot_git).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(Error::msg(format!(
                "{} is a symlink: the workspace's Git entry is protected only as itself",
                shown(&dot_git)
            )));
        }
        let base = &l.base_worktree;
        match std::fs::symlink_metadata(base) {
            Ok(m) if m.file_type().is_dir() => {}
            Ok(_) => {
                return Err(Error::msg(format!(
                    "{} is not a folder (a symlink, say): the evidence base worktree is granted \
                     only as a folder of its own",
                    shown(base)
                )));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io(base, e)),
        }
        if !resolves_in_place(&l.repo, base) {
            return Err(Error::msg(format!(
                "{} lies behind a symlink: the evidence base worktree is granted only in place",
                shown(base)
            )));
        }
        let base = real(base);
        let writable = vec![workspace.clone(), base.clone()];

        let mut denied = Denials::default();
        for docs in &l.docs_dirs {
            denied.named(real(docs), Folder);
        }
        let worktrees = repo.join(".worktrees");
        for entry in entries(&repo)? {
            if entry != worktrees {
                denied.entry(entry);
            }
        }
        if worktrees.is_dir() {
            for entry in entries(&worktrees)? {
                if !writable.contains(&entry) {
                    denied.entry(entry);
                }
            }
        }
        denied.named(common.clone(), Folder);
        for entry in entries(&common)? {
            denied.entry(entry);
        }
        for (name, kind) in COMMON_NAMED {
            denied.named(common.join(name), kind);
        }
        let admins = common.join("worktrees");
        if admins.is_dir() {
            for entry in entries(&admins)? {
                denied.entry(entry);
            }
        }
        denied.named(admin.clone(), Folder);
        for name in ADMIN_NAMED {
            denied.named(admin.join(name), File);
        }
        denied.named(workspace.join(".git"), File);
        denied.named(base.join(".git"), File);
        denied.named(plugin_dir.clone(), Folder);
        // The CLI's folder, where it is named and where the binary is.
        denied.named(real(&py_parent(&l.cli)), Folder);
        denied.named(py_parent(&real(&l.cli)), Folder);
        for dir in &config_dirs {
            denied.named(dir.clone(), Folder);
        }
        for link in &denied.links {
            let target = outside_writable(link, writable.iter())?;
            for g in &writable {
                if !holds_grant(&target, g)? {
                    continue;
                }
                return Err(Error::msg(format!(
                    "{} is a symlink to {}, which holds {}, a folder the run's workers must \
                     write: its denial could deny that too",
                    shown(link),
                    shown(&target),
                    shown(g)
                )));
            }
        }

        let sandbox_root = match &l.sandbox {
            None => None,
            Some((run_id, nonce)) => {
                for part in [run_id, nonce] {
                    if part.is_empty()
                        || !part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    {
                        return Err(Error::msg(format!(
                            "{part:?} can't name a folder of the launch's sandbox folders"
                        )));
                    }
                }
                let state = match path_var(&launcher, "XDG_STATE_HOME") {
                    Ok(Some(state)) => state,
                    // A relative one is ignored, as the XDG specification says.
                    Ok(None) | Err(_) => home_in(&launcher)?.join(".local/state"),
                };
                Some(real(
                    &state.join("leadhand/sandbox").join(run_id).join(nonce),
                ))
            }
        };

        // Inside a grant, one not shown to exist is a target no parent covers.
        let absent_in_grant = denied
            .list
            .iter()
            .filter(|d| writable.iter().any(|g| d.path.starts_with(g)))
            .filter(|d| std::fs::symlink_metadata(&d.path).is_err())
            .map(|d| d.path.clone())
            .collect();

        let project = project_name(&workspace)?;
        let mut deny_read = vec![
            run_dir.join("guard"),
            claude_dir.join("projects"),
            claude_dir.join("debug"),
        ];
        deny_read.extend(claude_tmp.iter().map(|tmp| tmp.join(&project)));

        let t = Trusted {
            docs_dir: real(&l.docs_dirs[0]),
            repo,
            common,
            workspace,
            writable,
            cli: l.cli.clone(),
            plugin_dir,
            config_dirs,
            run_dir,
            admin,
            base_worktree: base,
            sandbox_root,
            ambient,
            home,
            denied: denied.list,
            absent_in_grant,
            deny_read,
        };
        t.check()?;
        Ok(t)
    }

    /// Refuses a list the settings can't state, or whose effect the sandbox can't be relied
    /// on for (the module's "What refuses the launch").
    fn check(&self) -> Result<()> {
        for p in self
            .denied
            .iter()
            .map(|d| &d.path)
            .chain(&self.writable)
            .chain(&self.sandbox_root)
            .chain(&self.deny_read)
        {
            nameable(p)?;
        }
        let writes: Vec<&PathBuf> = self.writable.iter().chain(&self.ambient).collect();
        for d in &self.denied {
            if let Some(g) = self.writable.iter().find(|g| g.starts_with(&d.path)) {
                return Err(Error::msg(format!(
                    "{} is protected and holds {}, which the run's workers must write: its \
                     denial would deny that too",
                    shown(&d.path),
                    shown(g)
                )));
            }
        }
        for d in &self.denied {
            for w in &writes {
                let Ok(rel) = d.path.strip_prefix(w) else {
                    continue;
                };
                let Some(first) = rel.components().next() else {
                    continue;
                };
                let top = w.join(first);
                if top != d.path && !self.covers(&top) {
                    return Err(Error::msg(format!(
                        "{} is protected but lies inside {}, which the session can write: \
                         moving {} would take it out of its denial",
                        shown(&d.path),
                        shown(w),
                        shown(&top)
                    )));
                }
            }
        }
        let parents = [
            Some(self.repo.as_path()),
            self.workspace.parent(),
            self.base_worktree.parent(),
        ];
        for x in parents.into_iter().flatten() {
            if let Some(w) = writes.iter().find(|w| x.starts_with(w)) {
                return Err(Error::msg(format!(
                    "{} lies inside {}, which the session can write, so nothing would keep a \
                     worker from making entries in it",
                    shown(x),
                    shown(w)
                )));
            }
        }
        if !self.covers(&self.run_dir) {
            return Err(Error::msg(format!(
                "the run folder {} lies outside every protected folder",
                shown(&self.run_dir)
            )));
        }
        if let Some(g) = self.writable.iter().find(|g| self.run_dir.starts_with(g)) {
            return Err(Error::msg(format!(
                "the run folder {} lies inside {}, which the run's workers write",
                shown(&self.run_dir),
                shown(g)
            )));
        }
        if let Some(root) = &self.sandbox_root {
            let near = |p: &Path| root.starts_with(p) || p.starts_with(root);
            if let Some(d) = self.denied.iter().find(|d| near(&d.path)) {
                return Err(Error::msg(format!(
                    "{}, the launch's sandbox folders, would lie inside or around the protected \
                     {}",
                    shown(root),
                    shown(&d.path)
                )));
            }
            if let Some(w) = writes.iter().find(|w| near(w)) {
                return Err(Error::msg(format!(
                    "{}, the launch's sandbox folders, would lie inside or around {}, which the \
                     session can write",
                    shown(root),
                    shown(w)
                )));
            }
        }
        Ok(())
    }

    /// Whether a denial covers `path`: names it, or is a folder that holds it.
    fn covers(&self, path: &Path) -> bool {
        self.denied
            .iter()
            .any(|d| d.path == path || (d.kind == Folder && path.starts_with(&d.path)))
    }

    /// The one protected-path list.
    pub fn deny_write(&self) -> Result<Vec<Denied>> {
        Ok(self.denied.clone())
    }

    /// The protected paths that don't exist yet inside a granted folder: the evidence base
    /// worktree's `.git` until the evidence gate adds the worktree. Each is in `deny_write`
    /// too, but no parent's refusal of a new entry covers it, as one covers an absent entry of
    /// a denied folder, so the launch probe tries it by its effect (`docs/compatibility.md`,
    /// "The guarded session's settings").
    pub fn absent_in_grant(&self) -> Vec<PathBuf> {
        self.absent_in_grant.clone()
    }

    /// What no Bash command of the session may read.
    pub fn deny_read(&self) -> Vec<PathBuf> {
        self.deny_read.clone()
    }

    /// The folder of the launch's sandbox folders that the settings grant.
    pub fn granted(&self) -> Option<PathBuf> {
        self.sandbox_root.as_ref().map(|root| root.join("granted"))
    }

    /// The home folder of the session's environment.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Resolve once, before either check runs. The checks and the supervisor run in
    /// different folders, so a PATH entry relative to the current folder is ambiguous.
    pub(super) fn claude(&self, env: &SessionEnv) -> Result<PathBuf> {
        let missing = || Error::msg("claude not found on the guarded session's PATH");
        for dir in std::env::split_paths(env.get("PATH").ok_or_else(missing)?) {
            if !dir.is_absolute() {
                return Err(Error::msg(
                    "the guarded session's PATH has an empty or relative entry before claude",
                ));
            }
            let path = dir.join(super::CLAUDE_BIN);
            match std::fs::metadata(&path) {
                Ok(m) if m.is_file() => {}
                Ok(_) => continue,
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                    continue;
                }
                Err(e) => return Err(Error::io(&path, e)),
            }
            if rustix::fs::access(&path, rustix::fs::Access::EXEC_OK).is_err() {
                continue;
            }
            let granted = self.granted();
            let roots = self.writable.iter().chain(&self.ambient).chain(&granted);
            let program = outside_writable(&path, roots)?;
            if !program.is_file() {
                return Err(missing());
            }
            return Ok(program);
        }
        Err(missing())
    }
}

fn identity(path: &Path) -> Result<Option<(u64, u64)>> {
    match std::fs::symlink_metadata(path) {
        Ok(m) => Ok(Some((m.dev(), m.ino()))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(path, e)),
    }
}

/// Check another entry in this very folder without making a probe file. With no
/// witness to distinct spellings, a possible alias must be refused.
fn case_sensitive(dir: &Path) -> Result<bool> {
    for path in entries(dir)? {
        let name = path.file_name().unwrap();
        for other in [name.to_ascii_lowercase(), name.to_ascii_uppercase()] {
            if other != name
                && let Some(id) = identity(&path)?
            {
                return Ok(identity(&path.with_file_name(other))? != Some(id));
            }
        }
    }
    Ok(false)
}

/// Both paths have already had their links resolved. Before the launcher makes
/// the evidence base, compare the missing suffixes at the same existing parent.
fn same_location(mut a: &Path, mut b: &Path) -> Result<bool> {
    let mut needs_fold = false;
    loop {
        match (identity(a)?, identity(b)?) {
            (Some(x), Some(y)) => return Ok(x == y && (!needs_fold || !case_sensitive(a)?)),
            (None, None) => {}
            _ => return Ok(false),
        }
        let (Some(x), Some(y)) = (a.file_name(), b.file_name()) else {
            return Ok(false);
        };
        if x != y {
            let (x, y) = (x.as_bytes(), y.as_bytes());
            // A non-ASCII spelling may also be an alias under the volume's folding rules.
            if x.is_ascii() && y.is_ascii() && !x.eq_ignore_ascii_case(y) {
                return Ok(false);
            }
            needs_fold = true;
        }
        a = a.parent().unwrap();
        b = b.parent().unwrap();
    }
}

fn holds_grant(target: &Path, grant: &Path) -> Result<bool> {
    for ancestor in grant.ancestors().skip(1) {
        if same_location(target, ancestor)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Follow every component, including the directories traversed by a link whose final
/// target lies outside the grants. Compare identities so an alias on a case-insensitive
/// volume cannot hide a writable folder. A protected link or a grant may name a
/// missing path, so also check names as we walk.
fn outside_writable<'a>(path: &Path, roots: impl Iterator<Item = &'a PathBuf>) -> Result<PathBuf> {
    let mut names = Vec::new();
    let mut identities = Vec::new();
    let mut missing = Vec::new();
    for root in roots {
        names.push(root.as_path());
        match std::fs::metadata(root) {
            Ok(m) => identities.push((m.dev(), m.ino())),
            Err(e) if e.kind() == ErrorKind::NotFound => missing.push(root),
            Err(e) => return Err(Error::io(root, e)),
        }
    }
    let mut target = path.to_path_buf();
    'follow: for _ in 0..=32 {
        let mut resolved = PathBuf::new();
        let mut parts = target.components();
        while let Some(part) = parts.next() {
            if part == Component::ParentDir {
                resolved.pop();
                continue;
            }
            resolved.push(part);
            let writable = || {
                Error::msg(format!(
                    "{} is reached through {}, which workers can write",
                    shown(path),
                    shown(&resolved)
                ))
            };
            if names.contains(&resolved.as_path()) {
                return Err(writable());
            }
            let m = match std::fs::symlink_metadata(&resolved) {
                Ok(m) => m,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    for root in &missing {
                        if same_location(&resolved, root)? {
                            return Err(writable());
                        }
                    }
                    continue;
                }
                Err(e) => return Err(Error::io(&resolved, e)),
            };
            if identities.contains(&(m.dev(), m.ino())) {
                return Err(writable());
            }
            if m.is_symlink() {
                let link = std::fs::read_link(&resolved).map_err(|e| Error::io(&resolved, e))?;
                resolved.pop();
                resolved.push(link);
                resolved.push(parts.as_path());
                target = resolved;
                continue 'follow;
            }
        }
        return Ok(resolved);
    }
    Err(Error::msg(format!(
        "too many links on the path to {}",
        shown(path)
    )))
}

impl Host {
    /// This machine, for a session with the environment `env`: Claude Code's default
    /// temporary folder (`/tmp` on macOS, Node's `os.tmpdir()` elsewhere) and the user's ID.
    pub(crate) fn this(env: &SessionEnv) -> Host {
        let tmp = if cfg!(target_os = "macos") {
            PathBuf::from("/tmp")
        } else {
            ["TMPDIR", "TMP", "TEMP"]
                .iter()
                .find_map(|name| env.get(name).filter(|v| !v.is_empty()))
                .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
        };
        Host {
            tmp,
            uid: rustix::process::getuid().as_raw(),
        }
    }
}

/// The denials as they are listed: in order, each path once, and the links among them.
#[derive(Default)]
struct Denials {
    list: Vec<Denied>,
    links: Vec<PathBuf>,
}

impl Denials {
    /// An entry a folder holds, of the kind it is: a link is denied as itself, a file.
    fn entry(&mut self, path: PathBuf) {
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_symlink() => {
                self.links.push(path.clone());
                self.push(path, File);
            }
            Ok(m) if m.is_dir() => self.push(path, Folder),
            _ => self.push(path, File),
        }
    }

    /// A path named whether or not it exists: of the kind it is, else of `kind`.
    fn named(&mut self, path: PathBuf, kind: DeniedKind) {
        if std::fs::symlink_metadata(&path).is_ok() {
            self.entry(path);
        } else {
            self.push(path, kind);
        }
    }

    fn push(&mut self, path: PathBuf, kind: DeniedKind) {
        if !self.list.iter().any(|d| d.path == path) {
            self.list.push(Denied { path, kind });
        }
    }
}

/// `path`, resolved as far as it exists (`os.path.realpath`).
fn real(path: &Path) -> PathBuf {
    real_path(path)
}

fn push_new(list: &mut Vec<PathBuf>, path: PathBuf) {
    if !list.contains(&path) {
        list.push(path);
    }
}

/// The entries of the folder `dir`, in name order.
fn entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| Error::io(dir, e))? {
        out.push(dir.join(entry.map_err(|e| Error::io(dir, e))?.file_name()));
    }
    out.sort();
    Ok(out)
}

/// A path variable's value: `None` unset or empty; refused when it isn't absolute.
fn path_var(get: Var, name: &str) -> Result<Option<PathBuf>> {
    match get(name).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(v) if Path::new(&v).is_absolute() => Ok(Some(PathBuf::from(v))),
        Some(v) => Err(Error::msg(format!(
            "{name} is not an absolute path: {}",
            shown(Path::new(&v))
        ))),
    }
}

pub(crate) fn home_in(get: Var) -> Result<PathBuf> {
    path_var(get, "HOME")?.ok_or_else(|| {
        Error::msg("HOME is not set, so the operator's configuration folders can't be found")
    })
}

/// Claude Code's folder: `CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub(crate) fn claude_dir_in(get: Var, home: &Path) -> Result<PathBuf> {
    Ok(path_var(get, "CLAUDE_CONFIG_DIR")?.unwrap_or_else(|| home.join(".claude")))
}

/// The operator's configuration folders as `get` names them: leadhand's (the folder of
/// `LEADHAND_CONFIG`, else `~/.config/leadhand`), Claude Code's and Codex's (`CODEX_HOME`,
/// else `~/.codex`).
fn config_dirs_in(get: Var, home: &Path) -> Result<[PathBuf; 3]> {
    let leadhand = match path_var(get, "LEADHAND_CONFIG")? {
        Some(file) => py_parent(&file),
        None => home.join(".config/leadhand"),
    };
    let codex = path_var(get, "CODEX_HOME")?.unwrap_or_else(|| home.join(".codex"));
    Ok([leadhand, claude_dir_in(get, home)?, codex])
}

/// The name of the folder Claude Code keeps a project's records in, from its working
/// folder's real path: each UTF-16 unit but an ASCII letter or digit a dash.
fn project_name(workspace: &Path) -> Result<String> {
    let text = workspace
        .to_str()
        .ok_or_else(|| Error::msg(format!("the path {} is not UTF-8", shown(workspace))))?;
    let name: String = text
        .encode_utf16()
        .map(|u| match char::from_u32(u32::from(u)) {
            Some(c) if c.is_ascii_alphanumeric() => c,
            _ => '-',
        })
        .collect();
    if name.len() > PROJECT_NAME_MAX {
        return Err(Error::msg(format!(
            "the workspace's path {} is longer than Claude Code names a project's folder by, so \
             where it keeps this session's records is not established",
            shown(workspace)
        )));
    }
    Ok(name)
}

/// Refuses a path the settings can't name as itself: one that isn't UTF-8, or holds a control
/// character, or a character a settings path entry reads as a pattern (or its escape).
fn nameable(path: &Path) -> Result<()> {
    let Some(text) = path.to_str() else {
        return Err(Error::msg(format!(
            "the path {} is not UTF-8, so the session's settings can't name it",
            shown(path)
        )));
    };
    if text.chars().any(char::is_control) {
        return Err(Error::msg(format!(
            "the path {} holds a control character (a newline, say), so the session's settings \
             can't name it",
            shown(path)
        )));
    }
    if let Some(c) = text.chars().find(|c| "*?[]{}\\".contains(*c)) {
        return Err(Error::msg(format!(
            "the path {} holds {c:?}, which the session's settings would read as part of a \
             pattern",
            shown(path)
        )));
    }
    Ok(())
}

/// A path for a message: its text, a byte that isn't UTF-8 shown as U+FFFD, and a control
/// character escaped.
pub(crate) fn shown(path: &Path) -> String {
    let mut out = String::new();
    for c in String::from_utf8_lossy(path.as_os_str().as_bytes()).chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod fixture {
    //! The made-up layout of the trusted list's tests, and of the settings'.

    use std::fs;

    use super::*;
    use crate::git::fixture::Fixture;

    pub(crate) const RUN_ID: &str = "0a1b2c3d4e5f";
    pub(crate) const NONCE: &str = "0123456789abcdef0123456789abcdef";
    pub(crate) const UID: u32 = 77;

    /// The made-up layout: a repository with the run's workspace and two other worktrees in
    /// its `.worktrees/` (the nested linked-worktree layout), a `hooks` folder and a
    /// `packed-refs`; the docs folder and run folder in the home folder; the plugin and the CLI
    /// in a tools folder; and the system's temporary folder, all under `base` in the fixture.
    pub(crate) struct World {
        pub(crate) f: Fixture,
        pub(crate) home: PathBuf,
        pub(crate) tmp: PathBuf,
        pub(crate) repo: PathBuf,
        pub(crate) common: PathBuf,
        pub(crate) ws: PathBuf,
        pub(crate) base: PathBuf,
        pub(crate) docs: PathBuf,
        pub(crate) run: PathBuf,
        pub(crate) plugin: PathBuf,
        pub(crate) cli: PathBuf,
        pub(crate) env: Vec<(OsString, OsString)>,
    }

    impl World {
        pub(crate) fn new() -> World {
            World::in_folder("layout")
        }

        pub(crate) fn in_folder(name: &str) -> World {
            let f = Fixture::new();
            let base = f.root().join(name);
            fs::create_dir_all(&base).unwrap();
            let repo = f.make_repo_in(&base, "repo");
            for (wt, branch) in [("ws", "run"), ("other-1", "o1"), ("other-2", "o2")] {
                f.git(
                    &repo,
                    &[
                        "worktree",
                        "add",
                        "--quiet",
                        "-b",
                        branch,
                        &format!(".worktrees/{wt}"),
                    ],
                );
            }
            f.git(&repo, &["pack-refs", "--all"]);
            let common = repo.join(".git");
            fs::create_dir_all(common.join("hooks")).unwrap();
            assert!(common.join("packed-refs").is_file());
            let home = base.join("home");
            let docs = home.join(".leadhand/repo");
            let run = docs.join("runs/2026-12-13-demo");
            fs::create_dir_all(&run).unwrap();
            let plugin = base.join("tools/leadhand");
            let cli = plugin.join("bin/leadhand");
            fs::create_dir_all(cli.parent().unwrap()).unwrap();
            fs::write(&cli, "").unwrap();
            let tmp = base.join("system tmp");
            fs::create_dir_all(&tmp).unwrap();
            World {
                ws: repo.join(".worktrees/ws"),
                base: repo.join(".worktrees/ws--base"),
                env: vec![("HOME".into(), home.clone().into())],
                f,
                home,
                tmp,
                repo,
                common,
                docs,
                run,
                plugin,
                cli,
            }
        }

        pub(crate) fn layout(&self) -> Layout {
            Layout {
                run_dir: self.run.clone(),
                docs_dirs: vec![self.docs.clone()],
                repo: self.repo.clone(),
                common: self.common.clone(),
                admin: self.common.join("worktrees/ws"),
                workspace: self.ws.clone(),
                base_worktree: self.base.clone(),
                cli: self.cli.clone(),
                plugin_dir: self.plugin.clone(),
                sandbox: Some((RUN_ID.into(), NONCE.into())),
            }
        }

        pub(crate) fn host(&self) -> Host {
            Host {
                tmp: self.tmp.clone(),
                uid: UID,
            }
        }

        pub(crate) fn set(&mut self, name: &str, value: impl Into<OsString>) -> &mut World {
            self.env.push((name.into(), value.into()));
            self
        }

        pub(crate) fn trusted_with(&self, l: &Layout) -> Result<Trusted> {
            let env = SessionEnv::new(self.env.clone(), &[]);
            Trusted::from_layout(l, &env, &self.host())
        }

        pub(crate) fn trusted(&self) -> Result<Trusted> {
            self.trusted_with(&self.layout())
        }

        #[track_caller]
        pub(crate) fn refused(&self, l: &Layout) -> String {
            match self.trusted_with(l) {
                Ok(t) => panic!("the launch was not refused: {:#?}", t.denied),
                Err(e) => e.message,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::ffi::OsStringExt;

    use super::fixture::{NONCE, RUN_ID, UID, World};
    use super::*;

    fn paths(denied: &[Denied]) -> Vec<&Path> {
        denied.iter().map(|d| d.path.as_path()).collect()
    }

    fn kind_of(denied: &[Denied], path: &Path) -> Option<DeniedKind> {
        denied.iter().find(|d| d.path == path).map(|d| d.kind)
    }

    /// Whether some denial covers `path`: is it, or is a folder that holds it.
    fn covered(denied: &[Denied], path: &Path) -> bool {
        denied
            .iter()
            .any(|d| d.path == path || (d.kind == DeniedKind::Folder && path.starts_with(&d.path)))
    }

    #[test]
    fn the_grants_are_the_workspace_and_the_base_worktrees_contents_alone() {
        let w = World::new();
        let t = w.trusted().unwrap();
        assert_eq!(t.writable, [w.ws.clone(), w.base.clone()]);
        let denied = t.deny_write().unwrap();
        let worktrees = w.repo.join(".worktrees");
        // Neither <repo> nor .worktrees/ is granted, or denied at all.
        for parent in [&w.repo, &worktrees] {
            assert!(!t.writable.contains(parent), "{}", parent.display());
            assert!(
                !paths(&denied).contains(&parent.as_path()),
                "{}",
                parent.display()
            );
        }
        // No denial is a grant or holds one; the base worktree's Git entry is denied, not
        // granted.
        for g in &t.writable {
            for d in &denied {
                assert!(
                    !(g == &d.path || g.starts_with(&d.path)),
                    "{} denies the grant {}",
                    d.path.display(),
                    g.display()
                );
            }
        }
        assert_eq!(
            kind_of(&denied, &w.base.join(".git")),
            Some(DeniedKind::File)
        );
        assert_eq!(kind_of(&denied, &w.ws.join(".git")), Some(DeniedKind::File));
        // The launch's sandbox folders: under the state folder, by run and launch.
        let root = w
            .home
            .join(".local/state/leadhand/sandbox")
            .join(RUN_ID)
            .join(NONCE);
        assert_eq!(t.sandbox_root.as_deref(), Some(root.as_path()));
        assert_eq!(t.granted(), Some(root.join("granted")));
        // No sandbox folders where the platform has none.
        let l = Layout {
            sandbox: None,
            ..w.layout()
        };
        let t = w.trusted_with(&l).unwrap();
        assert_eq!((t.granted(), t.sandbox_root), (None, None));
    }

    /// The base worktree's Git entry is protected before the evidence gate adds it, inside a
    /// folder the session may write, where no parent's refusal of a new entry covers it: it
    /// is listed apart, still denied, so the launch probe tries it by its effect. Once it
    /// exists it isn't; nor is the workspace's, nor an absent entry of a denied folder.
    #[test]
    fn a_protected_path_absent_inside_a_grant_is_listed_apart() {
        let w = World::new();
        let base_git = w.base.join(".git");
        let shallow = w.common.join("shallow");
        assert!(!shallow.exists());
        for made in [false, true] {
            if made {
                fs::create_dir(&w.base).unwrap();
            }
            let t = w.trusted().unwrap();
            assert_eq!(
                t.absent_in_grant(),
                std::slice::from_ref(&base_git),
                "base made: {made}"
            );
            let denied = t.deny_write().unwrap();
            assert_eq!(kind_of(&denied, &base_git), Some(DeniedKind::File));
            assert_eq!(kind_of(&denied, &shallow), Some(DeniedKind::File));
        }
        fs::remove_dir(&w.base).unwrap();
        w.f.git(
            &w.repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                ".worktrees/ws--base",
            ],
        );
        assert!(base_git.is_file());
        let t = w.trusted().unwrap();
        assert!(t.absent_in_grant().is_empty(), "{:?}", t.absent_in_grant());
    }

    #[test]
    fn the_common_folder_is_denied_in_full_and_again_by_name_without_exceptions() {
        let w = World::new();
        let t = w.trusted().unwrap();
        let denied = t.deny_write().unwrap();
        let c = &w.common;
        use DeniedKind::{File, Folder};
        let named: [(&str, DeniedKind); 23] = [
            ("", Folder),
            ("objects", Folder),
            ("refs", Folder),
            ("logs", Folder),
            ("worktrees", Folder),
            ("worktrees/ws", Folder),
            ("worktrees/ws/HEAD", File),
            ("worktrees/ws/commondir", File),
            ("worktrees/ws/gitdir", File),
            ("worktrees/ws/index", File),
            ("worktrees/other-1", Folder),
            ("worktrees/other-2", Folder),
            ("config", File),
            ("hooks", Folder),
            ("info", Folder),
            ("HEAD", File),
            ("index", File),
            ("packed-refs", File),
            ("description", File),
            // Absent, and named all the same, with the kind each would be made as.
            ("modules", Folder),
            ("shallow", File),
            ("commondir", File),
            ("leadhand", Folder),
        ];
        for (rel, kind) in named {
            let p = if rel.is_empty() {
                c.clone()
            } else {
                c.join(rel)
            };
            assert_eq!(kind_of(&denied, &p), Some(kind), "{rel:?}");
        }
        for absent in ["modules", "shallow", "commondir", "leadhand"] {
            assert!(!c.join(absent).exists(), "{absent}");
        }
        // Every entry of the common folder is listed, whatever its name.
        for entry in fs::read_dir(c).unwrap() {
            let p = entry.unwrap().path();
            assert!(paths(&denied).contains(&p.as_path()), "{}", p.display());
        }
    }

    #[test]
    fn the_repositorys_entries_and_the_other_worktrees_are_denied_by_name() {
        let w = World::new();
        let denied = w.trusted().unwrap().deny_write().unwrap();
        let wt = w.repo.join(".worktrees");
        assert_eq!(
            kind_of(&denied, &w.repo.join("README.md")),
            Some(DeniedKind::File)
        );
        assert_eq!(
            kind_of(&denied, &w.repo.join(".git")),
            Some(DeniedKind::Folder)
        );
        for other in ["other-1", "other-2"] {
            assert_eq!(kind_of(&denied, &wt.join(other)), Some(DeniedKind::Folder));
        }
        for granted in [&w.ws, &w.base] {
            assert!(!covered(&denied, granted), "{}", granted.display());
        }
    }

    #[test]
    fn the_docs_the_tools_and_the_operators_configuration_are_denied() {
        let mut w = World::new();
        let leadhand_config = w.home.join("leadhand config");
        w.set("LEADHAND_CONFIG", leadhand_config.join("config.toml"));
        let t = w.trusted().unwrap();
        let denied = t.deny_write().unwrap();
        for folder in [
            w.docs.clone(),
            w.plugin.clone(),
            w.cli.parent().unwrap().to_path_buf(),
            leadhand_config,
            w.home.join(".claude"),
            w.home.join(".codex"),
        ] {
            assert_eq!(
                kind_of(&denied, &folder),
                Some(DeniedKind::Folder),
                "{}",
                folder.display()
            );
        }
        assert_eq!(t.config_dirs.len(), 3, "{:?}", t.config_dirs);
        // The CLI named through a link: the folder it is named in, and the binary's own.
        let named = w.home.join("bin");
        fs::create_dir_all(&named).unwrap();
        std::os::unix::fs::symlink(&w.cli, named.join("leadhand")).unwrap();
        let l = Layout {
            cli: named.join("leadhand"),
            ..w.layout()
        };
        let t = w.trusted_with(&l).unwrap();
        let denied = t.deny_write().unwrap();
        assert_eq!(t.cli, named.join("leadhand"));
        for folder in [named, w.cli.parent().unwrap().to_path_buf()] {
            assert_eq!(kind_of(&denied, &folder), Some(DeniedKind::Folder));
        }
    }

    #[test]
    fn the_run_folder_is_denied_and_never_granted() {
        let w = World::new();
        let t = w.trusted().unwrap();
        let denied = t.deny_write().unwrap();
        let intent = w.run.join("dispatches/c1-a1-implement-1/commit.json");
        assert!(covered(&denied, &intent));
        assert!(covered(&denied, &w.run));
        for g in t.writable.iter().chain(t.granted().as_ref()) {
            assert!(!intent.starts_with(g), "{}", g.display());
            assert!(!w.run.starts_with(g), "{}", g.display());
        }
    }

    #[test]
    fn the_session_reads_neither_the_guard_folder_nor_claude_codes_records() {
        let w = World::new();
        let t = w.trusted().unwrap();
        // Claude Code names this project's folder by the workspace's real path, each
        // character but a letter or a digit a dash.
        let slug: String =
            w.ws.to_str()
                .unwrap()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
        assert_eq!(
            t.deny_read(),
            [
                w.run.join("guard"),
                w.home.join(".claude/projects"),
                w.home.join(".claude/debug"),
                w.tmp.join(format!("claude-{UID}")).join(&slug),
            ]
        );
        // Claude Code's temporary folder moved: both are denied.
        let mut w = w;
        let moved = w.home.join("claude tmp");
        w.set("CLAUDE_CODE_TMPDIR", &moved);
        let t = w.trusted().unwrap();
        assert_eq!(
            t.deny_read()[3..],
            [
                w.tmp.join(format!("claude-{UID}")).join(&slug),
                moved.join(format!("claude-{UID}")).join(&slug),
            ]
        );
    }

    #[test]
    fn a_space_or_a_quote_in_a_path_is_kept_exactly() {
        let w = World::in_folder("it's a \"layout\"");
        let t = w.trusted().unwrap();
        assert_eq!(t.writable, [w.ws.clone(), w.base.clone()]);
        assert!(w.ws.to_str().unwrap().contains("it's a \"layout\""));
        let denied = t.deny_write().unwrap();
        assert_eq!(kind_of(&denied, &w.docs), Some(DeniedKind::Folder));
    }

    #[test]
    fn a_layout_inside_a_folder_claude_codes_sandbox_writes_by_default_is_refused() {
        // The system's temporary folder holds Claude Code's own: the layout inside it.
        let w = World::in_folder(&format!("claude-{UID}"));
        let host_tmp = w.f.root().to_path_buf();
        let env = SessionEnv::new(w.env.clone(), &[]);
        let host = Host {
            tmp: host_tmp.clone(),
            uid: UID,
        };
        let err = Trusted::from_layout(&w.layout(), &env, &host).unwrap_err();
        assert!(
            err.message.contains(&format!(
                "{}",
                host_tmp.join(format!("claude-{UID}")).display()
            )),
            "{err}"
        );
        // ~/.npm/_logs, which the sandbox also grants, holding the repository.
        let mut w = World::in_folder("npm home/.npm/_logs");
        let home = w.f.root().join("npm home");
        w.set("HOME", &home);
        let err = w.refused(&w.layout());
        assert!(
            err.contains(home.join(".npm/_logs").to_str().unwrap()),
            "{err}"
        );
    }

    #[test]
    fn a_denial_that_holds_a_grant_is_refused() {
        // The common folder holding the workspace: its denial would deny the workspace.
        let w = World::new();
        fs::create_dir(w.common.join("inner")).unwrap();
        let l = Layout {
            workspace: w.common.join("inner"),
            admin: w.common.join("worktrees/inner"),
            base_worktree: w.repo.join(".worktrees/inner--base"),
            ..w.layout()
        };
        let err = w.refused(&l);
        assert!(err.contains(w.common.to_str().unwrap()), "{err}");
        // A configuration folder that is the repository.
        let mut w = World::new();
        let repo = w.repo.clone();
        w.set("CODEX_HOME", &repo);
        let err = w.refused(&w.layout());
        assert!(err.contains(w.repo.to_str().unwrap()), "{err}");
    }

    #[test]
    fn a_denial_inside_a_grant_other_than_its_git_entry_is_refused() {
        let w = World::new();
        let docs = w.ws.join("notes/leadhand");
        let l = Layout {
            docs_dirs: vec![docs.clone()],
            ..w.layout()
        };
        let err = w.refused(&l);
        assert!(err.contains(docs.to_str().unwrap()), "{err}");
    }

    #[test]
    fn a_symlink_where_the_boundary_is_drawn_is_refused() {
        // The base worktree a link to another worktree.
        let w = World::new();
        std::os::unix::fs::symlink(w.repo.join(".worktrees/other-1"), &w.base).unwrap();
        let err = w.refused(&w.layout());
        assert!(err.contains(w.base.to_str().unwrap()), "{err}");
        // The workspace's Git entry a link.
        let w = World::new();
        let dot_git = w.ws.join(".git");
        let moved = w.ws.with_file_name("moved dot git");
        fs::rename(&dot_git, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &dot_git).unwrap();
        let err = w.refused(&w.layout());
        assert!(err.contains(dot_git.to_str().unwrap()), "{err}");
        // An entry of the repository that links to the workspace.
        let w = World::new();
        let link = w.repo.join("to the workspace");
        std::os::unix::fs::symlink(&w.ws, &link).unwrap();
        let err = w.refused(&w.layout());
        assert!(err.contains(link.to_str().unwrap()), "{err}");
    }

    #[test]
    fn guarded_admission_refuses_protected_links_into_either_grant() {
        let w = World::new();
        let link = w.repo.join("protected");
        use std::os::unix::fs::symlink;
        symlink(w.common.join("HEAD"), &link).unwrap();
        w.trusted().unwrap();
        for root in [&w.ws, &w.base] {
            let target = root.join("nested/file");
            fs::remove_file(&link).unwrap();
            symlink(&target, &link).unwrap();
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            for exists in [false, true] {
                if exists {
                    fs::write(&target, "protected").unwrap();
                }
                let err = w.trusted().expect_err("writable link destination");
                assert!(err.message.contains(link.to_str().unwrap()), "{err}");
            }
        }
    }

    #[test]
    fn guarded_admission_checks_aliases_before_creating_the_base() {
        let w = World::new();
        let link = w.repo.join("protected");
        let folds_case = w.ws.with_file_name("WS").is_dir();
        for target in [
            ".worktrees/WS--BASE/file",
            ".WORKTREES/ws--base/file",
            ".worktrees/WS--BASE/../other-1",
        ] {
            std::os::unix::fs::symlink(target, &link).unwrap();
            let result = w.trusted();
            assert!(!w.base.exists());
            if folds_case {
                let err = result.expect_err(target);
                assert!(err.message.contains(link.to_str().unwrap()), "{err}");
            } else {
                result.unwrap();
            }
            fs::remove_file(&link).unwrap();
        }
    }

    #[test]
    fn guarded_admission_checks_aliases_of_grant_ancestors() {
        let w = World::new();
        let link = w.repo.join("protected");
        let ancestor = w.repo.join(".WORKTREES");
        std::os::unix::fs::symlink(&ancestor, &link).unwrap();
        if ancestor.is_dir() {
            let err = w
                .trusted()
                .expect_err("accepted a link above the workspace");
            assert!(err.message.contains(link.to_str().unwrap()), "{err}");
        } else {
            w.trusted().unwrap();
        }
    }

    #[test]
    fn guarded_admission_refuses_a_protected_link_via_a_writable_link() {
        let w = World::new();
        let intermediate = w.ws.join("through");
        let protected = w.repo.join("protected");
        std::os::unix::fs::symlink(w.common.join("HEAD"), &intermediate).unwrap();
        std::os::unix::fs::symlink(&intermediate, &protected).unwrap();
        assert!(w.trusted().is_err());
    }

    #[test]
    #[cfg(feature = "testing")]
    fn guarded_claude_refuses_when_a_writable_folder_cannot_be_resolved() {
        let w = World::new();
        let t = w.trusted().unwrap();
        let bin = w.home.join("bin");
        fs::create_dir_all(&bin).unwrap();
        crate::test_executable::write_executable(&bin.join("claude"), "#!/bin/sh\nexit 1\n");
        let env = SessionEnv::new([("PATH".into(), bin.into())], &[]);
        let folder = w.tmp.join(format!("claude-{UID}"));
        std::os::unix::fs::symlink(&folder, &folder).unwrap();
        assert!(t.claude(&env).is_err());
    }

    #[test]
    #[cfg(feature = "testing")]
    fn guarded_claude_refuses_writable_programs_and_aliases() {
        use crate::test_executable::write_executable;
        use std::os::unix::fs::symlink;

        let w = World::new();
        let t = w.trusted().unwrap();
        let trusted = w.home.join("bin");
        fs::create_dir_all(&trusted).unwrap();
        write_executable(&trusted.join("claude"), "#!/bin/sh\nexit 1\n");
        let launcher = [("PATH".into(), trusted.clone().into_os_string())];
        let refuses = |dir: &Path| {
            let path = std::env::join_paths([dir, &trusted]).unwrap();
            let env = SessionEnv::new(launcher.clone(), &[("PATH".into(), path)]);
            assert!(t.claude(&env).is_err(), "accepted {}", dir.display());
        };
        let alias = w.home.join("alias");
        fs::create_dir(&alias).unwrap();
        for root in [
            w.ws.clone(),
            w.base.clone(),
            w.tmp.join(format!("claude-{UID}")),
            w.home.join(".npm/_logs"),
            t.granted().unwrap(),
        ] {
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            let program = bin.join("claude");
            write_executable(&program, "#!/bin/sh\nexit 1\n");
            refuses(&bin);
            symlink(&program, alias.join("claude")).unwrap();
            refuses(&alias);
            fs::remove_file(alias.join("claude")).unwrap();
            fs::remove_file(&program).unwrap();
            symlink(trusted.join("claude"), &program).unwrap();
            refuses(&bin);
            // Even though the last link points outside, its name is writable.
            symlink(&bin, alias.join("directory")).unwrap();
            refuses(&alias.join("directory"));
            fs::remove_file(alias.join("directory")).unwrap();
        }
    }

    #[test]
    #[cfg(feature = "testing")]
    fn guarded_claude_uses_the_first_executable_on_the_session_path() {
        use crate::test_executable::write_executable;
        use std::os::unix::fs::symlink;

        let w = World::new();
        let t = w.trusted().unwrap();
        let bin = w.home.join("fake bin");
        fs::create_dir_all(&bin).unwrap();
        let version = w.home.join("2.1.346");
        write_executable(&version, "#!/bin/sh\nexit 1\n");
        symlink(&version, bin.join("claude")).unwrap();
        let launcher = [("PATH".into(), w.ws.clone().into_os_string())];
        write_executable(&w.ws.join("claude"), "#!/bin/sh\nexit 2\n");
        let first = w.home.join("first");
        fs::create_dir(&first).unwrap();
        fs::write(first.join("claude"), "not executable").unwrap();
        let path = std::env::join_paths([&first, &bin, &w.ws]).unwrap();
        let env = SessionEnv::new(launcher, &[("PATH".into(), path)]);
        assert_eq!(t.claude(&env).unwrap(), version);
    }

    #[test]
    #[cfg(feature = "testing")]
    fn guarded_claude_refuses_an_ambiguous_or_missing_session_path() {
        let w = World::new();
        let t = w.trusted().unwrap();
        let bin = w.home.join("bin");
        fs::create_dir_all(&bin).unwrap();
        crate::test_executable::write_executable(&bin.join("claude"), "#!/bin/sh\nexit 1\n");
        for dir in ["", ".", "relative/bin"] {
            let path = std::env::join_paths([Path::new(dir), &bin]).unwrap();
            let env = SessionEnv::new([("PATH".into(), path)], &[]);
            assert!(t.claude(&env).is_err(), "accepted {dir:?}");
        }
        assert!(t.claude(&SessionEnv::default()).is_err());
        let empty = SessionEnv::new([("PATH".into(), bin.into())], &[("PATH".into(), "".into())]);
        assert!(t.claude(&empty).is_err());
    }

    #[test]
    fn a_path_the_settings_cant_name_as_itself_is_refused_naming_it() {
        let w = World::new();
        let base = w.home.clone();
        for (name, value) in [
            ("CODEX_HOME", base.join("new\nline").into_os_string()),
            ("CLAUDE_CONFIG_DIR", {
                let mut bytes = base.into_os_string().into_vec();
                bytes.extend_from_slice(b"/not \xff utf-8");
                OsString::from_vec(bytes)
            }),
        ] {
            let mut w2 = World::new();
            w2.set(name, &value);
            let err = w2.refused(&w2.layout());
            let shown = Path::new(&value).to_string_lossy().replace('\n', "\\n");
            assert!(err.contains(&shown), "{name}: {err}");
        }
        // A glob character in an entry the list names.
        let w = World::new();
        let starred = w.repo.join("a*b");
        fs::write(&starred, "").unwrap();
        let err = w.refused(&w.layout());
        assert!(err.contains(starred.to_str().unwrap()), "{err}");
    }

    #[test]
    fn the_sandbox_folders_inside_a_denial_or_a_grant_are_refused() {
        for (state, holder) in [
            ("docs", "docs"),
            ("config", "config"),
            ("workspace", "workspace"),
        ] {
            let mut w = World::new();
            let (at, named) = match holder {
                "docs" => (w.docs.join("state"), w.docs.clone()),
                "config" => (w.home.join(".claude/state"), w.home.join(".claude")),
                _ => (w.ws.join("state"), w.ws.clone()),
            };
            w.set("XDG_STATE_HOME", &at);
            let err = w.refused(&w.layout());
            assert!(err.contains(named.to_str().unwrap()), "{state}: {err}");
        }
    }

    #[test]
    fn a_project_folder_name_set_by_the_operator_is_refused() {
        let mut w = World::new();
        w.set("CLAUDE_CONFIG_DIR", w.home.join(".claude"))
            .set("CLAUDE_CODE_PROJECT_DIR_NAME", "work");
        let err = w.refused(&w.layout());
        assert!(err.contains("CLAUDE_CODE_PROJECT_DIR_NAME"), "{err}");
    }
}
