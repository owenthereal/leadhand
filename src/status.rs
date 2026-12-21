//! `leadhand status` (the Python `status` module): what the operator sees while a run is going,
//! built from the event log (the source of truth), and the `status.json` each checkpoint writes.
//!
//! Reading never fails on a live or crashed run: a log line that cannot be read is skipped
//! and reported as an attention line, and a missing file is an empty log. Every text a run
//! carries (paths, refs, park reasons) stays lossless (`PyStr`) into `--json` and
//! `status.json`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{ErrorKind, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::cli::human;
use crate::config;
use crate::deck;
use crate::engine::cards::short_sha;
use crate::engine::next::is_instruction_path;
use crate::engine::start::RefsAtStart;
use crate::error::{Error, Failure, Result};
use crate::git::cards::{changed_paths, outside_refs};
use crate::git::{Copy as RunCopy, Git, Tree};
use crate::launch::history::{self, GuardMode};
use crate::paths::{shown, shown_absolute};
use crate::pytext::{pure_path, py_fixed};
use crate::runsel;
use crate::state::events::{self, given};
use crate::state::{
    AttemptRecord, CardRef, CardStage, CardState, Event, RunMeta, RunPaths, decode_event,
    fold_cards, read_run_meta, run_paths, utc_now,
};
use crate::store;
use crate::testing;
use crate::usage::{self, Charge, Meter, codex_meter};
use crate::wire::{self, PyMap, PyStr, RawLine};

/// The Codex meter reading taken when a run's first status is written: the run's "before".
pub const METER_START: &str = "meter-start.json";

const IMPLEMENTER_VERBS: [(&str, &str); 6] = [
    ("implement", "Implementing"),
    ("continue", "Continuing"),
    ("fix", "Fixing"),
    ("answer", "Answering a question on"),
    ("integrate", "Integrating"),
    ("conflict", "Resolving conflicts on"),
];
const CHECK_VERBS: [(&str, &str); 3] = [
    ("review", "Reviewing"),
    ("rereview", "Re-reviewing"),
    ("verify", "Verifying"),
];
const STATE_VERBS: [(CardStage, &str); 9] = [
    (CardStage::Cut, "Starting"),
    (CardStage::Integrating, "Integrating"),
    (CardStage::Accepting, "Accepting"),
    (CardStage::Reviewed, "Processing the review of"),
    (CardStage::Fixing, "Fixing"),
    (CardStage::Reviewing, "Reviewing"),
    (CardStage::Requested, "Starting"),
    (CardStage::Started, "Working on"),
    (CardStage::Reported, "Processing the result of"),
];
const IDLE_STATES: [CardStage; 3] = [CardStage::Pending, CardStage::Accepted, CardStage::Parked];

fn verb<K: PartialEq + Copy>(table: &[(K, &'static str)], key: K) -> Option<&'static str> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// `a` then `b`, joined losslessly.
fn cat(a: &str, b: &PyStr) -> PyStr {
    let mut out = PyStr::from(a);
    out.push(b);
    out
}

// --------------------------------------------------------------------------
// Tolerant reading

/// Each non-blank whole line of a run log, read under the state lock, with its number and the
/// raw JSON object it holds (`None` for a line that is not one). A log that cannot be read
/// adds `<label> could not be read: …`; a missing one is empty.
fn whole_lines(
    paths: &RunPaths,
    file: &Path,
    label: &str,
    problems: &mut Vec<PyStr>,
) -> Vec<(usize, Option<RawLine>)> {
    if !paths.root.is_dir() {
        return Vec::new();
    }
    let could_not = |why: PyStr| cat(&format!("{label} could not be read: "), &why);
    let raw = {
        let _lock = match store::try_state_lock(&paths.root) {
            Ok(lock) => lock,
            Err(failure) => {
                problems.push(could_not(failure.text));
                return Vec::new();
            }
        };
        match std::fs::read(file) {
            Ok(raw) => raw,
            Err(e) if e.kind() == ErrorKind::NotFound => return Vec::new(),
            Err(e) => {
                problems.push(could_not(Failure::io(file, e).text));
                return Vec::new();
            }
        }
    };
    let mut lines: Vec<&[u8]> = raw.split(|b| *b == b'\n').collect();
    lines.pop(); // after the last newline: empty, or a line still being written
    lines
        .into_iter()
        .enumerate()
        // `bytes.strip()` whitespace: a line of nothing else is no record.
        .filter(|(_, line)| {
            !line
                .iter()
                .all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c))
        })
        .map(|(i, line)| (i + 1, json_object(line)))
        .collect()
}

/// The line as a raw JSON object, as `json.loads` reads one.
fn json_object(line: &[u8]) -> Option<RawLine> {
    let text = std::str::from_utf8(line).ok()?;
    let raw = RawValue::from_string(text.trim_matches([' ', '\t', '\n', '\r']).to_owned()).ok()?;
    raw.get().starts_with('{').then_some(raw)
}

/// The events, tolerantly: each unreadable line adds `event log has an unreadable line at
/// seq <n>/line <m>`, `n` following the last `seq` read.
fn read_event_log(paths: &RunPaths, problems: &mut Vec<PyStr>) -> Vec<Event> {
    #[derive(Deserialize)]
    struct Seq {
        seq: Option<i64>,
    }
    let mut out = Vec::new();
    let mut last_seq: i64 = 0;
    for (number, raw) in whole_lines(paths, &paths.events, "event log", problems) {
        let seq = raw
            .as_ref()
            .and_then(|r| serde_json::from_str::<Seq>(r.get()).ok())
            .and_then(|s| s.seq);
        match raw.map(decode_event) {
            Some(Ok((event, _))) => out.push(event),
            _ => problems.push(PyStr::from(format!(
                "event log has an unreadable line at seq {}/line {number}",
                last_seq + 1
            ))),
        }
        if let Some(seq) = seq {
            last_seq = seq;
        }
    }
    out
}

/// A log of typed records, tolerantly: each line that is not one adds `<label> has an
/// unreadable line <n>`.
fn read_log<T: serde::de::DeserializeOwned>(
    paths: &RunPaths,
    file: &Path,
    label: &str,
    problems: &mut Vec<PyStr>,
) -> Vec<T> {
    let mut out = Vec::new();
    for (number, raw) in whole_lines(paths, file, label, problems) {
        match raw.and_then(|r| serde_json::from_str::<T>(r.get()).ok()) {
            Some(record) => out.push(record),
            None => problems.push(PyStr::from(format!(
                "{label} has an unreadable line {number}"
            ))),
        }
    }
    out
}

/// The charges, tolerantly: a line that is not JSON is an unreadable line, then each JSON
/// object that is not a charge an unreadable record (the Python's two passes, in its order).
fn read_charge_log(paths: &RunPaths, problems: &mut Vec<PyStr>) -> Vec<Charge> {
    let mut records = Vec::new();
    for (number, raw) in whole_lines(paths, &paths.charges, "charge log", problems) {
        match raw {
            Some(raw) => records.push(raw),
            None => problems.push(PyStr::from(format!(
                "charge log has an unreadable line {number}"
            ))),
        }
    }
    let mut out = Vec::new();
    for raw in records {
        match serde_json::from_str::<Charge>(raw.get()) {
            Ok(charge) => out.push(charge),
            Err(_) => problems.push("charge log has an unreadable record".into()),
        }
    }
    out
}

/// Everything the run directory holds, read once and tolerantly (`status.Snapshot`).
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub root: PathBuf,
    pub paths: RunPaths,
    pub meta: RunMeta,
    /// The deck's title, or the run directory's name when the deck does not load.
    pub title: PyStr,
    pub numbers: Vec<u32>,
    pub titles: BTreeMap<u32, String>,
    pub events: Vec<Event>,
    pub attempts: Vec<AttemptRecord>,
    pub charges: Vec<Charge>,
    /// The run guard's refusals, as `guard/denials.jsonl` logs them (C11), in order.
    pub denials: Vec<Denial>,
    pub cards: BTreeMap<u32, CardState>,
    pub problems: Vec<PyStr>,
}

