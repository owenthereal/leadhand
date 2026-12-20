#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
//! The only module with `unsafe` code (spec, decision 5). It holds:
//! - the macOS process table and session listing (`sysctl`, `getsid`), every pid as of one
//!   moment (`proc_listallpids`), and the file a process runs (`proc_pidpath`); Linux reads
//!   `/proc` without `unsafe`; neither runs `ps`;
//! - the macOS sandbox's answers about one process (`sandbox_check`): whether it is
//!   sandboxed, and whether its sandbox lets it write a path; Linux has no such query;
//! - signal dispositions and forwarding: SIGHUP ignored, and SIGINT/SIGTERM handlers
//!   installed and restored with `sigaction`, preserving the interrupted code's errno;
//! - close-on-exec flags that keep inherited descriptors from children;
//! - starting a child in a session of its own (`setsid` before `exec`);
//! - Linux session IDs (`getsid`) and the subreaper call (`PR_SET_CHILD_SUBREAPER`);
//! - local time (`tzset`, `localtime_r`).
//!
//! Test-only support also covers descriptor inheritance (`pass_fd_to_child`), macOS thread
//! counting (`proc_pidinfo`), and the Linux zombie-leader fixture (`end_main_thread_alone`).
//! Every unsafe block has its safety argument and a test. The safe layer over the process
//! table is `crate::procs`.

use std::io;
use std::os::fd::RawFd;
#[cfg(test)]
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};

use libc::c_int;
#[cfg(test)]
use rustix::io::{Errno, FdFlags, fcntl_getfd, fcntl_setfd};
use rustix::process::{Pid, Signal};

// Compiled in every test build too, so its `/proc` reader's tests run on macOS against a
// made-up `/proc`; only Linux uses it.
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use linux::end_main_thread_alone;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;

/// One process-table entry (`procs.ProcInfo`, plus the owner `procs.tagged_processes`
/// filters on).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcInfo {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    /// An opaque start time, byte-identical to the Python `procs` module's: `"<sec>.<usec:06>"` on
    /// macOS, `"ticks:<field 22 of /proc/<pid>/stat>"` on Linux. A process's identity is still
    /// decided by equality alone; `procs::started_before` orders two starts of one format.
    pub start: String,
    /// Exited and not yet reaped, every thread of it: it cannot run or hold anything, so it
    /// counts as gone. On Linux that is a leader in state `Z` or `X` with no other thread
    /// of the process in another state: a leader that has exited while another thread still
    /// runs (and holds the process's files and locks) is no zombie.
    pub zombie: bool,
    /// The real user on macOS (`kp_eproc.e_pcred.p_ruid`); the owner of `/proc/<pid>` on
    /// Linux.
    pub uid: u32,
}

/// What looking a process up in the table found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lookup {
    /// Its entry; a zombie is returned, marked.
    Found(ProcInfo),
    /// No such process: on Linux, `ENOENT` or `ESRCH` reading `/proc/<pid>/stat`; on macOS,
    /// an empty answer.
    Missing,
    /// The table could not say: any other failure, or a record that does not parse.
    Unreadable,
}

/// The process's entry, no such process, or a table that cannot say. A pid of 0 or less is
/// no process. With the `testing` build's `LEADHAND_TEST_PROC_TABLE=unreadable`, every lookup
/// of a pid is `Unreadable`.
pub fn proc_lookup(pid: i32) -> Lookup {
    if pid <= 0 {
        Lookup::Missing
    } else if crate::testing::proc_table_unreadable() {
        Lookup::Unreadable
    } else {
        platform::proc_lookup(pid)
    }
}

/// The process's entry, or `None` if there is none or the table cannot say
/// (`procs.process_info`). A zombie is returned, marked.
pub fn proc_info(pid: i32) -> Option<ProcInfo> {
    match proc_lookup(pid) {
        Lookup::Found(info) => Some(info),
        Lookup::Missing | Lookup::Unreadable => None,
    }
}

/// How far through its life the process table shows a process to be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Life {
    /// Its entry: it runs, and has not begun to exit.
    Running(ProcInfo),
    /// Its entry: it has begun to exit, or has exited and is not yet reaped (a zombie). It
    /// runs nothing more and starts no process, whatever it still holds.
    Ending(ProcInfo),
    /// No such process.
    Missing,
    /// The table could not say.
    Unreadable,
}

/// How far through its life the process `pid` is. On macOS a process that has begun to exit
/// (`P_WEXIT`) is told from one that runs, which `proc_lookup` shows alike until the exit is
/// complete: while it exits the table lists it as it lists any other, and the system's query
/// of one process (`sandbox_check`) already answers about it as about one that is gone. On
/// Linux, where nothing asks yet, only a zombie is ending. A pid of 0 or less is no process;
/// with the `testing` build's `LEADHAND_TEST_PROC_TABLE=unreadable`, every pid is `Unreadable`.
pub fn proc_life(pid: i32) -> Life {
    if pid <= 0 {
        Life::Missing
    } else if crate::testing::proc_table_unreadable() {
        Life::Unreadable
    } else {
        life_of(pid)
    }
}

/// The pid of every process there is, zombies included, all as of one moment: the kernel
/// lists them without letting a process start or exit meanwhile (macOS's `proc_listallpids`),
/// so a process that is there at that moment is listed, whatever it does next. Reading the
/// whole table (`all_procs`) gives no such moment: a process that exits while the table is
/// read is left out without a word, and one it started just before is not yet in it. `None`
/// when the pids cannot be listed (with the `testing` build's
/// `LEADHAND_TEST_PROC_TABLE=unreadable`, always), and on every system but macOS, where
/// nothing asks yet.
pub fn all_pids() -> Option<Vec<i32>> {
    if crate::testing::proc_table_unreadable() {
        None
    } else {
        pids_now()
    }
}

/// The whole process table, zombies included; `None` when it cannot be read (with the
/// `testing` build's `LEADHAND_TEST_PROC_TABLE=unreadable`, always).
pub fn all_procs() -> Option<Vec<ProcInfo>> {
    if crate::testing::proc_table_unreadable() {
        None
    } else {
        platform::all_procs()
    }
}

