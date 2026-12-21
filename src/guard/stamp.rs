//! The stamps the hook writes for the CLI calls it approves (spec 1.6, C30): one file in
//! `guard/stamps/` for each, named by the SHA-256 of the call's token and holding what the call
//! was approved as. The token itself is written nowhere: it goes only into the rewritten command
//! the hook returns.
//!
//! The CLI's caller check takes a call's stamp (`take`): it moves the stamp into `guard/used/`,
//! which is the take, and writes beside it who took it, the CLI's process and its parent (the
//! shell that ran the call). Those two, by pid and start time, are the supervisor's CLI calls
//! that quiescence never signals in a guarded run (`used_calls`, design E2).

use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use rustix::fs::{FileType, Mode, OFlags};
use rustix::process::{getpid, getppid};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::procs::ProcId;
use crate::state::RunPaths;

/// The random bytes of a token, which is written as their 64 hex digits.
const TOKEN_BYTES: usize = 32;

/// How long a stamp can be taken after the hook approved its call, in seconds.
pub const STAMP_LIFE: f64 = 60.0;

/// The most bytes a stamp, or the record of who took one, is read up to: far more than the
/// hook's input, the most a call's arguments can come from.
const MOST_READ: u64 = 64 << 20;

/// The end of the name of a record of who took a stamp, beside the stamp in `guard/used/`.
const TAKEN_BY: &str = ".by.json";

/// What one approval binds (spec 1.6, "What a stamp is").
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stamp {
    /// The tool call's ID: the hook's record of which call it approved.
    pub tool_use_id: String,
    /// The run's ID.
    pub run_id: String,
    /// The launch's nonce (`holder.json`'s `launch`), so that no stamp outlives a relaunch.
    pub launch: String,
    /// The session's ID.
    pub session_id: String,
    /// The argument vector, as the hook parsed the command.
    pub argv: Vec<String>,
    /// When the hook approved the call, in seconds since the epoch.
    pub at: f64,
}

/// Writes `s` as a new stamp, `guard/stamps/<SHA-256 of the token>.json`, atomically and
/// readable by the owner alone, and returns the token: 64 hex digits from `/dev/urandom`.
pub fn write(paths: &RunPaths, s: &Stamp) -> Result<String> {
    let token = crate::store::random_hex(TOKEN_BYTES)?;
    let mut data = crate::wire::to_pretty(s)?.into_bytes();
    data.push(b'\n');
    crate::store::write_file_atomic_mode(&path_of(paths, &token), &data, 0o600)?;
    Ok(token)
}

/// The file of the stamp whose token is `token`.
pub fn path_of(paths: &RunPaths, token: &str) -> PathBuf {
    paths.guard_stamps.join(format!("{}.json", digest(token)))
}

/// The SHA-256 of `token`, as 64 hex digits: the name a stamp is known by.
fn digest(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Who took a stamp (ruling 2): the CLI's process, and its parent, the shell Claude Code
/// started for the Bash call, each by pid and start time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TakenBy {
    pid: i32,
    start: String,
    parent_pid: i32,
    parent_start: String,
}

