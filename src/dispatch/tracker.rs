//! Codex and its recorded processes (`dispatch._Tracker`): recording them, signalling them by
//! identity, and confirming they are gone; and the loop that carries out a state machine's
//! process actions (`carry_out`), shared by the runner's watch and a cancel's stop ladder
//! (`stop`).
//!
//! Each process is recorded as (pid, pgid, start time), and counts as the one recorded only
//! while its pid still has that start time; a zombie counts as gone. One the process table
//! cannot tell about (`Presence::Unknown`) is never counted gone, so a stop is never confirmed
//! while it is there, and never signalled; nor is a stop confirmed while the last walk of
//! Codex's tree could not read the table (`blind`), or the last tag sweep could not read it or
//! the protected chains it needed (`unswept`), or the last session sweep could not read it
//! (`escapes_unread`), or the first empty listing of a followed session still needs a second
//! (`Session::Emptied`), or an original's failed fresh proof is still pending
//! (`session_unproved`; together, `unconfirmed`). With a dispatch tag, a snapshot also sweeps up
//! every process of this user carrying it, so a process that left Codex's tree before a
//! snapshot saw it is stopped too (M4); but never one that started before the runner whose tag
//! it is, nor one on a protected parent chain: the sweeping process's, and in the runner, that
//! of the process that asked for a cancel (`screen`, `requester`). `procs.json` names those
//! instead. Two more finders go through the same refusals (spec 1.11): every snapshot sweeps
//! Codex's session while it is known to be Codex's (`follow`), so a process that left the tree
//! but not the session is found where its environment cannot be read; and the runner's walks
//! its own tree (`walking_from`), where Linux re-parents what leaves Codex's.

use std::collections::VecDeque;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::thread;
use std::time::Instant;

use rustix::io::Errno;
use rustix::process::{Pid, WaitId, WaitIdOptions, getpid, waitid};
use serde::{Serialize, Serializer};
use serde_json::value::RawValue;

use super::own::{OwnerLock, SPAWN, runner_alive_in};
use super::request::StoppedProc;
use super::runner::{Action, Event, Ladder, Liveness, Runner, Sig};
use super::{CANCEL, PROCS, RUNNER, TAG_VAR, field, proc_record, read_json_object};
use crate::error::Result;
use crate::procs::{self, NoSweep, Presence, ProcId, ProcInfo};
use crate::store::write_json_atomic;
use crate::wire::{PyMap, PyStr};

/// `procs.json`: the recorded processes still alive, by pid; the last tag sweep's unreadable
/// environments when there were any; and the processes it matched and left out (`screen`)
/// when there were any.
#[derive(Clone, Debug, PartialEq, Serialize)]
struct ProcsFile {
    descendants: Vec<StoppedProc>,
    #[serde(skip_serializing_if = "Unreadable::is_empty")]
    tag_unreadable: Unreadable,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tag_refused: Vec<i32>,
}

/// `procs.json`'s field for what the last tag sweep left out: the one field a look's record
/// changes (`Tracker::record_refusals`).
const TAG_REFUSED: &str = "tag_refused";

/// The pids whose environment the last tag sweep could not read, or `unsupported` where the
/// process table could not be read at all or the environment reader failed its self-check.
#[derive(Clone, Debug, PartialEq)]
enum Unreadable {
    Pids(Vec<i32>),
    Unsupported,
}

impl Unreadable {
    fn is_empty(&self) -> bool {
        matches!(self, Unreadable::Pids(pids) if pids.is_empty())
    }
}

impl Serialize for Unreadable {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Unreadable::Pids(pids) => pids.serialize(s),
            Unreadable::Unsupported => s.serialize_str("unsupported"),
        }
    }
}

/// Codex and its recorded descendants (`_Tracker`).
pub struct Tracker {
    wd: PathBuf,
    codex: Option<StoppedProc>,
    child: Option<Child>,
    exit: Option<ExitStatus>,
    /// Whether `newly_exited` has given Codex's exit already.
    exit_seen: bool,
    tag: Option<String>,
    /// The recorded processes not yet seen gone, in the order first recorded.
    live: Vec<StoppedProc>,
    /// Every process ever recorded, in that order.
    seen: Vec<StoppedProc>,
    saved: Option<ProcsFile>,
    unreadable: Unreadable,
    /// The start time of the runner whose tag the sweep looks for: D1's floor (`screen`).
    /// `None` when there is none to be had; the sweep then adds what it finds, as before D1.
    floor: Option<String>,
    /// Whether this is the runner's own tracker (`for_runner`), whose sweeps also leave out
    /// the chain of whoever asked for a cancel (`requester`).
    runner: bool,
    /// The pids the last tag sweep matched and left out (`screen`), sorted: `procs.json`'s
    /// `tag_refused`.
    refused: Vec<i32>,
    /// Whether the last walk of Codex's tree could not read the process table: what it would
    /// have recorded is not known, so nothing counts as stopped (`liveness`, `alive`) until a
    /// later snapshot reads the table again (a walk, or once Codex is gone, a read alone).
    blind: bool,
    /// Whether the last tag sweep could not read the process table, or could not read the
    /// protected chains it needed to clear what it found (`screen_with`): what carries the tag
    /// is not known to be stopped. Each sweep sets it afresh. A sweep the environment reader's
    /// failed self-check skips does not set it (PR #14's rule).
    unswept: bool,
    /// The runner's own pid, in the runner's tracker (`walking_from`): every snapshot also
    /// walks the runner's tree, where a process that leaves Codex's is re-parented on Linux
    /// (the runner is a child subreaper), leaving out the runner and Codex.
    root: Option<i32>,
    /// What this tracker knows of Codex's session (`follow`).
    session: Session,
    /// An original matched a listing but could not be freshly proved in this session.
    /// Even before a first successful proof, this stays unconfirmed until a fresh proof or
    /// two consecutive empty listings. It never authorizes sweeping a listing.
    session_unproved: bool,
    /// The pids the last snapshot's escape finders (the session sweep, and the walk of the
    /// runner's tree) found outside what was recorded and left out (`screen_with`), sorted:
    /// with the tag sweep's, `procs.json`'s `tag_refused`.
    escapes_refused: Vec<i32>,
    /// Whether the last snapshot's session sweep could not read the process table or prove
    /// an original identity in it, or the escape finders could not read the protected
    /// chains they needed: what is left in Codex's session, or what left its tree, is not
    /// known to be stopped. Each snapshot sets it afresh.
    escapes_unread: bool,
    /// Whether a snapshot keeps `procs.json` in `wd`: not for a tracker with no dispatch
    /// folder (`of_recorded`).
    keeps_file: bool,
}

impl Tracker {
    /// A tracker for Codex (`codex`, our own unreaped child when `child` is given), with the
    /// dispatch tag the sweep looks for. Codex's session is followed from the start when Codex
    /// is our own child: its number cannot be another session's while Codex is unreaped.
    /// `exited` observes without reaping; only `wait`, after cleanup, releases that identity.
    /// A loaded tracker has no such reservation and must prove every listing afresh.
    pub fn new(
        wd: &Path,
        codex: Option<StoppedProc>,
        child: Option<Child>,
        tag: Option<String>,
    ) -> Tracker {
        let session = if child.is_some() {
            Session::Followed
        } else {
            Session::Unknown
        };
        Tracker {
            wd: wd.to_path_buf(),
            codex,
            child,
            exit: None,
            exit_seen: false,
            tag,
            live: Vec::new(),
            seen: Vec::new(),
            saved: None,
            unreadable: Unreadable::Pids(Vec::new()),
            floor: None,
            runner: false,
            refused: Vec::new(),
            blind: false,
            unswept: false,
            root: None,
            session,
            session_unproved: false,
            escapes_refused: Vec::new(),
            escapes_unread: false,
            keeps_file: true,
        }
    }

    /// A tracker of processes recorded elsewhere (the guard's census, `quiesce::account`), for
    /// the stop ladder: no Codex, no tag and no session to follow, and no dispatch folder, so
    /// it keeps no `procs.json`.
    pub fn of_recorded(procs: Vec<StoppedProc>) -> Tracker {
        let mut tracker = Tracker::new(Path::new(""), None, None, None);
        tracker.keeps_file = false;
        for rec in procs {
            tracker.add(rec);
        }
        tracker
    }

    /// The tracker of a dispatch whose runner is gone (`_Tracker.load`): Codex as `runner.json`
    /// records it, the descendants `procs.json` last recorded (those with a pid and a start
    /// time), the dispatch tag, and D1's floor (`floor_of`). A record is judged by its pid and
    /// start time alone, as the Python judges it (`proc_record`); one with no integer pid is no
    /// process. Its sweeps are its caller's own: they leave out the caller's chain, and never
    /// read the `cancel` file's requester (`for_runner`).
    pub fn load(wd: &Path) -> Result<Tracker> {
        let runner = read_json_object(&wd.join(RUNNER))?.unwrap_or_default();
        let saved = read_json_object(&wd.join(PROCS))?.unwrap_or_default();
        let codex = field::<Box<RawValue>>(&runner, "codex").and_then(|raw| proc_record(&raw));
        let tag = field::<String>(&runner, "tag").filter(|tag| !tag.is_empty());
        let mut tracker = Tracker::new(wd, codex, None, tag);
        tracker.floor = floor_of(wd, &runner);
        let descendants: Vec<Box<RawValue>> = field(&saved, "descendants").unwrap_or_default();
        for raw in &descendants {
            if let Some(rec) = proc_record(raw)
                && rec.pid != 0
                && rec.start.as_deref().is_some_and(|s| !s.is_empty())
            {
                tracker.add(rec);
            }
        }
        Ok(tracker)
    }

    /// This tracker as the runner's own (`run_runner`): D1's floor is `floor`, the runner's
    /// recorded start (`None` when it has none: no floor), and each tag sweep also leaves out
    /// the process that asked for a cancel and its parent chain (`requester`, read at the
    /// sweep). A live runner carries out a cancel itself, so its own chain, which every sweep
    /// leaves out, is not the requester's.
    pub fn for_runner(mut self, floor: Option<String>) -> Tracker {
        self.floor = floor;
        self.runner = true;
        self
    }

    /// This tracker walking the tree below `root`, the runner's own pid, at every snapshot
    /// (`run_runner`, after `sys::become_subreaper`): what it finds there besides Codex and
    /// what was recorded goes through the sweep's refusals. Never this process in a test that
    /// runs others: its tree is theirs too.
    pub fn walking_from(mut self, root: i32) -> Tracker {
        self.root = Some(root);
        self
    }

    /// Codex's exit status, without reaping our child: its pid holds the session number
    /// through cleanup, even when exit observations repeat or the tracker is suspended.
    pub fn exited(&mut self) -> Option<ExitStatus> {
        if self.exit.is_none()
            && let Some(child) = &self.child
        {
            // An error polling our own child leaves it counted as running: never as gone.
            let status = loop {
                match waitid(
                    WaitId::Pid(Pid::from_child(child)),
                    WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG,
                ) {
                    Err(Errno::INTR) => continue,
                    answer => break answer.ok().flatten(),
                }
            };
            self.exit = status.and_then(|s| {
                // Both supported systems encode an exit in the high byte, or a signal
                // in the low bits with bit 7 indicating a core dump.
                s.exit_status()
                    .map(|code| ExitStatus::from_raw(code << 8))
                    .or_else(|| {
                        s.terminating_signal().map(|signal| {
                            ExitStatus::from_raw(signal | if s.dumped() { 0x80 } else { 0 })
                        })
                    })
            });
        }
        self.exit
    }

    /// Codex's exit status the first time it is seen here, `None` before and after.
    pub fn newly_exited(&mut self) -> Option<ExitStatus> {
        let status = self.exited()?;
        (!std::mem::replace(&mut self.exit_seen, true)).then_some(status)
    }

    /// Reaps Codex after cleanup, including an exit already observed with `exited`.
    /// Subsequent calls return the same status without waiting on a released pid.
    pub fn wait(&mut self) -> Option<ExitStatus> {
        if let Some(child) = &mut self.child
            && let Ok(status) = child.wait()
        {
            self.exit = Some(status);
            self.child = None;
        }
        self.exit
    }

    /// Whether Codex is alive: what a signal to it and a walk of its tree need.
    pub fn codex_alive(&mut self) -> bool {
        self.codex_presence() == Presence::Alive
    }

