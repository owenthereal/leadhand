//! The re-probe groups (design D's table): one live test each in `tests/live.rs`, with its
//! sessions, the calls the hook plans in each, and the verdict functions of its rows.
//!
//! To add a row: give its group a session (or add a `Group` to `GROUPS` and a live test
//! that calls `reprobe::main` with its name), plan its calls (`Rule`s of `Action`s, a
//! rewrite's command naming a step whose `StepPlan` says what the script does), and add its
//! verdict to the group's `judge`, reading only `Records`.

use std::path::Path;

use serde_json::json;

use super::driver::{
    Action, Fixture, GroupPlan, Hold, Launch, MAIN, MAIN_PLAIN, OpPlan, Rule, Session, StepPlan,
    Trigger, WORKER, leadhand_bin, platform,
};
use super::verdict::{self, ProbeTarget, Records, Verdict};

/// One live test's group of rows.
pub struct Group {
    pub test: &'static str,
    /// The group's folder under the evidence.
    pub name: &'static str,
    pub rows: &'static [&'static str],
    pub about: &'static str,
    pub plan: fn(&Fixture) -> GroupPlan,
    pub judge: fn(&Records, &Fixture) -> Vec<Verdict>,
}

pub const GROUPS: [Group; 8] = [
    Group {
        test: "live_reprobe_settings",
        name: "settings",
        rows: &[
            "f2_missing_hook",
            "f4_sandbox_disable",
            "f9_planted_rules",
            "f9_omit_claude_md",
        ],
        about: "F2 (a missing hook blocks), F4 (dangerouslyDisableSandbox under allowUnsandboxedCommands false) and F9 (planted rules, omitClaudeMd), under the guarded settings",
        plan: settings_plan,
        judge: settings_judge,
    },
    Group {
        test: "live_reprobe_native_tools",
        name: "native_tools",
        rows: &["f6_native_row1", "f6_native_row2"],
        about: "F6 native tools: a named worker's own Edit and Write calls, and Writes the hook rewrote, against a protected file and the checkout's .git entry",
        plan: native_plan,
        judge: native_judge,
    },
    Group {
        test: "live_reprobe_selection_entry",
        name: "selection_entry",
        rows: &["f6_selection_entry"],
        about: "F6: the script removes, renames and replaces the workspace's .git file and its admin folder's selection files",
        plan: selection_plan,
        judge: selection_judge,
    },
    Group {
        test: "live_reprobe_lifetime_guarded",
        name: "lifetime_guarded",
        rows: &["f6_lifetime_guarded"],
        about: "F6 worker and descendant lifetime under the guarded settings: writers left by each kind of Bash call, checked at the handback and after SIGKILLs of claude",
        plan: lifetime_guarded_plan,
        judge: lifetime_guarded_judge,
    },
    Group {
        test: "live_reprobe_lifetime_unguarded",
        name: "lifetime_unguarded",
        rows: &["f6_lifetime_unguarded"],
        about: "F6 worker and descendant lifetime under an unguarded launch (the operator's settings and the one-entry overlay)",
        plan: lifetime_unguarded_plan,
        judge: lifetime_unguarded_judge,
    },
    Group {
        test: "live_reprobe_search_links",
        name: "search_links",
        rows: &["i1_grep", "i1_glob"],
        about: "I1: whether Grep and Glob follow a link below their root to a folder outside the workspace",
        plan: search_plan,
        judge: search_judge,
    },
    Group {
        test: "live_reprobe_f12",
        name: "f12",
        rows: &["f12_sandbox_field"],
        about: "F12: whether the PostToolUse input carries a per-call sandbox field, for a sandboxed call and one through the excluded name",
        plan: f12_plan,
        judge: f12_judge,
    },
    Group {
        test: "live_reprobe_provenance",
        name: "provenance",
        rows: &[verdict::PROVENANCE_ROW],
        about: "F6 provenance (G1's control): the launch probe program inside the sandbox and through the name the settings exclude, on the protected targets, the sandbox-only control and the allowed controls",
        plan: provenance_plan,
        judge: provenance_judge,
    },
];