/// Takes the stamp of the token `token` for this process's call, `mine` (spec 1.6): the stamp
/// must be a plain file in `guard/stamps/`, for `mine`'s run, launch, session and arguments
/// (its `tool_use_id` and `at` are not compared), and approved between 0 and `STAMP_LIFE`
/// seconds before `now`. Then it is moved into `guard/used/`, a plain folder the launch made:
/// that move is the take, which only one caller can make, so a second one is refused. Beside
/// it, `<digest>.by.json` records this process and its parent. An error, the call refused,
/// for anything that isn't so or can't be read or written; the token is in none of them.
pub fn take(paths: &RunPaths, token: &str, mine: &Stamp, now: f64) -> Result<()> {
    let digest = digest(token);
    let file = paths.guard_stamps.join(format!("{digest}.json"));
    plain_folder(&paths.guard_stamps)?;
    let bytes = read_plain(&file)
        .map_err(|e| Error::msg(format!("its stamp can't be read: {}", Error::io(&file, e))))?
        .ok_or_else(|| Error::msg("no stamp has its token"))?;
    let stamp: Stamp = serde_json::from_slice(&bytes)
        .map_err(|e| Error::msg(format!("its stamp is not one the guard writes: {e}")))?;
    let other = if stamp.run_id != mine.run_id {
        Some("another run")
    } else if stamp.launch != mine.launch {
        Some("another launch")
    } else if stamp.session_id != mine.session_id {
        Some("another session")
    } else if stamp.argv != mine.argv {
        Some("other arguments")
    } else {
        None
    };
    if let Some(other) = other {
        return Err(Error::msg(format!("its stamp is for {other}")));
    }
    let age = now - stamp.at;
    if !(0.0..=STAMP_LIFE).contains(&age) {
        return Err(Error::msg(if age < 0.0 {
            "its stamp was approved later than now".to_string()
        } else {
            format!("its stamp is older than its life of {STAMP_LIFE} s")
        }));
    }
    plain_folder(&paths.guard_used)?;
    let by = who_took_it()?;
    let used = paths.guard_used.join(format!("{digest}.json"));
    // The take: of two callers, the second finds no stamp to move.
    std::fs::rename(&file, &used).map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            Error::msg("its stamp was taken already")
        } else {
            Error::msg(format!("its stamp can't be taken: {}", Error::io(&file, e)))
        }
    })?;
    let mut data = crate::wire::to_pretty(&by)?.into_bytes();
    data.push(b'\n');
    let record = paths.guard_used.join(format!("{digest}{TAKEN_BY}"));
    crate::store::write_file_atomic_mode(&record, &data, 0o600)
        .map_err(|e| Error::msg(format!("who took its stamp can't be recorded: {e}")))
}

/// This process and its parent, each by pid and start time; an error when either can't be
/// read, or the parent changed meanwhile (it ended, and this process was given another).
fn who_took_it() -> Result<TakenBy> {
    let unread = || Error::msg("this process's or its parent's start time can't be read");
    let me = crate::procs::identify(getpid().as_raw_pid()).ok_or_else(unread)?;
    let parent = getppid().ok_or_else(unread)?;
    let parent_id = crate::procs::identify(parent.as_raw_pid()).ok_or_else(unread)?;
    if getppid() != Some(parent) {
        return Err(unread());
    }
    Ok(TakenBy {
        pid: me.pid,
        start: me.start,
        parent_pid: parent_id.pid,
        parent_start: parent_id.start,
    })
}

/// Ok when `dir` is a plain folder: not a symlink, and there.
fn plain_folder(dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_dir() => Ok(()),
        Ok(_) => Err(Error::msg(format!(
            "{} is not a plain folder",
            crate::display::shown(&crate::paths::shown(dir).to_string_lossy())
        ))),
        Err(e) => Err(Error::io(dir, e)),
    }
}