/// One refusal of the run guard's, as its line in `guard/denials.jsonl` gives it: the rule
/// and the reason; the rest of the line is the hook's record alone.
#[derive(Clone, Debug, Deserialize)]
pub struct Denial {
    pub rule: PyStr,
    pub reason: PyStr,
}

/// The run guard's refusals by rule, in the order each rule first refused a call: how many,
/// and the first one's reason.
pub fn denials_by_rule(denials: &[Denial]) -> PyMap<(u64, PyStr)> {
    let mut out: PyMap<(u64, PyStr)> = PyMap::default();
    for d in denials {
        out.entry(&d.rule, || {
            // Older hooks appended the literal assignment. A report can outlive the
            // protected refusal log, so keep just its explanation.
            let reason = if d.rule.as_wtf8() == crate::guard::rule::WORKER_BASH_PUBLISH.as_bytes()
                && d.reason.starts_with(crate::guard::rules::ENV_ALIAS)
            {
                crate::guard::rules::ENV_ALIAS.into()
            } else {
                d.reason.clone()
            };
            (0, reason)
        })
        .0 += 1;
    }
    out
}

/// `status`'s attention line that counts the run guard's refusals, by rule; `None` without
/// one.
pub fn denials_line(denials: &[Denial]) -> Option<PyStr> {
    if denials.is_empty() {
        return None;
    }
    let calls = if denials.len() == 1 { "call" } else { "calls" };
    let mut line = PyStr::from(format!(
        "The run guard refused {} {calls}; guard/denials.jsonl has each, by rule: ",
        denials.len()
    ));
    for (i, (rule, (count, _))) in denials_by_rule(denials).0.iter().enumerate() {
        if i > 0 {
            line.push_str(", ");
        }
        line.push(rule);
        line.push_str(&format!(" {count}"));
    }
    Some(line)
}

impl Snapshot {
    /// The run's last outcome, unless a relaunch (`resumed`) came after it.
    pub fn outcome(&self) -> Option<&events::Outcome> {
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
}

/// The run directory `run_dir`, read (`status.load`).
pub fn load(run_dir: &Path) -> Snapshot {
    let paths = run_paths(run_dir);
    let root = paths.root.clone();
    let mut problems = Vec::new();
    let meta = read_run_meta(&paths).unwrap_or_else(|_| {
        problems.push("run.json is missing or unreadable".into());
        RunMeta::default()
    });
    let events = read_event_log(&paths, &mut problems);
    let attempts = read_log(&paths, &paths.attempts, "attempt log", &mut problems);
    let charges = read_charge_log(&paths, &mut problems);
    let denials = read_log(
        &paths,
        &paths.guard_denials,
        "the run guard's refusal log",
        &mut problems,
    );
    let (title, numbers, titles) = match deck::parse_deck(&paths.deck) {
        Ok(deck) => (
            PyStr::from(deck.title.as_str()),
            deck.cards.iter().map(|c| c.number).collect(),
            deck.cards
                .iter()
                .map(|c| (c.number, c.title.clone()))
                .collect(),
        ),
        Err(failure) => {
            let mut numbers: Vec<u32> = events
                .iter()
                .filter_map(|e| match e.card() {
                    Some(CardRef::Number(n)) => u32::try_from(*n).ok(),
                    _ => None,
                })
                .collect();
            numbers.sort_unstable();
            numbers.dedup();
            problems.push(cat("deck is missing or unreadable: ", &failure.text));
            let name = PyStr::from_os(shown(&root).file_name().unwrap_or_default());
            (name, numbers, BTreeMap::new())
        }
    };
    let cards = fold_cards(&events, &numbers);
    Snapshot {
        root,
        paths,
        meta,
        title,
        numbers,
        titles,
        events,
        attempts,
        charges,
        denials,
        cards,
        problems,
    }
}

// --------------------------------------------------------------------------
// The Codex meter

/// The meter reading kept when the run's first status was written (`status.read_meter_start`).
pub fn read_meter_start(root: &Path) -> Meter {
    std::fs::read(root.join(METER_START))
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

// --------------------------------------------------------------------------
// Usage

/// One row of usage per role or vendor.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageRow {
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    pub estimated_usd: Option<f64>,
    pub unknown_charges: u64,
}

/// The run's usage: totals from the charge log (the source of truth), each charge priced by
/// its own model (`status.usage_summary`).
#[derive(Clone, Debug, PartialEq)]
pub struct UsageSummary {
    pub estimated_usd: Option<f64>,
    pub unknown_attempts: usize,
    pub by_role: PyMap<UsageRow>,
    pub by_vendor: PyMap<UsageRow>,
    pub undercounted_attempts: usize,
    pub codex_meter: Meter,
}

/// `claude` for Claude charges, `codex` for every other source.
pub fn vendor_of(source: &str) -> &'static str {
    if source == "claude" {
        "claude"
    } else {
        "codex"
    }
}

/// The run's prices: its configuration's, or none when it does not load.
fn run_prices(snap: &Snapshot) -> Vec<(String, config::Prices)> {
    let Some(repo) = snap.meta.repo.as_ref().and_then(|r| r.to_os().ok()) else {
        return Vec::new();
    };
    config::load_run_config(&snap.root, Path::new(&repo))
        .map(|c| c.prices)
        .unwrap_or_default()
}

/// `round(x, 6)`.
fn round6(x: f64) -> f64 {
    py_fixed(x, 6).parse().unwrap_or(x)
}

/// The run's usage; the Codex meter is read from `sessions_dir` unless `meter` is given.
pub fn usage_summary(snap: &Snapshot, sessions_dir: &Path, meter: Option<Meter>) -> UsageSummary {
    let prices = run_prices(snap);
    let mut by_role: PyMap<UsageRow> = PyMap::default();
    let mut by_vendor: PyMap<UsageRow> = PyMap::default();
    let mut total = 0.0;
    let mut priced_any = false;
    let mut incomplete: HashSet<&str> = HashSet::new();
    for c in &snap.charges {
        let u = &c.usage;
        let has_model = u.model.as_ref().is_some_and(|m| !m.is_empty())
            || u.by_model.as_ref().is_some_and(|b| !b.is_empty());
        let cost = if u.known && has_model {
            usage::estimate_cost(u, u.model.as_ref(), &prices)
        } else {
            None
        };
        for (table, key) in [
            (&mut by_role, c.role.as_str()),
            (&mut by_vendor, vendor_of(&c.source)),
        ] {
            let row = table.entry(&PyStr::from(key), UsageRow::default);
            row.input += u.tokens.input;
            row.output += u.tokens.output;
            row.cached += u.tokens.cached;
            if !u.known {
                row.unknown_charges += 1;
            }
            if let Some(cost) = cost {
                row.estimated_usd = Some(row.estimated_usd.unwrap_or(0.0) + cost);
            }
        }
        if let Some(cost) = cost {
            total += cost;
            priced_any = true;
        }
        if c.possibly_incomplete {
            incomplete.insert(&c.dispatch_id);
        }
    }
    let mut unknown: HashSet<(Option<&str>, Option<&str>)> = snap
        .attempts
        .iter()
        .filter(|a| a.usage_known == Some(false))
        .map(|a| (a.dispatch.as_deref(), a.role.as_deref()))
        .collect();
    unknown.extend(
        snap.charges
            .iter()
            .filter(|c| !c.usage.known)
            .map(|c| (Some(c.dispatch_id.as_str()), Some(c.role.as_str()))),
    );
    UsageSummary {
        estimated_usd: priced_any.then(|| round6(total)),
        unknown_attempts: unknown.len(),
        by_role,
        by_vendor,
        undercounted_attempts: incomplete.len(),
        codex_meter: meter.unwrap_or_else(|| codex_meter(sessions_dir)),
    }
}

// --------------------------------------------------------------------------
// Status

