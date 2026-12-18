//! Repository folders selected by leadhand, independent of worktree pointer files.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

use crate::error::{Error, Result};
use crate::state::run_paths;
use crate::store::{state_lock, write_json_atomic};
use crate::wire::{PyMap, PyStr};

pub(super) mod admission;
pub(super) mod creation;

/// All folders Git needs for one working tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tree {
    pub work: PathBuf,
    pub git_dir: PathBuf,
    pub common: PathBuf,
}

impl Tree {
    /// Selects only exact paths recorded by the run, never a pointer in a worker's tree.
    pub fn from_meta(meta: &PyMap<Box<RawValue>>, work: &Path) -> Result<Tree> {
        let path = |key: &str| -> Result<PathBuf> {
            let raw = meta.get(&PyStr::from(key)).ok_or_else(|| {
                Error::msg(format!("run.json: no recorded {key}; start a new run"))
            })?;
            let text: PyStr = serde_json::from_str(raw.get())
                .map_err(|e| Error::msg(format!("run.json: invalid {key}: {e}")))?;
            let path = PathBuf::from(text.to_os()?);
            if !path.is_absolute() {
                return Err(Error::msg(format!("run.json: {key} is not absolute")));
            }
            Ok(path)
        };
        let repo = path("repo")?;
        let common = path("git_common")?;
        if !work.is_absolute() {
            return Err(Error::msg("git: working tree is not absolute"));
        }
        let real_work = std::fs::canonicalize(work)
            .map_err(|e| admission::refused(&format!("{}: {e}", work.display())))?;
        let real_repo = std::fs::canonicalize(&repo)
            .map_err(|e| admission::refused(&format!("{}: {e}", repo.display())))?;
        let git_dir = if real_work == real_repo {
            common.clone()
        } else {
            let dirs = meta
                .get(&PyStr::from("git_dirs"))
                .ok_or_else(|| Error::msg("run.json: no recorded git_dirs; start a new run"))?;
            let dirs: PyMap<PyStr> = serde_json::from_str(dirs.get())
                .map_err(|e| Error::msg(format!("run.json: invalid git_dirs: {e}")))?;
            let mut matching = dirs.0.iter().filter(|(key, _)| {
                key.to_os()
                    .ok()
                    .and_then(|path| std::fs::canonicalize(Path::new(&path)).ok())
                    .as_ref()
                    == Some(&real_work)
            });
            let (_, text) = matching.next().ok_or_else(|| {
                admission::refused(&format!(
                    "{} is not a recorded working tree of this run",
                    work.display()
                ))
            })?;
            if matching.next().is_some() {
                return Err(admission::refused("ambiguous registered working tree"));
            }
            let dir = PathBuf::from(text.to_os()?);
            if !dir.is_absolute() || dir.parent() != Some(common.join("worktrees").as_path()) {
                return Err(Error::msg(
                    "run.json: Git admin folder is not directly in git_common/worktrees",
                ));
            }
            dir
        };
        let tree = Tree {
            work: work.to_path_buf(),
            git_dir,
            common,
        };
        recorded_identity(meta, &real_work)?.check(&tree)?;
        // A main-tree operation may enumerate all of this run's linked trees.
        if real_work == real_repo {
            let dirs: PyMap<PyStr> = meta
                .get(&PyStr::from("git_dirs"))
                .map(|raw| serde_json::from_str(raw.get()))
                .transpose()
                .map_err(|e| Error::msg(format!("run.json: invalid git_dirs: {e}")))?
                .unwrap_or_default();
            for (work, admin) in dirs.0 {
                let work = PathBuf::from(work.to_os()?);
                if std::fs::symlink_metadata(&work)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    // Ordinary worktree enumeration must still report/prune a removed tree.
                    // Direct admission of that missing checkout remains a refusal above.
                    continue;
                }
                let linked = Tree {
                    work: work.clone(),
                    git_dir: PathBuf::from(admin.to_os()?),
                    common: tree.common.clone(),
                };
                recorded_identity(meta, &work)?.check(&linked)?;
            }
        }
        Ok(tree)
    }

    /// Reads a run's selection for standalone helpers and dispatch subprocesses.
    pub fn load(run_dir: &Path, work: &Path) -> Result<Tree> {
        Self::from_meta(&read_meta(run_dir)?, work)
    }

    pub(super) fn has_registration(run_dir: &Path, work: &Path) -> Result<bool> {
        let meta = read_meta(run_dir)?;
        let dirs: PyMap<PyStr> = meta
            .get(&PyStr::from("git_dirs"))
            .map(|raw| serde_json::from_str(raw.get()))
            .transpose()
            .map_err(|e| Error::msg(format!("run.json: invalid git_dirs: {e}")))?
            .unwrap_or_default();
        let real = std::fs::canonicalize(work).ok();
        Ok(dirs.0.iter().any(|(path, _)| {
            path == &PyStr::from_os(work.as_os_str())
                || real.as_ref().is_some_and(|real| {
                    path.to_os()
                        .ok()
                        .and_then(|path| std::fs::canonicalize(Path::new(&path)).ok())
                        .as_ref()
                        == Some(real)
                })
        }))
    }

    /// Only a genuinely absent checkout can have its old registration retired for a
    /// host-created replacement. A present or dangling foreign entry is never overwritten.
    pub(super) fn retire_missing(run_dir: &Path, work: &Path) -> Result<()> {
        let _lock = state_lock(run_dir)?;
        match std::fs::symlink_metadata(work) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return Err(admission::refused("cannot retire a present checkout")),
            Err(e) => return Err(Error::io(work, e)),
        }
        let mut meta = read_meta(run_dir)?;
        let target = crate::pytext::real_path(work);
        for field in ["git_dirs", "git_identities"] {
            let name = PyStr::from(field);
            if let Some(raw) = meta.get(&name) {
                let mut entries: PyMap<Box<RawValue>> = serde_json::from_str(raw.get())
                    .map_err(|e| Error::msg(format!("run.json: invalid {field}: {e}")))?;
                let mut retained = Vec::new();
                for (path, value) in entries.0 {
                    if crate::pytext::real_path(Path::new(&path.to_os()?)) != target {
                        retained.push((path, value));
                    }
                }
                entries.0 = retained;
                let value = serde_json::value::to_raw_value(&entries)
                    .map_err(|e| Error::msg(e.to_string()))?;
                *meta.entry(&name, || unreachable!("field exists")) = value;
            }
        }
        write_json_atomic(&run_paths(run_dir).run_json, &meta)
    }

    /// Register a test fixture's real Git identities without starting a run.
    #[cfg(any(test, feature = "testing"))]
    pub fn record_fixture(run_dir: &Path, main: &Tree, tree: &Tree) -> Result<()> {
        std::fs::create_dir_all(run_dir).map_err(|e| Error::io(run_dir, e))?;
        let _lock = state_lock(run_dir)?;
        let path = run_paths(run_dir).run_json;
        let mut meta = if path.exists() {
            read_meta(run_dir)?
        } else {
            PyMap::default()
        };
        let raw = |value: &PyStr| {
            serde_json::value::to_raw_value(value).map_err(|e| Error::msg(format!("run.json: {e}")))
        };
        let repo = raw(&PyStr::from_os(main.work.as_os_str()))?;
        meta.entry(&PyStr::from("repo"), || repo);
        let common = raw(&PyStr::from_os(main.common.as_os_str()))?;
        meta.entry(&PyStr::from("git_common"), || common);
        let key = PyStr::from("git_dirs");
        let mut dirs: PyMap<PyStr> = meta
            .get(&key)
            .map(|raw| serde_json::from_str(raw.get()))
            .transpose()
            .map_err(|e| Error::msg(e.to_string()))?
            .unwrap_or_default();
        if tree.git_dir != tree.common {
            let work = PyStr::from_os(tree.work.as_os_str());
            let admin = PyStr::from_os(tree.git_dir.as_os_str());
            if let Some(existing) = dirs.get(&work) {
                if existing != &admin {
                    return Err(admission::refused("fixture admin folder disagrees"));
                }
            } else {
                dirs.0.push((work, admin));
            }
        }
        let value =
            serde_json::value::to_raw_value(&dirs).map_err(|e| Error::msg(e.to_string()))?;
        *meta.entry(&key, || {
            serde_json::value::to_raw_value(&dirs).expect("paths serialize")
        }) = value;
        save_identity(&mut meta, main)?;
        save_identity(&mut meta, tree)?;
        write_json_atomic(&path, &meta)
    }

    /// Reads a just-created worktree's gitfile once and atomically records its admin folder.
    /// The caller holds the same re-entrant state lock across worktree creation and this step.
    pub(super) fn register(run_dir: &Path, work: &Path, common: &Path) -> Result<Tree> {
        let _lock = state_lock(run_dir)?;
        let mut meta = read_meta(run_dir)?;
        let existing = Self::from_meta(&meta, work);
        if let Ok(tree) = existing {
            if tree.common != common {
                return Err(Error::msg("run.json: Git common folder changed"));
            }
            return Ok(tree);
        }
        let named: PyStr = meta
            .get(&PyStr::from("git_common"))
            .and_then(|v| serde_json::from_str(v.get()).ok())
            .ok_or_else(|| Error::msg("run.json: no recorded git_common; start a new run"))?;
        if named.to_os()?.as_os_str() != common.as_os_str() {
            return Err(Error::msg("run.json: Git common folder changed"));
        }
        let key = PyStr::from("git_dirs");
        let mut dirs: PyMap<PyStr> = match meta.get(&key) {
            Some(raw) => serde_json::from_str(raw.get())
                .map_err(|e| Error::msg(format!("run.json: invalid git_dirs: {e}")))?,
            None => {
                return Err(Error::msg(
                    "run.json: no recorded git_dirs; start a new run",
                ));
            }
        };
        if dirs.get(&PyStr::from_os(work.as_os_str())).is_some() {
            return Err(Error::msg("run.json: invalid recorded Git admin folder"));
        }
        let gitfile = work.join(".git");
        let bytes = std::fs::read(&gitfile).map_err(|e| Error::io(&gitfile, e))?;
        let target = bytes
            .strip_prefix(b"gitdir: ")
            .and_then(|b| b.strip_suffix(b"\n"))
            .ok_or_else(|| Error::msg("new working tree has no valid gitfile"))?;
        let target = Path::new(OsStr::from_bytes(target));
        let dir = if target.is_absolute() {
            target.to_path_buf()
        } else {
            work.join(target)
        };
        let dir = std::fs::canonicalize(&dir).map_err(|e| Error::io(&dir, e))?;
        if dir.parent() != Some(common.join("worktrees").as_path()) || !dir.is_dir() {
            return Err(Error::msg(
                "new Git admin folder is not directly in git_common/worktrees",
            ));
        }
        let tree = Tree {
            work: work.to_path_buf(),
            git_dir: dir.clone(),
            common: common.to_path_buf(),
        };
        save_identity(&mut meta, &tree)?;
        dirs.0.push((
            PyStr::from_os(work.as_os_str()),
            PyStr::from_os(dir.as_os_str()),
        ));
        *meta.entry(&key, || unreachable!("git_dirs already exists")) =
            serde_json::value::to_raw_value(&dirs)
                .map_err(|e| Error::msg(format!("run.json: {e}")))?;
        write_json_atomic(&run_paths(run_dir).run_json, &meta)?;
        Self::from_meta(&meta, work)
    }
}

