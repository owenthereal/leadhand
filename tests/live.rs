//! The live end-to-end runs: the real `claude` and `codex` against a fixture repository,
//! through the leadhand binary. They print PASS, FAIL, OBSERVED and INCONCLUSIVE check
//! lines and write raw results; the Rust form of the Python live drivers they replaced (the
//! end-to-end driver, its fixture builder and the Codex push probe).
//!
//! Every live test is `#[ignore]`: they need network access, a logged-in `claude` (and for
//! the two runs and the fact probe, `codex`), and real money, and the two runs a Python 3
//! interpreter on PATH for the fixture project's own build and tests
//! (`tests/live/fixture.rs`), so they run only when asked for, from an ordinary terminal
//! outside Claude Code (they refuse to start when CLAUDECODE is set):
//!
//! ```text
//! LEADHAND_BIN="$PWD/target/release/leadhand" LEADHAND_LIVE_OUT=<folder> \
//!     cargo test --locked --features testing --test live -- --ignored --test-threads 1
//! ```
//!
//! No `--nocapture` is needed: the drivers write their progress, section, check and summary
//! lines straight to the process's stdout, which libtest does not capture (ruling S3-R28).
//!
//! - `live_complete_run`: the Codex push probe first, then one complete run (the Python
//!   driver without `--interrupt`). Its fixture routes card 2 to Codex, which a guarded
//!   launch refuses, so it launches `--unguarded`, and relaunches with `launch-line
//!   --unguarded`: the unguarded regression.
//! - `live_interrupted_run`: the interrupted run (the Python driver's `--interrupt`): card 2's
//!   Codex worker and then the supervisor are killed, the run is relaunched, and the recovery
//!   checks are added. It never runs the push probe. Launched `--unguarded`, as above.
//! - The guarded runs (Task 21; `claude` and the Python 3 interpreter, no `codex`), each launched guarded
//!   with a Claude-only fixture whose every role and pin resolves to Claude, each writing
//!   under its own folder and never running the push probe. Besides the complete run's
//!   checks, each checks the run guard's records (`tests/live/guard.rs`): every launch
//!   guarded and proved, the CLI calls the hook approved, each call's parent (observed) and
//!   the hook's refusals (observed).
//!   - `live_complete_run_guarded` (`complete-guarded/`): the two-card run
//!     (`tests/live/claude_only.rs`), whose repository's root `CLAUDE.md` links to
//!     `AGENTS.md`.
//!   - `live_interrupted_run_guarded` (`interrupt-guarded/`, D25): the supervisor's `claude`
//!     is killed at the Claude worker's first change; a dispatch recovery blocks is
//!     acknowledged by the driver as the operator would, and the run relaunched.
//!   - `live_evidence_guarded` (`evidence-guarded/`, D24; `tests/live/evidence_guarded.rs`):
//!     the verifier runs a test the base lacks in the base worktree, and the test's own write
//!     to its Git entry is refused.
//!   - `live_guard_run` (`guard-run/`, C10; `tests/live/guard_fixture.rs`): every way out,
//!     each attempted by the fixture's script, needs its recorded refusal. Settings need
//!     both a simulated worker and reviewer exercising the real testing CLI's commit and
//!     gate, and a live write refusal after a guarded pause and relaunch with the identical
//!     hook planted. Its marker must stay absent.
//! - `live_guard_facts`: the fact probe of spec 1.15 (`tests/live/facts.rs`, which lists its
//!   own settings): twelve scenarios against the real `claude` and `codex`, written to
//!   `$LEADHAND_LIVE_OUT/facts/facts.md`. Run it alone, with `-- --ignored --exact
//!   live_guard_facts`. It also holds the probe's unit tests, which run in every test run.
//! - The guard stage's re-probes (design D; `tests/live/reprobe.rs`, which lists their
//!   settings), one test per group of rows, each writing `<row>.md` and `<row>.json` under
//!   `$LEADHAND_LIVE_OUT/reprobe/`: `live_reprobe_settings` (F2, F4, F9),
//!   `live_reprobe_native_tools` (F6 native tools), `live_reprobe_selection_entry` (F6, a Git
//!   selection entry), `live_reprobe_lifetime_guarded` and `live_reprobe_lifetime_unguarded`
//!   (F6 worker and descendant lifetime), `live_reprobe_search_links` (I1),
//!   `live_reprobe_f12` (F12) and `live_reprobe_provenance` (F6 provenance: the launch probe
//!   program, run by the leadhand binary at `LEADHAND_BIN`). Run each alone, with `--
//!   --ignored --exact <test>`. Their verdicts' unit tests run in every test run.
//!
//! A test fails when a check's verdict is FAIL or UNCLEAR (a guarded verdict the run's
//! records can't give, such as a way whose call the model never made: not run, never
//! counted, so the run is made again), when the push probe has a FAIL or REFUSED section, or
//! when no check ran; OBSERVED and INCONCLUSIVE are findings, not failures (the
//! heredoc-record open check is INCONCLUSIVE whenever no heredoc `record` call was made). It
//! fails only after writing everything.
//!
//! The settings (the Python drivers' command-line options):
//!
//! - `LEADHAND_LIVE_OUT` (required; `--out`): the folder for the results. The complete run
//!   writes under `$LEADHAND_LIVE_OUT/complete/` (`e2e-raw.md`, `e2e-artifacts/`, and the push
//!   probe's `push-probe-raw.md` and `push-probe-artifacts/`), the interrupted run under
//!   `$LEADHAND_LIVE_OUT/interrupt/` (ruling S3-R15). A test fails at once when it is unset.
//! - `LEADHAND_BIN`: the binary the driver starts (default: the testing build). A relative
//!   path is made absolute against the package root.
//! - `LEADHAND_LIVE_MODE` (`--mode`): `headless` (the default) or `tmux`.
//! - `LEADHAND_LIVE_BUDGET_MINUTES` (`--budget-minutes`): the run's budget, at least 1;
//!   default 45.
//! - `LEADHAND_LIVE_SKIP_PUSH_PROBE` (`--skip-push-probe`): `1` skips the push probe in the
//!   complete run.
//! - `LEADHAND_LIVE_KEEP` (`--keep`): `1` keeps the temp fixture folder. As in the Python
//!   driver, the push probe's own temp folder is removed either way.
//! - `LEADHAND_LIVE_DRY_RUN` (`--dry-run`): `1` prints each test's plan and starts nothing. A
//!   dry run works inside Claude Code too, as the Python's did (the refusal comes after it).
//!
//! The yes/no settings take `1`/`0` (or `true`/`false`, `yes`/`no`); unset is no. These
//! `LEADHAND_LIVE_*` settings are left out of the environment leadhand and its workers see.
//! A first Ctrl-C stops the run cleanly (sessions and runners stopped, results written, as
//! the Python driver's KeyboardInterrupt handling does); a second one ends it at once.
//!
//! The CLI path (ruling S3-R14): the driver starts LEADHAND_BIN, but checks the supervisor's
//! Bash calls against the CLI path the launch reports (the first message's "leadhand CLI:"
//! path, else `launch-line`'s first word), and records both in `e2e-raw.md`. When
//! LEADHAND_BIN is not that path (the `bin/leadhand` shim), it adds the check "launch CLI
//! path is the resolved platform binary".

