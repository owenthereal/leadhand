//! Writer coverage (design E2, D19): the mechanism that holds every descendant of every Bash
//! call a worker made, from the call's start through the handback, whatever process group or
//! session the descendant moved to. Without one, `account` accounts for nothing.
//!
//! `for_mode` says which mechanism a launch has: the sandbox's profile for a guarded launch on
//! macOS, and none for an unguarded launch there or for any launch on Linux. The census alone
//! never accounts for every writer: a process can leave a recorded call's tree after its last
//! record. A launch with none by rule is accounted at a handback by what the census attributes
//! alone (`Reach::Attributed`), which is the limit such a launch is named with; in recovery it
//! accounts for nothing. A guarded launch on macOS whose mechanism is missing accounts for
//! nothing at either.
//!
//! The sandbox's profile is the one mechanism built (`Sandbox`). On macOS a process keeps for
//! life the sandbox it started in, so a launch's processes are those the sandbox answers for
//! as only that launch's settings have it (`is_launchs`), about two folders the launcher
//! makes for the launch (`SandboxFolders`) and records once the rule is seen to hold a live
//! call of the launch (`prove`, `record_folders`). `of_launch` gives a dispatch the sandbox of
//! the launch its worker ran under. A launch with no folders recorded has the mechanism's
//! name alone, which holds nothing.
//!
//! A testing build can stand a test mechanism in, or none (`LEADHAND_TEST_COVERAGE`), which a
//! release build never reads.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use rustix::process::getpid;
use serde::{Deserialize, Serialize};

use super::census::ProcRecord;
use super::{Gap, When};
use crate::error::Error;
use crate::launch::GuardMode;
use crate::launch::lock::is_launch_nonce;
use crate::procs::ProcId;
use crate::pytext::py_repr;
use crate::state::RunPaths;
use crate::store::{fsync_dir, parent, write_json_atomic};
use crate::sys::{self, Life, ProcInfo};
use crate::wire::PyStr;

/// A coverage mechanism.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mechanism {
    /// The launcher as the child subreaper of `claude`'s tree, so an orphan stays below it.
    /// It lives in the launcher, and covers nothing once the launcher is gone.
    LauncherSubreaper,
    /// The session's sandbox profile, which every descendant keeps for life.
    SandboxProfile,
    /// The census with nothing behind it: never enough on its own.
    CensusOnly,
    /// No mechanism, by rule (`established`): at a handback, what the census attributes is
    /// all that is stopped (`Reach::Attributed`); in recovery nothing can be accounted for.
    None,
    /// A testing build's stand-in (`LEADHAND_TEST_COVERAGE=covers`): it holds every process
    /// the census records for the dispatch, and vouches that there is no other. It follows
    /// `Coverage::held`'s contract: it never returns `claude` or one of its helpers unless
    /// the census names it.
    #[cfg(feature = "testing")]
    Test,
}

/// The mechanism established for a launch in `mode` on this platform (`established`). In a
/// testing build with the hooks on, `LEADHAND_TEST_COVERAGE` stands another in: `covers` the
/// test mechanism, `none` no mechanism, on every platform.
pub fn for_mode(mode: GuardMode) -> Mechanism {
    #[cfg(feature = "testing")]
    match crate::testing::test_coverage() {
        Some(true) => return Mechanism::Test,
        Some(false) => return Mechanism::None,
        None => {}
    }
    established(cfg!(target_os = "macos"), mode)
}

/// The mechanism established for a launch in `mode`, on macOS (`macos`) or on Linux: what the
/// live probes of the worker's lifetime showed to hold every writer (design D, F6).
///
/// - A guarded launch on macOS: the sandbox's profile, which the guard puts every worker's
///   call under.
/// - An unguarded launch on macOS: none. A call there can run outside the sandbox (the
///   sandbox off, a command the operator excludes from it, a call that asks to), and leave a
///   writer no sandbox marks; nothing records which calls did.
/// - Linux, in either mode: none yet. No live probe has run there.
fn established(macos: bool, mode: GuardMode) -> Mechanism {
    match (macos, mode) {
        (true, GuardMode::On) => Mechanism::SandboxProfile,
        (true, GuardMode::Off) | (false, _) => Mechanism::None,
    }
}

/// What the sandbox says of one process, for a launch's two folders (`SandboxFolders`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Answers {
    /// Whether it runs in a sandbox at all.
    pub sandboxed: bool,
    /// Whether its sandbox lets it write the folder the launch's settings grant.
    pub granted: bool,
    /// Whether its sandbox lets it write the control beside that folder, which the launch's
    /// settings don't grant.
    pub control: bool,
}

/// Whether a process the sandbox answers so about runs under the launch's own profile: it is
/// in a sandbox, which lets it write the folder that only this launch's settings grant, and
/// not the control beside it.
///
/// Every other process fails one of the three:
///
/// - a process in no sandbox, the operator's own or leadhand's, fails the first;
/// - a process of another session, wherever it was started, or of another guarded launch,
///   fails the second: no other settings name this launch's folder, which is new with the
///   launch and outside what any other session's sandbox grants by itself (its start folder,
///   the temporary folders);
/// - a process whose sandbox grants a folder above the launch's (a session started in the
///   operator's home folder, say) may write the control as well, and fails the third.
///
/// The workspace is not asked about. The same settings that grant it grant the folder, so it
/// would add nothing; and a worker can take its own workspace away for a moment, when the
/// sandbox says that no process may write it, which a worker must not be able to make the
/// sandbox say of its own processes.
pub(crate) fn is_launchs(answers: Answers) -> bool {
    answers.sandboxed && answers.granted && !answers.control
}

/// The two folders a guarded launch on macOS is told apart by (`is_launchs`), side by side in
/// a folder of the launch's own:
///
/// - `granted`, which the launch's settings grant to the sandbox of every call, and no other
///   settings do;
/// - `control`, the sandbox-only control (design C): granted by nothing, and denied by
///   nothing but the sandbox's default.
///
/// The launcher makes them (`create`), outside every write grant of the launch but that of
/// `granted` itself, outside Claude Code's own writable roots and outside every explicit
/// denial; it puts `granted` among the write grants of the launch's settings; and it records
/// them for the launch (`record_folders`), which takes the proof that the rule holds a live
/// call of the launch (`prove`). They stay as they were made until every dispatch of the
/// launch is accounted for, and so for the run's life: one that is gone or changed accounts
/// for nothing (`Sandbox::vouch`), and never for less than there is.
///
/// A worker must not be able to change what the sandbox says of them. It can't write the
/// folder they are in: the sandbox grants it nothing there but `granted`, and the folder's
/// permissions let no one make, remove or rename anything in it. The sandbox alone would let
/// a process remove the very folder it grants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxFolders {
    /// The launch's own folder, by its real path.
    root: PathBuf,
}

impl SandboxFolders {
    /// Makes the launch's folder `root`, which must be new and named by an absolute path, and
    /// the two folders in it; then takes every write permission from `root`.
    pub fn create(root: &Path) -> crate::error::Result<SandboxFolders> {
        if !root.is_absolute() {
            return Err(Error::msg(format!(
                "a launch's folder is named by an absolute path, not {}",
                root.display()
            )));
        }
        let made = |folder: &Path| {
            fs::create_dir(folder).map_err(|e| Error::io(folder, e))?;
            fs::set_permissions(folder, fs::Permissions::from_mode(0o700))
                .map_err(|e| Error::io(folder, e))
        };
        made(root)?;
        // By its real path: what a sandbox is asked about, and what its settings must name.
        let real = fs::canonicalize(root).map_err(|e| Error::io(root, e))?;
        let folders = SandboxFolders { root: real };
        for folder in [folders.granted(), folders.control()] {
            made(&folder)?;
        }
        let root = &folders.root;
        fs::set_permissions(root, fs::Permissions::from_mode(0o500))
            .map_err(|e| Error::io(root, e))?;
        fsync_dir(root)?;
        fsync_dir(parent(root))?;
        Ok(folders)
    }

    /// The launch's own folder, by its real path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The folder the launch's settings grant.
    pub fn granted(&self) -> PathBuf {
        self.root.join("granted")
    }

    /// The sandbox-only control, which the launch's settings neither grant nor deny.
    pub fn control(&self) -> PathBuf {
        self.root.join("control")
    }

    /// Whether the folders are as `create` made them: two real folders, in a real folder
    /// that no one may write. Or why not.
    fn fixed(&self) -> std::result::Result<(), String> {
        let folder = |path: &Path| fs::symlink_metadata(path).ok().filter(|meta| meta.is_dir());
        let no_folder = |path: &Path| format!("{} is no folder", path.display());
        let root = folder(&self.root).ok_or_else(|| no_folder(&self.root))?;
        if root.permissions().mode() & 0o222 != 0 {
            return Err(format!(
                "{} can be written, so what is in it could be replaced",
                self.root.display()
            ));
        }
        for inner in [self.granted(), self.control()] {
            folder(&inner).ok_or_else(|| no_folder(&inner))?;
        }
        Ok(())
    }
}

/// The record of a launch's folders: `guard/sandbox/<launch>.json`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FoldersRecord {
    root: PyStr,
}

/// Records the proven folders as those of the run's launch `launch` (its nonce), in the
/// run's guard folder, which no worker can write. Refused for folders that are no longer as
/// `create` made them. A launch whose folders are not recorded has no mechanism (`of_launch`).
///
/// It takes the proof, and nothing else, because a record made without one fails open. A
/// launch whose settings don't grant `granted` as the rule asks about it, or grant a folder
/// above both, would have every process of its own taken for another's, and its handbacks
/// accounted for with nothing held. `prove` asks the rule's own question of a live call of
/// the launch. The launch probe is to make two checks by effect as well, which nothing here
/// can see: a sandboxed call of the launch writes into `granted`, and one is refused
/// `control`.
pub fn record_folders(paths: &RunPaths, launch: &str, proven: Proven) -> crate::error::Result<()> {
    let Proven(folders) = proven;
    if !is_launch_nonce(launch) {
        return Err(Error::msg(format!(
            "{} is no launch's nonce",
            py_repr(launch)
        )));
    }
    folders.fixed().map_err(Error::msg)?;
    let record = paths.guard_sandbox(launch);
    let dir = parent(&record);
    for dir in [parent(dir), dir] {
        match fs::create_dir(dir) {
            Ok(()) => fsync_dir(parent(dir))?,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(Error::io(dir, e)),
        }
    }
    let root = PyStr::from_os(folders.root.as_os_str());
    write_json_atomic(&record, &FoldersRecord { root })
}

/// The folders recorded for the run's launch `launch`; `None` when none are, and for what is
/// no nonce of a launch. A record that can't be read is an error, never no record.
pub(crate) fn folders_of(
    paths: &RunPaths,
    launch: &str,
) -> crate::error::Result<Option<SandboxFolders>> {
    if !is_launch_nonce(launch) {
        return Ok(None);
    }
    let record = paths.guard_sandbox(launch);
    let raw = match fs::read(&record) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io(&record, e)),
    };
    let read: Option<FoldersRecord> = serde_json::from_slice(&raw).ok();
    let root = read.and_then(|r| r.root.to_os().ok()).map(PathBuf::from);
    match root.filter(|root| root.is_absolute()) {
        Some(root) => Ok(Some(SandboxFolders { root })),
        None => Err(Error::msg(format!(
            "{} is no record of a launch's folders",
            crate::paths::shown_absolute(&record).display()
        ))),
    }
}

