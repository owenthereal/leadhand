//! The launch history (D2, D17, D20): how each launch of a run ran, and whether a guarded
//! launch may take the run.
//!
//! `start` appends `requires_leadhand_0_4` right after `run_started`, before the run is
//! launchable, and every launch appends `launched` (its nonce, the one `holder.json` gets, and
//! `guard`) once it holds the run lock and before `claude` starts. A guarded launch takes the
//! run only when the whole history shows how it ran (`admit_guarded`): the mark, every launch
//! guarded, `holder.json`'s nonce among the launches, no supervisor's work before the first
//! launch, and every `resumed` right after a `launched`. Once a run has had an unguarded launch
//! it stays unguarded (`run_mode`, D17).

use super::LaunchRefusal;
use super::lock::is_launch_nonce;
use crate::state::Event;
use crate::state::events::Launched;

/// How a launch runs: under the run guard, or as 0.3.0 ran every run (`--unguarded`, D1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardMode {
    On,
    Off,
}

impl GuardMode {
    /// The `guard` field of a `launched` event.
    pub fn as_str(self) -> &'static str {
        match self {
            GuardMode::On => "on",
            GuardMode::Off => "off",
        }
    }
}

/// Why a guarded launch can't take a run, from its events and `holder.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryRefusal {
    /// No `requires_leadhand_0_4`: a run 0.3.0 started.
    NoMark,
    /// The `launched` event `seq` is not guarded.
    UnguardedLaunch { seq: u64 },
    /// The event cannot identify its launch.
    InvalidLaunchNonce { seq: u64 },
    /// `holder.json` names the launch `nonce`, which no `launched` event carries.
    UnrecordedLaunch { nonce: String },
    /// The event `seq`, a supervisor session's, comes before the run's first launch.
    WorkBeforeLaunch { seq: u64 },
    /// The `resumed` event `seq` does not come right after a `launched` one.
    ResumedWithoutLaunch { seq: u64 },
}

impl HistoryRefusal {
    /// Its ID among a `launched` event's `passed`.
    pub fn id(&self) -> &'static str {
        match self {
            HistoryRefusal::NoMark => "no_mark",
            HistoryRefusal::UnguardedLaunch { .. } => "unguarded_launch",
            HistoryRefusal::InvalidLaunchNonce { .. } | HistoryRefusal::UnrecordedLaunch { .. } => {
                "unrecorded_launch"
            }
            HistoryRefusal::WorkBeforeLaunch { .. } => "work_before_launch",
            HistoryRefusal::ResumedWithoutLaunch { .. } => "resumed_without_launch",
        }
    }

    /// The refusal a guarded launch prints: the guard's own, with both ways on, a new run of
    /// the deck (which a guarded launch can take) and `--unguarded` (to finish this one as it
    /// ran).
    pub fn refusal(&self) -> LaunchRefusal {
        let text = match self {
            HistoryRefusal::NoMark => "this run was started by a leadhand before 0.4.0, so \
                                       nothing shows how it was launched; a guarded launch \
                                       can't vouch for it"
                .to_string(),
            HistoryRefusal::UnguardedLaunch { seq } => format!(
                "this run had an unguarded launch (event {seq}): its records, its copy and its \
                 workspace were within an unguarded worker's reach, and a guarded launch can't \
                 vouch for them"
            ),
            HistoryRefusal::InvalidLaunchNonce { seq } => format!(
                "the launched event {seq} has no valid launch nonce, so a guarded launch \
                 can't vouch for this run"
            ),
            HistoryRefusal::UnrecordedLaunch { nonce } if !is_launch_nonce(nonce) => {
                "holder.json has no valid launch nonce, so a guarded launch can't vouch for \
                 this run"
                    .into()
            }
            HistoryRefusal::UnrecordedLaunch { nonce } => format!(
                "holder.json names a launch ({nonce}) that no launched event of this run \
                 records, so nothing shows how it ran; a guarded launch can't vouch for it"
            ),
            HistoryRefusal::WorkBeforeLaunch { seq } => format!(
                "event {seq} records a supervisor's work before the run's first launch, so a \
                 launch no event records ran it; a guarded launch can't vouch for it"
            ),
            HistoryRefusal::ResumedWithoutLaunch { seq } => format!(
                "the resumed event {seq} doesn't follow a launched one, so a launch no event \
                 records ran the run; a guarded launch can't vouch for it"
            ),
        };
        LaunchRefusal::GuardOnly {
            text,
            start_new: true,
        }
    }
}

