//! Ordinary Git selection checks. These observations establish identity, not protection
//! from a concurrently writable worker. Guarded dispatch remains unavailable until its
//! runtime can establish that separate lifetime boundary.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::Tree;
use crate::error::{Error, Result};
use crate::wire::{PyMap, PyStr};

/// Trusted setup's filesystem observations, retained across ordinary CLI invocations.
/// This record never authorizes guarded access or proves that a worker has stopped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    entries: PyMap<Option<Identity>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    device: u64,
    inode: u64,
    directory: bool,
    contents: Option<Vec<u8>>,
}

impl Registration {
    pub(crate) fn capture(tree: &Tree) -> Result<Self> {
        validate_selection(tree)?;
        let work = canonical(&tree.work)?;
        let admin = canonical(&tree.git_dir)?;
        let common = canonical(&tree.common)?;
        let paths: BTreeSet<_> = [
            work.clone(),
            admin.clone(),
            common.clone(),
            work.join(".git"),
            admin.join("commondir"),
            admin.join("gitdir"),
            common.join("commondir"),
            common.join("gitdir"),
        ]
        .into_iter()
        .collect();
        let entries = paths
            .into_iter()
            .map(|path| Ok((PyStr::from_os(path.as_os_str()), identity(&path)?)))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            entries: PyMap(entries),
        })
    }

    pub(crate) fn check(&self, tree: &Tree) -> Result<()> {
        let now = Self::capture(tree)?;
        if self != &now {
            let changed = self
                .entries
                .0
                .iter()
                .find(|(path, entry)| now.entries.get(path) != Some(entry));
            let path = changed
                .map(|(path, _)| path.shown())
                .unwrap_or_else(|| tree.work.display().to_string());
            return Err(refused(&format!(
                "{path}: registered filesystem identity changed"
            )));
        }
        Ok(())
    }
}

fn identity(path: &Path) -> Result<Option<Identity>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(refused_path(path, &e.to_string())),
    };
    if metadata.file_type().is_symlink() || (!metadata.is_dir() && !metadata.is_file()) {
        return Err(refused_path(
            path,
            "selection entry is not an ordinary file or directory",
        ));
    }
    let contents = if metadata.is_file() {
        Some(std::fs::read(path).map_err(|e| refused_path(path, &e.to_string()))?)
    } else {
        None
    };
    Ok(Some(Identity {
        device: metadata.dev(),
        inode: metadata.ino(),
        directory: metadata.is_dir(),
        contents,
    }))
}

pub(crate) fn validate_selection(tree: &Tree) -> Result<()> {
    for path in [&tree.work, &tree.git_dir, &tree.common] {
        if !path.is_absolute() || !identity(&canonical(path)?)?.is_some_and(|entry| entry.directory)
        {
            return Err(refused_path(
                path,
                "recorded directory is missing or inconsistent",
            ));
        }
    }
    let work = canonical(&tree.work)?;
    let admin = canonical(&tree.git_dir)?;
    let common = canonical(&tree.common)?;
    let gitfile = work.join(".git");
    for path in [common.join("commondir"), common.join("gitdir")] {
        if identity(&path)?.is_some() {
            return Err(refused_path(
                &path,
                "unexpected common-directory selection entry",
            ));
        }
    }
    if admin == common {
        if gitfile == common {
            if !identity(&gitfile)?.is_some_and(|entry| entry.directory) {
                return Err(refused_path(
                    &gitfile,
                    "main Git directory is missing or inconsistent",
                ));
            }
        } else {
            require_pointer(&gitfile, b"gitdir: ", &common)?;
        }
    } else {
        if admin.parent() != Some(common.join("worktrees").as_path()) {
            return Err(refused(
                "recorded admin folder is not directly in git_common/worktrees",
            ));
        }
        require_pointer(&gitfile, b"gitdir: ", &admin)?;
        require_pointer(&admin.join("commondir"), b"", &common)?;
        require_pointer(&admin.join("gitdir"), b"", &gitfile)?;
    }
    Ok(())
}

/// Main-tree operations can make Git enumerate every linked admin folder. Validate all
/// selection relationships, including unrelated ordinary worktrees, before that child.
pub(crate) fn validate_inventory(common: &Path) -> Result<()> {
    let root = common.join("worktrees");
    if identity(&root)?.is_none() {
        return Ok(());
    }
    let entries = std::fs::read_dir(&root).map_err(|e| refused_path(&root, &e.to_string()))?;
    for entry in entries {
        let admin = entry
            .map_err(|e| refused_path(&root, &e.to_string()))?
            .path();
        if !identity(&admin)?.is_some_and(|entry| entry.directory) {
            return Err(refused_path(
                &admin,
                "linked admin entry is not an ordinary directory",
            ));
        }
        let target = pointer_target(&admin.join("gitdir"), b"")?;
        if target.file_name() != Some(OsStr::new(".git")) {
            return Err(refused_path(
                &admin.join("gitdir"),
                "linked target is not a checkout Git entry",
            ));
        }
        let work = target
            .parent()
            .ok_or_else(|| refused_path(&target, "linked checkout has no parent"))?;
        if std::fs::symlink_metadata(&target)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            // Ordinary enumeration can retain an unrelated missing checkout/pointer while
            // its admin still names this common directory. Direct run admission checks its
            // recorded fingerprint first and refuses any changed selection before Git.
            require_pointer(&admin.join("commondir"), b"", &canonical(common)?)?;
            continue;
        }
        validate_selection(&Tree {
            work: work.to_path_buf(),
            git_dir: admin,
            common: common.to_path_buf(),
        })?;
    }
    Ok(())
}

fn require_pointer(path: &Path, prefix: &[u8], expected: &Path) -> Result<()> {
    if read_pointer(path, prefix)? != expected {
        return Err(refused_path(
            path,
            "selection entry disagrees with the registered tree",
        ));
    }
    Ok(())
}

fn read_pointer(path: &Path, prefix: &[u8]) -> Result<PathBuf> {
    canonical(&pointer_target(path, prefix)?)
        .map_err(|e| refused_path(path, &format!("selection target cannot be verified: {e}")))
}

fn pointer_target(path: &Path, prefix: &[u8]) -> Result<PathBuf> {
    let entry = identity(path)?.ok_or_else(|| refused_path(path, "selection entry is missing"))?;
    let bytes = entry
        .contents
        .ok_or_else(|| refused_path(path, "selection entry is not a regular file"))?;
    let value = bytes
        .strip_prefix(prefix)
        .and_then(|v| v.strip_suffix(b"\n"))
        .filter(|v| !v.is_empty() && !v.contains(&0))
        .ok_or_else(|| refused_path(path, "selection entry is malformed"))?;
    let target = Path::new(OsStr::from_bytes(value));
    let target = if target.is_absolute() {
        target.to_path_buf()
    } else {
        path.parent().unwrap().join(target)
    };
    Ok(target)
}

fn canonical(path: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(path).map_err(|e| refused_path(path, &e.to_string()))
}

pub(crate) fn refused(detail: &str) -> Error {
    Error::msg(format!("Git selection refused: {detail}"))
}

fn refused_path(path: &Path, detail: &str) -> Error {
    refused(&format!("{}: {detail}", path.display()))
}