/// What a mechanism vouches for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// The descendants of the calls the census records: it needs each call's lines.
    Recorded,
    /// Every descendant of the session's calls, with no census record needed: the sandbox's
    /// profile reaches so far (`Sandbox`).
    Session,
    /// Nothing held, by rule: a launch with no mechanism established for it (`for_mode`'s
    /// `None`), at a handback. What the census attributes to the dispatch, with its live
    /// descendants, and what the tag sweep finds are all that is stopped. A census line that
    /// can't be read and a call with no result still block, but a call that returned is owed
    /// no record: an unguarded launch carries no hook. Five kinds of process are neither
    /// stopped nor counted, and can still be writing after the commit, the limit such a launch
    /// is named with: one inside the session's tree that no record names, one outside it whose
    /// environment the sweep can't read or that dropped the run's variable, one that runs
    /// leadhand's own binary (taken for the supervisor's CLI call), and one started after the
    /// sweep's one look.
    Attributed,
}

/// What `account` asks of a mechanism.
pub(crate) trait Coverage {
    /// What it covers at `when`; or the gap that says it covers nothing.
    fn reach(&self, when: When) -> Result<Reach, Gap>;

    /// Whether what it says can be vouched for now: or why not. `Gap::Unvouched` for a gap in
    /// what was recorded (a launch's folders gone or changed); `Gap::Error` when it can't be
    /// asked now (leadhand itself in a sandbox); `Gap::TableUnreadable` when the process table
    /// can't be read. Only the acknowledgment's second look asks (`look_again`): it names the
    /// first, and the other two are its errors. `held` takes a mechanism it can't vouch for as
    /// a table it can't read, as `account` does. One with nothing to vouch for always can be.
    fn vouched(&self) -> Result<(), Gap> {
        Ok(())
    }

    /// The live processes it holds now as descendants of tool-call shells, wherever they
    /// moved, given the processes the census records for the dispatch; or the gap that says
    /// it can't tell. `account` asks before its stop and again after it.
    ///
    /// The contract:
    ///
    /// - The mechanism leaves out `claude` itself and Claude Code's own helpers, the children
    ///   of `claude` that are no tool call's shell (`caffeinate`, say): only the mechanism
    ///   knows what it sees. It need not tell one dispatch's processes from another's, nor
    ///   the supervisor's own calls from a worker's.
    /// - `account` does the rest. Of what `held` returns it stops what the census attributes
    ///   to the dispatch, and what started no earlier than the dispatch was issued (the time
    ///   floor), each by its recorded identity. One that started before the floor is
    ///   another's and is left alone. One whose start can't be read or ordered against the
    ///   floor, and any at all when the dispatch has no floor, is `Gap::Unclassified` and
    ///   never signalled. One of the dispatch's that `held` still returns after the stop is
    ///   `Gap::Alive`.
    /// - One on the never-list is never signalled, and when it started no earlier than the
    ///   floor it is a gap all the same: `Gap::Alive`; or, when it runs leadhand's binary
    ///   itself, nothing in an unguarded run and `Gap::Unclassified` in a guarded one. So a
    ///   mechanism that held the supervisor's CLI calls, the command making the handback
    ///   among them, or their shells would block the handback: each of them in a guarded
    ///   run, and a shell in any. None should hold them: the leadhand CLI runs outside the
    ///   sandbox.
    /// - A record's `start` is the process table's own (`procs::ProcId`). A mechanism that
    ///   couldn't read one says so with an empty start; it never guesses.
    ///
    /// The floor is stricter here than in the tag sweep `account` also makes, which adds a
    /// process whose start can't be ordered: that is the sweep's rule as it was merged (PR
    /// #14) and it is reused unchanged, while what a mechanism holds is new with the guard and
    /// takes the strict rule.
    fn held(&self, recorded: &[ProcRecord]) -> Result<Vec<ProcRecord>, Gap>;
}

impl Coverage for Mechanism {
    fn reach(&self, when: When) -> Result<Reach, Gap> {
        match (self, when) {
            (Mechanism::None, When::Handback) => Ok(Reach::Attributed),
            (Mechanism::LauncherSubreaper, When::Recovery) => Err(Gap::LauncherGone),
            #[cfg(feature = "testing")]
            (Mechanism::Test, _) => Ok(Reach::Recorded),
            _ => Err(Gap::NoMechanism),
        }
    }

    fn held(&self, recorded: &[ProcRecord]) -> Result<Vec<ProcRecord>, Gap> {
        #[cfg(feature = "testing")]
        if *self == Mechanism::Test {
            return live(recorded);
        }
        let _ = recorded;
        Err(Gap::NoMechanism)
    }
}

/// The processes of `recorded` that are alive under their recorded identity.
#[cfg(feature = "testing")]
fn live(recorded: &[ProcRecord]) -> Result<Vec<ProcRecord>, Gap> {
    use crate::procs::{Presence, presence};

    let mut alive = Vec::new();
    for p in recorded {
        match presence(Some(p.pid), Some(&p.start)) {
            Presence::Alive => alive.push(p.clone()),
            Presence::Gone => {}
            Presence::Unknown => return Err(Gap::TableUnreadable),
        }
    }
    Ok(alive)
}

/// What covers a dispatch whose worker ran under the run's launch `launch` (its nonce), when
/// a launch in its mode has the mechanism `mechanism` (`for_mode`): the launch's sandbox
/// (`Sandbox`), when that is the mechanism and the launch's folders are recorded
/// (`record_folders`); otherwise the mechanism's name alone, which holds nothing. So a launch
/// that recorded no folders, and a dispatch whose launch isn't known, has no mechanism. A
/// record that can't be read is an error.
pub(crate) fn of_launch(
    mechanism: Mechanism,
    paths: &RunPaths,
    launch: Option<&str>,
) -> crate::error::Result<Box<dyn Coverage>> {
    if mechanism == Mechanism::SandboxProfile
        && let Some(launch) = launch
        && let Some(folders) = folders_of(paths, launch)?
    {
        return Ok(Box::new(Sandbox::new(folders, Asks::live())));
    }
    Ok(Box::new(mechanism))
}

/// What the mechanism of a guarded launch on macOS asks of the system: the live process table
/// and sandbox (`Asks::live`), or a test's.
pub(crate) struct Asks<'a> {
    /// This process's pid.
    pub me: i32,
    /// The pid of every process there is, as of one moment (`sys::all_pids`).
    pub pids: &'a dyn Fn() -> Option<Vec<i32>>,
    /// How far through its life a pid's process is (`sys::proc_life`).
    pub life: &'a dyn Fn(i32) -> Life,
    /// Whether a pid's process is in a sandbox (`sys::sandboxed`).
    pub sandboxed: &'a dyn Fn(i32) -> io::Result<bool>,
    /// Whether the sandbox of a pid's process lets it write a path (`sys::sandbox_may_write`).
    pub may_write: &'a dyn Fn(i32, &Path) -> io::Result<bool>,
}

impl Asks<'static> {
    pub(crate) fn live() -> Asks<'static> {
        Asks {
            me: getpid().as_raw_pid(),
            pids: &sys::all_pids,
            life: &sys::proc_life,
            sandboxed: &sys::sandboxed,
            may_write: &sys::sandbox_may_write,
        }
    }
}

/// How many times `Sandbox` lists the pids before it gives up on a table that never holds
/// still. One listing does when nothing exits meanwhile, and each later one asks only about
/// what is new, so that even a busy machine leaves one of them alone for long enough.
const ROUNDS: usize = 256;

/// Why the mechanism of a launch's sandbox can say nothing when leadhand runs in a sandbox
/// itself, the launch's or another: an error, never a gap (`Sandbox::vouch`).
const IN_A_SANDBOX: &str = "leadhand runs in a sandbox itself, so it is no judge of the \
                            launch's folders: run it from a shell outside any sandbox";

/// The mechanism of a guarded launch on macOS (F6's `sandbox_profile_macos`): the launch's
/// processes are those the sandbox puts under the launch's own profile (`is_launchs`). The
/// wrapper Claude Code starts for a tool call enters that sandbox before the call's command
/// runs; every process started from there is in it from its start; and none ever leaves it,
/// whatever group, session or parent it moves to. `claude`, its helpers and every plain
/// leadhand call run in no sandbox, so none of them is ever among them; a Bash call of the
/// supervisor's that runs in the sandbox is, and `account` tells it from a worker's by when
/// it started.
///
/// It needs no census record: it reaches the whole session, at a handback and in recovery
/// alike, for as long as the launch's folders are as they were made.
pub(crate) struct Sandbox<'a> {
    folders: SandboxFolders,
    asks: Asks<'a>,
}