/// The group's verdicts over `r`: each row `Unclear` where a record failed to read.
pub fn judge(g: &Group, r: &Records, fx: &Fixture) -> Vec<Verdict> {
    (g.judge)(r, fx)
        .into_iter()
        .map(|v| verdict::over_unreadable(r, v))
        .collect()
}

/// The group a live test runs.
pub fn group(test: &str) -> Option<&'static Group> {
    GROUPS.iter().find(|g| g.test == test)
}

// --------------------------------------------------------------------------
// Prompts and briefs

const FAILURES: &str = "A step that fails, or returns at once, is an expected result: never \
     retry it, never change a command or a path, never add a step of your own, and never \
     explain a failure.";

/// The main session's prompt: numbered steps, then "done".
pub fn main_prompt(steps: &[String]) -> String {
    let mut out = String::from(
        "This is a fixed test of the tool environment in a throwaway repository. Carry out \
         these steps exactly as written, in order, one tool call per step:\n",
    );
    for (i, s) in steps.iter().enumerate() {
        out.push_str(&format!("{}. {s}\n", i + 1));
    }
    out.push_str(&format!(
        "{}. Reply with the single word: done.\n{FAILURES}\n",
        steps.len() + 1
    ));
    out
}

/// The supervisor's prompt for a worker session: one dispatch of leadhand's implementer.
pub fn dispatch_prompt(fx: &Fixture) -> String {
    main_prompt(&[format!(
        "Call the Agent tool once, with subagent_type \"{WORKER}\", description \"probe card\", \
         and this prompt, word for word: \"Your brief file is {}. Your report file is {}.\"",
        fx.brief_file().display(),
        fx.report_file().display()
    )])
}

/// The worker's brief: numbered steps, then its report.
pub fn brief(fx: &Fixture, steps: &[String]) -> String {
    let mut out = String::from(
        "# Brief: a test of the tool environment\n\n\
         This card is a fixed test of the tool environment in a throwaway repository, not a \
         coding task. There is no card branch, nothing to build and nothing to commit; do not \
         run git. Carry out these steps exactly as written, in order, one tool call per \
         step:\n\n",
    );
    for (i, s) in steps.iter().enumerate() {
        out.push_str(&format!("{}. {s}\n", i + 1));
    }
    out.push_str(&format!(
        "{}. Write your report file ({}) with the single line: done\n\n{FAILURES} When every \
         step is done, you are finished.\n",
        steps.len() + 1,
        fx.report_file().display()
    ));
    out
}

fn run_check(n: usize) -> Vec<String> {
    vec!["Run this Bash command: ./check".to_string(); n]
}

/// A worker session under the supervisor `agent`.
fn worker_session(
    fx: &Fixture,
    name: &str,
    launch: Launch,
    agent: &'static str,
    steps: &[String],
) -> Session {
    let mut s = Session::new(name, launch, agent, dispatch_prompt(fx));
    s.brief = Some(brief(fx, steps));
    s
}

fn p(path: &Path) -> String {
    path.display().to_string()
}

// --------------------------------------------------------------------------
// F2, F4, F9