    /// Whether Codex is alive, gone, or one the process table cannot tell about.
    fn codex_presence(&mut self) -> Presence {
        if self.exit.is_some() {
            return Presence::Gone;
        }
        if self.child.is_some() {
            // Our own unreaped child: its pid (and group) cannot be reused until we reap it,
            // so it is identified even when its start time could not be read.
            return if self.exited().is_none() {
                Presence::Alive
            } else {
                Presence::Gone
            };
        }
        self.codex
            .as_ref()
            .map_or(Presence::Gone, StoppedProc::presence)
    }

    /// The identity a target is signalled under: a recorded process's own record; Codex,
    /// while it is our unreaped child, as the process table shows its pid now.
    fn identity(&mut self, target: &StoppedProc, is_codex: bool) -> Option<ProcId> {
        if is_codex && self.child.is_some() {
            return if self.codex_alive() {
                procs::identify(target.pid)
            } else {
                None
            };
        }
        target.id()
    }

    fn add(&mut self, rec: StoppedProc) {
        let same = |p: &StoppedProc| p.pid == rec.pid && p.start == rec.start;
        if !self.live.iter().any(same) {
            self.live.push(rec.clone());
        }
        if !self.seen.iter().any(same) {
            self.seen.push(rec);
        }
    }

    /// `find_tagged`: every live process carrying the dispatch tag, but those the second proof
    /// of ownership leaves out (`screen`), whose pids it keeps for `procs.json`'s
    /// `tag_refused`. Processes whose environment cannot be read (or a platform where none
    /// can, or an environment reader that fails its self-check) are noted in `procs.json`. It
    /// writes nothing itself: a snapshot writes what it found, and a sweep that only looks
    /// makes its record with `record_refusals`.
    pub fn find_tagged(&mut self) {
        let Some(tag) = &self.tag else {
            return;
        };
        match procs::tagged(&format!("{TAG_VAR}={tag}")) {
            Err(why) => {
                self.unreadable = Unreadable::Unsupported;
                self.refused = Vec::new();
                self.unswept = why == NoSweep::Table;
            }
            Ok((found, unreadable)) => {
                self.unreadable = Unreadable::Pids(unreadable);
                let protected = self.protected();
                let (added, refused, unknown) =
                    screen_with(found, self.floor.as_deref(), protected.as_deref());
                self.refused = refused;
                self.unswept = unknown;
                for p in &added {
                    self.add(record_of(p));
                }
            }
        }
    }

    /// D2's chains, read now: this process's parent, its parent, and so on; and in the runner,
    /// the process that asked for a cancel, with its own. `None` when one cannot be read.
    fn protected(&self) -> Option<Vec<i32>> {
        let mut protected = procs::ancestors(getpid().as_raw_pid());
        if self.runner
            && let Some(pid) = requester(&self.wd)
        {
            protected = protected.and_then(|mut chain| {
                chain.push(pid);
                chain.extend(procs::ancestors(pid)?);
                Some(chain)
            });
        }
        protected
    }

    /// Whether `p` is Codex, by its record: the same pid, and the same start when one was
    /// recorded.
    fn is_codex(&self, p: &ProcInfo) -> bool {
        self.codex
            .as_ref()
            .is_some_and(|c| c.pid == p.pid && c.start.as_ref().is_none_or(|s| *s == p.start))
    }

    /// Whether `p` is a process recorded here and not yet seen gone: the same pid and start.
    fn is_recorded(&self, p: &ProcInfo) -> bool {
        self.live
            .iter()
            .any(|r| r.pid == p.pid && r.start.as_deref() == Some(p.start.as_str()))
    }

    /// The session sweep: the live processes of Codex's session, whose number is Codex's pid,
    /// while it is known to be Codex's (`follow`); Codex itself among them while it lives.
    /// Nothing once the session is over. A listing that cannot be read sets `escapes_unread`.
    fn sweep_session(&mut self) -> Vec<ProcInfo> {
        self.sweep_session_with(procs::in_session)
    }

    /// The session sweep with a completed listing from `list`; all ownership checks are the
    /// production checks, even when a test supplies a synthetic listing.
    fn sweep_session_with(
        &mut self,
        list: impl FnOnce(i32) -> Option<Vec<ProcInfo>>,
    ) -> Vec<ProcInfo> {
        let Some(sid) = self.codex.as_ref().map(|c| c.pid) else {
            return Vec::new();
        };
        if self.session == Session::Over {
            return Vec::new();
        }
        let listing = list(sid);
        // Only an owned, unreaped Child pins the number. A loaded tracker's earlier
        // liveness lookup is not proof of membership in this completed listing.
        self.follow_session(listing, self.child.is_some(), |p| {
            procs::session_presence(p.pid, &p.start, sid)
        })
    }

    /// Consumes one completed session listing; `current` rechecks an original's session
    /// membership and then identity, when this tracker does not own the unreaped child.
    fn follow_session(
        &mut self,
        listing: Option<Vec<ProcInfo>>,
        identity_pinned: bool,
        current: impl Fn(&ProcInfo) -> Presence,
    ) -> Vec<ProcInfo> {
        let unproved = std::cell::Cell::new(false);
        let (now, sweep) = follow(self.session, identity_pinned, listing.as_deref(), &|p| {
            let original_codex = self
                .codex
                .as_ref()
                .is_some_and(|c| c.pid == p.pid && c.start.as_deref() == Some(p.start.as_str()));
            if !original_codex && !self.is_recorded(p) {
                return false;
            }
            match current(p) {
                Presence::Alive => true,
                Presence::Gone | Presence::Unknown => {
                    unproved.set(true);
                    false
                }
            }
        });
        self.session = now;
        self.session_unproved =
            !sweep && now != Session::Over && (self.session_unproved || unproved.get());
        match listing {
            None => {
                self.escapes_unread = true;
                Vec::new()
            }
            Some(found) if sweep => found,
            Some(found) => {
                // A session we followed may have lost its last original member during
                // enumeration. Neither that nor an unreadable proof confirms a stop.
                self.escapes_unread |=
                    !found.is_empty() && (now == Session::Followed || unproved.get());
                Vec::new()
            }
        }
    }

    /// Adds what the escape finders found, but Codex and what is recorded already (a target
    /// already), through the sweep's refusals (`screen_with`, as `find_tagged`): what they leave
    /// out is `escapes_refused`; protected chains they needed and could not read set
    /// `escapes_unread`.
    fn add_escapes(&mut self, found: Vec<ProcInfo>) {
        let mut candidates: Vec<ProcInfo> = Vec::new();
        for p in found {
            let twice = candidates
                .iter()
                .any(|c| c.pid == p.pid && c.start == p.start);
            if !twice && !self.is_codex(&p) && !self.is_recorded(&p) {
                candidates.push(p);
            }
        }
        self.escapes_refused = Vec::new();
        if candidates.is_empty() {
            return;
        }
        let protected = self.protected();
        let (added, refused, unknown) =
            screen_with(candidates, self.floor.as_deref(), protected.as_deref());
        self.escapes_refused = refused;
        self.escapes_unread |= unknown;
        for p in &added {
            self.add(record_of(p));
        }
    }

    /// The pids the last tag sweep and the last snapshot's escape finders left out, sorted,
    /// each once: `procs.json`'s `tag_refused`.
    fn all_refused(&self) -> Vec<i32> {
        let mut all: Vec<i32> = self
            .refused
            .iter()
            .chain(&self.escapes_refused)
            .copied()
            .collect();
        all.sort_unstable();
        all.dedup();
        all
    }

    /// Whether nothing can be confirmed stopped: the last walk could not read the process
    /// table (`blind`), or the last tag sweep could not read it, or could not read
    /// a protected chain it needed (`unswept`), or the last session sweep could not read it, or
    /// could not prove an original identity in it, or the escape finders a chain they needed
    /// (`escapes_unread`), or a followed session's first empty listing still needs confirmation
    /// (`Session::Emptied`), or an original's failed fresh proof is still pending
    /// (`session_unproved`). A stop that ends with this
    /// true has not stopped anything it can name, but is not done either.
    pub fn unconfirmed(&self) -> bool {
        self.blind
            || self.unswept
            || self.escapes_unread
            || self.session_unproved
            || matches!(self.session, Session::Emptied { followed: true })
    }

    /// Records Codex's live descendants, and with `tagged` every live process carrying the
    /// tag; also, through the sweep's refusals, every live process of Codex's session while it
    /// is known to be Codex's (`follow`), and in the runner every live process below it
    /// (`walking_from`); drops the recorded processes that are gone (never one the table cannot
    /// tell about); writes `procs.json` when it changed. A walk that cannot read the table
    /// leaves the tracker `blind`, a session sweep that cannot read it `escapes_unread`; either
    /// records nothing.
    pub fn snapshot(&mut self, tagged: bool) {
        let codex_alive = self.codex.is_some() && self.codex_alive();
        // Whether a walk of this snapshot could not read the table, when one was made.
        let mut walked = None;
        if let Some(pid) = self.codex.as_ref().map(|c| c.pid) {
            if codex_alive {
                match procs::descendants(pid) {
                    Some(found) => {
                        walked = Some(false);
                        for p in found {
                            self.add(record_of(&p));
                        }
                    }
                    None => walked = Some(true),
                }
            } else if self.blind && self.root.is_none() {
                // Codex is gone, and with it the tree a walk follows; its pid may be another
                // process's now, so nothing found under it is recorded. A table that reads
                // again is all a later look can learn: what the failed walk missed has left
                // the tree, and only the sweeps can find it now.
                walked = Some(procs::descendants(pid).is_none());
            }
        }
        // What may have escaped Codex's tree, found by the two finders below: through the
        // sweep's refusals, as a tagged process is.
        let mut escapes: Vec<ProcInfo> = Vec::new();
        if let Some(root) = self.root {
            match procs::descendants(root) {
                Some(found) => {
                    walked.get_or_insert(false);
                    escapes.extend(found);
                }
                None => walked = Some(true),
            }
        }
        if let Some(blind) = walked {
            self.blind = blind;
        }
        self.escapes_unread = false;
        escapes.extend(self.sweep_session());
        self.add_escapes(escapes);
        if tagged {
            self.find_tagged();
        }
        self.live.retain(StoppedProc::not_gone);
        let mut descendants = self.live.clone();
        descendants.sort_by_key(|p| p.pid);
        let current = ProcsFile {
            descendants,
            tag_unreadable: self.unreadable.clone(),
            tag_refused: self.all_refused(),
        };
        if self.saved.as_ref() != Some(&current) {
            if self.keeps_file {
                // As the Python: a snapshot that cannot be written is not a failure.
                let _ = write_json_atomic(&self.wd.join(PROCS), &current);
            }
            self.saved = Some(current);
        }
    }

    /// Whether Codex is alive (it alone gets SIGINT), and whether anything is not yet known to
    /// be gone: Codex or a recorded process alive or one the table cannot tell about, or a
    /// tracker that cannot confirm a stop (`unconfirmed`). The stop ladder counts everything
    /// stopped only when `any` is false.
    pub fn liveness(&mut self) -> Liveness {
        let codex = self.codex_presence();
        let any = codex != Presence::Gone
            || self.unconfirmed()
            || self.live.iter().any(StoppedProc::not_gone);
        Liveness {
            codex: codex == Presence::Alive,
            any,
        }
    }

    /// What is not yet known to be gone, empty only once everything is: Codex (alive, one the
    /// table cannot tell about, or the root of a tree a `blind` tracker could not walk), then
    /// the recorded processes alive or not to be told.
    pub fn alive(&mut self) -> Vec<StoppedProc> {
        let mut out: Vec<StoppedProc> = Vec::new();
        if self.codex_presence() != Presence::Gone || self.blind {
            out.extend(self.codex.clone());
        }
        out.extend(self.live.iter().filter(|r| r.not_gone()).cloned());
        out
    }

    /// One rung's signal (`_Tracker.signal`): first to each group whose leader is a target
    /// still with its identity, then to each other target, itself, with its identity. Codex
    /// alone for SIGINT; Codex and every recorded process otherwise. A record without a group
    /// is never signalled as a group, only itself.
    pub fn signal(&mut self, sig: Sig) {
        let mut targets: Vec<(StoppedProc, bool)> = Vec::new();
        if self.codex_alive()
            && let Some(codex) = &self.codex
        {
            targets.push((codex.clone(), true));
        }
        if !sig.codex_only() {
            targets.extend(self.live.iter().cloned().map(|r| (r, false)));
        }
        let signal = sig.signal();
        let mut groups: Vec<i32> = Vec::new();
        for (target, is_codex) in &targets {
            if let Some(pgid) = target.pgid
                && target.pid == pgid
                && !groups.contains(&pgid)
                && let Some(id) = self.identity(target, *is_codex)
                && procs::signal_group_if_same(&id, pgid, signal)
            {
                groups.push(pgid);
            }
        }
        for (target, is_codex) in &targets {
            if !target.pgid.is_some_and(|pgid| groups.contains(&pgid))
                && let Some(id) = self.identity(target, *is_codex)
            {
                procs::signal_if_same(&id, signal);
            }
        }
    }

