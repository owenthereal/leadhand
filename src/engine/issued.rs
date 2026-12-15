//! What the engine has issued and not yet seen answered (spec 1.5), for the guard: the
//! dispatches and resumes whose worker hasn't started, the line of each Codex dispatch still
//! open, and the reply file of each started dispatch with no result.
//!
//! Each entry is composed from the run's log by the code that prints the dispatch action
//! (`next::issued_action`), so that the guard compares a call with what `next` printed.

use std::path::PathBuf;

use super::cards::{Log, Run};
use super::next::guard::{ProbeState, probe_state};
use super::next::{Observations, RunState};
use crate::error::Result;
use crate::guard::{Issued, IssuedDispatch, IssuedResume};
use crate::launch::probe::read_basis;

/// What the engine has issued in `run` and not yet seen answered, as `next` prints it. Until
/// a guarded launch's verdict, that is its probe alone, once issued, with the command the
/// launch recorded (design C): no earlier launch's dispatch, resume, Codex line or reply file.
/// A record that isn't this launch's, or can't be read, gives no probe: the hook passes none,
/// and the `next` that judges the probe ends the run blocked, naming why. A guarded launch
/// whose run ended with no `guard_checked` of its own has nothing issued at all: no verdict
/// of its holds, so the hook passes no worker for an earlier launch's dispatch (A-I1).
pub fn read(run: &Run) -> Result<Issued> {
    let st = RunState::new(run, Log::read(&run.paths)?);
    match probe_state(&st.log.events) {
        ProbeState::Due { issued: false, .. } | ProbeState::Ended => {
            return Ok(Issued::default());
        }
        ProbeState::Due {
            launch,
            issued: true,
        } => {
            let basis = read_basis(&run.paths).ok().flatten();
            return Ok(Issued {
                probe: basis.filter(|b| b.launch == launch).map(|b| b.command),
                ..Issued::default()
            });
        }
        ProbeState::None | ProbeState::Passed => {}
    }
    // Of what the engine shell observes, the entries rest on the path that names the CLI
    // alone: a Codex dispatch's line starts with it.
    let obs = Observations {
        cli: crate::testing::self_path(),
        ..Observations::default()
    };
    of(&st, &obs)
}