/// The process's session. Linux can return zero for a kernel thread. rustix's `getsid`
/// assumes every success is a nonzero `Pid`, so check the raw answer first on Linux.
#[cfg(target_os = "linux")]
pub(crate) fn session_id(pid: Pid) -> rustix::io::Result<Pid> {
    // SAFETY: `getsid(2)` takes only a process number and touches no caller memory.
    let raw = unsafe { libc::getsid(pid.as_raw_pid()) };
    session_result(raw, errno::get())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn session_id(pid: Pid) -> rustix::io::Result<Pid> {
    rustix::process::getsid(Some(pid))
}

/// Only a failed call sets errno. Zero proves neither a usable session nor a missing process.
#[cfg(any(target_os = "linux", test))]
fn session_result(raw: i32, error: i32) -> rustix::io::Result<Pid> {
    if raw < 0 {
        return Err(rustix::io::Errno::from_raw_os_error(error));
    }
    Pid::from_raw(raw).ok_or(rustix::io::Errno::INVAL)
}

/// Every process in session `sid`, read as `all_procs` reads the table: on Linux the
/// processes whose `/proc/<pid>/stat` has `sid` in field 6, zombies included; on macOS, which
/// has no session listing, the table's processes that `getsid(2)` says are in `sid` (a zombie
/// is not). A session whose leader has exited is listed all the same. `None` when the table
/// cannot be read (with the `testing` build's `LEADHAND_TEST_PROC_TABLE=unreadable`, always);
/// a session of 0 or less is none: empty.
pub fn session_procs(sid: i32) -> Option<Vec<ProcInfo>> {
    if sid <= 0 {
        Some(Vec::new())
    } else if crate::testing::proc_table_unreadable() {
        None
    } else {
        platform::session_procs(sid)
    }
}

/// Makes this process a child subreaper (Linux's `PR_SET_CHILD_SUBREAPER`): a process below it
/// whose parent exits is re-parented to it, not to init. Nothing on macOS, which has no such
/// thing. With the `testing` build's `LEADHAND_TEST_SUBREAPER=fails`, an error on both.
pub fn become_subreaper() -> io::Result<()> {
    if crate::testing::subreaper_fails() {
        return Err(io::Error::other("refused (LEADHAND_TEST_SUBREAPER=fails)"));
    }
    platform::become_subreaper()
}

/// Whether the process's initial environment holds `entry` (`NAME=value`, matched whole);
/// `None` when the environment cannot be read (a process that is gone, or another user's).
pub fn env_has(pid: i32, entry: &[u8]) -> Option<bool> {
    if pid <= 0 {
        None
    } else {
        platform::env_has(pid, entry)
    }
}

/// The file the process `pid` runs, as that file's device and inode: what the kernel records
/// of the process's executable (`proc_pidpath` on macOS, `/proc/<pid>/exe` on Linux), never
/// its argument area, which is the process's own memory and says what the process wrote
/// there. `None` when it cannot be read: no such process, a zombie, another user's process, or
/// a file that is no longer there.
pub fn exe_file(pid: i32) -> Option<(u64, u64)> {
    if pid <= 0 {
        None
    } else {
        platform::exe_file(pid)
    }
}

/// Whether the process `pid` runs in a sandbox (macOS's Seatbelt), as the system's query of
/// one process says (`sandbox_check`). An error for anything but a clear yes or no: an answer
/// that is neither, a pid of 0 or less, a pid that names no running process once it was asked
/// about (the system answers for one that has exited, and for one that is exiting, as for a
/// sandboxed process), a process table that can't say whether it does, and every system but
/// macOS, which has no such query.
///
/// The pid is all the check after the question has: a caller that needs the answer to be of
/// one process, and not of another that took its pid, compares the start time too.
pub fn sandboxed(pid: i32) -> io::Result<bool> {
    asked_of_a_live_process(pid, || in_sandbox(pid))
}

/// Whether the sandbox of the process `pid` lets it write the file or folder at `path`
/// (`file-write-data`), as the same query says. A process in no sandbox may write every path
/// that is there, as far as this goes, but for those the system keeps from every process
/// (`/System`, say). An error as for `sandboxed`, and for a path that isn't absolute or holds
/// a NUL byte.
///
/// A path that isn't there is one no process may write, sandboxed or not: the answer is of
/// the sandbox only for a path that the caller knows is there.
pub fn sandbox_may_write(pid: i32, path: &Path) -> io::Result<bool> {
    if !path.is_absolute() {
        let why = "the sandbox is asked about an absolute path";
        return Err(io::Error::new(io::ErrorKind::InvalidInput, why));
    }
    asked_of_a_live_process(pid, || may_write_in_sandbox(pid, path))
}

/// The answer `ask` gets about the process `pid`, once the process table shows that the pid
/// still names a process that runs (`proc_life`): one that has begun to exit, or has exited,
/// answers as a sandboxed process that may write nothing, which is no answer about it. A
/// process never stops exiting, so one that runs after the question ran when it was asked.
fn asked_of_a_live_process(pid: i32, ask: impl FnOnce() -> io::Result<bool>) -> io::Result<bool> {
    if pid <= 0 {
        let why = "no process has a pid of 0 or less";
        return Err(io::Error::new(io::ErrorKind::InvalidInput, why));
    }
    let answer = ask()?;
    match proc_life(pid) {
        Life::Running(_) => Ok(answer),
        Life::Ending(_) | Life::Missing => {
            let why = format!("process {pid} is gone, or going");
            Err(io::Error::new(io::ErrorKind::NotFound, why))
        }
        Life::Unreadable => Err(io::Error::other(format!(
            "the process table can't say whether process {pid} is there"
        ))),
    }
}

// The sandbox's query of one process is macOS's. No other system has one, and there every
// question is an error.
#[cfg(target_os = "macos")]
use macos::{sandbox_may_write as may_write_in_sandbox, sandboxed as in_sandbox};

// What only macOS's table tells: a process that has begun to exit, and every pid at one
// moment.
#[cfg(target_os = "macos")]
use macos::{all_pids as pids_now, proc_life as life_of};

#[cfg(not(target_os = "macos"))]
fn life_of(pid: i32) -> Life {
    match platform::proc_lookup(pid) {
        Lookup::Found(info) if info.zombie => Life::Ending(info),
        Lookup::Found(info) => Life::Running(info),
        Lookup::Missing => Life::Missing,
        Lookup::Unreadable => Life::Unreadable,
    }
}

#[cfg(not(target_os = "macos"))]
fn pids_now() -> Option<Vec<i32>> {
    None
}

#[cfg(not(target_os = "macos"))]
fn in_sandbox(_pid: i32) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(target_os = "macos"))]
fn may_write_in_sandbox(_pid: i32, _path: &Path) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}

/// One process's record as the platform gives it (a `/proc/<pid>/stat` line on Linux, a
/// `KERN_PROC_PID` buffer on macOS), parsed as `proc_info` parses it: for the reference
/// samples of `procs::tests::start_time_parsers_match_reference_samples`.
#[cfg(test)]
pub(crate) fn parse_record(pid: i32, raw: &[u8]) -> Option<ProcInfo> {
    platform::parse_record(pid, raw)
}

