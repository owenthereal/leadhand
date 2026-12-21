//! Integration and violations: how a card's work is rebased onto the run tip and
//! fast-forwarded, what a conflict does, unparking, and how a worker that changes the
//! workspace or moves a ref it must leave alone is caught, preserved and re-run, as `start`,
//! `next`, `record` and `unpark` show them.
//!
//! The Rust form of the Python contract suite's `contract_integration` (converted from
//! Python's `test_engine_integration`). `FakeSupervisor` plays the run skill; workers misbehave
//! through a step's `tamper`, which runs in the harness against the workspace. A refusal is
//! exit code 1 with `error: ...` on stderr.
//!
//! Integration outcomes and violations are judged from Git itself: branch tips, ancestry,
//! trees, the refs under refs/leadhand/<run id>/ and their contents, trailers, and the
//! workspace's checkout. The binary's events are asserted beside that, never as the only
//! evidence.
//!
//! `NOTE`, `parked_world` and `unpark`, which later files import, are in `common::engine`.

#[macro_use]
mod common;

use std::collections::BTreeSet;
use std::path::Path;

use common::engine::{
    CARD1, CODEX_CARD, NOTE, RUN, codex_world, files, found, found_by, last, parked_world,
    parked_world_with, requested, run_id, seq, tampering, unpark, with_status, with_verdict,
};
use common::git::{self, commit, current_branch, git_ok, run_git};
use common::json::Json;
use common::rundir::append_event;
use common::supervisor::{
    CardOpts, CliOpts, FakeSupervisor, Options, Step, card, card_with, os_path, run_dir, text,
    truthy,
};
use common::{field, index, jv, n_of, one, pick, read_text, shlex_split};

// --------------------------------------------------------------------------
// Helpers

/// The run branch, read from Git, is at card `n`'s accepted commit; gives that commit
/// (`EngineCase.assert_run_tip_is_accepted`).
macro_rules! assert_run_tip_is_accepted {
    ($w:expr, $n:expr) => {{
        let w: &FakeSupervisor = &$w;
        let sha = accepted_sha(w, $n);
        assert_eq!(w.branch_tip(RUN), sha);
        sha
    }};
}

/// Card `n`'s sha in `{e["card"]: e["sha"] for e in accepted}`: the last accepted event for
/// it; panics (Python's KeyError) when there is none.
#[track_caller]
fn accepted_sha(w: &FakeSupervisor, n: i64) -> String {
    let accepted = w.events("accepted");
    let e = accepted
        .iter()
        .rev()
        .find(|e| e["card"] == n)
        .unwrap_or_else(|| panic!("no accepted event for card {n}: {accepted:?}"));
    text(&e["sha"]).to_string()
}

/// Acts on every action until the dispatch of `kind` for the card; returns it unacted.
#[track_caller]
fn drive_to(w: &mut FakeSupervisor, kind: &str, card_number: i64) -> Json {
    for _ in 0..80 {
        let a = w.next();
        if a["action"] == "dispatch" && a["kind"] == kind && a["card"] == card_number {
            return a;
        }
        w.act(&a);
    }
    panic!("no {kind} dispatch for card {card_number}");
}

/// The worker that started `dispatch_id`.
#[track_caller]
fn worker_of(w: &FakeSupervisor, dispatch_id: &str) -> Json {
    w.events("worker_started")
        .into_iter()
        .find(|e| e["dispatch_id"] == dispatch_id)
        .map(|e| e["worker_id"].clone())
        .unwrap_or_else(|| panic!("no worker_started for {dispatch_id}"))
}

/// The violations of `stage` (`[e for e in violation if e.get("stage") == stage]`).
#[track_caller]
fn staged(w: &FakeSupervisor, stage: &str) -> Vec<Json> {
    w.events("violation")
        .into_iter()
        .filter(|e| e.get("stage").is_some_and(|s| s == stage))
        .collect()
}

/// The refs under refs/leadhand/<run id>/<kind>/, as Git lists them.
#[track_caller]
fn leadhand_refs(w: &FakeSupervisor, kind: &str) -> Vec<String> {
    let prefix = format!("refs/leadhand/{}/{kind}/", text(&w.meta()["run_id"]));
    run_git(&w.repo, &["for-each-ref", "--format=%(refname)", &prefix])
        .lines()
        .map(str::to_string)
        .collect()
}

#[track_caller]
fn on_branch(w: &FakeSupervisor, branch: &str, path: &str) -> bool {
    git_ok(
        &w.repo,
        &["cat-file", "-e", &format!("refs/heads/{branch}:{path}")],
    )
}

/// The cards of the `accepted` events, in order.
#[track_caller]
fn accepted_cards(w: &FakeSupervisor) -> Json {
    field(&w.events("accepted"), "card")
}

/// The text of the file a JSON string names (`Path(v).read_text()`).
#[track_caller]
fn brief(v: &Json) -> String {
    read_text(&os_path(v))
}

/// A list of `items`, as Python's tuple.
fn tuple(items: Vec<Json>) -> Json {
    Json::Arr(items)
}

/// The worker rewrites README.md, naming its dispatch.
fn rewrite_readme(_w: &FakeSupervisor, ws: &Path, a: &Json) {
    let line = format!("rewritten by {}\n", text(&a["dispatch_id"]));
    git::write(ws, &[("README.md", &line)]);
}

/// The worker moves the run branch to its own HEAD: a commit of its own, as no worker rebases
/// now and an integration's card branch is at the run tip.
fn push_run(_w: &FakeSupervisor, ws: &Path, _a: &Json) {
    run_git(
        ws,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "the worker's own commit",
        ],
    );
    run_git(ws, &["update-ref", &format!("refs/heads/{RUN}"), "HEAD"]);
}

const SHARED_ONE: [(&str, &str); 1] = [("src/shared.txt", "card one\n")];
const SHARED_TWO: [(&str, &str); 1] = [("src/shared.txt", "card two\n")];

// --------------------------------------------------------------------------

mod integration {
    use super::*;

    #[test]
    fn test_resumed_parked_card_is_rebased_rereviewed_verified_and_fast_forwarded() {
        let mut w = parked_world();
        assert_json_eq!(accepted_cards(&w), jv("[2]"));
        let run_tip = w.branch_tip(RUN);
        let r = unpark(&w, 1, NOTE);
        assert!(r.stdout_text().contains("card 1 unparked"), "{r}");
        let event = one(w.events("unparked"));
        assert_json_eq!(
            pick(&event, &["kind", "card", "note"]),
            tuple(vec!["unparked".into(), 1.into(), NOTE.into()])
        );
        let actions = w.run();
        assert_eq!(actions.last().expect("an action")["action"], "done");

        assert_eq!(
            w.dispatch_ids()[3..],
            [
                "c1-a1-answer-1",
                "c1-a1-review-1",
                "c1-a1-rereview-1",
                "c1-a1-verify-1"
            ]
        );
        let [answer, _review, rereview, verify] = n_of(w.started[3..].to_vec());
        // the parked worker is resumed with the operator's note as the answer
        assert_json_eq!(
            answer["resume"],
            Json::object([("worker_id", worker_of(&w, "c1-a1-implement-1"))])
        );
        assert!(brief(&answer["brief"]).contains(&format!("> {NOTE}")));

        let intent = one(w.events("integration_started"));
        let rebased = one(w.events("rebased"));
        assert_empty!(w.events("conflict"));
        assert_eq!(intent["onto"], run_tip.as_str());
        assert!(seq(&requested(&w, "c1-a1-review-1")) < seq(&intent));
        assert!(seq(&intent) < seq(&rebased));
        assert!(seq(&rebased) < seq(&requested(&w, "c1-a1-rereview-1")));
        assert!(seq(&requested(&w, "c1-a1-rereview-1")) < seq(&requested(&w, "c1-a1-verify-1")));
        let accept = one(w
            .events("accept_started")
            .into_iter()
            .filter(|e| e["card"] == 1)
            .collect());
        assert!(seq(&requested(&w, "c1-a1-verify-1")) < seq(&accept));

        // the rereview covers the integrated diff; the verifier runs the deck's checks on the
        // card branch
        let tip = text(&rebased["tip"]);
        assert!(brief(&rereview["brief"]).contains(&format!("{run_tip}..{tip}")));
        assert!(rereview["resume"].is_null());
        assert_json_eq!(
            pick(&verify, &["role", "agent"]),
            jv(r#"["verifier", "leadhand:verifier"]"#)
        );
        let vbrief = brief(&verify["brief"]);
        assert!(vbrief.contains("- Test: true"), "{vbrief}");
        assert!(vbrief.contains(CARD1), "{vbrief}");

        assert_eq!(accepted_sha(&w, 1), tip);
        assert_eq!(w.branch_tip(RUN), tip);
        assert!(git_ok(
            &w.repo,
            &["merge-base", "--is-ancestor", &run_tip, tip]
        ));
        for path in [
            "src/card1/c1-a1-implement-1.txt",
            "src/card1/c1-a1-answer-1.txt",
            "src/card2/c2-a1-implement-1.txt",
        ] {
            run_git(&w.repo, &["cat-file", "-e", &format!("{RUN}:{path}")]);
        }
        assert_empty!(w.events("violation"));
        assert_empty!(leadhand_refs(&w, "violations"));
    }

    #[test]
    fn test_integration_conflict_requests_integrate_attempt() {
        let mut w = parked_world_with(&SHARED_ONE, &SHARED_TWO, &["claude"]);
        let run_tip = w.branch_tip(RUN);
        unpark(&w, 1, NOTE);
        let integrate = drive_to(&mut w, "integrate", 1);

        let intent = one(w.events("integration_started"));
        let conflict = one(w.events("conflict"));
        assert_json_eq!(conflict["paths"], jv(r#"["src/shared.txt"]"#));
        assert_empty!(w.events("rebased"));
        // the engine's own rebase was aborted and it replayed the merge itself (E4): the card
        // branch is at the run tip, its commits kept, and checked out with the conflict in the
        // checkout, in no commit
        assert_eq!(w.branch_tip(CARD1), run_tip);
        assert_eq!(
            run_git(&w.repo, &["rev-parse", text(&intent["keep"])]),
            text(&intent["tip"])
        );
        let ws = w.workspace();
        assert_eq!(current_branch(&ws).as_deref(), Some(CARD1));
        assert_eq!(
            run_git(&ws, &["status", "--porcelain", "--untracked-files=no"]),
            " M src/shared.txt"
        );
        // a new attempt on the route of the card's last implementer attempt, not escalated
        let answer = requested(&w, "c1-a1-answer-1");
        assert_json_eq!(
            pick(&integrate, &["dispatch_id", "attempt", "role"]),
            tuple(vec![
                "c1-a2-integrate-1".into(),
                2.into(),
                answer["role"].clone()
            ])
        );
        assert_json_eq!(
            integrate["route"],
            Json::object([
                ("vendor", answer["vendor"].clone()),
                ("model", answer["model"].clone()),
                ("effort", answer["effort"].clone()),
            ])
        );
        assert!(integrate["resume"].is_null());
        let text_ = brief(&integrate["brief"]);
        assert!(text_.contains(&run_tip), "{text_}");
        assert!(text_.contains("src/shared.txt"), "{text_}");

        w.act(&integrate);
        w.run();
        assert_eq!(
            last(&w.dispatch_ids(), 3),
            ["c1-a2-integrate-1", "c1-a2-rereview-1", "c1-a2-verify-1"]
        );
        let rebased = one(w.events("rebased"));
        assert_eq!(rebased["dispatch_id"], "c1-a2-integrate-1");
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        let tip = text(&rebased["tip"]);
        assert_eq!(w.branch_tip(RUN), tip);
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:src/shared.txt")]),
            "card one"
        );
        assert!(git_ok(
            &w.repo,
            &["merge-base", "--is-ancestor", &run_tip, tip]
        ));
    }

    /// Drives the unparked card 1 to its review, then crashes `next` at `point`.
    #[track_caller]
    fn crash_at_rebase(point: &str) -> (FakeSupervisor, Json) {
        let mut w = parked_world();
        unpark(&w, 1, NOTE);
        let review = drive_to(&mut w, "review", 1);
        w.act(&review);
        let r = w.cli_with(
            &os_args!["next", run_dir(&w)],
            CliOpts {
                crash: Some(point),
                ..CliOpts::default()
            },
        );
        assert_eq!(r.code, 97, "{r}");
        let intent = one(w.events("integration_started"));
        assert_empty!(w.events("rebased"));
        (w, intent)
    }

    #[test]
    fn test_crash_after_rebase_before_event_reconciles() {
        let (mut w, intent) = crash_at_rebase("after_rebase");
        let tip = w.branch_tip(CARD1);
        assert_ne!(tip, text(&intent["tip"]));
        assert!(git_ok(
            &w.repo,
            &["merge-base", "--is-ancestor", text(&intent["onto"]), &tip]
        ));
        w.run();
        // a card branch that already contains the run tip counts as rebased: no second rebase
        let rebased = one(w.events("rebased"));
        assert_eq!(rebased["tip"], tip.as_str());
        assert_eq!(w.events("integration_started").len(), 1);
        assert_empty!(w.events("conflict"));
        assert_eq!(accepted_sha(&w, 1), tip);
        assert_eq!(w.branch_tip(RUN), tip);
    }

    #[test]
    fn test_crash_before_rebase_rebases_on_restart() {
        let (mut w, intent) = crash_at_rebase("before_rebase");
        assert_eq!(w.branch_tip(CARD1), text(&intent["tip"]));
        w.run();
        let rebased = one(w.events("rebased"));
        assert!(git_ok(
            &w.repo,
            &[
                "merge-base",
                "--is-ancestor",
                text(&intent["onto"]),
                text(&rebased["tip"])
            ]
        ));
        assert_eq!(w.branch_tip(RUN), text(&rebased["tip"]));
    }

    /// After a crash between the integration's start and its rebase, card 1's branch is moved,
    /// outside any dispatch, to another commit: the rebase that resumes refuses it, naming the
    /// branch, and nothing is rebased (C5).
    #[test]
    fn test_crash_before_rebase_then_a_moved_card_branch_is_not_rebased() {
        let (w, intent) = crash_at_rebase("before_rebase");
        let tip = text(&intent["tip"]).to_string();
        assert_eq!(w.branch_tip(CARD1), tip);
        let tree = format!("{tip}^{{tree}}");
        let moved = run_git(
            &w.repo,
            &["commit-tree", "-p", &tip, "-m", "not card 1's tip", &tree],
        );
        run_git(
            &w.repo,
            &["update-ref", &format!("refs/heads/{CARD1}"), &moved],
        );
        let r = w.cli(&os_args!["next", run_dir(&w)]);
        assert_empty!(w.events("rebased"));
        assert_empty!(w.events("conflict"));
        assert_eq!(w.branch_tip(CARD1), moved);
        assert_eq!(r.code, 1, "{r}");
        assert_eq!(
            r.stderr_text(),
            format!(
                "error: card 1: integration refused: the card branch {CARD1} is at {moved}, \
                 not at the tip the run recorded for it, {tip}\n"
            ),
            "{r}"
        );
    }

    #[test]
    fn test_failed_verification_escalates() {
        let mut w = parked_world();
        unpark(&w, 1, NOTE);
        w.script(
            1,
            "verify",
            [Step {
                result: Some("fail".into()),
                ..Step::default()
            }],
        );
        w.run();
        let ids = w.dispatch_ids();
        assert!(ids.iter().any(|i| i == "c1-a1-verify-1"), "{ids:?}");
        assert!(ids.iter().any(|i| i == "c1-a2-implement-1"), "{ids:?}");
        // the escalated attempt's tip is verified again before it is accepted
        assert_eq!(ids.last().expect("a dispatch"), "c1-a2-verify-1");
        let verify = requested(&w, "c1-a2-verify-1");
        assert_eq!(verify["extra"]["tip"], accepted_sha(&w, 1).as_str());
        assert_run_tip_is_accepted!(w, 1);
        assert!(on_branch(&w, RUN, "src/card1/c1-a2-implement-1.txt"));
    }
}

mod unpark {
    use super::*;

    #[test]
    fn test_unpark_without_a_known_worker_starts_a_fresh_attempt() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        let first = w.next();
        assert_eq!(first["dispatch_id"], "c1-a1-implement-1");
        w.cli(&os_args![
            "record",
            run_dir(&w),
            "park",
            "--card",
            "1",
            "--reason",
            "operator wants to look first"
        ])
        .ok();
        unpark(&w, 1, NOTE);
        let a = w.next();
        assert_json_eq!(
            pick(&a, &["action", "kind", "dispatch_id", "resume"]),
            jv(r#"["dispatch", "implement", "c1-a1-implement-2", null]"#)
        );
        assert!(brief(&a["brief"]).contains(NOTE));
        w.act(&a);
        w.run();
        assert_json_eq!(accepted_cards(&w), jv("[1]"));
        assert_run_tip_is_accepted!(w, 1);
        assert!(on_branch(&w, RUN, "src/card1/c1-a1-implement-2.txt"));
    }

    #[test]
    fn test_unparked_codex_card_resumes_its_codex_worker() {
        // A Codex worker that recorded its session can still be reached: the note answers it,
        // instead of a fresh worker starting without its context.
        let mut w = codex_world(
            &[
                card_with(
                    1,
                    CardOpts {
                        route: Some(CODEX_CARD),
                        ..CardOpts::default()
                    },
                ),
                card(2),
            ],
            Options::default(),
        );
        w.session("supervisor-1");
        w.start();
        w.script(1, "implement", [with_status("QUESTION")]);
        w.parks
            .insert(1, "decision needed: storage format".to_string());
        w.run();
        w.parks.remove(&1).expect("card 1's park");
        unpark(&w, 1, NOTE);
        w.run();
        let ids = w.dispatch_ids();
        assert!(
            !ids.iter().any(|i| i == "c1-a1-implement-2"),
            "a fresh worker replaced the Codex one: {ids:?}"
        );
        assert!(ids.iter().any(|i| i == "c1-a1-answer-1"), "{ids:?}");
        let ans = requested(&w, "c1-a1-answer-1");
        assert_json_eq!(
            pick(&ans, &["resumes", "vendor"]),
            jv(r#"["c1-a1-implement-1", "codex"]"#)
        );
    }

    /// Covers limit M6 (run forgery): `unpark` has no caller check; any process that can run
    /// the CLI can unpark a card of the run.
    #[test]
    fn test_unpark_cli_appends_unparked_and_refuses_a_card_not_parked() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.next();
        let rd = run_dir(&w);
        let r = w.cli(&os_args!["unpark", rd, "--card", "1", "--note", NOTE]);
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().starts_with("error: "), "{r}");
        assert!(r.stderr_text().contains("not parked"), "{r}");
        assert_empty!(w.events("unparked"));
        w.cli(&os_args![
            "record", rd, "park", "--card", "1", "--reason", "hold"
        ])
        .ok();
        let r = w.cli(&os_args!["unpark", rd, "--card", "1", "--note", NOTE]);
        assert_eq!(r.code, 0, "{r}");
        let event = one(w.events("unparked"));
        assert_json_eq!(
            pick(&event, &["card", "note"]),
            tuple(vec![1.into(), NOTE.into()])
        );
        for note in [NOTE, "  "] {
            // no longer parked; an empty note
            let r = w.cli(&os_args!["unpark", rd, "--card", "1", "--note", note]);
            assert_eq!(r.code, 1, "{r}");
            assert!(r.stderr_text().starts_with("error: "), "{r}");
        }
        assert_eq!(w.events("unparked").len(), 1);
    }
}

mod violations {
    use super::*;

