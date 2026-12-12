//! macOS: the process table from `sysctl` `kern.proc`, read as the Python `procs` module reads it
//! through ctypes (Claude Code's sandbox refuses `ps` but allows this).
//!
//! - `KERN_PROC_PID` / `KERN_PROC_ALL` give `struct kinfo_proc` records; the start time is
//!   `kp_proc.p_starttime` as `"<sec>.<usec:06>"`. A session's processes are the whole table's,
//!   each asked `getsid(2)` (rustix; macOS has no `kern.proc.session`).
//! - `KERN_PROCARGS2` gives a process's initial argv and environment.
//! - `proc_pidpath` gives the path of the file a process runs.
//! - `proc_listallpids` gives every pid there is as of one moment, which no read of the
//!   table does.
//! - `sandbox_check` says whether a process is sandboxed, and whether its sandbox lets it
//!   write a path (Claude Code's sandbox allows asking it of any process).
//!
//! The `unsafe` blocks are the `sysctl(3)` call, whose output is parsed from bytes, the
//! `proc_pidpath` call, which fills a byte buffer, the two `proc_listallpids` calls, which
//! fill a buffer of pids, the two `sandbox_check` calls, which pass integers and strings and
//! get an integer back, and, in test builds only, the `proc_pidinfo` thread count.

use std::ffi::{CString, OsStr};
use std::fs;
use std::io;
#[cfg(test)]
use std::mem::{self, MaybeUninit};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::ptr;

use libc::{
    CTL_KERN, KERN_ARGMAX, KERN_PROC, KERN_PROC_ALL, KERN_PROC_PID, KERN_PROCARGS2, c_char, c_int,
};

use super::{Life, Lookup, ProcInfo};

// `struct kinfo_proc` (<sys/sysctl.h>: `struct extern_proc kp_proc` from <sys/proc.h>, then
// `struct eproc kp_eproc`). The size and offsets are the Python `procs` module's, and match
// `offsetof` and `sizeof` compiled against the macOS SDK headers (arm64; x86_64 has the same LP64
// layout).
/// `sizeof(struct kinfo_proc)` on 64-bit Darwin.
const KINFO_SIZE: usize = 648;
/// `kp_proc.p_un.__p_starttime`: `struct timeval { int64 tv_sec; int32 tv_usec }`.
const OFF_START: usize = 0;
/// `kp_proc.p_flag` (`int`).
const OFF_FLAG: usize = 32;
/// `kp_proc.p_stat` (`char`).
const OFF_STAT: usize = 36;
/// `kp_proc.p_pid` (`pid_t`).
const OFF_PID: usize = 40;
/// `kp_eproc.e_pcred.p_ruid` (`uid_t`): the real user.
const OFF_RUID: usize = 392;
/// `kp_eproc.e_ppid` (`pid_t`).
const OFF_PPID: usize = 560;
/// `kp_eproc.e_pgid` (`pid_t`).
const OFF_PGID: usize = 564;
/// `p_stat` of a zombie (<sys/proc.h>).
const SZOMB: i8 = 5;
/// `P_WEXIT` in `p_flag` (<sys/proc.h>): the process is working on exiting.
const P_WEXIT: i32 = 0x2000;
/// Room for the processes that start between asking how many pids there are and listing them.
const PIDS_SPARE: usize = 64;
/// Fetches of the whole table, when it grows between the size query and the fetch (ENOMEM).
const ATTEMPTS: usize = 5;
/// `KERN_PROCARGS2`'s buffer when `kern.argmax` cannot be read.
const DEFAULT_ARGMAX: usize = 1 << 20;

