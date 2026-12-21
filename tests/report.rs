//! `report RUN_DIR`: it writes report.md, the run's account of itself, and prints its path.
//!
//! The Rust form of the Python contract suite's `contract_report` (converted from Python's
//! `test_report`), with run directories built by `RunDir`. The report's text is read from the
//! report.md that `report` writes.

#[macro_use]
mod common;

use std::fs;
use std::time::{Duration, SystemTime};

use common::json::Json;
use common::rundir::{
    AttemptOpts, DispatchOpts, RATE_LIMIT_NAME, RATE_LIMIT_TS, RunDir, outcome,
    write_rate_limit_with,
};
use common::{is_bin_command, shlex_quote};

const SECTIONS: [&str; 8] = [
    "## Needs your attention",
    "## Result",
    "## Evidence",
    "## Unresolved",
    "## Cards",
    "## Rulings",
    "## Usage",
    "## Routing suggestions",
];

fn finished() -> RunDir {
    let w = RunDir::with_cards(2);
    let d1 = w.dispatch(1);
    w.attempt(&d1, 1);
    w.accept_with(1, &"1".repeat(40));
    let d2 = w.dispatch_with(
        2,
        DispatchOpts {
            kind: "implement",
            vendor: "claude",
            model: "sonnet",
            effort: "medium",
            ..DispatchOpts::default()
        },
    );
    w.attempt_with(
        &d2,
        2,
        AttemptOpts {
            vendor: "claude",
            model: "sonnet",
            effort: "medium",
            status: "SPENT",
            ..AttemptOpts::default()
        },
    );
    w.accept_with(2, &"2".repeat(40));
    w.ev(
        "ruling",
        [
            ("card", Json::from(2)),
            ("dispatch_id", Json::from(d2.as_str())),
            ("text", Json::from("use the small API")),
        ],
    );
    w.ev(
        "gate_result",
        [
            ("gate", Json::from("tests")),
            ("examined_sha", Json::from("2".repeat(40))),
            ("passed", Json::from(true)),
        ],
    );
    w.ev("outcome", outcome("complete", "", &[]));
    w
}

/// Runs `report` (it must succeed) and returns the report.md it wrote.
#[track_caller]
fn report(w: &RunDir) -> String {
    common::cli(
        &os_args!["report", w.root],
        &w.env,
        w.root.parent().unwrap(),
    )
    .ok();
    fs::read_to_string(&w.paths.report).unwrap()
}

/// The text after `## <title>`, up to `## <until>` (to the end when None).
#[track_caller]
fn section(text: &str, title: &str, until: Option<&str>) -> String {
    let rest = text
        .split(&format!("## {title}"))
        .nth(1)
        .unwrap_or_else(|| panic!("no `## {title}` in {text}"));
    match until {
        Some(until) => rest.split(&format!("## {until}")).next().unwrap(),
        None => rest,
    }
    .to_string()
}

mod report {
    use super::*;
    use crate::common::rundir::ChargeOpts;