/// What `st` has issued and not yet seen answered, with `obs` as `next` observed it: for each
/// dispatch with no result, its action's agent type, model, effort and message until its
/// worker starts (its worker and message, for a resume), its reply file once it has, and a
/// Codex dispatch's line (its message) until its result.
fn of(st: &RunState, obs: &Observations) -> Result<Issued> {
    let mut issued = Issued::default();
    for d in st.log.dispatches().filter(|d| d.result.is_none()) {
        let action = super::next::issued_action(st, obs, &d)?;
        let message = action.message.encode_utf8()?.to_string();
        if d.vendor() == "codex" {
            issued.codex_lines.push(message.clone());
        }
        if d.started.is_some() {
            issued
                .reply_files
                .push(PathBuf::from(action.reply_file.to_os()?));
        } else if let Some(resume) = &action.resume {
            issued.resumes.push(IssuedResume {
                worker: resume.worker_id.encode_utf8()?.to_string(),
                message,
            });
        } else {
            issued.dispatches.push(IssuedDispatch {
                agent_type: action.agent,
                model: action.agent_model,
                effort: action.agent_effort,
                message,
            });
        }
    }
    Ok(issued)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::next::tests::{CUT, SONNET, log, obs, requested, result, started, world};
    use crate::engine::next::{Decision, decide};
    use crate::engine::protocol::{Action, parse_time};

    const ID: &str = "c1-a1-implement-1";
    const CODEX: (&str, &str, &str) = ("codex", "gpt-5", "high");

    /// The dispatch action `next` prints for the run `lines` make.
    fn printed(w: &crate::engine::next::tests::World, lines: &[(&str, &str)]) -> Action {
        let st = RunState::new(&w.run, log(lines));
        let Decision::Act(action) = decide(&st, &obs(&["claude", "codex"])) else {
            panic!("no action");
        };
        action
    }

    fn issued(w: &crate::engine::next::tests::World, lines: &[(&str, &str)]) -> Issued {
        of(
            &RunState::new(&w.run, log(lines)),
            &obs(&["claude", "codex"]),
        )
        .unwrap()
    }

    fn path(text: &crate::wire::PyStr) -> PathBuf {
        PathBuf::from(text.to_os().unwrap())
    }

    #[test]
    fn a_dispatch_next_printed_is_listed_as_its_action_says_until_its_worker_starts() {
        let w = world("");
        let req = requested(ID, "implement", 1, SONNET);
        let lines = [CUT, ("dispatch_requested", req.as_str())];
        let Action::Dispatch(a) = printed(&w, &lines) else {
            panic!("not a dispatch");
        };
        assert_eq!(
            issued(&w, &lines),
            Issued {
                dispatches: vec![IssuedDispatch {
                    agent_type: a.agent.clone(),
                    model: a.agent_model.clone(),
                    effort: a.agent_effort.clone(),
                    message: a.message.lossy().into_owned(),
                }],
                ..Issued::default()
            }
        );
        assert_eq!(a.agent, "leadhand:implementer");
        assert_eq!(a.agent_model.as_deref(), Some("sonnet"));
        assert_eq!(a.agent_effort.as_deref(), Some("medium"));
    }

    #[test]
    fn a_started_dispatchs_reply_file_is_listed_until_its_result() {
        let w = world("");
        let req = requested(ID, "implement", 1, SONNET);
        let start = started(ID, "agent0001");
        let done = result(ID, "implement", "READY", "");
        let lines = [
            CUT,
            ("dispatch_requested", req.as_str()),
            ("worker_started", start.as_str()),
        ];
        let st = RunState::new(&w.run, log(&lines));
        let mut o = obs(&["claude"]);
        o.now = parse_time("2026-11-14T00:59:59Z").unwrap();
        let Decision::Act(Action::Wait(wait)) = decide(&st, &o) else {
            panic!("no wait");
        };
        assert_eq!(
            issued(&w, &lines),
            Issued {
                reply_files: vec![path(&wait.reply_file)],
                ..Issued::default()
            }
        );
        let mut answered = lines.to_vec();
        answered.push(("result_recorded", done.as_str()));
        assert_eq!(issued(&w, &answered), Issued::default());
    }

    #[test]
    fn an_open_codex_dispatchs_line_is_listed_until_its_result() {
        let w = world("");
        let req = requested(ID, "implement", 1, CODEX);
        let start = started(ID, "agent0001");
        let done = result(ID, "implement", "READY", "");
        let mut lines = vec![CUT, ("dispatch_requested", req.as_str())];
        let Action::Dispatch(a) = printed(&w, &lines) else {
            panic!("not a dispatch");
        };
        assert_eq!(a.agent, "leadhand:codex");
        let line = a.message.lossy().into_owned();
        assert!(line.starts_with("/bin/leadhand dispatch --run "), "{line}");
        assert_eq!(
            issued(&w, &lines),
            Issued {
                dispatches: vec![IssuedDispatch {
                    agent_type: "leadhand:codex".into(),
                    model: None,
                    effort: None,
                    message: line.clone(),
                }],
                codex_lines: vec![line.clone()],
                ..Issued::default()
            }
        );
        lines.push(("worker_started", start.as_str()));
        assert_eq!(
            issued(&w, &lines),
            Issued {
                codex_lines: vec![line],
                reply_files: vec![path(&a.reply_file)],
                ..Issued::default()
            }
        );
        lines.push(("result_recorded", done.as_str()));
        assert_eq!(issued(&w, &lines), Issued::default());
    }

    #[test]
    fn a_resume_the_engine_issued_is_listed_as_a_resume() {
        let w = world("");
        let req = requested(ID, "implement", 1, SONNET)
            .replace(r#""resume_worker":null"#, r#""resume_worker":"agent0001""#);
        let lines = [CUT, ("dispatch_requested", req.as_str())];
        let Action::Dispatch(a) = printed(&w, &lines) else {
            panic!("not a dispatch");
        };
        let worker = a.resume.as_ref().expect("a resume").worker_id.lossy();
        assert_eq!(worker, "agent0001");
        assert_eq!(
            issued(&w, &lines),
            Issued {
                resumes: vec![IssuedResume {
                    worker: worker.into_owned(),
                    message: a.message.lossy().into_owned(),
                }],
                ..Issued::default()
            }
        );
    }

    /// Until a guarded launch's verdict, `read` lists its probe alone, once issued, with the
    /// command the launch recorded, and nothing an earlier launch issued. A record that isn't
    /// this launch's, or can't be read, gives no probe at all: the hook passes none, and the
    /// `next` that judges it ends the run blocked, naming why.
    #[test]
    fn until_a_guarded_launchs_verdict_read_lists_its_probe_alone_as_the_launch_recorded_it() {
        const L1: &str = "11111111111111111111111111111111";
        const L2: &str = "22222222222222222222222222222222";
        let w = world("");
        let paths = &w.run.paths;
        std::fs::create_dir_all(paths.guard_probe_basis.parent().unwrap()).unwrap();
        let on = |nonce: &str| format!(r#""launch":"{nonce}","guard":"on","passed":[]"#);
        let of_launch = |nonce: &str| format!(r#""launch":"{nonce}""#);
        let checked = |nonce: &str| format!(r#""launch":"{nonce}","targets":[]"#);
        let req = requested(ID, "implement", 1, SONNET);
        let (on1, on2) = (on(L1), on(L2));
        let (l1, l2) = (of_launch(L1), of_launch(L2));
        let (checked1, checked2) = (checked(L1), checked(L2));
        let mut lines = vec![
            ("launched", on1.as_str()),
            ("probe_issued", l1.as_str()),
            ("guard_checked", checked1.as_str()),
            CUT,
            ("dispatch_requested", req.as_str()),
            ("launched", on2.as_str()),
        ];
        let read_with = |lines: &[(&str, &str)], basis: Option<&str>| {
            let text: String = lines
                .iter()
                .enumerate()
                .map(|(i, (kind, fields))| {
                    format!(
                        "{{\"seq\":{},\"ts\":\"2026-11-14T00:00:00.000Z\",\"kind\":\"{kind}\",{fields}}}\n",
                        i + 1
                    )
                })
                .collect();
            std::fs::write(&paths.events, text).unwrap();
            match basis {
                Some(b) => std::fs::write(&paths.guard_probe_basis, b).unwrap(),
                None => {
                    let _ = std::fs::remove_file(&paths.guard_probe_basis);
                }
            }
            read(&w.run).unwrap()
        };
        let basis = |nonce: &str| {
            format!(
                r#"{{"launch":"{nonce}","command":"probe {nonce}","root":null,"targets":[],"covered":[],"absent":[]}}"#
            )
        };
        let probe = |command: &str| Issued {
            probe: Some(command.to_string()),
            ..Issued::default()
        };
        // Due, not issued: nothing, the earlier launch's dispatch neither.
        let (b1, b2) = (basis(L1), basis(L2));
        assert_eq!(read_with(&lines, Some(&b2)), Issued::default());
        // Issued: the probe alone, as the launch recorded it.
        lines.push(("probe_issued", l2.as_str()));
        assert_eq!(read_with(&lines, Some(&b2)), probe(&format!("probe {L2}")));
        // Another launch's record, none, or one that can't be read: no probe.
        for unusable in [Some(b1.as_str()), None, Some("not json"), Some("{}")] {
            assert_eq!(
                read_with(&lines, unusable),
                Issued::default(),
                "{unusable:?}"
            );
        }
        // Judged: what the engine issued, as before.
        lines.push(("guard_checked", checked2.as_str()));
        assert_eq!(read_with(&lines, Some(&b2)).dispatches.len(), 1);
    }

    /// A-I1: a guarded launch whose run ended with no `guard_checked` of its own (its verdict
    /// failed, ending the run blocked) has no verdict that holds, so `read` lists nothing: not
    /// the dispatch an earlier launch issued and never saw answered. The hook passes no worker
    /// in a session whose guard failed its proof, whatever its supervisor does after `done`.
    /// With the launch's own `guard_checked` in the outcome's place, the dispatch is listed.
    #[test]
    fn a_guarded_launch_whose_run_ended_without_its_own_verdict_has_nothing_issued() {
        const L1: &str = "11111111111111111111111111111111";
        const L2: &str = "22222222222222222222222222222222";
        let w = world("");
        let on = |nonce: &str| format!(r#""launch":"{nonce}","guard":"on","passed":[]"#);
        let of_launch = |nonce: &str| format!(r#""launch":"{nonce}""#);
        let checked = |nonce: &str| format!(r#""launch":"{nonce}","targets":[]"#);
        let req = requested(ID, "implement", 1, SONNET);
        let (on1, on2) = (on(L1), on(L2));
        let (l1, l2) = (of_launch(L1), of_launch(L2));
        let (checked1, checked2) = (checked(L1), checked(L2));
        let lines = |verdict: (&'static str, &str)| {
            let lines = [
                ("launched", on1.as_str()),
                ("probe_issued", l1.as_str()),
                ("guard_checked", checked1.as_str()),
                CUT,
                ("dispatch_requested", req.as_str()),
                ("launched", on2.as_str()),
                ("probe_issued", l2.as_str()),
                verdict,
            ];
            lines
                .iter()
                .enumerate()
                .map(|(i, (kind, fields))| {
                    format!(
                        "{{\"seq\":{},\"ts\":\"2026-11-14T00:00:00.000Z\",\"kind\":\"{kind}\",{fields}}}\n",
                        i + 1
                    )
                })
                .collect::<String>()
        };
        std::fs::write(
            &w.run.paths.events,
            lines(("outcome", r#""outcome":"blocked""#)),
        )
        .unwrap();
        assert_eq!(read(&w.run).unwrap(), Issued::default());
        std::fs::write(&w.run.paths.events, lines(("guard_checked", &checked2))).unwrap();
        assert_eq!(read(&w.run).unwrap().dispatches.len(), 1);
    }
}
