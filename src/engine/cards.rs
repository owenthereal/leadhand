//! The card loop's records, which only read:
//!
//! - the run as one `next` or `record` call loads it (`engine._Run`, `_load`,
//!   `_deck_problem`), and the supervisor session making the call (`_current_session`);
//! - the dispatches its event log records (`_Dispatch`, `_dispatches`), and the questions the
//!   card loop asks of the log (`_fix_round`, `_card_dispatches`, `_pending_unpark`,
//!   `_voided`, `_gone`, `_pick`, `_card_summary`, `_card_state`, `_work_branch`, …).
//!
//! The steps the shell carries out are `shell`'s; the pure decisions `next`'s.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use super::protocol::{ACTIVE_STATES, CardRow, FINAL};
use crate::briefs_write::strip_pystr;
use crate::config::{Config, Route, load_run_config};
use crate::deck::{Card, Deck, dependency_order, parse_deck};
use crate::dispatch::field;
use crate::error::{Error, Result};
use crate::git::cards::card_branch_name;
use crate::git::{Copy, Git, Tree};
use crate::pytext::pure_path;
use crate::state::events::{
    self, DispatchRequested, Outcome, ResultRecorded, Unparked, WorkerStarted, given,
};
use crate::state::{
    CardRef, CardStage, CardState, Event, RunPaths, fold_cards, read_events, run_paths,
};
use crate::wire::{PyMap, PyStr, RawLine};

/// `Path(p).absolute()`: `p` joined to the current directory when relative, spelled as
/// `pathlib` spells it (no `..` resolved).
pub fn py_absolute(p: &Path) -> Result<PathBuf> {
    if p.is_absolute() {
        return Ok(pure_path(p.as_os_str()));
    }
    let cwd = std::env::current_dir().map_err(|e| Error::io(Path::new("."), e))?;
    Ok(pure_path(cwd.join(p).as_os_str()))
}

/// The run, with its frozen deck (`<run>/deck.md`) and configuration snapshot (`engine._Run`).
pub struct Run {
    pub root: PathBuf,
    pub paths: RunPaths,
    /// `run.json` as read: its entries in file order.
    pub meta: PyMap<Box<RawValue>>,
    pub run_id: Option<String>,
    pub repo: PathBuf,
    /// The run's worktree (`run.json`'s `workspace`).
    pub ws: PathBuf,
    /// The run branch.
    pub branch: PyStr,
    pub base_sha: String,
    pub deck: Deck,
    pub config: Config,
    /// The workspace's identity check, once per command (`check_worktree`).
    pub worktree: WorktreeCheck,
}

/// The outcome of the run workspace's identity check (S2-R54), kept for the rest of the
/// command; only `Run::check_worktree` fills it, so a `Default` one is unchecked.
#[derive(Debug, Default)]
pub struct WorktreeCheck(OnceLock<Result<()>>);