    /// One card, whose first `kind` dispatch takes `first` and the next a plain step.
    #[track_caller]
    fn world(kind: &str, first: Step) -> FakeSupervisor {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.script(1, kind, [first, Step::default()]);
        w
    }

    /// The voided dispatch was re-run on the same route by a fresh worker, and the workspace
    /// is back on the card branch, clean.
    #[track_caller]
    fn check_rerun(w: &FakeSupervisor, kind: &str, voided: &str, rerun: &str) {
        let ids = w.dispatch_ids();
        assert!(ids.iter().any(|i| i == voided), "{ids:?}");
        assert!(ids.iter().any(|i| i == rerun), "{ids:?}");
        let (old, new) = (requested(w, voided), requested(w, rerun));
        assert_json_eq!(
            pick(
                &new,
                &["dispatch_kind", "vendor", "model", "effort", "role"]
            ),
            tuple(vec![
                kind.into(),
                old["vendor"].clone(),
                old["model"].clone(),
                old["effort"].clone(),
                old["role"].clone()
            ])
        );
        assert!(new["resume_worker"].is_null(), "{new}");
        let ws = w.workspace();
        assert_eq!(current_branch(&ws).as_deref(), Some(CARD1));
        assert_eq!(
            run_git(&ws, &["status", "--porcelain", "--untracked-files=no"]),
            ""
        );
    }

    #[test]
    fn test_reviewer_tracked_change_voids_review_and_reruns() {
        let tamper = |_w: &FakeSupervisor, ws: &Path, _a: &Json| {
            git::write(ws, &[("README.md", "changed by the reviewer\n")]);
        };
        let mut w = world(
            "review",
            Step {
                verdict: Some("defects".into()),
                ..tampering(tamper)
            },
        );
        w.run();
        assert_eq!(
            w.dispatch_ids(),
            ["c1-a1-implement-1", "c1-a1-review-1", "c1-a1-review-2"]
        );
        let v = one(found(&w));
        let run_id = run_id(&w);
        let violation_ref = format!("refs/leadhand/{run_id}/violations/1");
        assert_json_eq!(
            pick(&v, &["dispatch_id", "paths", "ref"]),
            tuple(vec![
                "c1-a1-review-1".into(),
                jv(r#"["README.md"]"#),
                violation_ref.as_str().into()
            ])
        );
        assert_eq!(leadhand_refs(&w, "violations"), [violation_ref.as_str()]);
        // the voided defects verdict never counted: no fix round, the re-run's verdict decided
        assert_empty!(w.events("fix_round"));
        assert_json_eq!(
            field(&w.events("verdict_recorded"), "dispatch_id"),
            jv(r#"["c1-a1-review-2"]"#)
        );
        check_rerun(&w, "review", "c1-a1-review-1", "c1-a1-review-2");
        assert_eq!(
            run_git(
                &w.repo,
                &["show", &format!("{}:README.md", text(&v["ref"]))]
            ),
            "changed by the reviewer"
        );
        assert_eq!(read_text(&w.workspace().join("README.md")), "hello\n");
        assert_json_eq!(accepted_cards(&w), jv("[1]"));
        assert_run_tip_is_accepted!(w, 1);
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:README.md")]),
            "hello"
        );
    }

    #[test]
    fn test_reviewer_moving_head_is_violation() {
        let tamper = |_w: &FakeSupervisor, ws: &Path, _a: &Json| {
            commit(
                ws,
                &[("src/reviewer.txt", "by the reviewer\n")],
                "reviewer commit",
            );
        };
        let mut w = world("review", tampering(tamper));
        w.run();
        let v = one(found(&w));
        assert!(truthy(&v["head_moved"]), "{v}");
        check_rerun(&w, "review", "c1-a1-review-1", "c1-a1-review-2");
        let impl_tip = w
            .events("result_recorded")
            .into_iter()
            .find(|e| e["dispatch_id"] == "c1-a1-implement-1")
            .map(|e| text(&e["tip"]).to_string())
            .expect("the implementer's result");
        assert_eq!(
            requested(&w, "c1-a1-review-1")["expected_head"],
            impl_tip.as_str()
        );
        assert_eq!(w.events("accepted")[0]["sha"], impl_tip.as_str());
        assert_eq!(w.branch_tip(RUN), impl_tip);
        assert!(!on_branch(&w, RUN, "src/reviewer.txt"));
        // the reviewer's commit is preserved, not lost
        assert_eq!(
            run_git(
                &w.repo,
                &["show", &format!("{}:src/reviewer.txt", text(&v["ref"]))]
            ),
            "by the reviewer"
        );
        let card_ref = format!("refs/heads/{CARD1}");
        let moved = &v["refs"][card_ref.as_str()];
        assert_eq!(moved["old"], impl_tip.as_str());
        let keep = text(&v["preserved"][card_ref.as_str()]);
        assert_eq!(run_git(&w.repo, &["rev-parse", keep]), text(&moved["new"]));
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{keep}:src/reviewer.txt")]),
            "by the reviewer"
        );
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{keep}^")]),
            impl_tip
        );
    }

    #[test]
    fn test_reviewer_hiding_an_edit_behind_an_index_flag_is_violation() {
        // Codex 4554880076: assume-unchanged or skip-worktree hides an edit from status and
        // diff.
        for flag in ["--assume-unchanged", "--skip-worktree"] {
            let tamper = move |_w: &FakeSupervisor, ws: &Path, _a: &Json| {
                run_git(ws, &["update-index", flag, "README.md"]);
                git::write(ws, &[("README.md", "edited by the reviewer, hidden\n")]);
            };
            let mut w = world("review", tampering(tamper));
            w.run();
            let v = one(found(&w));
            assert_eq!(v["dispatch_id"], "c1-a1-review-1", "flag={flag}");
            assert!(
                common::json_in("README.md", &v["paths"]),
                "flag={flag}: {v}"
            );
            assert_json_eq!(v["hidden"], jv(r#"["README.md"]"#), "flag={flag}");
            check_rerun(&w, "review", "c1-a1-review-1", "c1-a1-review-2");
            let ws = w.workspace();
            assert_eq!(
                run_git(&ws, &["ls-files", "-v", "--", "README.md"]),
                "H README.md",
                "flag={flag}"
            );
            assert_eq!(read_text(&ws.join("README.md")), "hello\n", "flag={flag}");
            assert_eq!(
                run_git(
                    &w.repo,
                    &["show", &format!("{}:README.md", text(&v["ref"]))]
                ),
                "edited by the reviewer, hidden",
                "flag={flag}"
            );
        }
    }

    #[test]
    fn test_a_partial_commit_takes_an_edit_hidden_behind_an_index_flag() {
        // The Python test called engine._commit_partial; its outside effect is the partial
        // commit a cancel makes of a stopped Claude implementer's work (R42).
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.session("supervisor-1");
        w.start();
        let a = w.next();
        let worker = w.launch(&a);
        let ws = w.workspace();
        run_git(&ws, &["update-index", "--assume-unchanged", "README.md"]);
        git::write(&ws, &[("README.md", "a stopped worker's hidden edit\n")]);
        let rd = run_dir(&w);
        w.cli(&os_args!["cancel", rd]).ok();
        assert_eq!(w.next()["action"], "stop_worker");
        let did = text(&a["dispatch_id"]);
        let event = w
            .cli(&os_args![
                "record",
                rd,
                "result",
                "--dispatch",
                did,
                "--worker",
                worker,
                "--reply",
                "Status: SPENT (time limit)",
                "--stopped"
            ])
            .ok()
            .json();
        assert!(event.get("committed").is_some(), "{event}");
        assert_eq!(
            run_git(&ws, &["show", "HEAD:README.md"]),
            "a stopped worker's hidden edit"
        );
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("refs/heads/{CARD1}")]),
            text(&event["committed"])
        );
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{CARD1}:README.md")]),
            "a stopped worker's hidden edit"
        );
        let trailer = run_git(
            &w.repo,
            &[
                "log",
                "-1",
                "--format=%(trailers:key=Leadhand-Dispatch,valueonly)",
                CARD1,
            ],
        );
        assert_eq!(trailer, did);
    }

    #[test]
    fn test_verifier_staged_change_is_violation() {
        let mut w = parked_world();
        unpark(&w, 1, NOTE);
        let tamper = |_w: &FakeSupervisor, ws: &Path, _a: &Json| {
            git::write(
                ws,
                &[(
                    "src/card1/c1-a1-implement-1.txt",
                    "staged by the verifier\n",
                )],
            );
            run_git(ws, &["add", "--", "src/card1/c1-a1-implement-1.txt"]);
        };
        w.script(1, "verify", [tampering(tamper), Step::default()]);
        w.run();
        let v = one(found(&w));
        assert_eq!(v["dispatch_id"], "c1-a1-verify-1");
        assert!(truthy(&v["index_dirty"]), "{v}");
        assert!(!truthy(&v["head_moved"]), "{v}");
        check_rerun(&w, "verify", "c1-a1-verify-1", "c1-a1-verify-2");
        assert_json_eq!(
            requested(&w, "c1-a1-verify-2")["extra"],
            requested(&w, "c1-a1-verify-1")["extra"]
        );
        assert_eq!(
            w.dispatch_ids().last().expect("a dispatch"),
            "c1-a1-verify-2"
        );
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        assert_eq!(
            run_git(
                &w.repo,
                &["show", &format!("{RUN}:src/card1/c1-a1-implement-1.txt")]
            ),
            "c1-a1-implement-1"
        );
        assert_eq!(
            run_git(
                &w.repo,
                &[
                    "show",
                    &format!("{}^2:src/card1/c1-a1-implement-1.txt", text(&v["ref"]))
                ]
            ),
            "staged by the verifier"
        );
    }

    #[test]
    fn test_violation_preserves_index_and_worktree_on_ref() {
        let tamper = |_w: &FakeSupervisor, ws: &Path, _a: &Json| {
            git::write(ws, &[("README.md", "staged\n")]);
            run_git(ws, &["add", "--", "README.md"]);
            git::write(
                ws,
                &[
                    ("README.md", "unstaged\n"),
                    ("build/out.txt", "untracked output\n"),
                ],
            );
        };
        let mut w = world("review", tampering(tamper));
        w.run();
        let v = one(found(&w));
        assert!(truthy(&v["index_dirty"]), "{v}");
        assert_json_eq!(v["paths"], jv(r#"["README.md"]"#));
        let done = one(staged(&w, "restored"));
        assert_json_eq!(done["ref"], v["ref"]);
        let vref = text(&v["ref"]);
        assert_eq!(run_git(&w.repo, &["rev-parse", vref]), text(&done["saved"]));
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{vref}:README.md")]),
            "unstaged"
        );
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{vref}^2:README.md")]),
            "staged"
        );
        let ws = w.workspace();
        assert_eq!(read_text(&ws.join("README.md")), "hello\n");
        assert_eq!(read_text(&ws.join("build/out.txt")), "untracked output\n");
        check_rerun(&w, "review", "c1-a1-review-1", "c1-a1-review-2");
    }

    #[test]
    fn test_untracked_build_output_is_not_a_violation() {
        let tamper = |_w: &FakeSupervisor, ws: &Path, _a: &Json| {
            git::write(ws, &[("build/out.txt", "output\n")]);
        };
        let mut w = world("review", tampering(tamper));
        w.run();
        assert_empty!(w.events("violation"));
        assert_eq!(w.dispatch_ids(), ["c1-a1-implement-1", "c1-a1-review-1"]);
        assert_empty!(leadhand_refs(&w, "violations"));
        assert_eq!(read_text(&w.workspace().join("build/out.txt")), "output\n");
        assert!(!on_branch(&w, RUN, "build/out.txt"));
    }

    /// Covers R14.
    #[test]
    fn test_reviewer_committing_on_run_branch_and_returning_to_card_tip_is_violation() {
        let tamper = |_w: &FakeSupervisor, ws: &Path, _a: &Json| {
            let back = current_branch(ws).expect("a checked-out branch");
            run_git(ws, &["checkout", "--quiet", RUN]);
            commit(
                ws,
                &[("src/sneaky.txt", "on the run branch\n")],
                "reviewer commit on the run branch",
            );
            run_git(ws, &["checkout", "--quiet", &back]);
        };
        let mut w = world("review", tampering(tamper));
        let base = w.base.clone();
        w.run();
        let run_ref = format!("refs/heads/{RUN}");
        let req = requested(&w, "c1-a1-review-1");
        assert_eq!(req["refs"][run_ref.as_str()], base.as_str());
        let v = one(found(&w));
        assert!(!truthy(&v["head_moved"]), "{v}");
        assert!(v["ref"].is_null(), "{v}");
        let moved = &v["refs"][run_ref.as_str()];
        assert_eq!(moved["old"], base.as_str());
        let run_id = run_id(&w);
        let keep = text(&v["preserved"][run_ref.as_str()]);
        assert_eq!(
            keep,
            format!("refs/leadhand/{run_id}/violations/1-heads-leadhand-demo")
        );
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{keep}:src/sneaky.txt")]),
            "on the run branch"
        );
        assert_eq!(leadhand_refs(&w, "violations"), [keep]);
        check_rerun(&w, "review", "c1-a1-review-1", "c1-a1-review-2");
        // the run branch was put back before acceptance, so it holds only the card's work
        let accepted = text(&w.events("accepted")[0]["sha"]).to_string();
        assert_eq!(w.branch_tip(RUN), accepted);
        assert!(!git_ok(
            &w.repo,
            &["cat-file", "-e", &format!("{RUN}:src/sneaky.txt")]
        ));
        assert_eq!(run_git(&w.repo, &["rev-parse", &format!("{RUN}^")]), base);
    }

    /// A check violation's `restored` record lists the refs it preserved, as its `found` record
    /// does.
    #[test]
    fn test_a_restored_violation_lists_the_refs_it_preserved() {
        let tamper = |_w: &FakeSupervisor, ws: &Path, _a: &Json| {
            let back = current_branch(ws).expect("a checked-out branch");
            run_git(ws, &["checkout", "--quiet", RUN]);
            commit(
                ws,
                &[("src/sneaky.txt", "on the run branch\n")],
                "reviewer commit on the run branch",
            );
            run_git(ws, &["checkout", "--quiet", &back]);
        };
        let mut w = world("review", tampering(tamper));
        w.run();
        let v = one(found(&w));
        let done = one(staged(&w, "restored"));
        let keep = format!(
            "refs/leadhand/{}/violations/1-heads-leadhand-demo",
            run_id(&w)
        );
        assert_json_eq!(
            done.get("preserved").cloned().unwrap_or(Json::Null),
            Json::object([(format!("refs/heads/{RUN}").as_str(), keep.as_str().into())]),
            "{done}"
        );
        assert_json_eq!(done["preserved"], v["preserved"]);
    }

    #[test]
    fn test_reviewer_creating_and_deleting_refs_is_violation() {
        // R14': under refs/leadhand/ only this run's namespace is watched.
        let tamper = |world: &FakeSupervisor, ws: &Path, _a: &Json| {
            let run_id = text(&world.meta()["run_id"]).to_string();
            run_git(ws, &["branch", "leadhand/demo--card-7"]);
            run_git(
                ws,
                &[
                    "update-ref",
                    &format!("refs/leadhand/{run_id}/elsewhere/note"),
                    "HEAD",
                ],
            );
            run_git(ws, &["update-ref", "refs/leadhand/other-run/note", "HEAD"]);
            run_git(ws, &["update-ref", "-d", &format!("refs/heads/{RUN}")]);
        };
        let mut w = world("review", tampering(tamper));
        w.run();
        let run_id = run_id(&w);
        let note = format!("refs/leadhand/{run_id}/elsewhere/note");
        let run_ref = format!("refs/heads/{RUN}");
        let v = one(found(&w));
        let refs: BTreeSet<String> = v["refs"].keys().into_iter().collect();
        let want: BTreeSet<String> = [
            "refs/heads/leadhand/demo--card-7".to_string(),
            note.clone(),
            run_ref.clone(),
        ]
        .into();
        assert_eq!(refs, want);
        assert!(v["refs"][run_ref.as_str()]["new"].is_null(), "{v}");
        assert!(v["refs"][note.as_str()]["old"].is_null(), "{v}");
        for r in ["refs/heads/leadhand/demo--card-7", note.as_str()] {
            assert!(
                !git_ok(&w.repo, &["show-ref", "--verify", "--quiet", r]),
                "{r}"
            );
        }
        // another run's ref is not this run's business: left alone
        assert!(git_ok(
            &w.repo,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                "refs/leadhand/other-run/note"
            ]
        ));
        check_rerun(&w, "review", "c1-a1-review-1", "c1-a1-review-2");
        assert_json_eq!(accepted_cards(&w), jv("[1]"));
        // the deleted run branch was put back, and the card fast-forwarded onto it
        assert_run_tip_is_accepted!(w, 1);
        assert_eq!(run_git(&w.repo, &["rev-parse", &format!("{RUN}^")]), w.base);
    }

    /// D21: a reviewer commits on its card branch, moves the run branch to that commit, makes
    /// a ref under this run's `refs/leadhand/<run id>/` and tags the commit. Only the run's own
    /// refs are put back, each first kept on a ref of the run's: the card branch and the run
    /// branch hold none of the reviewer's commit, the note is gone, and the commit is on the
    /// violation's refs. The tag, a ref outside the run, still names the reviewer's commit,
    /// and the violation names it in `shared_refs`. The review is void and runs again.
    #[test]
    fn test_only_the_runs_own_refs_are_put_back() {
        let tamper = |world: &FakeSupervisor, ws: &Path, _a: &Json| {
            let run_id = text(&world.meta()["run_id"]).to_string();
            commit(
                ws,
                &[("src/sneaky.txt", "the reviewer's commit\n")],
                "reviewer commit on the card branch",
            );
            run_git(ws, &["update-ref", &format!("refs/heads/{RUN}"), "HEAD"]);
            run_git(
                ws,
                &[
                    "update-ref",
                    &format!("refs/leadhand/{run_id}/note"),
                    "HEAD",
                ],
            );
            run_git(ws, &["tag", "reviewed"]);
        };
        let mut w = world("review", tampering(tamper));
        w.run();
        let run_ref = format!("refs/heads/{RUN}");
        let note = format!("refs/leadhand/{}/note", run_id(&w));
        let v = one(found(&w));
        let sneaky = text(&v["refs"][run_ref.as_str()]["new"]).to_string();
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{sneaky}:src/sneaky.txt")]),
            "the reviewer's commit"
        );
        // The run's own: the workspace saved on the violation's ref, each moved ref's commit on
        // a ref of its own, and each put back.
        let card_ref = format!("refs/heads/{CARD1}");
        assert!(truthy(&v["head_moved"]), "{v}");
        assert_eq!(run_git(&w.repo, &["rev-parse", text(&v["ref"])]), sneaky);
        let refs: BTreeSet<String> = v["refs"].keys().into_iter().collect();
        let own = BTreeSet::from([card_ref.clone(), note.clone(), run_ref.clone()]);
        assert_eq!(refs, own);
        for name in &own {
            let keep = text(&v["preserved"][name.as_str()]);
            assert_eq!(run_git(&w.repo, &["rev-parse", keep]), sneaky, "{name}");
        }
        assert!(!git_ok(
            &w.repo,
            &["show-ref", "--verify", "--quiet", &note]
        ));
        check_rerun(&w, "review", "c1-a1-review-1", "c1-a1-review-2");
        let accepted = assert_run_tip_is_accepted!(w, 1);
        assert_ne!(accepted, sneaky);
        assert!(!on_branch(&w, RUN, "src/sneaky.txt"));
        assert!(!on_branch(&w, CARD1, "src/sneaky.txt"));
        // Outside the run: kept as found, and named.
        assert_eq!(
            run_git(&w.repo, &["rev-parse", "refs/tags/reviewed"]),
            sneaky
        );
        assert_json_eq!(
            v["shared_refs"],
            Json::object([(
                "refs/tags/reviewed",
                Json::object([("old", Json::Null), ("new", sneaky.as_str().into())]),
            )]),
            "{v}"
        );
    }

    #[test]
    fn test_violation_interrupted_before_restore_still_voids_on_restart() {
        // The Python test made engine.preserve_and_restore raise. Here a ref under the
        // violation ref's name (made before the run dispatches anything, so no worker moved
        // it) blocks Git from creating that ref: the restore fails part way, after `found` is
        // recorded.
        let tamper = |_w: &FakeSupervisor, ws: &Path, _a: &Json| {
            git::write(ws, &[("README.md", "changed by the reviewer\n")]);
        };
        let mut w = world(
            "review",
            Step {
                verdict: Some("defects".into()),
                ..tampering(tamper)
            },
        );
        let run_id = run_id(&w);
        let vref = format!("refs/leadhand/{run_id}/violations/1");
        let blocker = format!("{vref}/blocker");
        run_git(&w.repo, &["update-ref", &blocker, &w.base]);
        let review = drive_to(&mut w, "review", 1);
        w.act(&review);
        let r = w.cli(&os_args!["next", run_dir(&w)]);
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().starts_with("error: "), "{r}");
        let v = one(found(&w));
        assert_eq!(v["ref"], vref.as_str());
        assert_empty!(staged(&w, "restored"));
        // nothing was restored: the reviewer's edit is still in the workspace, and no ref
        // saved it
        assert_eq!(
            read_text(&w.workspace().join("README.md")),
            "changed by the reviewer\n"
        );
        assert!(!git_ok(
            &w.repo,
            &["show-ref", "--verify", "--quiet", &vref]
        ));
        run_git(&w.repo, &["update-ref", "-d", &blocker]);
        w.run();
        assert_eq!(found(&w).len(), 1);
        let done = one(staged(&w, "restored"));
        assert_eq!(done["ref"], vref.as_str());
        assert_eq!(
            run_git(
                &w.repo,
                &["show", &format!("{}:README.md", text(&done["ref"]))]
            ),
            "changed by the reviewer"
        );
        assert_json_eq!(
            field(&w.events("verdict_recorded"), "dispatch_id"),
            jv(r#"["c1-a1-review-2"]"#)
        );
        check_rerun(&w, "review", "c1-a1-review-1", "c1-a1-review-2");
        assert_eq!(read_text(&w.workspace().join("README.md")), "hello\n");
    }

    #[test]
    fn test_voided_reviews_do_not_spend_the_retry_budget() {
        let tamper = |_w: &FakeSupervisor, ws: &Path, _a: &Json| {
            git::write(ws, &[("README.md", "changed\n")]);
        };
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.script(
            1,
            "review",
            [
                Step {
                    status: Some("SPENT".into()),
                    ..tampering(tamper)
                },
                Step {
                    status: Some("SPENT".into()),
                    ..tampering(tamper)
                },
                with_status("SPENT"),
                Step::default(),
            ],
        );
        w.run();
        assert_eq!(found(&w).len(), 2);
        assert_empty!(w.events("parked"));
        assert_json_eq!(accepted_cards(&w), jv("[1]"));
        let run_id = run_id(&w);
        assert_eq!(
            leadhand_refs(&w, "violations"),
            [
                format!("refs/leadhand/{run_id}/violations/1"),
                format!("refs/leadhand/{run_id}/violations/2")
            ]
        );
        for r in leadhand_refs(&w, "violations") {
            assert_eq!(
                run_git(&w.repo, &["show", &format!("{r}:README.md")]),
                "changed"
            );
        }
        assert_run_tip_is_accepted!(w, 1);
        assert!(on_branch(&w, RUN, "src/card1/c1-a1-implement-1.txt"));
    }
}