/// The kinds no supervisor's session writes: `start`'s, the launcher's, and those an operator's
/// command writes between launches (`pause`, `cancel` and `unpark`). Any other event before the
/// run's first launch is work no launch event accounts for.
const NOT_WORK: [&str; 7] = [
    "run_started",
    "requires_leadhand_0_4",
    "launched",
    "resumed",
    "paused",
    "cancelled",
    "unparked",
];

/// The run's `launched` events, in order.
pub fn launches(events: &[Event]) -> impl Iterator<Item = &Launched> {
    events.iter().filter_map(|e| match e {
        Event::Launched(l) => Some(l),
        _ => None,
    })
}

/// The run's launches that were not guarded: every `launched` event whose `guard` isn't `on`.
pub fn unguarded_launches(events: &[Event]) -> Vec<&Launched> {
    launches(events).filter(|l| !guarded(l)).collect()
}

/// Whether the launch says `guard: "on"`; one with no mode at all is not guarded.
fn guarded(launch: &Launched) -> bool {
    launch.guard.as_deref() == Some(GuardMode::On.as_str())
}

/// The run's mode (D17): `On` only when it has a `launched` event and every one says `on`.
/// Once unguarded, always unguarded; a history with no launch (a run a 0.3.0 launcher ran, or
/// one never launched) is `Off`.
pub fn run_mode(events: &[Event]) -> GuardMode {
    let mut launched = launches(events).peekable();
    if launched.peek().is_some() && launched.all(guarded) {
        GuardMode::On
    } else {
        GuardMode::Off
    }
}

/// How `status`, the report and `runs.md` show the run's mode (D2, D20), so the three never
/// disagree: a run without the mark, one a leadhand before 0.4.0 started, never ran guarded and
/// is shown `Off`; a marked run never launched shows none; any other follows `run_mode`.
pub fn shown_mode(events: &[Event]) -> Option<GuardMode> {
    if !marked(events) {
        Some(GuardMode::Off)
    } else {
        launches(events).next().map(|_| run_mode(events))
    }
}

/// Whether the run has the mark `start` appends from 0.4.0 on (`requires_leadhand_0_4`).
pub fn marked(events: &[Event]) -> bool {
    events
        .iter()
        .any(|e| matches!(e, Event::RequiresLeadhand04(_)))
}