/// `sysctl(mib)` into `buf`, or with `buf` `None` only the size the value needs. Returns the
/// number of bytes (written, or needed).
fn sysctl(mib: &mut [c_int], buf: Option<&mut [u8]>) -> io::Result<usize> {
    let (oldp, mut len) = match buf {
        Some(b) => (b.as_mut_ptr().cast::<libc::c_void>(), b.len()),
        None => (ptr::null_mut(), 0),
    };
    let namelen = libc::c_uint::try_from(mib.len())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: `mib` points at `namelen` initialised ints, borrowed for the call. `oldp` is
    // either null (the size query, `len` 0) or the start of `buf`, which is `len` writable
    // bytes borrowed mutably for the call; the kernel writes at most `*oldlenp` = `len` bytes
    // there and stores the byte count through `&mut len`, a valid `size_t`. `newp` is null
    // with `newlen` 0: nothing is set. Nothing is retained after the call returns.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            namelen,
            oldp,
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc == 0 {
        Ok(len)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// `procs._sysctl`: the value of `mib`, `size` bytes at most; with `size` `None`, the size is
/// asked first, with room to spare, and the fetch retried while the table grows (ENOMEM).
/// `None` on failure.
fn fetch(mib: &mut [c_int], size: Option<usize>) -> Option<Vec<u8>> {
    for _ in 0..ATTEMPTS {
        let want = match size {
            Some(n) => n,
            None => {
                let n = sysctl(mib, None).ok()?;
                n + n / 8 + KINFO_SIZE * 16
            }
        };
        let mut buf = vec![0u8; want];
        match sysctl(mib, Some(&mut buf)) {
            Ok(n) => {
                buf.truncate(n);
                return Some(buf);
            }
            Err(e) if size.is_none() && e.raw_os_error() == Some(libc::ENOMEM) => {}
            Err(_) => return None,
        }
    }
    None
}

fn i32_at(raw: &[u8], off: usize) -> i32 {
    i32::from_ne_bytes(raw[off..off + 4].try_into().unwrap())
}

/// One `kinfo_proc` record, at `raw[off..off + KINFO_SIZE]`.
fn kinfo(raw: &[u8], off: usize) -> ProcInfo {
    let sec = i64::from_ne_bytes(
        raw[off + OFF_START..off + OFF_START + 8]
            .try_into()
            .unwrap(),
    );
    let usec = i32_at(raw, off + OFF_START + 8);
    let stat = i8::from_ne_bytes([raw[off + OFF_STAT]]);
    ProcInfo {
        pid: i32_at(raw, off + OFF_PID),
        ppid: i32_at(raw, off + OFF_PPID),
        pgid: i32_at(raw, off + OFF_PGID),
        start: format!("{sec}.{usec:06}"),
        zombie: stat == SZOMB,
        uid: u32::from_ne_bytes(raw[off + OFF_RUID..off + OFF_RUID + 4].try_into().unwrap()),
    }
}

/// `procs._darwin_pid`, with its two kinds of no answer told apart: `Missing` when the kernel
/// gives an empty answer (no such pid), `Unreadable` when `sysctl` fails (the Python then tries
/// `ps`, which Rust never runs) or the answer is not one record of this pid.
pub(super) fn proc_lookup(pid: i32) -> Lookup {
    let Some(raw) = fetch(
        &mut [CTL_KERN, KERN_PROC, KERN_PROC_PID, pid],
        Some(KINFO_SIZE),
    ) else {
        return Lookup::Unreadable;
    };
    if raw.is_empty() {
        return Lookup::Missing;
    }
    parse_record(pid, &raw).map_or(Lookup::Unreadable, Lookup::Found)
}

/// How far through its life the process `pid` is, from one `KERN_PROC_PID` record: ending when
/// it is a zombie or its flags hold `P_WEXIT`, which the kernel sets as the exit begins and
/// never clears.
pub(super) fn proc_life(pid: i32) -> Life {
    let Some(raw) = fetch(
        &mut [CTL_KERN, KERN_PROC, KERN_PROC_PID, pid],
        Some(KINFO_SIZE),
    ) else {
        return Life::Unreadable;
    };
    if raw.is_empty() {
        return Life::Missing;
    }
    match parse_record(pid, &raw) {
        Some(info) if info.zombie || i32_at(&raw, OFF_FLAG) & P_WEXIT != 0 => Life::Ending(info),
        Some(info) => Life::Running(info),
        None => Life::Unreadable,
    }
}

/// The pid of every process there is, zombies included, as of one moment: `proc_listallpids`
/// copies them out of the kernel's process lists under the lock that every fork and every
/// exit takes. `None` when the call fails, or the list keeps outgrowing the room given it.
pub(super) fn all_pids() -> Option<Vec<i32>> {
    // SAFETY: a null buffer of no bytes asks only how many pids there are: nothing is
    // written.
    let count = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
    let mut room = usize::try_from(count).ok()? + PIDS_SPARE;
    for _ in 0..ATTEMPTS {
        let mut pids: Vec<libc::pid_t> = vec![0; room];
        let bytes = c_int::try_from(room * size_of::<libc::pid_t>()).ok()?;
        // SAFETY: `pids` is `room` initialised `pid_t`s, `bytes` bytes in all, borrowed
        // mutably for the call; the kernel writes whole `pid_t`s there, `bytes` bytes at
        // most, and returns how many it wrote. Nothing is retained after the call returns.
        let listed = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        let listed = usize::try_from(listed).ok().filter(|&n| n > 0)?;
        // A list that fills the room may have been cut short.
        if listed < room {
            pids.truncate(listed);
            return Some(pids);
        }
        room *= 2;
    }
    None
}

/// The `KERN_PROC_PID` answer `raw` for `pid`, read as `procs._darwin_pid` reads it: `None`
/// when it is shorter than one record (no such pid) or names another pid.
pub(super) fn parse_record(pid: i32, raw: &[u8]) -> Option<ProcInfo> {
    if raw.len() < KINFO_SIZE {
        return None;
    }
    let info = kinfo(raw, 0);
    (info.pid == pid).then_some(info)
}

/// `procs._darwin_all`.
pub(super) fn all_procs() -> Option<Vec<ProcInfo>> {
    let raw = fetch(&mut [CTL_KERN, KERN_PROC, KERN_PROC_ALL], None)?;
    let (records, _) = raw.as_chunks::<KINFO_SIZE>();
    Some(records.iter().map(|r| kinfo(r, 0)).collect())
}

/// Every process in session `sid`. macOS has no session listing (`kern.proc.session` is no
/// sysctl node, unlike on the BSDs), so this is the whole table (`all_procs`), each process kept
/// when `getsid(2)` says it is in `sid` (`members_of`). `getsid` reads the process's session
/// ID, so a session whose leader has exited is listed too.
pub(super) fn session_procs(sid: i32) -> Option<Vec<ProcInfo>> {
    members_of(all_procs()?, sid, &|pid| {
        let pid = rustix::process::Pid::from_raw(pid).ok_or(rustix::io::Errno::SRCH)?;
        Ok(rustix::process::getsid(Some(pid))?.as_raw_pid())
    })
}

/// The processes of `table` that `getsid` says are in session `sid`. One it says is not there
/// (`ESRCH`: it has exited since the table was read, a zombie among them) is left out, and so
/// is pid 0, the kernel, which `getsid` would read as the caller. Any other failure: `None`,
/// the session cannot be told. A pid reused between the two reads can be kept with the
/// earlier process's start, which then names no process: a signal needs the start too.
fn members_of(
    table: Vec<ProcInfo>,
    sid: i32,
    getsid: &dyn Fn(i32) -> rustix::io::Result<i32>,
) -> Option<Vec<ProcInfo>> {
    let mut members = Vec::new();
    for info in table {
        if info.pid <= 0 {
            continue;
        }
        match getsid(info.pid) {
            Ok(of) if of == sid => members.push(info),
            Ok(_) => {}
            Err(e) if e == rustix::io::Errno::SRCH => {}
            Err(_) => return None,
        }
    }
    Some(members)
}

/// macOS has no child subreaper: a process whose parent exits goes to `launchd`.
pub(super) fn become_subreaper() -> io::Result<()> {
    Ok(())
}

/// `procs._darwin_argmax`: `kern.argmax`, the size of `KERN_PROCARGS2`'s value at most.
fn argmax() -> usize {
    fetch(&mut [CTL_KERN, KERN_ARGMAX], Some(4))
        .filter(|raw| raw.len() == 4)
        .and_then(|raw| usize::try_from(i32_at(&raw, 0)).ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_ARGMAX)
}

/// Whether the process's initial environment holds `entry`; `None` when it cannot be read.
pub(super) fn env_has(pid: i32, entry: &[u8]) -> Option<bool> {
    let raw = fetch(&mut [CTL_KERN, KERN_PROCARGS2, pid], Some(argmax()))?;
    Some(environment(&raw)?.contains(&entry))
}

/// `procs._darwin_environ`: the environment in a `KERN_PROCARGS2` value: `int argc`, the
/// exec path, NUL padding, the `argc` arguments, then the environment up to an empty string.
fn environment(raw: &[u8]) -> Option<Vec<&[u8]>> {
    if raw.len() < 4 {
        return None;
    }
    let argc = usize::try_from(i32_at(raw, 0)).ok()?;
    let mut end = 4 + raw[4..].iter().position(|&b| b == 0)?;
    while end < raw.len() && raw[end] == 0 {
        end += 1;
    }
    Some(
        raw[end..]
            .split(|&b| b == 0)
            .skip(argc)
            .take_while(|s| !s.is_empty())
            .collect(),
    )
}

/// The file `pid` runs: the path the kernel keeps of its executable (`exe_path`), and that
/// file's device and inode. `None` when either cannot be read.
pub(super) fn exe_file(pid: i32) -> Option<(u64, u64)> {
    let meta = fs::metadata(OsStr::from_bytes(&exe_path(pid)?)).ok()?;
    Some((meta.dev(), meta.ino()))
}

/// The path of the file `pid` runs, from `proc_pidpath` (<libproc.h>): the kernel's own path
/// of the process's executable, not the one `KERN_PROCARGS2` begins with, which is read out
/// of the process's memory. `None` when there is no such process, or it is a zombie or
/// another user's.
fn exe_path(pid: i32) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; usize::try_from(libc::PROC_PIDPATHINFO_MAXSIZE).ok()?];
    let size = u32::try_from(buf.len()).ok()?;
    // SAFETY: `buf` is `size` writable bytes, borrowed mutably for the call: the kernel
    // writes the path there, `size` bytes at most, and returns its length, or 0 or less when
    // it fails. Nothing is retained after the call.
    let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast::<libc::c_void>(), size) };
    let len = usize::try_from(len)
        .ok()
        .filter(|&n| 0 < n && n <= buf.len())?;
    buf.truncate(len);
    Some(buf)
}