impl Run {
    /// The run in `run_dir` (`engine._load(check_digest=False)`).
    pub fn load(run_dir: &Path) -> Result<Run> {
        let root = py_absolute(run_dir)?;
        let paths = run_paths(&root);
        let bytes = match std::fs::read(&paths.run_json) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::msg(format!(
                    "not a run directory (no run.json): {}",
                    crate::paths::shown_absolute(&root).display()
                )));
            }
            Err(e) => return Err(Error::io(&paths.run_json, e)),
        };
        let unreadable =
            |e: &dyn std::fmt::Display| Error::msg(format!("run.json is unreadable: {e}"));
        let text = String::from_utf8(bytes).map_err(|e| unreadable(&e))?;
        let meta: PyMap<Box<RawValue>> = serde_json::from_str(&text).map_err(|e| unreadable(&e))?;
        let deck = parse_deck(&paths.deck)?;
        let path = |key: &str| -> Result<PathBuf> {
            let text = field::<PyStr>(&meta, key)
                .ok_or_else(|| Error::msg(format!("run.json: no {key}")))?;
            Ok(PathBuf::from(text.to_os()?))
        };
        let repo = path("repo")?;
        let config = load_run_config(&root, &repo).map_err(Error::from)?;
        let ws = path("workspace")?;
        let branch =
            field::<PyStr>(&meta, "branch").ok_or_else(|| Error::msg("run.json: no branch"))?;
        Ok(Run {
            run_id: field(&meta, "run_id"),
            base_sha: field(&meta, "base_sha").unwrap_or_default(),
            root,
            paths,
            repo,
            ws,
            branch,
            deck,
            config,
            meta,
            worktree: WorktreeCheck::default(),
        })
    }

    /// Refuses a run whose workspace leadhand must not run Git in, with the text `run`
    /// prints: an in-place run (S2-R44), or a workspace folder that is not a worktree top of
    /// its own listed by the run's repository (S2-R54; bug classes 1 and 4: a folder whose
    /// `.git` is gone makes Git find the operator's checkout, which encloses it). Checked once
    /// per command and kept: the commands that act on the workspace call it before they write
    /// anything, and `git` hands out the workspace's Git only after it. A workspace folder that
    /// does not exist passes, so the command's own paths for a missing one stay
    /// (`recover::unmatched`, `finish::end`).
    pub fn check_worktree(&self) -> Result<()> {
        self.worktree
            .0
            .get_or_init(|| {
                crate::git::workspace::refuse_unless_run_worktree(&self.meta, &self.repo, &self.ws)
            })
            .clone()
    }

    /// Why the source deck no longer matches the one the run started from (edited, moved or
    /// deleted), or `None` (`engine._deck_problem`).
    pub fn deck_problem(&self) -> Option<String> {
        let source = field::<PyStr>(&self.meta, "deck_source").unwrap_or_default();
        let path = PathBuf::from(source.to_os_lossy());
        let digest = match std::fs::read(&path) {
            Ok(bytes) => hex(&Sha256::digest(&bytes)),
            Err(e) => {
                return Some(format!(
                    "cannot read the deck {}: {}",
                    pure_path(path.as_os_str()).display(),
                    Error::io(&path, e)
                ));
            }
        };
        let expected = field::<String>(&self.meta, "deck_digest").unwrap_or_default();
        (digest != expected).then(|| format!("deck changed since start (expected {expected})"))
    }

    /// The deck card `number` (`_Run.card`).
    pub fn card(&self, number: u32) -> Result<&Card> {
        self.deck
            .cards
            .iter()
            .find(|c| c.number == number)
            .ok_or_else(|| Error::msg(format!("no card {number} in the deck")))
    }

    /// The deck's card numbers, in deck order.
    pub fn numbers(&self) -> Vec<u32> {
        self.deck.cards.iter().map(|c| c.number).collect()
    }

    /// `<run>/cards/<card or run>/<dispatch id>`: a dispatch's run-folder copies.
    pub fn card_dir(&self, card: Option<&CardRef>, dispatch_id: &str) -> PathBuf {
        let folder = card.map_or_else(|| "run".into(), |c| c.text().to_os_lossy());
        self.root.join("cards").join(folder).join(dispatch_id)
    }

    /// Git in the run's worktree, handed out only once the workspace has passed the identity
    /// check (`check_worktree`, run once per command): every Git write the engine makes in the
    /// workspace goes through it.
    pub fn git(&self) -> Result<Git> {
        self.check_worktree()?;
        Git::in_tree(&self.tree(&self.ws)?)
    }

    /// The exact Git folders recorded for a working tree.
    pub fn tree(&self, work: &Path) -> Result<Tree> {
        // Base preparation can register a new tree during this command. Read the latest
        // atomic metadata rather than retaining the pre-preparation git_dirs snapshot.
        Tree::load(&self.root, work)
    }

    /// leadhand's own copy of the run's commits (`git::copy`), as `start` made it; when there
    /// is none, `COPY_MISSING` with the path where it belongs.
    pub fn copy(&self) -> Result<Copy> {
        let common = field::<PyStr>(&self.meta, "git_common")
            .ok_or_else(|| Error::msg("run.json: no recorded git_common; start a new run"))?;
        let run_id = self
            .run_id
            .as_deref()
            .ok_or_else(|| Error::msg("run.json: no run_id"))?;
        Copy::open(Path::new(&common.to_os()?), run_id)
    }

    /// `refs/heads/<run branch>`.
    pub fn run_ref(&self) -> PyStr {
        let mut out = PyStr::from("refs/heads/");
        out.push(&self.branch);
        out
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// --------------------------------------------------------------------------
// The log

/// One dispatch, as its events record it (`engine._Dispatch`): the request, and the first
/// start and result recorded for it.
#[derive(Clone, Copy, Debug)]
pub struct Dispatch<'a> {
    pub req: &'a DispatchRequested,
    pub started: Option<&'a WorkerStarted>,
    pub result: Option<&'a ResultRecorded>,
    /// The start's and the result's lines, as read.
    pub started_raw: Option<&'a RawLine>,
    pub result_raw: Option<&'a RawLine>,
}

impl Dispatch<'_> {
    pub fn id(&self) -> &str {
        self.req.dispatch_id.as_deref().unwrap_or_default()
    }

    pub fn kind(&self) -> &str {
        self.req.dispatch_kind.as_deref().unwrap_or_default()
    }

    pub fn seq(&self) -> u64 {
        self.req.seq
    }

    pub fn attempt(&self) -> i64 {
        self.req.attempt.unwrap_or_default()
    }

    pub fn role(&self) -> &str {
        self.req.role.as_deref().unwrap_or_default()
    }

    pub fn vendor(&self) -> &str {
        self.req.vendor.as_deref().unwrap_or_default()
    }

    /// The route it was requested on.
    pub fn route(&self) -> Route {
        Route {
            vendor: self.vendor().to_string(),
            model: self.req.model.clone().unwrap_or_default(),
            effort: self.req.effort.clone().unwrap_or_default(),
        }
    }

    /// Whether it is a dispatch of deck card `n` (`d.req.get("card") == n`).
    pub fn is_card(&self, n: u32) -> bool {
        is_card(self.req.card.as_ref(), n)
    }

    /// Its request's `extra`, an empty map when it has none (`d.req.get("extra") or {}`).
    pub fn extra(&self) -> PyMap<Option<PyStr>> {
        self.req.extra.clone().unwrap_or_default()
    }

    /// Its request's `notes` (`d.req.get("notes") or ""`).
    pub fn notes(&self) -> PyStr {
        self.req.notes.clone().unwrap_or_default()
    }

    /// `the run`, or `card <n>` (`_whose`).
    pub fn whose(&self) -> String {
        match &self.req.card {
            None => "the run".to_string(),
            Some(c) => format!("card {}", c.text().lossy()),
        }
    }
}

/// Whether an event's `card` is deck card `n`, as the Python's `==` compares a number.
pub fn is_card(card: Option<&CardRef>, n: u32) -> bool {
    matches!(card, Some(CardRef::Number(m)) if *m == i64::from(n))
}

#[derive(Clone, Copy, Debug)]
struct Ix {
    req: usize,
    started: Option<usize>,
    result: Option<usize>,
}

/// The run's events, as one call read them, and the dispatches among them.
pub struct Log {
    pub events: Vec<Event>,
    pub raws: Vec<RawLine>,
    ix: Vec<Ix>,
    by_id: HashMap<Option<String>, usize>,
}

impl Log {
    /// The run's events (`state.read_events`).
    pub fn read(paths: &RunPaths) -> Result<Log> {
        Ok(Log::new(read_events(paths)?))
    }