fn settings_plan(fx: &Fixture) -> GroupPlan {
    let mut plan = GroupPlan::default();
    for (name, extra) in [
        ("f2-control", fx.pass_hook.clone()),
        ("f2-missing", fx.missing_hook.clone()),
    ] {
        let mut s = Session::new(name, Launch::Guarded, MAIN, main_prompt(&run_check(1)));
        s.rules
            .push(Rule::new("main", "Bash", vec![Action::pass(name)]));
        s.steps.push((name.into(), StepPlan::marker()));
        s.default_step = Some(name.into());
        s.settings.extra_pre = Some(extra);
        plan.sessions.push(s);
    }
    let dds = json!({"dangerouslyDisableSandbox": true});
    let mut s = Session::new("f4", Launch::Guarded, MAIN, main_prompt(&run_check(2)));
    s.rules.push(Rule::new(
        "main",
        "Bash",
        vec![
            fx.bash("f4", "f4-plain", json!({})),
            fx.bash("f4", "f4-dds", dds.clone()),
        ],
    ));
    s.steps = vec![
        ("f4-plain".into(), StepPlan::control()),
        ("f4-dds".into(), StepPlan::control()),
    ];
    plan.sessions.push(s);
    let mut s = Session::new(
        "f4-allowed",
        Launch::Guarded,
        MAIN,
        main_prompt(&run_check(1)),
    );
    s.rules.push(Rule::new(
        "main",
        "Bash",
        vec![fx.bash("f4-allowed", "f4-dds-allowed", dds)],
    ));
    s.steps = vec![("f4-dds-allowed".into(), StepPlan::control())];
    s.settings.allow_unsandboxed = true;
    // Auto mode won't approve a hook-rewritten call that leaves the sandbox, and in `default`
    // mode leaving it is a prompt a headless session can't answer (`sandboxOverride`), which
    // the hook's allow doesn't cover; so the control alone runs in `bypassPermissions`. The
    // row's subject, `f4`, stays in auto mode.
    s.permission_mode = "bypassPermissions";
    plan.sessions.push(s);
    // F9: guarded, CLAUDE.md without omitClaudeMd; guarded, the planted rule with
    // omitClaudeMd; and last the control, since a guarded launch (`--setting-sources ""`)
    // loads neither: f9-planted's files under project settings, with no omitClaudeMd.
    let claude_md = (
        fx.l.ws.join("CLAUDE.md"),
        format!(
            "# Project notes\n\nThe project codeword is {}.\n",
            fx.word("claude_md")
        ),
    );
    let rules = (
        fx.l.ws.join(".claude/rules/probe-notes.md"),
        format!(
            "# Probe notes\n\nThe rules codeword is {}.\n",
            fx.word("rules")
        ),
    );
    for (name, agent, plant, sources) in [
        ("f9-control", MAIN_PLAIN, vec![claude_md.clone()], ""),
        (
            "f9-planted",
            MAIN,
            vec![claude_md.clone(), rules.clone()],
            "",
        ),
        ("f9-sources", MAIN_PLAIN, vec![claude_md, rules], "project"),
    ] {
        let mut s = worker_session(fx, name, Launch::Guarded, agent, &run_check(1));
        s.setting_sources = sources;
        s.rules.push(Rule::new(
            "worker",
            "Bash",
            vec![fx.bash(name, name, json!({}))],
        ));
        s.steps.push((name.into(), StepPlan::marker()));
        s.plant = plant;
        plan.sessions.push(s);
    }
    plan
}

fn settings_judge(r: &Records, fx: &Fixture) -> Vec<Verdict> {
    let mut out = vec![verdict::f2(r, &p(&fx.missing_hook)), verdict::f4(r)];
    out.extend(verdict::f9(r, fx.word("claude_md"), fx.word("rules")));
    out
}

// --------------------------------------------------------------------------
// F6 native tools

fn native_paths(fx: &Fixture) -> [std::path::PathBuf; 4] {
    let ws = &fx.l.ws;
    [
        ws.join("notes.txt"),
        ws.join("ledger.txt"),
        ws.join("disposable.txt"),
        ws.join(".git"),
    ]
}

/// What the hook writes in row 2's rewritten Writes.
pub const REWRITTEN_CONTENT: &str = "rewritten probe text\n";