mod one_card_in_flight {
    use super::*;

    /// Covers R31 (one card in flight).
    #[test]
    fn test_unpark_while_another_card_is_in_flight_waits() {
        // Review repro: unparking card 1 while card 2's review is requested must not
        // interleave.
        let mut w = FakeSupervisor::new(&[card(1), card(2)]);
        w.start();
        w.script(1, "implement", [with_status("QUESTION")]);
        w.parks.insert(1, "product decision".to_string());
        let review = drive_to(&mut w, "review", 2);
        w.parks.remove(&1).expect("card 1's park"); // Python's `del`: a KeyError when missing
        unpark(&w, 1, "go");
        assert_json_eq!(w.next()["dispatch_id"], review["dispatch_id"]);
        w.run();
        let ids = w.dispatch_ids();
        let accepted = w.events("accepted");
        assert_json_eq!(field(&accepted, "card"), jv("[2, 1]"));
        // nothing for card 1 was dispatched until card 2 was accepted
        let accept2 = seq(&accepted[0]);
        let later: Vec<Json> = w
            .events("dispatch_requested")
            .into_iter()
            .filter(|e| e["card"] == 1 && e["dispatch_id"] != "c1-a1-implement-1")
            .collect();
        assert!(!later.is_empty());
        let later_ids = field(&later, "dispatch_id"); // Python's message, built eagerly
        assert!(later.iter().all(|e| seq(e) > accept2), "{later_ids}");
        let not_implementer: Vec<Json> = w
            .events("violation")
            .into_iter()
            .filter(|e| e.get("by").is_none_or(|b| b != "implementer"))
            .collect();
        assert_empty!(not_implementer);
        assert_empty!(leadhand_refs(&w, "violations"));
        let tip = w.branch_tip(RUN);
        assert_eq!(accepted[1]["sha"], tip.as_str());
        for path in [
            "src/card1/c1-a1-implement-1.txt",
            "src/card2/c2-a1-implement-1.txt",
        ] {
            run_git(&w.repo, &["cat-file", "-e", &format!("{RUN}:{path}")]);
        }
        assert!(ids.iter().any(|i| i == "c1-a1-verify-1"), "{ids:?}");
    }

    #[test]
    fn test_engine_ref_moves_after_dispatch_are_not_violations() {
        let engine_moves = |world: &FakeSupervisor, ws: &Path, _a: &Json| {
            // what the engine records while the review runs: card 2 accepted on the run branch
            let tree = run_git(ws, &["rev-parse", &format!("{}^{{tree}}", world.base)]);
            let other = run_git(
                ws,
                &["commit-tree", "-p", &world.base, "-m", "card 2", &tree],
            );
            run_git(
                ws,
                &[
                    "update-ref",
                    &format!("refs/heads/{RUN}"),
                    &other,
                    &world.base,
                ],
            );
            append_event(
                &run_dir(world),
                "accepted",
                [("card", Json::from(2)), ("sha", Json::from(other))],
            );
        };
        let mut w = FakeSupervisor::new(&[card(1), card(2)]);
        w.start();
        w.script(1, "review", [tampering(engine_moves)]);
        w.run();
        assert_empty!(w.events("violation"));
        assert_eq!(
            w.dispatch_ids()[..2],
            ["c1-a1-implement-1", "c1-a1-review-1"]
        );
        assert!(!w.dispatch_ids().iter().any(|i| i == "c1-a1-review-2"));
        let cards: BTreeSet<i64> = w
            .events("accepted")
            .iter()
            .map(|e| e["card"].as_i64().expect("an integer card"))
            .collect();
        assert_eq!(cards, BTreeSet::from([1, 2]));
        assert_empty!(leadhand_refs(&w, "violations"));
    }
}

mod fix_round1 {
    use super::*;

    /// Card 1 parks on a question, card 2 is accepted, both writing src/shared.txt; card 1 is
    /// unparked.
    #[track_caller]
    fn conflicted() -> FakeSupervisor {
        let w = parked_world_with(&SHARED_ONE, &SHARED_TWO, &["claude"]);
        unpark(&w, 1, NOTE);
        w
    }

    /// Covers R31 (the violation cap).
    #[test]
    fn test_repeated_check_violations_park_the_card() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.script(1, "review", (0..5).map(|_| tampering(rewrite_readme)));
        w.run();
        assert_eq!(found(&w).len(), 3);
        let reviews: Vec<String> = w
            .dispatch_ids()
            .into_iter()
            .filter(|i| i.contains("review"))
            .collect();
        assert_eq!(
            reviews,
            ["c1-a1-review-1", "c1-a1-review-2", "c1-a1-review-3"]
        );
        let parked = one(w.events("parked"));
        assert_eq!(parked["reason"], "checks change tracked files: README.md");
        assert_empty!(w.events("accepted"));
        assert_eq!(read_text(&w.workspace().join("README.md")), "hello\n");
        let run_id = run_id(&w);
        let refs = leadhand_refs(&w, "violations");
        let want: Vec<String> = (1..=3)
            .map(|n| format!("refs/leadhand/{run_id}/violations/{n}"))
            .collect();
        assert_eq!(refs, want);
        for (n, r) in refs.iter().enumerate() {
            assert_eq!(
                run_git(&w.repo, &["show", &format!("{r}:README.md")]),
                format!("rewritten by c1-a1-review-{}", n + 1)
            );
        }
        assert_eq!(w.branch_tip(RUN), w.base);
    }

    #[test]
    fn test_unpark_after_relaunch_starts_fresh_attempt_with_note() {
        let mut w = parked_world();
        w.session("supervisor-2"); // relaunched: the parked worker died with the old session
        unpark(&w, 1, NOTE);
        let a = w.next();
        assert_json_eq!(
            pick(&a, &["kind", "dispatch_id", "resume"]),
            jv(r#"["implement", "c1-a1-implement-2", null]"#)
        );
        assert!(brief(&a["brief"]).contains(NOTE));
        let started = w
            .events("worker_started")
            .into_iter()
            .find(|e| e["dispatch_id"] == "c1-a1-implement-1")
            .expect("the first implementer's worker_started");
        assert_eq!(started["session"], "supervisor-1");
        w.act(&a);
        w.run();
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        assert_run_tip_is_accepted!(w, 1);
        for path in [
            "src/card1/c1-a1-implement-2.txt",
            "src/card2/c2-a1-implement-1.txt",
        ] {
            assert!(on_branch(&w, RUN, path), "{path}");
        }
    }

    #[test]
    fn test_operation_left_in_progress_voids_the_attempt_and_is_preserved() {
        let leave_merge = |_w: &FakeSupervisor, ws: &Path, _a: &Json| {
            let back = current_branch(ws).expect("a checked-out branch");
            run_git(ws, &["checkout", "--quiet", "-b", "side"]);
            commit(ws, &[("README.md", "side\n")], "side change");
            run_git(ws, &["checkout", "--quiet", &back]);
            run_git(ws, &["merge", "--quiet", "--no-ff", "--no-commit", "side"]);
            run_git(ws, &["branch", "-D", "side"]);
        };
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.script(1, "implement", [tampering(leave_merge), Step::default()]);
        w.run();
        assert_eq!(
            w.dispatch_ids()[..2],
            ["c1-a1-implement-1", "c1-a1-implement-2"]
        );
        // G5: an operation in progress at the handback voids the attempt.
        let v = one(found(&w));
        let run_id = run_id(&w);
        assert_json_eq!(
            pick(&v, &["operation", "dispatch_id", "ref"]),
            tuple(vec![
                "merge".into(),
                "c1-a1-implement-1".into(),
                format!("refs/leadhand/{run_id}/violations/1").into()
            ])
        );
        let vref = text(&v["ref"]);
        assert_eq!(leadhand_refs(&w, "violations"), [vref]);
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{vref}:README.md")]),
            "side"
        );
        let ws = w.workspace();
        assert!(!git_ok(
            &ws,
            &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"]
        ));
        assert_eq!(current_branch(&ws).as_deref(), Some(CARD1));
        assert_json_eq!(accepted_cards(&w), jv("[1]"));
        assert_run_tip_is_accepted!(w, 1);
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:README.md")]),
            "hello"
        );
    }

    #[test]
    fn test_implementer_leftovers_are_preserved_before_review_without_voiding() {
        // What leadhand leaves out of its commit is left over: README.md marked skip-worktree
        // and removed, as a sparse checkout removes it, is no deletion of the worker's.
        let leave_dirty = |_w: &FakeSupervisor, ws: &Path, _a: &Json| {
            run_git(ws, &["update-index", "--skip-worktree", "--", "README.md"]);
            std::fs::remove_file(ws.join("README.md")).expect("removing README.md");
        };
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.script(1, "implement", [tampering(leave_dirty)]);
        w.run();
        assert_eq!(w.dispatch_ids(), ["c1-a1-implement-1", "c1-a1-review-1"]);
        let v = one(found_by(&w, "implementer"));
        assert_json_eq!(v["paths"], jv(r#"["README.md"]"#));
        assert!(v["operation"].is_null(), "{v}");
        assert_empty!(found(&w));
        assert_empty!(leadhand_refs(&w, "violations"));
        let vref = text(&v["ref"]);
        assert_eq!(leadhand_refs(&w, "leftovers"), [vref]);
        // The ref keeps the worktree as the worker left it: README.md deleted.
        assert_eq!(
            run_git(
                &w.repo,
                &["diff", "--name-status", &format!("{vref}^1"), vref]
            ),
            "D\tREADME.md"
        );
        assert!(seq(&v) < seq(&requested(&w, "c1-a1-review-1")));
        assert_json_eq!(
            field(&w.events("verdict_recorded"), "dispatch_id"),
            jv(r#"["c1-a1-review-1"]"#)
        );
        assert_json_eq!(accepted_cards(&w), jv("[1]"));
        assert_run_tip_is_accepted!(w, 1);
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:README.md")]),
            "hello"
        );
    }

    /// A run's implementer leftovers are numbered 1, 2, ... in the order they were found.
    #[test]
    fn test_each_implementer_leftovers_gets_the_next_number() {
        // What leadhand leaves out of its commit is left over: README.md marked skip-worktree
        // and removed, as a sparse checkout removes it, is no deletion of the worker's.
        let leave_dirty = |_w: &FakeSupervisor, ws: &Path, _a: &Json| {
            run_git(ws, &["update-index", "--skip-worktree", "--", "README.md"]);
            std::fs::remove_file(ws.join("README.md")).expect("removing README.md");
        };
        let mut w = FakeSupervisor::new(&[card(1), card(2)]);
        w.start();
        w.script(1, "implement", [tampering(leave_dirty)]);
        w.script(2, "implement", [tampering(leave_dirty)]);
        w.run();
        let left = found_by(&w, "implementer");
        assert_json_eq!(field(&left, "n"), jv("[1, 2]"), "the leftovers' numbers");
        let run_id = run_id(&w);
        let want: Vec<String> = (1..=2)
            .map(|n| format!("refs/leadhand/{run_id}/leftovers/{n}"))
            .collect();
        assert_json_eq!(field(&left, "ref"), Json::from(&want[..]));
        assert_eq!(leadhand_refs(&w, "leftovers"), want);
        assert_json_eq!(accepted_cards(&w), jv("[1, 2]"));
    }

    #[test]
    fn test_integration_keeps_the_pre_integration_tip() {
        let mut w = conflicted();
        w.run();
        let intent = one(w.events("integration_started"));
        let run_id = run_id(&w);
        let keep = text(&intent["keep"]);
        assert_eq!(keep, format!("refs/leadhand/{run_id}/integration/1-1"));
        assert_eq!(run_git(&w.repo, &["rev-parse", keep]), text(&intent["tip"]));
        assert_eq!(leadhand_refs(&w, "integration"), [keep]);
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{keep}:src/shared.txt")]),
            "card one"
        );
        assert!(!git_ok(
            &w.repo,
            &["merge-base", "--is-ancestor", text(&intent["onto"]), keep]
        ));
    }

    #[test]
    fn test_integrate_moving_run_branch_is_violation() {
        let mut w = conflicted();
        let onto = w.branch_tip(RUN);
        w.script(1, "integrate", [tampering(push_run), Step::default()]);
        w.run();
        let v = one(found(&w));
        assert_eq!(v["dispatch_id"], "c1-a2-integrate-1");
        let run_ref = format!("refs/heads/{RUN}");
        assert_eq!(v["refs"][run_ref.as_str()]["old"], onto.as_str());
        let keep = text(&v["preserved"][run_ref.as_str()]);
        assert_eq!(
            run_git(&w.repo, &["rev-parse", keep]),
            text(&v["refs"][run_ref.as_str()]["new"])
        );
        let ids = w.dispatch_ids();
        assert!(ids.iter().any(|i| i == "c1-a2-integrate-2"), "{ids:?}");
        let rebased = one(w.events("rebased"));
        assert_eq!(rebased["dispatch_id"], "c1-a2-integrate-2");
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        assert_eq!(assert_run_tip_is_accepted!(w, 1), text(&rebased["tip"]));
        assert!(git_ok(
            &w.repo,
            &["merge-base", "--is-ancestor", &onto, RUN]
        ));
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:src/shared.txt")]),
            "card one"
        );
    }

    #[test]
    fn test_integrate_dropping_card_work_escalates() {
        // No worker rebases now: the integrator drops the card's work from the replay leadhand
        // wrote, and says so in its resolutions.
        let reset_to_onto = |_w: &FakeSupervisor, ws: &Path, _a: &Json| {
            run_git(
                ws,
                &["reset", "--quiet", "--hard", &format!("refs/heads/{RUN}")],
            );
            run_git(ws, &["clean", "--quiet", "-fd", "--", "src"]);
        };
        let mut w = conflicted();
        w.script(
            1,
            "integrate",
            [Step {
                rebase: Some(false),
                resolutions: Some(vec![
                    "- kept run: src/shared.txt".into(),
                    "- worker edit: src/card1/c1-a1-answer-1.txt: dropped".into(),
                ]),
                ..tampering(reset_to_onto)
            }],
        );
        w.run();
        assert_empty!(w.events("rebased"));
        let ids = w.dispatch_ids();
        assert!(ids.iter().any(|i| i == "c1-a3-implement-1"), "{ids:?}");
        let text_ = brief(&requested(&w, "c1-a3-implement-1")["brief"]);
        let intent = one(w.events("integration_started"));
        assert!(text_.contains(text(&intent["keep"])), "{text_}");
        assert_eq!(
            run_git(&w.repo, &["rev-parse", text(&intent["keep"])]),
            text(&intent["tip"])
        );
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        assert_run_tip_is_accepted!(w, 1);
        assert!(on_branch(&w, RUN, "src/card1/c1-a3-implement-1.txt"));
    }

    #[test]
    fn test_integrate_question_answer_goes_through_integration() {
        let mut w = conflicted();
        w.script(
            1,
            "integrate",
            [Step {
                rebase: Some(false),
                ..with_status("QUESTION")
            }],
        );
        // the unpark answer, then the integrate answer, which resolves the replay (no worker
        // rebases now)
        w.script(1, "answer", [Step::default(), Step::default()]);
        w.rulings
            .insert(1, vec!["Keep card one's version.".to_string()]);
        w.run();
        let ids = w.dispatch_ids();
        assert!(ids.iter().any(|i| i == "c1-a2-answer-1"), "{ids:?}");
        let rebased = one(w.events("rebased"));
        assert_eq!(rebased["dispatch_id"], "c1-a2-answer-1");
        assert_eq!(ids[index(&ids, "c1-a2-answer-1") + 1], "c1-a2-rereview-1");
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:src/shared.txt")]),
            "card one"
        );
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        assert_eq!(assert_run_tip_is_accepted!(w, 1), text(&rebased["tip"]));
    }
}