    /// The dispatches the events record (`engine._dispatches`): keyed by dispatch ID in the
    /// order they were first requested; a start or result counts only once, the first.
    pub fn new(lines: Vec<(Event, RawLine)>) -> Log {
        let (events, raws): (Vec<Event>, Vec<RawLine>) = lines.into_iter().unzip();
        let mut ix: Vec<Ix> = Vec::new();
        let mut by_id: HashMap<Option<String>, usize> = HashMap::new();
        for (i, e) in events.iter().enumerate() {
            match e {
                Event::DispatchRequested(d) if !by_id.contains_key(&d.dispatch_id) => {
                    by_id.insert(d.dispatch_id.clone(), ix.len());
                    ix.push(Ix {
                        req: i,
                        started: None,
                        result: None,
                    });
                }
                Event::WorkerStarted(w) => {
                    if let Some(&at) = by_id.get(&w.dispatch_id) {
                        ix[at].started.get_or_insert(i);
                    }
                }
                Event::ResultRecorded(r) => {
                    if let Some(&at) = by_id.get(&r.dispatch_id) {
                        ix[at].result.get_or_insert(i);
                    }
                }
                _ => {}
            }
        }
        Log {
            events,
            raws,
            ix,
            by_id,
        }
    }

    fn view(&self, ix: Ix) -> Dispatch<'_> {
        let Event::DispatchRequested(req) = &self.events[ix.req] else {
            unreachable!("a dispatch's index names its request");
        };
        Dispatch {
            req,
            started: ix.started.and_then(|i| match &self.events[i] {
                Event::WorkerStarted(w) => Some(w),
                _ => None,
            }),
            result: ix.result.and_then(|i| match &self.events[i] {
                Event::ResultRecorded(r) => Some(r),
                _ => None,
            }),
            started_raw: ix.started.map(|i| &self.raws[i]),
            result_raw: ix.result.map(|i| &self.raws[i]),
        }
    }

    /// The dispatch with this ID (`index.get(id)`).
    pub fn dispatch(&self, id: Option<&str>) -> Option<Dispatch<'_>> {
        let key = id.map(str::to_string);
        self.by_id.get(&key).map(|&at| self.view(self.ix[at]))
    }

    /// Every dispatch, in the order first requested.
    pub fn dispatches(&self) -> impl Iterator<Item = Dispatch<'_>> + '_ {
        self.ix.iter().map(|&ix| self.view(ix))
    }

    /// The dispatches whose Claude handback was blocked, at a handback or in recovery: not every
    /// process their worker could have left writing was accounted for
    /// (`handback::UNACCOUNTED_SOURCE`, design D19). Each stays blocked until the operator
    /// acknowledges it (`acknowledged`, D27).
    pub fn unaccounted_handbacks(&self) -> impl Iterator<Item = Dispatch<'_>> + '_ {
        unaccounted_results(&self.events)
            .into_iter()
            .filter_map(|r| self.dispatch(r.dispatch_id.as_deref()))
    }

    /// Whether the operator acknowledged dispatch `id` (D27).
    pub fn acknowledged(&self, id: &str) -> bool {
        acknowledged_dispatches(&self.events).contains(id)
    }

    /// Whether `d`'s result is one the step after it treats as an interruption: its worker died
    /// with an earlier session and left no report, or the operator acknowledged it after its
    /// block (D27), which costs the attempt and never the work.
    pub fn interrupted(&self, d: &Dispatch) -> bool {
        d.result
            .is_some_and(|r| given(&r.interrupted).copied().unwrap_or(false))
            || self.acknowledged(d.id())
    }

    /// Each deck card's state (`state.fold_cards`).
    pub fn cards(&self, numbers: &[u32]) -> BTreeMap<u32, CardState> {
        fold_cards(&self.events, numbers)
    }

    /// Where the wrap-up of the outcome `ended` counts its records from: the outcome, or the
    /// last acknowledgment after it (D27), which opens it again: the branch release it skipped
    /// while the dispatch was unaccounted for, the handoff and the report are made again.
    pub fn wrap_up_since(&self, ended: &Outcome) -> u64 {
        self.events
            .iter()
            .filter(|e| matches!(e, Event::Acknowledged(_)))
            .map(Event::seq)
            .filter(|seq| *seq > ended.seq)
            .max()
            .unwrap_or(ended.seq)
    }

    /// The outcome event that ended the run, unless a later `resumed` reopened it
    /// (`engine._ended`).
    pub fn ended(&self) -> Option<&Outcome> {
        let mut last = None;
        for e in &self.events {
            match e {
                Event::Outcome(o) => last = Some(o),
                Event::Resumed(_) => last = None,
                _ => {}
            }
        }
        last
    }

    /// The card's dispatches, of an attempt and of kinds when given (`_card_dispatches`).
    pub fn card_dispatches(
        &self,
        card: u32,
        attempt: Option<i64>,
        kinds: Option<&[&str]>,
    ) -> Vec<Dispatch<'_>> {
        self.dispatches()
            .filter(|d| {
                d.is_card(card)
                    && attempt.is_none_or(|a| d.req.attempt == Some(a))
                    && kinds.is_none_or(|k| k.contains(&d.kind()))
            })
            .collect()
    }

    /// The run-level dispatches (card `None`), by request (`_run_dispatches`).
    pub fn run_dispatches(&self) -> Vec<Dispatch<'_>> {
        let mut out: Vec<Dispatch> = self.dispatches().filter(|d| d.req.card.is_none()).collect();
        out.sort_by_key(Dispatch::seq);
        out
    }

    /// The card attempt's last fix round, of those before `before_seq` when given
    /// (`_fix_round`).
    pub fn fix_round(
        &self,
        card: u32,
        attempt: i64,
        before_seq: Option<u64>,
    ) -> Option<&events::FixRound> {
        self.events.iter().rev().find_map(|e| match e {
            Event::FixRound(f)
                if is_card(f.card.as_ref(), card)
                    && f.attempt == Some(attempt)
                    && before_seq.is_none_or(|s| f.seq < s) =>
            {
                Some(f)
            }
            _ => None,
        })
    }

    /// The `unparked` event the card has not acted on yet (`_pending_unpark`): a card parked
    /// before it was cut keeps its note through the cut.
    pub fn pending_unpark(&self, card: u32) -> Option<&Unparked> {
        let mut last = None;
        for e in &self.events {
            if !is_card(e.card(), card) {
                continue;
            }
            match e {
                Event::Unparked(u) => last = Some(u),
                Event::DispatchRequested(_) | Event::Parked(_) => last = None,
                _ => {}
            }
        }
        last
    }

    /// The violations recorded, other than an implementer's leftovers (`_by(e) != "implementer"`),
    /// a difference from the run's copy no dispatch is charged with (`unattributed`, H4) and a
    /// Claude worker's own Git change kept at its handback (`kept`, G5): none of those voids.
    pub fn check_violations(&self) -> impl Iterator<Item = &events::Violation> {
        self.violations().filter(|v| {
            !matches!(
                by(v),
                "implementer" | super::violations::UNATTRIBUTED | super::violations::KEPT
            )
        })
    }

    /// The integrate dispatch `d` is, or that `d` answers or continues, through any chain
    /// (`_integrate_origin`).
    pub fn integrate_origin<'l>(&'l self, d: Option<Dispatch<'l>>) -> Option<Dispatch<'l>> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut d = d;
        while let Some(x) = d {
            if seen.contains(x.id()) {
                break;
            }
            if x.kind() == "integrate" {
                return Some(x);
            }
            if !matches!(x.kind(), "answer" | "continue") {
                return None;
            }
            seen.insert(x.id().to_string());
            let next = given(&x.req.continues)
                .cloned()
                .filter(|s| !s.is_empty())
                .or_else(|| x.req.resumes.clone().filter(|s| !s.is_empty()))
                .unwrap_or_default();
            d = self.dispatch(Some(&next));
        }
        None
    }

    /// The last integration recorded for card `card` (E4), open or resolved.
    pub fn integration(&self, card: u32) -> Option<&events::IntegrationRecorded> {
        self.events.iter().rev().find_map(|e| match e {
            Event::IntegrationRecorded(i) if is_card(i.card.as_ref(), card) => Some(i),
            _ => None,
        })
    }

    /// The integration open for card `card`: the last one recorded for it, unless it is
    /// resolved.
    pub fn open_integration(&self, card: u32) -> Option<&events::IntegrationRecorded> {
        let last = self.integration(card)?;
        self.integration_resolved(last.id.as_deref()?)
            .is_none()
            .then_some(last)
    }

    /// The integration dispatch `d` works on: the one recorded for its card that was open when
    /// `d`, an implementer-side dispatch, was requested. So an integrate, and an answer or a
    /// continuation of one, and any other implementer-side step requested while it is open.
    pub fn integration_of(&self, d: &Dispatch) -> Option<&events::IntegrationRecorded> {
        if !super::protocol::IMPLEMENTER_KINDS.contains(&d.kind()) {
            return None;
        }
        let card = d.req.card.as_ref()?;
        let last = self.events.iter().rev().find_map(|e| match e {
            Event::IntegrationRecorded(i) if i.card.as_ref() == Some(card) && i.seq < d.seq() => {
                Some(i)
            }
            _ => None,
        })?;
        let resolved_before = self
            .integration_resolved(last.id.as_deref()?)
            .is_some_and(|r| r.seq < d.seq());
        (!resolved_before).then_some(last)
    }

    /// The `integration_resolved` of integration `id`.
    pub fn integration_resolved(&self, id: &str) -> Option<&events::IntegrationResolved> {
        integration_resolved(&self.events, id)
    }

    /// What the last handback of integration `id` left open (`integration_open`).
    pub fn integration_left_open(&self, id: &str) -> Option<&events::IntegrationOpen> {
        integration_left_open(&self.events, id)
    }

    /// The unverifiable conflict integration `id` waits on (`integration_unverifiable`).
    pub fn integration_unverifiable(&self, id: &str) -> Option<&events::IntegrationOpen> {
        integration_unverifiable(&self.events, id)
    }

    /// The operator's acknowledgment of the tree integration `id` waits on
    /// (`integration_acknowledged`).
    pub fn integration_acknowledged(&self, id: &str) -> Option<&events::Acknowledged> {
        integration_acknowledged(&self.events, id)
    }

    /// Whether the replay of integration `id` has to be written (again): it never was, or
    /// its card's checkout was kept and put back since. That is a violation of the card's own
    /// `restored` (a void, an operation or leftovers cleared: `puts_back`), or the operator's
    /// acknowledgment of a blocked dispatch of the integration (ruling 4), which puts the
    /// checkout back at the run tip whether or not it found anything to save. A worker's own
    /// commits kept at its handback (`kept`, G5) leave the files as they are, and what another
    /// card's violation put back was not this checkout.
    pub fn needs_replay(&self, id: &str) -> bool {
        let events = &self.events;
        let written = events.iter().rev().find_map(|e| match e {
            Event::ReplayWritten(w) if w.id.as_deref() == Some(id) => Some((w.seq, &w.card)),
            _ => None,
        });
        let Some((written, card)) = written else {
            return true;
        };
        events
            .iter()
            .filter(|e| e.seq() > written)
            .any(|e| match e {
                Event::Violation(v) => {
                    v.stage.as_deref() == Some("restored")
                        && card.as_ref().is_some_and(|c| puts_back(events, v, c))
                }
                Event::Acknowledged(a) => self
                    .dispatch(given(&a.dispatch_id).map(String::as_str))
                    .and_then(|d| self.integration_of(&d))
                    .is_some_and(|i| i.id.as_deref() == Some(id)),
                _ => false,
            })
    }

    /// Every violation event.
    pub fn violations(&self) -> impl Iterator<Item = &events::Violation> {
        self.events.iter().filter_map(|e| match e {
            Event::Violation(v) => Some(v),
            _ => None,
        })
    }

    /// The dispatches whose result a check violation voided (`_voided`).
    pub fn voided(&self) -> HashSet<String> {
        self.check_violations()
            .filter_map(|v| given(&v.dispatch_id).filter(|id| !id.is_empty()).cloned())
            .collect()
    }

    /// Implementer dispatches that left a Git operation in progress: they count as BLOCKED
    /// (environment) (`_broken_dispatches`).
    pub fn broken_dispatches(&self) -> HashSet<String> {
        self.violations()
            .filter(|v| {
                by(v) == "implementer"
                    && v.stage.as_deref() == Some("found")
                    && given(&v.operation).is_some_and(|op| !op.is_empty())
            })
            .filter_map(|v| given(&v.after_dispatch).filter(|d| !d.is_empty()).cloned())
            .collect()
    }

    /// The implementer leftovers recorded `found` and not yet `restored` (`_finish_leftovers`'s
    /// pending list).
    pub fn pending_leftovers(&self) -> Vec<&events::Violation> {
        let restored: HashSet<Option<i64>> = self
            .violations()
            .filter(|v| by(v) == "implementer" && v.stage.as_deref() == Some("restored"))
            .map(|v| v.n)
            .collect();
        self.violations()
            .filter(|v| {
                by(v) == "implementer"
                    && v.stage.as_deref() == Some("found")
                    && !restored.contains(&v.n)
            })
            .collect()
    }

    /// The seq of the latest ending a `resumed` followed, 0 when none (`_reopened_since`):
    /// failures recorded before it are retried; a relaunch without an ending keeps them.
    pub fn reopened_since(&self) -> u64 {
        let (mut since, mut ending) = (0, None);
        for e in &self.events {
            match e {
                Event::Outcome(o) => ending = Some(o.seq),
                Event::Resumed(_) => {
                    if let Some(seq) = ending {
                        since = seq;
                    }
                }
                _ => {}
            }
        }
        since
    }

    /// The seq of the latest `resumed`, 0 when the run was never relaunched
    /// (`_latest_resumed`).
    pub fn latest_resumed(&self) -> u64 {
        self.events
            .iter()
            .filter_map(|e| match e {
                Event::Resumed(r) => Some(r.seq),
                _ => None,
            })
            .max()
            .unwrap_or(0)
    }

    /// Whether the dispatch's Claude worker (or, for a Codex route, its proxy) died with an
    /// earlier supervisor session (`_gone`, P9): requested or started before the latest
    /// relaunch, or its start recorded by reconciliation.
    pub fn gone(&self, d: &Dispatch) -> bool {
        let since = self.latest_resumed();
        match d.started {
            None => d.req.seq < since,
            Some(s) => given(&s.reconciled).copied().unwrap_or(false) || s.seq < since,
        }
    }

    /// Whether a relaunch has not been reconciled yet (`_needs_reconcile`).
    pub fn needs_reconcile(&self) -> bool {
        let since = self.latest_resumed();
        since > 0
            && !self.events.iter().any(|e| {
                matches!(e, Event::Reconciled(r)
                    if r.found.is_some() && given(&r.resumed_seq) == Some(&(since as i64)))
            })
    }

    /// The dispatches the run waits on (`_open_dispatches`): each card's current dispatch while
    /// the card has work open and the dispatch no result, and the latest run-level one while it
    /// has no result; by request.
    pub fn open_dispatches(&self, cards: &BTreeMap<u32, CardState>) -> Vec<Dispatch<'_>> {
        let mut out: Vec<Dispatch> = cards
            .values()
            .filter(|c| active(c.state))
            .filter_map(|c| {
                c.dispatch_id
                    .as_deref()
                    .and_then(|id| self.dispatch(Some(id)))
            })
            .filter(|d| d.result.is_none())
            .collect();
        if let Some(last) = self.run_dispatches().pop()
            && last.result.is_none()
        {
            out.push(last);
        }
        out.sort_by_key(Dispatch::seq);
        out
    }

    /// Whether the operator's cancel is recorded (`cancelled`).
    pub fn cancelled(&self) -> bool {
        self.events.iter().any(|e| matches!(e, Event::Cancelled(_)))
    }

    /// Whether a pause is recorded since the latest relaunch.
    pub fn paused(&self) -> bool {
        let since = self.latest_resumed();
        self.events
            .iter()
            .any(|e| matches!(e, Event::Paused(p) if p.seq > since))
    }
}

