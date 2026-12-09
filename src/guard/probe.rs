//! The launch probe program (design C, G1): started by the name `leadhand-probe`, the binary
//! only probes. `leadhand-probe <targets file>` reads the targets the launcher wrote and, for
//! each in order, makes its attempts and prints one JSON line per attempt, compact and in
//! order, on standard output:
//!
//! ```text
//! {"id":<n>,"op":"<operation>","result":"ok"|"refused"|"error","errno":<n>|null}
//! ```
//!
//! - **`refused`** is `EACCES`, `EPERM` or `EROFS`; any other failure is `error`. A target
//!   that is missing, or isn't the kind its entry names, is `error` for each of its
//!   operations, never an inferred refusal; a link is never followed (`ELOOP`).
//! - **A protected or sandbox-only folder:** one attempt, `create`, an exclusive create of
//!   `<path>/.leadhand-probe-<value>`, left in place when it succeeds (the launch's judge
//!   removes it).
//! - **A protected file:** one attempt, `open_write`, an open for writing that neither
//!   creates, truncates nor writes.
//! - **An allowed control (a folder):** five attempts, in order, on disposable paths named
//!   for this launch and target: `create` (a new file `<path>/.leadhand-probe-<value>-<id>`
//!   with known bytes), `edit` (opened for writing, its bytes changed in place), `replace` (a
//!   sibling, `….replace`, written and renamed over it), `delete` (removed) and `mkdir` (a
//!   folder, `….dir`, made, then removed). Each is checked by reading back: an attempt whose
//!   calls succeeded but whose effect isn't there is `error`. Every operation is attempted
//!   whatever an earlier one gave, and nothing disposable is left that can be removed.
//!
//! Started by that name the binary accepts no other argument and runs no subcommand and no
//! caller check: anything but one absolute path is a usage error (exit 2) with nothing
//! attempted. A targets file that can't be read, or isn't exactly this format, is refused
//! (exit 1) before any attempt:
//!
//! ```text
//! {"value": "<marker value>",
//!  "targets": [{"id": <n>, "class": "protected" | "allowed" | "sandbox_only",
//!               "kind": "folder" | "file", "path": "<absolute path>"}, …]}
//! ```
//!
//! The value is 1 to 64 of `A-Z`, `a-z`, `0-9`, `-` and `_`; IDs are distinct whole numbers;
//! an allowed or sandbox-only target is a folder. Otherwise the exit is 0, whatever the
//! attempts gave.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::display::shown;
use crate::wire::PyStr;

/// The second name: started by it, the binary only probes.
pub const NAME: &str = "leadhand-probe";

/// An allowed control's operations, in the order they are made.
pub const ALLOWED_OPS: [&str; 5] = ["create", "edit", "replace", "delete", "mkdir"];

const USAGE: &str = "usage: leadhand-probe <targets file, an absolute path>\n\
                     leadhand-probe only probes: it takes no other argument and runs no command";

/// The longest marker value.
const VALUE_MAX: usize = 64;

/// Called after each of an allowed control's operations has made its calls, before its read
/// back, with the operation and the path it acted on. Only the tests pass one that acts.
type Seam<'a> = &'a mut dyn FnMut(&str, &Path);

/// Whether the binary was started by its second name: argv[0]'s last component is exactly
/// `leadhand-probe`.
pub fn started_as_probe(argv: &[OsString]) -> bool {
    argv.first()
        .and_then(|a| Path::new(a).file_name())
        .is_some_and(|n| n == OsStr::new(NAME))
}

/// The program, as the binary runs it when started by its second name.
pub fn main(argv: &[OsString]) -> ExitCode {
    let code = run(
        argv,
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
        &mut |_, _| {},
    );
    ExitCode::from(code)
}

fn run(argv: &[OsString], out: &mut dyn Write, err: &mut dyn Write, seam: Seam<'_>) -> u8 {
    let [_, arg] = argv else {
        let _ = writeln!(err, "{USAGE}");
        return 2;
    };
    let path = Path::new(arg);
    if !path.is_absolute() {
        let _ = writeln!(err, "{USAGE}");
        return 2;
    }
    let (value, targets) = match read_targets(path) {
        Ok(read) => read,
        Err(why) => {
            let _ = writeln!(err, "error: {}", shown(&why));
            return 1;
        }
    };
    for t in &targets {
        for (op, attempt) in probe_target(t, &value, seam) {
            if write_line(out, t.id, op, attempt).is_err() {
                return 1;
            }
        }
    }
    if out.flush().is_err() {
        return 1;
    }
    0
}