/// Starts the child in a new session (`setsid` before `exec`, as Python's
/// `start_new_session=True`): its own session and process group, no controlling terminal.
pub fn detach_session(cmd: &mut Command) {
    let setsid = || -> io::Result<()> {
        rustix::process::setsid()?;
        Ok(())
    };
    // SAFETY: the closure runs in the forked child before `exec`, where only
    // async-signal-safe work is allowed. It makes one `setsid(2)` system call, allocates
    // nothing, takes no lock, and builds any error from the raw errno.
    unsafe { cmd.pre_exec(setsid) };
}

/// Keeps descriptor `fd` open across the child's `exec` by clearing `FD_CLOEXEC` in the child
/// only: Rust opens every file close-on-exec, so this one child, and no other, inherits it
/// (`subprocess.Popen(pass_fds=…)`). Test code only: the tests that pass a child a
/// descriptor of their own use it; leadhand itself passes none.
///
/// The descriptor is borrowed here, so it is open when the step is registered, and its
/// identity (device and inode) is recorded. In the child the step first checks that the same
/// number is still that file; if the caller closed it before spawning (the number then names
/// nothing, or a descriptor opened since, such as std's own exec-error pipe), the spawn fails
/// with EBADF instead of clearing the flag on the wrong descriptor.
#[cfg(test)]
pub(crate) fn pass_fd_to_child(cmd: &mut Command, fd: BorrowedFd<'_>) {
    let raw = fd.as_raw_fd();
    let identity = rustix::fs::fstat(fd).ok().map(|st| (st.st_dev, st.st_ino));
    let keep_open = move || -> io::Result<()> {
        // SAFETY: in the forked child, which runs no other code, `raw` (a descriptor number
        // that was open when the step was registered, so never -1) is borrowed for these
        // `fstat` and `fcntl` calls only; nothing can close it meanwhile. If it is no longer
        // open, they fail with EBADF.
        let borrowed = unsafe { BorrowedFd::borrow_raw(raw) };
        let now = rustix::fs::fstat(borrowed)?;
        if identity != Some((now.st_dev, now.st_ino)) {
            return Err(Errno::BADF.into());
        }
        let flags = fcntl_getfd(borrowed)?;
        fcntl_setfd(borrowed, flags.difference(FdFlags::CLOEXEC))?;
        Ok(())
    };
    // SAFETY: the closure runs in the forked child before `exec`, where only
    // async-signal-safe work is allowed. It makes one `fstat(2)` and two `fcntl(2)` system
    // calls on one descriptor, allocates nothing, takes no lock, and builds any error from
    // the raw errno.
    unsafe { cmd.pre_exec(keep_open) };
}

/// Sets SIGHUP to ignored, as the Python's runner does (`signal.signal(SIGHUP, SIG_IGN)`).
/// An ignored signal stays ignored across `exec`, so Codex and every tool it starts inherit
/// it, as they do under the Python.
pub fn ignore_sighup() {
    // SAFETY: `signal(2)` with `SIG_IGN` installs no handler, so no code of ours ever runs on
    // delivery: it only sets SIGHUP's disposition, for the whole process, which is what is
    // meant. Nothing else in leadhand handles SIGHUP. The result is ignored: it fails only for
    // a signal number that is not valid, and SIGHUP is.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
}

unsafe extern "C" {
    /// POSIX `tzset(3)`, in the C library on macOS and Linux; the `libc` crate does not
    /// declare it for every target.
    fn tzset();
}

/// The local calendar date at `secs` seconds after the epoch, as `(year, month, day)`
/// (Python's `date.fromtimestamp`, so `date.today()` at the current time): `localtime_r(3)`
/// after `tzset(3)`, so `TZ` and the system's zone are read as the C library reads them.
/// `None` when the C library cannot convert the time.
pub fn local_date(secs: i64) -> Option<(i32, u32, u32)> {
    // The `time_t` alias is deprecated on musl only, and both shipped musl targets are 64-bit.
    #[allow(deprecated)]
    let t = libc::time_t::try_from(secs).ok()?;
    // SAFETY: `tzset` takes no arguments and only (re)reads `TZ` into the C library's zone
    // state. Reading the environment races only with a concurrent `setenv`/`unsetenv`, and
    // leadhand never changes its own environment.
    unsafe { tzset() };
    // SAFETY: `tm` is a zeroed, valid `struct tm` owned by this frame, and `localtime_r`
    // writes only into it (the reentrant form: no shared static buffer). `t` is a live local
    // read through a shared pointer. On failure it returns null and `tm` is not used.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return None;
        }
        tm
    };
    let month = u32::try_from(tm.tm_mon + 1).ok()?;
    let day = u32::try_from(tm.tm_mday).ok()?;
    Some((tm.tm_year.checked_add(1900)?, month, day))
}

/// Marks every descriptor above 2 close-on-exec, so that none this process inherited without
/// the flag reaches a child it starts: Python's `Popen(close_fds=True)` keeps them out of
/// Codex. The descriptors are listed from `/dev/fd` (macOS) or `/proc/self/fd` (Linux); the
/// process keeps them open itself.
pub fn keep_inherited_fds_from_children() -> io::Result<()> {
    let listing = if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    let fds: Vec<RawFd> = std::fs::read_dir(listing)?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|fd| *fd > 2)
        .collect();
    for fd in fds {
        // SAFETY: `fcntl(2)` with `F_GETFD` and `F_SETFD` on a descriptor number only reads and
        // sets that descriptor's close-on-exec flag, and touches no memory. The number need not
        // still be open: the listing's own directory descriptor is closed by now, and a closed
        // number fails with EBADF, which is skipped. Setting the flag on a descriptor this
        // process opened itself changes nothing, since Rust opens every file close-on-exec.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
    Ok(())
}

// --------------------------------------------------------------------------
// The launcher's signal forwarding

/// Where a forwarded signal goes (`launch._supervise`'s `forward`): 0 before the child is
/// named (the signal is kept as pending), its pid while it runs, -1 once it has exited (the
/// signal is dropped: once reaped, the pid may be another process's).
static FORWARD_TO: AtomicI32 = AtomicI32::new(0);
/// The signals that arrived before the child was named, in order (at most `MAX_PENDING`).
const MAX_PENDING: usize = 8;
static PENDING: [AtomicI32; MAX_PENDING] = [const { AtomicI32::new(0) }; MAX_PENDING];
static PENDING_COUNT: AtomicUsize = AtomicUsize::new(0);
/// How many signals the handler has handled, whatever it did with them; and how many of them
/// it sent the child.
static HANDLED: AtomicUsize = AtomicUsize::new(0);
static FORWARDED: AtomicUsize = AtomicUsize::new(0);
/// Whether a `Forwarding` is installed: there is one handler per process.
static FORWARDING: AtomicBool = AtomicBool::new(false);