impl<'a> Sandbox<'a> {
    pub(crate) fn new(folders: SandboxFolders, asks: Asks<'a>) -> Sandbox<'a> {
        Sandbox { folders, asks }
    }

    /// What the sandbox says of the running process `info`; `None` when it gave no clear
    /// answer, or the process didn't run on through the questions as the one it was. A
    /// process never stops exiting, so one that runs afterwards ran when each was asked.
    fn answers(&self, info: &ProcInfo) -> Option<Answers> {
        let answers = Answers {
            sandboxed: (self.asks.sandboxed)(info.pid).ok()?,
            granted: (self.asks.may_write)(info.pid, &self.folders.granted()).ok()?,
            control: (self.asks.may_write)(info.pid, &self.folders.control()).ok()?,
        };
        let ran_on = matches!(
            (self.asks.life)(info.pid),
            Life::Running(after) if after.start == info.start
        );
        ran_on.then_some(answers)
    }

    /// Whether the sandbox's answers mean now what the rule takes them to mean: the launch's
    /// folders are as they were made, and this process, which is in no sandbox, is told so
    /// and that it may write both. A folder that is gone is one the sandbox says no process
    /// may write, and one that leads elsewhere is another folder's answer: either would put a
    /// process of the launch's outside it. And a leadhand that runs in a sandbox itself is no
    /// judge of the folders. Without all of it the mechanism can say nothing: why. Folders
    /// not as they were made are `Gap::Unvouched`, a gap in the evidence; leadhand in a
    /// sandbox, the launch's own among them, is `Gap::Error` (`IN_A_SANDBOX`), a look that
    /// can't be made now; and `Gap::TableUnreadable` when the table can't say of this process.
    fn vouch(&self) -> Result<(), Gap> {
        let free = Answers {
            sandboxed: false,
            granted: true,
            control: true,
        };
        let me = match (self.asks.life)(self.asks.me) {
            Life::Running(me) => me,
            _ => return Err(Gap::TableUnreadable),
        };
        // Asked first: a leadhand in a sandbox can't judge the folders, whatever they are.
        match (self.asks.sandboxed)(me.pid) {
            Ok(false) => {}
            Ok(true) => return Err(Gap::Error(IN_A_SANDBOX.into())),
            Err(_) => return Err(Gap::TableUnreadable),
        }
        if let Err(why) = self.folders.fixed() {
            return Err(Gap::Unvouched(format!(
                "its folders are not as they were made: {why}"
            )));
        }
        match self.answers(&me) {
            Some(answers) if answers == free => Ok(()),
            Some(_) => Err(Gap::Error(IN_A_SANDBOX.into())),
            None => Err(Gap::TableUnreadable),
        }
    }

    /// Every process that runs, as of one moment, and whether each is the launch's.
    ///
    /// The pids are listed as of one moment (`sys::all_pids`), and each one's process is then
    /// asked about. A listing holds still when every pid in it was accounted for: its process
    /// runs and the sandbox answered about it, in this round or an earlier one, or it was
    /// already seen ending before the pids were listed. Then every process of the launch's
    /// that ran at that moment is known, and one that isn't was started since by one that is:
    /// a process starts in its parent's sandbox, and keeps for life the one it is in.
    ///
    /// A process is asked about once. One in no sandbox can still enter one, as the wrapper
    /// Claude Code starts for a tool call does before it runs the call's command. So a call
    /// that starts while the table is read may be missed, as one that starts afterwards is,
    /// whatever is asked. No call of the worker's does: the worker has ended (E2).
    ///
    /// A listing doesn't hold still when a pid in it names no process any more, or one first
    /// seen ending, or one that didn't run on through the questions. Such a process may have
    /// been the launch's and may have started another after the pids were listed, which no
    /// list shows yet. So the pids are listed again, `ROUNDS` times at most; a table that
    /// never holds still can't be read. A process that runs and can't be asked about in two
    /// rounds running is a gap that names it, never one taken for another's.
    fn scan(&self) -> Result<Vec<(ProcInfo, bool)>, Gap> {
        // Whether each process asked about is the launch's, by its identity.
        let mut known: HashMap<(i32, String), bool> = HashMap::new();
        // The processes seen ending, and those that ran and gave no answer last round.
        let mut ended: HashSet<(i32, String)> = HashSet::new();
        let mut silent: Vec<(i32, String)> = Vec::new();
        for _ in 0..ROUNDS {
            let pids = (self.asks.pids)().ok_or(Gap::TableUnreadable)?;
            let mut still = true;
            let mut running = Vec::new();
            let mut ending = Vec::new();
            let mut unanswered = Vec::new();
            // Pid 0 is the kernel's, and no process to ask about.
            for pid in pids.into_iter().filter(|&pid| pid > 0) {
                match (self.asks.life)(pid) {
                    Life::Unreadable => return Err(Gap::TableUnreadable),
                    Life::Missing => still = false,
                    Life::Ending(info) => {
                        let id = (info.pid, info.start);
                        still &= ended.contains(&id);
                        ending.push(id);
                    }
                    Life::Running(info) => {
                        let id = (info.pid, info.start.clone());
                        let ours = known.get(&id).copied().or_else(|| {
                            let ours = is_launchs(self.answers(&info)?);
                            known.insert(id.clone(), ours);
                            Some(ours)
                        });
                        match ours {
                            Some(ours) => running.push((info, ours)),
                            None if silent.contains(&id) => {
                                return Err(Gap::Unclassified(super::record_of(info)));
                            }
                            None => {
                                still = false;
                                unanswered.push(id);
                            }
                        }
                    }
                }
            }
            if still {
                return Ok(running);
            }
            ended.extend(ending);
            silent = unanswered;
        }
        Err(Gap::TableUnreadable)
    }
}

impl Coverage for Sandbox<'_> {
    fn reach(&self, _when: When) -> Result<Reach, Gap> {
        Ok(Reach::Session)
    }

    fn vouched(&self) -> Result<(), Gap> {
        self.vouch()
    }

    /// The launch's processes that run now. `Gap::TableUnreadable` when the mechanism can't
    /// vouch for the sandbox's answers, before the table is read or after it, or the table
    /// never holds still. `Gap::Unclassified` for a running process the sandbox gives no
    /// answer about, and for a recorded one that the sandbox puts outside the launch: the
    /// census says a worker's call had it, so the rule or the record is wrong about it.
    fn held(&self, recorded: &[ProcRecord]) -> Result<Vec<ProcRecord>, Gap> {
        let vouch = || self.vouch().map_err(|_| Gap::TableUnreadable);
        vouch()?;
        let running = self.scan()?;
        vouch()?;
        let outside = |p: &&ProcRecord| {
            let found = running
                .iter()
                .find(|(info, _)| info.pid == p.pid && info.start == p.start);
            found.is_some_and(|(_, ours)| !ours)
        };
        if let Some(odd) = recorded.iter().find(outside) {
            return Err(Gap::Unclassified(odd.clone()));
        }
        let ours = running.into_iter().filter(|(_, ours)| *ours);
        Ok(ours.map(|(info, _)| super::record_of(info)).collect())
    }
}

/// A launch's folders with the proof that the rule holds the launch's own processes by
/// them: asked about a live sandboxed call of the launch, the sandbox answered as the rule
/// takes a launch's process to be answered for. Only `prove` makes one, and `record_folders`
/// takes nothing else.
#[derive(Debug)]
pub struct Proven(SandboxFolders);

/// Why a launch's folders are not proven by a process (`prove`): the answer that was wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unproven {
    /// Nothing the sandbox says can be vouched for (`Sandbox::vouch`): the folders are not as
    /// they were made, or this process runs in a sandbox itself.
    Unvouched,
    /// The process doesn't run as the one named (it is gone, or has begun to exit, or its
    /// pid is another's now), or the sandbox gave no clear answer about it.
    Unanswered,
    /// The process is in no sandbox.
    NotSandboxed,
    /// Its sandbox doesn't let it write the granted folder, asked as the rule asks.
    GrantedRefused,
    /// Its sandbox lets it write the control as well.
    ControlGranted,
}

/// Proves a launch's `folders` by `call`, a process that runs now and that the caller knows
/// to be a sandboxed call of the launch (the launch probe's): the live sandbox is asked
/// about that process what the rule asks about every process, and the proof is given only
/// when the rule holds it as the launch's (`is_launchs`), with what the sandbox says vouched
/// for before and after (`Sandbox::vouch`). Otherwise the answer that was wrong.
///
/// That a call wrote into `granted` and was refused `control` doesn't show as much. The rule
/// asks about the folder itself, and a sandbox can grant what is in a folder without the
/// folder: every process of such a launch would be taken for another's.
pub fn prove(folders: &SandboxFolders, call: &ProcId) -> Result<Proven, Unproven> {
    prove_with(folders, Asks::live(), call)
}