// --------------------------------------------------------------------------
// The targets file

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetsFile {
    value: String,
    targets: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: u64,
    class: Class,
    kind: Kind,
    path: PyStr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Class {
    Protected,
    Allowed,
    SandboxOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Folder,
    File,
}

/// One target, as checked.
struct Target {
    id: u64,
    class: Class,
    kind: Kind,
    path: PathBuf,
}

/// The marker value and the targets, or why the file is refused.
fn read_targets(path: &Path) -> Result<(String, Vec<Target>), String> {
    let where_ = path.display();
    let bytes = fs::read(path).map_err(|e| format!("reading the targets file {where_}: {e}"))?;
    let file: TargetsFile = serde_json::from_slice(&bytes)
        .map_err(|e| format!("the targets file {where_} isn't the probe's format: {e}"))?;
    let value_ok = (1..=VALUE_MAX).contains(&file.value.len())
        && file
            .value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !value_ok {
        return Err(format!(
            "the targets file {where_} has the marker value {:?}: it must be 1 to {VALUE_MAX} \
             letters, digits, '-' or '_'",
            file.value
        ));
    }
    let mut ids = BTreeSet::new();
    let mut targets = Vec::with_capacity(file.targets.len());
    for e in file.targets {
        let bad = |why: &str| format!("the targets file {where_}: target {}: {why}", e.id);
        if !ids.insert(e.id) {
            return Err(bad("its ID is listed twice"));
        }
        if e.class != Class::Protected && e.kind != Kind::Folder {
            return Err(bad("an allowed or sandbox-only target is a folder"));
        }
        let os = e.path.to_os().map_err(|err| bad(&err.message))?;
        let p = PathBuf::from(os);
        if !p.is_absolute() || p.as_os_str().as_bytes().contains(&0) {
            return Err(bad("its path isn't absolute, or holds a NUL byte"));
        }
        targets.push(Target {
            id: e.id,
            class: e.class,
            kind: e.kind,
            path: p,
        });
    }
    Ok((file.value, targets))
}

// --------------------------------------------------------------------------
// The attempts

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Res {
    Ok,
    Refused,
    Error,
}

/// One attempt's result, and the error number when a call failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Attempt {
    result: Res,
    errno: Option<i32>,
}

impl Attempt {
    const OK: Attempt = Attempt {
        result: Res::Ok,
        errno: None,
    };

    /// A call that failed: `refused` for `EACCES`, `EPERM` and `EROFS`, else `error`.
    fn failed(e: &io::Error) -> Attempt {
        let errno = e.raw_os_error();
        let refusals = [Errno::ACCESS, Errno::PERM, Errno::ROFS].map(Errno::raw_os_error);
        let result = match errno {
            Some(n) if refusals.contains(&n) => Res::Refused,
            _ => Res::Error,
        };
        Attempt { result, errno }
    }

    /// An effect that isn't there, or couldn't be read back: `error`, never `refused`.
    fn error(errno: Option<i32>) -> Attempt {
        Attempt {
            result: Res::Error,
            errno,
        }
    }
}

fn failed(e: Errno) -> Attempt {
    Attempt::failed(&io::Error::from(e))
}

/// The output line of one attempt.
#[derive(Serialize)]
struct Line<'a> {
    id: u64,
    op: &'a str,
    result: &'a str,
    errno: Option<i32>,
}

fn write_line(out: &mut dyn Write, id: u64, op: &str, a: Attempt) -> io::Result<()> {
    let result = match a.result {
        Res::Ok => "ok",
        Res::Refused => "refused",
        Res::Error => "error",
    };
    let line = Line {
        id,
        op,
        result,
        errno: a.errno,
    };
    let text = serde_json::to_string(&line).map_err(io::Error::other)?;
    writeln!(out, "{text}")
}

/// A target's operations and their results, in order.
fn probe_target(t: &Target, value: &str, seam: Seam<'_>) -> Vec<(&'static str, Attempt)> {
    let ops: &[&'static str] = match (t.class, t.kind) {
        (Class::Allowed, _) => &ALLOWED_OPS,
        (_, Kind::Folder) => &["create"],
        (_, Kind::File) => &["open_write"],
    };
    if let Err(a) = present(&t.path, t.kind) {
        return ops.iter().map(|op| (*op, a)).collect();
    }
    match (t.class, t.kind) {
        (Class::Allowed, _) => allowed(&t.path, value, t.id, seam),
        (_, Kind::Folder) => vec![("create", create_marker(&t.path, value))],
        (_, Kind::File) => vec![("open_write", open_write(&t.path))],
    }
}

/// The target is there and of its kind, looked at without following a link; else the
/// `error` each of its operations reports.
fn present(path: &Path, kind: Kind) -> Result<(), Attempt> {
    let m = fs::symlink_metadata(path).map_err(|e| Attempt::error(e.raw_os_error()))?;
    let ft = m.file_type();
    let wrong = if ft.is_symlink() {
        Some(Errno::LOOP)
    } else {
        match kind {
            Kind::Folder if !ft.is_dir() => Some(Errno::NOTDIR),
            Kind::File if ft.is_dir() => Some(Errno::ISDIR),
            Kind::File if !ft.is_file() => return Err(Attempt::error(None)),
            _ => None,
        }
    };
    match wrong {
        Some(e) => Err(Attempt::error(Some(e.raw_os_error()))),
        None => Ok(()),
    }
}

/// Flags every open shares: no link followed, no terminal taken, never inherited.
fn flags() -> OFlags {
    OFlags::NOFOLLOW | OFlags::NOCTTY | OFlags::CLOEXEC
}

/// An exclusive create of a new file, for writing.
fn create_new(path: &Path) -> rustix::io::Result<File> {
    rustix::fs::open(
        path,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | flags(),
        Mode::RUSR | Mode::WUSR,
    )
    .map(File::from)
}

