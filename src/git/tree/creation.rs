//! Attributable ordinary host creation, including the add-before-registration crash window.
//! The record is host-owned recovery evidence; it supplies no guarded worker authority.

use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::Tree;
use super::admission::refused;
use crate::error::{Error, Result};
use crate::git::Git;
use crate::store::write_json_atomic;
use crate::wire::PyStr;

const FILE: &str = "git-creation.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Creation {
    work: PyStr,
    common: PyStr,
    base: String,
    branch: Option<String>,
    reason: String,
    existing_admins: Vec<PyStr>,
}

impl Creation {
    pub(crate) fn begin(
        run: &Path,
        work: &Path,
        common: &Path,
        base: &str,
        branch: Option<&str>,
    ) -> Result<Self> {
        let _lock = crate::store::state_lock(run)?;
        match std::fs::symlink_metadata(work) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return Err(refused("creation target already exists")),
            Err(e) => return Err(Error::io(work, e)),
        }
        if let Some(existing) = Self::load(run, work, common, base, branch)? {
            return Ok(existing);
        }
        let mut bytes = [0u8; 16];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut bytes))
            .map_err(|e| Error::io(Path::new("/dev/urandom"), e))?;
        let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let root = common.join("worktrees");
        let existing_admins = match std::fs::read_dir(&root) {
            Ok(entries) => entries
                .map(|entry| entry.map(|e| PyStr::from_os(e.path().as_os_str())))
                .collect::<std::io::Result<Vec<_>>>()
                .map_err(|e| Error::io(&root, e))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(Error::io(&root, e)),
        };
        let creation = Self {
            work: PyStr::from_os(work.as_os_str()),
            common: PyStr::from_os(common.as_os_str()),
            base: base.into(),
            branch: branch.map(str::to_owned),
            reason: format!("leadhand creation {token}"),
            existing_admins,
        };
        write_json_atomic(&run.join(FILE), &creation)?;
        Ok(creation)
    }

    pub(crate) fn load(
        run: &Path,
        work: &Path,
        common: &Path,
        base: &str,
        branch: Option<&str>,
    ) -> Result<Option<Self>> {
        let path = run.join(FILE);
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Err(refused("creation record is not a regular file")),
            Err(e) => return Err(Error::io(&path, e)),
        }
        let raw = std::fs::read(&path).map_err(|e| Error::io(&path, e))?;
        let creation: Self = serde_json::from_slice(&raw)
            .map_err(|e| refused(&format!("invalid creation record: {e}")))?;
        let token = creation
            .reason
            .strip_prefix("leadhand creation ")
            .unwrap_or("");
        if creation.work != PyStr::from_os(work.as_os_str())
            || creation.common != PyStr::from_os(common.as_os_str())
            || creation.base != base
            || creation.branch.as_deref() != branch
            || token.len() != 32
            || !token.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(refused(
                "creation record disagrees with the requested host operation",
            ));
        }
        Ok(Some(creation))
    }

    pub(crate) fn reason(&self) -> &OsStr {
        OsStr::new(&self.reason)
    }

    pub(crate) fn register(&self, run: &Path) -> Result<Tree> {
        let _lock = crate::store::state_lock(run)?;
        let work = PathBuf::from(self.work.to_os()?);
        let common = PathBuf::from(self.common.to_os()?);
        if Tree::has_registration(run, &work)? {
            return Tree::load(run, &work);
        }
        // Selection is read once for this attributable host creation, then compared on every
        // later admission. A foreign existing admin entry cannot satisfy this saved nonce.
        let gitfile = work.join(".git");
        let bytes = std::fs::read(&gitfile).map_err(|e| Error::io(&gitfile, e))?;
        let target = bytes
            .strip_prefix(b"gitdir: ")
            .and_then(|b| b.strip_suffix(b"\n"))
            .ok_or_else(|| refused("created checkout has no regular Git pointer"))?;
        let admin = Path::new(OsStr::from_bytes(target));
        let admin = if admin.is_absolute() {
            admin.to_path_buf()
        } else {
            work.join(admin)
        };
        let admin = std::fs::canonicalize(&admin).map_err(|e| Error::io(&admin, e))?;
        if admin.parent() != Some(common.join("worktrees").as_path())
            || self
                .existing_admins
                .contains(&PyStr::from_os(admin.as_os_str()))
        {
            return Err(refused(
                "created admin folder is not new to the saved host operation",
            ));
        }
        self.check_reason(&admin)?;
        let tree = Tree {
            work,
            git_dir: admin,
            common,
        };
        let git = Git::in_tree(&tree)?;
        let head = git.run(&[OsStr::new("rev-parse"), OsStr::new("HEAD")])?;
        let branch = git.output(&[
            OsStr::new("symbolic-ref"),
            OsStr::new("--quiet"),
            OsStr::new("HEAD"),
        ])?;
        let matches_branch = match &self.branch {
            Some(name) => {
                branch.status.success()
                    && branch.stdout.trim_ascii_end() == format!("refs/heads/{name}").as_bytes()
            }
            None => branch.status.code() == Some(1),
        };
        if head.trim_ascii_end() != self.base.as_bytes() || !matches_branch {
            return Err(refused(
                "created checkout branch or tip disagrees with the saved host operation",
            ));
        }
        Tree::register(run, &tree.work, &tree.common)
    }

    pub(crate) fn finish(&self, run: &Path, git: &Git, tree: &Tree) -> Result<()> {
        let _lock = crate::store::state_lock(run)?;
        // ENOENT for the lock is an unlock retry only while its registered admin tree
        // remains intact; a missing parent must not discard the pending creation.
        Tree::load(run, &tree.work)?;
        let locked = tree.git_dir.join("locked");
        match std::fs::symlink_metadata(&locked) {
            Ok(_) => {
                self.check_reason(&tree.git_dir)?;
                git.run(&[
                    OsStr::new("worktree"),
                    OsStr::new("unlock"),
                    tree.work.as_os_str(),
                ])?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io(&locked, e)),
        }
        std::fs::remove_file(run.join(FILE)).map_err(|e| Error::io(&run.join(FILE), e))
    }

    fn check_reason(&self, admin: &Path) -> Result<()> {
        let path = admin.join("locked");
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
            return Err(refused("created checkout has no attributable lock reason"));
        }
        let reason = std::fs::read(&path).map_err(|e| Error::io(&path, e))?;
        if reason.strip_suffix(b"\n").unwrap_or(&reason) != self.reason.as_bytes() {
            return Err(refused(
                "created checkout lock reason disagrees with the saved host operation",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::fixture::{Fixture, git_at, record_tree};

    #[test]
    fn a_dangling_lock_refuses_completion_and_keeps_the_creation_record() {
        let f = Fixture::new();
        let repo = f.make_repo("repo");
        let run = f.root().join("run");
        let work = repo.join(".worktrees/new");
        record_tree(&run, &repo).unwrap();
        let base = f.git(&repo, &["rev-parse", "HEAD"]);
        let creation = Creation::begin(&run, &work, &repo.join(".git"), &base, None).unwrap();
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
                work.to_str().unwrap(),
                &base,
            ],
        );
        let tree = creation.register(&run).unwrap();
        let record = std::fs::read(run.join(FILE)).unwrap();
        let locked = tree.git_dir.join("locked");
        std::fs::remove_file(&locked).unwrap();
        std::os::unix::fs::symlink("missing-lock-target", &locked).unwrap();
        let git = git_at(&repo).unwrap();
        let error = creation.finish(&run, &git, &tree).unwrap_err();
        assert!(
            error.message.contains("no attributable lock reason"),
            "{error}"
        );
        assert_eq!(std::fs::read(run.join(FILE)).unwrap(), record);
        assert!(
            std::fs::symlink_metadata(&locked)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // A genuinely absent entry represents the completed-unlock retry window.
        std::fs::remove_file(&locked).unwrap();
        creation.finish(&run, &git, &tree).unwrap();
        assert!(!run.join(FILE).exists());
    }
}