/// The bytes of the regular file `path`, read without following a symlink and without
/// waiting on a FIFO, at most `MOST_READ` of them; `None` when it is missing.
fn read_plain(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(e) if e == rustix::io::Errno::NOENT => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let stat = rustix::fs::fstat(&fd)?;
    if !FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let mut data = Vec::new();
    File::from(fd).take(MOST_READ + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MOST_READ {
        return Err(std::io::Error::other("too large"));
    }
    Ok(Some(data))
}

/// The processes the used stamps name (design E2): each CLI call that took one, and its
/// parent. An empty list when no stamp was taken (no `guard/used/`); `None` when `guard/used/`
/// isn't a plain folder or a record of who took a stamp can't be read, so that no process is
/// the supervisor's CLI call on what can't be read.
pub fn used_calls(paths: &RunPaths) -> Option<Vec<ProcId>> {
    let dir = &paths.guard_used;
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_dir() => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Some(Vec::new()),
        Ok(_) | Err(_) => return None,
    }
    let mut calls = Vec::new();
    for entry in std::fs::read_dir(dir).ok()? {
        let name = entry.ok()?.file_name();
        if !name.as_encoded_bytes().ends_with(TAKEN_BY.as_bytes()) {
            continue;
        }
        let bytes = read_plain(&dir.join(&name)).ok()??;
        let by: TakenBy = serde_json::from_slice(&bytes).ok()?;
        calls.push(ProcId {
            pid: by.pid,
            start: by.start,
        });
        calls.push(ProcId {
            pid: by.parent_pid,
            start: by.parent_start,
        });
    }
    Some(calls)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::procs;

    /// A run folder with `guard/stamps/`, as a guarded launch leaves it.
    fn run_dir() -> (tempfile::TempDir, RunPaths) {
        let tmp = tempfile::Builder::new()
            .prefix("lh stamp ")
            .tempdir()
            .unwrap();
        let paths = crate::state::run_paths(tmp.path());
        fs::create_dir_all(&paths.guard_stamps).unwrap();
        (tmp, paths)
    }

    fn stamp() -> Stamp {
        Stamp {
            tool_use_id: "toolu_01AAAAAAAAAAAAAAAAAAAAAA".into(),
            run_id: "abc123abc123".into(),
            launch: "0123456789abcdef0123456789abcdef".into(),
            session_id: "11111111-1111-4111-8111-111111111111".into(),
            argv: vec!["/opt/lead hand/leadhand".into(), "next".into(), "/r".into()],
            at: 1_796_275_995.5,
        }
    }

    fn names(dir: &std::path::Path) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        out.sort();
        out
    }

    #[test]
    fn a_stamp_is_named_by_its_tokens_digest_holds_the_call_and_never_the_token() {
        let (_tmp, paths) = run_dir();
        let token = write(&paths, &stamp()).unwrap();
        assert_eq!(token.len(), 64, "{token:?}");
        assert!(
            token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        let file = path_of(&paths, &token);
        let name = file.file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(names(&paths.guard_stamps), vec![name.clone()]);
        let digest = name.strip_suffix(".json").unwrap();
        assert_eq!(digest.len(), 64);
        assert_ne!(digest, token);
        let bytes = fs::read(&file).unwrap();
        let read: Stamp = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(read, stamp());
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains(&token), "{text}");
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn each_stamp_gets_a_token_of_its_own() {
        let (_tmp, paths) = run_dir();
        let first = write(&paths, &stamp()).unwrap();
        let second = write(&paths, &stamp()).unwrap();
        assert_ne!(first, second);
        assert_eq!(names(&paths.guard_stamps).len(), 2);
    }

    /// A guarded launch's `guard/used/` beside `stamps/`, and a stamp for `stamp()`'s call,
    /// approved at `at`: its token and file.
    fn stamped(paths: &RunPaths, at: f64) -> (String, PathBuf) {
        fs::create_dir_all(&paths.guard_used).unwrap();
        let token = write(paths, &Stamp { at, ..stamp() }).unwrap();
        let file = path_of(paths, &token);
        (token, file)
    }

    /// The call `stamp()` approved, as the CLI sees its own: no call ID, and now.
    fn mine(now: f64) -> Stamp {
        Stamp {
            tool_use_id: String::new(),
            at: now,
            ..stamp()
        }
    }

    /// This process and its parent, as a take records them.
    fn me_and_parent() -> TakenBy {
        let me = procs::identify(getpid().as_raw_pid()).unwrap();
        let parent = procs::identify(getppid().unwrap().as_raw_pid()).unwrap();
        TakenBy {
            pid: me.pid,
            start: me.start,
            parent_pid: parent.pid,
            parent_start: parent.start,
        }
    }

    const NOW: f64 = 1_796_275_995.5;

    #[test]
    fn a_stamp_is_taken_once_into_used_beside_who_took_it() {
        let (_tmp, paths) = run_dir();
        let (token, file) = stamped(&paths, NOW - 1.0);
        let held = fs::read(&file).unwrap();
        take(&paths, &token, &mine(NOW), NOW).unwrap();
        assert_eq!(names(&paths.guard_stamps), Vec::<String>::new());
        let name = file.file_name().unwrap().to_str().unwrap().to_string();
        let digest = name.strip_suffix(".json").unwrap();
        let by = format!("{digest}.by.json");
        assert_eq!(names(&paths.guard_used), vec![by.clone(), name.clone()]);
        assert_eq!(fs::read(paths.guard_used.join(&name)).unwrap(), held);
        let record = fs::read(paths.guard_used.join(&by)).unwrap();
        let taken: TakenBy = serde_json::from_slice(&record).unwrap();
        assert_eq!(taken, me_and_parent());
        assert!(!String::from_utf8(record).unwrap().contains(&token));
        let mode = fs::metadata(paths.guard_used.join(&by))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        // Once: the same call again is refused, and changes nothing.
        let again = take(&paths, &token, &mine(NOW), NOW);
        assert!(again.is_err(), "{again:?}");
        assert!(!again.unwrap_err().message.contains(&token));
        assert_eq!(names(&paths.guard_used), vec![by, name]);
    }

    #[test]
    fn a_stamp_for_another_run_launch_session_or_arguments_is_refused_and_left() {
        let (_tmp, paths) = run_dir();
        let (token, file) = stamped(&paths, NOW);
        let others = [
            Stamp {
                run_id: "def456def456".into(),
                ..mine(NOW)
            },
            Stamp {
                launch: "fedcba9876543210fedcba9876543210".into(),
                ..mine(NOW)
            },
            Stamp {
                session_id: "22222222-2222-4222-8222-222222222222".into(),
                ..mine(NOW)
            },
            Stamp {
                argv: vec![
                    "/opt/lead hand/leadhand".into(),
                    "status".into(),
                    "/r".into(),
                ],
                ..mine(NOW)
            },
            Stamp {
                argv: vec!["/opt/lead hand/leadhand".into(), "next".into()],
                ..mine(NOW)
            },
        ];
        for other in others {
            let taken = take(&paths, &token, &other, NOW);
            assert!(taken.is_err(), "{other:?}: {taken:?}");
            assert!(!taken.unwrap_err().message.contains(&token));
            assert!(file.is_file(), "{other:?}");
            assert_eq!(names(&paths.guard_used), Vec::<String>::new());
        }
        // Another token names no stamp.
        let other_token = "0".repeat(64);
        assert!(take(&paths, &other_token, &mine(NOW), NOW).is_err());
        // The call it was for still takes it.
        take(&paths, &token, &mine(NOW), NOW).unwrap();
    }

    #[test]
    fn a_stamp_is_taken_only_within_its_life_from_its_approval() {
        for (age, takes) in [
            (0.0, true),
            (STAMP_LIFE, true),
            (STAMP_LIFE + 0.5, false),
            (-0.5, false),
        ] {
            let (_tmp, paths) = run_dir();
            let (token, file) = stamped(&paths, NOW - age);
            let taken = take(&paths, &token, &mine(NOW), NOW);
            assert_eq!(taken.is_ok(), takes, "age {age}: {taken:?}");
            assert_eq!(file.is_file(), !takes, "age {age}");
        }
    }

    #[test]
    fn a_broken_stamp_or_used_folder_refuses_the_take() {
        type Break = fn(&RunPaths, &Path);
        let breaks: [(&str, Break); 6] = [
            ("cut short", |_, file| {
                let held = fs::read(file).unwrap();
                fs::write(file, &held[..held.len() / 2]).unwrap();
            }),
            ("a symlink in its place", |paths, file| {
                let whole = paths.root.join("elsewhere.json");
                fs::rename(file, &whole).unwrap();
                std::os::unix::fs::symlink(&whole, file).unwrap();
            }),
            ("a folder in its place", |_, file| {
                fs::remove_file(file).unwrap();
                fs::create_dir(file).unwrap();
            }),
            ("a FIFO in its place", |_, file| {
                fs::remove_file(file).unwrap();
                let made = std::process::Command::new("mkfifo")
                    .arg(file)
                    .status()
                    .unwrap();
                assert!(made.success());
            }),
            ("used/ missing", |paths, _| {
                fs::remove_dir(&paths.guard_used).unwrap();
            }),
            ("used/ a file", |paths, _| {
                fs::remove_dir(&paths.guard_used).unwrap();
                fs::write(&paths.guard_used, "").unwrap();
            }),
        ];
        for (what, broken) in breaks {
            let (_tmp, paths) = run_dir();
            let (token, file) = stamped(&paths, NOW);
            broken(&paths, &file);
            let taken = take(&paths, &token, &mine(NOW), NOW);
            assert!(taken.is_err(), "{what}: {taken:?}");
            assert!(
                fs::symlink_metadata(&file).is_ok(),
                "{what}: the stamp moved"
            );
        }
    }

    #[test]
    fn of_two_takes_at_once_exactly_one_takes_the_stamp() {
        for round in 0..20 {
            let (_tmp, paths) = run_dir();
            let (token, _) = stamped(&paths, NOW);
            let barrier = std::sync::Barrier::new(2);
            let taken: Vec<bool> = std::thread::scope(|s| {
                let both: Vec<_> = (0..2)
                    .map(|_| {
                        s.spawn(|| {
                            barrier.wait();
                            take(&paths, &token, &mine(NOW), NOW).is_ok()
                        })
                    })
                    .collect();
                both.into_iter().map(|h| h.join().unwrap()).collect()
            });
            assert_eq!(
                taken.iter().filter(|t| **t).count(),
                1,
                "round {round}: {taken:?}"
            );
        }
    }

    #[test]
    fn the_used_stamps_name_each_taker_and_its_parent() {
        let (_tmp, paths) = run_dir();
        // No stamp taken yet, by a launch that made no `guard/used/`: none.
        assert_eq!(used_calls(&paths), Some(Vec::new()));
        let (token, _) = stamped(&paths, NOW);
        take(&paths, &token, &mine(NOW), NOW).unwrap();
        let by = me_and_parent();
        let want = vec![
            ProcId {
                pid: by.pid,
                start: by.start.clone(),
            },
            ProcId {
                pid: by.parent_pid,
                start: by.parent_start.clone(),
            },
        ];
        assert_eq!(used_calls(&paths), Some(want.clone()));
        // A second taker's pair is named too; the stamps themselves name no process.
        let other = TakenBy {
            pid: 4_000_001,
            start: "1.000001".into(),
            parent_pid: 4_000_002,
            parent_start: "1.000002".into(),
        };
        let text = serde_json::to_vec(&other).unwrap();
        fs::write(
            paths.guard_used.join(format!("{}.by.json", "a".repeat(64))),
            text,
        )
        .unwrap();
        let mut got = used_calls(&paths).unwrap();
        got.sort_by_key(|p| p.pid);
        let mut all = want.clone();
        all.extend([
            ProcId {
                pid: 4_000_001,
                start: "1.000001".into(),
            },
            ProcId {
                pid: 4_000_002,
                start: "1.000002".into(),
            },
        ]);
        all.sort_by_key(|p| p.pid);
        assert_eq!(got, all);
        // A record that can't be read names no process at all.
        let bad = paths.guard_used.join(format!("{}.by.json", "b".repeat(64)));
        fs::write(&bad, "{\"pid\": 1").unwrap();
        assert_eq!(used_calls(&paths), None);
        fs::remove_file(&bad).unwrap();
        std::os::unix::fs::symlink(paths.root.join("elsewhere"), &bad).unwrap();
        assert_eq!(used_calls(&paths), None);
        fs::remove_file(&bad).unwrap();
        // Nor does a `guard/used` that isn't a plain folder.
        let held = paths.root.join("held used");
        fs::rename(&paths.guard_used, &held).unwrap();
        std::os::unix::fs::symlink(&held, &paths.guard_used).unwrap();
        assert_eq!(used_calls(&paths), None);
    }

    #[test]
    fn a_stamp_folder_that_cant_be_written_is_an_error_and_leaves_no_stamp() {
        let (_tmp, paths) = run_dir();
        fs::set_permissions(&paths.guard_stamps, fs::Permissions::from_mode(0o500)).unwrap();
        let written = write(&paths, &stamp());
        fs::set_permissions(&paths.guard_stamps, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(written.is_err(), "{written:?}");
        assert_eq!(names(&paths.guard_stamps), Vec::<String>::new());
        fs::remove_dir(&paths.guard_stamps).unwrap();
        assert!(write(&paths, &stamp()).is_err());
    }
}