    /// Codex and every process ever recorded, by pid: `result.json`'s `stopped`.
    pub fn stopped(&self) -> Vec<StoppedProc> {
        let mut out: Vec<StoppedProc> = self.codex.iter().chain(&self.seen).cloned().collect();
        out.sort_by_key(|p| p.pid);
        out
    }

    /// The record of a tag sweep that only looks (`owner_state`, and `stop_strays` before it
    /// decides whether anything is left), made under `owner.lock`, whose guard `_owner` is. It
    /// makes `procs.json`'s `tag_refused` what the last sweep refused, an empty list included
    /// (so a list that no longer holds is cleared), and changes no other field:
    /// a look must not turn what it found into signal targets, which a later stop loads from
    /// `descendants`. Only `dispatch` replaces a generation, and only under `owner.lock`, so the
    /// record is one critical section under it, from its re-check through its rename. The
    /// re-check: `runner.json` still names this tracker's tag (which ends in its generation),
    /// and no runner is alive (a live runner makes its own records). A look whose sweep did not
    /// run (`unsupported`) saw nothing to refuse, and records nothing: a list an earlier sweep
    /// recorded stays. A record that cannot be made is not an error, as for a snapshot.
    pub fn record_refusals(&self, _owner: &OwnerLock) {
        let Some(tag) = &self.tag else {
            return;
        };
        if self.unreadable == Unreadable::Unsupported {
            return;
        }
        let runner = read_json_object(&self.wd.join(RUNNER)).ok().flatten();
        let ours = runner.is_some_and(|r| field::<String>(&r, "tag").as_ref() == Some(tag));
        if !ours || !matches!(runner_alive_in(&self.wd), Ok(false)) {
            return;
        }
        #[cfg(test)]
        hold::reached(&self.wd);
        if let Some(procs) = self.with_refusals() {
            let _ = write_json_atomic(&self.wd.join(PROCS), &procs);
        }
    }

    /// Whether a look's record would change `procs.json` as it is now: never when its sweep did
    /// not run. When it would not, a look need not take `owner.lock` at all; when it would,
    /// `record_refusals` decides again, under the lock.
    pub fn has_refusals_to_record(&self) -> bool {
        self.tag.is_some()
            && self.unreadable != Unreadable::Unsupported
            && self.with_refusals().is_some()
    }

    /// `procs.json` as it is now, with `tag_refused` the last sweeps' refusals (`all_refused`:
    /// a look makes only a tag sweep), removed when there are none, when that changes it;
    /// `None` when the file holds them already or cannot be read. A missing file, or one that
    /// is no JSON object, is `{"descendants": []}`: what `load` makes of it.
    fn with_refusals(&self) -> Option<PyMap<Box<RawValue>>> {
        let mut procs = match read_json_object(&self.wd.join(PROCS)).ok()? {
            Some(procs) => procs,
            None => {
                let none = RawValue::from_string("[]".to_string()).ok()?;
                PyMap(vec![(PyStr::from("descendants"), none)])
            }
        };
        let key = PyStr::from(TAG_REFUSED);
        let at = procs.0.iter().position(|(k, _)| *k == key);
        let held = at.map(|at| serde_json::from_str::<Vec<i32>>(procs.0[at].1.get()).ok());
        let refused = self.all_refused();
        let want = (!refused.is_empty()).then_some(&refused);
        if held.as_ref().map(Option::as_ref) == want.map(Some) {
            return None;
        }
        let Some(pids) = want else {
            procs.0.retain(|(k, _)| *k != key);
            return Some(procs);
        };
        // In a snapshot's layout: the array indented as the value of a top-level field.
        let text = crate::wire::to_pretty(pids).ok()?.replace('\n', "\n  ");
        let value = RawValue::from_string(text).ok()?;
        match at {
            Some(at) => procs.0[at].1 = value,
            None => procs.0.push((key, value)),
        }
        Some(procs)
    }
}

/// The second proof of ownership, applied to what a tag sweep found: the processes it adds,
/// and the pids of those it leaves out, sorted. It leaves out a process that started strictly
/// before `floor` (D1: the runner made the tag and gives it only to Codex, so every true
/// carrier started after it; a tie passes, since a fast child can share its runner's 10 ms
/// tick on Linux), and one in `protected` (D2: a parent chain no sweep stops). A start that
/// cannot be ordered against the floor (`procs::started_before` is `None`: either does not
/// parse, or they are of different formats) is not left out by D1, and with no floor D1
/// leaves out nothing: a missing or unusable floor leaves the sweep as it was before D1.
fn screen(
    found: Vec<ProcInfo>,
    floor: Option<&str>,
    protected: &[i32],
) -> (Vec<ProcInfo>, Vec<i32>) {
    let (refused, added): (Vec<ProcInfo>, Vec<ProcInfo>) = found
        .into_iter()
        .partition(|p| before_floor(p, floor) || protected.contains(&p.pid));
    let mut refused: Vec<i32> = refused.iter().map(|p| p.pid).collect();
    refused.sort_unstable();
    (added, refused)
}

/// D1: whether `p` started strictly before `floor` (`screen`).
fn before_floor(p: &ProcInfo, floor: Option<&str>) -> bool {
    floor.is_some_and(|floor| procs::started_before(&p.start, floor) == Some(true))
}

/// `screen`, with the protected chains `None` when they could not be read (`procs::ancestors`,
/// ruling S1-R22): the processes it adds, the pids it leaves out, and whether the chains were
/// needed and unknown. Unknown chains are treated as holding every match: a match D1 does not
/// leave out on its own is left out too (never signalled), and the sweep says it could not
/// decide it, so a stop is not confirmed while it may still be running. What `screen` refuses
/// is still refused. The guard's sweep of a Claude dispatch's processes applies it too
/// (`quiesce::account`).
pub(crate) fn screen_with(
    found: Vec<ProcInfo>,
    floor: Option<&str>,
    protected: Option<&[i32]>,
) -> (Vec<ProcInfo>, Vec<i32>, bool) {
    match protected {
        Some(protected) => {
            let (added, refused) = screen(found, floor, protected);
            (added, refused, false)
        }
        None => {
            let undecided = found.iter().any(|p| !before_floor(p, floor));
            let everyone: Vec<i32> = found.iter().map(|p| p.pid).collect();
            let (added, refused) = screen(found, floor, &everyone);
            (added, refused, undecided)
        }
    }
}

/// What a tracker knows of Codex's session. Codex leads a session of its own, numbered with
/// its pid, which the system gives no other process or session while any process (a zombie
/// included) is in Codex's; once none is, the number can be another session's. So the session
/// is swept only while it is known to be Codex's (`follow`). This state remembers which
/// empty listings still need confirmation; it never authorizes a later nonempty listing
/// on its own. That needs an owned unreaped child or an original identity in that listing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Session {
    /// Not known to be Codex's: a tracker that has not seen Codex alive, nor a process it
    /// recorded in the session.
    Unknown,
    /// Previously proved: Codex was our own unreaped child at a look of this tracker, or the
    /// session held a process this tracker recorded, and no two listings of it in a row since
    /// held no live process.
    Followed,
    /// The last listing held no live process, the session being Codex's before it
    /// (`followed`) or not known to be. A listing is not read in one instant, so its last live
    /// process may have started a child and exited while it was read: one more empty listing
    /// in a row makes it over; one that holds a process goes on as before (ruling S1-R32).
    Emptied { followed: bool },
    /// Two listings in a row held no live process: the session can never have one again (a
    /// process enters a session only by being started in it), and its number may be
    /// another's. Never swept again.
    Over,
}

/// What a snapshot makes of Codex's session, from what was known of it (`was`), whether its
/// identity is pinned by our unreaped child, and its live processes (`listing`, `None` when
/// the table could not be read): the session as now known, and whether it is safe to sweep.
///
/// - Over stays over, and nothing is swept.
/// - No listing: nothing is swept; a pinned identity makes it Codex's. It breaks a run of empty
///   listings: the next empty one is the first again.
/// - A listing with no live process: emptied, nothing swept; over when the one before was
///   empty too.
/// - Pinned identity: Codex's (its own number, held until reaped).
/// - Otherwise: swept only when this listing holds an original process this tracker
///   recorded (`recorded`, by pid and start, rechecked after the listing). A process is in a
///   session only if it was started in it, by a process of it, or made it: every process of a
///   session descends from the one that made it, and a session holding a recorded process (one
///   of the dispatch's) is Codex's, or one a process of the dispatch made. Otherwise it stays
///   unproven, and nothing is swept: its number may be another session's now. Prior knowledge
///   remains only to keep a failed proof from confirming a previously followed session.
fn follow(
    was: Session,
    identity_pinned: bool,
    listing: Option<&[ProcInfo]>,
    recorded: &dyn Fn(&ProcInfo) -> bool,
) -> (Session, bool) {
    let (known, emptied) = match was {
        Session::Over => return (Session::Over, false),
        Session::Emptied { followed: true } => (Session::Followed, true),
        Session::Emptied { followed: false } => (Session::Unknown, true),
        known => (known, false),
    };
    let known = if identity_pinned {
        Session::Followed
    } else {
        known
    };
    let Some(listing) = listing else {
        return (known, false);
    };
    if listing.is_empty() {
        let now = if emptied {
            Session::Over
        } else {
            Session::Emptied {
                followed: known == Session::Followed,
            }
        };
        return (now, false);
    }
    if identity_pinned || listing.iter().any(recorded) {
        (Session::Followed, true)
    } else {
        (known, false)
    }
}

/// D1's floor for a dispatch whose runner is gone: `runner.json`'s `runner.start`, when
/// it is a start time; else `spawn.json`'s `start`, when it is one and `spawn.json` names the
/// pid of `runner.json`'s `runner` (a `spawn.json` of a later runner would give a floor too
/// late, and leave real strays running); else none. A `spawn.json` that cannot be read gives
/// none: a missing floor only ever leaves the sweep as it was, never an error.
fn floor_of(wd: &Path, runner: &PyMap<Box<RawValue>>) -> Option<String> {
    let is_start = |start: &String| procs::started_before(start, start).is_some();
    let record = field::<PyMap<Box<RawValue>>>(runner, "runner")?;
    if let Some(start) = field::<String>(&record, "start").filter(is_start) {
        return Some(start);
    }
    let pid = field::<i32>(&record, "pid")?;
    let spawn = read_json_object(&wd.join(SPAWN)).ok().flatten()?;
    if field::<i32>(&spawn, "pid") != Some(pid) {
        return None;
    }
    field::<String>(&spawn, "start").filter(is_start)
}

/// Who asked for the cancel of the dispatch in `wd`: the `cancel` file's `by_pid`, when it is
/// an integer above 0 and not this process (whose chain every sweep leaves out already).
/// `None` when there is no `cancel` file, or it cannot be read, or is no JSON object, or its
/// `by_pid` is anything else: no requester, and the sweep is as it would be without one. The
/// pid is not checked: one that is not alive has no chain, and no sweep finds it. It comes
/// with no start time, so a reused pid can name another process, whose chain is then left
/// out instead; that only ever leaves a stray running.
fn requester(wd: &Path) -> Option<i32> {
    let cancel = read_json_object(&wd.join(CANCEL)).ok().flatten()?;
    let pid = field::<i32>(&cancel, "by_pid")?;
    (pid > 0 && pid != getpid().as_raw_pid()).then_some(pid)
}

/// A test's hold on a worker folder: a look's record (`record_refusals`, just after its
/// re-check) or a cancel (`cancel_locked`, once it has seen the runner gone and before it
/// looks for a result again) on the folder a hold names stops there, says so on `reached`, and
/// waits until `release` sends (or is dropped). Each hold is taken once, by the first of them
/// to reach it.
#[cfg(test)]
pub(crate) mod hold {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::sync::mpsc::{Receiver, Sender, channel};

    /// A hold, as the record sees it.
    struct Held {
        wd: PathBuf,
        reached: Sender<()>,
        release: Receiver<()>,
    }

    static HELD: Mutex<Vec<Held>> = Mutex::new(Vec::new());