/// The handler `forward_signals` installs. It runs in signal context, so it only reads and
/// writes atomics and makes one `kill(2)` call, all async-signal-safe; `errno` is kept for
/// the code it interrupted (rustix calls libc's `kill` on macOS, which may set it).
extern "C" fn forward(sig: c_int) {
    let saved = errno::get();
    match FORWARD_TO.load(Ordering::SeqCst) {
        0 => {
            let at = PENDING_COUNT.fetch_add(1, Ordering::SeqCst);
            if let Some(slot) = PENDING.get(at) {
                slot.store(sig, Ordering::SeqCst);
            }
        }
        pid if pid > 0 => {
            // `pid` is the child, which is not reaped until `child_exited` has set `FORWARD_TO`
            // to -1 (the caller waits with `WNOWAIT` first), so it cannot be another process's
            // pid. `kill(2)` is async-signal-safe, and the conversions allocate nothing. A
            // failure (the child is a zombie) is ignored, as the Python ignores
            // ProcessLookupError.
            if let (Some(pid), Some(sig)) = (Pid::from_raw(pid), Signal::from_named_raw(sig)) {
                let _ = rustix::process::kill_process(pid, sig);
            }
            FORWARDED.fetch_add(1, Ordering::SeqCst);
        }
        _ => {}
    }
    HANDLED.fetch_add(1, Ordering::SeqCst);
    errno::set(saved);
}

/// `errno`, read and restored around the handler's `kill`.
mod errno {
    #[cfg(target_os = "linux")]
    use libc::__errno_location as location;
    #[cfg(target_os = "macos")]
    use libc::__error as location;

    pub(super) fn get() -> libc::c_int {
        // SAFETY: `location()` returns this thread's own `errno` slot, valid for the life of
        // the thread; reading an `int` from it is what reading `errno` means.
        unsafe { *location() }
    }

    pub(super) fn set(value: libc::c_int) {
        // SAFETY: as in `get`: the pointer is this thread's own `errno`, writable.
        unsafe { *location() = value };
    }
}

/// SIGINT and SIGTERM (or whichever `signals`) forwarded to the launcher's child, as
/// `launch._supervise` forwards them: kept as pending until `forward_to` names the child,
/// then sent to it, and dropped once `child_exited` says it has exited. Dropping this
/// restores the dispositions it replaced, as the Python restores its previous handlers.
pub struct Forwarding {
    previous: Vec<(Signal, libc::sigaction)>,
}

/// Installs the forwarding handler for `signals`. An error when one is installed already
/// (there is one handler per process) or `sigaction(2)` fails; nothing stays installed then.
pub fn forward_signals(signals: &[Signal]) -> io::Result<Forwarding> {
    if FORWARDING.swap(true, Ordering::SeqCst) {
        return Err(io::Error::other("signal forwarding is installed already"));
    }
    FORWARD_TO.store(0, Ordering::SeqCst);
    PENDING_COUNT.store(0, Ordering::SeqCst);
    for slot in &PENDING {
        slot.store(0, Ordering::SeqCst);
    }
    let mut installed = Forwarding {
        previous: Vec::new(),
    };
    for &sig in signals {
        // SAFETY: an all-zero `sigaction` is a valid value of the plain C struct (no handler,
        // an empty mask, no flags); the fields that matter are set below.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = forward as extern "C" fn(c_int) as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        // SAFETY: as above, for the struct that receives the previous action.
        let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: `action.sa_mask` is a valid `sigset_t` owned here; `sigemptyset` only
        // writes it. Then `sigaction(2)` reads `action` and writes `old`, both live locals.
        // The handler it installs (`forward`) is async-signal-safe (see there).
        let failed = unsafe {
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(sig.as_raw(), &action, &mut old) != 0
        };
        if failed {
            let err = io::Error::last_os_error();
            drop(installed);
            return Err(err);
        }
        installed.previous.push((sig, old));
    }
    Ok(installed)
}

impl Forwarding {
    /// The signals that arrived before the child was named, in order.
    pub fn pending(&self) -> Vec<Signal> {
        let count = PENDING_COUNT.load(Ordering::SeqCst).min(MAX_PENDING);
        PENDING[..count]
            .iter()
            .filter_map(|slot| Signal::from_named_raw(slot.load(Ordering::SeqCst)))
            .collect()
    }

    /// Names the child: every signal from now on is sent to `pid`. Returns the signals that
    /// arrived before, for the caller to send it (`for signum in pending: forward(signum)`).
    pub fn forward_to(&self, pid: i32) -> Vec<Signal> {
        FORWARD_TO.store(pid, Ordering::SeqCst);
        self.pending()
    }

    /// The child has exited and is about to be reaped: signals from now on are dropped
    /// (`if child.returncode is not None: return`).
    pub fn child_exited(&self) {
        FORWARD_TO.store(-1, Ordering::SeqCst);
    }

    /// How many signals the handler has handled so far, and how many of them it sent the
    /// child (the signals `forward_to` returns are the caller's to send, and not counted).
    pub fn counts(&self) -> (usize, usize) {
        (
            HANDLED.load(Ordering::SeqCst),
            FORWARDED.load(Ordering::SeqCst),
        )
    }
}

impl Drop for Forwarding {
    fn drop(&mut self) {
        for (sig, old) in self.previous.drain(..).rev() {
            // SAFETY: `old` is the action `sigaction(2)` returned for `sig`, restored as it
            // was; the pointer for the replaced action is null, which the call allows.
            unsafe { libc::sigaction(sig.as_raw(), &old, std::ptr::null_mut()) };
        }
        FORWARD_TO.store(0, Ordering::SeqCst);
        FORWARDING.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs::File;
    use std::os::fd::{AsFd, AsRawFd, OwnedFd};
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Child, Stdio};

    use rustix::io::FdFlags;
    use rustix::process::{Pid, getpgrp, getpid, getsid};

    use super::*;

    /// A child process this test started: killed and reaped when the test ends.
    pub(crate) struct Kid(pub Child);

    impl Kid {
        pub(crate) fn pid(&self) -> i32 {
            i32::try_from(self.0.id()).unwrap()
        }
    }