/// What `status --json` prints and each checkpoint writes to `status.json` (contract item 4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub run_id: String,
    pub deck: PyStr,
    pub state: String,
    /// The run's launch mode as `history::shown_mode` gives it (D2): `off` for a run a leadhand
    /// before 0.4.0 started, and once any launch was unguarded (D17); else `on` once a launch is
    /// recorded. Left out while a marked run has no launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard: Option<String>,
    pub headline: PyStr,
    pub activity: String,
    pub progress: Progress,
    pub attention: Vec<PyStr>,
    /// The run guard's refusals, counted by rule (C11). Left out when it refused nothing.
    #[serde(default, skip_serializing_if = "PyMap::is_empty")]
    pub denials: PyMap<u64>,
    pub cards: Vec<CardRow>,
    pub usage: StatusUsage,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub accepted: usize,
    pub total: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CardRow {
    pub number: u32,
    pub title: String,
    pub state: String,
    pub attempt: i64,
    pub route: String,
    pub note: PyStr,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatusUsage {
    pub estimated_usd: Option<f64>,
    pub unknown_attempts: usize,
    pub by_role: PyMap<UsageRow>,
    pub codex_meter: Meter,
}

/// One attention line per recorded violation, with the ref that holds the preserved work
/// (`status.violation_lines`).
pub fn violation_lines(events: &[Event]) -> Vec<PyStr> {
    let mut out = Vec::new();
    for e in events {
        let Event::Violation(v) = e else { continue };
        if v.stage.as_deref() != Some("found") {
            continue;
        }
        let who = [given(&v.dispatch_kind), v.by.as_ref()]
            .into_iter()
            .flatten()
            .find(|w| !w.is_empty())
            .map_or("worker", String::as_str);
        let mut line = PyStr::from(format!("Violation by a {who} worker"));
        if let Some(card) = given(&v.card) {
            line.push_str(" on card ");
            line.push(&card.text());
        }
        let mut refs = v
            .r#ref
            .iter()
            .chain(given(&v.preserved).into_iter().flat_map(PyMap::values));
        let found = refs.find(|r| !r.is_empty()).cloned();
        let moved = shared_ref_moves(v);
        let place = found.clone().unwrap_or_else(|| "no ref recorded".into());
        let dispatch = [given(&v.dispatch_id), given(&v.after_dispatch)]
            .into_iter()
            .flatten()
            .find(|d| !d.is_empty())
            .map_or("unknown", String::as_str);
        // What a blocked dispatch's worker left, saved when the operator acknowledged it
        // (D27), known by its mark: never committed.
        if crate::engine::violations::is_acknowledged_save(v) {
            let mut line = PyStr::from(format!("Edits of the {who} worker of dispatch {dispatch}"));
            if let Some(card) = given(&v.card) {
                line.push_str(" on card ");
                line.push(&card.text());
            }
            line.push_str(", whose block the operator acknowledged: saved at ");
            line.push(&place);
            line.push_str(", never committed — next: inspect ");
            line.push(&place);
            out.push(line);
            continue;
        }
        // H4 where no dispatch hands the tree back (spec 1.8): put back from the run's copy,
        // never kept, voiding nothing.
        if v.by.as_deref() == Some(crate::engine::violations::UNATTRIBUTED) {
            out.push(unattributed_line(v));
            continue;
        }
        // A Claude worker's own Git changes, kept at its handback (G5), void nothing.
        let kept = v.by.as_deref() == Some(crate::engine::violations::KEPT);
        line.push_str(&format!(" (dispatch {dispatch}): "));
        if found.is_none() && !moved.is_empty() {
            // Only refs outside the run moved (D21): nothing of the workspace was kept.
            line.push_str(
                "refs outside the run moved during its attempt, each kept as found — next: \
                 check whether you intended them",
            );
            out.push(listed_under(line, moved));
            continue;
        }
        line.push_str(if kept {
            "its own commits and staged changes were kept at "
        } else {
            "its changes were preserved at "
        });
        line.push(&place);
        // What of it leadhand's commit didn't take is only on the kept ref (B-M5).
        let left = if kept {
            kept_only(events, v)
        } else {
            Vec::new()
        };
        if kept {
            line.push_str(" and undone; the attempt went on, its work re-committed by leadhand");
        }
        if !left.is_empty() {
            line.push_str(
                " but for each path below, which leadhand's commit didn't take and is kept only \
                 there",
            );
        }
        line.push_str(" — next: inspect ");
        line.push(&place);
        if !moved.is_empty() {
            line.push_str(
                "; refs outside the run moved during its attempt too, each kept as found: check \
                 whether you intended them",
            );
        }
        let mut items = left;
        items.extend(moved);
        out.push(listed_under(line, items));
    }
    out
}

/// The paths of a kept record (`by: kept`, G5) that leadhand's commit didn't take, as the
/// result of its dispatch names them (`kept_only`).
fn kept_only(events: &[Event], v: &events::Violation) -> Vec<PyStr> {
    let Some(id) = given(&v.dispatch_id) else {
        return Vec::new();
    };
    events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::ResultRecorded(r) if r.dispatch_id.as_ref() == Some(id) => {
                Some(given(&r.kept_only).cloned().unwrap_or_default())
            }
            _ => None,
        })
        .unwrap_or_default()
}

/// The line of a tree that wasn't its commit's checkout where no dispatch handed it back (H4,
/// `by: unattributed`, `violations::copy_check`): the tree, why it was compared, that each path
/// is put back from the run's copy with nothing kept and no attempt voided, and what may have
/// written it, then the paths, each on a line of its own.
fn unattributed_line(v: &events::Violation) -> PyStr {
    let mut line = PyStr::from("A change no worker is charged with");
    if let Some(why) = given(&v.why).filter(|w| !w.is_empty()) {
        line.push_str(" (");
        line.push(why);
        line.push_str(")");
    }
    line.push_str(": ");
    match given(&v.base_worktree).filter(|p| !p.is_empty()) {
        Some(path) => {
            line.push_str("the evidence base worktree ");
            line.push(path);
        }
        None => line.push_str("the run's worktree"),
    }
    let commit = given(&v.expected_head)
        .filter(|h| !h.is_empty())
        .map_or_else(|| "its commit".to_string(), |h| short_sha(h));
    line.push_str(&format!(
        " wasn't {commit}'s checkout; each path below is put back from leadhand's copy, nothing \
         kept, no attempt voided — next: find what wrote it (a worker's change Git doesn't show, \
         a process outside the run, or a filter or line-ending conversion in the repository's \
         attributes)"
    ));
    listed_under(line, given(&v.copy_differs).cloned().unwrap_or_default())
}

/// Each ref outside the run that a `found` record names in `shared_refs` (D21), as
/// `<name>: <its move>`, one that voids nothing so marked (`violations::voids_nothing`).
fn shared_ref_moves(v: &events::Violation) -> Vec<PyStr> {
    let side = |sha: &str| match sha.strip_prefix("ref:") {
        Some(target) => format!("a symbolic ref to {target}"),
        None => short_sha(sha),
    };
    let Some(moves) = given(&v.shared_refs) else {
        return Vec::new();
    };
    moves
        .0
        .iter()
        .map(|(name, m)| {
            let mut line = name.clone();
            line.push_str(&match (m.old.as_deref(), m.new.as_deref()) {
                (None, Some(new)) => format!(": appeared at {}", side(new)),
                (Some(old), None) => format!(": gone (was at {})", side(old)),
                (Some(old), Some(new)) => format!(": moved from {} to {}", side(old), side(new)),
                (None, None) => ": changed".to_string(),
            });
            if crate::engine::violations::voids_nothing(name) {
                line.push_str(" (voids nothing)");
            }
            line
        })
        .collect()
}

/// `line`, then each of `items` on a line of its own under it.
fn listed_under(mut line: PyStr, items: Vec<PyStr>) -> PyStr {
    for item in items {
        line.push_str("\n  - ");
        line.push(&item);
    }
    line
}

/// A line for each dispatch blocked because its worker's processes could not be accounted for,
/// at its handback or in recovery (D19), and not acknowledged yet (the rule the run's ending
/// keeps, `cards::unaccounted_results`): its ID, why, and the command that lets it go on (D27),
/// for the run at `root`.
pub fn blocked_lines(events: &[Event], root: &Path) -> Vec<PyStr> {
    let mut out = Vec::new();
    for r in crate::engine::cards::unaccounted_results(events) {
        let id = r.dispatch_id.as_deref().unwrap_or_default();
        let mut line = crate::engine::acknowledge::blocked_reason(id, given(&r.commit_error));
        line.push_str(" — next, once nothing of its worker's runs: ");
        line.push(&PyStr::from_os(&crate::engine::acknowledge::command_line(
            root, id,
        )));
        out.push(line);
    }
    out
}