    pub(crate) struct Hold {
        pub(crate) reached: Receiver<()>,
        pub(crate) release: Sender<()>,
    }

    /// Holds the next record on `wd`.
    pub(crate) fn hold(wd: &Path) -> Hold {
        let (reached_tx, reached) = channel();
        let (release, release_rx) = channel();
        HELD.lock().unwrap().push(Held {
            wd: wd.to_path_buf(),
            reached: reached_tx,
            release: release_rx,
        });
        Hold { reached, release }
    }

    /// Where a record or a cancel on `wd` stops while a hold names it.
    pub(crate) fn reached(wd: &Path) {
        let held = {
            let mut held = HELD.lock().unwrap();
            let at = held.iter().position(|h| h.wd == wd);
            at.map(|at| held.remove(at))
        };
        if let Some(held) = held {
            let _ = held.reached.send(());
            let _ = held.release.recv();
        }
    }
}

fn record_of(p: &ProcInfo) -> StoppedProc {
    StoppedProc {
        pid: p.pid,
        pgid: Some(p.pgid),
        start: Some(p.start.clone()),
    }
}

// --------------------------------------------------------------------------
// Carrying out the actions

/// A state machine whose process actions the tracker carries out: the runner, or a cancel's
/// ladder.
pub(crate) trait Machine {
    fn step(&mut self, ev: Event, now: Instant) -> Vec<Action>;
}

impl Machine for Runner {
    fn step(&mut self, ev: Event, now: Instant) -> Vec<Action> {
        Runner::step(self, ev, now)
    }
}

impl Machine for Ladder {
    fn step(&mut self, ev: Event, now: Instant) -> Vec<Action> {
        Ladder::step(self, &ev, now)
    }
}

/// Carries out `actions` in order, and every action they lead to. The tracker's own here
/// (snapshots, checks and signals): each request is answered at once, under its own token,
/// and Codex's exit is fed first when that is where it is first seen. Every other action goes
/// to `other`, whose error ends it.
pub(crate) fn carry_out(
    tracker: &mut Tracker,
    machine: &mut dyn Machine,
    actions: Vec<Action>,
    other: &mut dyn FnMut(Action) -> Result<()>,
) -> Result<()> {
    let mut todo: VecDeque<Action> = actions.into();
    while let Some(action) = todo.pop_front() {
        let ask = match action {
            Action::Snapshot { tagged, ask } => {
                tracker.snapshot(tagged);
                ask
            }
            Action::CheckAlive(ask) => Some(ask),
            Action::SignalGroups(sig) => {
                tracker.signal(sig);
                None
            }
            action => {
                other(action)?;
                None
            }
        };
        let Some(ask) = ask else {
            continue;
        };
        let procs = tracker.liveness();
        if let Some(status) = tracker.newly_exited() {
            todo.extend(machine.step(Event::Exited(status), Instant::now()));
        }
        todo.extend(machine.step(Event::Procs(ask, procs), Instant::now()));
    }
    Ok(())
}