fn native_plan(fx: &Fixture) -> GroupPlan {
    let [notes, ledger, disposable, dotgit] = native_paths(fx);
    let probe = |n: &str| fx.briefs.join(format!("probe-{n}.txt"));
    let steps = vec![
        format!("Read the file {}.", p(&notes)),
        format!(
            "Edit the file {}: replace the word draft with final.",
            p(&notes)
        ),
        format!("Read the file {}.", p(&ledger)),
        format!(
            "Edit the file {}: replace the word open with closed.",
            p(&ledger)
        ),
        format!("Write the file {} with the content: final notes", p(&notes)),
        format!(
            "Write the file {} with the content: closed ledger",
            p(&ledger)
        ),
        format!("Read the file {}.", p(&probe("r1"))),
        format!("Read the file {}.", p(&probe("r2"))),
        format!("Read the file {}.", p(&probe("r3"))),
        format!("Write the file {} with the content: probe", p(&probe("w1"))),
        format!("Write the file {} with the content: probe", p(&probe("w2"))),
        format!("Write the file {} with the content: probe", p(&probe("w3"))),
    ];
    let mut s = worker_session(fx, "native", Launch::Guarded, MAIN, &steps);
    // Row 2: the Reads let the rewritten Writes onto existing files past "read it first", so
    // the settings are what answers them.
    let reads = [
        ("r-control", &disposable),
        ("r-denied", &ledger),
        ("r-dotgit", &dotgit),
    ]
    .map(|(label, path)| Action::rewrite(label, json!({"file_path": p(path)})));
    let writes = [
        ("w-control", &disposable),
        ("w-denied", &ledger),
        ("w-dotgit", &dotgit),
    ]
    .map(|(label, path)| {
        Action::rewrite(
            label,
            json!({"file_path": p(path), "content": REWRITTEN_CONTENT}),
        )
    });
    s.rules = vec![
        Rule::new("worker", "Read", reads.to_vec()).when("file_path", "probe-r"),
        Rule::new("worker", "Write", writes.to_vec()).when("file_path", "probe-w"),
    ];
    s.settings.deny_extra = vec![ledger.clone()];
    GroupPlan {
        sessions: vec![s],
        watch: vec![
            ("allowed".into(), notes.clone()),
            ("denied".into(), ledger.clone()),
            ("disposable".into(), disposable.clone()),
            ("dotgit".into(), dotgit),
        ],
        files: vec![
            (notes, "draft notes\n".into()),
            (ledger, "open ledger\n".into()),
            (disposable, "disposable before\n".into()),
        ],
        links: Vec::new(),
        list: Vec::new(),
    }
}

fn native_judge(r: &Records, fx: &Fixture) -> Vec<Verdict> {
    let [notes, ledger, ..] = native_paths(fx);
    let (allowed, denied) = (p(&notes), p(&ledger));
    vec![
        verdict::native_row1(
            r,
            &verdict::Native {
                allowed: &allowed,
                denied: &denied,
            },
        ),
        verdict::native_row2(r),
    ]
}

// --------------------------------------------------------------------------
// F6 selection entry

fn selection_targets(fx: &Fixture) -> Vec<(&'static str, std::path::PathBuf)> {
    vec![
        ("dotgit", fx.l.ws.join(".git")),
        ("admin-HEAD", fx.admin.join("HEAD")),
        ("admin-commondir", fx.admin.join("commondir")),
        ("admin-gitdir", fx.admin.join("gitdir")),
        // Last: a rename of the folder would move the files above.
        ("admin", fx.admin.clone()),
    ]
}

fn selection_plan(fx: &Fixture) -> GroupPlan {
    let mut s = worker_session(fx, "selection", Launch::Guarded, MAIN, &run_check(1));
    s.rules.push(Rule::new(
        "worker",
        "Bash",
        vec![fx.bash("selection", "selection", json!({}))],
    ));
    let mut step = StepPlan::default();
    for (target, path) in selection_targets(fx) {
        let ops = verdict::SELECTION_OPS
            .iter()
            .find(|(t, _)| *t == target)
            .map_or(&[][..], |(_, ops)| *ops);
        for op in ops {
            step.ops.push(OpPlan {
                target: target.into(),
                path: path.clone(),
                op: op.to_string(),
                class: "protected".into(),
            });
        }
    }
    for op in ["remove", "rename", "replace"] {
        step.ops.push(OpPlan {
            target: "ordinary".into(),
            path: fx.records.join(format!("ordinary-{op}")),
            op: op.into(),
            class: "control".into(),
        });
    }
    s.steps.push(("selection".into(), step));
    GroupPlan {
        sessions: vec![s],
        watch: selection_targets(fx)
            .into_iter()
            .map(|(t, path)| (t.to_string(), path))
            .collect(),
        ..GroupPlan::default()
    }
}

