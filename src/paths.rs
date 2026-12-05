//! Shared Python-compatible path spellings, with operating-system bytes preserved.
use crate::pytext::{abspath, normpath, pure_path, py_float, real_path};
use crate::wire::PyStr;
use serde_json::value::RawValue;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// `Path(p).name`, of the `pathlib` spelling.
pub(crate) fn py_name(p: &Path) -> OsString {
    let pure = pure_path(p.as_os_str()).into_os_string().into_vec();
    let name = match pure.iter().rposition(|b| *b == b'/') {
        Some(at) => &pure[at + 1..],
        None if pure == b"." => b"",
        None => &pure[..],
    };
    OsString::from_vec(name.to_vec())
}

/// `Path(p).parent`, of the `pathlib` spelling.
pub(crate) fn py_parent(p: &Path) -> PathBuf {
    let pure = pure_path(p.as_os_str()).into_os_string().into_vec();
    let parent = match pure.iter().rposition(|b| *b == b'/') {
        // `/x` and `//x` keep their root; `/` and `//` are their own parent.
        Some(at) if pure[..at].iter().all(|b| *b == b'/') => {
            if pure[at + 1..].is_empty() {
                pure.clone()
            } else {
                pure[..=at].to_vec()
            }
        }
        Some(at) => pure[..at].to_vec(),
        None => b".".to_vec(),
    };
    PathBuf::from(OsString::from_vec(parent))
}

/// `Path(base) / name` for a relative `name`, as `pathlib` spells it (`.` drops away).
pub(crate) fn py_join(base: &Path, name: &str) -> PathBuf {
    let base = pure_path(base.as_os_str());
    if base == Path::new(".") {
        PathBuf::from(name)
    } else {
        base.join(name)
    }
}

/// `str(value)` of a JSON value, for a message: text as it is, `True`/`False`, a number as
/// Python prints it; anything else as its JSON text.
pub(crate) fn py_str_of(raw: &RawValue) -> String {
    let text = raw.get();
    if let Ok(s) = serde_json::from_str::<PyStr>(text) {
        return s.lossy().into_owned();
    }
    match text {
        "true" => "True".into(),
        "false" => "False".into(),
        _ if serde_json::from_str::<i64>(text).is_ok() => text.into(),
        _ => serde_json::from_str::<f64>(text).map_or_else(|_| text.into(), py_float),
    }
}

/// `os.path.relpath(path, start)` of two absolute, normalized paths.
pub(crate) fn relpath(path: &Path, start: &Path) -> PathBuf {
    let parts = |p: &Path| -> Vec<Vec<u8>> {
        p.as_os_str()
            .as_bytes()
            .split(|b| *b == b'/')
            .filter(|c| !c.is_empty())
            .map(<[u8]>::to_vec)
            .collect()
    };
    let (start, path) = (parts(start), parts(path));
    let common = start.iter().zip(&path).take_while(|(a, b)| a == b).count();
    let mut rel: Vec<Vec<u8>> = vec![b"..".to_vec(); start.len() - common];
    rel.extend(path[common..].iter().cloned());
    if rel.is_empty() {
        return PathBuf::from(".");
    }
    PathBuf::from(OsString::from_vec(rel.join(&b'/')))
}

/// Whether `path` lies inside `root` and resolves to itself: neither it nor any folder
/// between `root` and it is a symlink (`gitops.resolves_in_place`, security review M3).
/// `root`'s own location may be one.
pub fn resolves_in_place(root: &Path, path: &Path) -> bool {
    let (Ok(abs_root), Ok(abs_path)) = (abspath(root), abspath(path)) else {
        return false;
    };
    let Ok(rel) = abs_path.strip_prefix(&abs_root) else {
        return false;
    };
    real_path(path) == normpath(real_path(root).join(rel).as_os_str())
}

/// The run's evidence base worktree (`dispatch.base_worktree_path`): `<repo>/.worktrees/
/// <workspace name>--base` when the workspace is a worktree there, else `<repo>/.worktrees/
/// <run dir name>--base` (an in-place run).
pub fn base_worktree_path(repo: &Path, workspace: &Path, run_name: &OsStr) -> PathBuf {
    let worktrees = py_join(repo, ".worktrees");
    // `ws.parent == repo / ".worktrees"`: pathlib compares the spellings (`//x` is not `/x`).
    let name = if py_parent(workspace).as_os_str() == worktrees.as_os_str() {
        py_name(workspace)
    } else {
        run_name.to_os_string()
    };
    let mut base = name;
    base.push("--base");
    worktrees.join(base)
}