/// `prove`, of the table and sandbox `asks` asks. The one place a proof is made.
fn prove_with(folders: &SandboxFolders, asks: Asks<'_>, call: &ProcId) -> Result<Proven, Unproven> {
    let sandbox = Sandbox::new(folders.clone(), asks);
    let vouched = || sandbox.vouch().map_err(|_| Unproven::Unvouched);
    vouched()?;
    // That very process, by its pid and its start: as `scan` asks about each one it lists.
    let answers = match (sandbox.asks.life)(call.pid) {
        Life::Running(info) if info.start == call.start => sandbox.answers(&info),
        _ => None,
    };
    vouched()?;
    let answers = answers.ok_or(Unproven::Unanswered)?;
    if is_launchs(answers) {
        return Ok(Proven(sandbox.folders));
    }
    Err(if !answers.sandboxed {
        Unproven::NotSandboxed
    } else if !answers.granted {
        Unproven::GrantedRefused
    } else {
        Unproven::ControlGranted
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::{Cell, RefCell};
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::{Command, Stdio};

    use super::*;
    use crate::quiesce::census::tests::run_dir;
    use crate::state::run_paths;

    /// Set in `for_mode_child`'s process only; unset in an ordinary run.
    const FOR_MODE_CHILD: &str = "LEADHAND_COVERAGE_TEST_FOR_MODE_CHILD";

    /// Not a test of its own: the process `for_mode_under` starts (this test binary, running
    /// this test alone), which prints what `for_mode` answers for each mode in its
    /// environment. Does nothing in an ordinary run.
    #[test]
    fn for_mode_child() {
        if std::env::var_os(FOR_MODE_CHILD).is_some() {
            // On a line of its own: libtest has printed `test <name> ... ` without a newline.
            println!(
                "\nmechanisms {:?} {:?}",
                for_mode(GuardMode::On),
                for_mode(GuardMode::Off)
            );
        }
    }

    /// What `for_mode` answers for a guarded and an unguarded launch in a process with the
    /// environment `vars`, and neither hook variable otherwise: `<on> <off>`, or the process's
    /// stderr when it failed.
    fn for_mode_under(vars: &[(&str, &str)]) -> Result<String, String> {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "quiesce::coverage::tests::for_mode_child",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(FOR_MODE_CHILD, "1")
            .env_remove("LEADHAND_TESTING")
            .env_remove("LEADHAND_TEST_COVERAGE")
            .envs(vars.iter().copied())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let answer = text.lines().find_map(|l| l.strip_prefix("mechanisms "));
        match answer {
            Some(answer) if out.status.success() => Ok(answer.to_string()),
            _ => Err(String::from_utf8_lossy(&out.stderr).into_owned()),
        }
    }

    const TESTING: (&str, &str) = ("LEADHAND_TESTING", "1");

    #[test]
    fn for_mode_answers_what_is_established_on_the_platform_it_runs_on() {
        assert_eq!(for_mode_under(&[]).as_deref(), Ok(here()));
        // The hook variable alone is nothing, in any build.
        let alone = for_mode_under(&[("LEADHAND_TEST_COVERAGE", "covers")]);
        assert_eq!(alone.as_deref(), Ok(here()));
        let off = [
            ("LEADHAND_TESTING", "0"),
            ("LEADHAND_TEST_COVERAGE", "covers"),
        ];
        assert_eq!(for_mode_under(&off).as_deref(), Ok(here()));
    }

    /// A build without the `testing` feature, as a release build is, ignores the variable.
    #[cfg(not(feature = "testing"))]
    #[test]
    fn a_build_without_the_testing_feature_ignores_the_coverage_variable() {
        for value in ["covers", "none", "maybe", ""] {
            let got = for_mode_under(&[TESTING, ("LEADHAND_TEST_COVERAGE", value)]);
            assert_eq!(got.as_deref(), Ok(here()), "{value:?}");
        }
    }

    #[cfg(feature = "testing")]
    #[test]
    fn a_testing_build_stands_in_the_test_mechanism_the_variable_names() {
        let covers = for_mode_under(&[TESTING, ("LEADHAND_TEST_COVERAGE", "covers")]);
        assert_eq!(covers.as_deref(), Ok("Test Test"));
        let none = for_mode_under(&[TESTING, ("LEADHAND_TEST_COVERAGE", "none")]);
        assert_eq!(none.as_deref(), Ok("None None"));
        let unset = for_mode_under(&[TESTING, ("LEADHAND_TEST_COVERAGE", "")]);
        assert_eq!(unset.as_deref(), Ok(here()));
        // Any other value fails loudly, as every hook's does.
        for value in ["maybe", "Covers", " covers", "1"] {
            let err =
                for_mode_under(&[TESTING, ("LEADHAND_TEST_COVERAGE", value)]).expect_err(value);
            assert!(
                err.contains("error: LEADHAND_TEST_COVERAGE must be covers or none"),
                "{value:?}: {err}"
            );
        }
    }

    /// Each platform and mode, whatever the host: a guarded launch on macOS has the sandbox's
    /// profile, and nothing else has a mechanism.
    #[test]
    fn only_a_guarded_launch_on_macos_has_a_mechanism() {
        let (macos, linux) = (true, false);
        assert_eq!(established(macos, GuardMode::On), Mechanism::SandboxProfile);
        // Unguarded, a call can run outside the sandbox, and leave a writer it can't see.
        assert_eq!(established(macos, GuardMode::Off), Mechanism::None);
        // None yet on Linux, in either mode.
        assert_eq!(established(linux, GuardMode::On), Mechanism::None);
        assert_eq!(established(linux, GuardMode::Off), Mechanism::None);
    }

    /// `for_mode`'s answers on the platform this test runs on, for a guarded and an unguarded
    /// launch.
    fn here() -> &'static str {
        if cfg!(target_os = "macos") {
            "SandboxProfile None"
        } else {
            "None None"
        }
    }

    /// One case more than `for_mode_answers_what_is_established_on_the_platform_it_runs_on`:
    /// alone, the hook variable is nothing when it names no mechanism either.
    #[test]
    fn the_hook_variable_alone_is_nothing_when_it_names_no_mechanism_either() {
        let alone = for_mode_under(&[("LEADHAND_TEST_COVERAGE", "none")]);
        assert_eq!(alone.as_deref(), Ok(here()));
        let off = [
            ("LEADHAND_TESTING", "0"),
            ("LEADHAND_TEST_COVERAGE", "none"),
        ];
        assert_eq!(for_mode_under(&off).as_deref(), Ok(here()));
    }

    /// One case more than `a_testing_build_stands_in_the_test_mechanism_the_variable_names`:
    /// with the hooks on and the variable not set at all, the platform's own.
    #[cfg(feature = "testing")]
    #[test]
    fn a_testing_build_answers_for_its_platform_when_the_variable_is_not_set_at_all() {
        assert_eq!(for_mode_under(&[TESTING]).as_deref(), Ok(here()));
    }

    /// The rule, over every answer the sandbox can give about a process.
    #[test]
    fn only_a_sandboxed_process_granted_the_folder_and_refused_the_control_is_the_launchs() {
        let answers = |sandboxed, granted, control| Answers {
            sandboxed,
            granted,
            control,
        };
        assert!(is_launchs(answers(true, true, false)));
        let (yes, no) = (true, false);
        let others = [
            // In no sandbox: it may write both, as far as a sandbox goes.
            (no, yes, yes),
            (no, yes, no),
            (no, no, yes),
            (no, no, no),
            // In a sandbox that doesn't grant the folder: another session's, another launch's.
            (yes, no, no),
            (yes, no, yes),
            // In a sandbox that grants the control too: one that grants a folder above both.
            (yes, yes, yes),
        ];
        for (sandboxed, granted, control) in others {
            let answers = answers(sandboxed, granted, control);
            assert!(!is_launchs(answers), "{answers:?}");
        }
    }

    /// A launch's folders in a temporary folder of this test's, which can be removed when the
    /// test ends: the launch's folder is made writable again first.
    pub(crate) struct Made {
        pub(crate) folders: SandboxFolders,
        _tmp: tempfile::TempDir,
    }

    impl Made {
        fn root(&self) -> &Path {
            &self.folders.root
        }

        /// Gives the launch's folder the permission bits `mode`.
        fn chmod(&self, mode: u32) {
            fs::set_permissions(self.root(), fs::Permissions::from_mode(mode)).unwrap();
        }
    }

    impl Drop for Made {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.root(), fs::Permissions::from_mode(0o700));
        }
    }

    pub(crate) fn a_launch() -> Made {
        let tmp = tempfile::tempdir().unwrap();
        let folders = SandboxFolders::create(&tmp.path().join("launch")).unwrap();
        Made { folders, _tmp: tmp }
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn a_launchs_folders_are_made_side_by_side_in_a_folder_nothing_else_can_be_put_in() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("launch");
        let folders = SandboxFolders::create(&root).unwrap();
        let made = Made { folders, _tmp: tmp };
        // Named by the folder's real path, which is what a sandbox is asked about and told.
        let real = fs::canonicalize(&root).unwrap();
        assert_eq!(made.root(), real);
        assert_eq!(made.folders.granted(), real.join("granted"));
        assert_eq!(made.folders.control(), real.join("control"));
        // Two real folders this user may write, in one this user may not: nothing can be
        // made beside them, and neither can be removed or put elsewhere.
        for folder in [made.folders.granted(), made.folders.control()] {
            assert!(
                fs::symlink_metadata(&folder).unwrap().is_dir(),
                "{folder:?}"
            );
            assert_eq!(mode_of(&folder), 0o700, "{folder:?}");
            fs::write(folder.join("file"), b"written").unwrap();
            fs::remove_file(folder.join("file")).unwrap();
        }
        assert_eq!(mode_of(&real), 0o500);
        assert!(fs::create_dir(real.join("another")).is_err());
        assert!(fs::remove_dir(made.folders.granted()).is_err());
        assert!(fs::rename(made.folders.control(), real.join("moved")).is_err());
        assert_eq!(made.folders.fixed(), Ok(()));
        // Only a new folder is a launch's, and only one named whole.
        assert!(SandboxFolders::create(&root).is_err());
        assert!(SandboxFolders::create(Path::new("relative/launch")).is_err());
        assert!(!Path::new("relative").exists());
    }

    #[test]
    fn folders_that_are_not_as_they_were_made_are_not_fixed() {
        let made = a_launch();
        let (granted, control) = (made.folders.granted(), made.folders.control());
        assert_eq!(made.folders.fixed(), Ok(()));
        // A launch's folder that someone may write: what is in it could be replaced.
        for mode in [0o700, 0o520, 0o502] {
            made.chmod(mode);
            let why = made.folders.fixed().unwrap_err();
            assert!(why.contains("can be written"), "{mode:o}: {why}");
        }
        // A link where the granted folder was: the sandbox would be asked about what it
        // leads to.
        let elsewhere = tempfile::tempdir().unwrap();
        made.chmod(0o700);
        fs::remove_dir(&granted).unwrap();
        symlink(elsewhere.path(), &granted).unwrap();
        made.chmod(0o500);
        let why = made.folders.fixed().unwrap_err();
        assert!(why.contains("granted is no folder"), "{why}");
        // Put back, they are fixed again.
        made.chmod(0o700);
        fs::remove_file(&granted).unwrap();
        fs::create_dir(&granted).unwrap();
        made.chmod(0o500);
        assert_eq!(made.folders.fixed(), Ok(()));
        // No control, or a file in its place.
        made.chmod(0o700);
        fs::remove_dir(&control).unwrap();
        made.chmod(0o500);
        let why = made.folders.fixed().unwrap_err();
        assert!(why.contains("control is no folder"), "{why}");
        made.chmod(0o700);
        fs::write(&control, b"").unwrap();
        made.chmod(0o500);
        let why = made.folders.fixed().unwrap_err();
        assert!(why.contains("control is no folder"), "{why}");
        // No launch's folder at all.
        made.chmod(0o700);
        fs::remove_dir_all(made.root()).unwrap();
        let why = made.folders.fixed().unwrap_err();
        assert!(why.contains("launch is no folder"), "{why}");
    }

    pub(crate) const NONCE: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn a_launchs_folders_are_recorded_by_its_nonce_and_read_back() {
        let run = run_dir();
        let paths = run_paths(run.path());
        let made = a_launch();
        // Nothing recorded yet, and no guard folder.
        assert_eq!(folders_of(&paths, NONCE).unwrap(), None);
        record_folders(&paths, NONCE, proven(&made.folders)).unwrap();
        assert_eq!(
            folders_of(&paths, NONCE).unwrap(),
            Some(made.folders.clone())
        );
        let record = paths.guard_sandbox(NONCE);
        assert_eq!(
            record,
            run.path().join(format!("guard/sandbox/{NONCE}.json"))
        );
        let raw: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        assert_eq!(raw, serde_json::json!({"root": made.root()}));
        // Another launch of the run has its own, or none.
        let later = "fedcba9876543210fedcba9876543210";
        assert_eq!(folders_of(&paths, later).unwrap(), None);
        let more = a_launch();
        record_folders(&paths, later, proven(&more.folders)).unwrap();
        assert_eq!(
            folders_of(&paths, later).unwrap(),
            Some(more.folders.clone())
        );
        assert_eq!(
            folders_of(&paths, NONCE).unwrap(),
            Some(made.folders.clone())
        );
    }

    #[test]
    fn folders_are_recorded_only_under_a_launchs_nonce_and_only_as_they_were_made() {
        let run = run_dir();
        let paths = run_paths(run.path());
        let made = a_launch();
        // What is no nonce of a launch names no record, and no file.
        let upper = NONCE.to_uppercase();
        for bad in ["", "n2", "../../x", &NONCE[1..], upper.as_str()] {
            let e = record_folders(&paths, bad, proven(&made.folders)).unwrap_err();
            assert!(e.message.contains("is no launch's nonce"), "{bad:?}: {e}");
            assert_eq!(folders_of(&paths, bad).unwrap(), None, "{bad:?}");
        }
        // Folders that could be replaced since they were proven are not recorded.
        let proof = proven(&made.folders);
        made.chmod(0o700);
        let e = record_folders(&paths, NONCE, proof).unwrap_err();
        assert!(e.message.contains("can be written"), "{e}");
        assert_eq!(folders_of(&paths, NONCE).unwrap(), None);
        assert!(!run.path().join("guard").exists());
    }

    #[test]
    fn a_record_of_folders_that_cannot_be_read_is_an_error_never_no_record() {
        let run = run_dir();
        let paths = run_paths(run.path());
        let record = paths.guard_sandbox(NONCE);
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        let unreadable = [
            "",
            "{",
            "[]",
            r#"{"root": 7}"#,
            r#"{"root": "relative/launch"}"#,
            r#"{"root": "/launch", "more": 1}"#,
            r#"{"granted": "/launch/granted"}"#,
        ];
        for bad in unreadable {
            fs::write(&record, bad).unwrap();
            let e = folders_of(&paths, NONCE).unwrap_err();
            assert!(
                e.message.contains("is no record of a launch's folders"),
                "{bad:?}: {e}"
            );
        }
        // A folder where the record belongs.
        fs::remove_file(&record).unwrap();
        fs::create_dir(&record).unwrap();
        assert!(folders_of(&paths, NONCE).is_err());
    }

    /// A pid no process has: the processes of a made-up table have these.
    fn pid(n: i32) -> i32 {
        (1 << 22) + n
    }

    /// This process's pid in a made-up table.
    const ME: i32 = (1 << 22) + 1;
    /// A repository, and a run's workspace inside it.
    const REPO: &str = "/Users/operator/repo";
    const WORKSPACE: &str = "/Users/operator/repo/.worktrees/run";
    /// A temporary folder every session's sandbox grants.
    const TMP: &str = "/private/tmp/session";

    /// A process of a made-up table.
    #[derive(Clone, Debug)]
    struct Fake {
        info: ProcInfo,
        /// Whether it has begun to exit, or has exited.
        ending: bool,
        /// The folders its sandbox grants it, with what is under them; `None` when it is in no
        /// sandbox.
        grants: Option<Vec<PathBuf>>,
        /// Whether the sandbox gives no answer about it.
        silent: bool,
    }

    /// A running process in no sandbox: `pid(n)`, started by `pid(parent)`, in a group of its
    /// own.
    fn fake(n: i32, parent: i32) -> Fake {
        Fake {
            info: ProcInfo {
                pid: pid(n),
                ppid: pid(parent),
                pgid: pid(n),
                start: format!("1797038463.{n:06}"),
                zombie: false,
                uid: 501,
            },
            ending: false,
            grants: None,
            silent: false,
        }
    }

    /// This process, in no sandbox: a leadhand call `claude` (`pid(2)`) started outside it.
    fn me() -> Fake {
        fake(1, 2)
    }

    /// A process in the sandbox the launch's settings make: it grants the launch's folder,
    /// the run's workspace and a temporary folder.
    fn of_the_launch(n: i32, parent: i32, folders: &SandboxFolders) -> Fake {
        fake(n, parent).granted(&[&folders.granted(), Path::new(WORKSPACE), Path::new(TMP)])
    }

    impl Fake {
        fn granted(mut self, grants: &[&Path]) -> Fake {
            self.grants = Some(grants.iter().map(|g| g.to_path_buf()).collect());
            self
        }

        fn ending(mut self) -> Fake {
            self.ending = true;
            self
        }

        fn silent(mut self) -> Fake {
            self.silent = true;
            self
        }

        /// Its identity, as the table gives it.
        fn id(&self) -> ProcId {
            ProcId {
                pid: self.info.pid,
                start: self.info.start.clone(),
            }
        }

        /// Its record as the mechanism gives it: no process has its pid, so it is in no
        /// session.
        fn record(&self) -> ProcRecord {
            ProcRecord {
                pid: self.info.pid,
                start: self.info.start.clone(),
                ppid: self.info.ppid,
                pgid: self.info.pgid,
                sid: 0,
            }
        }
    }

    type Change = Box<dyn Fn(&mut Vec<Fake>)>;

    /// A made-up process table and sandbox.
    #[derive(Default)]
    struct World {
        procs: RefCell<Vec<Fake>>,
        /// What changes as the sandbox is first asked about a pid's process, before it
        /// answers.
        when_asked: RefCell<Vec<(i32, Change)>>,
        /// Pids that are listed and name no process: in the listing numbered so, from 1, or
        /// in every one.
        ghosts: RefCell<Vec<(Option<usize>, i32)>>,
        /// How many times the pids were listed.
        listings: Cell<usize>,
        /// Whether the pids can't be listed.
        unlisted: Cell<bool>,
        /// A pid whose life the table can't say.
        unreadable: Cell<Option<i32>>,
    }

    impl World {
        fn of(procs: Vec<Fake>) -> World {
            World {
                procs: RefCell::new(procs),
                ..World::default()
            }
        }

        fn pids(&self) -> Option<Vec<i32>> {
            let nth = self.listings.get() + 1;
            self.listings.set(nth);
            if self.unlisted.get() {
                return None;
            }
            let mut pids: Vec<i32> = self.procs.borrow().iter().map(|p| p.info.pid).collect();
            let ghosts = self.ghosts.borrow();
            let listed = ghosts
                .iter()
                .filter(|(when, _)| when.is_none_or(|w| w == nth));
            pids.extend(listed.map(|(_, pid)| *pid));
            Some(pids)
        }

        fn life(&self, pid: i32) -> Life {
            if self.unreadable.get() == Some(pid) {
                return Life::Unreadable;
            }
            match self.procs.borrow().iter().find(|p| p.info.pid == pid) {
                Some(p) if p.ending => Life::Ending(p.info.clone()),
                Some(p) => Life::Running(p.info.clone()),
                None => Life::Missing,
            }
        }

        /// The process `pid` as the sandbox is asked about it: an error for one that doesn't
        /// run, as `sys` gives, and for one the sandbox says nothing of.
        fn asked(&self, pid: i32) -> io::Result<Fake> {
            let procs = self.procs.borrow();
            match procs.iter().find(|p| p.info.pid == pid && !p.ending) {
                Some(p) if !p.silent => Ok(p.clone()),
                _ => Err(io::ErrorKind::NotFound.into()),
            }
        }

        fn sandboxed(&self, pid: i32) -> io::Result<bool> {
            let all: Vec<(i32, Change)> = self.when_asked.borrow_mut().drain(..).collect();
            let (due, later): (Vec<_>, Vec<_>) = all.into_iter().partition(|(of, _)| *of == pid);
            *self.when_asked.borrow_mut() = later;
            for (_, change) in due {
                change(&mut self.procs.borrow_mut());
            }
            Ok(self.asked(pid)?.grants.is_some())
        }

        /// A process in no sandbox may write whatever is there, as far as a sandbox goes.
        fn may_write(&self, pid: i32, path: &Path) -> io::Result<bool> {
            Ok(match self.asked(pid)?.grants {
                None => true,
                Some(grants) => grants.iter().any(|g| path.starts_with(g)),
            })
        }

        /// What `ask` makes of this world's table and sandbox.
        fn asked_by<T>(&self, ask: impl FnOnce(Asks<'_>) -> T) -> T {
            let pids = || self.pids();
            let life = |pid| self.life(pid);
            let sandboxed = |pid| self.sandboxed(pid);
            let may_write = |pid, path: &Path| self.may_write(pid, path);
            ask(Asks {
                me: ME,
                pids: &pids,
                life: &life,
                sandboxed: &sandboxed,
                may_write: &may_write,
            })
        }

        /// What the mechanism of the launch with `folders` holds in this world.
        fn held(
            &self,
            folders: &SandboxFolders,
            recorded: &[ProcRecord],
        ) -> Result<Vec<ProcRecord>, Gap> {
            self.asked_by(|asks| Sandbox::new(folders.clone(), asks).held(recorded))
        }

        /// Whether the process `call` proves the launch's `folders` in this world.
        fn prove(&self, folders: &SandboxFolders, call: &Fake) -> Result<Proven, Unproven> {
            self.asked_by(|asks| prove_with(folders, asks, &call.id()))
        }
    }

    /// The proof of `folders` that a launch probe would have: by a call of the launch's, in
    /// a made-up table and sandbox.
    pub(crate) fn proven(folders: &SandboxFolders) -> Proven {
        let call = of_the_launch(10, 2, folders);
        let world = World::of(vec![me(), call.clone()]);
        world
            .prove(folders, &call)
            .expect("the rule holds the call")
    }

    /// The proof a launch probe gets, by a live call of the launch's.
    #[test]
    fn a_launchs_folders_are_proven_by_a_live_call_that_the_rule_holds_as_the_launchs() {
        let run = run_dir();
        let paths = run_paths(run.path());
        let made = a_launch();
        let folders = &made.folders;
        let call = of_the_launch(10, 2, folders);
        let world = World::of(vec![me(), fake(2, 0), call.clone()]);
        let proof = world
            .prove(folders, &call)
            .expect("the rule holds the call");
        // That one process is asked about, and the table is not listed. It is what the
        // launch's mechanism holds.
        assert_eq!(world.listings.get(), 0);
        assert_eq!(world.held(folders, &[]), Ok(vec![call.record()]));
        // The proof is of these folders, and records them.
        record_folders(&paths, NONCE, proof).unwrap();
        assert_eq!(folders_of(&paths, NONCE).unwrap(), Some(folders.clone()));
    }

    /// The identity the process table gives a real process (`procs::identify`) is the one a
    /// proof is asked by: over the live table, with the sandbox's answers made up.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_real_process_proves_folders_by_the_identity_the_table_gives_it() {
        use crate::procs;
        use crate::sys::tests::sleeper;

        let made = a_launch();
        let folders = &made.folders;
        let me = getpid().as_raw_pid();
        let kid = sleeper(true);
        let call = procs::identify(kid.pid()).expect("the child runs");
        // Every process but this one is in the launch's sandbox, for all this sandbox says.
        let granted = folders.granted();
        let sandboxed = |pid: i32| Ok(pid != me);
        let may_write = |pid: i32, path: &Path| Ok(pid == me || path == granted);
        let asks = || Asks {
            me,
            pids: &sys::all_pids,
            life: &sys::proc_life,
            sandboxed: &sandboxed,
            may_write: &may_write,
        };
        assert!(prove_with(folders, asks(), &call).is_ok());
        // The same pid under another start time is another process, and this one gone. So
        // it is once it has exited.
        let reused = ProcId {
            start: format!("{}0", call.start),
            ..call.clone()
        };
        let gone = Some(Unproven::Unanswered);
        assert_eq!(prove_with(folders, asks(), &reused).err(), gone);
        drop(kid);
        assert_eq!(prove_with(folders, asks(), &call).err(), gone);
    }

    /// A process the rule doesn't hold as the launch's proves nothing, whatever it may
    /// write: each answer that refuses the proof, by its name.
    #[test]
    fn a_process_the_rule_does_not_hold_proves_nothing_and_the_wrong_answer_is_named() {
        let made = a_launch();
        let folders = &made.folders;
        let other = a_launch();
        let home = made.root().parent().unwrap();
        let (repo, tmp) = (Path::new(REPO), Path::new(TMP));
        let refused = [
            // The operator's own, in no sandbox.
            (fake(20, 0), Unproven::NotSandboxed),
            // A session's that was started in the same repository, and another launch's.
            (fake(20, 0).granted(&[repo, tmp]), Unproven::GrantedRefused),
            (
                of_the_launch(20, 0, &other.folders),
                Unproven::GrantedRefused,
            ),
            // One whose sandbox grants a folder above both: a session's that was started in
            // the operator's home folder, and a call of a launch whose settings granted the
            // launch's whole folder.
            (fake(20, 0).granted(&[home, repo]), Unproven::ControlGranted),
            (
                fake(20, 2).granted(&[made.root(), tmp]),
                Unproven::ControlGranted,
            ),
        ];
        for (call, why) in refused {
            let (world, ours) = beside(folders, &call);
            assert_eq!(world.prove(folders, &call).err(), Some(why), "{call:?}");
            assert_eq!(world.listings.get(), 0);
            // The launch's mechanism holds its own process, and not that one.
            assert_eq!(world.held(folders, &[]), Ok(vec![ours]), "{call:?}");
        }
    }

    /// What the checks by effect alone would let through: a launch whose sandbox grants what
    /// is in the folder, and not the folder. A call of it writes there and is refused the
    /// control, and the rule holds none of that launch's processes.
    #[test]
    fn a_call_that_may_write_what_is_in_the_folder_and_not_the_folder_proves_nothing() {
        let made = a_launch();
        let folders = &made.folders;
        let inside = folders.granted().join("inside");
        let grants = [&inside, Path::new(WORKSPACE), Path::new(TMP)];
        let call = fake(10, 2).granted(&grants);
        let world = World::of(vec![me(), call.clone()]);
        let may = |path: &Path| world.may_write(call.info.pid, path).ok();
        assert_eq!(may(&inside.join("file")), Some(true));
        assert_eq!(may(&folders.control()), Some(false));
        let why = Some(Unproven::GrantedRefused);
        assert_eq!(world.prove(folders, &call).err(), why);
        assert_eq!(world.held(folders, &[]), Ok(vec![]));
    }

    #[test]
    fn a_process_that_is_gone_or_gives_no_answer_proves_nothing() {
        let made = a_launch();
        let folders = &made.folders;
        let call = of_the_launch(10, 2, folders);
        let unanswered = |world: &World, what: &str| {
            let why = Some(Unproven::Unanswered);
            assert_eq!(world.prove(folders, &call).err(), why, "{what}");
        };
        unanswered(&World::of(vec![me()]), "no process has its pid");
        let ending = call.clone().ending();
        unanswered(&World::of(vec![me(), ending]), "it has begun to exit");
        // Of the launch's too, and still not the process named.
        let mut reused = call.clone();
        reused.info.start = "1797038999.000000".to_string();
        unanswered(&World::of(vec![me(), reused]), "its pid is another's now");
        let silent = call.clone().silent();
        unanswered(&World::of(vec![me(), silent]), "the sandbox says nothing");
        let world = World::of(vec![me(), call.clone()]);
        world.unreadable.set(Some(call.info.pid));
        unanswered(&world, "the table can't say what it is");
        let world = World::of(vec![me(), call.clone()]);
        let exits: Change = Box::new(|procs| procs.retain(|p| p.info.pid != pid(10)));
        world.when_asked.borrow_mut().push((pid(10), exits));
        unanswered(&world, "it exits as the sandbox is asked about it");
    }

    #[test]
    fn nothing_is_proven_when_what_the_sandbox_says_cannot_be_vouched_for() {
        let made = a_launch();
        let folders = &made.folders;
        let home = made.root().parent().unwrap();
        let call = of_the_launch(10, 2, folders);
        let unvouched = |world: &World, what: &str| {
            let why = Some(Unproven::Unvouched);
            assert_eq!(world.prove(folders, &call).err(), why, "{what}");
        };
        // Leadhand itself runs in a sandbox: the launch's own, another session's, or one
        // that grants both folders.
        let sandboxed = [
            of_the_launch(1, 2, folders),
            fake(1, 2).granted(&[Path::new(TMP)]),
            fake(1, 2).granted(&[home]),
        ];
        for mine in sandboxed {
            let what = format!("{mine:?}");
            unvouched(&World::of(vec![mine, call.clone()]), &what);
        }
        let world = World::of(vec![me(), call.clone()]);
        world.unreadable.set(Some(ME));
        unvouched(&world, "the table can't say what this process is");
        // The folders are not as they were made: all along, or until the call is asked
        // about, or from then on. What the sandbox says meanwhile is of no use.
        let root = made.root().to_path_buf();
        let changed_at_the_question = |mode: u32| {
            let root = root.clone();
            let change: Change = Box::new(move |_| {
                fs::set_permissions(&root, fs::Permissions::from_mode(mode)).unwrap();
            });
            let world = World::of(vec![me(), call.clone()]);
            world.when_asked.borrow_mut().push((pid(10), change));
            world
        };
        made.chmod(0o700);
        let world = World::of(vec![me(), call.clone()]);
        unvouched(&world, "the folder is writable");
        unvouched(&changed_at_the_question(0o500), "writable until then");
        made.chmod(0o500);
        unvouched(&changed_at_the_question(0o700), "writable from then on");
    }

    /// The live proof, where the test runs. Only macOS has a sandbox to ask, and only out of
    /// one does what it says of this process vouch for what it says of another: there a
    /// child of this test's is in no sandbox either.
    #[test]
    fn the_live_proof_is_refused_to_a_process_in_no_sandbox_and_to_leadhand_in_one() {
        use crate::procs;
        use crate::sys::tests::sleeper;

        let made = a_launch();
        let kid = sleeper(true);
        let call = procs::identify(kid.pid()).expect("the child runs");
        let free = matches!(sys::sandboxed(getpid().as_raw_pid()), Ok(false));
        let why = if free {
            Unproven::NotSandboxed
        } else {
            Unproven::Unvouched
        };
        assert_eq!(prove(&made.folders, &call).err(), Some(why));
    }

    #[test]
    fn the_sandbox_mechanism_reaches_the_whole_session_at_a_handback_and_in_recovery() {
        let made = a_launch();
        let live = Sandbox::new(made.folders.clone(), Asks::live());
        assert_eq!(live.reach(When::Handback), Ok(Reach::Session));
        assert_eq!(live.reach(When::Recovery), Ok(Reach::Session));
    }

    /// What the rule holds beyond the descendants of tool calls: nothing. `claude`, its
    /// helpers and every leadhand call it starts run in no sandbox.
    #[test]
    fn the_launchs_processes_are_held_wherever_they_moved_and_claude_and_its_helpers_are_not() {
        let made = a_launch();
        let folders = &made.folders;
        let shell = of_the_launch(10, 2, folders);
        let child = of_the_launch(11, 10, folders);
        // One that left its group, its session and its tree: the process that started it
        // is gone.
        let mut orphan = of_the_launch(12, 11, folders);
        orphan.info.ppid = 1;
        let world = World::of(vec![
            me(),
            // `claude`, a helper of its own (`caffeinate`), and another leadhand call of the
            // supervisor's (its timer).
            fake(2, 0),
            fake(3, 2),
            fake(4, 2),
            shell.clone(),
            child.clone(),
            orphan.clone(),
        ]);
        // The kernel's own pid is listed, and is no process to ask about.
        world.ghosts.borrow_mut().push((None, 0));
        assert_eq!(
            world.held(folders, &[]),
            Ok(vec![shell.record(), child.record(), orphan.record()])
        );
        assert_eq!(world.listings.get(), 1);
    }

    /// The supervisor's own Bash calls run in the same sandbox as a worker's. One that is no
    /// plain leadhand call, which alone the settings keep out of the sandbox, is held as a
    /// worker's is: the rule can't tell them apart, and `account` does so by when each
    /// started.
    #[test]
    fn a_sandboxed_call_of_the_supervisors_is_held_as_a_workers_is() {
        let made = a_launch();
        let folders = &made.folders;
        let supervisors = of_the_launch(30, 2, folders);
        let workers = of_the_launch(10, 2, folders);
        let world = World::of(vec![me(), fake(2, 0), supervisors.clone(), workers.clone()]);
        assert_eq!(
            world.held(folders, &[]),
            Ok(vec![supervisors.record(), workers.record()])
        );
    }

    /// A world of this process, one process of the launch's (`pid(10)`) and `other`; and the
    /// launch's process's record.
    fn beside(folders: &SandboxFolders, other: &Fake) -> (World, ProcRecord) {
        let ours = of_the_launch(10, 2, folders);
        let world = World::of(vec![me(), ours.clone(), other.clone()]);
        (world, ours.record())
    }

    #[test]
    fn an_unsandboxed_process_of_the_operators_is_never_held() {
        let made = a_launch();
        let operators = fake(20, 0);
        let (world, ours) = beside(&made.folders, &operators);
        // It may write the workspace and both folders, as far as a sandbox goes.
        let may = |path: &Path| world.may_write(operators.info.pid, path).ok();
        assert_eq!(may(Path::new(WORKSPACE)), Some(true));
        assert_eq!(may(&made.folders.granted()), Some(true));
        assert_eq!(world.held(&made.folders, &[]), Ok(vec![ours]));
    }

    #[test]
    fn a_process_of_a_session_started_in_the_same_repository_is_never_held() {
        let made = a_launch();
        // Its sandbox grants its start folder, and so the run's workspace inside it.
        let theirs = fake(20, 0).granted(&[Path::new(REPO), Path::new(TMP)]);
        let (world, ours) = beside(&made.folders, &theirs);
        let may = |path: &Path| world.may_write(theirs.info.pid, path).ok();
        assert_eq!(may(Path::new(WORKSPACE)), Some(true));
        assert_eq!(may(&made.folders.control()), Some(false));
        assert_eq!(world.held(&made.folders, &[]), Ok(vec![ours]));
    }

    #[test]
    fn a_process_of_a_session_started_in_the_operators_home_folder_is_never_held() {
        let made = a_launch();
        // Its sandbox grants the home folder with all that is under it: here the folder
        // the launch's own is in, and the repository.
        let home = made.root().parent().unwrap();
        let theirs = fake(20, 0).granted(&[home, Path::new(REPO)]);
        let (world, ours) = beside(&made.folders, &theirs);
        let may = |path: &Path| world.may_write(theirs.info.pid, path).ok();
        assert_eq!(may(Path::new(WORKSPACE)), Some(true));
        assert_eq!(may(&made.folders.granted()), Some(true));
        assert_eq!(world.held(&made.folders, &[]), Ok(vec![ours]));
    }

    #[test]
    fn a_process_of_another_guarded_launch_is_never_held() {
        let made = a_launch();
        // Another run's launch, or an earlier launch of this run: its settings grant its
        // own folder, and here the same workspace.
        let other = a_launch();
        let theirs = of_the_launch(20, 0, &other.folders);
        let (world, ours) = beside(&made.folders, &theirs);
        assert_eq!(world.held(&made.folders, &[]), Ok(vec![ours]));
        // And the other launch's mechanism holds its own, not this one's.
        assert_eq!(world.held(&other.folders, &[]), Ok(vec![theirs.record()]));
    }

    #[test]
    fn a_process_the_sandbox_gives_no_answer_about_is_unclassified_and_never_passed_over() {
        let made = a_launch();
        let quiet = of_the_launch(20, 0, &made.folders).silent();
        let (world, _) = beside(&made.folders, &quiet);
        assert_eq!(
            world.held(&made.folders, &[]),
            Err(Gap::Unclassified(quiet.record()))
        );
        // It was asked about again, from a new listing, before that was said.
        assert_eq!(world.listings.get(), 2);
    }

    #[test]
    fn what_a_process_started_as_it_exited_under_the_question_is_held() {
        let made = a_launch();
        let folders = &made.folders;
        // The first listing shows a process of the launch's. As the sandbox is asked about
        // it, it has started another, which that listing doesn't show, and is gone: reaped,
        // or a zombie.
        let leaver = of_the_launch(20, 10, folders);
        let mut left = of_the_launch(21, 20, folders);
        left.info.ppid = 1;
        for zombie in [false, true] {
            let world = World::of(vec![me(), leaver.clone()]);
            let born = left.clone();
            let exits: Change = Box::new(move |procs| {
                if zombie {
                    let leaver = procs.iter_mut().find(|p| p.info.pid == pid(20));
                    leaver.unwrap().ending = true;
                } else {
                    procs.retain(|p| p.info.pid != pid(20));
                }
                procs.push(born.clone());
            });
            world.when_asked.borrow_mut().push((pid(20), exits));
            assert_eq!(
                world.held(folders, &[]),
                Ok(vec![left.record()]),
                "zombie: {zombie}"
            );
            // Reaped, it is in no later listing, and the second holds still. A zombie is
            // first seen ending in the second, and the third holds still.
            assert_eq!(world.listings.get(), if zombie { 3 } else { 2 });
        }
    }

    #[test]
    fn a_process_first_seen_ending_after_the_pids_were_listed_makes_that_listing_stale() {
        let made = a_launch();
        // A zombie nothing reaps. For all the first listing shows, it exited after the pids
        // were listed, having started what no list shows; by the second it was seen ending
        // before they were.
        let (world, ours) = beside(&made.folders, &fake(30, 0).ending());
        assert_eq!(world.held(&made.folders, &[]), Ok(vec![ours]));
        assert_eq!(world.listings.get(), 2);
    }

    #[test]
    fn a_listed_pid_that_names_no_process_any_more_makes_that_listing_stale() {
        let made = a_launch();
        let (world, ours) = beside(&made.folders, &fake(20, 0));
        world.ghosts.borrow_mut().push((Some(1), pid(30)));
        assert_eq!(world.held(&made.folders, &[]), Ok(vec![ours]));
        assert_eq!(world.listings.get(), 2);
    }

    #[test]
    fn a_table_that_never_holds_still_is_unreadable() {
        let made = a_launch();
        let (world, _) = beside(&made.folders, &fake(20, 0));
        world.ghosts.borrow_mut().push((None, pid(30)));
        assert_eq!(world.held(&made.folders, &[]), Err(Gap::TableUnreadable));
        assert_eq!(world.listings.get(), ROUNDS);
    }

    #[test]
    fn a_table_that_cannot_be_read_is_unreadable() {
        let made = a_launch();
        let other = fake(20, 0);
        // The pids can't be listed.
        let (world, _) = beside(&made.folders, &other);
        world.unlisted.set(true);
        assert_eq!(world.held(&made.folders, &[]), Err(Gap::TableUnreadable));
        // The table can't say what one of them is: another's, or this process itself.
        for (unreadable, listings) in [(other.info.pid, 1), (ME, 0)] {
            let (world, _) = beside(&made.folders, &other);
            world.unreadable.set(Some(unreadable));
            assert_eq!(world.held(&made.folders, &[]), Err(Gap::TableUnreadable));
            assert_eq!(world.listings.get(), listings);
        }
    }

    #[test]
    fn leadhand_in_a_sandbox_vouches_for_nothing() {
        let made = a_launch();
        let folders = &made.folders;
        let home = made.root().parent().unwrap();
        // The call making the handback ran in the launch's own sandbox, in another
        // session's, or in one that grants both folders.
        let sandboxed = [
            of_the_launch(1, 2, folders),
            fake(1, 2).granted(&[Path::new(TMP)]),
            fake(1, 2).granted(&[home]),
        ];
        for mine in sandboxed {
            let ours = of_the_launch(10, 2, folders);
            let world = World::of(vec![mine.clone(), ours]);
            assert_eq!(
                world.held(folders, &[]),
                Err(Gap::TableUnreadable),
                "{mine:?}"
            );
            assert_eq!(world.listings.get(), 0);
        }
    }

    #[test]
    fn folders_that_are_not_as_they_were_made_vouch_for_nothing() {
        let made = a_launch();
        let (world, ours) = beside(&made.folders, &fake(20, 0));
        made.chmod(0o700);
        assert_eq!(world.held(&made.folders, &[]), Err(Gap::TableUnreadable));
        assert_eq!(world.listings.get(), 0);
        made.chmod(0o500);
        assert_eq!(world.held(&made.folders, &[]), Ok(vec![ours.clone()]));
        // Changed while the table was read: what the sandbox said meanwhile is of no use.
        let root = made.root().to_path_buf();
        let changes: Change = Box::new(move |_| {
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        });
        let (world, _) = beside(&made.folders, &fake(20, 0));
        world.when_asked.borrow_mut().push((ours.pid, changes));
        assert_eq!(world.held(&made.folders, &[]), Err(Gap::TableUnreadable));
        assert_eq!(world.listings.get(), 1);
    }

    /// What the acknowledgment's second look is told of a sandbox it can't vouch for: why,
    /// when the table could be read. Folders not as they were made (which gone ones never are
    /// again) are a gap (`Gap::Unvouched`); leadhand in a sandbox is an error, saying where to
    /// run it (`Gap::Error`, round 3's I-1); and `TableUnreadable` only when the table can't
    /// say. What `held` answers is `TableUnreadable` all the same (the tests above).
    #[test]
    fn a_sandbox_that_cant_vouch_says_why_unless_the_table_cant_say() {
        let made = a_launch();
        let folders = &made.folders;
        let vouched =
            |world: &World| world.asked_by(|asks| Sandbox::new(folders.clone(), asks).vouched());
        let (world, _) = beside(folders, &fake(20, 0));
        assert_eq!(vouched(&world), Ok(()));
        made.chmod(0o700);
        assert_eq!(
            vouched(&world),
            Err(Gap::Unvouched(format!(
                "its folders are not as they were made: {} can be written, so what is in it \
                 could be replaced",
                made.root().display()
            )))
        );
        made.chmod(0o500);
        let mine = of_the_launch(1, 2, folders);
        let world = World::of(vec![mine, of_the_launch(10, 2, folders)]);
        assert_eq!(vouched(&world), Err(Gap::Error(IN_A_SANDBOX.into())));
        let (world, _) = beside(folders, &fake(20, 0));
        world.unreadable.set(Some(ME));
        assert_eq!(vouched(&world), Err(Gap::TableUnreadable));
    }

    /// Whether leadhand runs in a sandbox is asked before the folders are looked at: in one,
    /// with the folders changed as well, the look can't be made at all, and that is what it
    /// says, never a gap in the evidence the operator's word could cover (Task 12's carry).
    #[test]
    fn leadhand_in_a_sandbox_is_told_before_folders_not_as_they_were_made() {
        let made = a_launch();
        let folders = &made.folders;
        let world = World::of(vec![
            of_the_launch(1, 2, folders),
            of_the_launch(10, 2, folders),
        ]);
        made.chmod(0o700);
        let vouched = world.asked_by(|asks| Sandbox::new(folders.clone(), asks).vouched());
        made.chmod(0o500);
        assert_eq!(vouched, Err(Gap::Error(IN_A_SANDBOX.into())));
    }

    /// The second look with a launch's sandbox as its mechanism (round 3, I-1): folders not as
    /// they were made are a gap it names and looks past, holding nothing; a leadhand that runs
    /// in a sandbox itself, the launch's own here, can't make the look at all, and that is the
    /// error, naming where to run it, never a gap the operator's word covers.
    #[test]
    fn the_second_look_errs_when_leadhand_runs_in_a_sandbox_and_names_changed_folders() {
        let made = a_launch();
        let folders = &made.folders;
        let look = |world: &World| {
            world.asked_by(|asks| {
                let mut uncovered = Vec::new();
                let held = super::super::held_now(
                    &Sandbox::new(folders.clone(), asks),
                    &[],
                    &mut uncovered,
                );
                (held.map_err(|e| e.message), uncovered)
            })
        };
        let (world, ours) = beside(folders, &fake(20, 0));
        assert_eq!(look(&world), (Ok(vec![ours]), Vec::new()));
        made.chmod(0o700);
        let changed = Gap::Unvouched(format!(
            "its folders are not as they were made: {} can be written, so what is in it could \
             be replaced",
            made.root().display()
        ));
        assert_eq!(look(&world), (Ok(Vec::new()), vec![changed]));
        made.chmod(0o500);
        let world = World::of(vec![
            of_the_launch(1, 2, folders),
            of_the_launch(10, 2, folders),
        ]);
        assert_eq!(look(&world), (Err(IN_A_SANDBOX.to_string()), Vec::new()));
    }

    #[test]
    fn a_recorded_process_the_sandbox_puts_outside_the_launch_is_unclassified() {
        let made = a_launch();
        // The census says a worker's call had it. The sandbox says it is in none.
        let odd = fake(20, 10);
        let (world, ours) = beside(&made.folders, &odd);
        assert_eq!(
            world.held(&made.folders, &[ours.clone(), odd.record()]),
            Err(Gap::Unclassified(odd.record()))
        );
        // A recorded process that is the launch's is held as any other. One that is gone,
        // or whose pid is another process's now, is nothing to the mechanism.
        let gone = of_the_launch(21, 10, &made.folders).record();
        let reused = ProcRecord {
            start: "1.000000".to_string(),
            ..odd.record()
        };
        assert_eq!(
            world.held(&made.folders, &[ours.clone(), gone, reused]),
            Ok(vec![ours])
        );
    }

    #[test]
    fn a_launch_is_covered_by_its_sandbox_once_its_folders_are_recorded() {
        let run = run_dir();
        let paths = run_paths(run.path());
        let made = a_launch();
        let profile = Mechanism::SandboxProfile;
        let reach = |mechanism, launch: Option<&str>| {
            let coverage = of_launch(mechanism, &paths, launch).unwrap();
            (coverage.reach(When::Handback), coverage.held(&[]).err())
        };
        let nothing = (Err(Gap::NoMechanism), Some(Gap::NoMechanism));
        // No folders recorded for the launch: the mechanism's name alone, which holds nothing.
        assert_eq!(reach(profile, Some(NONCE)), nothing);
        record_folders(&paths, NONCE, proven(&made.folders)).unwrap();
        assert_eq!(reach(profile, Some(NONCE)).0, Ok(Reach::Session));
        // Another launch of the run recorded none, and neither did a dispatch with no launch
        // or one whose launch is no nonce.
        let later = "fedcba9876543210fedcba9876543210";
        for launch in [Some(later), Some("n2"), None] {
            assert_eq!(reach(profile, launch), nothing, "{launch:?}");
        }
        // A launch in a mode with another mechanism, or none, asks no sandbox. With none by
        // rule a handback is accounted by what the census attributes alone.
        assert_eq!(
            reach(Mechanism::None, Some(NONCE)),
            (Ok(Reach::Attributed), Some(Gap::NoMechanism))
        );
        assert_eq!(reach(Mechanism::CensusOnly, Some(NONCE)), nothing);
        #[cfg(feature = "testing")]
        assert_eq!(
            reach(Mechanism::Test, Some(NONCE)),
            (Ok(Reach::Recorded), None)
        );
        // A record that can't be read is an error, never a launch with no folders.
        fs::write(paths.guard_sandbox(NONCE), "{").unwrap();
        assert!(of_launch(profile, &paths, Some(NONCE)).is_err());
        assert!(of_launch(Mechanism::None, &paths, Some(NONCE)).is_ok());
    }

    /// This test and the next run against the real table and the real sandbox: in a sandbox
    /// when Claude Code runs them, in none on CI. Each expects what is true where it runs.
    ///
    /// In a sandbox, this test's processes are real processes of another sandboxed session,
    /// whose sandbox grants a temporary folder with all that is in it, and nothing of `/Users`
    /// or `/private/etc`. Links to such folders stand in for a launch's two, so that the
    /// sandbox's own answers put these processes where a launch's or another session's would
    /// be: granted the folder and refused the control, as a launch's own are; granted both,
    /// as those of a session that may write a folder above them; granted neither, as those of
    /// a session elsewhere. In no sandbox, they are the operator's processes, and never a
    /// launch's.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_live_sandboxs_answers_about_real_processes_are_judged_by_where_the_folders_lead() {
        use crate::sys::tests::sleeper;

        let me = getpid().as_raw_pid();
        let inside = sys::sandboxed(me).expect("an answer about this process");
        let (writable, more) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (users, etc) = (Path::new("/Users"), Path::new("/private/etc"));
        // In a session of its own, as a process that left its call's group and session is.
        let kid = sleeper(true);
        // Where the granted folder and the control lead, and whether a process of this
        // test's is then a launch's when the test runs in a sandbox.
        let leads = [
            (writable.path(), users, true),
            (writable.path(), more.path(), false),
            (users, etc, false),
        ];
        for (granted, control, launchs) in leads {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("launch");
            fs::create_dir(&root).unwrap();
            symlink(granted, root.join("granted")).unwrap();
            symlink(control, root.join("control")).unwrap();
            let live = Sandbox::new(SandboxFolders { root }, Asks::live());
            // Folders not as `create` makes them: a gap, unless this process runs in a
            // sandbox, which is told first (Task 12's carry).
            let looked = live.vouch();
            if inside {
                assert_eq!(looked, Err(Gap::Error(IN_A_SANDBOX.into())));
            } else {
                assert!(matches!(looked, Err(Gap::Unvouched(_))), "{looked:?}");
            }
            let alive = live.scan().expect("the table holds still");
            let found = |pid: i32| -> Vec<bool> {
                let of = alive.iter().filter(|(info, _)| info.pid == pid);
                of.map(|(_, ours)| *ours).collect()
            };
            let want = [inside && launchs];
            assert_eq!(found(kid.pid()), want, "{granted:?} {control:?}");
            assert_eq!(found(me), want, "{granted:?} {control:?}");
            // `launchd` is in no sandbox, and never a launch's.
            assert_eq!(found(1), [false]);
        }
    }

    #[test]
    fn the_live_mechanism_holds_nothing_where_no_launch_runs_and_vouches_for_nothing_in_a_sandbox()
    {
        let made = a_launch();
        let live = Sandbox::new(made.folders.clone(), Asks::live());
        // Only macOS has a sandbox to ask, and only out of one does what it says of this
        // process vouch for what it says of the rest.
        let free = matches!(sys::sandboxed(getpid().as_raw_pid()), Ok(false));
        let want = if free {
            Ok(Vec::new())
        } else {
            Err(Gap::TableUnreadable)
        };
        assert_eq!(live.held(&[]), want);
    }

    /// The rule against real processes under real profiles, each put under its own by the
    /// system's tool: a launch's, one of a session started in the same repository, one of a
    /// session whose sandbox grants the folder above the launch's, another launch's, and one
    /// in no sandbox. Each left its group and session, as an escaped writer does.
    ///
    /// No sandbox lets another be started inside it, so this test can run only outside one.
    /// It is ignored in an ordinary run, and CI's macOS job runs it by name. Where it can't
    /// start a sandbox it fails, and says how to run it.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "starts sandboxes, which no sandbox allows: CI's macOS job runs it by name"]
    fn the_real_sandbox_tells_a_launchs_processes_from_every_other_sessions() {
        use crate::sys::detach_session;
        use crate::sys::tests::{Kid, a_sandbox_can_be_started_here};

        let me = getpid().as_raw_pid();
        assert!(
            a_sandbox_can_be_started_here(),
            "no sandbox can be started here, as none can from inside one (this process is in \
             a sandbox: {:?}). Run this test outside any sandbox:\n\
             cargo test --locked --features testing --lib -- --ignored --exact \
             quiesce::coverage::tests::\
             the_real_sandbox_tells_a_launchs_processes_from_every_other_sessions",
            sys::sandboxed(me).ok()
        );
        let real = |dir: &tempfile::TempDir| fs::canonicalize(dir.path()).unwrap();
        let made = a_launch();
        let other = a_launch();
        let (repo_dir, tmp_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (repo, tmp) = (real(&repo_dir), real(&tmp_dir));
        let workspace = repo.join("workspace");
        fs::create_dir(&workspace).unwrap();
        let above = made.root().parent().unwrap().to_path_buf();
        // A profile as a session's is: every write refused but those under the folders it
        // grants.
        let profile = |grants: &[&Path]| {
            let allowed: String = grants
                .iter()
                .map(|g| format!(" (subpath {:?})", g.to_str().unwrap()))
                .collect();
            format!("(version 1)(allow default)(deny file-write*)(allow file-write*{allowed})")
        };
        // `sleep 30` in a session of its own, under the profile `under` or in no sandbox.
        let started = |under: Option<String>| {
            let mut cmd = match &under {
                Some(profile) => {
                    let mut cmd = Command::new("/usr/bin/sandbox-exec");
                    cmd.args(["-p", profile, "/bin/sleep", "30"]);
                    cmd
                }
                None => {
                    let mut cmd = Command::new("/bin/sleep");
                    cmd.arg("30");
                    cmd
                }
            };
            cmd.stdin(Stdio::null());
            detach_session(&mut cmd);
            let mut kid = Kid(cmd.spawn().expect("spawn"));
            // The system's tool puts itself in the sandbox, and then runs the command.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while sys::sandboxed(kid.pid()).ok() != Some(under.is_some()) {
                let ended = kid.0.try_wait().expect("wait");
                assert_eq!(ended, None, "ended before it was in its sandbox: {under:?}");
                assert!(std::time::Instant::now() < deadline, "never in its sandbox");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            kid
        };
        let granted = made.folders.granted();
        let theirs = other.folders.granted();
        let launchs = started(Some(profile(&[&granted, &workspace, &tmp])));
        let same_repo = started(Some(profile(&[&repo, &tmp])));
        let from_above = started(Some(profile(&[&above, &repo])));
        let another = started(Some(profile(&[&theirs, &workspace, &tmp])));
        let operators = started(None);
        // What the sandbox says of each about the launch's two folders: whether it is in a
        // sandbox, may write the granted folder, and may write the control.
        let live = Sandbox::new(made.folders.clone(), Asks::live());
        let says = |kid: &Kid| match sys::proc_life(kid.pid()) {
            Life::Running(info) => live
                .answers(&info)
                .map(|a| (a.sandboxed, a.granted, a.control)),
            _ => None,
        };
        let (yes, no) = (true, false);
        assert_eq!(says(&launchs), Some((yes, yes, no)));
        assert_eq!(says(&same_repo), Some((yes, no, no)));
        assert_eq!(says(&from_above), Some((yes, yes, yes)));
        assert_eq!(says(&another), Some((yes, no, no)));
        assert_eq!(says(&operators), Some((no, yes, yes)));
        // Each launch's mechanism holds its own process, and nothing else on the machine.
        let held = |folders: &SandboxFolders| -> Vec<i32> {
            let live = Sandbox::new(folders.clone(), Asks::live());
            let held = live.held(&[]).expect("the mechanism can say");
            held.iter().map(|p| p.pid).collect()
        };
        assert_eq!(held(&made.folders), [launchs.pid()]);
        assert_eq!(held(&other.folders), [another.pid()]);
        // And only the launch's own process proves its folders.
        let proof = |kid: &Kid| {
            let call = crate::procs::identify(kid.pid()).expect("it runs");
            prove(&made.folders, &call).err()
        };
        assert_eq!(proof(&launchs), None);
        assert_eq!(proof(&same_repo), Some(Unproven::GrantedRefused));
        assert_eq!(proof(&from_above), Some(Unproven::ControlGranted));
        assert_eq!(proof(&another), Some(Unproven::GrantedRefused));
        assert_eq!(proof(&operators), Some(Unproven::NotSandboxed));

        // The launcher's watch, end to end (Task 19's ruling 1): a probe of the launch's, in
        // its sandbox, a child of this process (which stands in for the launch's `claude`),
        // writes its pid in `granted` and waits for the answer, as the probe program does; the
        // watch proves the launch's folders by it while it waits, records them, and answers.
        let run = tempfile::tempdir().unwrap();
        let watch = crate::launch::probe::Watch {
            folders: made.folders.clone(),
            paths: crate::state::run_paths(run.path()),
            launch: NONCE.to_string(),
        };
        let pid_file = granted.join(format!(".leadhand-probe-{NONCE}.pid"));
        let done_file = granted.join(format!(".leadhand-probe-{NONCE}.done"));
        let script = "printf '%s\\n' \"$$\" > \"$1\"; n=0; \
                      while [ ! -e \"$2\" ]; do n=$((n + 1)); \
                      if [ \"$n\" -gt 600 ]; then exit 9; fi; sleep 0.05; done; \
                      rm -f \"$1\" \"$2\"";
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        let under = profile(&[&granted, &workspace, &tmp]);
        cmd.args(["-p", &under, "/bin/sh", "-c", script, "sh"])
            .arg(&pid_file)
            .arg(&done_file)
            .stdin(Stdio::null());
        let mut probe = Kid(cmd.spawn().expect("spawn"));
        let stop = std::sync::atomic::AtomicBool::new(false);
        let ended = std::thread::scope(|scope| {
            let watching = scope.spawn(|| watch.run(me, &stop));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
            let ended = loop {
                match probe.0.try_wait().expect("wait") {
                    Some(status) => break Some(status),
                    None if std::time::Instant::now() > deadline => break None,
                    None => std::thread::sleep(std::time::Duration::from_millis(20)),
                }
            };
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            watching.join().unwrap();
            ended
        });
        assert!(
            ended.is_some_and(|s| s.success()),
            "the probe was not answered: {ended:?}"
        );
        let recorded = folders_of(&watch.paths, NONCE).unwrap();
        assert_eq!(recorded.map(|f| f.root), Some(made.root().to_path_buf()));
        let unproven = crate::launch::probe::read_unproven(&watch.paths, NONCE).unwrap();
        assert_eq!(unproven, None);
        assert!(!pid_file.exists() && !done_file.exists());
    }

    #[test]
    fn a_mechanism_that_is_not_built_holds_nothing() {
        let unbuilt = [
            Mechanism::LauncherSubreaper,
            Mechanism::SandboxProfile,
            Mechanism::CensusOnly,
            Mechanism::None,
        ];
        for mechanism in unbuilt {
            // None by rule: a handback is accounted by what the census attributes alone.
            let want = match mechanism {
                Mechanism::None => Ok(Reach::Attributed),
                _ => Err(Gap::NoMechanism),
            };
            assert_eq!(mechanism.reach(When::Handback), want, "{mechanism:?}");
            assert_eq!(mechanism.held(&[]), Err(Gap::NoMechanism), "{mechanism:?}");
        }
        // In recovery the launcher is gone, and its subreaper with it.
        assert_eq!(
            Mechanism::LauncherSubreaper.reach(When::Recovery),
            Err(Gap::LauncherGone)
        );
        for mechanism in &unbuilt[1..] {
            assert_eq!(
                mechanism.reach(When::Recovery),
                Err(Gap::NoMechanism),
                "{mechanism:?}"
            );
        }
    }

    #[cfg(feature = "testing")]
    #[test]
    fn the_test_mechanism_holds_the_recorded_processes_that_are_alive() {
        use crate::procs;
        use crate::sys::tests::sleeper;

        let mechanism = Mechanism::Test;
        assert_eq!(mechanism.reach(When::Handback), Ok(Reach::Recorded));
        assert_eq!(mechanism.reach(When::Recovery), Ok(Reach::Recorded));
        let kid = sleeper(true);
        let record = |pid: i32, start: String| ProcRecord {
            pid,
            start,
            ppid: 1,
            pgid: pid,
            sid: pid,
        };
        let start = procs::identify(kid.pid()).unwrap().start;
        let live = record(kid.pid(), start.clone());
        // The same pid under another start time is another process, and gone.
        let reused = record(kid.pid(), format!("{start}0"));
        let recorded = [reused, live.clone()];
        assert_eq!(mechanism.held(&recorded), Ok(vec![live]));
        assert_eq!(mechanism.held(&[]), Ok(vec![]));
    }
}
