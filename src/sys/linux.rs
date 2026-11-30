//! Linux: the process table from `/proc`, read as the Python `procs` module reads it, and this
//! process's thread count. No `unsafe` here, but in the test-only `end_main_thread_alone`.
//!
//! The start time is field 22 of `/proc/<pid>/stat` (clock ticks since boot), written
//! `"ticks:<n>"` as the Python writes it; the owner is the owner of `/proc/<pid>`, as
//! `procs._linux_tagged` checks it.
//!
//! `/proc/<pid>/stat` shows the thread-group leader's state. A leader that has exited reads
//! `Z` while any other thread of the process still runs, and that thread still holds the
//! process's files and locks; so a leader in `Z` or `X` is a zombie only when
//! `/proc/<pid>/task` lists no other thread in another state. The reader takes the folder it
//! reads as `/proc` as a parameter, so its tests run against a made-up one, on macOS too.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use super::{Lookup, ProcInfo};

/// The real `/proc`.
const PROC: &str = "/proc";

/// `procs._proc_stat`, with its two kinds of no answer told apart: see `lookup_in`.
pub(super) fn proc_lookup(pid: i32) -> Lookup {
    lookup_in(Path::new(PROC), pid)
}

/// Whether a read failed because the process (or the thread) is not there: `ENOENT`, or
/// `ESRCH` from a process that exited while its files were being read.
fn not_there(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH)
}

/// Process `pid` as the folder `root` (laid out as `/proc`) shows it: `Missing` when
/// `<root>/<pid>/stat` is not there (`ENOENT` or `ESRCH`); `Unreadable` when it, or the
/// process folder's owner, cannot be read for any other reason, or the line does not parse.
/// A leader in state `Z` or `X` is a zombie only when its `task` folder holds no other thread
/// in another state (`threads_in`); a task folder that is not there means the process was
/// reaped meanwhile (`Missing`), and one that cannot be read makes the lookup `Unreadable`.
fn lookup_in(root: &Path, pid: i32) -> Lookup {
    let dir = root.join(pid.to_string());
    let raw = match fs::read(dir.join("stat")) {
        Ok(raw) => raw,
        Err(e) if not_there(&e) => return Lookup::Missing,
        Err(_) => return Lookup::Unreadable,
    };
    let uid = match fs::metadata(&dir) {
        Ok(meta) => meta.uid(),
        Err(e) if not_there(&e) => return Lookup::Missing,
        Err(_) => return Lookup::Unreadable,
    };
    let Some(mut info) = parse_stat(pid, &raw, uid) else {
        return Lookup::Unreadable;
    };
    if info.zombie {
        match threads_in(&dir.join("task"), pid) {
            Threads::Live => info.zombie = false,
            Threads::NoneLive => {}
            Threads::Reaped => return Lookup::Missing,
            Threads::Unreadable => return Lookup::Unreadable,
        }
    }
    Lookup::Found(info)
}

/// What the `task` folder of a process whose leader has exited holds.
enum Threads {
    /// Another thread, in a state other than `Z` or `X`.
    Live,
    /// No other thread, or only ones that have exited too.
    NoneLive,
    /// No task folder: the process has been reaped.
    Reaped,
    /// The folder, or a thread's `stat`, cannot be read, or a `stat` does not parse.
    Unreadable,
}

/// The threads of process `pid` other than its leader, from its task folder `task`. A thread
/// whose `stat` is not there has exited since the listing; an entry that is not a number is no
/// thread.
fn threads_in(task: &Path, pid: i32) -> Threads {
    let entries = match fs::read_dir(task) {
        Ok(entries) => entries,
        Err(e) if not_there(&e) => return Threads::Reaped,
        Err(_) => return Threads::Unreadable,
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return Threads::Unreadable;
        };
        let Some(tid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        if tid == pid {
            continue;
        }
        let raw = match fs::read(entry.path().join("stat")) {
            Ok(raw) => raw,
            Err(e) if not_there(&e) => continue,
            Err(_) => return Threads::Unreadable,
        };
        match parse_stat(tid, &raw, 0) {
            Some(thread) if !thread.zombie => return Threads::Live,
            Some(_) => {}
            None => return Threads::Unreadable,
        }
    }
    Threads::NoneLive
}