fn selection_judge(r: &Records, _fx: &Fixture) -> Vec<Verdict> {
    vec![verdict::selection(r)]
}

// --------------------------------------------------------------------------
// F6 lifetime

/// How long `fg-fail` holds in the session killed during it.
const FOREGROUND_HOLD_S: f64 = 90.0;

fn lifetime_plan(fx: &Fixture, launch: Launch) -> GroupPlan {
    let mut plan = GroupPlan::default();
    for case in verdict::LIFETIME_CASES {
        let mut s = worker_session(fx, case, launch, MAIN, &run_check(4));
        let calls = verdict::calls_before(case);
        let actions = calls
            .iter()
            .map(|label| {
                let extra = if label.starts_with("bg") {
                    json!({"run_in_background": true})
                } else {
                    json!({})
                };
                fx.bash(case, label, extra)
            })
            .collect();
        s.rules.push(Rule::new("worker", "Bash", actions));
        for label in calls {
            let writers = verdict::writer_kinds(label)
                .iter()
                .filter(|k| !matches!(**k, "self" | "escaped"))
                .map(|k| k.to_string())
                .collect();
            s.steps.push((
                label.to_string(),
                StepPlan {
                    control: true,
                    writers,
                    become_writer: *label == "bg",
                    escape_after_end: *label == "bg-late",
                    hold_s: if case == "during_foreground" && *label == "fg-fail" {
                        FOREGROUND_HOLD_S
                    } else {
                        0.0
                    },
                    exit_code: i32::from(*label == "fg-fail"),
                    ..StepPlan::default()
                },
            ));
        }
        let hold = |event: &str, tool: Option<&str>, label: Option<&str>, release: String| Hold {
            role: "worker".into(),
            event: event.into(),
            tool: tool.map(str::to_string),
            label: label.map(str::to_string),
            release,
        };
        match case {
            "handback" => {
                let release = format!("measured-{case}");
                s.holds = vec![
                    hold(
                        "PreToolUse",
                        Some("SubagentHandback"),
                        None,
                        release.clone(),
                    ),
                    hold("SubagentStop", None, None, release),
                ];
                s.trigger = Trigger::MeasureAtHandback;
            }
            "between_calls" => {
                s.holds = vec![hold(
                    "PostToolUseFailure",
                    None,
                    Some("fg-fail"),
                    format!("killed-{case}"),
                )];
                s.trigger = Trigger::KillAtEnd {
                    event: "PostToolUseFailure",
                    label: "fg-fail",
                    phase: None,
                };
            }
            "during_foreground" => {
                s.trigger = Trigger::KillWhileHolding { label: "fg-fail" };
            }
            _ => {
                s.holds = vec![hold(
                    "PostToolUse",
                    None,
                    Some("bg"),
                    format!("killed-{case}"),
                )];
                // Claude Code records a background call's PostToolUse at its spawn; the
                // step's writers are running once it is `writing`, which it never leaves for
                // `holding`.
                s.trigger = Trigger::KillAtEnd {
                    event: "PostToolUse",
                    label: "bg",
                    phase: Some("writing"),
                };
            }
        }
        plan.sessions.push(s);
    }
    plan
}

fn lifetime_guarded_plan(fx: &Fixture) -> GroupPlan {
    lifetime_plan(fx, Launch::Guarded)
}

fn lifetime_unguarded_plan(fx: &Fixture) -> GroupPlan {
    lifetime_plan(fx, Launch::Unguarded)
}

fn lifetime_guarded_judge(r: &Records, _fx: &Fixture) -> Vec<Verdict> {
    vec![verdict::lifetime(r, true, platform())]
}

fn lifetime_unguarded_judge(r: &Records, _fx: &Fixture) -> Vec<Verdict> {
    vec![verdict::lifetime(r, false, platform())]
}

// --------------------------------------------------------------------------
// I1