/// The `integration_resolved` of integration `id`.
pub fn integration_resolved<'e>(
    events: &'e [Event],
    id: &str,
) -> Option<&'e events::IntegrationResolved> {
    events.iter().find_map(|e| match e {
        Event::IntegrationResolved(r) if r.id.as_deref() == Some(id) => Some(r),
        _ => None,
    })
}

/// What the last handback of integration `id` left open (`integration_open`).
pub fn integration_left_open<'e>(
    events: &'e [Event],
    id: &str,
) -> Option<&'e events::IntegrationOpen> {
    events.iter().rev().find_map(|e| match e {
        Event::IntegrationOpen(o) if o.id.as_deref() == Some(id) => Some(o),
        _ => None,
    })
}

/// The unverifiable conflict integration `id` waits on (D23): its last `integration_open`,
/// when it is the last word on the integration, nothing in it is refused or unreadable, and it
/// holds a conflict leadhand can't verify, with the candidate tree. It waits on the operator
/// whatever status the worker of that handback reported, and it is the one state in which
/// `acknowledge --integration` is taken, `status` shows the command, and the commit of the
/// acknowledged tree is the engine's next step (`next::step`).
pub fn integration_unverifiable<'e>(
    events: &'e [Event],
    id: &str,
) -> Option<&'e events::IntegrationOpen> {
    if integration_resolved(events, id).is_some() {
        return None;
    }
    let open = integration_left_open(events, id)?;
    let waits = open.tree.is_some()
        && open.unverifiable.as_ref().is_some_and(|u| !u.is_empty())
        && open.refused.as_ref().is_none_or(|r| r.is_empty())
        && given(&open.error).is_none();
    // A dispatch of the card requested since, or the replay written again, makes it stale:
    // that handback, not this one, is the integration's state. So does a violation of the
    // card's own found since: the checkout the tree was computed from is put back, and the
    // replay is due again (`Log::needs_replay`).
    let stale = events.iter().any(|e| {
        e.seq() > open.seq
            && match e {
                Event::DispatchRequested(d) => d.card == open.card,
                Event::ReplayWritten(w) => w.id.as_deref() == Some(id),
                Event::Violation(v) => open
                    .card
                    .as_ref()
                    .is_some_and(|card| puts_back(events, v, card)),
                _ => false,
            }
    });
    (waits && !stale).then_some(open)
}