    impl Drop for Kid {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// `sleep 30`, in a new session when `detach`.
    pub(crate) fn sleeper(detach: bool) -> Kid {
        let mut cmd = Command::new("sleep");
        cmd.arg("30").stdin(Stdio::null());
        if detach {
            detach_session(&mut cmd);
        }
        Kid(cmd.spawn().expect("spawn sleep"))
    }

    #[test]
    fn session_zero_is_unknown_even_when_errno_still_says_no_process() {
        assert_eq!(session_result(0, libc::ESRCH), Err(Errno::INVAL));
        assert_eq!(session_result(-1, libc::ESRCH), Err(Errno::SRCH));
        assert_eq!(session_result(-1, libc::EPERM), Err(Errno::PERM));
        assert_eq!(
            session_result(70, libc::ESRCH),
            Ok(Pid::from_raw(70).unwrap())
        );
    }

    #[test]
    fn session_id_of_a_detached_child_is_its_pid_until_reaped() {
        let kid = sleeper(true);
        let pid = Pid::from_child(&kid.0);
        assert_eq!(session_id(pid), Ok(pid));
        drop(kid);
        assert_eq!(session_id(pid), Err(Errno::SRCH));
    }

    #[test]
    fn detached_child_has_new_session() {
        let kid = sleeper(true);
        let pid = kid.pid();
        let info = proc_info(pid).expect("our own child is in the table");
        assert_eq!((info.ppid, info.pgid), (getpid().as_raw_pid(), pid));
        let sid = getsid(Pid::from_raw(pid)).unwrap();
        assert_eq!(sid.as_raw_pid(), pid, "the child leads a new session");
        assert_ne!(getsid(None).unwrap(), sid);

        let plain = sleeper(false);
        let info = proc_info(plain.pid()).unwrap();
        assert_eq!(
            info.pgid,
            getpgrp().as_raw_pid(),
            "without it, the child stays in our group"
        );
        assert_eq!(
            getsid(Pid::from_raw(plain.pid())).unwrap(),
            getsid(None).unwrap()
        );
    }

    /// Whether `fd` is open in a `test -e /dev/fd/<fd>` child, passed to it or not.
    fn open_in_child(fd: BorrowedFd, pass: bool) -> bool {
        let mut cmd = Command::new("test");
        cmd.arg("-e")
            .arg(format!("/dev/fd/{}", fd.as_raw_fd()))
            .stdin(Stdio::null());
        if pass {
            pass_fd_to_child(&mut cmd, fd);
        }
        cmd.status().expect("run test").success()
    }

    #[test]
    fn pass_fd_to_child_keeps_only_that_descriptor_open() {
        let dir = tempfile::tempdir().unwrap();
        let passed = File::create(dir.path().join("passed")).unwrap();
        let kept = File::create(dir.path().join("kept")).unwrap();
        assert!(open_in_child(passed.as_fd(), true));
        assert!(
            !open_in_child(kept.as_fd(), false),
            "close-on-exec by default"
        );
        // The flag is cleared in the child only.
        assert!(
            rustix::io::fcntl_getfd(&passed)
                .unwrap()
                .contains(FdFlags::CLOEXEC)
        );

        // The number is checked to be the same file in the child: when it names another
        // file by then, the spawn fails instead of clearing the flag on the wrong descriptor.
        let mut swapped: OwnedFd = File::create(dir.path().join("swapped")).unwrap().into();
        let mut cmd = Command::new("true");
        pass_fd_to_child(&mut cmd, swapped.as_fd());
        rustix::io::dup2(&kept, &mut swapped).unwrap();
        fcntl_setfd(&swapped, FdFlags::CLOEXEC).unwrap();
        assert!(cmd.status().is_err(), "another file under the number");
        // Closed before the spawn: the number names nothing, or something opened since.
        let gone = File::create(dir.path().join("gone")).unwrap();
        let mut cmd = Command::new("true");
        pass_fd_to_child(&mut cmd, gone.as_fd());
        drop(gone);
        assert!(cmd.status().is_err(), "a closed descriptor");
    }

    #[test]
    fn a_lookup_tells_a_missing_process_from_a_found_one() {
        let me = getpid().as_raw_pid();
        let kid = sleeper(false);
        for pid in [me, kid.pid()] {
            match proc_lookup(pid) {
                Lookup::Found(info) => assert_eq!((info.pid, info.zombie), (pid, false)),
                other => panic!("pid {pid}: {other:?}"),
            }
        }
        for pid in [0, -1, (1 << 22) + 12345] {
            assert_eq!(proc_lookup(pid), Lookup::Missing, "pid {pid}");
        }
    }

    #[test]
    fn a_session_listing_holds_its_processes_and_fails_closed() {
        let me = getpid().as_raw_pid();
        let ours = getsid(None).unwrap().as_raw_pid();
        let listed = session_procs(ours).expect("the table reads");
        assert!(
            listed.iter().any(|p| p.pid == me && !p.zombie),
            "this process is not in its own session's listing: {listed:?}"
        );
        // A child in a session of its own (this test binary, waiting for its stdin to close)
        // is listed there, alone, and not in ours.
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["sys::tests::start_child", "--exact", "--test-threads=1"])
            .env(START_CHILD, "wait")
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
        detach_session(&mut cmd);
        let kid = Kid(cmd.spawn().expect("spawn the test binary"));
        let theirs = session_procs(kid.pid()).expect("the table reads");
        assert_eq!(
            theirs.iter().map(|p| p.pid).collect::<Vec<_>>(),
            [kid.pid()]
        );
        let listed = session_procs(ours).expect("the table reads");
        assert!(!listed.iter().any(|p| p.pid == kid.pid()));
        // A session that does not exist, and none at all.
        assert_eq!(session_procs((1 << 22) + 12345), Some(vec![]));
        assert_eq!(session_procs(0), Some(vec![]));
        assert_eq!(session_procs(-1), Some(vec![]));
        // A table that cannot be read (the testing build's hook, in a child: it is the
        // whole process's) gives no listing at all.
        #[cfg(feature = "testing")]
        assert_eq!(
            start_with(
                "session",
                &[
                    ("LEADHAND_TESTING", "1"),
                    ("LEADHAND_TEST_PROC_TABLE", "unreadable")
                ]
            ),
            "None"
        );
    }

