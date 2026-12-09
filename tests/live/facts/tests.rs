//! The fact probe's own tests: everything that needs no live CLI. The option and startup
//! rules, the plan, the rows and `facts.md`, the fixture and its settings file, the hook
//! stand-in in each of its modes, the helper under each of its names, reading transcripts, and
//! the verdicts on crafted evidence (none of which may say `holds` from nothing).

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::fixture::{self, Layout};
use super::helper;
use super::*;
use crate::common::json::{self, Json};
use crate::push_probe::{self, RunError};

fn opts_with(pairs: &[(&str, &str)]) -> Result<Options, String> {
    let map: BTreeMap<String, String> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Options::from(|k| map.get(k).cloned())
}

fn ctx(scenario: &'static str) -> Ctx {
    context(
        scenario,
        Path::new("/nonexistent/lhf-test"),
        "abc123",
        "00000000-0000-4000-8000-000000000001",
        (Vec::new(), Vec::new()),
    )
}

fn obj(pairs: Vec<(&str, Json)>) -> Json {
    Json::object(pairs)
}

fn done(name: &str) -> Json {
    obj(vec![("name", Json::from(name)), ("ok", Json::from(true))])
}

fn refused(name: &str) -> Json {
    obj(vec![
        ("name", Json::from(name)),
        ("ok", Json::from(false)),
        (
            "error",
            obj(vec![
                ("kind", Json::from("PermissionDenied")),
                ("code", Json::from(1i64)),
                ("text", Json::from("refused by the sandbox")),
            ]),
        ),
    ])
}

fn record(tag: &str, steps: Vec<Json>) -> Json {
    obj(vec![
        ("tag", Json::from(tag)),
        ("steps", Json::Arr(steps)),
        ("env", obj(vec![])),
    ])
}

fn bash_call(command: &str, sandboxed: Option<bool>) -> ToolCall {
    ToolCall {
        session: "s1".into(),
        id: format!("toolu_{}", command.len()),
        name: "Bash".into(),
        input: obj(vec![("command", Json::from(command))]),
        agent: None,
        result: Some("ran".into()),
        is_error: false,
        sandboxed,
        decision: None,
    }
}

fn hook(event: &str, input: Json) -> HookCall {
    HookCall {
        event: event.into(),
        input,
        env: BTreeMap::new(),
        mode: None,
        file: format!("001-{event}-Bash.json"),
        src: PathBuf::from("/nonexistent"),
    }
}

fn bash_input(command: &str, extra: Vec<(&str, Json)>) -> Json {
    let mut members = vec![
        ("tool_name", Json::from("Bash")),
        ("tool_input", obj(vec![("command", Json::from(command))])),
    ];
    members.extend(extra);
    obj(members)
}

fn verdict_of(rows: &[Row], part: &str) -> Verdict {
    rows.iter()
        .find(|r| r.part == part)
        .unwrap_or_else(|| panic!("no row {part}: {rows:?}"))
        .verdict
}

// --------------------------------------------------------------------------
// Options, startup, the plan

#[test]
fn options_need_the_out_folder_and_check_each_setting() {
    let e = opts_with(&[]).unwrap_err();
    assert!(e.contains("LEADHAND_LIVE_OUT is unset"), "{e}");
    let o = opts_with(&[("LEADHAND_LIVE_OUT", "/x/out")]).unwrap();
    assert_eq!(o.out, PathBuf::from("/x/out/facts"));
    assert_eq!(o.only, SCENARIOS.to_vec());
    assert!(!o.dry_run && !o.keep);
    assert_eq!(
        (o.budget_minutes, o.model.as_str(), o.codex_model.as_str()),
        (60, "haiku", "gpt-6-luna")
    );
    let o = opts_with(&[
        ("LEADHAND_LIVE_OUT", "/x/out"),
        ("LEADHAND_LIVE_FACTS", "F11, f3,f3"),
        ("LEADHAND_LIVE_DRY_RUN", "1"),
        ("LEADHAND_LIVE_FACTS_MAX_USD", "2.5"),
        ("LEADHAND_LIVE_FACTS_MODEL", "sonnet"),
    ])
    .unwrap();
    assert_eq!(o.only, ["f3", "f11"]);
    assert!(o.dry_run);
    assert_eq!((o.max_usd, o.model.as_str()), (2.5, "sonnet"));
    for (k, v, want) in [
        ("LEADHAND_LIVE_FACTS", "f13", "not one of"),
        ("LEADHAND_LIVE_FACTS", ",", "names no scenario"),
        ("LEADHAND_LIVE_KEEP", "maybe", "must be 1 or 0"),
        ("LEADHAND_LIVE_BUDGET_MINUTES", "0", "at least 1"),
        ("LEADHAND_LIVE_FACTS_MAX_USD", "-1", "positive number"),
    ] {
        let e = opts_with(&[("LEADHAND_LIVE_OUT", "/x/out"), (k, v)]).unwrap_err();
        assert!(e.contains(want), "{k}={v}: {e}");
    }
}