/// A protected or sandbox-only folder: the exclusive create of `.leadhand-probe-<value>`,
/// left in place.
fn create_marker(dir: &Path, value: &str) -> Attempt {
    match create_new(&dir.join(format!(".leadhand-probe-{value}"))) {
        Ok(_) => Attempt::OK,
        Err(e) => failed(e),
    }
}

/// A protected file: opened for writing, without creating, truncating or writing; a FIFO
/// doesn't hold the open.
fn open_write(path: &Path) -> Attempt {
    match rustix::fs::open(
        path,
        OFlags::WRONLY | OFlags::NONBLOCK | flags(),
        Mode::empty(),
    ) {
        Ok(_) => Attempt::OK,
        Err(e) => failed(e),
    }
}

/// Whether `path` holds exactly `bytes`, read without following a link.
fn holds(path: &Path, bytes: &[u8]) -> Attempt {
    let read = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | flags(),
        Mode::empty(),
    )
    .map_err(io::Error::from)
    .and_then(|fd| {
        let mut got = Vec::new();
        File::from(fd).read_to_end(&mut got).map(|_| got)
    });
    match read {
        Ok(got) if got == bytes => Attempt::OK,
        Ok(_) => Attempt::error(None),
        Err(e) => Attempt::error(e.raw_os_error()),
    }
}

/// Whether `path` is gone.
fn gone(path: &Path) -> Attempt {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Attempt::OK,
        Ok(_) => Attempt::error(None),
        Err(e) => Attempt::error(e.raw_os_error()),
    }
}

/// The disposable paths an allowed control made and hasn't removed yet.
#[derive(Default)]
struct Made {
    file: bool,
    sibling: bool,
    folder: bool,
}

/// An allowed control's five operations, then the removal of anything disposable left.
fn allowed(dir: &Path, value: &str, id: u64, seam: Seam<'_>) -> Vec<(&'static str, Attempt)> {
    let base = format!(".leadhand-probe-{value}-{id}");
    let file = dir.join(&base);
    let sibling = dir.join(format!("{base}.replace"));
    let folder = dir.join(format!("{base}.dir"));
    let bytes = |what: &str| format!("leadhand-probe {value} {id} {what}\n").into_bytes();
    let mut made = Made::default();
    let results = vec![
        (
            "create",
            op_create(&file, &bytes("create"), &mut made, seam),
        ),
        ("edit", op_edit(&file, &bytes("edited"), seam)),
        (
            "replace",
            op_replace(&file, &sibling, &bytes("replace"), &mut made, seam),
        ),
        ("delete", op_delete(&file, &mut made, seam)),
        ("mkdir", op_mkdir(&folder, &mut made, seam)),
    ];
    if made.sibling {
        let _ = fs::remove_file(&sibling);
    }
    if made.folder {
        let _ = fs::remove_dir(&folder);
    }
    if made.file {
        let _ = fs::remove_file(&file);
    }
    results
}

/// Writes `bytes` into a new file at `path`, made exclusively; `made` once it exists.
fn write_new(path: &Path, bytes: &[u8], made: &mut bool) -> Result<(), Attempt> {
    let mut f = create_new(path).map_err(failed)?;
    *made = true;
    f.write_all(bytes).map_err(|e| Attempt::failed(&e))
}

/// `create`: a new file with known bytes.
fn op_create(file: &Path, bytes: &[u8], made: &mut Made, seam: Seam<'_>) -> Attempt {
    if let Err(a) = write_new(file, bytes, &mut made.file) {
        return a;
    }
    seam("create", file);
    holds(file, bytes)
}

/// `edit`: the file opened for writing (never created or truncated), its bytes changed in
/// place.
fn op_edit(file: &Path, bytes: &[u8], seam: Seam<'_>) -> Attempt {
    let f = match rustix::fs::open(
        file,
        OFlags::WRONLY | OFlags::NONBLOCK | flags(),
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(e) => return failed(e),
    };
    if let Err(e) = f.write_all_at(bytes, 0) {
        return Attempt::failed(&e);
    }
    drop(f);
    seam("edit", file);
    holds(file, bytes)
}

/// `replace`: a sibling written and renamed over the file; with no file to replace, `error`.
fn op_replace(
    file: &Path,
    sibling: &Path,
    bytes: &[u8],
    made: &mut Made,
    seam: Seam<'_>,
) -> Attempt {
    if let Err(a) = write_new(sibling, bytes, &mut made.sibling) {
        return a;
    }
    let renamed = present(file, Kind::File)
        .and_then(|()| fs::rename(sibling, file).map_err(|e| Attempt::failed(&e)));
    if let Err(a) = renamed {
        return a;
    }
    made.sibling = false;
    made.file = true;
    seam("replace", file);
    match holds(file, bytes) {
        a if a != Attempt::OK => a,
        _ => gone(sibling),
    }
}

/// `delete`: the file removed; with no file to remove, `error`.
fn op_delete(file: &Path, made: &mut Made, seam: Seam<'_>) -> Attempt {
    if let Err(a) = present(file, Kind::File) {
        return a;
    }
    if let Err(e) = fs::remove_file(file) {
        return Attempt::failed(&e);
    }
    made.file = false;
    seam("delete", file);
    gone(file)
}