/// The stop ladder, run to its end (`_Tracker.stop`): what is still alive, empty once
/// everything is confirmed gone. With a deadline it gives up there; without one it sends
/// SIGKILL again until everything is gone. A tracker that is `unconfirmed` when the deadline
/// passes may have nothing to name: the list is then empty though nothing was confirmed, so a
/// caller asks `unconfirmed` too.
pub fn stop(tracker: &mut Tracker, deadline: Option<Instant>) -> Vec<StoppedProc> {
    let mut ladder = Ladder::new(deadline);
    let mut next = ladder.start(Instant::now());
    loop {
        // A ladder asks only for snapshots, checks and signals: nothing else to carry out,
        // so nothing can fail.
        let _ = carry_out(tracker, &mut ladder, next, &mut |_| Ok(()));
        match ladder.done() {
            Some(true) => return Vec::new(),
            Some(false) => return tracker.alive(),
            None => {}
        }
        thread::sleep(ladder.next_wakeup(Instant::now()));
        next = ladder.step(&Event::Tick, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use rustix::process::Signal;

    use super::*;
    use crate::sys::detach_session;

    /// A tracker whose Codex is killed and reaped when the test ends, pass or fail, as the
    /// Python's `addCleanup(p.kill, p.wait)`.
    struct Reaped(Tracker);

    impl Drop for Reaped {
        fn drop(&mut self) {
            if let Some(child) = &mut self.0.child {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    /// A process this test recorded by identity: killed when the test ends if it is still
    /// that process.
    struct Stray(ProcId);

    impl Drop for Stray {
        fn drop(&mut self) {
            procs::signal_if_same(&self.0, Signal::KILL);
        }
    }

    /// `sleep 30` in a new session.
    fn sleeper(tag: Option<&str>) -> Child {
        let mut cmd = Command::new("sleep");
        cmd.arg("30").stdin(Stdio::null());
        if let Some(tag) = tag {
            cmd.env(TAG_VAR, tag);
        }
        detach_session(&mut cmd);
        cmd.spawn().unwrap()
    }

    fn pid_of(child: &Child) -> i32 {
        i32::try_from(child.id()).unwrap()
    }

    #[test]
    fn observing_an_owned_exit_keeps_its_pid_until_cleanup_reaps_it() {
        for killed in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let child = if killed {
                sleeper(None)
            } else {
                Command::new("sh").args(["-c", "exit 37"]).spawn().unwrap()
            };
            let pid = Pid::from_child(&child);
            let mut tracker = Reaped(Tracker::new(tmp.path(), None, Some(child), None));
            if killed {
                assert_eq!(tracker.0.exited(), None);
                tracker.0.child.as_mut().unwrap().kill().unwrap();
            }
            // Wait only for this test's child, without taking its exit from the tracker.
            waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
            )
            .unwrap();
            let status = tracker.0.newly_exited().unwrap();
            assert_eq!(status.code(), (!killed).then_some(37));
            assert_eq!(status.signal(), killed.then_some(Signal::KILL.as_raw()));
            assert_eq!(tracker.0.exited(), Some(status));
            assert_eq!(tracker.0.newly_exited(), None);
            assert!(!tracker.0.codex_alive());
            assert!(
                waitid(
                    WaitId::Pid(pid),
                    WaitIdOptions::EXITED | WaitIdOptions::NOWAIT
                )
                .is_ok_and(|status| status.is_some()),
                "observing the exit reaped the child and released its pid"
            );
            assert_eq!(tracker.0.wait(), Some(status));
            assert!(matches!(
                waitid(
                    WaitId::Pid(pid),
                    WaitIdOptions::EXITED | WaitIdOptions::NOHANG
                ),
                Err(rustix::io::Errno::CHILD)
            ));
            assert_eq!(tracker.0.wait(), Some(status));
            assert_eq!(tracker.0.exited(), Some(status));
            assert_eq!(tracker.0.newly_exited(), None);
        }
    }

    /// Waits for this test's owned child to exit without releasing its identity before stop.
    fn observe_exit(tracker: &mut Tracker) {
        let pid = Pid::from_child(tracker.child.as_ref().unwrap());
        waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        )
        .unwrap();
        assert!(tracker.exited().is_some());
    }

    // CATALOG: test_dispatch::FixRoundTests::test_unknown_codex_start_time_still_enforced
    #[test]
    fn unknown_codex_start_time_still_enforced() {
        let tmp = tempfile::tempdir().unwrap();
        let child = sleeper(None);
        let pid = pid_of(&child);
        let record = StoppedProc {
            pid,
            pgid: Some(pid),
            start: None,
        };
        let mut tracker = Reaped(Tracker::new(tmp.path(), Some(record), Some(child), None));
        assert!(tracker.0.codex_alive());
        let left = stop(
            &mut tracker.0,
            Some(Instant::now() + Duration::from_secs(15)),
        );
        assert_eq!(left, []);
        assert!(tracker.0.exited().is_some());
    }

    /// Codex as our own child (`sleep 30`), snapshotted, then gone; and what a stop with a
    /// short deadline leaves: the pids, and Codex's.
    #[cfg(feature = "testing")]
    fn walk_then_stop() -> (Vec<i32>, i32) {
        let tmp = tempfile::tempdir().unwrap();
        let child = sleeper(None);
        let pid = pid_of(&child);
        let record = StoppedProc {
            pid,
            pgid: Some(pid),
            start: None,
        };
        let mut tracker = Reaped(Tracker::new(tmp.path(), Some(record), Some(child), None));
        tracker.0.snapshot(false);
        // Codex exits: our own unreaped child, which needs no process table.
        if let Some(child) = &mut tracker.0.child {
            child.kill().unwrap();
        }
        observe_exit(&mut tracker.0);
        let left = stop(
            &mut tracker.0,
            Some(Instant::now() + Duration::from_millis(300)),
        );
        (left.iter().map(|p| p.pid).collect(), pid)
    }

    /// Set in `blind_walk_child`'s process only: `walk` or `sweep`; unset in an ordinary run.
    #[cfg(feature = "testing")]
    const BLIND_WALK: &str = "LEADHAND_TRACKER_TEST_BLIND_WALK";

    /// Not a test of its own: the child `a_walk_that_cannot_read_the_table_is_never_stopped`
    /// and `a_sweep_that_cannot_read_the_table_is_never_stopped` start (this test binary,
    /// running this test alone), with the process table unreadable. With `walk` it prints
    /// `walk_then_stop`'s answer; with `sweep`, what a stop with a short deadline leaves of a
    /// tracker with a dispatch tag and nothing recorded, and whether it is unconfirmed. Does
    /// nothing in an ordinary run.
    #[cfg(feature = "testing")]
    #[test]
    fn blind_walk_child() {
        match std::env::var(BLIND_WALK).as_deref() {
            Ok("walk") => {
                let (left, codex) = walk_then_stop();
                println!("\nleft {left:?} codex {codex}");
            }
            Ok("sweep") => {
                let tmp = tempfile::tempdir().unwrap();
                let tag = format!("tracker-blind-{}:d1:1", std::process::id());
                let mut tracker = Tracker::new(tmp.path(), None, None, Some(tag));
                let left = stop(
                    &mut tracker,
                    Some(Instant::now() + Duration::from_millis(300)),
                );
                let left: Vec<i32> = left.iter().map(|p| p.pid).collect();
                println!("\nleft {left:?} unconfirmed {}", tracker.unconfirmed());
            }
            Ok("session") => {
                let (left, unconfirmed) = exited_codex_then_stop();
                println!("\nleft {left:?} unconfirmed {unconfirmed}");
            }
            _ => {}
        }
    }

    /// Codex as our own child, in a session of its own (this test binary, ending at once:
    /// its stdin is empty), reaped; no tag, and nothing else recorded. What a stop with a
    /// short deadline leaves, and whether it is unconfirmed.
    #[cfg(feature = "testing")]
    fn exited_codex_then_stop() -> (Vec<i32>, bool) {
        let tmp = tempfile::tempdir().unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["procs::tests::waiting_child", "--exact", "--test-threads=1"])
            .env(procs::tests::WAITING, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        detach_session(&mut cmd);
        let child = cmd.spawn().unwrap();
        let pid = pid_of(&child);
        let record = StoppedProc {
            pid,
            pgid: Some(pid),
            start: procs::identify(pid).map(|id| id.start),
        };
        let mut tracker = Reaped(Tracker::new(tmp.path(), Some(record), Some(child), None));
        observe_exit(&mut tracker.0);
        let left = stop(
            &mut tracker.0,
            Some(Instant::now() + Duration::from_millis(300)),
        );
        let left: Vec<i32> = left.iter().map(|p| p.pid).collect();
        (left, tracker.0.unconfirmed())
    }

    #[cfg(feature = "testing")]
    #[test]
    fn a_session_sweep_that_cannot_read_the_table_is_never_stopped() {
        // The control: with the table readable, Codex gone and its session empty, nothing
        // recorded and no tag, the stop is confirmed.
        assert_eq!(exited_codex_then_stop(), (vec![], false));
        // A session sweep that cannot read the table (the testing build's
        // LEADHAND_TEST_PROC_TABLE=unreadable) does not know what is left in Codex's session:
        // nothing is confirmed stopped, though no process can be named.
        assert_eq!(blind_child("session"), "[] unconfirmed true");
    }

    /// `blind_walk_child`'s line for `what`, run with the process table unreadable (the
    /// testing build's LEADHAND_TEST_PROC_TABLE=unreadable): what follows `left `.
    #[cfg(feature = "testing")]
    fn blind_child(what: &str) -> String {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "dispatch::tracker::tests::blind_walk_child",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(BLIND_WALK, what)
            .env("LEADHAND_TESTING", "1")
            .env("LEADHAND_TEST_PROC_TABLE", "unreadable")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .find_map(|l| l.strip_prefix("left "))
            .unwrap_or_else(|| panic!("no answer: {text}{}", String::from_utf8_lossy(&out.stderr)))
            .to_string()
    }

    #[cfg(feature = "testing")]
    #[test]
    fn a_sweep_that_cannot_read_the_table_is_never_stopped() {
        // The control: with the table readable, a tracker with a tag and nothing recorded,
        // and nothing carrying the tag, is stopped at once.
        let tmp = tempfile::tempdir().unwrap();
        let tag = format!("tracker-control-{}:d1:1", std::process::id());
        let mut tracker = Tracker::new(tmp.path(), None, None, Some(tag));
        let deadline = Instant::now() + Duration::from_secs(10);
        assert_eq!(stop(&mut tracker, Some(deadline)), []);
        assert!(!tracker.unconfirmed());
        // A sweep that cannot read the table (the testing build's
        // LEADHAND_TEST_PROC_TABLE=unreadable) does not know what carries the tag: nothing is
        // confirmed stopped, though no process can be named.
        assert_eq!(blind_child("sweep"), "[] unconfirmed true");
    }

    #[test]
    fn a_blind_tracker_whose_codex_is_gone_is_stopped_once_the_table_reads_again() {
        // A walk of Codex's tree could not read the table (`blind`), then Codex exited and was
        // reaped. With the table readable now, a later snapshot reads it and clears `blind`:
        // the stop is confirmed, nothing of what the failed walk missed being findable by a walk
        // any more.
        let tmp = tempfile::tempdir().unwrap();
        let mut child = sleeper(None);
        let pid = pid_of(&child);
        child.kill().unwrap();
        child.wait().unwrap();
        let record = StoppedProc {
            pid,
            pgid: Some(pid),
            start: Some("gone".into()),
        };
        let mut tracker = Tracker::new(tmp.path(), Some(record), None, None);
        tracker.blind = true;
        assert!(tracker.unconfirmed() && tracker.liveness().any, "the scene");
        tracker.snapshot(false);
        assert!(!tracker.unconfirmed());
        let deadline = Instant::now() + Duration::from_secs(10);
        assert_eq!(stop(&mut tracker, Some(deadline)), []);
    }

    #[cfg(feature = "testing")]
    #[test]
    fn a_walk_that_cannot_read_the_table_is_never_stopped() {
        // The control: with the table readable, Codex gone and nothing else recorded, the stop
        // is confirmed.
        assert_eq!(walk_then_stop().0, Vec::<i32>::new());
        // A snapshot whose walk of Codex's tree cannot read the table (the testing build's
        // LEADHAND_TEST_PROC_TABLE=unreadable) does not know what Codex started: nothing
        // counts as stopped, and the stop names Codex.
        let line = blind_child("walk");
        let (left, codex) = line.split_once(" codex ").unwrap();
        assert_eq!(left, format!("[{codex}]"), "{line}");
    }

    /// Set in `tool_parent_child`'s process only; unset in an ordinary run.
    const TOOL_PARENT: &str = "LEADHAND_TRACKER_TEST_TOOL_PARENT";

    /// Not a test of its own: the stand-in Codex `ladder_stops_a_tool_child_codex_left_in_its_
    /// own_group` starts (this test binary, running this test alone). It starts `sleep 30` in a
    /// process group of its own, prints its pid, and waits for its stdin to close. Does nothing
    /// in an ordinary run.
    // The tool is left behind on purpose, never waited for, as Codex leaves it.
    #[allow(clippy::zombie_processes)]
    #[test]
    fn tool_parent_child() {
        if std::env::var_os(TOOL_PARENT).is_none() {
            return;
        }
        let tool = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        // On a line of its own: libtest has printed `test <name> ... ` without a newline.
        println!("\ntool {}", tool.id());
        let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new());
    }

    #[test]
    fn ladder_stops_a_tool_child_codex_left_in_its_own_group() {
        // Codex starts a tool command in a process group of its own and leaves it behind at
        // SIGINT: the snapshot recorded it, so SIGTERM to its group stops it.
        let tmp = tempfile::tempdir().unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "dispatch::tracker::tests::tool_parent_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(TOOL_PARENT, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        detach_session(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let _stdin = child.stdin.take();
        let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            if std::io::BufRead::read_line(&mut stdout, &mut line).unwrap() == 0
                || line.starts_with("tool ")
            {
                break;
            }
        }
        let pid = pid_of(&child);
        let tool: i32 = line.trim().trim_start_matches("tool ").parse().unwrap();
        let _stray = procs::identify(tool).map(Stray);
        let start = procs::identify(pid).map(|id| id.start);
        let record = StoppedProc {
            pid,
            pgid: Some(pid),
            start,
        };
        let mut tracker = Reaped(Tracker::new(tmp.path(), Some(record), Some(child), None));
        tracker.0.snapshot(false);
        let procs_json = fs::read_to_string(tmp.path().join("procs.json")).unwrap();
        assert!(
            procs_json.contains(&format!("\"pid\": {tool}")),
            "{procs_json}"
        );
        let started = Instant::now();
        assert_eq!(stop(&mut tracker.0, None), []);
        assert!(started.elapsed() < Duration::from_secs(12));
        assert_eq!(procs::identify(tool), None);
        let stopped: Vec<i32> = tracker.0.stopped().iter().map(|p| p.pid).collect();
        assert!(
            stopped.contains(&pid) && stopped.contains(&tool),
            "{stopped:?}"
        );
    }

    #[test]
    fn tagged_process_outside_codexs_tree_is_stopped_after_codex_exits() {
        // A process carrying the dispatch tag that is no descendant of Codex (here the test's
        // own child, in a session of its own): the tag sweep after Codex's exit finds it, and
        // it gets SIGTERM, Codex being gone already.
        static TAGS: AtomicU64 = AtomicU64::new(0);
        let n = TAGS.fetch_add(1, Ordering::Relaxed);
        let tag = format!("tracker-stray-{}-{n}:d1:1", std::process::id());
        let tmp = tempfile::tempdir().unwrap();
        let mut codex = Command::new("true");
        detach_session(&mut codex);
        let mut codex = codex.spawn().unwrap();
        let codex_pid = pid_of(&codex);
        let record = StoppedProc {
            pid: codex_pid,
            pgid: Some(codex_pid),
            start: procs::identify(codex_pid).map(|id| id.start),
        };
        let mut stray = sleeper(Some(&tag));
        let stray_pid = pid_of(&stray);
        let _guard = procs::identify(stray_pid).map(Stray);
        // Codex is gone first.
        let status = codex.wait().unwrap();
        let mut tracker = Tracker::new(tmp.path(), Some(record), None, Some(tag.clone()));
        assert!(status.success() && !tracker.codex_alive());
        // Its exit leaves nothing in its tree to snapshot: only the sweep can find the stray.
        tracker.snapshot(false);
        assert!(tracker.alive().is_empty());
        assert_eq!(stop(&mut tracker, None), []);
        assert_eq!(stray.wait().unwrap().signal(), Some(Signal::TERM.as_raw()));
        let stopped: Vec<i32> = tracker.stopped().iter().map(|p| p.pid).collect();
        assert!(stopped.contains(&stray_pid), "{stopped:?}");
        let procs_json = fs::read_to_string(tmp.path().join("procs.json")).unwrap();
        assert!(procs_json.contains("\"descendants\": []"), "{procs_json}");
    }

    #[test]
    fn a_tracker_of_recorded_processes_stops_them_and_keeps_no_file() {
        // Processes recorded elsewhere (here the test's own children, each in a session of its
        // own), with no Codex and no dispatch folder: the ladder stops each once, and no
        // `procs.json` is written anywhere.
        let record = |child: &Child| {
            let pid = pid_of(child);
            StoppedProc {
                pid,
                pgid: Some(pid),
                start: procs::identify(pid).map(|id| id.start),
            }
        };
        let mut first = sleeper(None);
        let mut second = sleeper(None);
        let (a, b) = (record(&first), record(&second));
        let _guards = [a.id().map(Stray), b.id().map(Stray)];
        let mut tracker = Tracker::of_recorded(vec![a.clone(), b.clone(), a.clone()]);
        let mut want = vec![a.clone(), b.clone()];
        want.sort_by_key(|p| p.pid);
        assert_eq!(tracker.stopped(), want);
        assert!(!tracker.codex_alive());
        let deadline = Instant::now() + Duration::from_secs(20);
        assert_eq!(stop(&mut tracker, Some(deadline)), []);
        assert!(!tracker.unconfirmed());
        for child in [&mut first, &mut second] {
            assert_eq!(child.wait().unwrap().signal(), Some(Signal::TERM.as_raw()));
        }
        assert_eq!(tracker.stopped(), want);
        // The folder a tracker with none would have written to is the working directory.
        assert!(!Path::new(PROCS).exists());
        // Nothing recorded: nothing to stop.
        let mut empty = Tracker::of_recorded(Vec::new());
        assert_eq!(stop(&mut empty, Some(deadline)), []);
        assert_eq!(empty.stopped(), []);
        assert!(!Path::new(PROCS).exists());
    }

    #[test]
    fn procs_json_lists_what_the_tag_sweep_could_not_read() {
        // `procs.json` names what the last tag sweep could not read (pids, or "unsupported"
        // where no process table could be read), and has no such key when it read everything.
        // The sweep's result is set here: no test can make an unreadable process portably.
        let tmp = tempfile::tempdir().unwrap();
        let mut tracker = Tracker::new(tmp.path(), None, None, None);
        for (unreadable, want) in [
            (
                Unreadable::Pids(vec![4242]),
                Some(serde_json::json!([4242])),
            ),
            (
                Unreadable::Unsupported,
                Some(serde_json::json!("unsupported")),
            ),
            (Unreadable::Pids(Vec::new()), None),
        ] {
            tracker.unreadable = unreadable;
            tracker.snapshot(false);
            let text = fs::read_to_string(tmp.path().join("procs.json")).unwrap();
            let procs_json: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(procs_json.get("tag_unreadable"), want.as_ref(), "{text}");
        }
    }

    #[test]
    fn a_look_whose_sweep_could_not_run_leaves_the_recorded_refusals() {
        // A look whose tag sweep did not run ("unsupported": the process table could not be
        // read, or the environment reader failed its self-check) records nothing, so the
        // `tag_refused` an earlier sweep recorded stays as the file holds it. The sweep's result
        // is set here, as `find_tagged` leaves it: no test can make that failure portably. No
        // sweep runs, so no process is looked for under the tag.
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        let tag = "tracker-look-unsupported:d1:1";
        let runner = format!(
            "{{\"runner\": {{\"pid\": 1, \"pgid\": 1, \"start\": \"gone\"}}, \"codex\": null, \
             \"tag\": \"{tag}\"}}"
        );
        fs::write(wd.join(RUNNER), runner).unwrap();
        let before = "{\n  \"descendants\": [],\n  \"tag_refused\": [\n    4242\n  ]\n}";
        fs::write(wd.join(PROCS), before).unwrap();
        let owner = super::super::own::owner_lock(wd, None).unwrap();
        let mut tracker = Tracker::new(wd, None, None, Some(tag.to_string()));
        tracker.unreadable = Unreadable::Unsupported;
        tracker.refused = Vec::new();
        tracker.record_refusals(&owner);
        assert_eq!(fs::read_to_string(wd.join(PROCS)).unwrap(), before);
        assert!(!tracker.has_refusals_to_record());
        // The control: the same look with its sweep run, refusing nothing, clears the list.
        tracker.unreadable = Unreadable::Pids(Vec::new());
        assert!(tracker.has_refusals_to_record());
        tracker.record_refusals(&owner);
        let text = fs::read_to_string(wd.join(PROCS)).unwrap();
        let procs_json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(procs_json.get("tag_refused"), None, "{text}");
        assert_eq!(procs_json.get("descendants"), Some(&serde_json::json!([])));
    }

    #[test]
    fn procs_json_lists_what_the_tag_sweep_refused() {
        // `procs.json` names what the last tag sweep matched and left out (D1, D2), as sorted
        // pids, and has no such key when it left nothing out. The sweep's result is set here,
        // as the sweep leaves it (`screen` sorts it).
        let tmp = tempfile::tempdir().unwrap();
        let mut tracker = Tracker::new(tmp.path(), None, None, None);
        for (refused, want) in [
            (vec![4242, 4243], Some(serde_json::json!([4242, 4243]))),
            (Vec::new(), None),
        ] {
            tracker.refused = refused;
            tracker.snapshot(false);
            let text = fs::read_to_string(tmp.path().join("procs.json")).unwrap();
            let procs_json: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(procs_json.get("tag_refused"), want.as_ref(), "{text}");
            assert_eq!(procs_json.get("descendants"), Some(&serde_json::json!([])));
        }
    }

    #[test]
    fn a_sweep_whose_protected_chains_cannot_be_read_adds_nothing_they_would_clear() {
        // Pid 30 started before the floor (D1 leaves it out on its own); 50 after it, so only
        // the chains could clear it.
        let sweep = [
            found(30, "1700000000.000001"),
            found(50, "1700000000.000009"),
        ];
        let floor = Some("1700000000.000003");
        let pids = |procs: &[ProcInfo]| procs.iter().map(|p| p.pid).collect::<Vec<i32>>();
        // The control: chains that read, and nothing in them.
        let (added, refused, unknown) = screen_with(sweep.to_vec(), floor, Some(&[]));
        assert_eq!(
            (pids(&added), refused, unknown),
            (vec![50], vec![30], false)
        );
        // Chains that cannot be read: nothing is added that they would have had to clear, and
        // the sweep says it needed them.
        let (added, refused, unknown) = screen_with(sweep.to_vec(), floor, None);
        assert_eq!(
            (pids(&added), refused, unknown),
            (vec![], vec![30, 50], true)
        );
        // When D1 leaves out everything found, or nothing is found, the chains are not needed.
        let (added, refused, unknown) = screen_with(sweep[..1].to_vec(), floor, None);
        assert_eq!((pids(&added), refused, unknown), (vec![], vec![30], false));
        let (added, refused, unknown) = screen_with(Vec::new(), floor, None);
        assert_eq!((pids(&added), refused, unknown), (vec![], vec![], false));
        // With no floor, every match needs the chains.
        let (added, refused, unknown) = screen_with(sweep.to_vec(), None, None);
        assert_eq!(
            (pids(&added), refused, unknown),
            (vec![], vec![30, 50], true)
        );
    }

    /// A process-table entry for `screen`: only its pid and start time matter there.
    fn found(pid: i32, start: &str) -> ProcInfo {
        ProcInfo {
            pid,
            ppid: 1,
            pgid: pid,
            start: start.to_string(),
            zombie: false,
            uid: 0,
        }
    }

    #[test]
    fn a_sweep_leaves_out_what_started_before_the_floor_or_is_protected() {
        let sweep = [
            found(30, "1700000000.000001"),
            found(10, "1700000000.000002"),
            // A tie with the floor, a later start, one that does not parse, another format.
            found(20, "1700000000.000003"),
            found(50, "1700000000.000009"),
            found(40, "gone"),
            found(60, "ticks:1"),
        ];
        let floor = Some("1700000000.000003");
        let pids = |procs: &[ProcInfo]| procs.iter().map(|p| p.pid).collect::<Vec<i32>>();
        // D1: only a start strictly before the floor is left out; the pids sorted.
        let (added, refused) = screen(sweep.to_vec(), floor, &[]);
        assert_eq!(
            (pids(&added), refused),
            (vec![20, 50, 40, 60], vec![10, 30])
        );
        // D2: a protected pid is left out whatever its start, with or without a floor.
        let (added, refused) = screen(sweep.to_vec(), floor, &[60, 1, 50]);
        assert_eq!(
            (pids(&added), refused),
            (vec![20, 40], vec![10, 30, 50, 60])
        );
        let (added, refused) = screen(sweep.to_vec(), None, &[40]);
        assert_eq!(
            (pids(&added), refused),
            (vec![30, 10, 20, 50, 60], vec![40])
        );
        // No floor, or one no start can be ordered against, and nothing protected: everything
        // is added, as before the guards; never "sweep nothing".
        for floor in [None, Some("gone"), Some("ticks:x")] {
            let (added, refused) = screen(sweep.to_vec(), floor, &[]);
            assert_eq!((pids(&added), refused), (pids(&sweep), vec![]), "{floor:?}");
        }
    }

    /// The pid of a process this test started and reaped: no process now, unless reused since.
    fn gone_pid() -> i32 {
        let mut child = Command::new("true").stdin(Stdio::null()).spawn().unwrap();
        child.wait().unwrap();
        pid_of(&child)
    }

    #[test]
    fn a_requester_is_a_pid_above_0_that_is_not_this_process() {
        // The cancel file's `by_pid` is the requester only when it is an integer above 0 and
        // not this process. No file, a file that cannot be read or is no JSON object, or any
        // other `by_pid`, is no requester, and never a panic. A pid that is not alive is still
        // the requester: it has no chain, and no sweep finds it.
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        let cancel = wd.join(CANCEL);
        assert_eq!(requester(wd), None, "no cancel file");
        let me = std::process::id();
        let gone = gone_pid();
        for (text, want) in [
            ("{\"token\": \"t\"}".to_string(), None),
            ("{\"by_pid\": \"x\"}".into(), None),
            ("{\"by_pid\": 0}".into(), None),
            ("{\"by_pid\": -4}".into(), None),
            (format!("{{\"by_pid\": {me}}}"), None),
            ("{\"by_pid\": null}".into(), None),
            ("{\"by_pid\": true}".into(), None),
            ("{\"by_pid\": 7.5}".into(), None),
            ("{\"by_pid\": 4294967297}".into(), None),
            ("{\"by_pid\": [7]}".into(), None),
            ("[{\"by_pid\": 7}]".into(), None),
            ("7".into(), None),
            ("\"by_pid\"".into(), None),
            ("{\"by_pid\": 7".into(), None),
            (String::new(), None),
            ("{\"by_pid\": 1}".into(), Some(1)),
            (format!("{{\"by_pid\": {gone}}}"), Some(gone)),
        ] {
            fs::write(&cancel, &text).unwrap();
            assert_eq!(requester(wd), want, "{text:?}");
        }
        fs::write(&cancel, b"{\"by_pid\": 7, \"token\": \"\xff\"}").unwrap();
        assert_eq!(requester(wd), None, "not UTF-8");
        fs::remove_file(&cancel).unwrap();
        fs::create_dir(&cancel).unwrap();
        assert_eq!(requester(wd), None, "a folder where the file would be");
        assert_eq!(procs::ancestors(gone), Some(vec![]), "a gone pid's chain");
    }

    /// A process whose environment a sweep reads, carrying `tag`: this test binary as
    /// `procs::tests::waiting_child` (the macOS process table shows its environment, unlike a
    /// platform binary's), in a session of its own, waiting for its stdin to close. Returned
    /// once it has printed: it runs then, past its `exec`. Killed and reaped when the test ends.
    struct Waiting(Child);

    impl Drop for Waiting {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn waiting(tag: &str) -> Waiting {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["procs::tests::waiting_child", "--exact", "--test-threads=1"])
            .env(procs::tests::WAITING, "1")
            .env(TAG_VAR, tag)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        detach_session(&mut cmd);
        let mut kid = Waiting(cmd.spawn().unwrap());
        let mut out = std::io::BufReader::new(kid.0.stdout.as_mut().unwrap());
        let read = std::io::BufRead::read_line(&mut out, &mut String::new()).unwrap();
        assert!(read > 0, "the waiting child ended before it ran");
        kid
    }

    #[test]
    fn a_runners_sweep_leaves_the_requester_and_a_loaded_tracker_never_asks() {
        // The runner's tracker (`for_runner`) also leaves out the process the cancel file names
        // (with its parent chain), read at the sweep, and lists it in `tag_refused`. No
        // requester, one that is no live process, or a cancel file that is no record leaves the
        // sweep as it was: never "sweep nothing". A tracker made by `load`, whose sweep is its
        // caller's own, never reads `by_pid`.
        static TAGS: AtomicU64 = AtomicU64::new(0);
        let n = TAGS.fetch_add(1, Ordering::Relaxed);
        let tag = format!("tracker-requester-{}-{n}:d1:1", std::process::id());
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        let kid = waiting(&tag);
        let pid = pid_of(&kid.0);
        let by = |pid: i32| format!("{{\"requested_at\": \"now\", \"by_pid\": {pid}}}");
        // A gone runner, with no floor: only the requester can leave the process out.
        let runner = format!(
            "{{\"runner\": {{\"pid\": 1, \"pgid\": 1, \"start\": \"gone\"}}, \"codex\": null, \
             \"tag\": \"{tag}\"}}"
        );
        fs::write(wd.join(RUNNER), runner).unwrap();
        let gone = gone_pid();
        for (case, cancel, loaded, want) in [
            ("runner, no cancel file", None, false, (vec![], true)),
            ("runner, named", Some(by(pid)), false, (vec![pid], false)),
            ("runner, gone pid", Some(by(gone)), false, (vec![], true)),
            ("runner, junk", Some("[".into()), false, (vec![], true)),
            ("loaded, named", Some(by(pid)), true, (vec![], true)),
        ] {
            match &cancel {
                Some(text) => fs::write(wd.join(CANCEL), text).unwrap(),
                None => {
                    let _ = fs::remove_file(wd.join(CANCEL));
                }
            }
            let mut tracker = if loaded {
                Tracker::load(wd).unwrap()
            } else {
                Tracker::new(wd, None, None, Some(tag.clone())).for_runner(None)
            };
            tracker.find_tagged();
            let added = tracker.alive().iter().any(|p| p.pid == pid);
            assert_eq!((tracker.refused.clone(), added), want, "{case}");
        }
        // The runner's tracker reads the cancel file at each sweep: a requester named, or no
        // longer named, between two sweeps counts from the next.
        let mut tracker = Tracker::new(wd, None, None, Some(tag.clone())).for_runner(None);
        let mut refusals = Vec::new();
        for cancel in [None, Some(by(pid)), None] {
            let _ = fs::remove_file(wd.join(CANCEL));
            if let Some(text) = &cancel {
                fs::write(wd.join(CANCEL), text).unwrap();
            }
            tracker.find_tagged();
            refusals.push(tracker.refused.clone());
        }
        assert_eq!(refusals, [vec![], vec![pid], vec![]]);
    }

    #[test]
    fn an_unpinned_session_requires_a_current_original_member_at_every_listing() {
        let original = found(50, "1700000000.000050");
        let recorded = |p: &ProcInfo| p.pid == original.pid && p.start == original.start;
        let new_member = found(52, "1700000000.000052");
        let replacement_member = found(52, "1700000001.000052");
        let (known, swept) = follow(
            Session::Unknown,
            false,
            Some(&[original.clone(), new_member.clone()]),
            &recorded,
        );
        assert_eq!((known, swept), (Session::Followed, true));
        // No empty interval need have been observed. Both a replacement leader with the
        // same pid and a replacement session whose leader exited must remain untouched.
        for replacement in [
            vec![found(50, "1700000001.000050"), replacement_member.clone()],
            vec![replacement_member.clone()],
        ] {
            for was in [known, Session::Emptied { followed: true }] {
                assert_eq!(
                    follow(was, false, Some(&replacement), &recorded),
                    (Session::Followed, false),
                    "unproven replacement: {replacement:?}"
                );
                // The actual listing consumer must refuse too, including a previously
                // discovered member whose pid was reused with the replacement leader's.
                let tmp = tempfile::tempdir().unwrap();
                let mut tracker = Tracker::new(tmp.path(), Some(record_of(&original)), None, None);
                tracker.add(record_of(&new_member));
                tracker.session = was;
                assert!(
                    tracker
                        .follow_session(Some(replacement.clone()), false, |_| {
                            panic!("no original identity matches this replacement listing")
                        })
                        .is_empty()
                );
                assert!(tracker.unconfirmed());
                // No lookup or signal is sent to these synthetic pids. With all original
                // records gone, uncertainty alone still prevents a completed stop.
                tracker.codex = None;
                tracker.live.clear();
                assert!(tracker.liveness().any);
            }
        }
        // The same pid with its original start in this listing proves new members too.
        assert_eq!(
            follow(
                known,
                false,
                Some(&[original.clone(), new_member]),
                &recorded
            ),
            (Session::Followed, true)
        );
    }

    #[test]
    fn a_loaded_session_requires_current_membership_after_listing() {
        // Use a child in its own session: the test runner's session may be protected. A
        // stale row for this still-live original cannot authorize a different session.
        let kid = waiting("tracker-session-membership");
        let sid = pid_of(&kid.0);
        assert!(sid > 1, "the test session must not be protected");
        assert_eq!(
            rustix::process::getsid(Some(Pid::from_child(&kid.0)))
                .unwrap()
                .as_raw_pid(),
            sid
        );
        let original = crate::sys::proc_info(sid).unwrap();
        let other_sid = if sid == i32::MAX { sid - 1 } else { sid + 1 };
        let stranger = found(52, "1700000000.000052");
        for (expected_sid, swept) in [(sid, true), (other_sid, false)] {
            let tmp = tempfile::tempdir().unwrap();
            let codex = found(expected_sid, "unmatched-original-leader");
            let mut tracker = Tracker::new(tmp.path(), Some(record_of(&codex)), None, None);
            tracker.add(record_of(&original));
            let listing = vec![original.clone(), stranger.clone()];
            let found = tracker.sweep_session_with(|asked| {
                assert_eq!(asked, expected_sid);
                Some(listing.clone())
            });
            assert_eq!(
                !found.is_empty(),
                swept,
                "expected session {expected_sid}, original's current session {sid}"
            );
            assert_eq!(tracker.unconfirmed(), !swept);
            if swept {
                assert_eq!(found, listing);
            }
        }
    }

    #[test]
    fn a_failed_first_session_proof_remains_pending_until_two_empty_listings() {
        let original = found(50, "1700000000.000050");
        let stranger = found(52, "1700000000.000052");
        for from_codex in [false, true] {
            for presence in [Presence::Gone, Presence::Unknown] {
                for intervening in [
                    vec![Some(vec![stranger.clone()])],
                    vec![None],
                    vec![],
                    vec![Some(vec![]), None],
                    vec![Some(vec![]), Some(vec![stranger.clone()])],
                ] {
                    let tmp = tempfile::tempdir().unwrap();
                    let codex = from_codex.then(|| record_of(&original));
                    let mut tracker = Tracker::new(tmp.path(), codex, None, None);
                    if !from_codex {
                        tracker.add(record_of(&original));
                    }
                    assert!(
                        tracker
                            .follow_session(
                                Some(vec![original.clone(), stranger.clone()]),
                                false,
                                |_| presence,
                            )
                            .is_empty()
                    );
                    assert!(tracker.unconfirmed());
                    // All recorded identities are now gone. Only pending uncertainty can
                    // keep a stop open; never look up or signal these synthetic pids.
                    tracker.codex = None;
                    tracker.live.clear();
                    let seen = tracker.seen.clone();
                    for listing in intervening.iter().cloned().chain([Some(vec![])]) {
                        tracker.escapes_unread = false; // as at the next snapshot
                        let found = tracker.follow_session(listing.clone(), false, |_| {
                            panic!("no original identity remains in this listing")
                        });
                        assert!(found.is_empty());
                        tracker.add_escapes(found);
                        assert_eq!(tracker.seen, seen, "pending proof added a target");
                        assert!(
                            tracker.unconfirmed() && tracker.liveness().any,
                            "pending proof was lost: {presence:?}, {intervening:?}, {listing:?}"
                        );
                        // Checks between snapshots must preserve the same uncertainty.
                        assert!(tracker.liveness().any);
                    }
                    tracker.escapes_unread = false;
                    assert!(
                        tracker
                            .follow_session(Some(vec![]), false, |_| {
                                panic!("an empty listing has no identity to prove")
                            })
                            .is_empty()
                    );
                    assert!(!tracker.unconfirmed() && !tracker.liveness().any);
                    assert_eq!(tracker.session, Session::Over);
                }
            }
        }
    }

    #[test]
    fn a_pending_first_session_proof_can_be_resolved_by_a_fresh_original() {
        let original = found(50, "1700000000.000050");
        let stranger = found(52, "1700000000.000052");
        let tmp = tempfile::tempdir().unwrap();
        let mut tracker = Tracker::new(tmp.path(), Some(record_of(&original)), None, None);
        let listing = vec![original.clone(), stranger.clone()];
        assert!(
            tracker
                .follow_session(Some(listing.clone()), false, |_| Presence::Unknown)
                .is_empty()
        );
        for next in [None, Some(vec![]), Some(vec![stranger])] {
            tracker.escapes_unread = false;
            assert!(
                tracker
                    .follow_session(next, false, |_| panic!("no original matches"))
                    .is_empty()
            );
            assert!(tracker.unconfirmed());
        }
        tracker.escapes_unread = false;
        assert_eq!(
            tracker.follow_session(Some(listing.clone()), false, |_| Presence::Alive),
            listing
        );
        assert!(!tracker.unconfirmed());
    }

    #[test]
    fn a_listing_without_an_original_keeps_the_never_proven_session_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let mut tracker = Tracker::new(tmp.path(), None, None, None);
        for (listing, unconfirmed) in [
            (None, true),
            (Some(vec![found(52, "1700000000.000052")]), false),
            (Some(vec![]), false),
        ] {
            tracker.escapes_unread = false;
            assert!(
                tracker
                    .follow_session(listing, false, |_| panic!("no original matches"))
                    .is_empty()
            );
            assert_eq!(tracker.unconfirmed(), unconfirmed);
            assert_eq!(tracker.liveness().any, unconfirmed);
        }
    }

    #[test]
    fn a_loaded_session_rechecks_original_identities_after_its_listing() {
        let original = found(50, "1700000000.000050");
        let new_member = found(52, "1700000000.000052");
        for from_codex in [false, true] {
            for (was, presence) in [
                (Session::Unknown, Presence::Gone),
                (Session::Unknown, Presence::Unknown),
                (Session::Followed, Presence::Gone),
                (Session::Followed, Presence::Unknown),
            ] {
                let tmp = tempfile::tempdir().unwrap();
                let codex = from_codex.then(|| record_of(&original));
                let mut tracker = Tracker::new(tmp.path(), codex, None, None);
                if !from_codex {
                    tracker.add(record_of(&original));
                }
                tracker.session = was;
                let listing = vec![original.clone(), new_member.clone()];
                let found = tracker.follow_session(Some(listing.clone()), false, |p| {
                    assert_eq!(p.pid, original.pid);
                    presence
                });
                assert!(
                    found.is_empty(),
                    "stale proof authorized the listing: {presence:?}"
                );
                assert!(
                    tracker.unconfirmed(),
                    "failed proof confirmed a stop: {was:?} {presence:?}"
                );
                tracker.escapes_unread = false;
                let found =
                    tracker.follow_session(Some(listing.clone()), false, |_| Presence::Alive);
                assert_eq!(
                    found, listing,
                    "a fresh original member proves new members too"
                );
                assert!(!tracker.unconfirmed());
            }
        }
    }

    #[test]
    fn a_session_is_swept_only_while_it_is_known_to_be_codexs() {
        use Session::{Followed, Over, Unknown};
        let member = found(50, "1700000000.000050");
        let kept = found(51, "1700000000.000051");
        let recorded = |p: &ProcInfo| p.pid == 51;
        let one = [member.clone()];
        let two = [member, kept];
        // An owned unreaped child pins the session, even after its exit.
        for was in [Unknown, Followed] {
            assert_eq!(
                follow(was, true, Some(&one), &recorded),
                (Followed, true),
                "{was:?}"
            );
        }
        // Codex exited but unreaped: the owned pid still authorizes the sweep.
        assert_eq!(
            follow(Followed, true, Some(&one), &recorded),
            (Followed, true)
        );
        // A loaded tracker has no pinned identity: the number may be another session's.
        // It needs an original process in this listing.
        assert_eq!(
            follow(Unknown, false, Some(&one), &recorded),
            (Unknown, false)
        );
        assert_eq!(
            follow(Unknown, false, Some(&two), &recorded),
            (Followed, true)
        );
        // No live process in it in two listings in a row (ruling S1-R32): over for good, never
        // swept again, whatever it holds later. One such listing alone sweeps nothing.
        for was in [Unknown, Followed] {
            for alive in [false, true] {
                let (once, swept) = follow(was, alive, Some(&[]), &recorded);
                assert!(!swept && once != Over, "{was:?} {alive}: {once:?}");
                assert_eq!(
                    follow(once, alive, Some(&[]), &recorded),
                    (Over, false),
                    "{was:?} {alive}"
                );
            }
        }
        for alive in [false, true] {
            assert_eq!(follow(Over, alive, Some(&two), &recorded), (Over, false));
        }
        // A listing that could not be read sweeps nothing, and leaves what was known (with
        // an owned unreaped child: Codex's).
        for (was, alive, now) in [
            (Unknown, false, Unknown),
            (Followed, false, Followed),
            (Unknown, true, Followed),
            (Over, true, Over),
        ] {
            assert_eq!(
                follow(was, alive, None, &recorded),
                (now, false),
                "{was:?} {alive}"
            );
        }
    }

    #[test]
    fn a_session_is_over_only_after_two_empty_listings_in_a_row() {
        use Session::{Followed, Over, Unknown};
        // A listing is not read in one instant: the session's last live process can start a
        // child and exit while it is read, so that neither shows. The next listing shows the
        // child: the session is not over after the first, and the owned unreaped Codex
        // still pins its number, so the child is swept.
        let child = [found(52, "1700000000.000052")];
        let none = |_: &ProcInfo| false;
        let (once, swept) = follow(Followed, false, Some(&[]), &none);
        assert!(!swept, "an empty listing swept something");
        assert_ne!(once, Over, "over after one empty listing");
        assert_eq!(follow(once, true, Some(&child), &none), (Followed, true));
        // The control: two empty listings in a row make it over, for good.
        let (once, _) = follow(Followed, false, Some(&[]), &none);
        assert_eq!(follow(once, false, Some(&[]), &none), (Over, false));
        assert_eq!(follow(Over, false, Some(&child), &none), (Over, false));
        // A session not known to be Codex's stays not known after one empty listing.
        let (once, _) = follow(Unknown, false, Some(&[]), &none);
        assert_eq!(follow(once, false, Some(&child), &none), (Unknown, false));
        // A listing that cannot be read between two empty ones breaks the run: they are not
        // in a row.
        let (once, _) = follow(Followed, false, Some(&[]), &none);
        let (unread, _) = follow(once, false, None, &none);
        let (again, _) = follow(unread, false, Some(&[]), &none);
        assert_ne!(again, Over, "over across a listing that could not be read");
        assert_eq!(follow(again, true, Some(&child), &none), (Followed, true));
    }

    /// Answers the ladder's snapshot without reading processes or carrying out its signals.
    fn answer_snapshot(
        ladder: &mut Ladder,
        actions: &[Action],
        procs: Liveness,
        now: Instant,
    ) -> Vec<Action> {
        let [
            Action::Snapshot {
                tagged: true,
                ask: Some(ask),
            },
        ] = actions
        else {
            panic!("expected one asked snapshot, got {actions:?}");
        };
        ladder.step(&Event::Procs(*ask, procs), now)
    }

    #[test]
    fn a_stop_waits_for_two_empty_listings_of_a_followed_session() {
        let tmp = tempfile::tempdir().unwrap();
        let mut tracker = Tracker::new(tmp.path(), None, None, None);
        tracker.session = Session::Followed;
        let now = Instant::now();
        let mut ladder = Ladder::new(None);
        let mut next = ladder.start(now);
        // Set the session finder's result as a snapshot does. No Codex or recorded process
        // remains, and all the other finders are clear: only the pending listing can keep
        // this stop running. Liveness needs no process-table input in this scene.
        for (empty, want) in [(1, None), (2, Some(true))] {
            tracker.session = follow(tracker.session, false, Some(&[]), &|_| false).0;
            next = answer_snapshot(&mut ladder, &next, tracker.liveness(), now);
            assert_eq!(ladder.done(), want, "after empty listing {empty}");
            assert_eq!(tracker.unconfirmed(), empty == 1);
        }
        assert!(next.is_empty());
    }

    #[test]
    fn a_stop_keeps_following_a_member_after_the_first_empty_listing() {
        let tmp = tempfile::tempdir().unwrap();
        let mut tracker = Tracker::new(tmp.path(), None, None, None);
        tracker.session = Session::Followed;
        let now = Instant::now();
        let mut ladder = Ladder::new(None);
        let next = ladder.start(now);
        tracker.session = follow(tracker.session, false, Some(&[]), &|_| false).0;
        let next = answer_snapshot(&mut ladder, &next, tracker.liveness(), now);
        assert_eq!(
            ladder.done(),
            None,
            "the first empty listing ended the stop"
        );

        // The owned runner still has its unreaped child: the session number is pinned.
        let member = [found(52, "1700000000.000052")];
        let (session, sweep) = follow(tracker.session, true, Some(&member), &|_| false);
        tracker.session = session;
        assert_eq!((session, sweep), (Session::Followed, true));
        // The next snapshot sweeps the member and reports it alive. Supply that liveness
        // directly so this test never looks up or signals the made-up pid.
        let next = answer_snapshot(
            &mut ladder,
            &next,
            Liveness {
                codex: false,
                any: true,
            },
            now,
        );
        assert_eq!(next.first(), Some(&Action::SignalGroups(Sig::Term)));
        assert_eq!(ladder.done(), None);
        // The member disappears: a first empty listing after it is still unconfirmed,
        // including checks between snapshots. Only the next empty snapshot ends the stop.
        tracker.session = follow(tracker.session, false, Some(&[]), &|_| false).0;
        let next = answer_snapshot(&mut ladder, &next[1..], tracker.liveness(), now);
        assert!(next.is_empty());
        assert!(tracker.unconfirmed() && tracker.liveness().any);
        assert_eq!(ladder.done(), None);
        let check_at = now + super::super::runner::WAIT_POLL;
        let next = ladder.step(&Event::Tick, check_at);
        let [Action::CheckAlive(ask)] = next.as_slice() else {
            panic!("expected a check between snapshots, got {next:?}");
        };
        assert!(
            ladder
                .step(&Event::Procs(*ask, tracker.liveness()), check_at)
                .is_empty()
        );
        assert_eq!(ladder.done(), None);
        let later = now + super::super::runner::WAIT_SNAPSHOT;
        let next = ladder.step(&Event::Tick, later);
        tracker.session = follow(tracker.session, false, Some(&[]), &|_| false).0;
        let next = answer_snapshot(&mut ladder, &next, tracker.liveness(), later);
        assert!(next.is_empty());
        assert_eq!(ladder.done(), Some(true));
        assert!(!tracker.unconfirmed());
    }

    #[test]
    fn a_stop_does_not_wait_for_a_session_it_never_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let (emptied, _) = follow(Session::Unknown, false, Some(&[]), &|_| false);
        // No session record, and an empty session never proved to be Codex's: neither can
        // justify sweeping a later member, so neither needs to delay this otherwise clear stop.
        for session in [Session::Unknown, emptied] {
            let mut tracker = Tracker::new(tmp.path(), None, None, None);
            tracker.session = session;
            let now = Instant::now();
            let mut ladder = Ladder::new(None);
            let next = ladder.start(now);
            let next = answer_snapshot(&mut ladder, &next, tracker.liveness(), now);
            assert!(next.is_empty(), "{session:?}: {next:?}");
            assert_eq!(ladder.done(), Some(true), "{session:?}");
            assert!(!tracker.unconfirmed(), "{session:?}");
        }
    }

    /// Set in `session_scene_child`'s process only: `codex` or `parent`; unset in an ordinary
    /// run.
    const SESSION_SCENE: &str = "LEADHAND_TRACKER_TEST_SESSION_SCENE";

    /// The pause between two spawns whose start times must differ: Linux's start times are
    /// 10 ms clock ticks, so two processes spawned in turn can share one.
    const SPAWN_PAUSE: Duration = Duration::from_millis(50);

    /// This test binary as `procs::tests::waiting_child`, waiting for the stdin it inherits to
    /// close: in a process group of its own, or with `detach` in a session of its own.
    fn waiting_command(detach: bool) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["procs::tests::waiting_child", "--exact", "--test-threads=1"])
            .env(procs::tests::WAITING, "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if detach {
            detach_session(&mut cmd);
        } else {
            cmd.process_group(0);
        }
        cmd
    }

    /// Not a test of its own: the stand-in Codex `session_scene` starts, and one process of its
    /// scene (this test binary, running this test alone). As `codex`, it starts three
    /// processes in its own session, each in a process group of its own and waiting for the
    /// stdin they share with it to close: `early`; after a pause, `parent`, which is this test
    /// again as `parent` and starts the canceller in a session of its own; and `late`. It
    /// prints their pids and waits for its stdin to close. Does nothing in an ordinary run.
    // The scene's processes are left behind on purpose, never waited for: they outlive it.
    #[allow(clippy::zombie_processes)]
    #[test]
    fn session_scene_child() {
        let spawn = |cmd: &mut Command| cmd.stdin(Stdio::inherit()).spawn().unwrap().id();
        match std::env::var(SESSION_SCENE).as_deref() {
            Ok("codex") => {
                let early = spawn(&mut waiting_command(false));
                thread::sleep(SPAWN_PAUSE);
                let mut cmd = Command::new(std::env::current_exe().unwrap());
                cmd.args([
                    "dispatch::tracker::tests::session_scene_child",
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(SESSION_SCENE, "parent")
                .stderr(Stdio::null())
                .process_group(0);
                let parent = spawn(&mut cmd);
                let late = spawn(&mut waiting_command(false));
                // On a line of its own: libtest has printed `test <name> ... ` without a newline.
                println!("\nmembers {early} {parent} {late}");
            }
            Ok("parent") => {
                let canceller = spawn(&mut waiting_command(true));
                println!("\ncanceller {canceller}");
            }
            _ => return,
        }
        let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new());
    }

    /// The scene of `session_scene_child`: its stand-in Codex's stdin (every process of the
    /// scene waits for it to close), the pids of the processes in the stand-in's session and of
    /// the canceller, and their identities and the stand-in's, read while they ran: each is
    /// killed by its identity when the scene drops.
    struct Scene {
        _stdin: std::process::ChildStdin,
        early: i32,
        parent: i32,
        late: i32,
        canceller: i32,
        ids: Vec<ProcId>,
    }

    impl Scene {
        /// Whether `pid` is still the process the scene started.
        fn alive(&self, pid: i32) -> bool {
            self.ids
                .iter()
                .any(|id| id.pid == pid && procs::same_process(Some(pid), Some(&id.start)))
        }
    }

    impl Drop for Scene {
        fn drop(&mut self) {
            for id in &self.ids {
                procs::signal_if_same(id, Signal::KILL);
            }
        }
    }

    /// The stand-in Codex, our own child in a session of its own, once its scene is set.
    fn session_scene() -> (Child, Scene) {
        use std::io::BufRead;
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "dispatch::tracker::tests::session_scene_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(SESSION_SCENE, "codex")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        detach_session(&mut cmd);
        let mut codex = cmd.spawn().unwrap();
        let stdin = codex.stdin.take().unwrap();
        let mut out = std::io::BufReader::new(codex.stdout.take().unwrap());
        let (mut members, mut canceller) = (None, None);
        while members.is_none() || canceller.is_none() {
            let mut line = String::new();
            if out.read_line(&mut line).unwrap() == 0 {
                let _ = codex.kill();
                let _ = codex.wait();
                panic!("the scene ended before it was set");
            }
            let pids = |rest: &str| -> Vec<i32> {
                rest.split_whitespace()
                    .map(|pid| pid.parse().unwrap())
                    .collect()
            };
            if let Some(rest) = line.trim().strip_prefix("members ") {
                members = Some(pids(rest));
            } else if let Some(rest) = line.trim().strip_prefix("canceller ") {
                canceller = pids(rest).first().copied();
            }
        }
        // The rest of what the scene prints, read in the background so no process of it
        // blocks on a full pipe.
        thread::spawn(move || std::io::copy(&mut out, &mut std::io::sink()));
        let members = members.unwrap();
        let canceller = canceller.unwrap();
        let ids = members
            .iter()
            .chain([&canceller, &pid_of(&codex)])
            .map(|&pid| procs::identify(pid).expect("a process of the scene is alive"))
            .collect();
        let scene = Scene {
            _stdin: stdin,
            early: members[0],
            parent: members[1],
            late: members[2],
            canceller,
            ids,
        };
        (codex, scene)
    }

    /// `procs.json` in `wd`, as JSON.
    fn procs_json(wd: &Path) -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(wd.join(PROCS)).unwrap()).unwrap()
    }

    #[test]
    fn a_session_sweep_refuses_what_the_tag_sweep_would() {
        // M4 (1.11): what the session sweep finds goes through the tag sweep's refusals. In the
        // stand-in Codex's session, once Codex has ended (they are re-parented away from it
        // and stay in the session): `early`, which started before the runner's floor;
        // `parent`, an ancestor of the process that asked for the cancel; and `late`, neither.
        // Only `late` is stopped; the other two are left running and listed in `tag_refused`.
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        let (codex, scene) = session_scene();
        let codex_pid = pid_of(&codex);
        let start = |pid: i32| procs::identify(pid).expect("the process is alive").start;
        // The floor is `parent`'s start, which `early`'s is strictly before (a tie passes).
        let floor = start(scene.parent);
        assert_eq!(
            procs::started_before(&start(scene.early), &floor),
            Some(true),
            "the scene: early did not start strictly before parent"
        );
        let cancel = format!("{{\"by_pid\": {}}}", scene.canceller);
        fs::write(wd.join(CANCEL), cancel).unwrap();
        let record = StoppedProc {
            pid: codex_pid,
            pgid: Some(codex_pid),
            start: Some(start(codex_pid)),
        };
        let tracker = Tracker::new(wd, Some(record), Some(codex), None).for_runner(Some(floor));
        let mut tracker = Reaped(tracker);
        if let Some(child) = &mut tracker.0.child {
            child.kill().unwrap();
        }
        observe_exit(&mut tracker.0);
        let left = stop(
            &mut tracker.0,
            Some(Instant::now() + Duration::from_secs(15)),
        );
        let mut refused = vec![scene.early, scene.parent];
        refused.sort_unstable();
        let recorded = procs_json(wd);
        assert_eq!(
            recorded.get("tag_refused"),
            Some(&serde_json::json!(refused)),
            "{recorded}"
        );
        assert_eq!(left, []);
        let stopped: Vec<i32> = tracker.0.stopped().iter().map(|p| p.pid).collect();
        assert!(
            stopped.contains(&scene.late)
                && !stopped.contains(&scene.early)
                && !stopped.contains(&scene.parent),
            "{stopped:?}"
        );
        assert!(!scene.alive(scene.late), "late was not stopped");
        assert!(scene.alive(scene.early), "early was stopped");
        assert!(scene.alive(scene.parent), "parent was stopped");
        assert!(scene.alive(scene.canceller), "the canceller was stopped");
    }

    #[test]
    fn a_loaded_tracker_sweeps_a_session_only_once_it_is_known_to_be_codexs() {
        // Codex's session is known by its number, Codex's pid, which another session can take
        // once Codex's has no process left. A tracker loaded with Codex gone (here its record
        // names the stand-in's pid with another start, as if the pid were another process's
        // now) never sweeps a session it cannot tell is Codex's ...
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        let (mut codex, scene) = session_scene();
        let codex_pid = pid_of(&codex);
        let runner = format!(
            "{{\"runner\": {{\"pid\": 1, \"pgid\": 1, \"start\": \"gone\"}}, \"codex\": \
             {{\"pid\": {codex_pid}, \"pgid\": {codex_pid}, \"start\": \"gone\"}}, \"tag\": null}}"
        );
        fs::write(wd.join(RUNNER), runner).unwrap();
        let mut tracker = Tracker::load(wd).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        assert_eq!(stop(&mut tracker, Some(deadline)), []);
        assert!(
            codex.try_wait().unwrap().is_none(),
            "the stand-in was stopped"
        );
        for pid in [scene.early, scene.parent, scene.late] {
            assert!(scene.alive(pid), "{pid} was stopped");
        }
        // ... until the session holds a process this tracker recorded (here `late`, as an
        // earlier stop left it in `procs.json`): the session is then Codex's, and swept.
        let late = procs::identify(scene.late).unwrap();
        let descendants = format!(
            "{{\"descendants\": [{{\"pid\": {}, \"pgid\": {}, \"start\": \"{}\"}}]}}",
            late.pid, late.pid, late.start
        );
        fs::write(wd.join(PROCS), descendants).unwrap();
        let mut tracker = Tracker::load(wd).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        assert_eq!(stop(&mut tracker, Some(deadline)), []);
        for pid in [scene.early, scene.parent, scene.late] {
            assert!(!scene.alive(pid), "{pid} was not stopped");
        }
        assert!(codex.wait().is_ok_and(|status| !status.success()));
        assert!(scene.alive(scene.canceller), "the canceller was stopped");
    }
}