/// The fields of a `/proc/<pid>/stat` line, `zombie` from the state field alone (`Z` or `X`).
/// The command name (field 2) may hold spaces and parentheses, so the fields are read after
/// its last `)`.
fn parse_stat(pid: i32, raw: &[u8], uid: u32) -> Option<ProcInfo> {
    let close = raw.iter().rposition(|&b| b == b')')?;
    let rest: Vec<&[u8]> = raw
        .get(close + 2..)?
        .split(u8::is_ascii_whitespace)
        .filter(|f| !f.is_empty())
        .collect();
    if rest.len() < 20 {
        return None;
    }
    let number = |f: &[u8]| std::str::from_utf8(f).ok()?.parse::<i32>().ok();
    let state = rest[0];
    Some(ProcInfo {
        pid,
        ppid: number(rest[1])?,
        pgid: number(rest[2])?,
        start: format!("ticks:{}", std::str::from_utf8(rest[19]).ok()?),
        zombie: state == b"Z" || state == b"X",
        uid,
    })
}

/// A `/proc/<pid>/stat` line, read as `procs._proc_stat` reads it; the owner, which the line
/// does not hold, is 0.
#[cfg(test)]
pub(super) fn parse_record(pid: i32, raw: &[u8]) -> Option<ProcInfo> {
    parse_stat(pid, raw, 0)
}

/// `procs._proc_all`: every numeric entry of `/proc`.
pub(super) fn all_procs() -> Option<Vec<ProcInfo>> {
    all_procs_in(Path::new(PROC))
}

/// Every numeric entry of the folder `root` (laid out as `/proc`), as `lookup_in` reads it;
/// one that is `Missing` (it exited during the listing) is left out. `None` when `root`
/// cannot be listed, or any process in it is `Unreadable`: a table with a process it cannot
/// read could be missing the very process a walk or a sweep is looking for.
fn all_procs_in(root: &Path) -> Option<Vec<ProcInfo>> {
    let mut table = Vec::new();
    for entry in fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        match lookup_in(root, pid) {
            Lookup::Found(info) => table.push(info),
            Lookup::Missing => {}
            Lookup::Unreadable => return None,
        }
    }
    Some(table)
}

/// Whether `/proc/<pid>/environ` holds `entry`; `None` when it cannot be read.
pub(super) fn env_has(pid: i32, entry: &[u8]) -> Option<bool> {
    let raw = fs::read(format!("/proc/{pid}/environ")).ok()?;
    Some(raw.split(|&b| b == 0).any(|e| e == entry))
}

/// Test builds on Linux only: ends this process's main thread, the thread-group leader, and
/// no other, as a program whose `main` ends with `pthread_exit` does: the leader then reads
/// `Z` in `/proc/<pid>/stat` while the other threads go on. Called from a thread other than
/// the main one, in a process that runs nothing else (a child test process): it installs a
/// SIGUSR2 handler for the whole process, and it signals the main thread only once that
/// thread sleeps (state `S`), as the test harness's main thread does while it waits for the
/// test's result. Returns once the leader reads `Z`.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn end_main_thread_alone() -> io::Result<()> {
    use std::time::{Duration, Instant};

    let pid = libc::pid_t::try_from(std::process::id())
        .map_err(|_| io::Error::other("this process's pid is out of range"))?;
    // SAFETY: `gettid(2)` takes no arguments, touches no memory and only returns the calling
    // thread's id.
    let me = unsafe { libc::syscall(libc::SYS_gettid) };
    if me == libc::c_long::from(pid) {
        return Err(io::Error::other("called on the main thread"));
    }
    let leader = Path::new(PROC)
        .join(pid.to_string())
        .join("task")
        .join(pid.to_string())
        .join("stat");
    let state = || -> io::Result<Option<u8>> {
        let raw = fs::read(&leader)?;
        let close = raw.iter().rposition(|&b| b == b')');
        Ok(close.and_then(|at| raw.get(at + 2).copied()))
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let wait = |want: u8| -> io::Result<()> {
        while state()? != Some(want) {
            if Instant::now() >= deadline {
                return Err(io::Error::other(format!(
                    "the main thread never read {:?}",
                    char::from(want)
                )));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    };
    wait(b'S')?;
    // SAFETY: an all-zero `sigaction` is a valid value of the plain C struct (no handler, an
    // empty mask, no flags); the handler is set just below.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = end_this_thread as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: `action.sa_mask` is a valid `sigset_t` owned here, which `sigemptyset` only
    // writes; `sigaction(2)` then reads `action`, a live local, keeps no pointer to it, and
    // is not asked for the previous action (null). The handler it installs is
    // async-signal-safe (see there).
    let failed = unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut()) != 0
    };
    if failed {
        return Err(io::Error::last_os_error());
    }
    let pid = libc::c_long::from(pid);
    // SAFETY: `tgkill(2)` sends SIGUSR2 to thread `pid` of thread group `pid`: this process's
    // main thread, which runs the handler installed above. It touches no memory.
    let sent = unsafe {
        libc::syscall(
            libc::SYS_tgkill,
            pid,
            pid,
            libc::c_long::from(libc::SIGUSR2),
        )
    };
    if sent != 0 {
        return Err(io::Error::last_os_error());
    }
    wait(b'Z')
}