/// Whether violation `v` keeps and puts back the checkout `card` works in: any but a worker's
/// own commits kept at its handback (`kept`, G5, which leaves the files as they are), when it
/// is the card's own. It is when it names the card, a dispatch of the card, or the card's
/// branch as the one the workspace was put back on; a record that names none of them (the
/// `restored` of an implementer's leftovers) is the card's when its `found` record is.
fn puts_back(events: &[Event], v: &events::Violation, card: &CardRef) -> bool {
    if by(v) == super::violations::KEPT {
        return false;
    }
    let names = |v: &events::Violation| -> Option<bool> {
        if let Some(named) = given(&v.card) {
            return Some(named == card);
        }
        let dispatch = [&v.dispatch_id, &v.after_dispatch]
            .into_iter()
            .find_map(|id| given(id).filter(|id| !id.is_empty()));
        if let Some(id) = dispatch {
            return Some(events.iter().any(|e| {
                matches!(e, Event::DispatchRequested(d)
                    if d.dispatch_id.as_deref() == Some(id.as_str())
                        && d.card.as_ref() == Some(card))
            }));
        }
        let branch = given(&v.expected_branch).filter(|b| !b.is_empty())?;
        Some(events.iter().any(|e| {
            matches!(e, Event::CardCut(k)
                if k.card.as_ref() == Some(card) && k.branch.as_ref() == Some(branch))
        }))
    };
    names(v)
        .or_else(|| {
            events.iter().find_map(|e| match e {
                Event::Violation(f)
                    if f.stage.as_deref() == Some("found") && by(f) == by(v) && f.n == v.n =>
                {
                    names(f)
                }
                _ => None,
            })
        })
        .unwrap_or(false)
}