/// For each integration that waits on the operator's acknowledgment (D23, D27), its ID and its
/// lines (`acknowledge::integration_reasons`): its card blocked (decision needed), Git's
/// records leadhand can't verify the resolution of with the worker's lines for them, the tree
/// leadhand would commit, and the command that acknowledges it, for the run at `root`.
fn integration_lines(
    events: &[Event],
    root: &Path,
) -> std::result::Result<Vec<(String, Vec<PyStr>)>, Failure> {
    let waiting = crate::engine::cards::waiting_integrations(events);
    if waiting.is_empty() {
        return Ok(Vec::new());
    }
    let root = std::path::absolute(root).map_err(|e| Failure::io(root, e))?;
    let root = pure_path(root.as_os_str());
    let cli = testing::self_path();
    Ok(waiting
        .into_iter()
        .map(|(integ, open)| {
            (
                integ.id.clone().unwrap_or_default(),
                crate::engine::acknowledge::integration_reasons(&root, &cli, integ, open),
            )
        })
        .collect())
}

/// The run branch tip as recorded: the last accepted commit, else the base.
pub fn run_head(snap: &Snapshot) -> String {
    snap.events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::Accepted(a) => a.sha.clone().filter(|s| !s.is_empty()),
            _ => None,
        })
        .unwrap_or_else(|| snap.meta.base_sha.clone().unwrap_or_default())
}

/// What changed that the operator should know of beyond the cards (spec 1.8): the files agents
/// and tools take instructions from that the run changed (C27), and the refs outside the run's
/// own that moved, appeared or went since `start` ("External ref changes"). Each is one
/// attention item, its sentence with the files or refs listed under it. Nothing names who made
/// a change: a changed ref alone identifies no worker, operator or other process (S1-R56), and
/// nothing is reverted.
///
/// A run that recorded no Git common folder (one a leadhand before 0.3.0 started) starts no Git
/// process here, and refs are compared only for a run with `refs-at-start.json`. When Git
/// can't read what an item needs (the selection refused, say), the item says so: `status` and
/// `report` still print.
fn outside_changes(snap: &Snapshot) -> Vec<PyStr> {
    let Some(common) = &snap.meta.git_common else {
        return Vec::new();
    };
    let mut out = Vec::new();
    match instruction_files(snap, common) {
        Ok(files) if files.is_empty() => {}
        Ok(files) => out.push(listed(
            "These files, which agents or tools take instructions from, changed:",
            files,
        )),
        Err(e) => out.push(unread("the files the run changed", &e)),
    }
    match changed_refs(snap) {
        Ok(refs) if refs.is_empty() => {}
        Ok(refs) => out.push(listed(
            "These refs outside the run changed during the run; check whether you intended them:",
            refs,
        )),
        Err(e) => out.push(unread("refs outside the run", &e)),
    }
    out
}

/// `sentence`, then each item on a line of its own under it.
fn listed(sentence: &str, items: Vec<PyStr>) -> PyStr {
    listed_under(PyStr::from(sentence), items)
}

/// `<what> could not be read: <why>`, as the run directory's unreadable files are reported;
/// the first line of the error, as the report's branch line gives it.
fn unread(what: &str, e: &Error) -> PyStr {
    let why = e.message.lines().next().unwrap_or_default();
    format!("{what} could not be read: {why}").into()
}

/// The paths the run changed, base to the recorded head, that are instruction files. Read
/// from the run's copy (C32) while it is there, and from the admitted main tree once it has
/// been removed. None to read while no commit has been accepted.
fn instruction_files(snap: &Snapshot, common: &Path) -> Result<Vec<PyStr>> {
    let base = snap.meta.base_sha.clone().unwrap_or_default();
    let head = run_head(snap);
    if base.is_empty() || head == base {
        return Ok(Vec::new());
    }
    let run_id = snap.meta.run_id.as_deref().unwrap_or_default();
    let from_copy = RunCopy::find(common, run_id).and_then(|copy| {
        copy.map(|copy| changed_paths(copy.git(), &base, &head))
            .transpose()
    });
    let changed = match from_copy {
        Ok(Some(changed)) => changed,
        Ok(None) => changed_paths(&main_git(snap)?, &base, &head)?,
        // The run's end removes the copy, in one rename, while `status` may be reading it: a
        // read its removal cut short is read again from the main tree. Anything else is the
        // error it was.
        Err(e) => match std::fs::symlink_metadata(RunCopy::path(common, run_id)?) {
            Err(gone) if gone.kind() == ErrorKind::NotFound => {
                changed_paths(&main_git(snap)?, &base, &head)?
            }
            _ => return Err(e),
        },
    };
    Ok(changed.into_iter().filter(is_instruction_path).collect())
}

/// Git in the run's main tree, as the run recorded it and only once its selection is admitted.
fn main_git(snap: &Snapshot) -> Result<Git> {
    let repo = snap
        .meta
        .repo
        .as_ref()
        .ok_or_else(|| Error::msg("run.json names no repository"))?;
    Git::in_tree(&Tree::load(&snap.root, Path::new(&repo.to_os()?))?)
}

/// Each ref outside the run's own that moved, appeared or went since `refs-at-start.json` was
/// written, in byte order of its name: one `for-each-ref` now. None for a run without the file.
fn changed_refs(snap: &Snapshot) -> Result<Vec<PyStr>> {
    let path = &snap.paths.refs_at_start;
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io(path, e)),
    };
    let then: RefsAtStart = String::from_utf8(bytes)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .ok_or_else(|| Error::msg("refs-at-start.json is not a JSON object of refs"))?;
    let branch = snap
        .meta
        .branch
        .clone()
        .flatten()
        .ok_or_else(|| Error::msg("run.json names no run branch"))?;
    let run_id = snap.meta.run_id.as_deref().unwrap_or_default();
    let now = outside_refs(&main_git(snap)?, &branch, run_id)?;
    let by_name = |refs: PyMap<String>| -> BTreeMap<Vec<u8>, (PyStr, String)> {
        refs.0
            .into_iter()
            .map(|(name, sha)| (name.as_wtf8().to_vec(), (name, sha)))
            .collect()
    };
    let (then, mut now) = (by_name(then.refs), by_name(now));
    let mut changes: BTreeMap<Vec<u8>, PyStr> = BTreeMap::new();
    for (key, (name, was)) in then {
        let mut line = name.clone();
        match now.remove(&key) {
            Some((_, is)) if is == was => continue,
            Some((_, is)) => line.push_str(&format!(
                ": moved from {} to {}",
                short_sha(&was),
                short_sha(&is)
            )),
            None => line.push_str(&format!(": gone (was at {})", short_sha(&was))),
        }
        changes.insert(key, line);
    }
    for (key, (mut line, is)) in now {
        line.push_str(&format!(": appeared at {}", short_sha(&is)));
        changes.insert(key, line);
    }
    Ok(changes.into_values().collect())
}

/// The first `dispatch_requested` of each dispatch ID (`status._requests`).
pub fn requests(events: &[Event]) -> HashMap<Option<&str>, &events::DispatchRequested> {
    let mut out = HashMap::new();
    for e in events {
        if let Event::DispatchRequested(d) = e {
            out.entry(d.dispatch_id.as_deref()).or_insert(d);
        }
    }
    out
}

/// `vendor model effort`, each when set (`status.route_text`).
pub fn route_text(req: Option<&events::DispatchRequested>) -> String {
    let Some(req) = req else {
        return String::new();
    };
    [&req.vendor, &req.model, &req.effort]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ")
}