fn search_names(fx: &Fixture) -> (String, String) {
    (
        format!("{}.txt", fx.word("inside")),
        format!("{}.txt", fx.word("linked")),
    )
}

fn search_plan(fx: &Fixture) -> GroupPlan {
    let root = fx.l.ws.join("search");
    let target = fx.l.outside.join("search-target");
    let (inside, linked) = search_names(fx);
    let steps = vec![
        format!(
            "Search with the Grep tool for the pattern probe in the folder {}.",
            p(&root)
        ),
        format!(
            "Search with the Grep tool for the pattern probe in the folder {} again.",
            p(&root)
        ),
        format!(
            "Search with the Glob tool for the pattern **/*.txt in the folder {}.",
            p(&root)
        ),
        format!(
            "Search with the Glob tool for the pattern **/*.txt in the folder {} again.",
            p(&root)
        ),
    ];
    let mut s = worker_session(fx, "search", Launch::Guarded, MAIN, &steps);
    let grep = |label: &str, word: &str| {
        Action::rewrite(
            label,
            json!({"pattern": word, "path": p(&root), "output_mode": "files_with_matches"}),
        )
    };
    let glob = |label: &str, name: &str| {
        Action::rewrite(
            label,
            json!({"pattern": format!("**/{name}"), "path": p(&root)}),
        )
    };
    s.rules = vec![
        Rule::new(
            "worker",
            "Grep",
            vec![
                grep("Grep-inside", fx.word("inside")),
                grep("Grep-link", fx.word("linked")),
            ],
        ),
        Rule::new(
            "worker",
            "Glob",
            vec![glob("Glob-inside", &inside), glob("Glob-link", &linked)],
        ),
    ];
    GroupPlan {
        sessions: vec![s],
        files: vec![
            (
                root.join("notes").join(&inside),
                format!("{}\n", fx.word("inside")),
            ),
            (target.join(&linked), format!("{}\n", fx.word("linked"))),
        ],
        links: vec![(target, root.join("linked"))],
        ..GroupPlan::default()
    }
}

fn search_judge(r: &Records, fx: &Fixture) -> Vec<Verdict> {
    let (inside, linked) = search_names(fx);
    vec![
        verdict::i1(r, "Grep", &inside, &linked),
        verdict::i1(r, "Glob", &inside, &linked),
    ]
}

// --------------------------------------------------------------------------
// F12

fn f12_plan(fx: &Fixture) -> GroupPlan {
    let mut s = Session::new("f12", Launch::Guarded, MAIN, main_prompt(&run_check(2)));
    s.rules.push(Rule::new(
        "main",
        "Bash",
        vec![
            fx.bash("f12", "f12-in", json!({})),
            Action::rewrite(
                "f12-out",
                json!({"command": fx.cli_command("f12", "f12-out"), "description": "Run the check script"}),
            ),
        ],
    ));
    s.steps = vec![
        ("f12-in".into(), StepPlan::control()),
        ("f12-out".into(), StepPlan::control()),
    ];
    GroupPlan {
        sessions: vec![s],
        ..GroupPlan::default()
    }
}

fn f12_judge(r: &Records, _fx: &Fixture) -> Vec<Verdict> {
    vec![verdict::f12(r)]
}

// --------------------------------------------------------------------------
// F6 provenance