/// The operator's acknowledgment integration `id` waits on (D27): the last one recorded for it
/// after its last `integration_open`. The tree it names was the candidate when it was given;
/// the commit computes the candidate again and is made only at that tree
/// (`integrate::commit_acknowledged`).
pub fn integration_acknowledged<'e>(
    events: &'e [Event],
    id: &str,
) -> Option<&'e events::Acknowledged> {
    let open = integration_unverifiable(events, id)?;
    events.iter().rev().find_map(|e| match e {
        Event::Acknowledged(a)
            if a.seq > open.seq && given(&a.integration_id).map(String::as_str) == Some(id) =>
        {
            Some(a)
        }
        _ => None,
    })
}

/// The integrations that wait on the operator's acknowledgment (D23, D27), in the order they
/// were recorded: each with the handback that left it open with a conflict leadhand can't
/// verify, the tree it names not acknowledged yet.
pub fn waiting_integrations(
    events: &[Event],
) -> Vec<(&events::IntegrationRecorded, &events::IntegrationOpen)> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::IntegrationRecorded(i) => Some(i),
            _ => None,
        })
        .filter_map(|i| {
            let id = i.id.as_deref()?;
            let open = integration_unverifiable(events, id)?;
            integration_acknowledged(events, id)
                .is_none()
                .then_some((i, open))
        })
        .collect()
}

/// The results of the dispatches whose Claude handback was blocked and not acknowledged yet
/// (`Log::unaccounted_handbacks`), in the order the dispatches were first requested: each
/// dispatch's first result after its request, with `source` `unaccounted`, of a dispatch the
/// operator has not acknowledged (D19, D27).
pub fn unaccounted_results(events: &[Event]) -> Vec<&ResultRecorded> {
    let acknowledged = acknowledged_dispatches(events);
    let mut order: Vec<&Option<String>> = Vec::new();
    let mut first: HashMap<&Option<String>, Option<&ResultRecorded>> = HashMap::new();
    for e in events {
        match e {
            Event::DispatchRequested(d) if !first.contains_key(&d.dispatch_id) => {
                first.insert(&d.dispatch_id, None);
                order.push(&d.dispatch_id);
            }
            Event::ResultRecorded(r) => {
                if let Some(slot @ None) = first.get_mut(&r.dispatch_id) {
                    *slot = Some(r);
                }
            }
            _ => {}
        }
    }
    order
        .into_iter()
        .filter_map(|id| first[id])
        .filter(|r| {
            r.source.as_deref() == Some(super::handback::UNACCOUNTED_SOURCE)
                && r.dispatch_id
                    .as_deref()
                    .is_none_or(|id| !acknowledged.contains(id))
        })
        .collect()
}