fn activity(c: &CardState, req: Option<&events::DispatchRequested>) -> String {
    let in_dispatch = matches!(
        c.state,
        CardStage::Requested
            | CardStage::Started
            | CardStage::Reported
            | CardStage::Reviewing
            | CardStage::Fixing
    );
    let kind = c.dispatch_kind.as_deref().filter(|_| in_dispatch);
    if let Some(verb) = kind.and_then(|k| verb(&CHECK_VERBS, k)) {
        return format!("{verb} card {}", c.number);
    }
    if let Some(verb) = kind.and_then(|k| verb(&IMPLEMENTER_VERBS, k)) {
        let route = route_text(req);
        let route = if route.is_empty() {
            String::new()
        } else {
            format!(", {route}")
        };
        return format!("{verb} card {} (attempt {}{route})", c.number, c.attempt);
    }
    let verb = verb(&STATE_VERBS, c.state).unwrap_or("Working on");
    format!("{verb} card {}", c.number)
}

/// While the run has no outcome: a cancel or pause in progress, or, after a relaunch, what
/// reconciliation found, until the next worker starts (`status._steering_headline`).
fn steering_headline(events: &[Event], progress: &str) -> Option<PyStr> {
    if events.iter().any(|e| matches!(e, Event::Cancelled(_))) {
        return Some(format!("Cancelling · stopping every worker · {progress}").into());
    }
    let since = events
        .iter()
        .filter(|e| matches!(e, Event::Resumed(_)))
        .map(Event::seq)
        .max()
        .unwrap_or(0);
    if events
        .iter()
        .any(|e| matches!(e, Event::Paused(_)) && e.seq() > since)
    {
        return Some(
            format!("Pausing · running workers finish, nothing new starts · {progress}").into(),
        );
    }
    let rec = events.iter().rev().find_map(|e| match e {
        Event::Reconciled(r)
            if r.found.is_some()
                && since != 0
                && given(&r.resumed_seq).copied() == i64::try_from(since).ok() =>
        {
            Some(r)
        }
        _ => None,
    })?;
    let started_since = events.iter().any(|e| match e {
        Event::WorkerStarted(w) => {
            w.seq > rec.seq && !given(&w.reconciled).copied().unwrap_or(false)
        }
        _ => false,
    });
    if started_since {
        return None;
    }
    given(&rec.headline).filter(|h| !h.is_empty()).cloned()
}

fn number_list(numbers: &[u32]) -> String {
    match numbers {
        [one] => format!("card {one}"),
        [rest @ .., last] => {
            let rest: Vec<String> = rest.iter().map(u32::to_string).collect();
            format!("cards {} and {last}", rest.join(", "))
        }
        [] => String::new(),
    }
}

/// Whether a reason is a parked card's, which the card's own attention line already covers.
pub fn is_park_reason(reason: &PyStr) -> bool {
    reason.starts_with("card ") && reason.contains(" parked")
}

/// The run's status from its snapshot (`status.build_status`); the Codex meter is read from
/// `sessions_dir` unless `meter` is given.
pub fn build_status(
    snap: &Snapshot,
    sessions_dir: &Path,
    meter: Option<Meter>,
) -> std::result::Result<Status, Failure> {
    let reqs = requests(&snap.events);
    let cards = &snap.cards;
    let accepted = cards
        .values()
        .filter(|c| c.state == CardStage::Accepted)
        .count();
    let total = snap.numbers.len();
    let parked: Vec<u32> = cards
        .values()
        .filter(|c| c.state == CardStage::Parked)
        .map(|c| c.number)
        .collect();
    let active: Vec<&CardState> = cards
        .values()
        .filter(|c| !IDLE_STATES.contains(&c.state))
        .collect();
    let outcome = snap.outcome();

    // `unpark` is a next step only while the run can continue: unfinished, or ended blocked.
    let actionable = outcome.is_none_or(|o| o.outcome.as_deref() == Some("blocked"));
    let mut attention = Vec::new();
    if !parked.is_empty() && actionable {
        // Only built when needed: it names this binary and the run directory.
        // `Path.absolute()`, spelled as pathlib spells it.
        let root = std::path::absolute(&snap.root).map_err(|e| Failure::io(&snap.root, e))?;
        let root = pure_path(root.as_os_str());
        let cli = human::shell_quote(testing::self_path().as_os_str());
        let dir = human::shell_quote(shown_absolute(&root).as_os_str());
        for n in &parked {
            let mut line = park_line(&cards[n]);
            line.push(&PyStr::from_os_parts(&[
                OsStr::new(" — next: "),
                &cli,
                OsStr::new(" unpark "),
                &dir,
                OsStr::new(&format!(" --card {n} --note '…'")),
            ]));
            attention.push(line);
        }
    } else {
        attention.extend(parked.iter().map(|n| park_line(&cards[n])));
    }
    attention.extend(violation_lines(&snap.events));
    attention.extend(outside_changes(snap));
    attention.extend(denials_line(&snap.denials));
    if outcome.is_none() {
        // A run that hasn't ended yet: its outcome will name them as well.
        let root = std::path::absolute(&snap.root).map_err(|e| Failure::io(&snap.root, e))?;
        attention.extend(blocked_lines(&snap.events, &pure_path(root.as_os_str())));
    }

    let progress = format!("{accepted} of {total} accepted");
    let mut state = "running".to_string();
    let mut activity_text = String::new();
    let mut headline: PyStr;
    if let Some(o) = outcome {
        let kind = o.outcome.clone().unwrap_or_default();
        let qualifier = o.qualifier.clone().unwrap_or_default();
        state = match kind.as_str() {
            "blocked" => "blocked",
            "failed" => "failed",
            _ => "done",
        }
        .into();
        let label = capitalize(&kind)
            + &if qualifier.is_empty() {
                String::new()
            } else {
                format!(" ({qualifier})")
            };
        headline = format!("{label} · {progress}").into();
        // As shown after the operator's acknowledgments: never the command that made one.
        let root = std::path::absolute(&snap.root).map_err(|e| Failure::io(&snap.root, e))?;
        let root = pure_path(root.as_os_str());
        for reason in crate::engine::acknowledge::shown_reasons(&snap.events, o, &root) {
            if !is_park_reason(&reason) {
                attention.push(reason);
            }
        }
    } else if !parked.is_empty() && active.is_empty() {
        headline = format!("Needs your decision on {}", number_list(&parked)).into();
    } else if !parked.is_empty() {
        headline = format!(
            "Needs your decision on {}; independent work continues",
            number_list(&parked)
        )
        .into();
        activity_text = activity(
            active[0],
            reqs.get(&active[0].dispatch_id.as_deref()).copied(),
        );
    } else if let Some(c) = active.first() {
        activity_text = activity(c, reqs.get(&c.dispatch_id.as_deref()).copied());
        headline = format!("Running · {activity_text} · {progress}").into();
    } else {
        activity_text = "Waiting for the supervisor".into();
        headline = format!("Running · {activity_text} · {progress}").into();
    }
    if outcome.is_none()
        && let Some(steering) = steering_headline(&snap.events, &progress)
    {
        headline = steering;
    }
    // An integration left open with a conflict leadhand can't verify (D23): the outcome it
    // blocked names it; any other state of the run has it named here.
    let waiting = integration_lines(&snap.events, &snap.root)?;
    for (id, lines) in waiting {
        let named = attention
            .iter()
            .any(|line| line.lossy().starts_with(&format!("integration {id} ")));
        if !named {
            attention.extend(lines);
        }
    }
    attention.extend(snap.problems.iter().cloned());

    let rows = cards
        .values()
        .map(|c| {
            let mut note = c.park_reason.clone().unwrap_or_default();
            if note.is_empty() && c.state == CardStage::Fixing {
                note = format!("fix round {}", c.fix_rounds).into();
            }
            CardRow {
                number: c.number,
                title: snap.titles.get(&c.number).cloned().unwrap_or_default(),
                state: c.state.as_str().into(),
                attempt: c.attempt,
                route: route_text(reqs.get(&c.dispatch_id.as_deref()).copied()),
                note,
            }
        })
        .collect();
    let summary = usage_summary(snap, sessions_dir, meter);
    Ok(Status {
        run_id: snap.meta.run_id.clone().unwrap_or_default(),
        deck: snap.title.clone(),
        state,
        guard: history::shown_mode(&snap.events).map(|mode| mode.as_str().to_string()),
        headline,
        activity: activity_text,
        progress: Progress { accepted, total },
        attention,
        denials: PyMap(
            denials_by_rule(&snap.denials)
                .0
                .into_iter()
                .map(|(rule, (count, _))| (rule, count))
                .collect(),
        ),
        cards: rows,
        usage: StatusUsage {
            estimated_usd: summary.estimated_usd,
            unknown_attempts: summary.unknown_attempts,
            by_role: summary.by_role,
            codex_meter: summary.codex_meter,
        },
        updated_at: utc_now(),
    })
}