    #[test]
    fn test_report_outcome_is_line_3_after_title() {
        let text = report(&finished());
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "# Run report: Demo deck");
        assert_eq!(lines[1], "");
        assert_eq!(lines[2], "Outcome: complete");
    }

    #[test]
    fn test_outcome_qualifier() {
        let w = RunDir::with_cards(1);
        w.ev(
            "outcome",
            outcome("blocked", "paused", &["blocked: paused"]),
        );
        assert_eq!(
            report(&w).lines().nth(2).unwrap(),
            "Outcome: blocked (paused)"
        );
    }

    #[test]
    fn test_report_sections_in_order() {
        let w = finished();
        let text = report(&w);
        let headings: Vec<&str> = text.lines().filter(|l| l.starts_with("## ")).collect();
        assert_eq!(headings, SECTIONS);
        assert!(text.contains("leadhand/demo-2"), "{text}");
        let workspace = w.root.parent().unwrap().join("work space");
        assert!(text.contains(workspace.to_str().unwrap()), "{text}");
        assert!(text.contains("use the small API"), "{text}");
        let evidence = section(&text, "Evidence", Some("Unresolved"));
        assert!(evidence.contains("tests"), "{evidence}");
        assert!(evidence.contains(&"2".repeat(12)), "{evidence}");
    }

    #[test]
    fn test_incomplete_report_puts_parked_cards_under_attention() {
        let w = RunDir::with_cards(2);
        w.accept(1);
        w.ev(
            "card_cut",
            [
                ("card", Json::from(2)),
                ("branch", Json::from("b2")),
                ("base", Json::from("b")),
            ],
        );
        w.ev(
            "parked",
            [
                ("card", Json::from(2)),
                ("reason", Json::from("needs a decision")),
            ],
        );
        w.ev(
            "outcome",
            outcome("incomplete", "", &["card 2 parked: needs a decision"]),
        );
        let text = report(&w);
        let attention = section(&text, "Needs your attention", Some("Result"));
        assert!(
            attention.contains("Card 2 parked: needs a decision"),
            "{attention}"
        );
        assert_eq!(text.lines().nth(2).unwrap(), "Outcome: incomplete");
    }

    #[test]
    fn test_cards_table_shows_a_parked_cards_reason() {
        let w = RunDir::with_cards(2);
        w.accept(1);
        w.ev(
            "card_cut",
            [
                ("card", Json::from(2)),
                ("branch", Json::from("b2")),
                ("base", Json::from("b")),
            ],
        );
        w.ev(
            "parked",
            [
                ("card", Json::from(2)),
                ("reason", Json::from("needs a decision")),
            ],
        );
        w.ev(
            "outcome",
            outcome("incomplete", "", &["card 2 parked: needs a decision"]),
        );
        let cards = section(&report(&w), "Cards", Some("Rulings"));
        let row = cards
            .lines()
            .find(|line| line.starts_with("| 2. "))
            .unwrap_or_else(|| panic!("no row for card 2 in {cards}"));
        // The row's cells: card, outcome, attempts, final route.
        assert_eq!(
            row.split(" | ").nth(1),
            Some("parked: needs a decision"),
            "{row}"
        );
    }

    #[test]
    fn test_cards_table_drops_the_park_reason_of_a_card_accepted_while_parked() {
        // A park recorded while the card's accept was in flight is overridden by the accept,
        // so the card's row reads `accepted`, without the park's reason.
        let w = RunDir::with_cards(2);
        w.accept(1);
        w.ev(
            "card_cut",
            [
                ("card", Json::from(2)),
                ("branch", Json::from("b2")),
                ("base", Json::from("b")),
            ],
        );
        w.ev(
            "accept_started",
            [("card", Json::from(2)), ("target", Json::from("t"))],
        );
        w.ev(
            "parked",
            [("card", Json::from(2)), ("reason", Json::from("operator"))],
        );
        w.ev(
            "accepted",
            [("card", Json::from(2)), ("sha", Json::from("t"))],
        );
        w.ev("outcome", outcome("complete", "", &[]));
        let cards = section(&report(&w), "Cards", Some("Rulings"));
        let row = cards
            .lines()
            .find(|line| line.starts_with("| 2. "))
            .unwrap_or_else(|| panic!("no row for card 2 in {cards}"));
        // The row's cells: card, outcome, attempts, final route.
        assert_eq!(row.split(" | ").nth(1), Some("accepted"), "{row}");
    }

    #[test]
    fn test_report_usage_includes_supervisor_and_proxy_and_unknown_count() {
        let w = finished();
        w.charge_with(
            "s1",
            "supervisor",
            ChargeOpts {
                tokens: (5000, 500),
                ..ChargeOpts::default()
            },
        );
        w.charge_with(
            "p1",
            "proxy",
            ChargeOpts {
                tokens: (200, 20),
                ..ChargeOpts::default()
            },
        );
        w.charge_with(
            "i1",
            "implementer",
            ChargeOpts {
                source: "codex-stream",
                model: "gpt-6.1-terra",
                possibly_incomplete: true,
                ..ChargeOpts::default()
            },
        );
        w.attempt_with(
            "dx",
            2,
            AttemptOpts {
                usage_known: false,
                ..AttemptOpts::default()
            },
        );
        let older = write_rate_limit_with(&w.sessions, 20.0, RATE_LIMIT_TS, RATE_LIMIT_NAME);
        let newer = write_rate_limit_with(
            &w.sessions,
            31.0,
            "2026-01-03T03:04:05.000Z",
            "rollout-2026-01-03-abc.jsonl",
        );
        // the meter picks the newest file by mtime; Linux's coarse file clock can give
        // back-to-back writes the same mtime, so set the order explicitly
        let now = SystemTime::now();
        common::set_mtime(&older, now - Duration::from_secs(60));
        common::set_mtime(&newer, now);
        // the meter at the start of the run was recorded by an earlier status write
        fs::write(
            w.root.join("meter-start.json"),
            r#"{"percent": 20.0, "observed_at": "2026-01-02T03:04:05.000Z"}"#,
        )
        .unwrap();
        let usage = section(&report(&w), "Usage", Some("Routing suggestions"));
        for needle in ["supervisor", "proxy", "implementer", "claude", "codex"] {
            assert!(usage.contains(needle), "{needle:?} in {usage}");
        }
        // assertRegex(usage, r"unknown usage: 1"): the pattern is literal text
        assert!(usage.contains("unknown usage: 1"), "{usage}");
        assert!(usage.contains("may be undercounted"), "{usage}");
        assert!(
            usage.contains("Claude subscription meter: unknown"),
            "{usage}"
        );
        assert!(usage.contains("20.0%"), "{usage}");
        assert!(usage.contains("31.0%"), "{usage}");
    }

    #[test]
    fn test_routing_counts_worker_attempts_not_proxy() {
        let w = RunDir::with_cards(1);
        let d = w.dispatch(1);
        w.attempt_with(
            &d,
            1,
            AttemptOpts {
                role: "implementer",
                status: "READY",
                ..AttemptOpts::default()
            },
        );
        w.attempt_with(
            &d,
            1,
            AttemptOpts {
                role: "proxy",
                vendor: "claude",
                model: "haiku",
                effort: "low",
                status: "READY",
                extra: vec![("recorded_by", Json::from("engine"))],
                ..AttemptOpts::default()
            },
        );
        let routing = section(&report(&w), "Routing suggestions", None);
        assert!(
            routing.contains("implementer · codex gpt-6.1-terra high: 1 READY"),
            "{routing}"
        );
        assert!(!routing.contains("proxy"), "{routing}");
    }

    #[test]
    fn test_write_report_and_cli() {
        let w = finished();
        let r = common::cli(
            &os_args!["report", w.root],
            &w.env,
            w.root.parent().unwrap(),
        );
        assert_eq!(r.code, 0, "{r}");
        assert_eq!(
            r.stdout_text(),
            format!("{}\n", w.paths.report.display()),
            "{r}"
        );
        assert!(
            fs::read_to_string(&w.paths.report)
                .unwrap()
                .starts_with("# Run report: Demo deck\n\nOutcome: complete\n")
        );
    }
}