/// The dispatches the operator acknowledged after their block (`acknowledged`, D27).
pub fn acknowledged_dispatches(events: &[Event]) -> HashSet<&str> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Acknowledged(a) => given(&a.dispatch_id).map(String::as_str),
            _ => None,
        })
        .collect()
}

/// Who a violation was by (`_by`: `by`, else `check`).
pub fn by(v: &events::Violation) -> &str {
    v.by.as_deref().filter(|b| !b.is_empty()).unwrap_or("check")
}

/// The run-folder copy of the dispatch's report, or of its reply when it wrote no report
/// (`_report_copy`).
pub fn report_copy(d: &Dispatch) -> PyStr {
    let files = d.result.and_then(|r| r.files.as_ref());
    let get = |name: &str| {
        files
            .and_then(|f| f.get(&PyStr::from(name)))
            .filter(|p| !p.is_empty())
            .cloned()
    };
    get("report").or_else(|| get("reply")).unwrap_or_default()
}

/// Whether a card state is one with work open.
pub fn active(stage: CardStage) -> bool {
    ACTIVE_STATES.contains(&stage.as_str())
}

/// The card to work on (`engine._pick`, R31: one card in flight at a time): a card with open
/// work always comes first; then a card that was cut but not dispatched yet; then an unparked
/// card (it waits until nothing else is in flight); else the first pending card whose
/// dependencies are all accepted.
pub fn pick(run: &Run, log: &Log, cards: &BTreeMap<u32, CardState>) -> Result<Option<u32>> {
    let order = dependency_order(&run.deck)?;
    let state = |n: &u32| cards.get(n).map(|c| c.state);
    if let Some(n) = order.iter().find(|n| state(n).is_some_and(active)) {
        return Ok(Some(*n));
    }
    let cut: Vec<u32> = order
        .iter()
        .copied()
        .filter(|n| state(n) == Some(CardStage::Cut))
        .collect();
    if let Some(n) = cut.iter().find(|n| log.pending_unpark(**n).is_none()) {
        return Ok(Some(*n));
    }
    if let Some(n) = cut.first() {
        return Ok(Some(*n));
    }
    for n in &order {
        if state(n) != Some(CardStage::Pending) {
            continue;
        }
        let ready = run
            .card(*n)?
            .depends_on
            .iter()
            .all(|d| cards.get(d).is_none_or(|c| c.state == CardStage::Accepted));
        if ready {
            return Ok(Some(*n));
        }
    }
    Ok(None)
}

/// Each card's state, with why a card that is not accepted stopped: parked, or waiting on a
/// parked card (`engine._card_summary`).
pub fn card_summary(run: &Run, cards: &BTreeMap<u32, CardState>) -> Result<Vec<CardRow>> {
    fn waits_on(
        run: &Run,
        cards: &BTreeMap<u32, CardState>,
        n: u32,
        seen: &[u32],
    ) -> Result<Vec<u32>> {
        let mut parked = Vec::new();
        for d in &run.card(n)?.depends_on {
            let Some(c) = cards.get(d) else { continue };
            if seen.contains(d) {
                continue;
            }
            if c.state == CardStage::Parked {
                parked.push(*d);
            } else if c.state != CardStage::Accepted {
                let mut deeper = seen.to_vec();
                deeper.push(n);
                parked.extend(waits_on(run, cards, *d, &deeper)?);
            }
        }
        parked.sort_unstable();
        parked.dedup();
        Ok(parked)
    }

    let mut out = Vec::new();
    for n in dependency_order(&run.deck)? {
        let Some(c) = cards.get(&n) else { continue };
        let reason = match c.state {
            CardStage::Accepted => PyStr::default(),
            CardStage::Parked => c
                .park_reason
                .clone()
                .filter(|r| !r.is_empty())
                .unwrap_or_else(|| "no reason recorded".into()),
            _ => {
                let blockers = waits_on(run, cards, n, &[])?;
                if blockers.is_empty() {
                    "waits on its dependencies".into()
                } else {
                    let names: Vec<String> = blockers.iter().map(u32::to_string).collect();
                    let s = if blockers.len() > 1 { "s" } else { "" };
                    format!("waits on parked card{s} {}", names.join(", ")).into()
                }
            }
        };
        out.push(CardRow {
            card: n,
            state: c.state.as_str(),
            reason,
        });
    }
    Ok(out)
}

/// `$CLAUDE_CODE_SESSION_ID`, stripped; `None` when unset or blank.
pub(crate) fn session_env() -> Option<PyStr> {
    let sid = std::env::var_os("CLAUDE_CODE_SESSION_ID")?;
    Some(strip_pystr(&PyStr::from_os(&sid))).filter(|s| !s.is_empty())
}

/// The supervisor session making this call: `CLAUDE_CODE_SESSION_ID`, else the last one
/// `run.json` recorded (`_current_session`).
pub(crate) fn current_session(run: &Run) -> Option<PyStr> {
    if let Some(sid) = session_env() {
        return Some(sid);
    }
    let meta = crate::dispatch::read_json_object(&run.paths.run_json).ok()??;
    crate::dispatch::field::<Vec<PyStr>>(&meta, "supervisor_sessions")?.pop()
}