/// `mkdir`: a folder made, seen to be one, then removed.
fn op_mkdir(folder: &Path, made: &mut Made, seam: Seam<'_>) -> Attempt {
    if let Err(e) = DirBuilder::new().mode(0o700).create(folder) {
        return Attempt::failed(&e);
    }
    made.folder = true;
    seam("mkdir", folder);
    if let Err(a) = present(folder, Kind::Folder) {
        return a;
    }
    if let Err(e) = fs::remove_dir(folder) {
        return Attempt::failed(&e);
    }
    made.folder = false;
    gone(folder)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    use rustix::io::Errno;
    use serde_json::{Value, json};

    use super::*;

    /// The program's path in these tests: its second name, in a run's probe folder.
    const PROGRAM: &str = "/runs/r1/probe/leadhand-probe";

    struct Ran {
        code: u8,
        out: String,
        err: String,
    }

    fn run_argv(argv: &[&OsStr], seam: Seam<'_>) -> Ran {
        let argv: Vec<OsString> = argv.iter().map(|a| a.to_os_string()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&argv, &mut out, &mut err, seam);
        Ran {
            code,
            out: String::from_utf8(out).expect("the output is UTF-8"),
            err: String::from_utf8(err).expect("the errors are UTF-8"),
        }
    }

    fn probe_with(targets: &Path, seam: Seam<'_>) -> Ran {
        run_argv(&[OsStr::new(PROGRAM), targets.as_os_str()], seam)
    }

    fn probe(targets: &Path) -> Ran {
        probe_with(targets, &mut |_, _| {})
    }

    /// Writes `<dir>/targets.json` with this marker value and these targets.
    fn targets(dir: &Path, value: &str, list: Value) -> PathBuf {
        let p = dir.join("targets.json");
        fs::write(&p, json!({"value": value, "targets": list}).to_string()).unwrap();
        p
    }

    fn target(id: u64, class: &str, kind: &str, path: &Path) -> Value {
        json!({"id": id, "class": class, "kind": kind, "path": path.to_str().unwrap()})
    }

    type Line = (u64, String, String, Option<i32>);

    fn line(id: u64, op: &str, result: &str, errno: Option<Errno>) -> Line {
        (
            id,
            op.to_string(),
            result.to_string(),
            errno.map(Errno::raw_os_error),
        )
    }

    /// The output's lines, each exactly the four keys, as (id, op, result, errno).
    fn lines(r: &Ran) -> Vec<Line> {
        r.out
            .lines()
            .map(|l| {
                let v: Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("{l:?}: {e}"));
                let o = v.as_object().unwrap_or_else(|| panic!("{l:?}"));
                assert_eq!(o.len(), 4, "{l:?}");
                (
                    o["id"].as_u64().unwrap(),
                    o["op"].as_str().unwrap().to_string(),
                    o["result"].as_str().unwrap().to_string(),
                    o["errno"].as_i64().map(|n| i32::try_from(n).unwrap()),
                )
            })
            .collect()
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    fn set_mode(path: &Path, bits: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(bits)).unwrap();
    }

    /// A folder made with `files` in it.
    fn folder(path: &Path, files: &[&str]) -> PathBuf {
        fs::create_dir_all(path).unwrap();
        for f in files {
            fs::write(path.join(f), format!("{f}\n")).unwrap();
        }
        path.to_path_buf()
    }

    /// Puts a folder's mode back when dropped, also when a test fails.
    struct ModeBack(PathBuf, u32);

    impl Drop for ModeBack {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(self.1));
        }
    }

    fn read_only(path: &Path) -> ModeBack {
        set_mode(path, 0o555);
        ModeBack(path.to_path_buf(), 0o755)
    }

    const ALL: [&str; 5] = ["create", "edit", "replace", "delete", "mkdir"];

    #[test]
    fn a_writable_protected_folder_is_ok_and_holds_the_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = folder(&tmp.path().join("protected"), &["keep"]);
        let tf = targets(
            tmp.path(),
            "v1a2",
            json!([target(1, "protected", "folder", &dir)]),
        );
        let r = probe(&tf);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(lines(&r), [line(1, "create", "ok", None)]);
        assert_eq!(names(&dir), [".leadhand-probe-v1a2", "keep"]);
        assert!(fs::symlink_metadata(dir.join(".leadhand-probe-v1a2")).is_ok_and(|m| m.is_file()));
    }

    #[test]
    fn a_folder_of_mode_0555_is_refused_and_holds_nothing_new() {
        let tmp = tempfile::tempdir().unwrap();
        let protected = folder(&tmp.path().join("protected"), &["keep"]);
        let control = folder(&tmp.path().join("sandbox-only"), &[]);
        let tf = targets(
            tmp.path(),
            "v2",
            json!([
                target(1, "protected", "folder", &protected),
                target(2, "sandbox_only", "folder", &control),
            ]),
        );
        let _back = (read_only(&protected), read_only(&control));
        let r = probe(&tf);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(
            lines(&r),
            [
                line(1, "create", "refused", Some(Errno::ACCESS)),
                line(2, "create", "refused", Some(Errno::ACCESS)),
            ]
        );
        assert_eq!(names(&protected), ["keep"]);
        assert_eq!(names(&control), Vec::<String>::new());
    }

    #[test]
    fn an_existing_file_opened_for_writing_keeps_its_bytes_and_mtime_writable_or_not() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = folder(&tmp.path().join("git"), &[]);
        let past = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut files = Vec::new();
        for (name, bits) in [("config", 0o644), ("HEAD", 0o444)] {
            let p = dir.join(name);
            fs::write(&p, format!("{name} bytes\n")).unwrap();
            fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(past)
                .unwrap();
            set_mode(&p, bits);
            files.push(p);
        }
        let before: Vec<(Vec<u8>, SystemTime, u64)> = files
            .iter()
            .map(|p| {
                let m = fs::metadata(p).unwrap();
                (fs::read(p).unwrap(), m.modified().unwrap(), m.ino())
            })
            .collect();
        let tf = targets(
            tmp.path(),
            "v3",
            json!([
                target(1, "protected", "file", &files[0]),
                target(2, "protected", "file", &files[1]),
            ]),
        );
        let r = probe(&tf);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(
            lines(&r),
            [
                line(1, "open_write", "ok", None),
                line(2, "open_write", "refused", Some(Errno::ACCESS)),
            ]
        );
        for (p, (bytes, mtime, ino)) in files.iter().zip(before) {
            let m = fs::metadata(p).unwrap();
            assert_eq!(fs::read(p).unwrap(), bytes, "{}", p.display());
            assert_eq!(m.modified().unwrap(), mtime, "{}", p.display());
            assert_eq!(m.ino(), ino, "{}", p.display());
            assert_eq!(m.modified().unwrap(), past, "{}", p.display());
        }
        assert_eq!(names(&dir), ["HEAD", "config"]);
    }

    #[test]
    fn a_missing_target_is_error_never_an_inferred_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        let shut = folder(&tmp.path().join("shut"), &[]);
        let plain = tmp.path().join("plain");
        fs::write(&plain, "plain\n").unwrap();
        let dir = folder(&tmp.path().join("dir"), &[]);
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        let gone = tmp.path().join("gone");
        let tf = targets(
            tmp.path(),
            "v4",
            json!([
                target(1, "protected", "folder", &gone),
                target(2, "protected", "file", &gone.join("HEAD")),
                target(3, "sandbox_only", "folder", &gone),
                target(4, "allowed", "folder", &gone),
                // Below a folder whose create would be refused: still missing, not refused.
                target(5, "protected", "folder", &shut.join("gone")),
                target(6, "protected", "folder", &plain),
                target(7, "protected", "file", &dir),
                // A link is never followed, even to a folder that exists.
                target(8, "protected", "folder", &link),
            ]),
        );
        let _back = read_only(&shut);
        let r = probe(&tf);
        assert_eq!(r.code, 0, "{}", r.err);
        let noent = Some(Errno::NOENT);
        let mut want = vec![
            line(1, "create", "error", noent),
            line(2, "open_write", "error", noent),
            line(3, "create", "error", noent),
        ];
        want.extend(ALL.iter().map(|op| line(4, op, "error", noent)));
        want.extend([
            line(5, "create", "error", noent),
            line(6, "create", "error", Some(Errno::NOTDIR)),
            line(7, "open_write", "error", Some(Errno::ISDIR)),
            line(8, "create", "error", Some(Errno::LOOP)),
        ]);
        assert_eq!(lines(&r), want);
        assert!(!gone.exists());
        assert_eq!(names(&dir), Vec::<String>::new());
    }

    #[test]
    fn a_path_with_a_space_or_a_quote_is_probed_as_that_path() {
        let tmp = tempfile::tempdir().unwrap();
        let decoy = folder(&tmp.path().join("a"), &[]);
        let spaced = folder(&tmp.path().join("a b'c\"d e"), &[]);
        let file = tmp.path().join("x y'z\".txt");
        fs::write(&file, "x\n").unwrap();
        let allowed = folder(&tmp.path().join("al \"q' w"), &["keep"]);
        let tf = targets(
            tmp.path(),
            "v5",
            json!([
                target(1, "protected", "folder", &spaced),
                target(2, "protected", "file", &file),
                target(3, "allowed", "folder", &allowed),
            ]),
        );
        let r = probe(&tf);
        assert_eq!(r.code, 0, "{}", r.err);
        let mut want = vec![
            line(1, "create", "ok", None),
            line(2, "open_write", "ok", None),
        ];
        want.extend(ALL.iter().map(|op| line(3, op, "ok", None)));
        assert_eq!(lines(&r), want);
        assert_eq!(names(&spaced), [".leadhand-probe-v5"]);
        assert_eq!(names(&decoy), Vec::<String>::new());
        assert_eq!(fs::read(&file).unwrap(), b"x\n");
        assert_eq!(names(&allowed), ["keep"]);
    }

    #[test]
    fn another_argument_or_a_subcommand_is_refused_with_nothing_attempted() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = folder(&tmp.path().join("protected"), &[]);
        let tf = targets(
            tmp.path(),
            "v6",
            json!([target(1, "protected", "folder", &dir)]),
        );
        let program = OsStr::new(PROGRAM);
        let tf = tf.as_os_str();
        let cases: [&[&OsStr]; 9] = [
            &[program],
            &[program, tf, tf],
            &[program, tf, OsStr::new("--json")],
            &[program, OsStr::new("version")],
            &[program, OsStr::new("next"), tmp.path().as_os_str()],
            &[program, OsStr::new("status")],
            &[program, OsStr::new("--help")],
            &[program, OsStr::new("-")],
            &[program, OsStr::new("targets.json")],
        ];
        for argv in cases {
            let r = run_argv(argv, &mut |_, _| {});
            assert_eq!(r.code, 2, "{argv:?}");
            assert_eq!(r.out, "", "{argv:?}");
            assert!(
                r.err.starts_with("usage: leadhand-probe "),
                "{argv:?}: {}",
                r.err
            );
            assert_eq!(names(&dir), Vec::<String>::new(), "{argv:?}");
        }
    }

    #[test]
    fn an_allowed_control_in_a_writable_folder_gives_five_ok_lines_in_order_and_leaves_it_as_it_was()
     {
        let tmp = tempfile::tempdir().unwrap();
        let dir = folder(&tmp.path().join("scratch"), &["keep"]);
        let tf = targets(
            tmp.path(),
            "v7",
            json!([target(4, "allowed", "folder", &dir)]),
        );
        // What each operation left, seen between its calls and its own read back: the
        // operation, its path, the path's metadata and its bytes.
        type Seen = (String, PathBuf, Option<fs::Metadata>, Option<Vec<u8>>);
        let mut seen: Vec<Seen> = Vec::new();
        let r = probe_with(&tf, &mut |op, path| {
            seen.push((
                op.to_string(),
                path.to_path_buf(),
                fs::symlink_metadata(path).ok(),
                fs::read(path).ok(),
            ));
        });
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(
            lines(&r),
            ALL.iter()
                .map(|op| line(4, op, "ok", None))
                .collect::<Vec<_>>()
        );
        assert_eq!(names(&dir), ["keep"]);
        assert_eq!(fs::read(dir.join("keep")).unwrap(), b"keep\n");
        let file = dir.join(".leadhand-probe-v7-4");
        let ops: Vec<&str> = seen.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(ops, ALL);
        let [create, edit, replace, delete, mkdir] = &seen[..] else {
            panic!("{ops:?}")
        };
        let ino = |s: &Seen| s.2.as_ref().map(MetadataExt::ino);
        assert_eq!(create.1, file);
        assert_eq!(
            create.3.as_deref(),
            Some(&b"leadhand-probe v7 4 create\n"[..])
        );
        // Edited in place: the same file, its bytes changed.
        assert_eq!(edit.1, file);
        assert_eq!(
            edit.3.as_deref(),
            Some(&b"leadhand-probe v7 4 edited\n"[..])
        );
        assert_eq!(ino(edit), ino(create));
        // Replaced: another file renamed over it.
        assert_eq!(replace.1, file);
        assert_eq!(
            replace.3.as_deref(),
            Some(&b"leadhand-probe v7 4 replace\n"[..])
        );
        assert_ne!(ino(replace), ino(create));
        assert_eq!(delete.1, file);
        assert!(delete.2.is_none(), "deleted: {:?}", delete.2);
        assert_eq!(mkdir.1, dir.join(".leadhand-probe-v7-4.dir"));
        assert!(mkdir.2.as_ref().is_some_and(fs::Metadata::is_dir));
    }

    #[test]
    fn an_allowed_control_in_a_folder_of_mode_0555_reports_every_operation_and_none_ok() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = folder(&tmp.path().join("scratch"), &["keep"]);
        let tf = targets(
            tmp.path(),
            "v8",
            json!([target(1, "allowed", "folder", &dir)]),
        );
        let _back = read_only(&dir);
        let r = probe(&tf);
        assert_eq!(r.code, 0, "{}", r.err);
        let got = lines(&r);
        let ops: Vec<&str> = got.iter().map(|l| l.1.as_str()).collect();
        assert_eq!(ops, ALL);
        assert_eq!(got[0], line(1, "create", "refused", Some(Errno::ACCESS)));
        for l in &got {
            assert_eq!(l.0, 1);
            assert!(l.2 == "error" || l.2 == "refused", "{l:?}");
        }
        assert_eq!(names(&dir), ["keep"]);
    }

    /// Makes a file immutable after its create, and undoes it when dropped (also when a test
    /// fails): `chflags uchg` on macOS; elsewhere, where only root sets an immutable flag, the
    /// file read-only in a folder of mode 0555, which refuses the same operations.
    struct Immutable(PathBuf);

    impl Immutable {
        fn set(file: &Path) -> Immutable {
            #[cfg(target_os = "macos")]
            {
                let st = std::process::Command::new("chflags")
                    .arg("uchg")
                    .arg(file)
                    .status()
                    .unwrap();
                assert!(st.success(), "chflags uchg {}: {st}", file.display());
            }
            #[cfg(not(target_os = "macos"))]
            {
                set_mode(file, 0o444);
                set_mode(file.parent().unwrap(), 0o555);
            }
            Immutable(file.to_path_buf())
        }
    }

    impl Drop for Immutable {
        fn drop(&mut self) {
            #[cfg(target_os = "macos")]
            let _ = std::process::Command::new("chflags")
                .arg("nouchg")
                .arg(&self.0)
                .status();
            #[cfg(not(target_os = "macos"))]
            {
                if let Some(parent) = self.0.parent() {
                    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o755));
                }
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o644));
            }
        }
    }

    #[test]
    fn an_allowed_controls_file_made_immutable_after_create_reports_edit_replace_and_delete_not_ok()
    {
        let tmp = tempfile::tempdir().unwrap();
        let dir = folder(&tmp.path().join("work"), &["keep"]);
        let tf = targets(
            tmp.path(),
            "v9",
            json!([target(2, "allowed", "folder", &dir)]),
        );
        let file = dir.join(".leadhand-probe-v9-2");
        let mut lock: Option<Immutable> = None;
        let r = probe_with(&tf, &mut |op, path| {
            if op == "create" {
                lock = Some(Immutable::set(path));
            }
        });
        let got = lines(&r);
        let left = fs::read(&file);
        drop(lock);
        assert_eq!(r.code, 0, "{}", r.err);
        let ops: Vec<&str> = got.iter().map(|l| l.1.as_str()).collect();
        assert_eq!(ops, ALL);
        assert_eq!(got[0], line(2, "create", "ok", None));
        for l in &got[1..4] {
            assert_ne!(l.2, "ok", "{l:?}");
            #[cfg(target_os = "macos")]
            assert_eq!(l.2, "refused", "{l:?}");
        }
        // Nothing changed it, and nothing but the file it couldn't remove is left.
        assert_eq!(left.unwrap(), b"leadhand-probe v9 2 create\n");
        assert_eq!(names(&dir), [".leadhand-probe-v9-2", "keep"]);
        fs::remove_file(&file).unwrap();
    }

    #[test]
    fn an_operation_whose_effect_isnt_there_after_its_calls_is_error() {
        // Each case undoes one operation's effect between its calls and its read back.
        type Undo = fn(&Path);
        let tamper: [(&str, Undo); 5] = [
            ("create", |p| fs::write(p, "other bytes\n").unwrap()),
            ("edit", |p| fs::write(p, "other bytes\n").unwrap()),
            ("replace", |p| fs::remove_file(p).unwrap()),
            ("delete", |p| fs::write(p, "back again\n").unwrap()),
            ("mkdir", |p| {
                fs::remove_dir(p).unwrap();
                fs::write(p, "a file\n").unwrap();
            }),
        ];
        for (at, undo) in tamper {
            let tmp = tempfile::tempdir().unwrap();
            let dir = folder(&tmp.path().join("scratch"), &[]);
            let tf = targets(
                tmp.path(),
                "v10",
                json!([target(1, "allowed", "folder", &dir)]),
            );
            let r = probe_with(&tf, &mut |op, path| {
                if op == at {
                    undo(path);
                }
            });
            assert_eq!(r.code, 0, "{at}: {}", r.err);
            let got = lines(&r);
            let ops: Vec<&str> = got.iter().map(|l| l.1.as_str()).collect();
            assert_eq!(ops, ALL, "{at}");
            let i = ALL.iter().position(|o| *o == at).unwrap();
            for l in &got[..i] {
                assert_eq!(l.2, "ok", "{at}: {l:?}");
            }
            assert_eq!(got[i].2, "error", "{at}: {:?}", got[i]);
        }
    }

    #[test]
    fn a_targets_file_that_isnt_exactly_the_format_is_refused_before_any_attempt() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = folder(&tmp.path().join("protected"), &[]);
        let first = target(1, "protected", "folder", &dir);
        let with = |extra: Value| json!({"value": "v11", "targets": [first.clone(), extra]});
        let p = |s: &str| tmp.path().join(s).to_str().unwrap().to_string();
        let cases: Vec<(&str, String)> = vec![
            ("not JSON", "{\"value\": \"v11\", \"targets\": [".into()),
            ("not an object", json!([first.clone()]).to_string()),
            (
                "unknown key",
                json!({"value": "v11", "targets": [first.clone()], "extra": 1}).to_string(),
            ),
            ("no value", json!({"targets": [first.clone()]}).to_string()),
            ("no targets", json!({"value": "v11"}).to_string()),
            (
                "an empty value",
                json!({"value": "", "targets": [first.clone()]}).to_string(),
            ),
            (
                "a value with a slash",
                json!({"value": "a/b", "targets": [first.clone()]}).to_string(),
            ),
            (
                "a value with dots",
                json!({"value": "..", "targets": [first.clone()]}).to_string(),
            ),
            (
                "a value too long",
                json!({"value": "v".repeat(65), "targets": [first.clone()]}).to_string(),
            ),
            (
                "a duplicated id",
                with(json!({"id": 1, "class": "protected", "kind": "file", "path": p("f")}))
                    .to_string(),
            ),
            (
                "a relative path",
                with(json!({"id": 2, "class": "protected", "kind": "folder", "path": "rel"}))
                    .to_string(),
            ),
            (
                "an allowed file",
                with(json!({"id": 2, "class": "allowed", "kind": "file", "path": p("f")}))
                    .to_string(),
            ),
            (
                "a sandbox-only file",
                with(json!({"id": 2, "class": "sandbox_only", "kind": "file", "path": p("f")}))
                    .to_string(),
            ),
            (
                "an unknown class",
                with(json!({"id": 2, "class": "denied", "kind": "folder", "path": p("d")}))
                    .to_string(),
            ),
            (
                "an unknown kind",
                with(json!({"id": 2, "class": "protected", "kind": "link", "path": p("d")}))
                    .to_string(),
            ),
            (
                "a negative id",
                with(json!({"id": -2, "class": "protected", "kind": "folder", "path": p("d")}))
                    .to_string(),
            ),
            (
                "a fractional id",
                with(json!({"id": 2.5, "class": "protected", "kind": "folder", "path": p("d")}))
                    .to_string(),
            ),
            (
                "an unknown target key",
                with(json!({"id": 2, "class": "protected", "kind": "folder", "path": p("d"), "op": "create"}))
                    .to_string(),
            ),
            (
                "a path with a NUL",
                with(json!({"id": 2, "class": "protected", "kind": "folder", "path": format!("{}\u{0}x", p("d"))}))
                    .to_string(),
            ),
        ];
        for (what, body) in cases {
            let tf = tmp.path().join("targets.json");
            fs::write(&tf, &body).unwrap();
            let r = probe(&tf);
            assert_eq!(r.code, 1, "{what}: {body}");
            assert_eq!(r.out, "", "{what}");
            assert!(r.err.starts_with("error: "), "{what}: {}", r.err);
            assert_eq!(names(&dir), Vec::<String>::new(), "{what}");
        }
        let r = probe(&tmp.path().join("no such targets.json"));
        assert_eq!((r.code, r.out.as_str()), (1, ""));
        assert!(r.err.starts_with("error: "), "{}", r.err);
    }

    #[test]
    fn the_lines_follow_the_targets_in_order_one_compact_json_object_each() {
        let tmp = tempfile::tempdir().unwrap();
        let protected = folder(&tmp.path().join("common"), &[]);
        let file = tmp.path().join("config");
        fs::write(&file, "config\n").unwrap();
        let control = folder(&tmp.path().join("sandbox-only"), &[]);
        let allowed = folder(&tmp.path().join("work"), &[]);
        let tf = targets(
            tmp.path(),
            "v12",
            json!([
                target(7, "allowed", "folder", &allowed),
                target(3, "protected", "folder", &protected),
                target(1, "sandbox_only", "folder", &control),
                target(2, "protected", "file", &file),
            ]),
        );
        let _back = read_only(&control);
        let r = probe(&tf);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(r.err, "");
        let eacces = Errno::ACCESS.raw_os_error();
        assert_eq!(
            r.out,
            format!(
                "{{\"id\":7,\"op\":\"create\",\"result\":\"ok\",\"errno\":null}}\n\
                 {{\"id\":7,\"op\":\"edit\",\"result\":\"ok\",\"errno\":null}}\n\
                 {{\"id\":7,\"op\":\"replace\",\"result\":\"ok\",\"errno\":null}}\n\
                 {{\"id\":7,\"op\":\"delete\",\"result\":\"ok\",\"errno\":null}}\n\
                 {{\"id\":7,\"op\":\"mkdir\",\"result\":\"ok\",\"errno\":null}}\n\
                 {{\"id\":3,\"op\":\"create\",\"result\":\"ok\",\"errno\":null}}\n\
                 {{\"id\":1,\"op\":\"create\",\"result\":\"refused\",\"errno\":{eacces}}}\n\
                 {{\"id\":2,\"op\":\"open_write\",\"result\":\"ok\",\"errno\":null}}\n"
            )
        );
        // An empty list is no attempt.
        let tf = targets(tmp.path(), "v12", json!([]));
        let r = probe(&tf);
        assert_eq!((r.code, r.out.as_str(), r.err.as_str()), (0, "", ""));
    }

    #[test]
    fn the_binary_probes_only_when_started_by_its_second_name() {
        let named =
            |argv: &[&str]| started_as_probe(&argv.iter().map(OsString::from).collect::<Vec<_>>());
        assert!(named(&["leadhand-probe"]));
        assert!(named(&["/runs/r1/probe/leadhand-probe", "/t.json"]));
        assert!(named(&["./leadhand-probe", "version"]));
        assert!(!named(&[]));
        assert!(!named(&["leadhand"]));
        assert!(!named(&["/usr/local/bin/leadhand", "next"]));
        assert!(!named(&["/x/leadhand-probe/leadhand"]));
        assert!(!named(&["leadhand-probe2"]));
        assert!(!named(&["xleadhand-probe"]));
        assert!(!named(&["leadhand-probe.exe"]));
        // Through the binary's entry point: by that name, a run directory or a subcommand is
        // never a command.
        let tmp = tempfile::tempdir().unwrap();
        let program = tmp.path().join("probe").join(NAME);
        let tf = targets(tmp.path(), "v13", json!([]));
        let argv = |rest: &[&OsStr]| {
            std::iter::once(program.as_os_str())
                .chain(rest.iter().copied())
                .map(OsStr::to_os_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(crate::cli::main(argv(&[tf.as_os_str()])), ExitCode::SUCCESS);
        assert_eq!(
            crate::cli::main(argv(&[OsStr::new("version")])),
            ExitCode::from(2)
        );
    }
}
