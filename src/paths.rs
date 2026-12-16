//! Shared Python-compatible path spellings, with operating-system bytes preserved.
use crate::error::{Error, Result};
use crate::pytext::{abspath, normpath, pure_path, py_float, real_path};
use crate::wire::PyStr;
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::cell::RefCell;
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

// --------------------------------------------------------------------------
// The run folder a call named (D-I1)

/// The run folder a call acts on, resolved once (`resolve`): `real`, its real path, which
/// every filesystem access goes through; `named`, the path the call named it by, as the
/// command's own first step spells it, which is how it is shown and recorded; and `absolute`,
/// that name made absolute (`Path.absolute()`), for what the command shows absolute.
struct Naming {
    real: PathBuf,
    named: PathBuf,
    absolute: PathBuf,
}

thread_local! {
    /// The run folder this thread's call acts on, once `cli::run` has resolved it.
    static NAMING: RefCell<Option<Naming>> = const { RefCell::new(None) };
}

/// Resolve the selected run before the caller check (D-I1). Unlike `real_path`, this must
/// fail on a missing component, a loop or an unreadable link. A partly resolved path could
/// still follow a link after the check. Keep the original spelling for records and output.
pub(crate) fn resolve(
    named: &Path,
    missing: impl FnOnce(&Path) -> Error,
) -> Result<(PathBuf, Resolved)> {
    let absolute = crate::engine::cards::py_absolute(named)?;
    let real = std::fs::canonicalize(&absolute).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => missing(&absolute),
        _ => Error::io(named, e),
    })?;
    let naming = Naming {
        real: real.clone(),
        absolute,
        named: named.to_path_buf(),
    };
    Ok((real, Resolved(NAMING.replace(Some(naming)))))
}

/// What `resolve` returns besides the real folder: dropped, the folder it resolved is no
/// longer the one this thread's call acts on.
pub(crate) struct Resolved(Option<Naming>);

impl Drop for Resolved {
    fn drop(&mut self) {
        NAMING.set(self.0.take());
    }
}

/// `path` as it is shown and recorded: under the real folder of the run this thread's call
/// acts on (`resolve`), it is spelled under the name the call gave that run; any other path
/// is as it is.
pub(crate) fn shown(path: &Path) -> Cow<'_, Path> {
    NAMING.with_borrow(|n| match n {
        Some(n) => moved(path, &n.real, &n.named),
        None => Cow::Borrowed(path),
    })
}

/// `shown`, absolute: under the run's real folder, a path is spelled under the name the call
/// gave the run, made absolute as `Path.absolute()` makes it.
pub(crate) fn shown_absolute(path: &Path) -> Cow<'_, Path> {
    NAMING.with_borrow(|n| match n {
        Some(n) => moved(path, &n.real, &n.absolute),
        None => Cow::Borrowed(path),
    })
}

/// Child processes open these paths. Keep a macOS system link at the root only when
/// every byte after it is the checked path's own. A link below it can move before the
/// runner or Codex opens the file, even when it still resolves to this run at spawn.
pub(crate) fn worker_argument(wd: &Path) -> Cow<'_, Path> {
    #[cfg(target_os = "macos")]
    {
        let named = shown_absolute(wd);
        if wd.as_os_str().as_bytes().strip_prefix(b"/private") == Some(named.as_os_str().as_bytes())
            && [("/tmp", "private/tmp"), ("/var", "private/var")]
                .into_iter()
                .any(|(root, target)| {
                    named.starts_with(root)
                        && std::fs::read_link(root).is_ok_and(|p| p.as_os_str() == target)
                })
        {
            return named;
        }
    }
    Cow::Borrowed(wd)
}

/// The run folder itself, as named by the CLI or saved in a request. Other folders must
/// still pass the ordinary request and session checks, even if they are below the run.
pub(crate) fn reached(path: &Path) -> Cow<'_, Path> {
    NAMING.with_borrow(|n| match n {
        Some(n) if path == n.named || path == n.absolute || path == n.real => {
            Cow::Owned(n.real.clone())
        }
        _ => Cow::Borrowed(path),
    })
}

/// The run in a stored request must still be the run the CLI checked. An older request
/// may have been issued through another alias. Verify that alias before using our own root.
pub(crate) fn request_run(path: &Path) -> Result<PathBuf> {
    NAMING.with_borrow(|n| {
        let Some(n) = n else {
            return Ok(path.to_path_buf());
        };
        if path != n.absolute
            && path != n.real
            && !std::fs::canonicalize(path).is_ok_and(|real| real == n.real)
        {
            return Err(Error::msg(format!(
                "refused: the request's run {} is not {}",
                path.display(),
                n.real.display()
            )));
        }
        Ok(n.real.clone())
    })
}

/// `path`, under the folder `from`, under the folder `to` instead, joined as `pathlib` joins
/// (`.` drops away); as it is when it is under no folder `from`, or `from` is `to`.
fn moved<'p>(path: &'p Path, from: &Path, to: &Path) -> Cow<'p, Path> {
    if from.as_os_str() == to.as_os_str() {
        return Cow::Borrowed(path);
    }
    match path.strip_prefix(from) {
        Ok(rest) if rest.as_os_str().is_empty() => Cow::Owned(to.to_path_buf()),
        Ok(rest) if to == Path::new(".") => Cow::Owned(rest.to_path_buf()),
        Ok(rest) => Cow::Owned(to.join(rest)),
        Err(_) => Cow::Borrowed(path),
    }
}