/// Whether a guarded launch may take the run with `events`, when `holder.json` names the
/// launch `holder_nonce` (`None` only when there is no `holder.json`).
pub fn admit_guarded(events: &[Event], holder_nonce: Option<&str>) -> Result<(), HistoryRefusal> {
    if !marked(events) {
        return Err(HistoryRefusal::NoMark);
    }
    if let Some(l) = unguarded_launches(events).first() {
        return Err(HistoryRefusal::UnguardedLaunch { seq: l.seq });
    }
    if let Some(l) = launches(events).find(|l| !l.launch.as_deref().is_some_and(is_launch_nonce)) {
        return Err(HistoryRefusal::InvalidLaunchNonce { seq: l.seq });
    }
    // The second line, for a launcher that doesn't decode the log before it starts a
    // supervisor: the launch holder.json names is one the log records, and nothing a
    // supervisor's session writes comes before the first launch.
    if let Some(nonce) = holder_nonce
        && (!is_launch_nonce(nonce)
            || !launches(events).any(|l| l.launch.as_deref() == Some(nonce)))
    {
        return Err(HistoryRefusal::UnrecordedLaunch {
            nonce: nonce.to_string(),
        });
    }
    let first_launch = events
        .iter()
        .position(|e| matches!(e, Event::Launched(_)))
        .unwrap_or(events.len());
    if let Some(e) = events[..first_launch]
        .iter()
        .find(|e| !NOT_WORK.contains(&e.kind()))
    {
        return Err(HistoryRefusal::WorkBeforeLaunch { seq: e.seq() });
    }
    let after_launch = |i: usize| i > 0 && matches!(events[i - 1], Event::Launched(_));
    for (i, e) in events.iter().enumerate() {
        if matches!(e, Event::Resumed(_)) && !after_launch(i) {
            return Err(HistoryRefusal::ResumedWithoutLaunch { seq: e.seq() });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::decode_event;

    /// Events from `(kind, extra fields)`, numbered from 1.
    fn log(lines: &[(&str, &str)]) -> Vec<Event> {
        lines
            .iter()
            .enumerate()
            .map(|(i, (kind, extra))| {
                let comma = if extra.is_empty() { "" } else { "," };
                let line = format!(
                    r#"{{"seq":{},"ts":"t","kind":"{kind}"{comma}{extra}}}"#,
                    i + 1
                );
                decode_event(serde_json::from_str(&line).unwrap())
                    .unwrap()
                    .0
            })
            .collect()
    }

    const NONCE: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "fedcba9876543210fedcba9876543210";

    fn on(nonce: &str) -> String {
        format!(r#""launch":"{nonce}","guard":"on","passed":[]"#)
    }

    fn off(nonce: &str) -> String {
        format!(r#""launch":"{nonce}","guard":"off","passed":["guard_not_built"]"#)
    }

    #[test]
    fn a_marked_run_never_launched_is_admitted_without_a_holder() {
        let events = log(&[("run_started", ""), ("requires_leadhand_0_4", "")]);
        assert_eq!(admit_guarded(&events, None), Ok(()));
    }

    #[test]
    fn guarded_admission_requires_a_nonce_even_on_an_earlier_launch() {
        let events = log(&[
            ("run_started", ""),
            ("requires_leadhand_0_4", ""),
            ("launched", r#""guard":"on""#),
            ("launched", &on(NONCE)),
        ]);
        assert_eq!(shown_mode(&events), Some(GuardMode::On));
        for holder in [None, Some(NONCE)] {
            assert!(admit_guarded(&events, holder).is_err(), "{holder:?}");
        }
    }

    #[test]
    fn guarded_admission_refuses_a_malformed_nonce_even_when_the_holder_agrees() {
        for nonce in ["short", "0123456789ABCDEF0123456789ABCDEF", ""] {
            let events = log(&[
                ("run_started", ""),
                ("requires_leadhand_0_4", ""),
                ("launched", &on(nonce)),
            ]);
            assert_eq!(shown_mode(&events), Some(GuardMode::On));
            for holder in [Some(nonce), None] {
                assert!(
                    admit_guarded(&events, holder).is_err(),
                    "{nonce:?}, {holder:?}"
                );
            }
        }
    }

    #[test]
    fn guarded_admission_treats_an_empty_holder_as_a_record() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::state::run_paths(dir.path());
        let events = log(&[
            ("run_started", ""),
            ("requires_leadhand_0_4", ""),
            ("launched", &on(NONCE)),
        ]);
        let admit = || {
            let holder = crate::launch::lock::holder_launch(&paths).unwrap();
            admit_guarded(&events, holder.as_deref())
        };
        assert_eq!(admit(), Ok(()));
        std::fs::write(&paths.holder, "{}").unwrap();
        assert!(admit().is_err());
        assert_eq!(std::fs::read(&paths.holder).unwrap(), b"{}");
    }

    #[test]
    fn guarded_admission_never_treats_a_dangling_holder_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::state::run_paths(dir.path());
        std::os::unix::fs::symlink("missing", &paths.holder).unwrap();
        assert!(crate::launch::lock::holder_launch(&paths).is_err());
    }

    #[test]
    fn a_guarded_history_is_admitted_with_operator_events_between_launches() {
        let first = on(NONCE);
        let second = on(OTHER);
        let events = log(&[
            ("run_started", ""),
            ("requires_leadhand_0_4", ""),
            ("unparked", r#""card":1"#),
            ("launched", &first),
            ("card_cut", r#""card":1"#),
            ("dispatch_requested", r#""card":1"#),
            ("paused", ""),
            ("cancelled", ""),
            ("unparked", r#""card":1"#),
            ("launched", &second),
            ("resumed", ""),
            ("outcome", r#""outcome":"blocked""#),
        ]);
        assert_eq!(admit_guarded(&events, Some(OTHER)), Ok(()));
        assert_eq!(admit_guarded(&events, Some(NONCE)), Ok(()));
        assert_eq!(admit_guarded(&events, None), Ok(()));
    }

    #[test]
    fn each_history_refusal() {
        let guarded = on(NONCE);
        let unguarded = off(OTHER);
        // A run 0.3.0 started: no mark, with or without `resumed` events.
        for events in [
            log(&[("run_started", "")]),
            log(&[("run_started", ""), ("card_cut", ""), ("resumed", "")]),
        ] {
            assert_eq!(
                admit_guarded(&events, None),
                Err(HistoryRefusal::NoMark),
                "{events:?}"
            );
        }
        // An unguarded launch, before or after a guarded one.
        let events = log(&[
            ("run_started", ""),
            ("requires_leadhand_0_4", ""),
            ("launched", &guarded),
            ("launched", &unguarded),
            ("resumed", ""),
        ]);
        assert_eq!(
            admit_guarded(&events, Some(OTHER)),
            Err(HistoryRefusal::UnguardedLaunch { seq: 4 })
        );
        // A launch with no mode at all is not a guarded one.
        let events = log(&[
            ("run_started", ""),
            ("requires_leadhand_0_4", ""),
            ("launched", &format!(r#""launch":"{NONCE}""#)),
        ]);
        assert_eq!(
            admit_guarded(&events, Some(NONCE)),
            Err(HistoryRefusal::UnguardedLaunch { seq: 3 })
        );
        // holder.json names a launch no event records.
        let events = log(&[
            ("run_started", ""),
            ("requires_leadhand_0_4", ""),
            ("launched", &guarded),
        ]);
        for nonce in [OTHER, ""] {
            assert_eq!(
                admit_guarded(&events, Some(nonce)),
                Err(HistoryRefusal::UnrecordedLaunch {
                    nonce: nonce.to_string()
                })
            );
        }
        // A supervisor's work before the first launch, or with no launch at all.
        let events = log(&[
            ("run_started", ""),
            ("requires_leadhand_0_4", ""),
            ("unparked", r#""card":1"#),
            ("card_cut", r#""card":1"#),
            ("launched", &guarded),
        ]);
        assert_eq!(
            admit_guarded(&events, None),
            Err(HistoryRefusal::WorkBeforeLaunch { seq: 4 })
        );
        let events = log(&[
            ("run_started", ""),
            ("requires_leadhand_0_4", ""),
            ("dispatch_requested", r#""card":1"#),
        ]);
        assert_eq!(
            admit_guarded(&events, None),
            Err(HistoryRefusal::WorkBeforeLaunch { seq: 3 })
        );
        // A `resumed` that does not come right after a `launched`.
        for (events, seq) in [
            (
                log(&[
                    ("run_started", ""),
                    ("requires_leadhand_0_4", ""),
                    ("launched", &guarded),
                    ("card_cut", r#""card":1"#),
                    ("resumed", ""),
                ]),
                5,
            ),
            (
                log(&[
                    ("run_started", ""),
                    ("requires_leadhand_0_4", ""),
                    ("resumed", ""),
                    ("launched", &guarded),
                ]),
                3,
            ),
        ] {
            assert_eq!(
                admit_guarded(&events, Some(NONCE)),
                Err(HistoryRefusal::ResumedWithoutLaunch { seq }),
                "{events:?}"
            );
        }
    }

    #[test]
    fn the_run_mode_is_on_only_while_every_launch_was_guarded() {
        let start = [("run_started", ""), ("requires_leadhand_0_4", "")];
        assert_eq!(run_mode(&log(&start)), GuardMode::Off);
        assert_eq!(run_mode(&log(&[("run_started", "")])), GuardMode::Off);
        let (a, b) = (on(NONCE), on(OTHER));
        let mut lines = start.to_vec();
        lines.extend([("launched", a.as_str()), ("launched", b.as_str())]);
        assert_eq!(run_mode(&log(&lines)), GuardMode::On);
        let c = off(NONCE);
        lines.push(("launched", c.as_str()));
        assert_eq!(run_mode(&log(&lines)), GuardMode::Off);
        // Once unguarded, always: a guarded launch after it doesn't make it guarded again.
        lines.push(("launched", a.as_str()));
        assert_eq!(run_mode(&log(&lines)), GuardMode::Off);
        let events = log(&lines);
        let seqs: Vec<u64> = unguarded_launches(&events).iter().map(|l| l.seq).collect();
        assert_eq!(seqs, [5]);
    }

    #[test]
    fn the_shown_mode_is_off_without_the_mark_and_none_before_a_marked_runs_first_launch() {
        let unmarked = log(&[("run_started", "")]);
        assert_eq!(shown_mode(&unmarked), Some(GuardMode::Off));
        let worked = log(&[("run_started", ""), ("card_cut", ""), ("resumed", "")]);
        assert_eq!(shown_mode(&worked), Some(GuardMode::Off));
        let start = [("run_started", ""), ("requires_leadhand_0_4", "")];
        assert_eq!(shown_mode(&log(&start)), None);
        let (a, b) = (on(NONCE), off(OTHER));
        let mut lines = start.to_vec();
        lines.push(("launched", a.as_str()));
        assert_eq!(shown_mode(&log(&lines)), Some(GuardMode::On));
        lines.push(("launched", b.as_str()));
        assert_eq!(shown_mode(&log(&lines)), Some(GuardMode::Off));
    }

    #[test]
    fn every_history_refusal_is_the_guards_own_with_a_new_run_offered() {
        let cli = crate::cli::human::command_line(&[crate::testing::self_path().into_os_string()]);
        let cli = cli.to_string_lossy();
        let run = crate::wire::PyStr::from("/runs/my run");
        let start: Vec<std::ffi::OsString> = ["start", "/d/my deck.md", "--repo", "/r"]
            .map(Into::into)
            .to_vec();
        // The two ways on, last and exactly: the run unguarded, then a new run of its deck.
        let ways = format!(
            "\n{cli} run '/runs/my run' --unguarded\nOr start a new run of its deck, which a \
             guarded launch can take:\n{cli} start '/d/my deck.md' --repo /r --new\n"
        );
        for refusal in [
            HistoryRefusal::NoMark,
            HistoryRefusal::UnguardedLaunch { seq: 4 },
            HistoryRefusal::UnrecordedLaunch {
                nonce: NONCE.to_string(),
            },
            HistoryRefusal::WorkBeforeLaunch { seq: 3 },
            HistoryRefusal::ResumedWithoutLaunch { seq: 5 },
        ] {
            let shown = refusal.refusal().render(&run, None, &start);
            let shown = String::from_utf8(shown).unwrap();
            assert!(shown.starts_with("error: "), "{refusal:?}: {shown}");
            assert!(shown.ends_with(&ways), "{refusal:?}: {shown}");
            assert!(!refusal.id().is_empty(), "{refusal:?}");
        }
    }
}
