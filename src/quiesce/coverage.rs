//! Writer coverage (design E2, D19): the mechanism that holds every descendant of every Bash
//! call a worker made, from the call's start through the handback, whatever process group or
//! session the descendant moved to. Without one, `account` accounts for nothing.
//!
//! None is built here: `for_mode` answers `Mechanism::None` on every platform and in both
//! modes, and the three mechanisms that have a name hold nothing yet. The census alone never
//! will: a process can leave a recorded call's tree after its last record. A testing build
//! can stand a test mechanism in (`LEADHAND_TEST_COVERAGE`), which a release build never
//! reads.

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

/// The mechanism established for a launch in `mode`: none yet, on any platform.
pub fn for_mode(mode: GuardMode) -> Mechanism {
    let _ = mode;
    #[cfg(feature = "testing")]
    if crate::testing::test_coverage() == Some(true) {
        return Mechanism::Test;
    }
    Mechanism::None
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