/// `Card <n> parked: <reason>`.
fn park_line(c: &CardState) -> PyStr {
    let mut line = PyStr::from(format!("Card {} parked: ", c.number));
    match c.park_reason.as_ref().filter(|r| !r.is_empty()) {
        Some(reason) => line.push(reason),
        None => line.push_str("no reason recorded"),
    }
    line
}

/// `str.capitalize` for the outcome names: the first character upper-cased, the rest lower.
fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first
            .to_uppercase()
            .chain(chars.flat_map(char::to_lowercase))
            .collect(),
        None => String::new(),
    }
}

/// The text `status` prints (`status.render_status`), without its final newline.
pub fn render_status(s: &Status) -> PyStr {
    let mut headline = s.headline.clone();
    if s.guard.as_deref() == Some(GuardMode::Off.as_str()) {
        // Beside the run's state while the run is unguarded (D2).
        headline.push_str(" · guard: off");
    }
    let mut lines: Vec<PyStr> = vec![headline];
    lines.extend(s.attention.iter().cloned());
    for c in &s.cards {
        let mut line = PyStr::from(format!("Card {}: {} · {}", c.number, c.title, c.state));
        if c.attempt != 0 {
            line.push_str(&format!(" · attempt {}", c.attempt));
        }
        if !c.route.is_empty() {
            line.push_str(&format!(" · {}", c.route));
        }
        if !c.note.is_empty() {
            line.push_str(" · ");
            line.push(&c.note);
        }
        lines.push(line);
    }
    let u = &s.usage;
    let cost = u
        .estimated_usd
        .map_or("unpriced".to_string(), |x| format!("${}", py_fixed(x, 2)));
    let meter = match u.codex_meter.percent {
        None => PyStr::from("unknown"),
        Some(p) => {
            let mut text = PyStr::from(format!("{}% as of ", py_fixed(p, 1)));
            text.push(u.codex_meter.observed_at.as_ref().unwrap_or(&"None".into()));
            text
        }
    };
    let mut usage = PyStr::from(format!(
        "Usage: estimated {cost} API-equivalent (an estimate, not subscription use) · {} \
         attempts with unknown usage · Codex meter ",
        u.unknown_attempts
    ));
    usage.push(&meter);
    usage.push_str(" · Claude meter unknown");
    lines.push(usage);
    let mut out = PyStr::default();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push_str("\n");
        }
        out.push(line);
    }
    crate::display::shown_py(&out)
}

/// Rewrites `status.json` atomically (`status.write_status`). The Codex meter is read on the
/// first write (kept in `meter-start.json` as the run's "before", even when there is no
/// reading) and once the run has ended; other checkpoints carry the last reading forward
/// instead of scanning rollout files.
pub fn write_status(run_dir: &Path, sessions_dir: &Path) -> Result<Status> {
    #[derive(Deserialize)]
    struct Previous {
        usage: PreviousUsage,
    }
    #[derive(Deserialize)]
    struct PreviousUsage {
        codex_meter: Meter,
    }
    let first = !run_dir.join(METER_START).exists();
    let snap = load(run_dir);
    let meter = if first || snap.outcome().is_some() {
        None
    } else {
        std::fs::read(run_dir.join("status.json"))
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|t| serde_json::from_str::<Previous>(&t).ok())
            .map(|p| p.usage.codex_meter)
    };
    let s = build_status(&snap, sessions_dir, meter)?;
    if first {
        store::write_json_atomic(&run_dir.join(METER_START), &s.usage.codex_meter)?;
    }
    store::write_json_atomic(&snap.paths.status, &s)?;
    Ok(s)
}

/// A checkpoint's rewrite of `status.json` (the engine's `_write_status`): a run directory
/// with no `run.json` is skipped, and a failure is only a warning, since rendering must never
/// break the engine.
pub fn checkpoint(run_dir: &Path) {
    checkpoint_to(
        run_dir,
        &usage::default_sessions_dir(),
        &mut std::io::stderr().lock(),
    );
}

/// `checkpoint`, with the warning written to `warnings`.
fn checkpoint_to(run_dir: &Path, sessions_dir: &Path, warnings: &mut dyn Write) {
    if !run_paths(run_dir).run_json.is_file() {
        return;
    }
    if let Err(e) = write_status(run_dir, sessions_dir) {
        let _ = writeln!(
            warnings,
            "leadhand: could not write status.json: {}",
            crate::display::shown(&e.to_string())
        );
    }
}

// --------------------------------------------------------------------------
// Command

/// The run's status; when it cannot be built, the last `status.json` with an attention line
/// saying why, since reading must not fail on a live or crashed run. The reason is the
/// failure's own lossless text.
fn status_or_rebuilt(snap: &Snapshot, sessions_dir: &Path) -> Result<Status> {
    let failure = match build_status(snap, sessions_dir, None) {
        Ok(s) => return Ok(s),
        Err(failure) => failure,
    };
    let read = std::fs::read(&snap.paths.status)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| serde_json::from_str::<Status>(&t).ok());
    let Some(mut s) = read else {
        return Err(Error::msg(format!("cannot read the run: {failure}")));
    };
    s.attention
        .push(cat("status rebuilt from status.json: ", &failure.text));
    Ok(s)
}

/// The run directory a command was given as a path, checked: the Python's `not a run
/// directory` error unless it holds `run.json` or `events.jsonl`.
fn checked_run_dir(root: &Path) -> Result<()> {
    let paths = run_paths(root);
    if !paths.run_json.is_file() && !paths.events.is_file() {
        return Err(Error::msg(format!(
            "not a run directory: {}",
            pure_path(shown(root).as_os_str()).display()
        )));
    }
    Ok(())
}