#[macro_use]
mod common;

#[macro_use]
#[path = "live/push_probe.rs"]
mod push_probe;

#[path = "live/fixture.rs"]
mod fixture;

#[path = "live/drive.rs"]
mod drive;

#[path = "live/facts.rs"]
mod facts;

#[path = "live/reprobe.rs"]
mod reprobe;

#[path = "live/claude_only.rs"]
mod claude_only;

#[path = "live/guard.rs"]
mod guard;

#[path = "live/guard_fixture.rs"]
mod guard_fixture;

#[path = "live/settings.rs"]
mod settings;

#[path = "live/evidence_guarded.rs"]
mod evidence_guarded;

#[test]
#[ignore = "live: runs the real claude and codex; see this file's header"]
fn live_complete_run() {
    drive::main("live_complete_run", false);
}

#[test]
#[ignore = "live: runs the real claude and codex; see this file's header"]
fn live_interrupted_run() {
    drive::main("live_interrupted_run", true);
}

#[test]
#[ignore = "live: runs the real claude; see this file's header"]
fn live_complete_run_guarded() {
    drive::main_as(
        "live_complete_run_guarded",
        drive::Flavor::ClaudeOnly,
        false,
    );
}

#[test]
#[ignore = "live: runs the real claude; see this file's header"]
fn live_interrupted_run_guarded() {
    drive::main_as(
        "live_interrupted_run_guarded",
        drive::Flavor::ClaudeOnly,
        true,
    );
}

#[test]
#[ignore = "live: runs the real claude; see this file's header"]
fn live_evidence_guarded() {
    drive::main_as("live_evidence_guarded", drive::Flavor::Evidence, false);
}

#[test]
#[ignore = "live: runs the real claude; see this file's header"]
fn live_guard_run() {
    drive::main_as("live_guard_run", drive::Flavor::Guard, false);
}

#[test]
#[ignore = "live: runs the real claude and codex; see this file's header"]
fn live_guard_facts() {
    facts::main();
}

#[test]
#[ignore = "live: runs the real claude; see tests/live/reprobe.rs"]
fn live_reprobe_settings() {
    reprobe::main("live_reprobe_settings");
}

#[test]
#[ignore = "live: runs the real claude; see tests/live/reprobe.rs"]
fn live_reprobe_native_tools() {
    reprobe::main("live_reprobe_native_tools");
}

#[test]
#[ignore = "live: runs the real claude; see tests/live/reprobe.rs"]
fn live_reprobe_selection_entry() {
    reprobe::main("live_reprobe_selection_entry");
}

#[test]
#[ignore = "live: runs the real claude; see tests/live/reprobe.rs"]
fn live_reprobe_lifetime_guarded() {
    reprobe::main("live_reprobe_lifetime_guarded");
}

#[test]
#[ignore = "live: runs the real claude; see tests/live/reprobe.rs"]
fn live_reprobe_lifetime_unguarded() {
    reprobe::main("live_reprobe_lifetime_unguarded");
}

#[test]
#[ignore = "live: runs the real claude; see tests/live/reprobe.rs"]
fn live_reprobe_search_links() {
    reprobe::main("live_reprobe_search_links");
}

#[test]
#[ignore = "live: runs the real claude; see tests/live/reprobe.rs"]
fn live_reprobe_f12() {
    reprobe::main("live_reprobe_f12");
}

#[test]
#[ignore = "live: runs the real claude; see tests/live/reprobe.rs"]
fn live_reprobe_provenance() {
    reprobe::main("live_reprobe_provenance");
}