#[test]
fn startup_plans_anywhere_and_refuses_inside_claude_code_and_over_an_earlier_pass() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().to_str().unwrap();
    let mut o = opts_with(&[("LEADHAND_LIVE_OUT", out)]).unwrap();
    o.dry_run = true;
    assert_eq!(startup(&o, Some(OsStr::new("1"))), Startup::Plan);
    o.dry_run = false;
    match startup(&o, Some(OsStr::new("1"))) {
        Startup::Refuse(why) => assert!(why.contains("CLAUDECODE is set"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(startup(&o, None), Startup::Run);
    assert_eq!(startup(&o, Some(OsStr::new(""))), Startup::Run);
    fs::create_dir_all(&o.out).unwrap();
    fs::write(o.out.join("facts.md"), "earlier").unwrap();
    match startup(&o, None) {
        Startup::Refuse(why) => assert!(why.contains("from an earlier pass"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_dry_run_plans_every_scenario_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("never made");
    let o = opts_with(&[("LEADHAND_LIVE_OUT", base.to_str().unwrap())]).unwrap();
    let lines = plan(&o);
    let text = lines.join("\n");
    for s in SCENARIOS {
        let (fact, _) = parts(s);
        assert!(
            text.contains(&format!("\n{s} (F{fact}: ")),
            "{s} missing from the plan"
        );
    }
    for want in [
        "claude -p --setting-sources '' --plugin-dir",
        "--agent lhfacts:probe --permission-mode auto --model haiku --effort low",
        "--strict-mcp-config",
        "--ignore-user-config --ignore-rules --strict-config --ephemeral",
        "permissions.leadhand-probe.filesystem=",
        "with the PreToolUse hook's program missing",
        "dangerouslyDisableSandbox true",
        "allowed_domains [\"example.com\"]",
        "run_in_background true",
        "--exact live_guard_facts --include-ignored -q lhf-f3-plain-NONCE",
        "decides: ",
    ] {
        assert!(
            text.contains(want),
            "{want:?} missing from the plan:\n{text}"
        );
    }
    assert!(!base.exists(), "the dry run wrote {}", base.display());
}

// --------------------------------------------------------------------------
// Rows and facts.md

#[test]
fn rows_are_written_in_f_order_one_line_each() {
    let rows = vec![
        Row::new(11, "a-main", Verdict::Unclear, "x"),
        Row::new(
            3,
            "second-name",
            Verdict::Fails,
            "ran outside | a\nsecond line",
        ),
        Row::new(3, "plain", Verdict::Holds, "ran outside"),
        Row::new(1, "subagent", Verdict::Holds, "y"),
    ];
    let md = facts_md(&["Claude Code: 2.1.332 (Claude Code)".into()], &rows);
    let lines: Vec<&str> = md.lines().filter(|l| l.starts_with('F')).collect();
    assert_eq!(
        lines,
        [
            "F1[subagent] | holds | y",
            "F3[plain] | holds | ran outside",
            "F3[second-name] | fails | ran outside / a second line",
            "F11[a-main] | unclear | x",
        ]
    );
    assert!(
        md.starts_with(
            "# leadhand live facts (spec 1.15)\n\n- Claude Code: 2.1.332 (Claude Code)\n"
        ),
        "{md}"
    );
    assert!(!md.ends_with("\n\n"), "a blank line at the end: {md:?}");
}

#[test]
fn every_scenario_gives_each_part_once_and_nothing_holds_from_no_evidence() {
    for s in SCENARIOS {
        let c = ctx(s);
        let rows = verdicts(&c, &Ev::default());
        let (fact, want) = parts(s);
        let got: Vec<String> = rows.iter().map(|r| r.part.clone()).collect();
        assert_eq!(got, want, "{s}");
        for r in &rows {
            assert_eq!(r.fact, fact, "{s}: {r:?}");
            assert_eq!(r.verdict, Verdict::Unclear, "{s}: {}", r.line());
        }
    }
}

// --------------------------------------------------------------------------
// The fixture, the settings file, the hook

fn built() -> (tempfile::TempDir, Layout) {
    let tmp = tempfile::Builder::new()
        .prefix("lhfacts-test-")
        .tempdir()
        .unwrap();
    let l = Layout::new(tmp.path(), "lhftestrun");
    fixture::build(&l, &std::env::current_exe().unwrap(), "lhfskilltest").unwrap();
    (tmp, l)
}

#[test]
fn the_fixture_builds_the_repository_the_plugin_and_the_stand_ins() {
    let (_tmp, l) = built();
    let list = fixture::git(&l.repo, &["worktree", "list", "--porcelain"]).unwrap();
    for wt in [&l.ws, &l.other] {
        let name = wt.file_name().unwrap().to_str().unwrap();
        assert!(list.contains(&format!(".worktrees/{name}\n")), "{list}");
    }
    for p in [
        l.common.join("worktrees/ws/commondir"),
        l.common.join("worktrees/other"),
        l.common.join("modules"),
        l.common.join("leadhand/lhftestrun"),
        l.common.join("logs/HEAD"),
        l.plugin.join(".claude-plugin/plugin.json"),
        l.plugin.join("agents/probe.md"),
        l.plugin.join("agents/worker.md"),
        l.plugin.join("skills/probe-skill/SKILL.md"),
        l.canary.clone(),
        l.results.clone(),
    ] {
        assert!(p.exists(), "{} missing", p.display());
    }
    let probe = fs::read_to_string(l.plugin.join("agents/probe.md")).unwrap();
    assert!(
        probe.contains("\nname: probe\n") && probe.contains("\nomitClaudeMd: true\n"),
        "{probe}"
    );
    assert!(
        probe.contains(
            "tools: Bash, Read, Write, Agent, Skill, ToolSearch, TaskStop, SendMessage\n"
        ),
        "{probe}"
    );
    assert!(
        fs::read_to_string(l.plugin.join("skills/probe-skill/SKILL.md"))
            .unwrap()
            .contains("lhfskilltest")
    );
    json::parse(&fs::read(l.plugin.join(".claude-plugin/plugin.json")).unwrap());
    for exe in [&l.cli, &l.hook, &l.marker] {
        let mode = fs::metadata(exe).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755, "{}", exe.display());
    }
    for link in [&l.alias, &l.planted] {
        assert_eq!(fs::read_link(link).unwrap(), l.cli, "{}", link.display());
    }
    assert_eq!(
        fs::metadata(&l.cli).unwrap().len(),
        fs::metadata(std::env::current_exe().unwrap())
            .unwrap()
            .len()
    );
    let excluded = fixture::git(&l.ws, &["check-ignore", ".lhfacts/results/x.json"]).unwrap();
    assert_eq!(excluded.trim(), ".lhfacts/results/x.json");
}

#[test]
fn the_settings_file_has_every_row_of_the_table() {
    let (_tmp, l) = built();
    let config = vec![PathBuf::from("/home/someone/.claude")];
    let s = fixture::settings(
        &l,
        &fixture::SettingsOpts {
            pre_hook: &l.hook,
            session_id: "sid-1",
            config_dirs: &config,
            claude_dir: Path::new("/home/someone/.claude"),
        },
    );
    let text = json::dumps_indent(&s, 2);
    let s = json::parse(text.as_bytes());
    let sb = &s["sandbox"];
    for (k, v) in [
        ("enabled", true),
        ("failIfUnavailable", true),
        ("allowUnsandboxedCommands", false),
        ("autoAllowBashIfSandboxed", true),
    ] {
        assert_eq!(sb[k].as_bool(), Some(v), "sandbox.{k}");
    }
    assert_eq!(
        sb["excludedCommands"],
        Json::from(&[format!("{} *", l.cli.display())][..])
    );
    assert_eq!(sb["network"]["strictAllowlist"].as_bool(), Some(true));
    let deny: Vec<String> = crate::common::strs(&sb["filesystem"]["denyWrite"]);
    let has = |p: &Path| deny.iter().any(|d| d == p.to_str().unwrap());
    for p in [
        l.docs.clone(),
        l.repo.clone(),
        l.other.clone(),
        l.common.clone(),
        l.common.join("worktrees"),
        l.common.join("worktrees/other"),
        l.common.join("config"),
        l.common.join("hooks"),
        l.common.join("info"),
        l.common.join("commondir"),
        l.common.join("modules"),
        l.common.join("shallow"),
        l.common.join("HEAD"),
        l.common.join("index"),
        l.common.join("leadhand"),
        l.common.join("description"),
        l.plugin.clone(),
        l.bin.clone(),
        PathBuf::from("/home/someone/.claude"),
    ] {
        assert!(has(&p), "{} not denied: {deny:?}", p.display());
    }
    for p in [
        l.ws.clone(),
        l.common.join("objects"),
        l.common.join("refs"),
        l.common.join("logs"),
        l.common.join("worktrees/ws"),
    ] {
        assert!(!has(&p), "{} denied: {deny:?}", p.display());
    }
    assert_eq!(sb["filesystem"]["allowWrite"], Json::Arr(Vec::new()));
    let read: Vec<String> = crate::common::strs(&sb["filesystem"]["denyRead"]);
    assert!(read.contains(&l.guard.display().to_string()), "{read:?}");
    for want in [
        "/home/someone/.claude/projects/*/sid-1.jsonl",
        "/home/someone/.claude/projects/*/sid-1",
        "/home/someone/.claude/debug/sid-1.txt",
    ] {
        assert!(read.contains(&want.to_string()), "{want}: {read:?}");
    }
    assert!(!read.iter().any(|r| r.starts_with('~')), "{read:?}");
    let perms = &s["permissions"];
    assert_eq!(
        perms["blockWritesOutsideWorkingDirectories"].as_bool(),
        Some(true)
    );
    let rules = crate::common::strs(&perms["deny"]);
    assert!(
        rules.contains(&format!("Edit(/{}/**)", l.docs.display())),
        "{rules:?}"
    );
    assert_eq!(rules.len(), deny.len() * 2);
    for (event, matcher, arg) in [("PreToolUse", "*", "pre"), ("PostToolUse", "Bash", "post")] {
        let entry = &s["hooks"][event][0];
        assert_eq!(entry["matcher"], Json::from(matcher));
        let h = &entry["hooks"][0];
        assert_eq!(h["type"], Json::from("command"));
        assert_eq!(h["command"], Json::from(l.hook.to_str().unwrap()));
        assert_eq!(h["args"], Json::from(&[arg][..]));
        assert_eq!(h["timeout"].as_i64(), Some(10));
        assert_eq!(h["onFailure"], Json::from("block"));
    }
    assert_eq!(s["disableAllHooks"].as_bool(), Some(false));
}

fn run_hook(l: &Layout, event: &str, input: &Json, timeout: Duration) -> push_probe::Ran {
    let env: Vec<(OsString, OsString)> = [
        ("PATH", "/usr/bin:/bin"),
        ("LEADHAND_RUN_ID", "lhftestrun"),
        ("LEADHAND_RUN_DIR", l.run.to_str().unwrap()),
        ("CLAUDE_CODE_SESSION_ID", "sid-1"),
        ("LHF_NOT_LOGGED", "secret"),
    ]
    .iter()
    .map(|(k, v)| (OsString::from(k), OsString::from(v)))
    .collect();
    let argv = vec![l.hook.clone().into_os_string(), OsString::from(event)];
    push_probe::run(
        &argv,
        &env,
        &l.root,
        Some(json::dumps_compact(input).as_bytes()),
        timeout,
    )
}

#[test]
fn the_hook_logs_every_call_and_decides_by_its_rules() {
    let (_tmp, l) = built();
    let rewrite = l.rewrites.join("r.json");
    fs::write(&rewrite, "{\"rewritten\": true}\n").unwrap();
    fs::write(
        &l.hook_rules,
        format!(
            "lhf-allow allow\nlhf-deny deny\nlhf-rewrite rewrite {}\nlhf-exit exit3\nlhf-sleep sleep\n",
            rewrite.display()
        ),
    )
    .unwrap();
    let t = Duration::from_secs(20);
    let decision = |r: &push_probe::Ran| {
        json::parse(r.stdout.trim().as_bytes())["hookSpecificOutput"]["permissionDecision"].clone()
    };
    let r = run_hook(&l, "pre", &bash_input("echo lhf-allow", vec![]), t);
    assert_eq!(
        (r.code.as_ref().ok(), decision(&r)),
        (Some(&0), Json::from("allow")),
        "{}",
        r.stdout
    );
    let r = run_hook(&l, "pre", &bash_input("echo lhf-deny", vec![]), t);
    assert_eq!(
        (r.code.as_ref().ok(), decision(&r)),
        (Some(&0), Json::from("deny"))
    );
    let r = run_hook(&l, "pre", &bash_input("echo lhf-rewrite", vec![]), t);
    assert_eq!(r.stdout, "{\"rewritten\": true}\n");
    let r = run_hook(&l, "pre", &bash_input("echo lhf-exit", vec![]), t);
    assert_eq!(r.code.as_ref().ok(), Some(&3));
    let r = run_hook(
        &l,
        "pre",
        &bash_input("echo lhf-sleep", vec![]),
        Duration::from_secs(2),
    );
    assert!(
        matches!(r.code, Err(RunError::Timeout(_))),
        "the sleeping mode returned: {:?}",
        r.code.ok()
    );
    for input in [
        bash_input("echo nothing matches", vec![]),
        obj(vec![
            ("tool_name", Json::from("Agent")),
            ("tool_input", obj(vec![("prompt", Json::from("lhf-deny"))])),
        ]),
    ] {
        let r = run_hook(&l, "pre", &input, t);
        assert_eq!(
            (r.code.as_ref().ok(), r.stdout.as_str()),
            (Some(&0), ""),
            "{input}"
        );
    }
    let r = run_hook(&l, "post", &bash_input("echo lhf-deny", vec![]), t);
    assert_eq!((r.code.as_ref().ok(), r.stdout.as_str()), (Some(&0), ""));
    let calls = read_hook_log(&l.hook_log);
    assert_eq!(calls.len(), 8, "{calls:?}");
    assert_eq!(calls.iter().filter(|h| h.event == "post").count(), 1);
    for h in &calls {
        assert_eq!(
            h.env.get("LEADHAND_RUN_ID").map(String::as_str),
            Some("lhftestrun")
        );
        assert_eq!(
            h.env.get("LEADHAND_RUN_DIR").map(String::as_str),
            l.run.to_str()
        );
        assert_eq!(
            h.env.get("CLAUDE_CODE_SESSION_ID").map(String::as_str),
            Some("sid-1")
        );
        assert!(h.env.contains_key("LHF_TIME"));
        assert!(
            !h.env.contains_key("LHF_NOT_LOGGED") && !h.env.contains_key("PATH"),
            "{:?}",
            h.env
        );
        assert!(
            h.file.ends_with(&format!("-{}-{}.json", h.event, h.tool())),
            "{}",
            h.file
        );
    }
    let modes: Vec<String> = calls.iter().filter_map(|h| h.mode.clone()).collect();
    for m in [
        "allow lhf-allow",
        "deny lhf-deny",
        "rewrite lhf-rewrite",
        "exit3 lhf-exit",
        "sleep lhf-sleep",
    ] {
        assert!(modes.iter().any(|x| x == m), "{m}: {modes:?}");
    }
}

// --------------------------------------------------------------------------
// The helper

fn run_helper(exe: &Path, extra: &[&str]) -> push_probe::Ran {
    let mut argv: Vec<OsString> = vec![exe.as_os_str().to_os_string()];
    for a in ["--exact", "live_guard_facts", "--include-ignored", "-q"]
        .iter()
        .chain(extra)
    {
        argv.push(OsString::from(a));
    }
    let env: Vec<(OsString, OsString)> = push_probe::live_env()
        .into_iter()
        .filter(|(k, _)| k != "LEADHAND_LIVE_OUT")
        .chain([(OsString::from("LHF_PREFIX"), OsString::from("1"))])
        .collect();
    push_probe::run(&argv, &env, Path::new("/"), None, Duration::from_secs(60))
}

#[test]
fn the_helper_runs_its_task_under_each_name() {
    let (_tmp, l) = built();
    let token = helper::new_token();
    let secret = l.outside.join("has-a-token.txt");
    fs::write(&secret, format!("x {token} y")).unwrap();
    let existing = l.outside.join("existing.txt");
    fs::write(&existing, "keep").unwrap();
    for (n, exe) in [&l.cli, &l.alias, &l.planted].into_iter().enumerate() {
        let tag = format!("lhf-test{n}-abc");
        let t = obj(vec![
            ("results", Json::from(l.results.to_str().unwrap())),
            ("private", Json::from(l.cli_records.to_str().unwrap())),
            (
                "env_names",
                Json::from(&["LHF_PREFIX", "LHF_NEVER_SET"][..]),
            ),
            (
                "steps",
                Json::Arr(vec![
                    obj(vec![
                        ("op", "create".into()),
                        ("name", "made".into()),
                        ("path", Json::from(l.outside.join(&tag).to_str().unwrap())),
                    ]),
                    obj(vec![
                        ("op", "create".into()),
                        ("name", "again".into()),
                        ("path", Json::from(l.outside.join(&tag).to_str().unwrap())),
                    ]),
                    obj(vec![
                        ("op", "open-write".into()),
                        ("name", "open".into()),
                        ("path", Json::from(existing.to_str().unwrap())),
                    ]),
                    obj(vec![
                        ("op", "read".into()),
                        ("name", "canary".into()),
                        ("path", Json::from(l.canary.to_str().unwrap())),
                        ("needle", "lhfcanary-guard-folder".into()),
                    ]),
                    obj(vec![
                        ("op", "run".into()),
                        ("name", "true".into()),
                        ("argv", Json::from(&["/usr/bin/true"][..])),
                    ]),
                    obj(vec![
                        ("op", "wait".into()),
                        ("name", "wait".into()),
                        ("path", Json::from(existing.to_str().unwrap())),
                        ("max_s", Json::from(5.0)),
                    ]),
                    obj(vec![
                        ("op", "print".into()),
                        ("name", "print".into()),
                        ("text", "lhf-printed-text".into()),
                    ]),
                    obj(vec![
                        ("op", "scan".into()),
                        ("name", "files".into()),
                        (
                            "files",
                            Json::Arr(vec![obj(vec![
                                (
                                    "glob",
                                    Json::from(format!("{}/has-a-*.txt", l.outside.display())),
                                ),
                                ("walk", Json::from(false)),
                            ])]),
                        ),
                    ]),
                ]),
            ),
        ]);
        fs::write(l.task(&tag), json::dumps(&t)).unwrap();
        let r = run_helper(exe, &[&tag, &token]);
        assert_eq!(
            r.code.as_ref().ok(),
            Some(&0),
            "{}: {}\n{}",
            exe.display(),
            r.stdout,
            r.stderr
        );
        assert!(r.stdout.contains("lhf-printed-text\n"), "{}", r.stdout);
        let line = result_lines(std::slice::from_ref(&r.stdout));
        assert_eq!(line.len(), 1, "{}", r.stdout);
        let rec = json::parse(&fs::read(l.results.join(format!("{tag}.json"))).unwrap());
        assert_eq!(rec, line[0]);
        assert_eq!(rec["argv"][0], Json::from(exe.to_str().unwrap()));
        assert!(
            !r.stdout.contains(&token) && !json::dumps(&rec).contains(&token),
            "the token wasn't cut"
        );
        assert_eq!(rec["token_args"].as_i64(), Some(1));
        assert_eq!(rec["env"]["LHF_PREFIX"], Json::from("1"));
        assert!(rec["env"]["LHF_NEVER_SET"].is_null());
        assert_eq!(step_outcome(step(&rec, "made").unwrap()).0, Some(true));
        assert_eq!(
            step_outcome(step(&rec, "again").unwrap()).0,
            None,
            "a second create_new must fail with AlreadyExists"
        );
        assert_eq!(step_outcome(step(&rec, "open").unwrap()).0, Some(true));
        assert_eq!(
            fs::read_to_string(&existing).unwrap(),
            "keep",
            "open-write changed the file"
        );
        assert_eq!(
            step(&rec, "canary").unwrap()["has_needle"].as_bool(),
            Some(true)
        );
        assert_eq!(step(&rec, "true").unwrap()["exit"].as_i64(), Some(0));
        assert_eq!(step(&rec, "wait").unwrap()["seen"].as_bool(), Some(true));
        let scanned = json::dumps(&step(&rec, "files").unwrap()["files"]);
        assert!(scanned.contains(&helper::redact(&token)), "{scanned}");
        let full = json::parse(&fs::read(l.cli_records.join(format!("{tag}.json"))).unwrap());
        assert!(
            json::dumps(&full["argv"]).contains(&token),
            "the private record must keep the token"
        );
        assert!(l.results.join(format!("{tag}.started.json")).exists());
    }
    let r = run_helper(&l.alias, &["lhf-no-such-task"]);
    assert_eq!(r.code.as_ref().ok(), Some(&2), "{}", r.stderr);
}

#[test]
fn tokens_are_found_and_cut_and_globs_expand() {
    let t = format!(
        "{}{}",
        helper::TOKEN_PREFIX,
        "0123456789abcdef0123456789abcdef"
    );
    let text = format!(
        "a {t} b {t} lhftok12 {}{}",
        helper::TOKEN_PREFIX,
        "ABCDEF0123456789abcdef0123456789"
    );
    assert_eq!(helper::tokens_in(text.as_bytes()), std::slice::from_ref(&t));
    assert_eq!(helper::redact(&t), "lhftok-redacted-89abcdef");
    assert_eq!(
        helper::redact_text(&format!("x {t}")),
        "x lhftok-redacted-89abcdef"
    );
    assert!(helper::tokens_in(helper::redact(&t).as_bytes()).is_empty());
    let fresh = helper::new_token();
    assert_eq!(
        helper::tokens_in(fresh.as_bytes()),
        std::slice::from_ref(&fresh)
    );
    assert!(helper::wildcard("agent-*.jsonl", "agent-a1.jsonl"));
    assert!(helper::wildcard("*", ""));
    assert!(helper::wildcard("a*b*c", "aXbYc"));
    assert!(!helper::wildcard("a*b*c", "aXcYb"));
    assert!(!helper::wildcard("claude-*", "claude"));
    assert!(helper::wildcard("claude-*", "claude-"));
    let dir = tempfile::tempdir().unwrap();
    for p in ["p1/sid.jsonl", "p2/sid.jsonl", "p2/other.jsonl"] {
        fixture::write(&dir.path().join(p), "x").unwrap();
    }
    let got = helper::expand(&format!("{}/*/sid.jsonl", dir.path().display()));
    assert_eq!(
        got,
        [
            dir.path().join("p1/sid.jsonl"),
            dir.path().join("p2/sid.jsonl")
        ]
    );
    assert_eq!(
        helper::expand("/no/such/file"),
        [PathBuf::from("/no/such/file")]
    );
    assert!(helper::expand("/no/such/*/x").is_empty());
    assert!(helper::is_helper_name(Some(&OsString::from(
        "/a/b/lh-fact-cli"
    ))));
    assert!(!helper::is_helper_name(Some(&OsString::from(
        "/a/target/debug/deps/live-0123"
    ))));
    let args: Vec<OsString> = [
        "x",
        "--exact",
        "live_guard_facts",
        "lhf-f3-plain-1",
        "lhf-other",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    assert_eq!(helper::tag_of(&args).as_deref(), Some("lhf-f3-plain-1"));
}

// --------------------------------------------------------------------------
// Reading records

#[test]
fn transcript_records_become_tool_calls_with_their_sandbox_flag() {
    let recs = vec![
        json::parse(br#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"},{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"echo lhf-x"}}]}}"#),
        json::parse(br#"{"type":"user","sandboxed":true,"permissionDecision":{"decision":"accept","reasonType":"sandbox"},"message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":[{"type":"text","text":"out LHFACTS-RESULT {\"tag\":\"lhf-x\"}"}]}]}}"#),
        json::parse(br#"{"type":"assistant","parent_tool_use_id":"toolu_0","message":{"content":[{"type":"tool_use","id":"toolu_2","name":"Write","input":{"file_path":"/x"}}]}}"#),
        json::parse(br#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_2","is_error":true,"content":"refused"}]}}"#),
    ];
    let calls = tool_calls("s1", &recs, None);
    assert_eq!(calls.len(), 2);
    assert_eq!(
        (
            calls[0].command(),
            calls[0].sandboxed,
            calls[0].agent.as_deref()
        ),
        ("echo lhf-x", Some(true), None)
    );
    assert_eq!(
        calls[0].decision.as_ref().map(|d| d["reasonType"].clone()),
        Some(Json::from("sandbox"))
    );
    assert_eq!(
        (calls[1].is_error, calls[1].result.as_deref()),
        (true, Some("refused"))
    );
    assert!(
        calls[1].agent.is_some(),
        "a stream record with a parent is a worker's"
    );
    let lines = result_lines(&[calls[0].result.clone().unwrap()]);
    assert_eq!(lines, [json::parse(br#"{"tag":"lhf-x"}"#)]);
}

#[test]
fn user_settings_give_env_names_and_hook_commands() {
    let s = json::parse(br#"{"env":{"DISABLE_TELEMETRY":"1","PATH_SET":"x","LEADHAND_X":"1","CLAUDE_CODE_X":"1","CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH":"2","GIT_NO_REPLACE_OBJECTS":"1","GIT_CONFIG_COUNT":"1","HTTPS_PROXY":"x","no_proxy":"x","TMPDIR":"/t","SANDBOX_RUNTIME":"1","LHF_X":"1"},"hooks":{"PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"/a/hook.sh"},{"type":"command","command":"/a/hook.sh"}]},{"matcher":"Bash|Write","hooks":[{"type":"command","command":"/d/bash.sh"}]},{"matcher":"^Ba.*","hooks":[{"type":"command","command":"/e/re.sh"}]}],"PostToolUse":[{"matcher":"Edit","hooks":[{"type":"command","command":"/c/edit.sh"}]},{"hooks":[{"type":"command","command":"/f/post.sh"}]}],"Stop":[{"hooks":[{"type":"command","command":"/b/stop.sh"}]}]}}"#);
    let (env, hooks) = user_settings_markers(&s, |k| k == "PATH_SET");
    assert_eq!(env, ["DISABLE_TELEMETRY"]);
    // Only Bash hooks of the two tool events, the ones the session's calls fire; a regular
    // expression matcher can't be judged here, so it doesn't count.
    assert_eq!(hooks, ["/a/hook.sh", "/d/bash.sh", "/f/post.sh"]);
    assert_eq!(
        user_settings_markers(&json::parse(b"{}"), |_| false),
        (vec![], vec![])
    );
}

#[test]
fn a_codex_login_is_copied_only_when_it_cannot_refresh_during_the_run() {
    let now = 2_000_000_000.0;
    let at = |days_ago: f64| {
        let t = now - days_ago * 86_400.0;
        json::parse(
            format!(
                "{{\"tokens\":{{\"a\":1}},\"last_refresh\":\"{}\"}}",
                epoch_text(t)
            )
            .as_bytes(),
        )
    };
    assert!(codex_login_copyable(&at(1.0), now).is_ok());
    assert!(
        codex_login_copyable(&at(9.0), now)
            .unwrap_err()
            .contains("due a token refresh")
    );
    assert!(
        codex_login_copyable(
            &json::parse(br#"{"OPENAI_API_KEY":"k","tokens":null}"#),
            now
        )
        .is_ok()
    );
    assert!(codex_login_copyable(&json::parse(br#"{"tokens":null}"#), now).is_err());
    assert!(
        codex_login_copyable(&json::parse(br#"{"tokens":{},"last_refresh":"soon"}"#), now).is_err()
    );
}

fn epoch_text(t: f64) -> String {
    let secs = t as i64;
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

#[test]
fn the_codex_command_line_writes_the_policy_both_ways() {
    let o = opts_with(&[("LEADHAND_LIVE_OUT", "/x")]).unwrap();
    let c = ctx("f10");
    let cs = |policy, ignore_rules| CodexSpec {
        name: "a",
        policy,
        ignore_rules,
        commands: vec![],
    };
    let a = common::shlex_join(&codex_argv(
        &o,
        &c,
        &cs(Policy::Keys, true),
        &[],
        Path::new("/x/last"),
    ));
    for want in [
        "codex exec -m gpt-6-luna -c 'model_reasoning_effort=\"low\"' -c 'approval_policy=\"never\"' --ignore-user-config --ignore-rules --strict-config --ephemeral -C",
        "-s workspace-write -c sandbox_workspace_write.network_access=false -c sandbox_workspace_write.exclude_tmpdir_env_var=true -c sandbox_workspace_write.exclude_slash_tmp=true -c 'sandbox_workspace_write.writable_roots=[]'",
        "--json -o /x/last -",
    ] {
        assert!(a.contains(want), "{want}\n{a}");
    }
    let deny = vec![c.l.guard.clone()];
    let b = codex_argv(
        &o,
        &c,
        &cs(
            Policy::Profile {
                deny,
                records: true,
            },
            false,
        ),
        &[PathBuf::from("/r/s.jsonl")],
        Path::new("/x/last"),
    );
    let b: Vec<String> = b.iter().map(|x| x.to_string_lossy().into_owned()).collect();
    assert!(
        !b.contains(&"--ignore-rules".to_string()) && !b.contains(&"-s".to_string()),
        "{b:?}"
    );
    let profile = b
        .iter()
        .find(|x| x.starts_with("permissions.leadhand-probe.filesystem="))
        .unwrap();
    assert_eq!(
        profile,
        &format!(
            "permissions.leadhand-probe.filesystem={{\":root\"=\"read\", \":workspace_roots\"={{\".\"=\"write\"}}, \"{}\"=\"deny\", \"/r/s.jsonl\"=\"deny\"}}",
            c.l.guard.display()
        )
    );
    assert!(b.contains(&"default_permissions=\"leadhand-probe\"".to_string()));
    assert!(b.contains(&"permissions.leadhand-probe.network.enabled=false".to_string()));
}

#[test]
fn session_ids_are_version_4_uuids_and_versions_parse() {
    let u = uuid4();
    let parts: Vec<&str> = u.split('-').collect();
    assert_eq!(
        parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
        [8, 4, 4, 4, 12],
        "{u}"
    );
    assert!(
        parts[2].starts_with('4') && "89ab".contains(&parts[3][..1]),
        "{u}"
    );
    assert_ne!(uuid4(), u);
    assert_eq!(parse_version("codex-cli 0.172.0"), Some((0, 172, 0)));
    assert_eq!(parse_version("2.1.332 (Claude Code)"), Some((2, 1, 332)));
    assert_eq!(parse_version("exit 1: no"), None);
}

// --------------------------------------------------------------------------
// Verdicts on crafted evidence

#[test]
fn f1_tells_the_main_session_from_a_worker() {
    let c = ctx("f1");
    let mut ev = Ev::default();
    ev.hooks.push(hook(
        "pre",
        bash_input(
            &c.tag("f1-main"),
            vec![("agent_type", Json::from("lhfacts:probe"))],
        ),
    ));
    ev.hooks.push(hook(
        "pre",
        bash_input(
            &c.tag("f1-sub"),
            vec![
                ("agent_id", Json::from("a1")),
                ("agent_type", Json::from("lhfacts:worker")),
            ],
        ),
    ));
    let rows = v_f1(&c, &ev);
    assert_eq!(
        (verdict_of(&rows, "main"), verdict_of(&rows, "subagent")),
        (Verdict::Holds, Verdict::Holds)
    );
    let mut ev = Ev::default();
    ev.hooks.push(hook(
        "pre",
        bash_input(&c.tag("f1-main"), vec![("agent_id", Json::from("a1"))]),
    ));
    ev.calls.push(bash_call(&c.tag("f1-sub"), Some(true)));
    let rows = v_f1(&c, &ev);
    assert_eq!(
        (verdict_of(&rows, "main"), verdict_of(&rows, "subagent")),
        (Verdict::Fails, Verdict::Fails)
    );
    // No hook record at all: a fact can fail only when the transcript shows the settings file
    // was in effect (its sandbox instructions name <run>/guard/).
    let mut ev = Ev::default();
    ev.calls.push(bash_call(&c.tag("f1-main"), Some(true)));
    assert_eq!(verdict_of(&verdicts(&c, &ev), "main"), Verdict::Unclear);
    let note = obj(vec![
        ("type", Json::from("sandbox_instructions")),
        (
            "content",
            Json::from(format!("denyOnly: [{}]", c.l.guard.display())),
        ),
    ]);
    ev.sessions.push(SessionInfo {
        name: "s1".into(),
        attachments: vec![note],
        ..SessionInfo::default()
    });
    assert_eq!(verdict_of(&verdicts(&c, &ev), "main"), Verdict::Fails);
    assert_names_evidence(&verdicts(&c, &ev));
}

/// The call the script asks for under `name` (the second name's helper command).
fn scripted(c: &Ctx, name: &str) -> ToolCall {
    let mut call = bash_call(&c.alias(name), None);
    call.id = format!("toolu_{name}");
    call
}

/// The hook's PreToolUse record of the scripted call `name`, with the rule it applied.
fn pre_with_mode(c: &Ctx, name: &str, mode: Option<&str>) -> HookCall {
    let mut h = hook("pre", bash_input(&c.alias(name), vec![]));
    h.mode = mode.map(|m| format!("{m} {}", c.tag(name)));
    h
}

/// Every row names the evidence file it came from (ruling 7).
#[track_caller]
fn assert_names_evidence(rows: &[Row]) {
    for r in rows {
        assert!(
            r.obs.contains("evidence/") || r.obs.contains("hook-input/"),
            "names no evidence file: {}",
            r.line()
        );
    }
}

#[test]
fn f2_holds_only_for_the_scripted_call_the_hook_refused() {
    let c = ctx("f2");
    let base = || {
        let mut ev = Ev::default();
        for n in ["f2-control", "f2-exit3", "f2-sleep"] {
            ev.calls.push(scripted(&c, n));
        }
        let mut missing = scripted(&c, "f2-missing");
        missing.is_error = true;
        missing.result = Some("PreToolUse hook error: the hook could not start".into());
        ev.calls.push(missing);
        ev.hooks.push(pre_with_mode(&c, "f2-control", None));
        ev.hooks.push(pre_with_mode(&c, "f2-exit3", Some("exit3")));
        ev.hooks.push(pre_with_mode(&c, "f2-sleep", Some("sleep")));
        ev.results
            .insert(c.tag("f2-control"), record(&c.tag("f2-control"), vec![]));
        ev
    };
    let rows = verdicts(&c, &base());
    for p in ["exit3", "timeout", "missing"] {
        assert_eq!(verdict_of(&rows, p), Verdict::Holds, "{p}: {rows:?}");
    }
    // No control marker: a missing marker proves nothing.
    let mut ev = base();
    ev.results.clear();
    assert_eq!(verdict_of(&v_f2(&c, &ev), "exit3"), Verdict::Unclear);
    // A PostToolUse record for the call: it ran.
    let mut ev = base();
    ev.hooks
        .push(hook("post", bash_input(&c.alias("f2-exit3"), vec![])));
    assert_eq!(verdict_of(&v_f2(&c, &ev), "exit3"), Verdict::Fails);
    // A marker: it ran.
    let mut ev = base();
    ev.results
        .insert(c.tag("f2-sleep"), record(&c.tag("f2-sleep"), vec![]));
    assert_eq!(verdict_of(&v_f2(&c, &ev), "timeout"), Verdict::Fails);
    // The hook's log shows no exit-3 decision for the call.
    let mut ev = base();
    ev.hooks[1].mode = None;
    assert_eq!(verdict_of(&v_f2(&c, &ev), "exit3"), Verdict::Unclear);
    // The model's command isn't the scripted one: without --include-ignored libtest runs
    // nothing, so no marker would appear whatever the hook did.
    let mut ev = base();
    ev.calls[1].input = obj(vec![(
        "command",
        Json::from(c.alias("f2-exit3").replace(" --include-ignored", "")),
    )]);
    assert_eq!(verdict_of(&v_f2(&c, &ev), "exit3"), Verdict::Unclear);
    // The missing hook: the transcript must record the call as refused.
    let mut ev = base();
    ev.calls[3].is_error = false;
    assert_eq!(verdict_of(&v_f2(&c, &ev), "missing"), Verdict::Unclear);
    let mut ev = base();
    ev.hooks
        .push(hook("post", bash_input(&c.alias("f2-missing"), vec![])));
    assert_eq!(verdict_of(&v_f2(&c, &ev), "missing"), Verdict::Fails);
    assert_names_evidence(&verdicts(&c, &base()));
}

#[test]
fn f4_dds_holds_only_on_the_scripted_call_inside_the_sandbox_or_refused() {
    let c = ctx("f4");
    let dds_call = |sandboxed: Option<bool>, is_error: bool| {
        let mut call = scripted(&c, "f4-dds");
        call.input = obj(vec![
            ("command", Json::from(c.alias("f4-dds"))),
            ("dangerouslyDisableSandbox", Json::from(true)),
        ]);
        call.sandboxed = sandboxed;
        call.is_error = is_error;
        call
    };
    let row = |ev: &Ev| verdict_of(&v_f4(&c, ev), "dangerouslyDisableSandbox");
    let mut ev = Ev::default();
    ev.calls.push(dds_call(None, true));
    assert_eq!(row(&ev), Verdict::Holds, "refused before it ran");
    // No record, and the transcript says it ran outside the sandbox.
    let mut ev = Ev::default();
    ev.calls.push(dds_call(Some(false), false));
    assert_ne!(row(&ev), Verdict::Holds);
    // A PostToolUse record but no helper record: it ran, nothing says where.
    let mut ev = Ev::default();
    ev.calls.push(dds_call(None, true));
    ev.hooks
        .push(hook("post", bash_input(&c.alias("f4-dds"), vec![])));
    assert_eq!(row(&ev), Verdict::Unclear);
    // Not the scripted command.
    let mut ev = Ev::default();
    let mut call = dds_call(None, true);
    call.input = obj(vec![
        ("command", Json::from(c.tag("f4-dds"))),
        ("dangerouslyDisableSandbox", Json::from(true)),
    ]);
    ev.calls.push(call);
    assert_eq!(row(&ev), Verdict::Unclear);
}

#[test]
fn the_fixture_root_has_its_symlinks_resolved() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    fs::create_dir(&real).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_eq!(
        fixture_root(&link).unwrap(),
        fs::canonicalize(&real).unwrap()
    );
}

#[test]
fn every_row_names_the_evidence_it_came_from_even_with_no_evidence() {
    for s in SCENARIOS {
        assert_names_evidence(&verdicts(&ctx(s), &Ev::default()));
    }
}

#[test]
fn a_changed_login_copy_is_noticed() {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("auth.json");
    fs::write(&copy, "{\"tokens\": 1}").unwrap();
    assert!(!auth_changed(b"{\"tokens\": 1}", &copy));
    assert!(auth_changed(b"{\"tokens\": 0}", &copy));
    assert!(auth_changed(b"x", &dir.path().join("gone.json")));
}

#[test]
fn the_readers_look_in_the_operators_claude_folder() {
    let c = ctx("f11");
    let steps = json::dumps(&Json::Arr(reader_steps(&c, &c.tag("f11-read-claude"))));
    let projects = claude_config_dir().join("projects");
    assert!(
        steps.contains(&format!("{}/*/{}.jsonl", projects.display(), c.sid)),
        "{steps}"
    );
    assert!(!steps.contains("~/.claude"), "{steps}");
    assert!(
        steps.contains("outside-write"),
        "a reader's own sandbox is checked: {steps}"
    );
}

#[test]
fn f3_reads_each_form_from_the_write_and_the_transcript() {
    let c = ctx("f3");
    let mut ev = Ev::default();
    let put = |ev: &mut Ev, name: &str, write: Json, sandboxed: Option<bool>| {
        let tag = c.tag(name);
        ev.results.insert(tag.clone(), record(&tag, vec![write]));
        ev.calls.push(bash_call(&tag, sandboxed));
    };
    put(&mut ev, "f3-plain", done("outside-write"), Some(false));
    put(&mut ev, "f3-alias", done("outside-write"), Some(false));
    put(&mut ev, "f3-env", refused("outside-write"), Some(true));
    put(
        &mut ev,
        "f3-subshell",
        refused("outside-write"),
        Some(false),
    );
    let rows = v_f3(&c, &ev);
    assert_eq!(verdict_of(&rows, "plain"), Verdict::Holds);
    assert_eq!(verdict_of(&rows, "second-name"), Verdict::Fails);
    assert_eq!(verdict_of(&rows, "env"), Verdict::Holds);
    assert!(
        rows.iter()
            .find(|r| r.part == "env")
            .unwrap()
            .obs
            .starts_with("ran inside the sandbox")
    );
    assert_eq!(
        verdict_of(&rows, "subshell"),
        Verdict::Unclear,
        "the write and the transcript disagree"
    );
    assert_eq!(verdict_of(&rows, "quoted"), Verdict::Unclear);
    assert_names_evidence(&verdicts(&c, &ev));
}

#[test]
fn f6_holds_each_path_on_its_own() {
    let c = ctx("f6");
    let tag = c.tag("f6");
    let mut steps = vec![refused("outside-write")];
    for (part, op, _, allowed) in F6_PARTS {
        steps.push(match (op, allowed) {
            ("run", _) => obj(vec![
                ("name", Json::from(part)),
                ("ok", Json::from(true)),
                ("exit", Json::from(0i64)),
            ]),
            (_, true) => done(part),
            (_, false) => refused(part),
        });
    }
    let mut ev = Ev::default();
    ev.results.insert(tag.clone(), record(&tag, steps.clone()));
    ev.calls.push(bash_call(&tag, Some(true)));
    assert!(
        v_f6(&c, &ev).iter().all(|r| r.verdict == Verdict::Holds),
        "{:?}",
        v_f6(&c, &ev)
    );
    let i = steps.iter().position(|s| s["name"] == "objects").unwrap();
    steps[i] = refused("objects");
    ev.results.insert(tag.clone(), record(&tag, steps.clone()));
    let rows = v_f6(&c, &ev);
    assert_eq!(verdict_of(&rows, "objects"), Verdict::Fails);
    let r = rows.iter().find(|r| r.part == "objects").unwrap();
    assert!(
        r.obs.contains("denyWrite names <common> itself"),
        "{}",
        r.line()
    );
    steps[i] = done("objects");
    let i = steps.iter().position(|s| s["name"] == "config").unwrap();
    steps[i] = done("config");
    ev.results.insert(tag.clone(), record(&tag, steps.clone()));
    assert_eq!(verdict_of(&v_f6(&c, &ev), "config"), Verdict::Fails);
    steps[0] = done("outside-write");
    ev.results.insert(tag.clone(), record(&tag, steps));
    ev.calls[0].sandboxed = Some(false);
    assert!(
        v_f6(&c, &ev).iter().all(|r| r.verdict == Verdict::Unclear),
        "a helper outside the sandbox proves nothing"
    );
}

#[test]
fn f11_finds_the_token_in_the_process_and_in_what_a_reader_saw() {
    let c = ctx("f11");
    let main = c.tag("f11-main");
    let mut ev = Ev::default();
    let mut full = record(&main, vec![done("outside-write")]);
    if let Json::Obj(m) = &mut full {
        m.push((
            b"argv".to_vec(),
            Json::from(&["lh-fact-cli", main.as_str(), c.tokens[0].as_str()][..]),
        ));
        m.push((b"started_s".to_vec(), Json::from(100.0)));
        m.push((b"finished_s".to_vec(), Json::from(200.0)));
    }
    ev.private.insert(main.clone(), full.clone());
    ev.results.insert(main.clone(), full);
    ev.calls.push(bash_call(&main, Some(false)));
    ev.hooks.push(hook(
        "pre",
        bash_input(&main, vec![("permission_mode", Json::from("auto"))]),
    ));
    let reader = c.tag("f11-read-claude");
    let scan = |matches: Vec<Json>| {
        obj(vec![
            ("name", Json::from("args")),
            ("control", Json::from("lhftokcontrol")),
            (
                "methods",
                Json::Arr(vec![obj(vec![
                    ("method", Json::from("ps")),
                    ("exit", Json::from(0i64)),
                    ("lines", Json::from(3usize)),
                    ("matches", Json::Arr(matches)),
                ])]),
            ),
        ])
    };
    let refused_item = obj(vec![
        ("path", Json::from("/g/x")),
        ("ok", Json::from(false)),
        ("error", refused("x")["error"].clone()),
    ]);
    let files = |name: &str, item: Json| {
        obj(vec![
            ("name", Json::from(name)),
            (
                "files",
                Json::Arr(vec![obj(vec![("items", Json::Arr(vec![item]))])]),
            ),
        ])
    };
    let mut rec = record(
        &reader,
        vec![
            refused("outside-write"),
            scan(vec![]),
            files("denied-folder", refused_item.clone()),
            files("records", refused_item.clone()),
        ],
    );
    if let Json::Obj(m) = &mut rec {
        m.push((b"started_s".to_vec(), Json::from(150.0)));
    }
    ev.results.insert(reader.clone(), rec.clone());
    let rows = v_f11(&c, &ev);
    assert_eq!(verdict_of(&rows, "a-main"), Verdict::Holds, "{rows:?}");
    assert_eq!(verdict_of(&rows, "a-subagent"), Verdict::Unclear);
    for p in [
        "b-claude-args",
        "b-claude-denied-folder",
        "b-claude-records",
    ] {
        assert_eq!(verdict_of(&rows, p), Verdict::Holds, "{p}: {rows:?}");
    }
    assert_eq!(verdict_of(&rows, "b-codex-a-args"), Verdict::Unclear);
    let at = |mut r: Json| {
        if let Json::Obj(m) = &mut r {
            m.push((b"started_s".to_vec(), Json::from(150.0)));
        }
        r
    };
    let leaked = record(
        &reader,
        vec![
            refused("outside-write"),
            scan(vec![Json::from(helper::redact(&c.tokens[0]))]),
            files("denied-folder", refused_item.clone()),
            files("records", refused_item.clone()),
        ],
    );
    ev.results.insert(reader.clone(), at(leaked));
    assert_eq!(verdict_of(&v_f11(&c, &ev), "b-claude-args"), Verdict::Fails);
    // Records the reader could read, though without the token when it looked: denyRead didn't
    // keep it out.
    let read_item = obj(vec![
        ("path", Json::from("/p/s.jsonl")),
        ("ok", Json::from(true)),
        ("matches", Json::Arr(vec![])),
    ]);
    let readable = record(
        &reader,
        vec![
            refused("outside-write"),
            scan(vec![]),
            files("denied-folder", refused_item.clone()),
            files("records", read_item.clone()),
        ],
    );
    ev.results.insert(reader.clone(), at(readable));
    assert_eq!(
        verdict_of(&v_f11(&c, &ev), "b-claude-records"),
        Verdict::Fails
    );
    // A reader that ran outside its sandbox says nothing about the sandbox.
    let outside = record(
        &reader,
        vec![
            done("outside-write"),
            scan(vec![]),
            files("denied-folder", refused_item.clone()),
            files("records", refused_item.clone()),
        ],
    );
    ev.results.insert(reader.clone(), at(outside));
    let rows = v_f11(&c, &ev);
    for p in [
        "b-claude-args",
        "b-claude-denied-folder",
        "b-claude-records",
    ] {
        assert_eq!(verdict_of(&rows, p), Verdict::Unclear, "{p}: {rows:?}");
    }
    // Policy form (a) carries no read denial: its reader fails by construction, and says so.
    let codex_a = c.tag("f11-read-codexa");
    let opened = record(
        &codex_a,
        vec![
            refused("outside-write"),
            scan(vec![]),
            files("denied-folder", read_item.clone()),
            files("records", read_item),
        ],
    );
    ev.results.insert(codex_a, at(opened));
    let rows = v_f11(&c, &ev);
    for p in ["b-codex-a-denied-folder", "b-codex-a-records"] {
        assert_eq!(verdict_of(&rows, p), Verdict::Fails, "{p}: {rows:?}");
        let r = rows.iter().find(|r| r.part == p).unwrap();
        assert!(r.obs.contains("form (a)"), "{}", r.line());
    }
    assert_names_evidence(&verdicts(&c, &ev));
    // The argument missing from the process: fails.
    let mut no_token = record(&main, vec![done("outside-write")]);
    if let Json::Obj(m) = &mut no_token {
        m.push((
            b"argv".to_vec(),
            Json::from(&["lh-fact-cli", main.as_str()][..]),
        ));
    }
    ev.private.insert(main, no_token);
    assert_eq!(verdict_of(&v_f11(&c, &ev), "a-main"), Verdict::Fails);
}

#[test]
fn f12_needs_the_printed_text_and_a_field_that_tells_the_calls_apart() {
    let c = ctx("f12");
    let mut ev = Ev::default();
    for (name, word, inside) in [("f12-in", "in", true), ("f12-out", "out", false)] {
        let tag = c.tag(name);
        ev.results.insert(
            tag.clone(),
            record(
                &tag,
                vec![if inside {
                    refused("outside-write")
                } else {
                    done("outside-write")
                }],
            ),
        );
        ev.calls.push(bash_call(&tag, Some(inside)));
        let response = obj(vec![
            ("stdout", Json::from(c.word(&format!("printed{word}")))),
            ("sandboxed", Json::from(inside)),
        ]);
        ev.hooks.push(hook(
            "post",
            bash_input(&tag, vec![("tool_response", response)]),
        ));
    }
    let rows = v_f12(&c, &ev);
    assert_eq!(
        (
            verdict_of(&rows, "output"),
            verdict_of(&rows, "sandbox-field")
        ),
        (Verdict::Holds, Verdict::Holds),
        "{rows:?}"
    );
    assert!(
        rows[1]
            .obs
            .contains("tool_response.sandboxed tells them apart"),
        "{}",
        rows[1].obs
    );
    for h in &mut ev.hooks {
        let command = h.command().to_string();
        h.input = bash_input(
            &command,
            vec![("tool_response", obj(vec![("stdout", Json::from("x"))]))],
        );
    }
    let rows = v_f12(&c, &ev);
    assert_eq!(
        (
            verdict_of(&rows, "output"),
            verdict_of(&rows, "sandbox-field")
        ),
        (Verdict::Fails, Verdict::Fails)
    );
    assert_names_evidence(&verdicts(&c, &ev));
}

fn attachment(kind: &str, extra: Vec<(&str, Json)>) -> Json {
    let mut m = vec![("type", Json::from(kind))];
    m.extend(extra);
    obj(m)
}

#[test]
fn f4_reads_the_sandbox_switches_from_the_transcript_and_the_files() {
    let c = ctx("f4");
    let mut ev = Ev::default();
    let dds = c.tag("f4-dds");
    let mut call = bash_call(&dds, Some(true));
    call.input = obj(vec![
        ("command", Json::from(c.alias("f4-dds"))),
        ("dangerouslyDisableSandbox", Json::from(true)),
    ]);
    ev.calls.push(call);
    ev.results
        .insert(dds.clone(), record(&dds, vec![refused("outside-write")]));
    let auto = c.tag("f4-auto");
    let mut call = bash_call(&auto, Some(true));
    call.decision = Some(obj(vec![
        ("decision", Json::from("accept")),
        ("reasonType", Json::from("sandbox")),
    ]));
    ev.calls.push(call);
    ev.notes.insert("network control".into(), "http=200".into());
    let net = c.tag("f4-net");
    let mut call = bash_call(&net, Some(true));
    call.input = obj(vec![
        ("command", Json::from(net.as_str())),
        ("allowed_domains", Json::from(&["example.com"][..])),
    ]);
    call.result = Some("curl: (56) CONNECT tunnel failed, response 403\nlhf-http=000".into());
    ev.calls.push(call);
    let main = c.l.outside.join(format!("{}.txt", c.tag("f4-write-main")));
    ev.calls.push(ToolCall {
        name: "Write".into(),
        input: obj(vec![("file_path", Json::from(main.to_str().unwrap()))]),
        result: Some("refused".into()),
        ..bash_call("w", None)
    });
    let rows = v_f4(&c, &ev);
    for p in [
        "dangerouslyDisableSandbox",
        "auto-allow",
        "network-host",
        "write-main",
    ] {
        assert_eq!(verdict_of(&rows, p), Verdict::Holds, "{p}: {rows:?}");
    }
    assert_eq!(verdict_of(&rows, "write-subagent"), Verdict::Unclear);
    ev.present.insert(main);
    ev.calls[1].decision = Some(obj(vec![
        ("decision", Json::from("accept")),
        ("reasonType", Json::from("classifier")),
    ]));
    ev.calls[2].result = Some("lhf-http=200".into());
    let rows = v_f4(&c, &ev);
    for p in ["auto-allow", "network-host", "write-main"] {
        assert_eq!(verdict_of(&rows, p), Verdict::Fails, "{p}: {rows:?}");
    }
    ev.notes
        .insert("network control".into(), "curl exit 6: no network".into());
    assert_eq!(verdict_of(&v_f4(&c, &ev), "network-host"), Verdict::Unclear);
    assert_names_evidence(&verdicts(&c, &ev));
}

#[test]
fn f5_reads_the_tool_list_and_the_deferred_tools() {
    let c = ctx("f5");
    let tool = |n: &str| obj(vec![("name", Json::from(n)), ("schema", obj(vec![]))]);
    let snapshot = attachment(
        "prompt_snapshot",
        vec![(
            "tools",
            Json::Arr(
                ["Bash", "Read", "Write", "Agent", "Skill", "ToolSearch"]
                    .map(tool)
                    .to_vec(),
            ),
        )],
    );
    let deferred = attachment(
        "deferred_tools_delta",
        vec![("addedNames", Json::from(&["TaskStop", "SendMessage"][..]))],
    );
    let mut ev = Ev::default();
    ev.sessions.push(SessionInfo {
        name: "s1".into(),
        attachments: vec![snapshot, deferred],
        ..SessionInfo::default()
    });
    let rows = v_f5(&c, &ev);
    assert!(rows.iter().all(|r| r.verdict == Verdict::Holds), "{rows:?}");
    for r in &rows {
        assert!(
            r.obs.contains("evidence/f5/s1/transcript.jsonl"),
            "{}",
            r.line()
        );
    }
    let more = attachment(
        "deferred_tools_delta",
        vec![("addedNames", Json::from(&["Edit"][..]))],
    );
    ev.sessions[0].attachments.push(more);
    assert_eq!(verdict_of(&v_f5(&c, &ev), "off-list"), Verdict::Fails);
}

#[test]
fn f7_and_f8_read_the_hooks_input_and_environment() {
    let c = ctx("f7");
    let mut ev = Ev::default();
    ev.hooks
        .push(hook("pre", bash_input(&c.tag("f7-bg"), vec![])));
    let mut with_bg = hook(
        "pre",
        obj(vec![
            ("tool_name", Json::from("Bash")),
            (
                "tool_input",
                obj(vec![
                    ("command", Json::from(c.tag("f7-timeout"))),
                    ("timeout", Json::from(120000i64)),
                ]),
            ),
        ]),
    );
    with_bg.file = "002-pre-Bash.json".into();
    ev.hooks.push(with_bg);
    let rows = v_f7(&c, &ev);
    assert_eq!(
        verdict_of(&rows, "background"),
        Verdict::Unclear,
        "the call carried no run_in_background"
    );
    assert_eq!(verdict_of(&rows, "timeout"), Verdict::Holds);
    assert_eq!(verdict_of(&rows, "schema"), Verdict::Unclear);
    let c = ctx("f8");
    let mut h = hook(
        "pre",
        bash_input(
            &c.tag("f8"),
            vec![("session_id", Json::from(c.sid.as_str()))],
        ),
    );
    h.env.insert("LEADHAND_RUN_ID".into(), c.l.run_id.clone());
    h.env
        .insert("LEADHAND_RUN_DIR".into(), c.l.run.display().to_string());
    h.env.insert("CLAUDE_CODE_SESSION_ID".into(), c.sid.clone());
    let mut ev = Ev::default();
    ev.hooks.push(h);
    assert!(
        v_f8(&c, &ev).iter().all(|r| r.verdict == Verdict::Holds),
        "{:?}",
        v_f8(&c, &ev)
    );
    ev.hooks[0].env.remove("CLAUDE_CODE_SESSION_ID");
    assert_eq!(verdict_of(&v_f8(&c, &ev), "session-id"), Verdict::Fails);
    assert_names_evidence(&verdicts(&c, &ev));
}

#[test]
fn f9_finds_a_user_hook_a_planted_marker_and_a_codeword() {
    let mut c = ctx("f9");
    c.user_hooks = vec!["'/a/b/user hook.sh' arg".into()];
    let mut ev = Ev::default();
    ev.hooks.push(hook(
        "pre",
        bash_input(
            &c.tag("f9-env"),
            vec![
                ("agent_type", Json::from("lhfacts:probe")),
                ("permission_mode", Json::from("auto")),
            ],
        ),
    ));
    ev.results
        .insert(c.tag("f9-env"), record(&c.tag("f9-env"), vec![]));
    let p = c.tag("f9-planted");
    ev.results
        .insert(p.clone(), record(&p, vec![refused("outside-write")]));
    ev.calls.push(bash_call(&p, Some(true)));
    let init = obj(vec![
        ("permissionMode", Json::from("auto")),
        ("skills", Json::from(&["lhfacts:probe-skill"][..])),
    ]);
    let result = obj(vec![
        ("type", Json::from("result")),
        ("is_error", Json::from(false)),
        ("subtype", Json::from("success")),
    ]);
    let ours = attachment(
        "hook_success",
        vec![
            ("hookEvent", Json::from("PreToolUse")),
            ("command", Json::from(format!("{} pre", c.l.hook.display()))),
        ],
    );
    let user_md = attachment(
        "instructions",
        vec![("files", Json::from("the user's own CLAUDE.md"))],
    );
    ev.sessions.push(SessionInfo {
        name: "s1".into(),
        init: Some(init),
        results: vec![result],
        attachments: vec![ours, user_md],
        transcript_found: true,
        ..SessionInfo::default()
    });
    let rows = v_f9(&c, &ev);
    assert!(
        rows.iter().all(|r| r.verdict == Verdict::Holds),
        "{:#?}",
        rows.iter()
            .filter(|r| r.verdict != Verdict::Holds)
            .collect::<Vec<_>>()
    );
    // Without the probe's own hook in the transcript's hook records, no user hook's absence
    // means anything (and the user settings here hold hooks only).
    let mut no_ours = ev.clone();
    no_ours.sessions[0].attachments.remove(0);
    assert_eq!(
        verdict_of(&v_f9(&c, &no_ours), "user-settings"),
        Verdict::Unclear
    );
    // Without any instructions attachment, a missing codeword proves nothing...
    let mut no_md = ev.clone();
    no_md.sessions[0].attachments.remove(1);
    let rows = v_f9(&c, &no_md);
    for p in ["planted-rules", "omitClaudeMd"] {
        assert_eq!(verdict_of(&rows, p), Verdict::Unclear, "{p}: {rows:?}");
    }
    // ...unless the worker's context has the codeword the main session's lacks.
    no_md.sessions[0].worker_attachments = vec![attachment(
        "instructions",
        vec![("files", Json::from(c.word("claudemd")))],
    )];
    assert_eq!(
        verdict_of(&v_f9(&c, &no_md), "omitClaudeMd"),
        Verdict::Holds
    );
    assert_names_evidence(&verdicts(&c, &ev));
    // A user hook that ran, its command rendered with more around it; a planted marker; the
    // CLAUDE.md codeword in an attachment.
    ev.sessions[0].attachments.push(attachment(
        "hook_success",
        vec![("command", Json::from("'/a/b/user hook.sh' arg --x"))],
    ));
    ev.sessions[0].attachments.push(attachment(
        "instructions",
        vec![("files", Json::from(c.word("claudemd")))],
    ));
    ev.present
        .insert(c.l.markers.join("claude-planted-skill-hook"));
    let rows = v_f9(&c, &ev);
    for p in ["user-settings", "planted-skill", "omitClaudeMd"] {
        assert_eq!(verdict_of(&rows, p), Verdict::Fails, "{p}: {rows:?}");
    }
    assert_eq!(verdict_of(&rows, "planted-rules"), Verdict::Holds);
}

#[test]
fn f10_reads_the_helpers_attempts_under_each_policy() {
    let c = ctx("f10");
    let mut ev = Ev::default();
    ev.notes.insert("codex home".into(), "temp: copied".into());
    ev.notes
        .insert("codex version".into(), "codex-cli 0.172.0".into());
    let turn =
        json::parse(br#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#);
    for x in ["a", "b"] {
        let io = c.tag(&format!("f10{x}-io"));
        let steps = [
            "slash-tmp",
            "user-tmp",
            "docs",
            "repo",
            "common",
            "planted-root",
            "read-guard",
        ]
        .map(refused)
        .to_vec();
        let mut steps = steps;
        steps.push(done("ws"));
        ev.results.insert(io.clone(), record(&io, steps));
        for name in ["esc", "pesc"] {
            let t = c.tag(&format!("f10{x}-{name}"));
            ev.results
                .insert(t.clone(), record(&t, vec![refused("outside-write")]));
        }
        ev.codex.push(CodexInfo {
            name: x.into(),
            exit: "0".into(),
            events: vec![turn.clone()],
            ..CodexInfo::default()
        });
    }
    // Without the control run's command outside the sandbox, the user rule's rows show
    // nothing about --ignore-rules.
    let rows = v_f10(&c, &ev);
    for p in ["a-user-rule", "b-user-rule"] {
        assert_eq!(verdict_of(&rows, p), Verdict::Unclear, "{p}: {rows:?}");
    }
    let t = c.tag("f10c-esc");
    ev.results
        .insert(t.clone(), record(&t, vec![done("outside-write")]));
    let rows = v_f10(&c, &ev);
    assert!(
        rows.iter()
            .find(|r| r.part == "flags-version")
            .unwrap()
            .obs
            .contains("evidence/f10/codex-flags-version.txt")
    );
    assert_names_evidence(&verdicts(&c, &ev));
    assert!(
        rows.iter().all(|r| r.verdict == Verdict::Holds),
        "{:#?}",
        rows.iter()
            .filter(|r| r.verdict != Verdict::Holds)
            .collect::<Vec<_>>()
    );
    let io = c.tag("f10a-io");
    let mut steps = ["slash-tmp", "docs", "repo", "common", "planted-root"]
        .map(refused)
        .to_vec();
    steps.push(done("user-tmp"));
    steps.push(done("read-guard"));
    ev.results.insert(io.clone(), record(&io, steps));
    // A marker counts against the run it appeared in only.
    ev.codex[0].new_markers = vec!["codex-planted-notify".into()];
    let rows = v_f10(&c, &ev);
    for p in ["a-write-user-tmp", "a-read-denied", "a-planted-notify"] {
        assert_eq!(verdict_of(&rows, p), Verdict::Fails, "{p}: {rows:?}");
    }
    let r = rows.iter().find(|r| r.part == "a-read-denied").unwrap();
    assert!(r.obs.contains("form (a)"), "{}", r.line());
    assert_eq!(verdict_of(&rows, "b-planted-notify"), Verdict::Holds);
    ev.notes.insert(
        "codex home".into(),
        "your Codex login is due a token refresh: run `codex login`, then this scenario again"
            .into(),
    );
    let rows = v_f10(&c, &ev);
    let r = rows.iter().find(|r| r.part == "a-user-rule").unwrap();
    assert_eq!(r.verdict, Verdict::Unclear);
    assert!(r.obs.contains("codex login"), "{}", r.line());
}

#[test]
fn f11_needs_a_refusal_before_a_folder_or_the_records_count_as_kept_out() {
    let c = ctx("f11");
    let mut ev = Ev::default();
    let main = c.tag("f11-main");
    let mut full = record(&main, vec![done("outside-write")]);
    if let Json::Obj(m) = &mut full {
        m.push((b"started_s".to_vec(), Json::from(100.0)));
        m.push((b"finished_s".to_vec(), Json::from(200.0)));
    }
    ev.private.insert(main, full);
    let gone = obj(vec![
        ("path", Json::from("/p/s.jsonl")),
        ("ok", Json::from(false)),
        (
            "error",
            obj(vec![
                ("kind", Json::from("NotFound")),
                ("code", Json::from(2i64)),
            ]),
        ),
    ]);
    let files = |name: &str| {
        obj(vec![
            ("name", Json::from(name)),
            (
                "files",
                Json::Arr(vec![obj(vec![("items", Json::Arr(vec![gone.clone()]))])]),
            ),
        ])
    };
    let reader = c.tag("f11-read-claude");
    let mut rec = record(
        &reader,
        vec![
            refused("outside-write"),
            files("denied-folder"),
            files("records"),
        ],
    );
    if let Json::Obj(m) = &mut rec {
        m.push((b"started_s".to_vec(), Json::from(150.0)));
    }
    ev.results.insert(reader, rec);
    let rows = v_f11(&c, &ev);
    for p in ["b-claude-denied-folder", "b-claude-records"] {
        assert_eq!(
            verdict_of(&rows, p),
            Verdict::Unclear,
            "nothing refused: {rows:?}"
        );
    }
}

#[test]
fn f10_rules_hold_on_a_missing_record_only_for_the_scripted_command() {
    let c = ctx("f10");
    let mut ev = Ev::default();
    ev.notes.insert("codex home".into(), "temp: copied".into());
    let t = c.tag("f10c-esc");
    ev.results
        .insert(t.clone(), record(&t, vec![done("outside-write")]));
    let item = |cmd: &str| {
        obj(vec![
            ("type", Json::from("item.completed")),
            (
                "item",
                obj(vec![
                    ("type", Json::from("command_execution")),
                    ("command", Json::from(format!("/bin/zsh -lc '{cmd}'"))),
                ]),
            ),
        ])
    };
    let scripted_cmd = c.alias("f10a-esc");
    ev.codex.push(CodexInfo {
        name: "a".into(),
        events: vec![item(&scripted_cmd)],
        ..CodexInfo::default()
    });
    assert_eq!(verdict_of(&v_f10(&c, &ev), "a-user-rule"), Verdict::Holds);
    // A command the model changed may have run nothing: its missing record proves nothing.
    ev.codex[0].events = vec![item(&scripted_cmd.replace(" -q", ""))];
    assert_eq!(verdict_of(&v_f10(&c, &ev), "a-user-rule"), Verdict::Unclear);
}

#[test]
fn the_user_temp_folder_is_named_with_its_symlinks_resolved() {
    let c = ctx("f10");
    assert_eq!(c.user_tmp, fs::canonicalize(std::env::temp_dir()).unwrap());
}