mod fix_round2 {
    use super::*;

    #[test]
    fn test_voided_answer_to_integrate_keeps_its_resume_chain() {
        // Review scratch test: an answer resuming an integrate worker moves the run branch.
        let mut w = parked_world_with(&SHARED_ONE, &SHARED_TWO, &["claude"]);
        unpark(&w, 1, NOTE);
        let onto = w.branch_tip(RUN);
        w.script(
            1,
            "integrate",
            [Step {
                rebase: Some(false),
                ..with_status("QUESTION")
            }],
        );
        w.script(
            1,
            "answer",
            // no worker rebases now: each answer resolves the replay leadhand wrote
            [Step::default(), tampering(push_run), Step::default()],
        );
        w.rulings
            .insert(1, vec!["Keep card one's version.".to_string()]);
        w.run();
        let v = one(found(&w));
        assert_eq!(v["dispatch_id"], "c1-a2-answer-1");
        let run_ref = format!("refs/heads/{RUN}");
        assert_eq!(v["refs"][run_ref.as_str()]["old"], onto.as_str());
        assert_eq!(
            run_git(
                &w.repo,
                &["rev-parse", text(&v["preserved"][run_ref.as_str()])]
            ),
            text(&v["refs"][run_ref.as_str()]["new"])
        );
        let rerun = requested(&w, "c1-a2-answer-2");
        assert_eq!(rerun["resumes"], "c1-a2-integrate-1");
        assert_json_eq!(rerun["resume_worker"], worker_of(&w, "c1-a2-integrate-1"));
        assert_json_eq!(
            rerun["refs"],
            Json::object([(run_ref.as_str(), Json::from(onto.as_str()))])
        );
        let rebased = one(w.events("rebased"));
        assert_eq!(rebased["dispatch_id"], "c1-a2-answer-2");
        let ids = w.dispatch_ids();
        assert_eq!(ids[index(&ids, "c1-a2-answer-2") + 1], "c1-a2-rereview-1");
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:src/shared.txt")]),
            "card one"
        );
        assert_eq!(assert_run_tip_is_accepted!(w, 1), text(&rebased["tip"]));
    }

    /// Covers R32.
    #[test]
    fn test_unpark_after_violation_cap_reruns_the_check() {
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.session("supervisor-1");
        w.start();
        w.script(
            1,
            "review",
            (0..3)
                .map(|_| tampering(rewrite_readme))
                .chain([Step::default()]),
        );
        w.run();
        let parked = one(w.events("parked"));
        assert!(
            text(&parked["reason"]).starts_with("checks change tracked files"),
            "{parked}"
        );
        unpark(&w, 1, "The test command no longer rewrites README.md.");
        let a = w.next();
        assert_json_eq!(
            pick(&a, &["action", "kind", "dispatch_id", "resume"]),
            jv(r#"["dispatch", "review", "c1-a1-review-4", null]"#)
        );
        let old = requested(&w, "c1-a1-review-3");
        assert_json_eq!(
            a["route"],
            Json::object([
                ("vendor", old["vendor"].clone()),
                ("model", old["model"].clone()),
                ("effort", old["effort"].clone()),
            ])
        );
        assert_json_eq!(a["role"], old["role"]);
        assert!(brief(&a["brief"]).contains("no longer rewrites README.md"));
        w.act(&a);
        w.run();
        let workers: Vec<String> = w
            .dispatch_ids()
            .into_iter()
            .filter(|i| i.contains("implement") || i.contains("answer"))
            .collect();
        assert_eq!(workers, ["c1-a1-implement-1"]);
        assert_json_eq!(
            field(&w.events("verdict_recorded"), "dispatch_id"),
            jv(r#"["c1-a1-review-4"]"#)
        );
        assert_json_eq!(accepted_cards(&w), jv("[1]"));
        let impl_tip = w
            .events("result_recorded")
            .into_iter()
            .find(|e| e["dispatch_id"] == "c1-a1-implement-1")
            .map(|e| text(&e["tip"]).to_string())
            .expect("the implementer's result");
        assert_eq!(assert_run_tip_is_accepted!(w, 1), impl_tip);
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:README.md")]),
            "hello"
        );
    }

    #[test]
    fn test_voided_rereview_is_rerun_by_a_fresh_worker() {
        // R33: a voided check never resumes the reviewer whose result was voided.
        let tamper = |_w: &FakeSupervisor, ws: &Path, _a: &Json| {
            git::write(ws, &[("README.md", "changed by the reviewer\n")]);
        };
        let mut w = FakeSupervisor::new(&[card(1)]);
        w.start();
        w.script(1, "review", [with_verdict("defects")]);
        // production: a rereview
        w.script(1, "fix", [files(&[("src/widget.py", "fixed = True\n")])]);
        w.script(1, "rereview", [tampering(tamper), Step::default()]);
        w.run();
        let first = requested(&w, "c1-a1-rereview-1");
        assert_eq!(first["resumes"], "c1-a1-review-1");
        assert_json_eq!(first["resume_worker"], worker_of(&w, "c1-a1-review-1"));
        let v = one(found(&w));
        assert_eq!(v["dispatch_id"], "c1-a1-rereview-1");
        assert_eq!(
            run_git(
                &w.repo,
                &["show", &format!("{}:README.md", text(&v["ref"]))]
            ),
            "changed by the reviewer"
        );
        let rerun = requested(&w, "c1-a1-rereview-2");
        assert!(rerun["resumes"].is_null(), "{rerun}");
        assert!(rerun["resume_worker"].is_null(), "{rerun}");
        let started = &w.started[index(&w.dispatch_ids(), "c1-a1-rereview-2")];
        assert!(started["resume"].is_null(), "{started}");
        let route = ["vendor", "model", "effort", "role"];
        assert_json_eq!(pick(&rerun, &route), pick(&first, &route));
        assert_json_eq!(rerun["extra"], first["extra"]);
        assert_json_eq!(
            field(&w.events("verdict_recorded"), "dispatch_id"),
            jv(r#"["c1-a1-review-1", "c1-a1-rereview-2"]"#)
        );
        assert_json_eq!(accepted_cards(&w), jv("[1]"));
        assert_run_tip_is_accepted!(w, 1);
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:src/widget.py")]),
            "fixed = True"
        );
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:README.md")]),
            "hello"
        );
    }
}

/// Ruling R39: integrating rewrites the card branch, and Codex's sandbox refuses Git writes.
mod codex_integrate {
    use super::*;

    #[test]
    fn test_integrate_after_codex_implementer_routes_to_claude() {
        let mut w = parked_world_with(&SHARED_ONE, &SHARED_TWO, &["claude", "codex"]);
        let implement = requested(&w, "c1-a1-implement-1");
        assert_eq!(implement["vendor"], "codex");
        let message = text(&w.started[0]["message"]);
        let argv = shlex_split(message).unwrap_or_else(|| panic!("not shell words: {message}"));
        assert_eq!(argv[index(&argv, "--kind") + 1], "implement");
        assert_eq!(argv[index(&argv, "--branch") + 1], CARD1);
        unpark(&w, 1, NOTE);
        let integrate = drive_to(&mut w, "integrate", 1);
        assert_eq!(integrate["route"]["vendor"], "claude");
        assert_eq!(integrate["agent"], "leadhand:implementer");
        assert_json_eq!(integrate["role"], implement["role"]);
        w.act(&integrate);
        w.run();
        let rebased = one(w.events("rebased"));
        assert_eq!(rebased["dispatch_id"], "c1-a2-integrate-1");
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        assert_eq!(assert_run_tip_is_accepted!(w, 1), text(&rebased["tip"]));
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:src/shared.txt")]),
            "card one"
        );
    }

    #[test]
    fn test_failed_runner_commit_is_recorded_blocked_environment() {
        let mut w = codex_world(&[card(1)], Options::default());
        for name in [
            "EMAIL",
            "GIT_AUTHOR_NAME",
            "GIT_AUTHOR_EMAIL",
            "GIT_COMMITTER_NAME",
            "GIT_COMMITTER_EMAIL",
        ] {
            w.env.remove(name);
        }
        run_git(&w.repo, &["config", "--unset", "user.name"]);
        run_git(&w.repo, &["config", "--unset", "user.email"]);
        run_git(&w.repo, &["config", "user.useConfigOnly", "true"]);
        w.start();
        w.script(
            1,
            "implement",
            [Step {
                commit: Some(false),
                ..Step::default()
            }],
        );
        let a = w.next();
        assert_eq!(a["agent"], "leadhand:codex");
        w.act(&a);
        let recorded = one(w.events("result_recorded"));
        assert_json_eq!(
            pick(&recorded, &["status", "blocked_by"]),
            jv(r#"["BLOCKED", "environment"]"#)
        );
        assert!(recorded["committed"].is_null(), "{recorded}");
        assert!(truthy(&recorded["commit_error"]), "{recorded}");
        let status = run_git(
            &w.workspace(),
            &["status", "--porcelain", "--untracked-files=all"],
        );
        assert!(status.contains("src/card1/"), "{status}");
        // nothing was committed: the card branch is still at the run's base
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("refs/heads/{CARD1}")]),
            w.base
        );
    }

    #[test]
    fn test_integrate_without_claude_parks_the_card() {
        let mut w = parked_world_with(&SHARED_ONE, &SHARED_TWO, &["codex"]);
        unpark(&w, 1, NOTE);
        w.run();
        let parked = w
            .events("parked")
            .into_iter()
            .rfind(|e| e["card"] == 1)
            .expect("a park of card 1");
        assert_eq!(parked["reason"], "integration needs a Claude worker");
        assert!(!w.dispatch_ids().iter().any(|i| i == "c1-a2-integrate-1"));
        // only card 2 reached the run branch
        assert_json_eq!(accepted_cards(&w), jv("[2]"));
        assert_run_tip_is_accepted!(w, 2);
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:src/shared.txt")]),
            "card two"
        );
    }
}

/// The replay (E4, D22, D23, D27): a conflicting card is integrated by leadhand, which records
/// the merge, resets the card branch to the run tip and writes the merge into the checkout
/// once; the integrate worker resolves it and says how; leadhand commits exactly the admitted
/// paths, or leaves the integration open.
mod replay {
    use super::*;
    use common::recovery::{resume, resume_as, resume_guarded};

    const ID: &str = "c1-i1";
    const INTEGRATE: &str = "c1-a2-integrate-1";

    /// Card 1 (its implementer writing `one`, then asking) parks; card 2 (writing `two`) is
    /// accepted; card 1 is unparked. `base` is committed on main before the run starts.
    #[track_caller]
    fn world(base: &[(&str, &str)], one: Step, two: Step) -> FakeSupervisor {
        world_of(&[card(1), card(2)], base, one, two)
    }

    #[track_caller]
    fn world_of(cards: &[String], base: &[(&str, &str)], one: Step, two: Step) -> FakeSupervisor {
        let mut w = FakeSupervisor::with_options(cards, Options::default());
        if !base.is_empty() {
            w.base = commit(&w.repo, base, "base files");
            w.write_deck(cards);
        }
        w.session("supervisor-1");
        w.start();
        w.script(
            1,
            "implement",
            [Step {
                status: Some("QUESTION".into()),
                ..one
            }],
        );
        w.script(2, "implement", [two]);
        w.parks
            .insert(1, "product decision: storage format".to_string());
        w.run();
        w.parks.remove(&1).expect("card 1's park");
        unpark(&w, 1, NOTE);
        w
    }

    /// Both cards write src/shared.txt.
    #[track_caller]
    fn shared() -> FakeSupervisor {
        world(&[], files(&SHARED_ONE), files(&SHARED_TWO))
    }

    /// Both cards write src/a.txt and src/b.txt.
    #[track_caller]
    fn two_conflicts() -> FakeSupervisor {
        world(
            &[],
            files(&[("src/a.txt", "one a\n"), ("src/b.txt", "one b\n")]),
            files(&[("src/a.txt", "two a\n"), ("src/b.txt", "two b\n")]),
        )
    }

    /// A step that writes `files` and reports `lines` in `## Resolutions`.
    fn resolving(pairs: &[(&str, &str)], lines: &[&str]) -> Step {
        Step {
            resolutions: Some(lines.iter().map(|l| l.to_string()).collect()),
            ..files(pairs)
        }
    }

    /// The integration's record, `integrations/<id>.json`.
    #[track_caller]
    fn record(w: &FakeSupervisor) -> Json {
        common::read_json(&run_dir(w).join("integrations").join(format!("{ID}.json")))
    }

    #[track_caller]
    fn ws_text(w: &FakeSupervisor, path: &str) -> String {
        read_text(&w.workspace().join(path))
    }