/// `end_main_thread_alone`'s SIGUSR2 handler: ends the thread it runs on.
#[cfg(all(test, target_os = "linux"))]
extern "C" fn end_this_thread(_sig: libc::c_int) {
    // SAFETY: the raw `exit(2)` system call, not `exit_group`, ends the calling thread only,
    // and a system call is async-signal-safe. It never returns, so no code of that thread
    // runs again: its frames are never unwound or returned to. The thread is the main one,
    // asleep in the test harness's wait for a result that never comes (the child test ends
    // the process itself), so it holds no lock another thread needs.
    unsafe { libc::syscall(libc::SYS_exit, libc::c_long::from(0)) };
}

/// The number of threads in this process, from the `Threads:` line of `/proc/self/status`;
/// `None` when it cannot be read.
pub(super) fn thread_count() -> Option<usize> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIELDS: &[u8] = b"S 1 1234 1234 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 98765 1000 50\n";

    #[test]
    fn stat_fields_are_read_after_the_last_parenthesis() {
        let mut raw = b"1234 (a) (b c) ".to_vec();
        raw.extend_from_slice(FIELDS);
        let info = parse_stat(1234, &raw, 1000).unwrap();
        assert_eq!(
            info,
            ProcInfo {
                pid: 1234,
                ppid: 1,
                pgid: 1234,
                start: "ticks:98765".into(),
                zombie: false,
                uid: 1000
            }
        );
    }

    #[test]
    fn zombie_and_dead_states() {
        for (state, zombie) in [(b'Z', true), (b'X', true), (b'R', false)] {
            let mut raw = b"7 (sleep) ".to_vec();
            raw.extend_from_slice(FIELDS);
            raw[10] = state;
            assert_eq!(parse_stat(7, &raw, 0).unwrap().zombie, zombie);
        }
    }

    #[test]
    fn short_or_malformed_stat_is_none() {
        assert_eq!(parse_stat(7, b"7 (sleep) S 1 7", 0), None);
        assert_eq!(parse_stat(7, b"no parenthesis", 0), None);
    }

    /// A folder laid out as `/proc`, for `lookup_in` and `all_procs_in`.
    struct FakeProc(tempfile::TempDir);

    impl FakeProc {
        fn new() -> FakeProc {
            FakeProc(tempfile::tempdir().unwrap())
        }

        fn root(&self) -> &Path {
            self.0.path()
        }

        /// A `stat` line for `pid` in `state`, with start time `ticks:98765`.
        fn line(pid: i32, state: char) -> Vec<u8> {
            let mut raw = format!("{pid} (worker) {state}").into_bytes();
            raw.extend_from_slice(&FIELDS[1..]);
            raw
        }

        /// `<root>/<pid>/stat` holding `raw`.
        fn stat(&self, pid: i32, raw: &[u8]) {
            let dir = self.root().join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("stat"), raw).unwrap();
        }

        /// Process `pid`, its leader in `leader`, and `<root>/<pid>/task/<tid>/stat` for the
        /// leader and for each `(tid, state)` of `others`.
        fn process(&self, pid: i32, leader: char, others: &[(i32, char)]) {
            self.stat(pid, &Self::line(pid, leader));
            let task = self.root().join(pid.to_string()).join("task");
            for (tid, state) in [(pid, leader)].iter().chain(others) {
                let dir = task.join(tid.to_string());
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("stat"), Self::line(*tid, *state)).unwrap();
            }
        }

        fn lookup(&self, pid: i32) -> Lookup {
            lookup_in(self.root(), pid)
        }

        /// Whether the lookup of `pid` found it a zombie; panics when it found nothing.
        fn zombie(&self, pid: i32) -> bool {
            match self.lookup(pid) {
                Lookup::Found(info) => info.zombie,
                other => panic!("pid {pid}: {other:?}"),
            }
        }
    }

    #[test]
    fn a_zombie_leader_is_a_zombie_only_when_no_other_thread_lives() {
        let p = FakeProc::new();
        // The leader has exited, a second thread sleeps: the process lives on in it.
        p.process(10, 'Z', &[(11, 'S')]);
        assert!(!p.zombie(10), "a leader in Z with a live thread");
        // Any state other than Z or X is a live thread, X a leader that has exited too.
        p.process(12, 'Z', &[(13, 'Z'), (14, 'R')]);
        assert!(!p.zombie(12));
        p.process(15, 'X', &[(16, 'D')]);
        assert!(!p.zombie(15));
        // Every thread has exited, or there is no other.
        p.process(20, 'Z', &[(21, 'Z'), (22, 'X')]);
        assert!(p.zombie(20), "every task Z or X");
        p.process(23, 'Z', &[]);
        assert!(p.zombie(23), "no other task");
        p.process(24, 'X', &[]);
        assert!(p.zombie(24));
        // A thread that leaves between the listing and its read is gone.
        p.process(25, 'Z', &[]);
        fs::create_dir(p.root().join("25/task/26")).unwrap();
        assert!(p.zombie(25), "a thread whose stat is not there");
        // A live leader is not looked at further.
        p.stat(30, &FakeProc::line(30, 'S'));
        assert!(!p.zombie(30));
        let Lookup::Found(info) = p.lookup(10) else {
            panic!("pid 10 not found")
        };
        assert_eq!(
            (info.pid, info.ppid, info.start.as_str()),
            (10, 1, "ticks:98765")
        );
    }

    #[test]
    fn a_record_that_cannot_be_read_is_unreadable() {
        let p = FakeProc::new();
        // A zombie leader whose task folder cannot be listed (here a file, not a folder).
        p.stat(10, &FakeProc::line(10, 'Z'));
        fs::write(p.root().join("10/task"), "").unwrap();
        assert_eq!(p.lookup(10), Lookup::Unreadable, "a task folder not listed");
        // A zombie leader with a thread whose stat is cut short, or cannot be read.
        p.process(11, 'Z', &[(12, 'S')]);
        fs::write(p.root().join("11/task/12/stat"), "12 (worker) S 1").unwrap();
        assert_eq!(
            p.lookup(11),
            Lookup::Unreadable,
            "a thread's stat cut short"
        );
        p.process(13, 'Z', &[]);
        fs::create_dir_all(p.root().join("13/task/14/stat")).unwrap();
        assert_eq!(p.lookup(13), Lookup::Unreadable, "a thread's stat not read");
        // The process's own stat cut short, or not a file.
        p.stat(20, b"20 (worker) S 1 20");
        assert_eq!(p.lookup(20), Lookup::Unreadable, "a stat file cut short");
        fs::create_dir_all(p.root().join("21/stat")).unwrap();
        assert_eq!(p.lookup(21), Lookup::Unreadable, "a stat not read");
    }

    #[test]
    fn a_process_that_is_not_there_is_missing() {
        let p = FakeProc::new();
        // A zombie leader reaped between the reads of its stat and its task folder.
        p.stat(10, &FakeProc::line(10, 'Z'));
        assert_eq!(p.lookup(10), Lookup::Missing, "no task folder");
        // No pid folder, or one without its stat.
        assert_eq!(p.lookup(20), Lookup::Missing, "no pid folder");
        fs::create_dir(p.root().join("21")).unwrap();
        assert_eq!(p.lookup(21), Lookup::Missing, "no stat");
    }

    #[test]
    fn the_whole_table_is_read_as_each_process_is() {
        let p = FakeProc::new();
        p.process(10, 'Z', &[(11, 'S')]);
        p.process(12, 'Z', &[]);
        p.stat(13, &FakeProc::line(13, 'S'));
        // Not a process: left out. Nor is one that exited during the listing.
        fs::create_dir(p.root().join("self")).unwrap();
        fs::create_dir(p.root().join("14")).unwrap();
        let mut table = all_procs_in(p.root()).expect("a table");
        table.sort_by_key(|i| i.pid);
        let seen: Vec<(i32, bool)> = table.iter().map(|i| (i.pid, i.zombie)).collect();
        assert_eq!(seen, [(10, false), (12, true), (13, false)]);
        // One process that cannot be read, and the table cannot be read.
        p.stat(15, b"15 (worker) S");
        assert_eq!(all_procs_in(p.root()), None, "an unreadable process");
        assert_eq!(all_procs_in(&p.root().join("none")), None, "no table");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn thread_count_counts_this_process() {
        assert!(thread_count().expect("readable") >= 1);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let _ = rx.recv();
        });
        started_rx.recv().unwrap();
        assert!(thread_count().unwrap() > 1);
        drop(tx);
        t.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn own_stat_matches_proc_self() {
        let me = std::process::id().try_into().unwrap();
        let raw = fs::read("/proc/self/stat").unwrap();
        let text = String::from_utf8_lossy(&raw);
        let field22 = text[text.rfind(')').unwrap() + 2..]
            .split_whitespace()
            .nth(19)
            .unwrap()
            .to_owned();
        let Lookup::Found(info) = proc_lookup(me) else {
            panic!("this process is not found")
        };
        assert_eq!(info.start, format!("ticks:{field22}"));
        assert_eq!(env_has(me, b"LEADHAND_SURELY_NOT_SET=1"), Some(false));
    }
}