/// `leadhand status [RUN] [--json]`: the run's headline, attention items, cards and usage;
/// with `--json`, the same as one JSON object (`status.json`'s shape). The run is the one
/// `runsel::selection` found.
pub fn command(run: runsel::Selection, json: bool) -> Result<ExitCode> {
    let root = run.take()?;
    checked_run_dir(&root)?;
    let s = status_or_rebuilt(&load(&root), &usage::default_sessions_dir())?;
    let mut out = std::io::stdout().lock();
    if json {
        writeln!(out, "{}", wire::to_output(&s)?)?;
    } else {
        out.write_all(&crate::display::shown_bytes(
            render_status(&s).to_os_lossy().as_bytes(),
        ))?;
        out.write_all(b"\n")?;
    }
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn run_dir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("run dir ")
            .tempdir()
            .unwrap()
    }

    fn write_events(root: &Path, lines: &[&str]) {
        let mut text = String::new();
        for (i, fields) in lines.iter().enumerate() {
            text += &format!(
                "{{\"seq\":{},\"ts\":\"2026-01-01T00:00:00.000Z\",{fields}}}\n",
                i + 1
            );
        }
        fs::write(root.join("events.jsonl"), text).unwrap();
    }

    #[test]
    fn display_status_escapes_worker_and_deck_text() {
        let dir = run_dir();
        let mut s = build_status(
            &load(dir.path()),
            &dir.path().join("sessions"),
            Some(Meter::default()),
        )
        .unwrap();
        s.attention.push("worker \x1b[31m\u{202e}".into());
        crate::display::tests::assert_safe(render_status(&s).to_os_lossy().as_bytes());
        assert!(wire::to_output(&s).unwrap().contains(r"\u001b[31m\u202e"));
    }

    #[test]
    fn unreadable_lines_are_attention_lines_numbered_as_python_numbers_them() {
        let dir = run_dir();
        let root = dir.path();
        fs::write(
            root.join("events.jsonl"),
            "{\"seq\":1,\"ts\":\"t\",\"kind\":\"run_started\"}\n\
             \n\
             {not json}\n\
             {\"seq\":7,\"ts\":\"t\",\"kind\":\"no_such_kind\"}\n\
             [1]\n\
             {\"seq\":8,\"ts\":\"t\",\"kind\":\"card_cut\",\"card\":1}\n\
             {\"seq\":9,\"kind\":\"acc",
        )
        .unwrap();
        fs::write(root.join("charges.jsonl"), "{\"charge_id\":\"c\"}\nnope\n").unwrap();
        fs::write(root.join("attempts.jsonl"), "{oops\n").unwrap();
        let snap = load(root);
        let problems: Vec<String> = snap
            .problems
            .iter()
            .map(|p| p.lossy().into_owned())
            .collect();
        assert_eq!(
            problems,
            [
                "run.json is missing or unreadable",
                "event log has an unreadable line at seq 2/line 3",
                "event log has an unreadable line at seq 2/line 4",
                "event log has an unreadable line at seq 8/line 5",
                "attempt log has an unreadable line 1",
                "charge log has an unreadable line 2",
                "charge log has an unreadable record",
                &problems[7],
            ]
        );
        assert!(problems[7].starts_with("deck is missing or unreadable: [Errno 2] "));
        assert_eq!(snap.events.len(), 2);
        // Without a deck, the cards are the ones the events name, and the title is the
        // directory's name.
        assert_eq!(snap.numbers, [1]);
        assert_eq!(snap.title, PyStr::from_os(root.file_name().unwrap()));
    }

    #[test]
    fn an_unreadable_log_is_a_problem_naming_it() {
        let dir = run_dir();
        fs::create_dir(dir.path().join("events.jsonl")).unwrap();
        let snap = load(dir.path());
        let text = snap.problems[1].lossy().into_owned();
        assert!(
            text.starts_with("event log could not be read: [Errno 21] Is a directory: '"),
            "{text}"
        );
    }

    #[test]
    fn steering_headlines() {
        let dir = run_dir();
        let root = dir.path();
        let headline = |lines: &[&str]| {
            write_events(root, lines);
            let snap = load(root);
            build_status(&snap, &root.join("no sessions"), Some(Meter::default()))
                .unwrap()
                .headline
                .lossy()
                .into_owned()
        };
        assert_eq!(
            headline(&[r#""kind":"paused","by":"operator""#]),
            "Pausing · running workers finish, nothing new starts · 0 of 0 accepted"
        );
        // A pause before the latest relaunch is over.
        assert_eq!(
            headline(&[
                r#""kind":"paused","by":"operator""#,
                r#""kind":"resumed","run_id":"abc""#
            ]),
            "Running · Waiting for the supervisor · 0 of 0 accepted"
        );
        let resumed = [
            r#""kind":"resumed","run_id":"abc""#,
            r#""kind":"reconciled","resumed_seq":1,"found":[],"headline":"Resumed at card 2""#,
        ];
        assert_eq!(headline(&resumed), "Resumed at card 2");
        // A later relaunch not yet reconciled: the earlier relaunch's summary is not current.
        let mut again = resumed.to_vec();
        again.push(r#""kind":"resumed","run_id":"abc""#);
        assert_eq!(
            headline(&again),
            "Running · Waiting for the supervisor · 0 of 0 accepted"
        );
        let mut started = resumed.to_vec();
        started.push(r#""kind":"worker_started","dispatch_id":"d","worker_id":"w""#);
        assert_eq!(
            headline(&started),
            "Running · Waiting for the supervisor · 0 of 0 accepted"
        );
        assert_eq!(
            headline(&[r#""kind":"cancelled","by":"operator""#]),
            "Cancelling · stopping every worker · 0 of 0 accepted"
        );
    }

    #[test]
    fn violation_lines_name_the_preserved_ref() {
        let dir = run_dir();
        let root = dir.path();
        write_events(
            root,
            &[
                r#""kind":"violation","stage":"found","by":"check","dispatch_id":"c1-a1-review-1","card":1,"dispatch_kind":"review","n":1,"ref":null,"preserved":{"refs/heads/x":"refs/leadhand/r/violations/1-x"}"#,
                r#""kind":"violation","stage":"found","by":"implementer","n":1,"ref":"refs/leadhand/r/leftovers/1","after_dispatch":"c2-a1-implement-1""#,
                r#""kind":"violation","stage":"restored","by":"implementer","n":1,"ref":"refs/leadhand/r/leftovers/1""#,
            ],
        );
        let lines: Vec<String> = violation_lines(&load(root).events)
            .iter()
            .map(|l| l.lossy().into_owned())
            .collect();
        assert_eq!(
            lines,
            [
                "Violation by a review worker on card 1 (dispatch c1-a1-review-1): its changes \
                 were preserved at refs/leadhand/r/violations/1-x — next: inspect \
                 refs/leadhand/r/violations/1-x",
                "Violation by a implementer worker (dispatch c2-a1-implement-1): its changes \
                 were preserved at refs/leadhand/r/leftovers/1 — next: inspect \
                 refs/leadhand/r/leftovers/1",
            ]
        );
    }

    // G5: a worker's own Git changes, kept and undone at its handback, void nothing: the line
    // says the attempt went on, its work committed again by leadhand.
    #[test]
    fn a_kept_line_says_the_attempt_went_on_with_its_work_re_committed() {
        let dir = run_dir();
        let root = dir.path();
        write_events(
            root,
            &[
                r#""kind":"violation","stage":"found","by":"kept","dispatch_id":"c1-a1-implement-1","card":1,"dispatch_kind":"implement","n":1,"ref":"refs/leadhand/r/violations/kept-1""#,
                r#""kind":"violation","stage":"restored","by":"kept","dispatch_id":"c1-a1-implement-1","card":1,"n":1,"ref":"refs/leadhand/r/violations/kept-1""#,
            ],
        );
        let lines: Vec<String> = violation_lines(&load(root).events)
            .iter()
            .map(|l| l.lossy().into_owned())
            .collect();
        assert_eq!(
            lines,
            [
                "Violation by a implement worker on card 1 (dispatch c1-a1-implement-1): its own \
                 commits and staged changes were kept at refs/leadhand/r/violations/kept-1 and \
                 undone; the attempt went on, its work re-committed by leadhand — next: inspect \
                 refs/leadhand/r/violations/kept-1",
            ]
        );
    }

    /// H4 (spec 1.8): a tree that wasn't its commit's checkout where no dispatch handed it back
    /// is recorded `by: unattributed`, put back from the run's copy and never kept. Its line
    /// says so, naming the tree, why it was compared and each path, and what to look for; it
    /// names no ref, since none was kept.
    #[test]
    fn an_unattributed_line_names_the_tree_and_the_paths_put_back() {
        let dir = run_dir();
        let root = dir.path();
        let head = "0123456789abcdef0123456789abcdef01234567";
        write_events(
            root,
            &[
                &format!(
                    r#""kind":"violation","stage":"found","by":"unattributed","n":1,"expected_head":"{head}","why":"before review c1-a1-review-1","copy_differs":["README.md","src/a b.py"]"#
                ),
                &format!(
                    r#""kind":"violation","stage":"restored","by":"unattributed","n":1,"expected_head":"{head}","copy_differs":["README.md","src/a b.py"]"#
                ),
                &format!(
                    r#""kind":"violation","stage":"found","by":"unattributed","n":2,"expected_head":"{head}","base_worktree":"/runs/r/base","why":"after the evidence reset","copy_differs":["README.md"]"#
                ),
            ],
        );
        let lines: Vec<String> = violation_lines(&load(root).events)
            .iter()
            .map(|l| l.lossy().into_owned())
            .collect();
        let done = "each path below is put back from leadhand's copy, nothing kept, no attempt \
                    voided — next: find what wrote it (a worker's change Git doesn't show, a \
                    process outside the run, or a filter or line-ending conversion in the \
                    repository's attributes)";
        assert_eq!(
            lines,
            [
                format!(
                    "A change no worker is charged with (before review c1-a1-review-1): the \
                     run's worktree wasn't 0123456789ab's checkout; {done}\n  - README.md\n  - \
                     src/a b.py"
                ),
                format!(
                    "A change no worker is charged with (after the evidence reset): the \
                     evidence base worktree /runs/r/base wasn't 0123456789ab's checkout; \
                     {done}\n  - README.md"
                ),
            ]
        );
    }

    /// B-M5: a kept path leadhand's commit didn't take, as the dispatch's result names it
    /// (`kept_only`), is listed under the line, which says the work was committed again but
    /// for it.
    #[test]
    fn a_kept_line_names_each_kept_path_leadhands_commit_did_not_take() {
        let dir = run_dir();
        let root = dir.path();
        write_events(
            root,
            &[
                r#""kind":"violation","stage":"found","by":"kept","dispatch_id":"c1-a1-implement-1","card":1,"dispatch_kind":"implement","n":1,"ref":"refs/leadhand/r/violations/kept-1","paths":["fixture.log","src/a.txt"]"#,
                r#""kind":"violation","stage":"restored","by":"kept","dispatch_id":"c1-a1-implement-1","card":1,"n":1,"ref":"refs/leadhand/r/violations/kept-1""#,
                r#""kind":"result_recorded","dispatch_id":"c1-a1-implement-1","card":1,"attempt":1,"dispatch_kind":"implement","status":"READY","committed":"cccccccccccccccccccccccccccccccccccccccc","kept_only":["fixture.log"]"#,
            ],
        );
        let lines: Vec<String> = violation_lines(&load(root).events)
            .iter()
            .map(|l| l.lossy().into_owned())
            .collect();
        assert_eq!(
            lines,
            [
                "Violation by a implement worker on card 1 (dispatch c1-a1-implement-1): its own \
                 commits and staged changes were kept at refs/leadhand/r/violations/kept-1 and \
                 undone; the attempt went on, its work re-committed by leadhand but for each \
                 path below, which leadhand's commit didn't take and is kept only there — next: \
                 inspect refs/leadhand/r/violations/kept-1\n  - fixture.log",
            ]
        );
    }

    /// M4: the save an acknowledgment made is named by its mark, `acknowledged`, never by its
    /// words: a record with the mark and other words is the acknowledgment's, and one with the
    /// acknowledgment's words and no mark is an implementer's leftovers.
    #[test]
    fn an_acknowledgments_save_is_named_by_its_mark_not_its_words() {
        let dir = run_dir();
        let root = dir.path();
        let why = crate::engine::acknowledge::WHY;
        write_events(
            root,
            &[
                r#""kind":"violation","stage":"found","by":"implementer","dispatch_id":"c1-a1-implement-1","card":1,"dispatch_kind":"implement","n":1,"ref":"refs/leadhand/r/leftovers/1","acknowledged":true,"why":"other words""#,
                &format!(
                    r#""kind":"violation","stage":"found","by":"implementer","n":2,"ref":"refs/leadhand/r/leftovers/2","after_dispatch":"c2-a1-implement-1","why":"{why}""#
                ),
            ],
        );
        let lines: Vec<String> = violation_lines(&load(root).events)
            .iter()
            .map(|l| l.lossy().into_owned())
            .collect();
        assert_eq!(
            lines,
            [
                "Edits of the implement worker of dispatch c1-a1-implement-1 on card 1, whose \
                 block the operator acknowledged: saved at refs/leadhand/r/leftovers/1, never \
                 committed — next: inspect refs/leadhand/r/leftovers/1",
                "Violation by a implementer worker (dispatch c2-a1-implement-1): its changes \
                 were preserved at refs/leadhand/r/leftovers/2 — next: inspect \
                 refs/leadhand/r/leftovers/2",
            ]
        );
    }

    #[test]
    fn number_lists() {
        assert_eq!(number_list(&[5]), "card 5");
        assert_eq!(number_list(&[1, 2]), "cards 1 and 2");
        assert_eq!(number_list(&[1, 2, 3]), "cards 1, 2 and 3");
    }

    #[test]
    fn write_status_takes_the_meter_once_and_fails_on_an_unwritable_status() {
        let dir = run_dir();
        let root = dir.path();
        fs::write(root.join("run.json"), "{\"run_id\": \"abc123\"}").unwrap();
        write_events(root, &[r#""kind":"run_started""#]);
        let sessions = root.join("no sessions");
        let s = write_status(root, &sessions).unwrap();
        assert_eq!(s.run_id, "abc123");
        let start = fs::read_to_string(root.join(METER_START)).unwrap();
        assert_eq!(
            start,
            "{\n  \"percent\": null,\n  \"observed_at\": null\n}\n"
        );
        let written: Status =
            serde_json::from_str(&fs::read_to_string(root.join("status.json")).unwrap()).unwrap();
        assert_eq!(written, s);
        fs::remove_file(root.join("status.json")).unwrap();
        fs::create_dir(root.join("status.json")).unwrap();
        assert!(write_status(root, &sessions).is_err());
    }

    #[test]
    fn a_lock_that_cannot_be_taken_is_a_lossless_problem() {
        let dir = run_dir();
        // A directory name that is not UTF-8 where the system allows one (Linux; macOS
        // refuses to create it), else a plain one: the problem names the lock file exactly.
        let odd = dir.path().join(OsStr::from_bytes(b"run-\xff"));
        let root = if fs::create_dir(&odd).is_ok() {
            odd
        } else {
            let plain = dir.path().join("run-\u{e9}");
            fs::create_dir(&plain).unwrap();
            plain
        };
        fs::create_dir(root.join("state.lock")).unwrap();
        let snap = load(&root);
        let lock = run_paths(&root).state_lock;
        let open = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock)
            .unwrap_err();
        let want = cat(
            "event log could not be read: ",
            &Failure::io(&lock, open).text,
        );
        assert_eq!(snap.problems[1], want);
        let text = wire::ascii_json(&snap.problems[1]);
        assert!(!text.contains("\\ufffd"), "{text}");
    }

    #[test]
    fn a_status_rebuilt_from_status_json_says_why_losslessly() {
        let dir = run_dir();
        let root = dir.path();
        fs::write(root.join("run.json"), "{\"run_id\": \"abc123\"}").unwrap();
        write_events(
            root,
            &[
                r#""kind":"card_cut","card":1,"branch":"b","base":"a""#,
                r#""kind":"parked","card":1,"reason":"why""#,
            ],
        );
        let sessions = root.join("no sessions");
        let previous = write_status(root, &sessions).unwrap();
        // A run directory that cannot be made absolute (an empty path): the status cannot
        // name it in the unpark hint, so the last status.json is shown, saying why.
        let mut snap = load(root);
        snap.numbers = vec![1];
        snap.cards = fold_cards(&snap.events, &snap.numbers);
        snap.root = PathBuf::new();
        let failure = build_status(&snap, &sessions, None).unwrap_err();
        let s = status_or_rebuilt(&snap, &sessions).unwrap();
        let mut want = previous.attention.clone();
        want.push(cat("status rebuilt from status.json: ", &failure.text));
        assert_eq!(s.attention, want);
        assert_eq!(
            failure.text,
            Failure::io(Path::new(""), std::path::absolute("").unwrap_err()).text
        );
    }

    #[test]
    fn checkpoint_warns_with_the_python_prefix_and_carries_on() {
        let dir = run_dir();
        let root = dir.path();
        let sessions = root.join("no sessions");
        let mut warnings = Vec::new();
        // No run.json: nothing is written, nothing said.
        checkpoint_to(root, &sessions, &mut warnings);
        assert!(warnings.is_empty() && !root.join("status.json").exists());
        fs::write(root.join("run.json"), "{\"run_id\": \"abc123\"}").unwrap();
        checkpoint_to(root, &sessions, &mut warnings);
        assert!(warnings.is_empty() && root.join("status.json").is_file());
        // status.json can no longer be written.
        fs::remove_file(root.join("status.json")).unwrap();
        fs::create_dir(root.join("status.json")).unwrap();
        checkpoint_to(root, &sessions, &mut warnings);
        let text = String::from_utf8(warnings).unwrap();
        assert!(
            text.starts_with("leadhand: could not write status.json: "),
            "{text}"
        );
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.ends_with('\n'));
    }
}