unsafe extern "C" {
    /// libSystem's query of one process's sandbox (Seatbelt), which no public header
    /// declares: 0 when the process may do `operation`, 1 when it may not, -1 with `errno`
    /// when the question can't be asked. `filter` says what follows it: nothing
    /// (`SANDBOX_FILTER_NONE`, 0), or one path (`SANDBOX_FILTER_PATH`) the operation is asked
    /// about. With a null `operation` the question is whether the process is sandboxed at
    /// all: 0 when it isn't, 1 when it is.
    fn sandbox_check(pid: libc::pid_t, operation: *const c_char, filter: c_int, ...) -> c_int;
}

/// `SANDBOX_FILTER_PATH`: one `const char *` follows, the path the operation is asked about.
const SANDBOX_FILTER_PATH: c_int = 1;
/// `SANDBOX_CHECK_NO_REPORT`: a refusal is an answer only, and is not logged as a violation.
const SANDBOX_CHECK_NO_REPORT: c_int = 0x4000_0000;

/// `sandbox_check`'s answer as yes or no (1 or 0); anything else is an error, `errno`'s for
/// -1.
fn yes_or_no(answer: c_int) -> io::Result<bool> {
    match answer {
        0 => Ok(false),
        1 => Ok(true),
        -1 => Err(io::Error::last_os_error()),
        other => Err(io::Error::other(format!("sandbox_check answered {other}"))),
    }
}