mod fix_round {
    use super::*;

    #[test]
    fn test_unresolved_lists_parked_cards_with_branches_and_open_findings() {
        let w = RunDir::with_cards(3);
        w.ev(
            "card_cut",
            [
                ("card", Json::from(2)),
                ("branch", Json::from("leadhand/demo-2/c2")),
                ("base", Json::from("b")),
            ],
        );
        w.ev(
            "parked",
            [
                ("card", Json::from(2)),
                ("reason", Json::from("needs a decision")),
            ],
        );
        w.ev(
            "card_cut",
            [
                ("card", Json::from(3)),
                ("branch", Json::from("leadhand/demo-2/c3")),
                ("base", Json::from("b")),
            ],
        );
        w.ev(
            "verdict_recorded",
            [
                ("card", Json::from(3)),
                ("verdict", Json::from("defects")),
                ("findings", Json::from("/runs/x/findings.md")),
            ],
        );
        let unresolved = section(&report(&w), "Unresolved", Some("Cards"));
        assert!(
            unresolved.contains("Card 2 (branch leadhand/demo-2/c2) parked"),
            "{unresolved}"
        );
        assert!(unresolved.contains("needs a decision"), "{unresolved}");
        assert!(
            unresolved.contains(
                "Card 3 (branch leadhand/demo-2/c3) has open review findings: /runs/x/findings.md"
            ),
            "{unresolved}"
        );
    }

