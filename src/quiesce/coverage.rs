//! Writer coverage (design E2, D19): the mechanism that holds every descendant of every Bash
//! call a worker made, from the call's start through the handback, whatever process group or
//! session the descendant moved to. Without one, `account` accounts for nothing.
//!
//! `for_mode` says which mechanism a launch has: the sandbox's profile for a guarded launch on
//! macOS, and none for an unguarded launch there or for any launch on Linux, so every Claude
//! worker's handback in those is unaccounted. A mechanism's name alone holds nothing. The
//! census alone never will: a process can leave a recorded call's tree after its last record.
//! A testing build can stand a test mechanism in, or none (`LEADHAND_TEST_COVERAGE`), which a
//! release build never reads.

use super::census::ProcRecord;
use super::{Gap, When};
use crate::launch::GuardMode;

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
    /// No mechanism: nothing can be accounted for.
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

/// What a mechanism vouches for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// The descendants of the calls the census records: it needs each call's lines.
    Recorded,
    /// Every descendant of the session's calls, with no census record needed. No mechanism
    /// built yet answers it.
    #[cfg_attr(not(test), allow(dead_code))]
    Session,
}

/// What `account` asks of a mechanism.
pub(crate) trait Coverage {
    /// What it covers at `when`; or the gap that says it covers nothing.
    fn reach(&self, when: When) -> Result<Reach, Gap>;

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

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    use super::*;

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
    fn no_mechanism_is_established_for_either_mode() {
        assert_eq!(for_mode_under(&[]).as_deref(), Ok("None None"));
        // The hook variable alone is nothing, in any build.
        let alone = for_mode_under(&[("LEADHAND_TEST_COVERAGE", "covers")]);
        assert_eq!(alone.as_deref(), Ok("None None"));
        let off = [
            ("LEADHAND_TESTING", "0"),
            ("LEADHAND_TEST_COVERAGE", "covers"),
        ];
        assert_eq!(for_mode_under(&off).as_deref(), Ok("None None"));
    }

    /// A build without the `testing` feature, as a release build is, ignores the variable.
    #[cfg(not(feature = "testing"))]
    #[test]
    fn a_build_without_the_testing_feature_ignores_the_coverage_variable() {
        for value in ["covers", "none", "maybe", ""] {
            let got = for_mode_under(&[TESTING, ("LEADHAND_TEST_COVERAGE", value)]);
            assert_eq!(got.as_deref(), Ok("None None"), "{value:?}");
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
        assert_eq!(unset.as_deref(), Ok("None None"));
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

    #[test]
    fn for_mode_answers_for_the_platform_it_runs_on() {
        assert_eq!(for_mode_under(&[]).as_deref(), Ok(here()));
        // The hook variable alone changes nothing, in any build, whatever it says.
        for value in ["covers", "none"] {
            let alone = for_mode_under(&[("LEADHAND_TEST_COVERAGE", value)]);
            assert_eq!(alone.as_deref(), Ok(here()), "{value}");
            let off = [("LEADHAND_TESTING", "0"), ("LEADHAND_TEST_COVERAGE", value)];
            assert_eq!(for_mode_under(&off).as_deref(), Ok(here()), "{value}");
        }
    }

    /// A build without the `testing` feature, as a release build is, never reads the variable.
    #[cfg(not(feature = "testing"))]
    #[test]
    fn a_build_without_the_testing_feature_answers_for_its_platform_whatever_the_variable() {
        for value in ["covers", "none", "maybe", ""] {
            let got = for_mode_under(&[TESTING, ("LEADHAND_TEST_COVERAGE", value)]);
            assert_eq!(got.as_deref(), Ok(here()), "{value:?}");
        }
    }

    /// The engine's tests have no sandbox to ask: with the hooks on, `none` stands in no
    /// mechanism where the platform has one, and `covers` the test mechanism.
    #[cfg(feature = "testing")]
    #[test]
    fn a_testing_build_stands_a_mechanism_or_none_in_for_the_platforms_own() {
        let covers = for_mode_under(&[TESTING, ("LEADHAND_TEST_COVERAGE", "covers")]);
        assert_eq!(covers.as_deref(), Ok("Test Test"));
        let none = for_mode_under(&[TESTING, ("LEADHAND_TEST_COVERAGE", "none")]);
        assert_eq!(none.as_deref(), Ok("None None"));
        // Unset, or empty: the platform's own.
        assert_eq!(for_mode_under(&[TESTING]).as_deref(), Ok(here()));
        let empty = for_mode_under(&[TESTING, ("LEADHAND_TEST_COVERAGE", "")]);
        assert_eq!(empty.as_deref(), Ok(here()));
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
            assert_eq!(
                mechanism.reach(When::Handback),
                Err(Gap::NoMechanism),
                "{mechanism:?}"
            );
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