fn recorded_identity(meta: &PyMap<Box<RawValue>>, work: &Path) -> Result<admission::Registration> {
    let raw = meta.get(&PyStr::from("git_identities")).ok_or_else(|| {
        admission::refused("run.json has no recorded git_identities; start a new run")
    })?;
    let identities: PyMap<admission::Registration> = serde_json::from_str(raw.get())
        .map_err(|e| admission::refused(&format!("run.json: invalid git_identities: {e}")))?;
    let work = std::fs::canonicalize(work)
        .map_err(|e| admission::refused(&format!("{}: {e}", work.display())))?;
    identities
        .get(&PyStr::from_os(work.as_os_str()))
        .cloned()
        .ok_or_else(|| {
            admission::refused(&format!(
                "{} has no registered Git identity; start a new run",
                work.display()
            ))
        })
}

fn save_identity(meta: &mut PyMap<Box<RawValue>>, tree: &Tree) -> Result<()> {
    let key = PyStr::from("git_identities");
    let mut identities: PyMap<admission::Registration> = meta
        .get(&key)
        .map(|raw| serde_json::from_str(raw.get()))
        .transpose()
        .map_err(|e| admission::refused(&format!("run.json: invalid git_identities: {e}")))?
        .unwrap_or_default();
    let work = std::fs::canonicalize(&tree.work).map_err(|e| Error::io(&tree.work, e))?;
    let entry = PyStr::from_os(work.as_os_str());
    let registration = admission::Registration::capture(tree)?;
    if let Some(existing) = identities.get(&entry) {
        existing.check(tree)?;
    } else {
        identities.0.push((entry, registration));
    }
    *meta.entry(&key, || {
        serde_json::value::to_raw_value(&identities).expect("registration serializes")
    }) = serde_json::value::to_raw_value(&identities)
        .map_err(|e| Error::msg(format!("run.json: {e}")))?;
    Ok(())
}