    #[test]
    fn test_attention_has_next_action_for_parked_cards() {
        let w = RunDir::with_cards(1);
        w.ev(
            "card_cut",
            [
                ("card", Json::from(1)),
                ("branch", Json::from("b")),
                ("base", Json::from("b")),
            ],
        );
        w.ev(
            "parked",
            [("card", Json::from(1)), ("reason", Json::from("why"))],
        );
        let attention = section(&report(&w), "Needs your attention", Some("Result"));
        let lines: Vec<&str> = attention.lines().collect();
        // the next step names the binary; it is compared by file, not spelling (S1-R11)
        let after = format!(
            " unpark {} --card 1 --note '…'",
            shlex_quote(w.root.to_str().unwrap())
        );
        assert!(
            lines
                .iter()
                .any(|l| is_bin_command(l, "- Card 1 parked: why — next: ", &after)),
            "{lines:?}"
        );
    }

    #[test]
    fn test_evidence_shows_last_result_per_gate_and_marks_stale() {
        let w = RunDir::with_cards(2);
        let (one, two) = ("1".repeat(40), "2".repeat(40));
        let gate = |name: &str, sha: &str, passed: bool| {
            [
                ("gate", Json::from(name)),
                ("examined_sha", Json::from(sha)),
                ("passed", Json::from(passed)),
            ]
        };
        w.accept_with(1, &one);
        w.ev("gate_result", gate("tests", &one, false));
        w.ev("gate_result", gate("tests", &one, true));
        w.ev("gate_result", gate("lint", &one, true));
        w.accept_with(2, &two);
        let ev = section(&report(&w), "Evidence", Some("Unresolved"));
        assert_eq!(ev.matches("- tests:").count(), 1, "{ev}");
        let stale = format!(
            "- tests: passed on commit {} (stale: the run head is {})",
            "1".repeat(12),
            "2".repeat(12)
        );
        assert!(ev.contains(&stale), "{ev}");
        w.ev("gate_result", gate("lint", &two, true));
        let ev = section(&report(&w), "Evidence", Some("Unresolved"));
        let fresh = format!("- lint: passed on commit {}\n", "2".repeat(12));
        assert!(ev.contains(&fresh), "{ev}");
    }

    #[test]
    fn test_report_is_written_atomically_without_leftover_temp_files() {
        let w = finished();
        report(&w);
        report(&w);
        assert!(w.paths.report.is_file());
        let temps: Vec<String> = fs::read_dir(&w.root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert_eq!(temps, Vec::<String>::new());
    }

    #[test]
    fn test_world_is_hermetic_about_codex_home() {
        let w = RunDir::with_cards(1);
        let parent = w.root.parent().unwrap().to_str().unwrap();
        assert!(w.env.get_str("CODEX_HOME").starts_with(parent));
        // the binary reads the Codex meter from that CODEX_HOME, not the operator's
        w.rate_limit_with(42.0, RATE_LIMIT_TS, RATE_LIMIT_NAME);
        let usage = section(&report(&w), "Usage", Some("Routing suggestions"));
        assert!(
            usage
                .lines()
                .any(|l| l == "Codex meter after: 42.0% (observed 2026-01-02T03:04:05.000Z)"),
            "{usage}"
        );
    }
}

mod outside_changes {
    //! The report's "Needs your attention" lists what changed beyond the cards (spec 1.8): the
    //! refs outside the run's own that changed since `start`, under one sentence each.
    use super::*;
    use crate::common::git::run_git;
    use crate::common::supervisor::{FakeSupervisor, card};

    #[test]
    fn test_attention_lists_the_refs_outside_the_run_that_changed() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        run_git(&w.repo, &["branch", "went", &w.base]);
        let run_dir = w.start();
        run_git(&w.repo, &["branch", "appeared", &w.base]);
        run_git(&w.repo, &["branch", "-D", "went"]);
        w.cli(&os_args!["report", run_dir]).ok();
        let text = fs::read_to_string(w.paths().report).unwrap();
        let attention = section(&text, "Needs your attention", Some("Result"));
        let base = &w.base[..12];
        let want = format!(
            "\n- These refs outside the run changed during the run; check whether you intended \
             them:\n  - refs/heads/appeared: appeared at {base}\n  - refs/heads/went: gone (was \
             at {base})\n"
        );
        assert!(attention.contains(&want), "{attention}");
        // The run branch is the run's own.
        assert!(!attention.contains("leadhand/demo"), "{attention}");
    }
}