/// Whether the process `pid` is sandboxed, as `sandbox_check` says. The system answers yes
/// for a pid no process has: `sys::sandboxed` checks the process afterwards.
pub(super) fn sandboxed(pid: i32) -> io::Result<bool> {
    // SAFETY: a null operation with no filter takes no further argument, so nothing is read
    // through a pointer: the call passes two integers and a null pointer by value, and
    // returns an integer.
    yes_or_no(unsafe { sandbox_check(pid, ptr::null(), 0) })
}

/// Whether the sandbox of the process `pid` lets it write `path` (`file-write-data`), as
/// `sandbox_check` says: no for a path that isn't there, and for a pid no process has.
pub(super) fn sandbox_may_write(pid: i32, path: &Path) -> io::Result<bool> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // SAFETY: the operation is a NUL-terminated literal and `path` an owned NUL-terminated
    // string, both alive through the call. The path filter takes exactly one more argument,
    // a `const char *`, which is what is passed. The call only reads the two strings, and
    // keeps neither pointer.
    let denied = yes_or_no(unsafe {
        sandbox_check(
            pid,
            c"file-write-data".as_ptr(),
            SANDBOX_FILTER_PATH | SANDBOX_CHECK_NO_REPORT,
            path.as_ptr(),
        )
    })?;
    Ok(!denied)
}