fn read_meta(run_dir: &Path) -> Result<PyMap<Box<RawValue>>> {
    let path = run_paths(run_dir).run_json;
    let bytes = std::fs::read(&path).map_err(|e| Error::io(&path, e))?;
    let text = std::str::from_utf8(&bytes).map_err(|e| Error::msg(format!("run.json: {e}")))?;
    serde_json::from_str(text).map_err(|e| Error::msg(format!("run.json: {e}")))
}

/// Paths use the same surrogate-escape wire format as every other run path.
pub(crate) mod optional_path {
    use super::*;
    pub fn serialize<S: Serializer>(
        path: &Option<PathBuf>,
        s: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        path.as_ref()
            .map(|p| PyStr::from_os(p.as_os_str()))
            .serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> std::result::Result<Option<PathBuf>, D::Error> {
        Option::<PyStr>::deserialize(d)?
            .map(|p| {
                p.to_os()
                    .map(PathBuf::from)
                    .map_err(serde::de::Error::custom)
            })
            .transpose()
    }
}

pub(crate) mod path_map {
    use super::*;
    pub fn serialize<S: Serializer>(
        paths: &PyMap<PathBuf>,
        s: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        PyMap(
            paths
                .0
                .iter()
                .map(|(k, v)| (k.clone(), PyStr::from_os(v.as_os_str())))
                .collect(),
        )
        .serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> std::result::Result<PyMap<PathBuf>, D::Error> {
        let map = PyMap::<PyStr>::deserialize(d)?;
        map.0
            .into_iter()
            .map(|(k, v)| {
                v.to_os()
                    .map(|v| (k, PathBuf::from(v)))
                    .map_err(serde::de::Error::custom)
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map(PyMap)
    }
}