mod guard {
    use super::*;
    use crate::common::rundir::append_event;
    use crate::common::supervisor::{FakeSupervisor, Options, card};

    /// A `launched` event's fields, guarded or not (D2).
    fn launch(nonce: char, guard: &str, passed: &[&str]) -> [(&'static str, Json); 3] {
        [
            ("launch", Json::from(nonce.to_string().repeat(32))),
            ("guard", Json::from(guard)),
            ("passed", Json::from(passed)),
        ]
    }

    #[test]
    fn test_the_report_names_each_unguarded_launch_and_its_result_says_unguarded() {
        let w = RunDir::with_cards(1);
        w.ev("launched", launch('a', "on", &[]));
        let first = w.ev("launched", launch('b', "off", &["guard_not_built"]));
        let second = w.ev(
            "launched",
            launch('c', "off", &["unguarded_launch", "guard_not_built"]),
        );
        w.accept(1);
        w.ev("outcome", outcome("complete", "", &[]));
        let text = report(&w);
        let attention = section(&text, "Needs your attention", Some("Result"));
        let named: Vec<&str> = attention
            .lines()
            .filter(|l| l.starts_with("- Unguarded launch at "))
            .collect();
        assert_eq!(named.len(), 2, "{attention}");
        for (line, e) in named.iter().zip([&first, &second]) {
            let seq = e["seq"].as_i64().unwrap();
            assert!(line.contains(&format!("(event {seq})")), "{line}");
            assert!(line.contains(e["ts"].as_str().unwrap()), "{line}");
        }
        assert!(
            named[1].ends_with("unguarded_launch, guard_not_built"),
            "{}",
            named[1]
        );
        let result = section(&text, "Result", Some("Evidence"));
        assert!(
            result.lines().any(|l| l == "- Guard: unguarded"),
            "{result}"
        );
    }

    /// Writes `guard/denials.jsonl` as the guard's hook logs its refusals (C11): `lines`, each
    /// a rule and a reason, in order.
    fn denials(root: &std::path::Path, lines: &[(&str, &str)]) {
        let guard = root.join("guard");
        fs::create_dir_all(&guard).unwrap();
        let text: String = lines
            .iter()
            .map(|(rule, reason)| {
                let line = Json::object([
                    ("at", Json::from(1.5)),
                    ("who", Json::from("worker")),
                    ("agent_type", Json::from("leadhand:implementer")),
                    ("agent_id", Json::from("a1")),
                    ("tool", Json::from("Bash")),
                    ("rule", Json::from(*rule)),
                    ("reason", Json::from(*reason)),
                    ("input", Json::from("{}")),
                ]);
                format!("{}\n", common::json::dumps(&line))
            })
            .collect();
        fs::write(guard.join("denials.jsonl"), text).unwrap();
    }

    /// The report's "Needs your attention" has one line per rule the guard refused calls under,
    /// with its count and its first reason, shown as text a person reads is (control
    /// characters as visible escapes), in place of `status`'s one line that counts them.
    #[test]
    fn test_the_report_lists_the_guards_refusals_by_rule_with_the_first_reason() {
        let w = RunDir::with_cards(1);
        w.ev("launched", launch('a', "on", &[]));
        denials(
            &w.root,
            &[
                ("worker.bash.publish", "git push publishes \x1b[31mwork"),
                ("worker.tool", "a worker may not call Grep"),
                ("worker.bash.publish", "gh publishes work"),
            ],
        );
        let text = report(&w);
        let attention = section(&text, "Needs your attention", Some("Result"));
        let lines: Vec<&str> = attention.lines().collect();
        assert!(
            lines.contains(
                &"- The run guard refused 2 calls under worker.bash.publish; the first: git push \
                  publishes \\x1b[31mwork"
            ),
            "{attention}"
        );
        assert!(
            lines.contains(
                &"- The run guard refused 1 call under worker.tool; the first: a worker may not \
                  call Grep"
            ),
            "{attention}"
        );
        assert!(!attention.contains("refused 3 calls"), "{attention}");
    }

    #[test]
    fn git_assignment_refusal_keeps_the_first_reason_but_not_the_old_payload() {
        let w = RunDir::with_cards(1);
        w.ev("launched", launch('a', "on", &[]));
        let why = "it gives git an alias through its environment, which may be a push";
        let old = format!(
            "{why}: \"GIT_CONFIG_PARAMETERS='http.extraHeader=helper-marker' 'alias.p=push'\""
        );
        denials(
            &w.root,
            &[
                ("worker.bash.publish", &old),
                ("worker.bash.publish", "git push publishes work"),
            ],
        );
        let text = report(&w);
        assert!(text.contains(&format!(
            "2 calls under worker.bash.publish; the first: {why}"
        )));
        assert!(!text.contains("helper-marker"), "{text}");
    }

    #[test]
    fn test_a_guarded_runs_report_says_nothing_of_the_guard() {
        let w = RunDir::with_cards(1);
        w.ev("launched", launch('a', "on", &[]));
        w.accept(1);
        w.ev("outcome", outcome("complete", "", &[]));
        let text = report(&w);
        assert!(!text.contains("nguarded"), "{text}");
        assert!(!text.contains("Guard"), "{text}");
    }

    #[test]
    fn test_an_unguarded_runs_line_in_runs_md_says_so() {
        for unguarded in [false, true] {
            let mut w = FakeSupervisor::with_options(
                &[card(1), card(2)],
                Options {
                    gates: true,
                    ..Options::default()
                },
            );
            let run_dir = w.start();
            if unguarded {
                append_event(
                    &run_dir,
                    "launched",
                    launch('b', "off", &["guard_not_built"]),
                );
            } else {
                w.guarded();
            }
            w.run();
            w.next();
            w.next();
            let runs = fs::read_to_string(w.docs.join("runs.md")).unwrap();
            let line = runs
                .lines()
                .find(|l| l.contains(run_dir.to_str().unwrap()))
                .unwrap_or_else(|| panic!("no line for the run: {runs}"));
            let outcome = line.split(" | ").nth(2).unwrap();
            let want = if unguarded {
                "complete, unguarded"
            } else {
                "complete"
            };
            assert_eq!(outcome, want, "{line}");
        }
    }

    /// The line a run a leadhand before 0.4.0 started gets in "Needs your attention".
    const BEFORE_0_4: &str =
        "- This run was started by a leadhand before 0.4.0, so it is unguarded";

    #[test]
    fn test_a_run_started_before_0_4_is_named_unguarded() {
        let w = RunDir::started_before_0_4(1);
        w.accept(1);
        w.ev("outcome", outcome("complete", "", &[]));
        let text = report(&w);
        let attention = section(&text, "Needs your attention", Some("Result"));
        // First, before `status`'s attention items.
        assert_eq!(
            attention.lines().find(|l| l.starts_with("- ")),
            Some(BEFORE_0_4),
            "{attention}"
        );
        let result = section(&text, "Result", Some("Evidence"));
        assert!(
            result.lines().any(|l| l == "- Guard: unguarded"),
            "{result}"
        );
        // A marked run never launched says nothing of the guard.
        let w = RunDir::with_cards(1);
        w.accept(1);
        w.ev("outcome", outcome("complete", "", &[]));
        let text = report(&w);
        assert!(!text.contains("nguarded"), "{text}");
    }

    #[test]
    fn test_the_runs_md_line_of_a_run_started_before_0_4_says_unguarded() {
        let mut w = FakeSupervisor::with_options(
            &[card(1), card(2)],
            Options {
                gates: true,
                ..Options::default()
            },
        );
        let run_dir = w.start();
        // As a leadhand before 0.4.0 started it: `run_started` without the mark.
        let events = run_dir.join("events.jsonl");
        let log = fs::read_to_string(&events).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2, "{log}");
        assert!(lines[1].contains("\"requires_leadhand_0_4\""), "{log}");
        fs::write(&events, format!("{}\n", lines[0])).unwrap();
        w.run();
        w.next();
        w.next();
        let runs = fs::read_to_string(w.docs.join("runs.md")).unwrap();
        let line = runs
            .lines()
            .find(|l| l.contains(run_dir.to_str().unwrap()))
            .unwrap_or_else(|| panic!("no line for the run: {runs}"));
        assert_eq!(
            line.split(" | ").nth(2),
            Some("complete, unguarded"),
            "{line}"
        );
    }
}