/// The number of threads in this process, from `proc_pidinfo(PROC_PIDTASKINFO)`
/// (<libproc.h>); `None` when it cannot be read. Test code only: nothing in leadhand counts
/// its threads since the start-up close of an inherited run lock went (Plan 2, 1.10).
#[cfg(test)]
pub(super) fn thread_count() -> Option<usize> {
    let mut info = MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = c_int::try_from(mem::size_of::<libc::proc_taskinfo>()).ok()?;
    // SAFETY: `info` is a writable, properly aligned `proc_taskinfo`, borrowed for the call,
    // and `size` is its exact size: the kernel writes at most `size` bytes into it and
    // returns how many it wrote. Nothing is retained after the call.
    let written = unsafe {
        libc::proc_pidinfo(
            std::process::id().try_into().ok()?,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast::<libc::c_void>(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: `info` was zeroed and then filled whole by the kernel (`written == size`);
    // every field is an integer, for which any bit pattern is valid.
    let info = unsafe { info.assume_init() };
    usize::try_from(info.pti_threadnum).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn procargs(argc: i32, rest: &[u8]) -> Vec<u8> {
        let mut raw = argc.to_ne_bytes().to_vec();
        raw.extend_from_slice(rest);
        raw
    }

    #[test]
    fn procargs_environment_follows_the_arguments() {
        let raw = procargs(
            2,
            b"/bin/sleep\0\0\0\0sleep\0A=1-argv\0A=1\0B=2\0\0\0junk\0",
        );
        assert_eq!(environment(&raw), Some(vec![&b"A=1"[..], b"B=2"]));
        // No environment at all.
        assert_eq!(environment(&procargs(1, b"/bin/x\0\0x\0")), Some(vec![]));
        assert_eq!(environment(&procargs(0, b"/bin/x\0\0")), Some(vec![]));
    }

    #[test]
    fn procargs_that_cannot_be_parsed() {
        assert_eq!(environment(b"\x01\0\0"), None, "shorter than argc");
        assert_eq!(
            environment(&procargs(1, b"/bin/x")),
            None,
            "no NUL after the exec path"
        );
        assert_eq!(
            environment(&procargs(-1, b"/bin/x\0\0")),
            None,
            "a negative argc"
        );
    }

    #[test]
    fn kinfo_reads_procs_py_offsets() {
        let mut raw = vec![0u8; KINFO_SIZE];
        raw[OFF_START..OFF_START + 8].copy_from_slice(&1_700_000_000i64.to_ne_bytes());
        raw[OFF_START + 8..OFF_START + 12].copy_from_slice(&42i32.to_ne_bytes());
        raw[OFF_STAT] = 5;
        raw[OFF_PID..OFF_PID + 4].copy_from_slice(&123i32.to_ne_bytes());
        raw[OFF_RUID..OFF_RUID + 4].copy_from_slice(&501u32.to_ne_bytes());
        raw[OFF_PPID..OFF_PPID + 4].copy_from_slice(&1i32.to_ne_bytes());
        raw[OFF_PGID..OFF_PGID + 4].copy_from_slice(&120i32.to_ne_bytes());
        let info = kinfo(&raw, 0);
        assert_eq!(
            info,
            ProcInfo {
                pid: 123,
                ppid: 1,
                pgid: 120,
                start: "1700000000.000042".into(),
                zombie: true,
                uid: 501
            }
        );
    }

    #[test]
    fn a_session_is_what_getsid_says_of_each_process() {
        let entry = |pid: i32| ProcInfo {
            pid,
            ppid: 1,
            pgid: pid,
            start: format!("{pid}.000000"),
            zombie: false,
            uid: 501,
        };
        let table = || vec![entry(0), entry(10), entry(11), entry(12), entry(13)];
        let says = |pid: i32| match pid {
            10 | 12 => Ok(50),
            11 => Ok(60),
            13 => Err(rustix::io::Errno::SRCH),
            other => panic!("pid {other} was asked"),
        };
        let pids = |found: Option<Vec<ProcInfo>>| {
            found.map(|found| found.iter().map(|p| p.pid).collect::<Vec<_>>())
        };
        assert_eq!(pids(members_of(table(), 50, &says)), Some(vec![10, 12]));
        assert_eq!(pids(members_of(table(), 60, &says)), Some(vec![11]));
        assert_eq!(pids(members_of(table(), 70, &says)), Some(vec![]));
        // Any failure but "no such process": the session cannot be told.
        let refused = |pid: i32| {
            if pid == 12 {
                Err(rustix::io::Errno::PERM)
            } else {
                says(pid)
            }
        };
        assert_eq!(pids(members_of(table(), 50, &refused)), None);
    }

    #[test]
    fn thread_count_counts_this_process() {
        let before = thread_count().expect("readable");
        assert!(before >= 1);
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

    #[test]
    fn argmax_is_the_kernel_value() {
        assert!(argmax() >= 4096);
    }
}