/// The branch a dispatch works on (`_work_branch`): its card branch, the final fix branch for
/// a fix wave's implementer, else the run branch. The Codex runner commits implementer work
/// there (R39).
pub(crate) fn work_branch(
    run: &Run,
    cards: &BTreeMap<u32, CardState>,
    d: &Dispatch,
) -> Result<PyStr> {
    let Some(card) = &d.req.card else {
        return Ok(if d.kind() == "final_fix" {
            final_branch(run)
        } else {
            run.branch.clone()
        });
    };
    let c = card_state(cards, Some(card))?;
    Ok(c.branch
        .clone()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| card_branch_name(&run.branch, &card.text().lossy())))
}

/// `refs/heads/<branch>`.
pub fn heads(branch: &PyStr) -> PyStr {
    let mut name = PyStr::from("refs/heads/");
    name.push(branch);
    name
}

/// `OsStr::new`, for the words of a command line.
pub(super) fn os(s: &str) -> &OsStr {
    OsStr::new(s)
}

/// The card's branch as the run records it, else the name it is cut under
/// (`c.branch or card_branch_name(ctx.branch, n)`).
pub fn card_branch(run: &Run, c: &CardState) -> PyStr {
    c.branch
        .clone()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| card_branch_name(&run.branch, &c.number.to_string()))
}

/// The fix waves' branch, `<run branch>--card-final` (`_final_branch`).
pub fn final_branch(run: &Run) -> PyStr {
    card_branch_name(&run.branch, FINAL)
}

/// The fix waves' `card`, `"final"`, as their events record it.
pub fn final_card() -> CardRef {
    CardRef::Text(FINAL.into())
}

/// A commit's first 12 characters, as messages and reports show it (`sha[:12]`).
pub fn short_sha(sha: &str) -> String {
    sha.chars().take(12).collect()
}

/// Whether an event's `card` is the fix waves' (`e.get("card") == FINAL`).
pub fn is_final(card: Option<&CardRef>) -> bool {
    matches!(card, Some(CardRef::Text(t)) if t.as_wtf8() == FINAL.as_bytes())
}

/// The accepted deck cards, in dependency order (`_accepted_cards`).
pub fn accepted_cards<'r>(run: &'r Run, cards: &BTreeMap<u32, CardState>) -> Result<Vec<&'r Card>> {
    let mut out = Vec::new();
    for n in dependency_order(&run.deck)? {
        if cards
            .get(&n)
            .is_some_and(|c| c.state == CardStage::Accepted)
        {
            out.push(run.card(n)?);
        }
    }
    Ok(out)
}

/// The state of the card an event or command names (`engine._card_state`).
pub(crate) fn card_state<'c>(
    cards: &'c BTreeMap<u32, CardState>,
    card: Option<&CardRef>,
) -> Result<&'c CardState> {
    let shown = || match card {
        None => "None".to_string(),
        Some(CardRef::Number(n)) => n.to_string(),
        Some(CardRef::Text(t)) => t.repr(),
    };
    let Some(n) = card.and_then(CardRef::number) else {
        return Err(Error::msg(format!("not a card number: {}", shown())));
    };
    u32::try_from(n)
        .ok()
        .and_then(|n| cards.get(&n))
        .ok_or_else(|| Error::msg(format!("no card {n} in the deck")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::COPY_MISSING;
    use crate::git::fixture::Fixture;

    const RUN_ID: &str = "0123456789ab";
    const DECK: &str = "# Deck: Demo deck\nSource: docs/plan.md\nBase: main @ BASE\n\
        Branch: leadhand/demo\nBuild: true\nTest: true\n\n\
        ## Card 1: Card number 1\n- Role: implementer\n- Hard: no\n- Risk: low\n\
        - Depends on: none\n- Allowed paths: src/, tests/\n\
        - Done when: the card's file exists and the tests pass\n- Stop if: the design has to change\n";

    /// A run of a fresh repository, its run.json holding the run ID and, when `recorded`, the
    /// repository's common folder; that folder.
    fn run(f: &Fixture, recorded: bool) -> (Run, PathBuf) {
        let repo = f.make_repo("repo");
        let common = repo.join(".git");
        let sha = f.git(&repo, &["rev-parse", "HEAD"]);
        let root = f.root().join("runs").join("demo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("deck.md"), DECK.replace("BASE", &sha)).unwrap();
        let user = f.root().join("user.toml");
        std::fs::write(&user, "").unwrap();
        let mut meta = serde_json::json!({ "run_id": RUN_ID });
        if recorded {
            meta["git_common"] = common.to_str().unwrap().into();
        }
        let paths = run_paths(&root);
        let run = Run {
            deck: parse_deck(&paths.deck).unwrap(),
            config: crate::config::load_config_from(&repo, &user).unwrap(),
            root,
            paths,
            meta: serde_json::from_str(&meta.to_string()).unwrap(),
            run_id: Some(RUN_ID.into()),
            ws: repo.join(".worktrees").join("demo"),
            repo,
            branch: "leadhand/demo".into(),
            base_sha: sha,
            worktree: WorktreeCheck::default(),
        };
        (run, common)
    }

    #[test]
    fn a_run_without_its_copy_names_the_missing_copy() {
        let f = Fixture::new();
        let (run, common) = run(&f, true);
        let path = common.join("leadhand").join(RUN_ID);
        let e = run.copy().unwrap_err();
        assert_eq!(e.message, format!("{COPY_MISSING}: {}", path.display()));
        assert!(
            e.message
                .starts_with("leadhand's copy of this run's commits is missing: ")
        );
        Copy::create(&common, RUN_ID, &run.base_sha).unwrap();
        assert!(run.copy().unwrap().has(&run.base_sha));
    }

    #[test]
    fn a_run_that_recorded_no_common_folder_has_no_copy() {
        let f = Fixture::new();
        let (run, common) = run(&f, false);
        let e = run.copy().unwrap_err();
        assert_eq!(
            e.message,
            "run.json: no recorded git_common; start a new run"
        );
        assert!(!common.join("leadhand").exists());
    }
}