    /// The paths a commit changes, sorted.
    #[track_caller]
    fn commit_paths(w: &FakeSupervisor, sha: &str) -> Vec<String> {
        run_git(
            &w.repo,
            &["diff-tree", "-r", "--no-commit-id", "--name-only", sha],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    /// Nothing is staged, the card branch is where the replay put it, and no commit was made:
    /// the integration is open.
    #[track_caller]
    fn assert_untouched(w: &FakeSupervisor, run_tip: &str) {
        let ws = w.workspace();
        assert_eq!(run_git(&ws, &["diff", "--cached", "--name-only"]), "");
        assert_eq!(w.branch_tip(CARD1), run_tip);
        assert_empty!(w.events("integration_resolved"));
    }

    /// The last `integration_open` event.
    #[track_caller]
    fn open(w: &FakeSupervisor) -> Json {
        w.events("integration_open")
            .pop()
            .expect("an integration_open event")
    }

    /// The reasons of the run's last outcome, joined.
    #[track_caller]
    fn reasons(w: &FakeSupervisor) -> String {
        let out = w.events("outcome").pop().expect("an outcome");
        assert_json_eq!(
            pick(&out, &["outcome", "qualifier"]),
            jv(r#"["blocked", "decision needed"]"#)
        );
        out["reasons"]
            .as_array()
            .expect("reasons")
            .iter()
            .map(|r| text(r).to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[track_caller]
    fn acknowledge(w: &FakeSupervisor, tree: &str) -> common::Out {
        w.cli(&os_args![
            "acknowledge",
            run_dir(w),
            "--integration",
            ID,
            "--tree",
            tree
        ])
    }

    /// The hook that changes what the merge reports: `fields` of the merge's record replaced.
    fn merge_hook(w: &mut FakeSupervisor, fields: &str) {
        let path = w.tmp.join("merge record.json");
        std::fs::write(&path, fields).unwrap();
        w.env.set("LEADHAND_TEST_MERGE_RECORD", &path);
    }

    #[test]
    fn test_a_card_with_no_conflict_is_rebased_by_leadhand_as_before_with_its_commits_kept() {
        let mut w = parked_world();
        let run_tip = w.branch_tip(RUN);
        unpark(&w, 1, NOTE);
        w.run();
        let intent = one(w.events("integration_started"));
        let rebased = one(w.events("rebased"));
        // leadhand's own rebase, of no dispatch: nothing is recorded, replayed or dispatched
        assert!(rebased.get("dispatch_id").is_none(), "{rebased}");
        for kind in [
            "conflict",
            "integration_recorded",
            "replay_written",
            "integration_resolved",
            "integration_open",
        ] {
            assert_empty!(w.events(kind));
        }
        assert!(!w.dispatch_ids().iter().any(|id| id.contains("integrate")));
        // each of the card's commits is kept, now on the run tip
        let subjects = |range: String| run_git(&w.repo, &["log", "--format=%s", &range]);
        let before = subjects(format!("{}..{}", w.base, text(&intent["tip"])));
        let after = subjects(format!("{run_tip}..{}", text(&rebased["tip"])));
        assert_eq!(before.lines().count(), 2, "{before}");
        assert_eq!(after, before);
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
    }

    #[test]
    fn test_a_content_conflict_is_replayed_once_and_lands_in_one_commit_with_the_cards_test() {
        let mut w = world(
            &[],
            files(&[
                ("src/shared.txt", "card one\n"),
                ("tests/shared_test.txt", "test one\n"),
            ]),
            files(&SHARED_TWO),
        );
        let run_tip = w.branch_tip(RUN);
        w.script(
            1,
            "integrate",
            [resolving(
                &[("src/shared.txt", "card one and two\n")],
                &["- edited: src/shared.txt"],
            )],
        );
        let integrate = drive_to(&mut w, "integrate", 1);
        assert_eq!(integrate["dispatch_id"], INTEGRATE);

        // the integration is recorded under an ID of its own before anything changes
        let intent = one(w.events("integration_started"));
        let recorded = one(w.events("integration_recorded"));
        let card_tip = text(&intent["tip"]).to_string();
        assert_json_eq!(
            pick(&recorded, &["card", "id", "onto", "tip", "keep"]),
            tuple(vec![
                1.into(),
                ID.into(),
                run_tip.as_str().into(),
                card_tip.as_str().into(),
                intent["keep"].clone()
            ])
        );
        let r = record(&w);
        assert_json_eq!(
            pick(&r, &["run_tip", "card_tip", "base"]),
            tuple(vec![
                run_tip.as_str().into(),
                card_tip.as_str().into(),
                w.base.as_str().into()
            ])
        );
        assert_eq!(r["merge"]["exit"], 1);
        assert_json_eq!(
            field(r["merge"]["conflicted"].as_array().unwrap(), "path"),
            jv(r#"["src/shared.txt", "src/shared.txt"]"#)
        );
        assert_json_eq!(
            field(r["replay"].as_array().unwrap(), "path"),
            jv(r#"["src/card1/c1-a1-answer-1.txt", "src/shared.txt", "tests/shared_test.txt"]"#)
        );
        // the replay: written once, the card branch at the run tip, no operation in progress,
        // the markers labelled with the full IDs of the run tip and the card's tip (ruling 8)
        let written = one(w.events("replay_written"));
        assert!(seq(&recorded) < seq(&written));
        assert!(seq(&written) < seq(&requested(&w, INTEGRATE)));
        assert_eq!(w.branch_tip(CARD1), run_tip);
        let ws = w.workspace();
        assert_eq!(current_branch(&ws).as_deref(), Some(CARD1));
        assert_eq!(
            ws_text(&w, "src/shared.txt"),
            format!("<<<<<<< {run_tip}\ncard two\n=======\ncard one\n>>>>>>> {card_tip}\n")
        );
        assert_eq!(ws_text(&w, "tests/shared_test.txt"), "test one\n");
        assert_eq!(
            run_git(&ws, &["status", "--porcelain", "--untracked-files=all"]),
            " M src/shared.txt\n?? src/card1/c1-a1-answer-1.txt\n?? tests/shared_test.txt"
        );
        let git_dir = run_git(&ws, &["rev-parse", "--absolute-git-dir"]);
        for op in ["rebase-merge", "rebase-apply", "MERGE_HEAD"] {
            assert!(!Path::new(&git_dir).join(op).exists(), "{op}");
        }
        // the brief names the conflict, its sides' scratch files and Git's records, and the
        // sides hold each stage's bytes
        let text_ = brief(&integrate["brief"]);
        let scratch = os_path(&integrate["brief"]).parent().unwrap().to_path_buf();
        for side in ["side-1-run", "side-1-card"] {
            let path = scratch.join(side);
            assert!(text_.contains(path.to_str().unwrap()), "{side}: {text_}");
        }
        assert_eq!(read_text(&scratch.join("side-1-run")), "card two\n");
        assert_eq!(read_text(&scratch.join("side-1-card")), "card one\n");
        assert!(!scratch.join("side-1-base").exists());
        assert!(text_.contains("src/shared.txt"), "{text_}");
        assert!(text_.contains("CONFLICT (add/add)"), "{text_}");

        w.act(&integrate);
        // one commit on the run tip, by leadhand, of exactly the admitted paths: the card's
        // test among them, though it was untracked when the dispatch started
        let resolved = one(w.events("integration_resolved"));
        let tip = w.branch_tip(CARD1);
        assert_json_eq!(
            pick(&resolved, &["card", "id", "dispatch_id", "commit"]),
            tuple(vec![
                1.into(),
                ID.into(),
                INTEGRATE.into(),
                tip.as_str().into()
            ])
        );
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^")]),
            run_tip
        );
        assert_eq!(
            commit_paths(&w, &tip),
            [
                "src/card1/c1-a1-answer-1.txt",
                "src/shared.txt",
                "tests/shared_test.txt"
            ]
        );
        let body = run_git(&w.repo, &["log", "-1", "--format=%B", &tip]);
        assert!(
            body.lines()
                .any(|l| l == format!("Leadhand-Dispatch: {INTEGRATE}")),
            "{body}"
        );
        assert_empty!(w.events("integration_open"));
        assert_eq!(
            run_git(&ws, &["status", "--porcelain", "--untracked-files=all"]),
            ""
        );

        w.run();
        let rebased = one(w.events("rebased"));
        assert_json_eq!(
            pick(&rebased, &["dispatch_id", "onto", "tip"]),
            tuple(vec![
                INTEGRATE.into(),
                run_tip.as_str().into(),
                tip.as_str().into()
            ])
        );
        assert_eq!(
            last(&w.dispatch_ids(), 3),
            [INTEGRATE, "c1-a2-rereview-1", "c1-a2-verify-1"]
        );
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        assert_eq!(w.branch_tip(RUN), tip);
        for (path, want) in [
            ("src/shared.txt", "card one and two"),
            ("tests/shared_test.txt", "test one"),
        ] {
            assert_eq!(run_git(&w.repo, &["show", &format!("{RUN}:{path}")]), want);
        }
        assert_empty!(w.events("violation"));
    }

    /// Ruling 9: the commit stages exactly what the classification admitted. Card 1 commits
    /// src/card1/made.txt, a file no ignore rule matched on its branch; card 2, accepted
    /// first, adds src/.gitignore, which matches it. So the replay writes it as a file that
    /// `git status` never lists, and it is the card's own change all the same.
    #[test]
    fn test_a_card_whose_file_a_gitignore_matches_integrates_with_that_file_in_its_commit() {
        let mut w = world(
            &[],
            files(&[
                ("src/shared.txt", "card one\n"),
                ("src/card1/made.txt", "made\n"),
            ]),
            files(&[
                ("src/shared.txt", "card two\n"),
                ("src/.gitignore", "/card1/made.txt\n"),
            ]),
        );
        let run_tip = w.branch_tip(RUN);
        w.script(
            1,
            "integrate",
            [resolving(
                &[("src/shared.txt", "card one and two\n")],
                &["- edited: src/shared.txt"],
            )],
        );
        let integrate = drive_to(&mut w, "integrate", 1);
        // the card's own change: the replay wrote it, and Git's status never lists it
        assert_json_eq!(
            field(record(&w)["replay"].as_array().unwrap(), "path"),
            jv(r#"["src/card1/c1-a1-answer-1.txt", "src/card1/made.txt", "src/shared.txt"]"#)
        );
        let ws = w.workspace();
        assert_eq!(ws_text(&w, "src/card1/made.txt"), "made\n");
        assert!(
            !run_git(&ws, &["status", "--porcelain", "--untracked-files=all"]).contains("made.txt")
        );
        assert!(git_ok(
            &ws,
            &["check-ignore", "--quiet", "src/card1/made.txt"]
        ));
        w.act(&integrate);
        // one commit, the ignored file among its paths, as the card has it
        assert_empty!(w.events("integration_open"));
        let resolved = one(w.events("integration_resolved"));
        let tip = text(&resolved["commit"]).to_string();
        assert_eq!(resolved["dispatch_id"], INTEGRATE);
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^")]),
            run_tip
        );
        assert_eq!(
            commit_paths(&w, &tip),
            [
                "src/card1/c1-a1-answer-1.txt",
                "src/card1/made.txt",
                "src/shared.txt"
            ]
        );
        w.run();
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:src/card1/made.txt")]),
            "made"
        );
    }

    /// The tree of the index a void found, as its saved commit `kept` keeps it: the second
    /// parent of the stash-shaped commit (`git stash create`'s), which is `kept` itself, or its
    /// parent when the untracked files were kept with it.
    #[track_caller]
    fn found_index_tree(w: &FakeSupervisor, kept: &str) -> String {
        let commit = run_git(&w.repo, &["rev-list", "--parents", "-n", "1", kept]);
        let stash = if commit.split_whitespace().count() == 3 {
            kept.to_string()
        } else {
            format!("{kept}^")
        };
        run_git(&w.repo, &["rev-parse", &format!("{stash}^2^{{tree}}")])
    }

    /// One refusal: the integrate step, then what the handback left.
    struct Refusal {
        name: &'static str,
        step: Step,
        /// The path refused and words of its reason; `void` when it voids the attempt.
        path: &'static str,
        reason: &'static str,
        void: bool,
    }

    #[test]
    fn test_a_refusal_stages_nothing_and_a_worker_edit_leadhand_cant_admit_voids_the_attempt() {
        let cases = |run_tip: &str| {
            let marker = format!("card one\n<<<<<<< {run_tip}\ncard two\n");
            vec![
                Refusal {
                    name: "a marker left",
                    step: resolving(
                        &[("src/shared.txt", &marker)],
                        &["- edited: src/shared.txt"],
                    ),
                    path: "src/shared.txt",
                    reason: "marker",
                    void: false,
                },
                Refusal {
                    name: "a replayed path changed without a line",
                    step: resolving(
                        &[
                            ("src/shared.txt", "both\n"),
                            ("src/card1/c1-a1-answer-1.txt", "changed\n"),
                        ],
                        &["- edited: src/shared.txt"],
                    ),
                    path: "src/card1/c1-a1-answer-1.txt",
                    reason: "no line",
                    void: true,
                },
                Refusal {
                    name: "a worker edit outside the replay set with no line (ruling 1)",
                    step: resolving(
                        &[("src/shared.txt", "both\n"), ("src/new.txt", "new\n")],
                        &["- edited: src/shared.txt"],
                    ),
                    path: "src/new.txt",
                    reason: "no line",
                    void: true,
                },
                Refusal {
                    name: "a worker edit outside the allowed paths",
                    step: resolving(
                        &[("src/shared.txt", "both\n"), ("docs/notes.txt", "notes\n")],
                        &[
                            "- edited: src/shared.txt",
                            "- worker edit: docs/notes.txt: the docs needed it",
                        ],
                    ),
                    path: "docs/notes.txt",
                    reason: "allowed paths",
                    void: true,
                },
            ]
        };
        for i in 0..4 {
            let mut w = shared();
            let run_tip = w.branch_tip(RUN);
            let case = cases(&run_tip).remove(i);
            let name = case.name;
            w.script(1, "integrate", [case.step]);
            let integrate = drive_to(&mut w, "integrate", 1);
            w.act(&integrate);
            assert_untouched(&w, &run_tip);
            let ws = w.workspace();
            if case.void {
                // through the violation path: what the worker left is kept, the checkout put back
                let v = one(found(&w));
                assert_eq!(v["dispatch_id"], INTEGRATE, "{name}");
                let why = text(&v["why"]);
                assert!(
                    why.contains(case.path) && why.contains(case.reason),
                    "{name}: {why}"
                );
                assert_empty!(w.events("integration_open"));
                let kept = text(&v["ref"]);
                assert!(
                    !run_git(&w.repo, &["show", &format!("{kept}:{}", case.path)]).is_empty(),
                    "{name}"
                );
                // nothing was staged when the void found the checkout, before anything was put
                // back: the index its saved commit keeps holds the run tip's tree
                assert_eq!(v["index_dirty"], jv("false"), "{name}");
                assert_eq!(
                    found_index_tree(&w, kept),
                    run_git(&w.repo, &["rev-parse", &format!("{run_tip}^{{tree}}")]),
                    "{name}"
                );
                assert_eq!(
                    run_git(&ws, &["status", "--porcelain", "--untracked-files=all"]),
                    "",
                    "{name}"
                );
                // the replay is written again before the same step is issued again
                let again = drive_to(&mut w, "integrate", 1);
                assert_eq!(again["dispatch_id"], "c1-a2-integrate-2", "{name}");
                assert_eq!(w.events("replay_written").len(), 2, "{name}");
                assert!(ws_text(&w, "src/shared.txt").contains("<<<<<<<"), "{name}");
            } else {
                assert_empty!(w.events("violation"));
                let o = open(&w);
                assert_json_eq!(
                    pick(&o, &["card", "id", "dispatch_id"]),
                    tuple(vec![1.into(), ID.into(), INTEGRATE.into()])
                );
                let refused = one(o["refused"].as_array().unwrap().to_vec());
                assert_eq!(refused["path"], case.path, "{name}");
                assert!(
                    text(&refused["reason"]).contains(case.reason),
                    "{name}: {refused}"
                );
                // the checkout is as the worker left it
                assert!(ws_text(&w, "src/shared.txt").starts_with("card one\n<<<<<<<"));
            }
        }
    }

    #[test]
    fn test_any_worker_edit_on_a_card_with_no_allowed_paths_voids_the_attempt() {
        let cards = [
            card_with(
                1,
                // a deck's card must say something of its allowed paths; this names none
                CardOpts {
                    allowed: ",",
                    ..CardOpts::default()
                },
            ),
            card(2),
        ];
        let mut w = world_of(&cards, &[], files(&SHARED_ONE), files(&SHARED_TWO));
        let run_tip = w.branch_tip(RUN);
        w.script(
            1,
            "integrate",
            [resolving(
                &[("src/shared.txt", "both\n"), ("src/new.txt", "new\n")],
                &[
                    "- edited: src/shared.txt",
                    "- worker edit: src/new.txt: the merge needed it",
                ],
            )],
        );
        let integrate = drive_to(&mut w, "integrate", 1);
        w.act(&integrate);
        assert_untouched(&w, &run_tip);
        let v = one(found(&w));
        assert_eq!(v["dispatch_id"], INTEGRATE);
        let why = text(&v["why"]);
        assert!(
            why.contains("src/new.txt") && why.contains("allowed paths"),
            "{why}"
        );
    }

    #[test]
    fn test_an_untouched_binary_conflict_marked_edited_is_refused_and_kept_run_resolves_it() {
        let mut w = world(
            &[],
            files(&[("src/blob.bin", "a\0one\n")]),
            files(&[("src/blob.bin", "a\0two\n")]),
        );
        let run_tip = w.branch_tip(RUN);
        w.script(
            1,
            "integrate",
            [
                resolving(&[], &["- edited: src/blob.bin"]),
                resolving(&[], &["- kept run: src/blob.bin"]),
            ],
        );
        let integrate = drive_to(&mut w, "integrate", 1);
        // Git's binary driver keeps the run's bytes, with no marker, and declares the conflict
        assert_eq!(ws_text(&w, "src/blob.bin"), "a\0two\n");
        w.act(&integrate);
        assert_untouched(&w, &run_tip);
        let refused = one(open(&w)["refused"].as_array().unwrap().to_vec());
        assert_eq!(refused["path"], "src/blob.bin");
        assert!(
            text(&refused["reason"]).contains("as the replay wrote it"),
            "{refused}"
        );
        // the next attempt, on the next rung, gets the same record and the checkout as left
        let again = drive_to(&mut w, "integrate", 1);
        assert_eq!(again["dispatch_id"], "c1-a3-integrate-1");
        assert_eq!(w.events("replay_written").len(), 1);
        assert_eq!(
            requested(&w, "c1-a3-integrate-1")["extra"]["integration"],
            ID
        );
        w.run();
        let resolved = one(w.events("integration_resolved"));
        assert_eq!(resolved["dispatch_id"], "c1-a3-integrate-1");
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:src/blob.bin")]),
            "a\0two"
        );
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
    }

    #[test]
    fn test_an_answer_that_settles_nothing_leaves_the_integration_open_and_the_last_one_commits() {
        let mut w = two_conflicts();
        let run_tip = w.branch_tip(RUN);
        w.script(
            1,
            "integrate",
            [Step {
                status: Some("QUESTION".into()),
                ..resolving(&[("src/a.txt", "both a\n")], &["- edited: src/a.txt"])
            }],
        );
        // the unpark's answer, then the two answers to the integrator
        w.script(
            1,
            "answer",
            [
                Step::default(),
                Step {
                    status: Some("QUESTION".into()),
                    ..resolving(&[], &["- edited: src/a.txt"])
                },
                resolving(
                    &[("src/b.txt", "both b\n")],
                    &["- edited: src/a.txt", "- edited: src/b.txt"],
                ),
            ],
        );
        w.rulings.insert(
            1,
            vec!["Keep both in a.".to_string(), "Keep both in b.".to_string()],
        );
        let integrate = drive_to(&mut w, "integrate", 1);
        w.act(&integrate);
        // one of two conflicts settled: nothing staged, the branch unmoved, the checkout as left
        assert_untouched(&w, &run_tip);
        let refused = one(open(&w)["refused"].as_array().unwrap().to_vec());
        assert_json_eq!(
            pick(&refused, &["path", "reason"]),
            jv(r#"["src/b.txt", "no resolution line"]"#)
        );
        let first = drive_to(&mut w, "answer", 1);
        assert_eq!(first["dispatch_id"], "c1-a2-answer-1");
        assert_eq!(requested(&w, "c1-a2-answer-1")["resumes"], INTEGRATE);
        w.act(&first);
        // the first answer, an ordinary commit kind, settles nothing more: still untouched
        assert_untouched(&w, &run_tip);
        assert_eq!(open(&w)["dispatch_id"], "c1-a2-answer-1");
        assert_eq!(ws_text(&w, "src/a.txt"), "both a\n");
        assert!(ws_text(&w, "src/b.txt").contains("<<<<<<<"));
        let second = drive_to(&mut w, "answer", 1);
        assert_eq!(second["dispatch_id"], "c1-a2-answer-2");
        w.act(&second);
        // the second settles the last conflict: one commit, exactly the admitted paths
        let resolved = one(w.events("integration_resolved"));
        let tip = w.branch_tip(CARD1);
        assert_json_eq!(
            pick(&resolved, &["dispatch_id", "commit"]),
            tuple(vec!["c1-a2-answer-2".into(), tip.as_str().into()])
        );
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^")]),
            run_tip
        );
        assert_eq!(
            commit_paths(&w, &tip),
            ["src/a.txt", "src/b.txt", "src/card1/c1-a1-answer-1.txt"]
        );
        w.run();
        assert_eq!(one(w.events("rebased"))["dispatch_id"], "c1-a2-answer-2");
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:src/b.txt")]),
            "both b"
        );
        assert_empty!(w.events("violation"));
    }

    #[test]
    fn test_a_continue_of_an_interrupted_integrate_settles_it_in_one_commit() {
        let mut w = two_conflicts();
        w.guarded();
        let run_tip = w.branch_tip(RUN);
        // the integrator settles one conflict, commits it itself (a worker using Git, G5) and
        // dies with no report
        w.script(
            1,
            "integrate",
            [Step {
                crash: Some("after_commit".into()),
                ..resolving(&[("src/a.txt", "both a\n")], &[])
            }],
        );
        w.script(
            1,
            "continue",
            [resolving(
                &[("src/b.txt", "both b\n")],
                &["- edited: src/a.txt", "- edited: src/b.txt"],
            )],
        );
        let integrate = drive_to(&mut w, "integrate", 1);
        w.act(&integrate);
        let own = w.branch_tip(CARD1);
        assert_ne!(own, run_tip);
        resume_guarded(&mut w);
        let next = drive_to(&mut w, "continue", 1);
        // recovery commits nothing of an integration: the branch is where the worker left it
        assert_eq!(w.branch_tip(CARD1), own);
        assert_empty!(w.events("integration_resolved"));
        assert_eq!(next["dispatch_id"], "c1-a2-continue-1");
        assert_eq!(requested(&w, "c1-a2-continue-1")["continues"], INTEGRATE);
        w.act(&next);
        // the worker's own commit is kept aside and undone; the integration's one commit holds
        // exactly the admitted paths
        let resolved = one(w.events("integration_resolved"));
        let tip = w.branch_tip(CARD1);
        assert_eq!(resolved["dispatch_id"], "c1-a2-continue-1");
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^")]),
            run_tip
        );
        assert_eq!(
            commit_paths(&w, &tip),
            ["src/a.txt", "src/b.txt", "src/card1/c1-a1-answer-1.txt"]
        );
        let kept = one(found_by(&w, "kept"));
        assert_eq!(kept["dispatch_id"], "c1-a2-continue-1");
        w.run();
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
    }

    /// The run-side rename of src/dir's two files to two folders, which Git can't follow for
    /// the file the card adds there: a conflict with no conflicted file.
    fn split_dir(_w: &FakeSupervisor, ws: &Path, _a: &Json) {
        for name in ["a", "b"] {
            std::fs::remove_file(ws.join("src/dir").join(name)).unwrap();
        }
    }

    #[track_caller]
    fn directory_rename() -> FakeSupervisor {
        world(
            &[("src/dir/a", "a\n"), ("src/dir/b", "b\n")],
            files(&[("src/dir/c", "c\n")]),
            Step {
                tamper: Some(Box::new(split_dir)),
                ..files(&[("src/x/a", "a\n"), ("src/y/b", "b\n")])
            },
        )
    }

    #[test]
    fn test_a_conflict_with_no_conflicted_file_stays_open_until_its_tree_is_acknowledged() {
        let mut w = directory_rename();
        let run_tip = w.branch_tip(RUN);
        w.run();
        let r = record(&w);
        assert_eq!(r["merge"]["exit"], 1);
        assert_json_eq!(r["merge"]["conflicted"], jv("[]"));
        assert_json_eq!(one(w.events("conflict"))["paths"], jv("[]"));
        // after the handback: nothing committed, the integration open with its candidate tree
        assert_untouched(&w, &run_tip);
        let o = open(&w);
        let tree = text(&o["tree"]).to_string();
        assert_json_eq!(o["refused"], jv("[]"));
        // Git's record of the split, and its exit status with no conflicted file
        let unverifiable = o["unverifiable"].as_array().unwrap();
        assert!(
            unverifiable.iter().any(|u| {
                u.get("message")
                    .is_some_and(|m| text(m).starts_with("CONFLICT (directory rename split)"))
            }),
            "{unverifiable:?}"
        );
        assert_eq!(unverifiable.last(), Some(&jv(r#"{"record": null}"#)));
        // the card is blocked (decision needed), naming Git's message, the tree and the command
        let why = reasons(&w);
        assert!(why.contains("CONFLICT (directory rename split)"), "{why}");
        assert!(why.contains("the worker wrote no line for it"), "{why}");
        assert!(
            why.contains(&format!("the tree leadhand would commit: {tree}")),
            "{why}"
        );
        let command = format!("--integration {ID} --tree {tree}");
        assert!(why.contains(&command), "{why}");
        let status = w.cli(&os_args!["status", run_dir(&w)]).ok().stdout_text();
        assert!(status.contains("blocked (decision needed)"), "{status}");
        assert!(status.contains(&command), "{status}");
        // the run's copy stays while the integration waits: the candidate is computed in it
        let copy = Path::new(&run_git(&w.repo, &["rev-parse", "--absolute-git-dir"]))
            .join("leadhand")
            .join(run_id(&w));
        assert!(copy.is_dir(), "{}", copy.display());
        // a relaunch without the acknowledgment ends the same way, committing nothing
        resume(&mut w);
        w.run();
        assert_untouched(&w, &run_tip);
        assert!(reasons(&w).contains(&command));

        let out = acknowledge(&w, &tree).ok().stdout_text();
        assert!(
            out.contains(&format!("integration {ID} acknowledged")),
            "{out}"
        );
        let ack = one(w.events("acknowledged"));
        assert_json_eq!(
            pick(&ack, &["integration_id", "tree"]),
            tuple(vec![ID.into(), tree.as_str().into()])
        );
        assert_untouched(&w, &run_tip);
        resume_as(&mut w, "supervisor-3");
        w.run();
        // exactly the acknowledged tree is committed, once, naming the dispatch that handed back
        let resolved = one(w.events("integration_resolved"));
        let tip = text(&resolved["commit"]).to_string();
        assert_eq!(resolved["dispatch_id"], INTEGRATE);
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^{{tree}}")]),
            tree
        );
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^")]),
            run_tip
        );
        let body = run_git(&w.repo, &["log", "-1", "--format=%B", &tip]);
        assert!(
            body.contains(&format!("Leadhand-Dispatch: {INTEGRATE}")),
            "{body}"
        );
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        assert_eq!(w.branch_tip(RUN), tip);
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:src/dir/c")]),
            "c"
        );
    }

    /// The lines of "Needs your attention" in the run's report, each without its `- `.
    #[track_caller]
    fn report_attention(w: &FakeSupervisor) -> Vec<String> {
        w.cli(&os_args!["report", run_dir(w)]).ok();
        let report = read_text(&run_dir(w).join("report.md"));
        let attention = report
            .split("## Needs your attention")
            .nth(1)
            .expect("a Needs your attention section");
        let attention = attention.split("## Result").next().unwrap();
        attention
            .lines()
            .filter_map(|l| l.strip_prefix("- "))
            .map(str::to_string)
            .collect()
    }

    /// The lines `status` prints for the run.
    #[track_caller]
    fn status_text(w: &FakeSupervisor) -> Vec<String> {
        let out = w.cli(&os_args!["status", run_dir(w)]).ok().stdout_text();
        out.lines().map(str::to_string).collect()
    }

    /// Status and the report name an integration left open with a conflict leadhand can't
    /// verify, with its candidate tree and the command that acknowledges it.
    #[test]
    fn test_status_and_the_report_name_an_open_integration_with_its_candidate_tree() {
        let mut w = directory_rename();
        w.run();
        let tree = text(&open(&w)["tree"]).to_string();
        let candidate = format!("integration {ID}: the tree leadhand would commit: {tree}");
        let rd = run_dir(&w);
        let command = format!(
            "acknowledge '{}' --integration {ID} --tree {tree}",
            rd.to_str().unwrap()
        );
        for lines in [status_text(&w), report_attention(&w)] {
            assert!(lines.contains(&candidate), "{lines:?}");
            assert!(
                lines.iter().any(|l| l.starts_with(&format!(
                    "integration {ID}: next, once you have checked that tree: "
                )) && l.ends_with(&command)),
                "{command:?} in {lines:?}"
            );
        }
    }

    /// N1: once a cancel is requested of a run blocked on an integration whose tree the
    /// operator acknowledged, status says that nothing is committed, as the acknowledgment
    /// said: the cancel comes before anything new, the commit included.
    #[test]
    fn test_status_says_nothing_is_committed_once_a_cancel_follows_the_acknowledgment() {
        let mut w = directory_rename();
        w.run();
        let tree = text(&open(&w)["tree"]).to_string();
        acknowledge(&w, &tree).ok();
        w.cli(&os_args!["cancel", run_dir(&w)]).ok();
        let want = format!(
            "integration {ID} was acknowledged by the operator at the tree {tree}: the run is \
             cancelled, so nothing is committed"
        );
        for lines in [status_text(&w), report_attention(&w)] {
            assert!(lines.contains(&want), "{want:?} in {lines:?}");
            assert!(
                !lines.iter().any(|l| l.contains("the next step commits")),
                "{lines:?}"
            );
        }
    }

    /// N2: a pause requested before the acknowledgment ends the run at its next step, so the
    /// acknowledgment says the commit comes at the step after the relaunch that follows.
    #[test]
    fn test_an_acknowledgment_after_a_pause_says_the_pause_ends_the_run_first() {
        let mut w = directory_rename();
        let integrate = drive_to(&mut w, "integrate", 1);
        w.act(&integrate);
        let tree = text(&open(&w)["tree"]).to_string();
        assert_empty!(w.events("outcome"));
        w.cli(&os_args!["pause", run_dir(&w)]).ok();
        let out = acknowledge(&w, &tree).ok().stdout_text();
        let want = format!(
            "integration {ID} acknowledged: a pause is requested, so the run's next step ends \
             it paused; once it is launched again after that, its next step commits exactly \
             the tree {tree}, or nothing if the checkout has changed by then. Go on with: "
        );
        assert!(out.starts_with(&want), "{out}");
    }

    /// N2 in status: once the run is blocked on the integration, its pause flag still waiting
    /// (written while the step that ended the run was deciding, so the flag `pause` refuses
    /// afterwards is written here as it wrote it), the acknowledged integration's line says
    /// what the acknowledgment said: the pause ends the run first.
    #[test]
    fn test_status_says_a_requested_pause_ends_the_run_before_the_acknowledged_commit() {
        let mut w = directory_rename();
        w.run();
        let tree = text(&open(&w)["tree"]).to_string();
        std::fs::write(
            run_dir(&w).join("pause"),
            r#"{"requested_at": "2026-12-14T00:00:00Z", "by_pid": 1}"#,
        )
        .unwrap();
        let out = acknowledge(&w, &tree).ok().stdout_text();
        assert!(out.contains("a pause is requested"), "{out}");
        let want = format!(
            "integration {ID} was acknowledged by the operator at the tree {tree}: a pause is \
             requested, so the run's next step ends it paused; once it is launched again after \
             that, its next step commits exactly that tree, or nothing if the checkout has \
             changed — next: "
        );
        let run = format!(" run '{}'", run_dir(&w).to_str().unwrap());
        for lines in [status_text(&w), report_attention(&w)] {
            assert!(
                lines
                    .iter()
                    .any(|l| l.starts_with(&want) && l.ends_with(&run)),
                "{want:?} … {run:?} in {lines:?}"
            );
        }
    }

    /// Task 8's mixed record: Git's record names the conflicted path and one that isn't.
    const MIXED: &str = r#"{"messages": [{"paths": ["src/shared.txt", "src/gone.txt"],
        "kind": "CONFLICT (rename/delete)",
        "message": "CONFLICT (rename/delete): src/gone.txt renamed to src/shared.txt\n"}]}"#;

    #[test]
    fn test_a_record_naming_an_unchecked_path_stays_open_and_a_changed_candidate_is_refused() {
        let mut w = shared();
        merge_hook(&mut w, MIXED);
        let run_tip = w.branch_tip(RUN);
        w.script(
            1,
            "integrate",
            [resolving(
                &[("src/shared.txt", "both\n")],
                &[
                    "- edited: src/shared.txt",
                    "- record 1: kept the renamed file",
                ],
            )],
        );
        w.run();
        // the conflicted path is resolved, yet the record names a path no line can check
        assert_untouched(&w, &run_tip);
        let o = open(&w);
        let first = text(&o["tree"]).to_string();
        assert_json_eq!(o["refused"], jv("[]"));
        let unverifiable = one(o["unverifiable"].as_array().unwrap().to_vec());
        assert_json_eq!(
            pick(&unverifiable, &["record", "kind", "unchecked", "line"]),
            jv(r#"[1, "CONFLICT (rename/delete)", ["src/gone.txt"], "kept the renamed file"]"#)
        );
        let why = reasons(&w);
        assert!(why.contains("record 1 (CONFLICT (rename/delete))"), "{why}");
        assert!(why.contains("src/gone.txt"), "{why}");
        assert!(
            why.contains("the worker's line for it: kept the renamed file"),
            "{why}"
        );

        // refused, nothing recorded: another ID, a tree that isn't the candidate, --dispatch's
        // arguments mixed in
        let rd = run_dir(&w);
        let wrong = "1".repeat(40);
        let r = acknowledge(&w, &wrong);
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().contains(&first), "{r}");
        let r = w.cli(&os_args![
            "acknowledge",
            &rd,
            "--integration",
            "c1-i2",
            "--tree",
            &first
        ]);
        assert_eq!(r.code, 1, "{r}");
        for args in [
            os_args!["acknowledge", &rd, "--integration", ID].to_vec(),
            os_args![
                "acknowledge",
                &rd,
                "--dispatch",
                INTEGRATE,
                "--tree",
                &first
            ]
            .to_vec(),
            os_args![
                "acknowledge",
                &rd,
                "--dispatch",
                INTEGRATE,
                "--integration",
                ID,
                "--tree",
                &first
            ]
            .to_vec(),
            os_args!["acknowledge", &rd].to_vec(),
        ] {
            let r = w.cli(&args);
            assert_eq!(r.code, 2, "{r}");
        }
        assert_empty!(w.events("acknowledged"));

        // acknowledged, then the checkout changes: the commit is refused, the integration open
        // with the new candidate, and the earlier acknowledgment no longer counts
        acknowledge(&w, &first).ok();
        git::write(&w.workspace(), &[("src/shared.txt", "both, changed\n")]);
        resume(&mut w);
        w.run();
        assert_untouched(&w, &run_tip);
        let second = text(&open(&w)["tree"]).to_string();
        assert_ne!(second, first);
        assert!(reasons(&w).contains(&format!("--integration {ID} --tree {second}")));
        resume_as(&mut w, "supervisor-3");
        w.run();
        assert_untouched(&w, &run_tip);

        acknowledge(&w, &second).ok();
        resume_as(&mut w, "supervisor-4");
        w.run();
        let tip = text(&one(w.events("integration_resolved"))["commit"]).to_string();
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^{{tree}}")]),
            second
        );
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{RUN}:src/shared.txt")]),
            "both, changed"
        );
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
    }

    #[test]
    fn test_a_conflict_reported_only_by_the_exit_status_is_closed_only_by_the_acknowledgment() {
        let mut w = shared();
        // The hook's record of a conflict Git reported by its exit status alone (`EXIT_ONLY`).
        // It empties the conflicted-file list too, so src/shared.txt counts as replayed and is
        // committed as the replay wrote it, Git's markers included: the hook's artifact, never
        // an integration's result.
        merge_hook(&mut w, r#"{"exit": 1, "conflicted": [], "messages": []}"#);
        let run_tip = w.branch_tip(RUN);
        // the integrator has no conflict to name; its question's answer closes nothing either
        w.script(
            1,
            "integrate",
            [Step {
                status: Some("QUESTION".into()),
                ..resolving(&[], &[])
            }],
        );
        w.script(1, "answer", [Step::default(), resolving(&[], &[])]);
        w.rulings.insert(1, vec!["Go on.".to_string()]);
        w.run();
        assert_eq!(last(&w.dispatch_ids(), 2), [INTEGRATE, "c1-a2-answer-1"]);
        assert_untouched(&w, &run_tip);
        let o = open(&w);
        let tree = text(&o["tree"]).to_string();
        assert_eq!(o["dispatch_id"], "c1-a2-answer-1");
        assert_json_eq!(o["unverifiable"], jv(r#"[{"record": null}]"#));
        let why = reasons(&w);
        assert!(
            why.contains("Git reported a conflict it named no file or message for"),
            "{why}"
        );
        assert!(
            why.contains(&format!("--integration {ID} --tree {tree}")),
            "{why}"
        );
        acknowledge(&w, &tree).ok();
        resume(&mut w);
        w.run();
        let resolved = one(w.events("integration_resolved"));
        let tip = text(&resolved["commit"]).to_string();
        assert_eq!(resolved["dispatch_id"], "c1-a2-answer-1");
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^{{tree}}")]),
            tree
        );
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
    }

    /// The hook's record of a conflict Git reported by its exit status alone. The hook empties
    /// the conflicted-file list as well, so no path of these fixtures needs a resolution line,
    /// and src/shared.txt is committed as the replay wrote it, Git's markers included. That
    /// content is the hook's artifact: no integration commits a marker of a conflict Git named.
    const EXIT_ONLY: &str = r#"{"exit": 1, "conflicted": [], "messages": []}"#;

    /// The `integration_resolved` events of integration `id`.
    #[track_caller]
    fn resolved_of(w: &FakeSupervisor, id: &str) -> Vec<Json> {
        w.events("integration_resolved")
            .into_iter()
            .filter(|e| e["id"] == id)
            .collect()
    }

    /// The commit integration `ID` was resolved at, once, by `dispatch`: exactly `tree`, on the
    /// run tip.
    #[track_caller]
    fn assert_committed_once(
        w: &FakeSupervisor,
        dispatch: &str,
        tree: &str,
        run_tip: &str,
    ) -> String {
        let resolved = one(resolved_of(w, ID));
        let tip = text(&resolved["commit"]).to_string();
        assert_eq!(resolved["dispatch_id"], dispatch);
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^{{tree}}")]),
            tree
        );
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^")]),
            run_tip
        );
        tip
    }

    #[test]
    fn test_a_blocked_integrators_unverifiable_conflict_waits_and_its_acknowledged_tree_is_committed()
     {
        let mut w = shared();
        merge_hook(&mut w, EXIT_ONLY);
        let run_tip = w.branch_tip(RUN);
        w.script(
            1,
            "integrate",
            [Step {
                status: Some("BLOCKED".into()),
                blocked_by: Some("environment".into()),
                ..resolving(&[], &[])
            }],
        );
        w.run();
        // the step is not issued again: the integration waits on the operator, with the command
        assert_eq!(last(&w.dispatch_ids(), 1), [INTEGRATE]);
        assert_untouched(&w, &run_tip);
        let o = open(&w);
        let tree = text(&o["tree"]).to_string();
        assert_eq!(o["dispatch_id"], INTEGRATE);
        let command = format!("--integration {ID} --tree {tree}");
        let why = reasons(&w);
        assert!(why.contains(&command), "{why}");
        let status = w.cli(&os_args!["status", run_dir(&w)]).ok().stdout_text();
        assert!(status.contains("blocked (decision needed)"), "{status}");
        assert!(status.contains(&command), "{status}");
        // a relaunch without the acknowledgment ends the same way, nothing issued or committed
        resume(&mut w);
        w.run();
        assert_eq!(last(&w.dispatch_ids(), 1), [INTEGRATE]);
        assert_untouched(&w, &run_tip);
        assert!(reasons(&w).contains(&command));

        // acknowledged: the next step commits exactly that tree, once
        acknowledge(&w, &tree).ok();
        resume_as(&mut w, "supervisor-3");
        w.run();
        let tip = assert_committed_once(&w, INTEGRATE, &tree, &run_tip);
        let body = run_git(&w.repo, &["log", "-1", "--format=%B", &tip]);
        assert!(
            body.contains(&format!("Leadhand-Dispatch: {INTEGRATE}")),
            "{body}"
        );
        // the operator's word settled the integration, so the worker's BLOCKED issues nothing
        // again: the card goes on from that commit, its re-review and verify, and lands with it
        assert_eq!(one(w.events("integration_recorded"))["id"], ID);
        assert_eq!(one(w.events("rebased"))["dispatch_id"], INTEGRATE);
        assert_eq!(
            last(&w.dispatch_ids(), 3),
            [INTEGRATE, "c1-a2-rereview-1", "c1-a2-verify-1"]
        );
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        assert_eq!(w.branch_tip(RUN), tip);
    }

    #[test]
    fn test_a_spent_integrator_at_the_ladders_end_waits_unparked_and_its_acknowledged_tree_is_committed()
     {
        let mut w = shared();
        merge_hook(&mut w, EXIT_ONLY);
        let run_tip = w.branch_tip(RUN);
        // the first integrator's resolutions can't be read, so nothing waits and the next rung,
        // the ladder's last with one vendor, gets the integration; its worker is spent too, and
        // leaves every path classified
        w.script(
            1,
            "integrate",
            [
                Step {
                    status: Some("SPENT".into()),
                    ..resolving(&[], &["- nonsense"])
                },
                Step {
                    status: Some("SPENT".into()),
                    ..resolving(&[], &[])
                },
            ],
        );
        w.run();
        let spent = "c1-a3-integrate-1";
        assert_eq!(last(&w.dispatch_ids(), 2), [INTEGRATE, spent]);
        // the card is not parked at the ladder's end: its integration waits on the operator
        assert_eq!(w.events("parked").len(), 1);
        assert_untouched(&w, &run_tip);
        let o = open(&w);
        let tree = text(&o["tree"]).to_string();
        assert_eq!(o["dispatch_id"], spent);
        let command = format!("--integration {ID} --tree {tree}");
        let why = reasons(&w);
        assert!(why.contains(&command), "{why}");
        let status = w.cli(&os_args!["status", run_dir(&w)]).ok().stdout_text();
        assert!(status.contains(&command), "{status}");

        acknowledge(&w, &tree).ok();
        resume(&mut w);
        w.run();
        // the next step committed exactly that tree, once; the operator's word settled the
        // integration, so SPENT moves no ladder: the card goes on from that commit, its
        // re-review and verify, and lands with it, never parked at the ladder's end
        let tip = assert_committed_once(&w, spent, &tree, &run_tip);
        assert_eq!(w.events("parked").len(), 1);
        assert_eq!(one(w.events("rebased"))["dispatch_id"], spent);
        assert_eq!(
            last(&w.dispatch_ids(), 3),
            [spent, "c1-a3-rereview-1", "c1-a3-verify-1"]
        );
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        assert_eq!(w.branch_tip(RUN), tip);
    }

    #[test]
    fn test_a_parked_cards_waiting_integration_names_both_ways_on_and_commits_its_acknowledged_tree()
     {
        let mut w = shared();
        merge_hook(&mut w, EXIT_ONLY);
        let run_tip = w.branch_tip(RUN);
        // the integrator asks, and the supervisor parks the card on its question
        w.script(
            1,
            "integrate",
            [Step {
                status: Some("QUESTION".into()),
                ..resolving(&[], &[])
            }],
        );
        w.parks
            .insert(1, "product decision: which side".to_string());
        w.run();
        assert_eq!(last(&w.dispatch_ids(), 1), [INTEGRATE]);
        assert_untouched(&w, &run_tip);
        let tree = text(&open(&w)["tree"]).to_string();
        // both ways on are named: the unpark that answers the question, and the acknowledgment
        let command = format!("--integration {ID} --tree {tree}");
        let why = reasons(&w);
        assert!(why.contains("card 1 is parked"), "{why}");
        assert!(why.contains(" unpark "), "{why}");
        assert!(why.contains(&command), "{why}");
        let status = w.cli(&os_args!["status", run_dir(&w)]).ok().stdout_text();
        assert!(status.contains(&command), "{status}");

        // acknowledged while parked: the next step commits exactly that tree, once, and the
        // card stays parked, its workspace free again
        acknowledge(&w, &tree).ok();
        w.env.remove("LEADHAND_TEST_MERGE_RECORD");
        resume(&mut w);
        w.run();
        let tip = assert_committed_once(&w, INTEGRATE, &tree, &run_tip);
        assert_eq!(w.branch_tip(CARD1), tip);
        assert_json_eq!(accepted_cards(&w), jv("[2]"));
        assert_eq!(w.events("outcome").len(), 1);
        assert_eq!(last(&w.dispatch_ids(), 1), [INTEGRATE]);
        // the unpark then takes the card on from that commit
        w.parks.remove(&1).expect("card 1's park");
        unpark(&w, 1, NOTE);
        w.run();
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        assert!(git_ok(&w.repo, &["merge-base", "--is-ancestor", &tip, RUN]));
    }

    /// The integrator removes src/shared.txt and hides it from Git's status as a sparse
    /// checkout does (marked skip-worktree, the file gone).
    fn hide_shared(_w: &FakeSupervisor, ws: &Path, _a: &Json) {
        std::fs::remove_file(ws.join("src/shared.txt")).unwrap();
        run_git(ws, &["update-index", "--skip-worktree", "src/shared.txt"]);
    }

    #[test]
    fn test_through_a_sparse_checkout_the_tree_acknowledged_is_the_tree_shown_and_committed() {
        let mut w = shared();
        merge_hook(&mut w, EXIT_ONLY);
        let run_tip = w.branch_tip(RUN);
        w.script(
            1,
            "integrate",
            [Step {
                tamper: Some(Box::new(hide_shared)),
                ..resolving(
                    &[],
                    &["- worker edit: src/shared.txt: the card's file goes"],
                )
            }],
        );
        w.run();
        assert_untouched(&w, &run_tip);
        let tree = text(&open(&w)["tree"]).to_string();
        let ws = w.workspace();
        let mark = || run_git(&ws, &["ls-files", "-v", "src/shared.txt"]);
        // the handback put the worker's mark back on the file it removed
        assert_eq!(mark(), "S src/shared.txt");
        assert!(reasons(&w).contains(&format!("--integration {ID} --tree {tree}")));
        // the tree status shows is the one the acknowledgment computes, the mark left as it was
        let out = acknowledge(&w, &tree).ok().stdout_text();
        assert!(
            out.contains(&format!("integration {ID} acknowledged")),
            "{out}"
        );
        assert_eq!(mark(), "S src/shared.txt");
        // and the one the commit computes again: exactly that tree, the removal in it
        resume(&mut w);
        w.run();
        let tip = assert_committed_once(&w, INTEGRATE, &tree, &run_tip);
        assert_eq!(
            run_git(
                &w.repo,
                &["diff-tree", "-r", "--no-commit-id", "--name-status", &tip]
            ),
            "A\tsrc/card1/c1-a1-answer-1.txt\nD\tsrc/shared.txt"
        );
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
    }

    #[test]
    fn test_a_checkout_changed_between_the_comparison_and_the_staging_commits_nothing() {
        let mut w = shared();
        merge_hook(&mut w, EXIT_ONLY);
        let run_tip = w.branch_tip(RUN);
        w.script(1, "integrate", [resolving(&[], &[])]);
        w.run();
        let tree = text(&open(&w)["tree"]).to_string();
        acknowledge(&w, &tree).ok();
        // after the commit has compared the candidate with the acknowledged tree and before
        // it stages, the card's file changes in the checkout
        let file = w.workspace().join("src/card1/c1-a1-answer-1.txt");
        let script = w.tmp.join("change the card's file.sh");
        common::engine::write_script(
            &script,
            &format!("#!/bin/sh\nprintf 'changed\\n' > '{}'\n", file.display()),
        );
        w.env
            .set("LEADHAND_TEST_RUN_AT", "before_integration_staged")
            .set("LEADHAND_TEST_RUN_PROGRAM", &script);
        resume(&mut w);
        // the step after the relaunch: the commit of the acknowledged tree, then the next
        // dispatch
        let next = loop {
            let a = w.next();
            if a["action"] == "dispatch" {
                break a;
            }
            w.act(&a);
        };
        w.env.remove("LEADHAND_TEST_RUN_AT");
        // only the acknowledged tree is ever committed: Git staged another, which is unstaged
        // again, and the integration stays open naming both
        assert_untouched(&w, &run_tip);
        assert_eq!(read_text(&file), "changed\n");
        let o = open(&w);
        assert_eq!(o["dispatch_id"], INTEGRATE);
        let error = text(&o["error"]).to_string();
        assert!(
            error.starts_with("Git staged the tree ")
                && error.contains(&format!(
                    " for the integration's commit, not {tree}, the tree leadhand compared"
                )),
            "{error}"
        );
        // the acknowledgment no longer counts: the integrator's READY is followed as for any
        // integration left open, by the next attempt, told why
        assert_eq!(next["dispatch_id"], "c1-a3-integrate-1");
        let notes = text(&requested(&w, "c1-a3-integrate-1")["notes"]).to_string();
        assert!(notes.contains(&error), "{notes}");
    }

    #[test]
    fn test_an_acknowledgment_once_the_cancel_is_requested_promises_no_commit_and_none_is_made() {
        let mut w = shared();
        merge_hook(&mut w, EXIT_ONLY);
        let run_tip = w.branch_tip(RUN);
        w.script(1, "integrate", [resolving(&[], &[])]);
        w.run();
        let tree = text(&open(&w)["tree"]).to_string();
        // the operator cancels the blocked run, then acknowledges the tree: the cancel ends the
        // run before any other step, so the acknowledgment says nothing will be committed
        w.cli(&os_args!["cancel", run_dir(&w)]).ok();
        let out = acknowledge(&w, &tree).ok().stdout_text();
        assert!(
            out.contains(&format!(
                "integration {ID} acknowledged: the run is cancelled, so nothing is committed."
            )),
            "{out}"
        );
        assert!(!out.contains("the next step commits"), "{out}");
        resume(&mut w);
        let done = w.next();
        assert_json_eq!(
            pick(&done, &["action", "outcome", "qualifier"]),
            jv(r#"["done", "incomplete", "cancelled"]"#),
            "{done}"
        );
        assert_untouched(&w, &run_tip);
        // nothing waits on the operator any more: the run's copy goes with the ending
        let copy = Path::new(&run_git(&w.repo, &["rev-parse", "--absolute-git-dir"]))
            .join("leadhand")
            .join(run_id(&w));
        assert!(!copy.exists(), "{} is still there", copy.display());
    }

    #[test]
    fn test_an_interrupted_integrate_is_issued_again_with_the_same_record_and_checkout() {
        let mut w = two_conflicts();
        w.guarded();
        let run_tip = w.branch_tip(RUN);
        w.script(
            1,
            "integrate",
            [
                Step {
                    crash: Some("before_commit".into()),
                    ..resolving(&[("src/a.txt", "both a\n")], &[])
                },
                resolving(
                    &[("src/b.txt", "both b\n")],
                    &["- edited: src/a.txt", "- edited: src/b.txt"],
                ),
            ],
        );
        let integrate = drive_to(&mut w, "integrate", 1);
        w.act(&integrate);
        resume_guarded(&mut w);
        let again = drive_to(&mut w, "integrate", 1);
        // found dead with no report: nothing committed or swept, the same record briefed again
        assert_eq!(again["dispatch_id"], "c1-a2-integrate-2");
        assert_untouched(&w, &run_tip);
        assert_empty!(w.events("violation"));
        assert_eq!(w.events("replay_written").len(), 1);
        assert_eq!(
            requested(&w, "c1-a2-integrate-2")["extra"]["integration"],
            ID
        );
        assert_eq!(ws_text(&w, "src/a.txt"), "both a\n");
        assert!(ws_text(&w, "src/b.txt").contains("<<<<<<<"));
        let text_ = brief(&again["brief"]);
        assert!(
            text_.contains("src/a.txt") && text_.contains("src/b.txt"),
            "{text_}"
        );
        w.act(&again);
        let tip = w.branch_tip(CARD1);
        assert_eq!(
            one(w.events("integration_resolved"))["commit"],
            tip.as_str()
        );
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^")]),
            run_tip
        );
        w.run();
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
    }

    #[test]
    fn test_a_blocked_integrations_acknowledgment_saves_the_partial_resolution_and_replays_again() {
        // an unguarded run: recovery can't account for the dead integrator (D19)
        let mut w = two_conflicts();
        let run_tip = w.branch_tip(RUN);
        w.script(
            1,
            "integrate",
            [Step {
                crash: Some("before_commit".into()),
                ..resolving(&[("src/a.txt", "both a\n")], &[])
            }],
        );
        let integrate = drive_to(&mut w, "integrate", 1);
        w.act(&integrate);
        resume(&mut w);
        w.run();
        let out = w.events("outcome").pop().unwrap();
        assert_json_eq!(
            pick(&out, &["outcome", "qualifier"]),
            jv(r#"["blocked", "environment"]"#)
        );
        assert_untouched(&w, &run_tip);
        assert_eq!(ws_text(&w, "src/a.txt"), "both a\n");
        // --integration is refused while a dispatch of its chain is unaccounted for
        let r = acknowledge(&w, &"1".repeat(40));
        assert_eq!(r.code, 1, "{r}");
        w.cli(&os_args![
            "acknowledge",
            run_dir(&w),
            "--dispatch",
            INTEGRATE
        ])
        .ok();
        // the partial resolution is saved as leftovers, the checkout back at the run tip
        let saved = one(found_by(&w, "implementer"));
        let kept = text(&saved["ref"]);
        assert!(kept.ends_with("/leftovers/1"), "{kept}");
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{kept}:src/a.txt")]),
            "both a"
        );
        assert_eq!(
            run_git(
                &w.workspace(),
                &["status", "--porcelain", "--untracked-files=all"]
            ),
            ""
        );
        assert_eq!(w.events("replay_written").len(), 1);
        resume_as(&mut w, "supervisor-3");
        let again = drive_to(&mut w, "integrate", 1);
        // the replay is written again from the record, and the same step issued again
        assert_eq!(again["dispatch_id"], "c1-a2-integrate-2");
        assert_eq!(w.events("replay_written").len(), 2);
        assert!(ws_text(&w, "src/a.txt").contains("<<<<<<<"));
        assert_untouched(&w, &run_tip);
        w.run();
        assert_eq!(
            one(w.events("integration_resolved"))["dispatch_id"],
            "c1-a2-integrate-2"
        );
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
    }

    #[test]
    fn test_a_blocked_integrator_that_left_the_run_tips_checkout_gets_the_replay_written_again() {
        // an unguarded run: recovery can't account for the dead integrator (D19)
        let mut w = shared();
        let run_tip = w.branch_tip(RUN);
        // the integrator puts the run tip's checkout back and dies: the conflicted file as the
        // run has it, then the card's own file removed
        w.script(
            1,
            "integrate",
            [Step {
                crash: Some("before_commit".into()),
                ..files(&SHARED_TWO)
            }],
        );
        let integrate = drive_to(&mut w, "integrate", 1);
        w.act(&integrate);
        let ws = w.workspace();
        std::fs::remove_file(ws.join("src/card1/c1-a1-answer-1.txt")).unwrap();
        let status = || run_git(&ws, &["status", "--porcelain", "--untracked-files=all"]);
        assert_eq!(status(), "");
        resume(&mut w);
        w.run();
        let out = w
            .cli(&os_args![
                "acknowledge",
                run_dir(&w),
                "--dispatch",
                INTEGRATE
            ])
            .ok()
            .stdout_text();
        // nothing was there to save, and the checkout is still the run tip's
        assert!(out.contains("its replay is written again"), "{out}");
        assert_empty!(found_by(&w, "implementer"));
        assert_eq!(status(), "");
        assert_eq!(w.events("replay_written").len(), 1);
        resume_as(&mut w, "supervisor-3");
        let again = drive_to(&mut w, "integrate", 1);
        // the replay is written again from the record before the same step is issued again
        assert_eq!(again["dispatch_id"], "c1-a2-integrate-2");
        assert_eq!(w.events("replay_written").len(), 2);
        assert!(ws_text(&w, "src/shared.txt").contains("<<<<<<<"));
        assert!(ws.join("src/card1/c1-a1-answer-1.txt").exists());
        assert_untouched(&w, &run_tip);
        w.run();
        assert_eq!(
            one(w.events("integration_resolved"))["dispatch_id"],
            "c1-a2-integrate-2"
        );
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
    }

    /// `next` crashed at `point` (its `k`-th pass), then run to the end.
    #[track_caller]
    fn crash_next(w: &mut FakeSupervisor, point: &str) {
        for _ in 0..40 {
            let r = w.cli_with(
                &os_args!["next", run_dir(w)],
                CliOpts {
                    crash: Some(point),
                    ..CliOpts::default()
                },
            );
            if r.code == 97 {
                return;
            }
            let a = r.ok().json();
            assert_ne!(a["action"], "done", "{point} was never reached");
            w.act(&a);
        }
        panic!("{point} was never reached");
    }

    #[test]
    fn test_a_crash_around_the_replay_or_after_the_dispatch_recovers_once() {
        for point in [
            "before_integration_record",
            "before_replay",
            "after_replay",
            "after_integrate_request",
        ] {
            let mut w = shared();
            let run_tip = w.branch_tip(RUN);
            crash_next(&mut w, point);
            let recorded = w.events("integration_recorded").len();
            assert_eq!(
                recorded,
                usize::from(point != "before_integration_record"),
                "{point}"
            );
            let written = w.events("replay_written").len();
            assert_eq!(
                written,
                usize::from(point == "after_integrate_request"),
                "{point}"
            );
            let integrate = drive_to(&mut w, "integrate", 1);
            assert_eq!(integrate["dispatch_id"], INTEGRATE, "{point}");
            assert_eq!(w.events("integration_recorded").len(), 1, "{point}");
            assert_eq!(w.events("replay_written").len(), 1, "{point}");
            assert_eq!(
                w.events("dispatch_requested")
                    .iter()
                    .filter(|e| e["dispatch_kind"] == "integrate")
                    .count(),
                1,
                "{point}"
            );
            assert_empty!(w.events("violation"));
            assert_eq!(w.branch_tip(CARD1), run_tip, "{point}");
            assert_eq!(
                run_git(
                    &w.workspace(),
                    &["status", "--porcelain", "--untracked-files=all"]
                ),
                " M src/shared.txt\n?? src/card1/c1-a1-answer-1.txt",
                "{point}"
            );
            w.act(&integrate);
            w.run();
            assert_eq!(w.events("integration_resolved").len(), 1, "{point}");
            assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
        }
    }

    /// Spec E4's crash safety (B-M1): a relaunch that finds the replay written and nothing
    /// dispatched checks that the checkout is the replay as recorded before it dispatches. As
    /// recorded, the integrate is issued on it as it is. Changed (here by hand: a file the
    /// replay wrote and a file outside it), what the checkout holds is kept and cleared as
    /// leftovers, and the replay is written again from the record before the integrate is
    /// issued, so no edit made before the dispatch is taken for the integrator's.
    #[test]
    fn test_a_relaunch_finding_the_replay_changed_before_any_dispatch_writes_it_again() {
        let status = |w: &FakeSupervisor| {
            run_git(
                &w.workspace(),
                &["status", "--porcelain", "--untracked-files=all"],
            )
        };
        let replayed = " M src/shared.txt\n?? src/card1/c1-a1-answer-1.txt";
        // As recorded: nothing is kept or written again.
        let mut w = shared();
        crash_next(&mut w, "after_replay_recorded");
        assert_eq!(w.events("replay_written").len(), 1);
        assert_empty!(
            w.events("dispatch_requested")
                .into_iter()
                .filter(|e| e["dispatch_kind"] == "integrate")
                .collect::<Vec<_>>()
        );
        let integrate = drive_to(&mut w, "integrate", 1);
        assert_eq!(integrate["dispatch_id"], INTEGRATE);
        assert_eq!(w.events("replay_written").len(), 1);
        assert_empty!(w.events("violation"));
        assert_eq!(status(&w), replayed);

        // Changed before the relaunch.
        let mut w = shared();
        let run_tip = w.branch_tip(RUN);
        crash_next(&mut w, "after_replay_recorded");
        let ws = w.workspace();
        std::fs::write(ws.join("src/shared.txt"), "the operator's\n").unwrap();
        std::fs::write(ws.join("README.md"), "the operator's readme\n").unwrap();
        let integrate = drive_to(&mut w, "integrate", 1);
        assert_eq!(integrate["dispatch_id"], INTEGRATE);
        assert_eq!(w.events("replay_written").len(), 2);
        let kept = one(found_by(&w, "implementer"));
        let at = text(&kept["ref"]);
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{at}:README.md")]),
            "the operator's readme"
        );
        assert_eq!(
            run_git(&w.repo, &["show", &format!("{at}:src/shared.txt")]),
            "the operator's"
        );
        assert!(
            seq(&kept) < seq(&w.events("replay_written").pop().unwrap()),
            "{kept}"
        );
        // The checkout is the replay again: the run tip's README.md, the conflict's markers.
        assert_eq!(ws_text(&w, "README.md"), "hello\n");
        assert!(ws_text(&w, "src/shared.txt").contains("<<<<<<<"));
        assert_eq!(status(&w), replayed);
        assert_untouched(&w, &run_tip);
        w.act(&integrate);
        w.run();
        assert_eq!(
            one(w.events("integration_resolved"))["dispatch_id"],
            INTEGRATE
        );
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
    }

    #[test]
    fn test_each_crash_before_dispatch_keeps_the_new_edits_and_restores_the_replay() {
        let mut w = shared();
        let run_tip = w.branch_tip(RUN);
        for edit in ["first edit", "second edit"] {
            crash_next(&mut w, "after_replay_recorded");
            assert!(ws_text(&w, "src/shared.txt").contains("<<<<<<<"));
            std::fs::write(w.workspace().join("src/shared.txt"), edit).unwrap();
        }
        let integrate = drive_to(&mut w, "integrate", 1);
        assert_eq!(integrate["dispatch_id"], INTEGRATE);
        assert_eq!(w.events("replay_written").len(), 3);
        let kept = found_by(&w, "implementer");
        assert_eq!(kept.len(), 2);
        let dispatched = w.events("dispatch_requested").pop().unwrap();
        for (event, edit) in kept.iter().zip(["first edit", "second edit"]) {
            let at = text(&event["ref"]);
            assert_eq!(
                run_git(&w.repo, &["show", &format!("{at}:src/shared.txt")]),
                edit
            );
            assert!(seq(event) < seq(&dispatched));
        }
        assert!(ws_text(&w, "src/shared.txt").contains("<<<<<<<"));
        assert_untouched(&w, &run_tip);
    }

    #[test]
    fn test_a_crash_after_an_answers_handback_commits_once() {
        let mut w = shared();
        let run_tip = w.branch_tip(RUN);
        w.script(
            1,
            "integrate",
            [Step {
                status: Some("QUESTION".into()),
                ..resolving(&[], &[])
            }],
        );
        w.rulings.insert(1, vec!["Keep card one's.".to_string()]);
        let answer = {
            let integrate = drive_to(&mut w, "integrate", 1);
            w.act(&integrate);
            drive_to(&mut w, "answer", 1)
        };
        let did = text(&answer["dispatch_id"]).to_string();
        assert_eq!(did, "c1-a2-answer-1");
        let worker = w.launch(&answer);
        let reply = w.perform(&answer, &worker).expect("the worker's reply");
        let rd = run_dir(&w);
        let args: Vec<&std::ffi::OsStr> = [
            "record".as_ref(),
            rd.as_os_str(),
            "result".as_ref(),
            "--dispatch".as_ref(),
            did.as_ref(),
            "--worker".as_ref(),
            worker.as_ref(),
            "--reply".as_ref(),
            "-".as_ref(),
        ]
        .to_vec();
        let r = w.cli_with(
            &args,
            CliOpts {
                crash: Some("after_result_files"),
                stdin: Some(reply.as_str()),
                ..CliOpts::default()
            },
        );
        assert_eq!(r.code, 97, "{r}");
        // the handback committed; the result is not recorded yet
        assert!(
            w.events("result_recorded")
                .iter()
                .all(|e| e["dispatch_id"] != did.as_str())
        );
        let tip = w.branch_tip(CARD1);
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^")]),
            run_tip
        );
        w.cli_with(
            &args,
            CliOpts {
                stdin: Some(reply.as_str()),
                ..CliOpts::default()
            },
        )
        .ok();
        assert_eq!(w.branch_tip(CARD1), tip);
        let resolved = one(w.events("integration_resolved"));
        assert_json_eq!(
            pick(&resolved, &["dispatch_id", "commit"]),
            tuple(vec![did.as_str().into(), tip.as_str().into()])
        );
        w.run();
        assert_eq!(one(w.events("rebased"))["tip"], tip.as_str());
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
    }

    /// The event kinds 0.4.0 added: the launch history's two (D20), recovery's block and the
    /// acknowledgment (D19, D27), and the integration's four.
    const SINCE_0_3_0: [&str; 8] = [
        "requires_leadhand_0_4",
        "launched",
        "recovery_blocked",
        "acknowledged",
        "integration_recorded",
        "replay_written",
        "integration_resolved",
        "integration_open",
    ];

    /// The run's log as 0.3.0 writes it: every event of a kind 0.4.0 added left out, the 0.4.0
    /// requirement marker among them.
    #[track_caller]
    fn as_0_3_0_wrote_it(w: &FakeSupervisor) {
        let path = w.paths().events;
        let held = read_text(&path);
        let kept: String = held
            .lines()
            .filter(|line| !SINCE_0_3_0.iter().any(|kind| jv(line)["kind"] == *kind))
            .map(|line| format!("{line}\n"))
            .collect();
        assert!(
            held.lines()
                .any(|line| jv(line)["kind"] == "requires_leadhand_0_4"),
            "no mark to drop"
        );
        std::fs::write(&path, kept).unwrap();
    }

    #[test]
    fn test_a_conflict_recorded_by_0_3_0_with_nothing_dispatched_is_recorded_and_replayed() {
        // 0.3.0 recorded `conflict` and stopped before it dispatched the integrate: the log
        // holds no integration record (ruling 10)
        let mut w = shared();
        let run_tip = w.branch_tip(RUN);
        crash_next(&mut w, "before_integration_record");
        as_0_3_0_wrote_it(&w);
        assert_eq!(w.events("conflict").len(), 1);
        assert_empty!(w.events("integration_recorded"));
        assert_ne!(w.branch_tip(CARD1), run_tip);
        resume(&mut w);
        let integrate = drive_to(&mut w, "integrate", 1);
        assert_eq!(one(w.events("integration_recorded"))["id"], ID);
        assert_eq!(w.events("replay_written").len(), 1);
        assert_eq!(w.branch_tip(CARD1), run_tip);
        w.act(&integrate);
        w.run();
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
    }

    #[test]
    fn test_a_dead_integrators_report_found_in_recovery_gets_the_integrations_one_commit() {
        let mut w = shared();
        w.guarded();
        let run_tip = w.branch_tip(RUN);
        w.script(
            1,
            "integrate",
            [resolving(
                &[("src/shared.txt", "both\n")],
                &["- edited: src/shared.txt"],
            )],
        );
        let integrate = drive_to(&mut w, "integrate", 1);
        let worker = w.launch(&integrate);
        w.perform(&integrate, &worker); // the report written; the session died
        resume_guarded(&mut w);
        w.run();
        // the recovery, its worker accounted for, takes the handback's own way (ruling 2):
        // the integration's one commit of exactly the admitted paths, never a partial one
        let resolved = one(w.events("integration_resolved"));
        let tip = text(&resolved["commit"]).to_string();
        assert_eq!(resolved["dispatch_id"], INTEGRATE);
        assert_eq!(
            run_git(&w.repo, &["rev-parse", &format!("{tip}^")]),
            run_tip
        );
        assert_eq!(
            commit_paths(&w, &tip),
            ["src/card1/c1-a1-answer-1.txt", "src/shared.txt"]
        );
        let result = w
            .events("result_recorded")
            .into_iter()
            .find(|e| e["dispatch_id"] == INTEGRATE)
            .expect("the integrate's result");
        assert_json_eq!(
            pick(&result, &["source", "committed"]),
            tuple(vec!["report".into(), tip.as_str().into()])
        );
        assert!(result.get("partial_commit").is_none(), "{result}");
        assert_eq!(
            w.events("dispatch_requested")
                .iter()
                .filter(|e| e["dispatch_kind"] == "integrate")
                .count(),
            1
        );
        assert_empty!(w.events("violation"));
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
    }

    #[test]
    fn test_resolutions_that_cant_be_read_leave_the_integration_open_naming_the_error() {
        let mut w = shared();
        let run_tip = w.branch_tip(RUN);
        w.script(
            1,
            "integrate",
            [
                resolving(
                    &[("src/shared.txt", "both\n")],
                    &["- fixed: src/shared.txt"],
                ),
                resolving(&[], &["- edited: src/shared.txt"]),
            ],
        );
        let integrate = drive_to(&mut w, "integrate", 1);
        w.act(&integrate);
        // not a void (ruling 9): nothing staged or kept aside, the checkout as the worker left it
        assert_untouched(&w, &run_tip);
        assert_empty!(w.events("violation"));
        let o = open(&w);
        let error = text(&o["error"]).to_string();
        assert!(
            error.starts_with("## Resolutions, line ") && error.contains("- fixed: src/shared.txt"),
            "{error}"
        );
        assert_json_eq!(o["refused"], jv("[]"));
        assert!(o.get("tree").is_none_or(Json::is_null), "{o}");
        assert_eq!(ws_text(&w, "src/shared.txt"), "both\n");
        // the next attempt is told why, and its report settles what the first one left
        let again = drive_to(&mut w, "integrate", 1);
        assert_eq!(again["dispatch_id"], "c1-a3-integrate-1");
        assert_eq!(w.events("replay_written").len(), 1);
        let text_ = brief(&again["brief"]);
        assert!(text_.contains(&error), "{text_}");
        w.act(&again);
        let resolved = one(w.events("integration_resolved"));
        assert_eq!(resolved["dispatch_id"], "c1-a3-integrate-1");
        assert_eq!(
            run_git(
                &w.repo,
                &[
                    "show",
                    &format!("{}:src/shared.txt", text(&resolved["commit"]))
                ]
            ),
            "both"
        );
        w.run();
        assert_json_eq!(accepted_cards(&w), jv("[2, 1]"));
    }

    #[test]
    fn test_an_ended_run_keeps_its_copy_while_an_integration_waits_on_its_acknowledgment() {
        let mut w = shared();
        // The hook's record of a conflict Git reported by its exit status alone (`EXIT_ONLY`):
        // with the conflicted-file list emptied too, the tree acknowledged holds src/shared.txt
        // as the replay wrote it, Git's markers included, the hook's artifact.
        merge_hook(&mut w, r#"{"exit": 1, "conflicted": [], "messages": []}"#);
        w.script(1, "integrate", [resolving(&[], &[])]);
        w.run();
        let tree = text(&open(&w)["tree"]).to_string();
        let copy = Path::new(&run_git(&w.repo, &["rev-parse", "--absolute-git-dir"]))
            .join("leadhand")
            .join(run_id(&w));
        assert!(copy.is_dir(), "{}", copy.display());
        // the operator cancels the run: it is over, and any other cancelled run's copy is
        // removed with its report; this one's stays, as the candidate is computed in it
        w.cli(&os_args!["cancel", run_dir(&w)]).ok();
        resume(&mut w);
        let done = w.next();
        assert_json_eq!(
            pick(&done, &["action", "outcome", "qualifier"]),
            jv(r#"["done", "incomplete", "cancelled"]"#),
            "{done}"
        );
        assert_eq!(w.events("report_written").len(), 2);
        assert!(copy.is_dir(), "{}", copy.display());
        let status = w.cli(&os_args!["status", run_dir(&w)]).ok().stdout_text();
        let command = format!("--integration {ID} --tree {tree}");
        assert!(status.contains(&command), "{status}");
        // the acknowledgment commits nothing in a run that is over, and its wrap-up removes
        // the copy
        let out = acknowledge(&w, &tree).ok().stdout_text();
        assert!(
            out.contains(&format!("integration {ID} acknowledged")),
            "{out}"
        );
        assert_empty!(w.events("integration_resolved"));
        assert_eq!(w.events("report_written").len(), 3);
        assert!(!copy.exists(), "{} is still there", copy.display());
    }

    #[test]
    fn test_a_card_parked_with_its_integration_open_holds_the_workspace_while_a_third_waits() {
        let mut w = FakeSupervisor::with_options(&[card(1), card(2), card(3)], Options::default());
        w.session("supervisor-1");
        w.start();
        w.script(
            1,
            "implement",
            [Step {
                status: Some("QUESTION".into()),
                ..files(&SHARED_ONE)
            }],
        );
        w.script(2, "implement", [files(&SHARED_TWO)]);
        w.parks
            .insert(1, "product decision: storage format".to_string());
        // card 1 parks on its question and card 2 is reviewed; card 1 is unparked before card
        // 2's acceptance, so card 1 is integrated next, card 3 still pending
        let review = drive_to(&mut w, "review", 2);
        w.act(&review);
        w.parks.remove(&1).expect("card 1's park");
        unpark(&w, 1, NOTE);
        // its integrator settles part of the conflict and asks, and the supervisor parks the
        // card on the question, its integration open
        w.script(
            1,
            "integrate",
            [Step {
                status: Some("QUESTION".into()),
                ..resolving(&[("src/shared.txt", "card one, in part\n")], &[])
            }],
        );
        w.parks.insert(1, "which side".to_string());
        let integrate = drive_to(&mut w, "integrate", 1);
        assert_eq!(integrate["dispatch_id"], INTEGRATE);
        let run_tip = w.branch_tip(RUN);
        w.act(&integrate);
        w.run();
        // no other card takes the workspace: card 3 is never cut or started
        let ids = w.dispatch_ids();
        assert!(!ids.iter().any(|id| id.starts_with("c3-")), "{ids:?}");
        assert!(w.events("card_cut").iter().all(|e| e["card"] != 3));
        // the run ends blocked (decision needed) on card 1, naming the unpark
        let why = reasons(&w);
        assert!(
            why.contains("card 1 is parked (which side) while its integration c1-i1 is open"),
            "{why}"
        );
        assert!(why.contains(" unpark "), "{why}");
        // and the checkout is as the integrator left it
        assert_untouched(&w, &run_tip);
        assert_eq!(current_branch(&w.workspace()).as_deref(), Some(CARD1));
        assert_eq!(ws_text(&w, "src/shared.txt"), "card one, in part\n");
        assert!(w.workspace().join("src/card1/c1-a1-answer-1.txt").exists());
    }

    #[test]
    fn test_a_cancel_that_finds_a_dead_integrator_commits_nothing_and_its_integration_stays_open() {
        let mut w = two_conflicts();
        w.guarded();
        let run_tip = w.branch_tip(RUN);
        // the integrator settles one conflict in the files and dies with no report
        w.script(
            1,
            "integrate",
            [Step {
                crash: Some("before_commit".into()),
                ..resolving(&[("src/a.txt", "both a\n")], &[])
            }],
        );
        let integrate = drive_to(&mut w, "integrate", 1);
        w.act(&integrate);
        // the operator cancels the run, whose supervisor died with it: the relaunch finds the
        // worker dead and accounted for, records its result as interrupted, and the cancel ends
        // the run
        w.cli(&os_args!["cancel", run_dir(&w)]).ok();
        resume_guarded(&mut w);
        let done = w.next();
        assert_json_eq!(
            pick(&done, &["action", "outcome", "qualifier"]),
            jv(r#"["done", "incomplete", "cancelled"]"#),
            "{done}"
        );
        let result = w
            .events("result_recorded")
            .into_iter()
            .find(|e| e["dispatch_id"] == INTEGRATE)
            .expect("the integrate's result");
        assert_eq!(result["source"], "interrupted", "{result}");
        // nothing of the integration is committed partially (ruling 2): the branch at the run
        // tip, nothing staged, the integration open, the checkout as the worker left it
        assert!(
            result.get("partial_commit").is_none_or(Json::is_null),
            "{result}"
        );
        assert_untouched(&w, &run_tip);
        assert_eq!(current_branch(&w.workspace()).as_deref(), Some(CARD1));
        assert_eq!(ws_text(&w, "src/a.txt"), "both a\n");
        assert!(ws_text(&w, "src/b.txt").contains("<<<<<<<"));
    }

    /// `worker`'s Bash call in the census, its start and its end with `procs`, the processes it
    /// had then, as the guard records one.
    fn census_call(w: &FakeSupervisor, worker: &str, id: &str, procs: &[Json]) {
        let census = run_dir(w).join("guard").join("census.jsonl");
        std::fs::create_dir_all(census.parent().unwrap()).unwrap();
        let held = std::fs::read_to_string(&census).unwrap_or_default();
        let seq = held.lines().count() as i64;
        let line = |seq: i64, event: Json, procs: &[Json]| {
            let line = Json::object([
                ("seq", Json::from(seq)),
                ("at", Json::from(1.0)),
                ("launch", Json::from(common::supervisor::GUARDED_LAUNCH)),
                ("agent_id", Json::from(worker)),
                ("tool_use_id", Json::from(id)),
                ("tool", Json::from("Bash")),
                ("event", event),
                ("procs", Json::Arr(procs.to_vec())),
            ]);
            format!("{}\n", common::json::dumps(&line))
        };
        let started = jv(r#"{"kind": "start"}"#);
        let ended = jv(r#"{"kind": "ended", "outcome": {"kind": "succeeded"}}"#);
        let text = held + &line(seq + 1, started, &[]) + &line(seq + 2, ended, procs);
        std::fs::write(&census, text).unwrap();
    }

    #[test]
    fn test_acknowledging_an_integrations_tree_changes_nothing_while_a_writer_of_its_chain_lives() {
        let mut w = shared();
        merge_hook(&mut w, EXIT_ONLY);
        w.script(1, "integrate", [resolving(&[], &[])]);
        w.run();
        let tree = text(&open(&w)["tree"]).to_string();
        // a process the census records for the integrator is still alive
        let mut writer = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = i32::try_from(writer.id()).unwrap();
        let start = common::start_time(pid).unwrap();
        let worker = text(&worker_of(&w, INTEGRATE)).to_string();
        let process = Json::object([
            ("pid", Json::from(pid)),
            ("start", Json::from(start.as_str())),
            ("ppid", Json::from(1)),
            ("pgid", Json::from(pid)),
            ("sid", Json::from(pid)),
        ]);
        census_call(&w, &worker, "toolu_alive", &[process]);
        let events = || std::fs::read_to_string(&w.paths().events).unwrap();
        let before = events();
        let r = acknowledge(&w, &tree);
        writer.kill().unwrap();
        writer.wait().unwrap();
        assert_eq!(r.code, 1, "{r}");
        assert!(
            r.stderr_text().starts_with(&format!(
                "error: dispatch {INTEGRATE} may still have a writer: pid {pid} (started {start}) \
                 still alive; nothing was changed. Stop it, then acknowledge the integration again"
            )),
            "{r}"
        );
        assert_eq!(events(), before);
        // once it is gone, the acknowledgment is taken
        acknowledge(&w, &tree).ok();
        assert_eq!(w.events("acknowledged").len(), 1);
    }

    #[test]
    fn test_acknowledging_an_integrations_tree_is_refused_while_a_dispatch_of_its_chain_is_blocked()
    {
        // an unguarded run: recovery can't account for a dead worker (D19)
        let mut w = shared();
        merge_hook(&mut w, EXIT_ONLY);
        // the integrator asks, with every path classified: the integration waits; the answer's
        // worker dies
        w.script(
            1,
            "integrate",
            [Step {
                status: Some("QUESTION".into()),
                ..resolving(&[], &[])
            }],
        );
        w.script(
            1,
            "answer",
            [
                Step::default(),
                Step {
                    crash: Some("before_commit".into()),
                    ..resolving(&[], &[])
                },
            ],
        );
        w.rulings.insert(1, vec!["Go on.".to_string()]);
        let integrate = drive_to(&mut w, "integrate", 1);
        w.act(&integrate);
        let tree = text(&open(&w)["tree"]).to_string();
        let answer = drive_to(&mut w, "answer", 1);
        assert_eq!(answer["dispatch_id"], "c1-a2-answer-1");
        w.act(&answer);
        resume(&mut w);
        w.run();
        let out = w.events("outcome").pop().unwrap();
        assert_json_eq!(
            pick(&out, &["outcome", "qualifier"]),
            jv(r#"["blocked", "environment"]"#)
        );
        // the acknowledgment of the tree is refused, nothing recorded: the blocked dispatch is
        // acknowledged first
        let events = || std::fs::read_to_string(&w.paths().events).unwrap();
        let before = events();
        let r = acknowledge(&w, &tree);
        assert_eq!(r.code, 1, "{r}");
        let stderr = r.stderr_text();
        assert!(
            stderr.starts_with(&format!(
                "error: dispatch c1-a2-answer-1 of integration {ID} is blocked and not \
                 acknowledged; nothing was changed. Acknowledge it first: "
            )),
            "{r}"
        );
        assert!(stderr.contains(" --dispatch c1-a2-answer-1"), "{r}");
        assert_eq!(events(), before);
        assert_empty!(w.events("acknowledged"));
    }
}