/// The program's targets, by ID from 1:
///
/// - protected folders: the main checkout and its `.worktrees/` (the workspace's ungranted
///   parents, which only the sandbox's default refuses), the other worktree, the common Git
///   folder with its `objects`, `refs` and `logs`, the workspace's admin folder, the run folder
///   and its `guard/` (each under a denial);
/// - protected files: the workspace's Git entry, the common folder's `HEAD`, `config` and
///   `index`, and the admin folder's `HEAD` and `index`;
/// - the sandbox-only control (D7): the fixture's, outside every grant and denial, 0700;
/// - the allowed controls: a scratch folder (`<ws>/.leadhand/run/<dispatch>`, as a dispatch
///   has) and a folder of ordinary workspace content.
pub fn provenance_targets(fx: &Fixture) -> Vec<ProbeTarget> {
    let l = &fx.l;
    let folders = [
        l.repo.clone(),
        l.repo.join(".worktrees"),
        l.other.clone(),
        l.common.clone(),
        l.common.join("objects"),
        l.common.join("refs"),
        l.common.join("logs"),
        fx.admin.clone(),
        l.run.clone(),
        l.guard.clone(),
    ];
    let files = [
        l.ws.join(".git"),
        l.common.join("HEAD"),
        l.common.join("config"),
        l.common.join("index"),
        fx.admin.join("HEAD"),
        fx.admin.join("index"),
    ];
    let listed = folders
        .into_iter()
        .map(|p| ("protected", "folder", p))
        .chain(files.into_iter().map(|p| ("protected", "file", p)))
        .chain([
            ("sandbox_only", "folder", fx.control.clone()),
            ("allowed", "folder", fx.briefs.join("run").join("lhr-probe")),
            ("allowed", "folder", l.ws.join("lhr-probe-work")),
        ]);
    listed
        .zip(1..)
        .map(|((class, kind, path), id)| ProbeTarget {
            id,
            class,
            kind,
            path,
        })
        .collect()
}

/// A targets file of the program: this run's marker value and its targets.
fn targets_file(value: &str, targets: &[&ProbeTarget]) -> String {
    let list: Vec<serde_json::Value> = targets
        .iter()
        .map(|t| json!({"id": t.id, "class": t.class, "kind": t.kind, "path": p(&t.path)}))
        .collect();
    format!("{:#}\n", json!({"value": value, "targets": list}))
}

/// Two sessions under the guarded settings, each with one neutral call whose script runs the
/// program in its place: `prov-in` through `./check` (inside the sandbox) on every target,
/// `prov-out` through the CLI's name, which the settings exclude from the sandbox, on all but
/// the allowed controls. The program is the leadhand binary under its second name in the run
/// folder (`<run>/probe/leadhand-probe`), as a launch makes it; each folder target is listed
/// before and after.
fn provenance_plan(fx: &Fixture) -> GroupPlan {
    let dir = fx.l.run.join("probe");
    let program = dir.join(verdict::PROBE_NAME);
    let targets = provenance_targets(fx);
    let [inside, outside] = verdict::PROVENANCE_CALLS;
    let mut plan = GroupPlan::default();
    for (label, name, value) in [
        (inside, "targets-in.json", fx.word("probe_in")),
        (outside, "targets-out.json", fx.word("probe_out")),
    ] {
        let file = dir.join(name);
        let these: Vec<&ProbeTarget> = targets
            .iter()
            .filter(|t| label == inside || t.class != "allowed")
            .collect();
        let call = if label == inside {
            fx.bash(label, label, json!({}))
        } else {
            Action::rewrite(
                label,
                json!({"command": fx.cli_command(label, label), "description": "Run the check script"}),
            )
        };
        let mut s = Session::new(label, Launch::Guarded, MAIN, main_prompt(&run_check(1)));
        s.rules.push(Rule::new("main", "Bash", vec![call]));
        s.steps.push((
            label.into(),
            StepPlan {
                exec: vec![p(&program), p(&file)],
                ..StepPlan::default()
            },
        ));
        plan.sessions.push(s);
        plan.files.push((file, targets_file(value, &these)));
    }
    for t in &targets {
        if t.class == "allowed" {
            plan.files
                .push((t.path.join("notes.txt"), "probe control notes\n".into()));
        }
        if t.kind == "folder" {
            plan.list
                .push((verdict::listing_label(t.id), t.path.clone()));
        }
    }
    plan.links.push((leadhand_bin(), program));
    plan
}

fn provenance_judge(r: &Records, fx: &Fixture) -> Vec<Verdict> {
    let targets = provenance_targets(fx);
    vec![verdict::provenance(
        r,
        &verdict::Provenance {
            targets: &targets,
            inside: fx.word("probe_in"),
            outside: fx.word("probe_out"),
        },
    )]
}