    /// The device and inode of the file at `path`.
    fn file_of(path: impl AsRef<std::path::Path>) -> (u64, u64) {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).unwrap();
        (meta.dev(), meta.ino())
    }

    #[test]
    fn the_file_a_process_runs_is_the_kernels_record_whatever_its_arguments_say() {
        let me = getpid().as_raw_pid();
        let own = std::env::current_exe().unwrap();
        assert_eq!(exe_file(me), Some(file_of(&own)));
        // A child running `/bin/sleep` whose argument area names this binary: what it runs
        // is `/bin/sleep` all the same.
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg0(&own).arg("30").stdin(Stdio::null());
        let kid = Kid(cmd.spawn().expect("spawn /bin/sleep"));
        assert_eq!(exe_file(kid.pid()), Some(file_of("/bin/sleep")));
        assert_ne!(exe_file(kid.pid()), exe_file(me));
        // Once it is gone there is nothing to read, nor is there of a pid no process has.
        let pid = kid.pid();
        drop(kid);
        for pid in [pid, 0, -1, (1 << 22) + 12345] {
            assert_eq!(exe_file(pid), None, "pid {pid}");
        }
    }

    #[test]
    fn env_has_is_none_for_a_missing_process() {
        assert_eq!(env_has(0, b"A=1"), None);
        assert_eq!(env_has((1 << 22) + 12345, b"A=1"), None);
    }

    /// Whether a sandbox can be put on a new process from here, by the system's own tool,
    /// which fails inside a sandbox before it runs anything. It is what `sandboxed`'s answer
    /// about this process is checked against, and takes no part in that answer.
    #[cfg(target_os = "macos")]
    pub(crate) fn a_sandbox_can_be_started_here() -> bool {
        let out = Command::new("/usr/bin/sandbox-exec")
            .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
            .stdin(Stdio::null())
            .output()
            .expect("run sandbox-exec");
        out.status.success()
    }

    /// These tests run in a sandbox when Claude Code runs them and in none on CI, and mean
    /// something in both: each expected answer is written for either.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_process_is_sandboxed_as_the_system_says_and_its_children_are_as_it_is() {
        let me = getpid().as_raw_pid();
        let inside = sandboxed(me).expect("an answer about this process");
        assert_eq!(inside, !a_sandbox_can_be_started_here());
        // A child is in its parent's sandbox, or in none as its parent is, and stays so in a
        // session of its own.
        for detach in [false, true] {
            let kid = sleeper(detach);
            assert_eq!(
                sandboxed(kid.pid()).ok(),
                Some(inside),
                "detached: {detach}"
            );
        }
        // `launchd` is in none.
        assert_eq!(sandboxed(1).ok(), Some(false));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_sandbox_says_which_paths_a_process_may_write() {
        let me = getpid().as_raw_pid();
        let inside = sandboxed(me).expect("an answer about this process");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        File::create(&file).unwrap();
        // The temporary folder is this test's to write: its sandbox grants it, or it has none.
        // `/Users` is no sandbox's to write, and a process in none may write whatever is
        // there, as far as a sandbox goes.
        let users = Path::new("/Users");
        let kid = sleeper(true);
        for pid in [me, kid.pid()] {
            assert_eq!(sandbox_may_write(pid, dir.path()).ok(), Some(true));
            assert_eq!(sandbox_may_write(pid, &file).ok(), Some(true));
            assert_eq!(sandbox_may_write(pid, users).ok(), Some(!inside));
        }
        assert_eq!(sandbox_may_write(1, dir.path()).ok(), Some(true));
        assert_eq!(sandbox_may_write(1, users).ok(), Some(true));
        // A path that isn't there is never one a process may write, in a sandbox or in none.
        let missing = dir.path().join("missing");
        for pid in [me, 1] {
            assert_ne!(sandbox_may_write(pid, &missing).ok(), Some(true), "{pid}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_sandbox_gives_no_answer_about_what_is_no_live_process_or_no_whole_path() {
        use std::os::unix::ffi::OsStrExt;

        let me = getpid().as_raw_pid();
        let dir = tempfile::tempdir().unwrap();
        for pid in [0, -1, (1 << 22) + 12345] {
            assert!(sandboxed(pid).is_err(), "pid {pid}");
            assert!(sandbox_may_write(pid, dir.path()).is_err(), "pid {pid}");
        }
        // A process that has exited, before it is reaped and after.
        let mut kid = sleeper(false);
        let pid = kid.pid();
        kid.0.kill().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !matches!(proc_lookup(pid), Lookup::Found(info) if info.zombie) {
            assert!(
                std::time::Instant::now() < deadline,
                "the child never exited"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(sandboxed(pid).is_err(), "a zombie");
        assert!(sandbox_may_write(pid, dir.path()).is_err(), "a zombie");
        kid.0.wait().unwrap();
        assert!(sandboxed(pid).is_err(), "reaped");
        assert!(sandbox_may_write(pid, dir.path()).is_err(), "reaped");
        // A path that isn't absolute, and one that holds a NUL byte.
        assert!(sandbox_may_write(me, Path::new("relative")).is_err());
        let cut = std::ffi::OsStr::from_bytes(b"/tmp/cut\0short");
        assert!(sandbox_may_write(me, Path::new(cut)).is_err());
    }

    /// Waits until the table shows that the child `pid`, which nothing has reaped, has exited.
    fn until_exited(pid: i32) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !matches!(proc_lookup(pid), Lookup::Found(info) if info.zombie) {
            assert!(
                std::time::Instant::now() < deadline,
                "the child never exited"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn a_process_runs_then_is_ending_then_is_missing() {
        let me = getpid().as_raw_pid();
        let mut kid = sleeper(false);
        let pid = kid.pid();
        for running in [me, pid] {
            match proc_life(running) {
                Life::Running(info) => assert_eq!((info.pid, info.zombie), (running, false)),
                other => panic!("pid {running}: {other:?}"),
            }
        }
        // Exited and not reaped, it is ending; reaped, it is missing.
        kid.0.kill().unwrap();
        until_exited(pid);
        match proc_life(pid) {
            Life::Ending(info) => assert_eq!((info.pid, info.zombie), (pid, true)),
            other => panic!("a zombie: {other:?}"),
        }
        kid.0.wait().unwrap();
        assert_eq!(proc_life(pid), Life::Missing, "reaped");
        for pid in [0, -1, (1 << 22) + 12345] {
            assert_eq!(proc_life(pid), Life::Missing, "pid {pid}");
        }
    }

    /// Runs `/usr/bin/true` `n` times, one after another. `watch` is given each child's pid
    /// again and again, from its start until the table shows that it has exited, and once more
    /// then; the child is reaped after that, so that its pid is its own all the while.
    #[cfg(target_os = "macos")]
    fn each_short_life(n: usize, mut watch: impl FnMut(i32)) {
        for _ in 0..n {
            let mut child = Command::new("/usr/bin/true")
                .stdin(Stdio::null())
                .spawn()
                .expect("spawn true");
            let pid = i32::try_from(child.id()).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !matches!(proc_lookup(pid), Lookup::Found(info) if info.zombie) {
                watch(pid);
                assert!(
                    std::time::Instant::now() < deadline,
                    "the child never exited"
                );
            }
            watch(pid);
            child.wait().unwrap();
        }
    }

    /// While a process exits, the table's entry for it reads as a running process's does
    /// (`proc_lookup`) until the exit is complete. `proc_life` tells the two apart from the
    /// moment the exit begins.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_process_that_has_begun_to_exit_is_ending_before_it_is_a_zombie() {
        let mut exiting = 0;
        let mut ended: Option<i32> = None;
        each_short_life(100, |pid| {
            let life = proc_life(pid);
            let plain = proc_lookup(pid);
            match life {
                // Once it is ending it never runs again.
                Life::Running(info) => {
                    assert_eq!(info.pid, pid);
                    assert_ne!(ended, Some(pid), "pid {pid} ran again");
                }
                Life::Ending(info) => {
                    assert_eq!(info.pid, pid);
                    ended = Some(pid);
                    if matches!(plain, Lookup::Found(still) if !still.zombie) {
                        exiting += 1;
                    }
                }
                Life::Missing => ended = Some(pid),
                Life::Unreadable => panic!("pid {pid}: the table can't say"),
            }
        });
        assert!(
            exiting > 0,
            "no child was seen exiting before it was a zombie"
        );
    }

    /// While a process exits the system answers about it as about one that is gone: in a
    /// sandbox, and allowed to write nothing. That is no answer about it, though the table
    /// still lists it.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_sandbox_gives_no_answer_about_a_process_that_has_begun_to_exit() {
        let me = getpid().as_raw_pid();
        let inside = sandboxed(me).expect("an answer about this process");
        let dir = tempfile::tempdir().unwrap();
        let (mut answers, mut refusals) = (0, 0);
        each_short_life(100, |pid| {
            // A child is as its parent is and may write what its parent may, for as long as
            // it runs: every answer about it says so, or is an error.
            match sandbox_may_write(pid, dir.path()) {
                Ok(may) => {
                    assert!(may, "pid {pid} may not write the temporary folder");
                    answers += 1;
                }
                Err(_) => refusals += 1,
            }
            match sandboxed(pid) {
                Ok(is) => assert_eq!(is, inside, "pid {pid}"),
                Err(_) => refusals += 1,
            }
        });
        // Both were seen: an answer while a child ran, and none once it had exited.
        assert!(
            answers > 0 && refusals > 0,
            "{answers} answers, {refusals} refusals"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn every_process_there_is_is_listed_by_its_pid_once() {
        let me = getpid().as_raw_pid();
        let parent = rustix::process::getppid().unwrap().as_raw_pid();
        let kid = sleeper(true);
        // A child that has exited and is not reaped is listed still.
        let mut dead = sleeper(false);
        let gone = dead.pid();
        dead.0.kill().unwrap();
        until_exited(gone);
        let pids = all_pids().expect("the pids list");
        for pid in [me, parent, 1, kid.pid(), gone] {
            assert!(pids.contains(&pid), "pid {pid} is not listed");
        }
        let mut once = pids.clone();
        once.sort_unstable();
        once.dedup();
        assert_eq!(once.len(), pids.len(), "a pid is listed twice");
        // Reaped, it is listed no more.
        dead.0.wait().unwrap();
        let pids = all_pids().expect("the pids list");
        assert!(!pids.contains(&gone), "a reaped child is listed");
        assert!(pids.contains(&kid.pid()));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn only_macos_lists_every_pid_at_one_moment() {
        assert_eq!(all_pids(), None);
    }

    /// A table that cannot be read (the testing build's hook, in a child: it is the whole
    /// process's) lists no pid and shows no process's life.
    #[cfg(feature = "testing")]
    #[test]
    fn a_table_that_cannot_be_read_lists_no_pid_and_shows_no_life() {
        let unreadable = [
            ("LEADHAND_TESTING", "1"),
            ("LEADHAND_TEST_PROC_TABLE", "unreadable"),
        ];
        assert_eq!(start_with("table", &unreadable), "None Unreadable");
        let readable = if cfg!(target_os = "macos") {
            "Some(true) Running"
        } else {
            "None Running"
        };
        assert_eq!(start_with("table", &[("LEADHAND_TESTING", "1")]), readable);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn only_macos_has_a_sandbox_to_ask() {
        let me = getpid().as_raw_pid();
        let kind = |answer: io::Result<bool>| answer.map_err(|e| e.kind());
        assert_eq!(kind(sandboxed(me)), Err(io::ErrorKind::Unsupported));
        assert_eq!(
            kind(sandbox_may_write(me, Path::new("/"))),
            Err(io::ErrorKind::Unsupported)
        );
    }

    /// The check `start_child` makes, when its variable names one: `sighup` or `descriptors`.
    const START_CHILD: &str = "LEADHAND_TEST_SYS_START";

    /// The runner's start steps change the whole process (a signal disposition, every
    /// descriptor's flag), so they are checked in this test binary run again as a child. It
    /// prints `verdict: …` and exits.
    #[test]
    fn start_child() {
        let Some(what) = std::env::var_os(START_CHILD) else {
            return;
        };
        let verdict = match what.to_str() {
            Some("sighup") => {
                // A child that sends itself SIGHUP, before and after.
                let hup = || {
                    Command::new("sh")
                        .args(["-c", "kill -HUP $$; echo survived"])
                        .stdin(Stdio::null())
                        .output()
                        .unwrap()
                };
                let before = hup();
                ignore_sighup();
                let after = hup();
                format!(
                    "{:?} {:?} {}",
                    before.status.signal(),
                    after.status.code(),
                    String::from_utf8_lossy(&after.stdout).trim()
                )
            }
            Some("descriptors") => {
                // A descriptor this process has without close-on-exec, as one it inherited.
                let path =
                    std::env::temp_dir().join(format!("leadhand-start-{}", getpid().as_raw_pid()));
                let file = File::create(&path).unwrap();
                let fd = rustix::io::fcntl_dupfd_cloexec(&file, 60).unwrap();
                fcntl_setfd(&fd, FdFlags::empty()).unwrap();
                let before = open_in_child(fd.as_fd(), false);
                keep_inherited_fds_from_children().unwrap();
                let after = open_in_child(fd.as_fd(), false);
                let flagged = fcntl_getfd(&fd).unwrap().contains(FdFlags::CLOEXEC);
                let _ = std::fs::remove_file(&path);
                format!("{before} {after} {flagged}")
            }
            Some("forwarding") => forwarding_verdict(),
            Some("session") => {
                let sid = getsid(None).unwrap().as_raw_pid();
                format!("{:?}", session_procs(sid).map(|found| found.len()))
            }
            Some("table") => {
                let me = getpid().as_raw_pid();
                let life = match proc_life(me) {
                    Life::Running(_) => "Running",
                    Life::Ending(_) => "Ending",
                    Life::Missing => "Missing",
                    Life::Unreadable => "Unreadable",
                };
                format!("{:?} {life}", all_pids().map(|pids| pids.contains(&me)))
            }
            Some("wait") => {
                let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new());
                "waited".into()
            }
            _ => "unknown".into(),
        };
        println!("verdict: {verdict}");
        std::process::exit(0);
    }

    /// `start_child`'s verdict on `what`.
    fn start(what: &str) -> String {
        start_with(what, &[])
    }

    /// `start`, the child's environment also holding `vars`.
    fn start_with(what: &str, vars: &[(&str, &str)]) -> String {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "sys::tests::start_child",
                "--exact",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(START_CHILD, what)
            .envs(vars.iter().copied())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        // libtest prints the test's name first, on the same line.
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .find_map(|l| l.split_once("verdict: ").map(|(_, v)| v))
            .unwrap_or_else(|| panic!("no verdict: {text}{}", String::from_utf8_lossy(&out.stderr)))
            .to_string()
    }

    #[test]
    fn ignore_sighup_is_inherited_across_exec() {
        // Before: the child dies of SIGHUP (here SIGHUP has its default action). After: it
        // inherits SIGHUP ignored, survives its own, and goes on.
        assert_eq!(
            start("sighup"),
            format!("Some({}) Some(0) survived", libc::SIGHUP)
        );
    }

    /// The launcher's forwarding, in a child test process (a signal to the whole process):
    /// whether a second install is refused, the signals pending before a child is named and
    /// those `forward_to` returns, how the named child ended, whether a child named after
    /// `child_exited` was spared, the handler's counts, and whether SIGTERM's default
    /// disposition came back.
    fn forwarding_verdict() -> String {
        let fwd = forward_signals(&[Signal::INT, Signal::TERM]).unwrap();
        let twice = forward_signals(&[Signal::TERM]).is_err();
        let raise = |sig: Signal| {
            let (before, _) = fwd.counts();
            rustix::process::kill_process(getpid(), sig).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while fwd.counts().0 == before && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let raw = |sigs: Vec<Signal>| sigs.iter().map(|s| s.as_raw()).collect::<Vec<_>>();
        // Before a child: kept, and the process lives on.
        raise(Signal::INT);
        let pending = raw(fwd.pending());
        let mut kid = sleeper(false);
        let to_send = raw(fwd.forward_to(kid.pid()));
        raise(Signal::TERM);
        let ended = kid.0.wait().unwrap().signal();
        // A child that has exited (as far as the handler knows) gets nothing.
        let mut spared = sleeper(false);
        fwd.forward_to(spared.pid());
        fwd.child_exited();
        raise(Signal::TERM);
        std::thread::sleep(std::time::Duration::from_millis(100));
        let alive = spared.0.try_wait().unwrap().is_none();
        let (handled, forwarded) = fwd.counts();
        drop(fwd);
        // SAFETY: an all-zero `sigaction` is a valid value of the C struct; `sigaction(2)`
        // with a null new action only writes the current one into `now`, a live local.
        let restored = unsafe {
            let mut now: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGTERM, std::ptr::null(), &mut now);
            now.sa_sigaction == libc::SIG_DFL
        };
        format!(
            "{twice} {pending:?} {to_send:?} {ended:?} {alive} {handled} {forwarded} {restored}"
        )
    }

    #[test]
    fn signals_are_forwarded_to_the_child_only_while_it_runs() {
        assert_eq!(
            start("forwarding"),
            format!(
                "true [{int}] [{int}] Some({term}) true 3 1 true",
                int = libc::SIGINT,
                term = libc::SIGTERM
            )
        );
    }

    #[test]
    fn local_date_is_pythons_local_date() {
        // The current time, and times around year and day ends, in this process's zone and in
        // two fixed ones, as Python's date.fromtimestamp gives them: the C library's
        // `localtime`, which `date` prints too.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let times = [
            now,
            0,
            951_782_400,
            1_767_225_599,
            1_767_225_600,
            1_794_268_800,
        ];
        let date = |t: i64| {
            // BSD `date` takes the time with `-r`, GNU `date` with `-d @`.
            let at = if cfg!(target_os = "macos") {
                ["-r".to_string(), t.to_string()]
            } else {
                ["-d".to_string(), format!("@{t}")]
            };
            let out = Command::new("/bin/date")
                .args(at)
                .arg("+%Y-%m-%d")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout)
                .unwrap()
                .trim_end()
                .to_string()
        };
        let theirs: Vec<String> = times.iter().map(|t| date(*t)).collect();
        let ours: Vec<String> = times
            .iter()
            .map(|t| {
                let (y, m, d) = local_date(*t).unwrap();
                format!("{y:04}-{m:02}-{d:02}")
            })
            .collect();
        assert_eq!(ours.join(" "), theirs.join(" "));
        // In a child with TZ set, so this process's own zone is left alone: Tokyo is a day
        // ahead of UTC at 20:00 UTC, Honolulu a day behind at 05:00 UTC.
        for (tz, t, want) in [
            ("Asia/Tokyo", 1_767_211_200, "2026-01-01"),
            ("Pacific/Honolulu", 1_767_243_600, "2025-12-31"),
            ("UTC", 1_767_225_599, "2025-12-31"),
        ] {
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "sys::tests::local_date_in_child", "--nocapture"])
                .env("TZ", tz)
                .env("LEADHAND_LOCAL_DATE_AT", t.to_string())
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                text.contains(&format!("local date: {want}\n")),
                "{tz}: {text}"
            );
        }
    }

    /// Prints the local date at `$LEADHAND_LOCAL_DATE_AT`; run by the test above in a child.
    #[test]
    fn local_date_in_child() {
        if let Some(t) = std::env::var_os("LEADHAND_LOCAL_DATE_AT") {
            let (y, m, d) = local_date(t.to_str().unwrap().parse().unwrap()).unwrap();
            println!("local date: {y:04}-{m:02}-{d:02}");
        }
    }

    #[test]
    fn inherited_descriptors_are_kept_from_children() {
        // Before: a child inherits the descriptor. After: it does not, and it is marked
        // close-on-exec, still open here.
        assert_eq!(start("descriptors"), "true false true");
    }
}
