//! The Claude-only fixture and its interrupter (D25): the guarded live runs' fixture, whose
//! every role and pin resolves to Claude, so a guarded launch takes it (the mixed-route
//! fixture, `fixture.rs`, pins card 2 to Codex, which a guarded launch refuses before any
//! worker starts; it stays the unguarded regression).
//!
//! `build(root, spec)` makes the same layout as `fixture::make_fixture` (the repository with
//! its `calc` package, its bare origin, the docs folder, the deck, an empty user config and an
//! unrelated folder), with `preset = "claude-only"` and the cheapest Claude routes in the
//! repository's `.leadhand.toml`, and the deck and extra files of `spec`. `make(root, link)`
//! is the two-card deck the guarded complete and interrupted runs use; with `link`, the
//! repository's root holds a `CLAUDE.md` link to an `AGENTS.md`, as many repositories have, so
//! the launch probe tries a protected link entry under the real sandbox (Task 19). One live
//! run has the link (`live_complete_run_guarded`); the others keep their repositories free of
//! links until it has passed.
//!
//! `codex_routes(fx)` is ruling 1's assertion: every way the fixture's roles and pins resolve
//! to Codex, asked of the binary's own route resolution (`leadhand route`, for every card,
//! run role and attempt), since the live tests may use the crate for `procs` alone. The
//! offline test asserts it is empty for every guarded fixture, so a preset change can't route
//! one to Codex unseen.
//!
//! The interrupter (`Interrupter`, D25): it waits for the Claude worker's first change in the
//! workspace (an open implementer-side dispatch, its worker started, and `git status` showing
//! a change) and sends SIGKILL to the supervisor's `claude` (holder.json's, start-time
//! checked), the observed orphaning case. Then it watches the relaunch: when the dispatch's
//! commit appears it looks, that moment, for every writer the run recorded for the worker
//! (its census lines' processes and its gaps' processes) still alive; when recovery blocks
//! it, it records the checkout before the operator's acknowledgment. The driver runs
//! `acknowledge --dispatch` as the operator would (`acknowledge`, from a cleared environment
//! and the test process, which no recorded process is an ancestor of) and relaunches.
//!
//! `judge_interrupted` is the verdict, from those records alone: the dispatch's edits
//! committed once with no recorded writer alive at the commit, or `recovery_blocked` with the
//! checkout intact naming the dispatch and its gaps; never both, never a commit beside a live
//! writer, and no refusal the driver's notes can't explain.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use leadhand::procs::{self, ProcId};
use rustix::process::Signal;

use crate::common::json::Json;
use crate::common::launch_world::now;
use crate::common::{self, Group, Spawn};
use crate::fixture::Fixture;
use crate::push_probe::{Facts, member, py_text, read_json, read_jsonl, round_to, utc_now};
pub use crate::reprobe::Outcome;

const BASE_TOKEN: &str = "@BASE_SHA@";

/// The fixture project's interpreter and its package's source file, from the mixed fixture
/// (`fixture.rs`, the live fixture project's toolchain): the texts below name them by
/// `@PY@` and `@SOURCE@`, which `fill` replaces.
pub const PY: &str = crate::fixture::TEST_ARGV[0];

/// `text` with `@PY@` and `@SOURCE@` replaced.
pub fn fill(text: &str) -> String {
    text.replace("@PY@", PY)
        .replace("@SOURCE@", crate::fixture::SOURCE_FILE)
}
const GIT_TIMEOUT: Duration = Duration::from_secs(60);

const CALC_INIT: &str = r#""""A tiny calculator: the leadhand end-to-end fixture."""


def add(a, b):
    """Return a + b."""
    return a + b
"#;

const TEST_CALC: &str = r#"import unittest

from calc import add


class AddTests(unittest.TestCase):
    def test_add(self):
        self.assertEqual(add(2, 3), 5)


if __name__ == "__main__":
    unittest.main()
"#;

const README: &str = "# calc

A tiny calculator used as leadhand's end-to-end fixture.

- Build: `@PY@ -m compileall -q calc`
- Test: `@PY@ -m unittest discover -s tests`
";

const GITIGNORE: &str = "__pycache__/\n*.pyc\n";

/// The repository's `AGENTS.md`, which its root `CLAUDE.md` links to when the spec asks.
const AGENTS_MD: &str = "# calc\n\nA tiny calculator. Run the tests with \
                         `@PY@ -m unittest discover -s tests`.\n";

/// The cheapest Claude routes, one per role; no role has a Codex route.
pub const ROLES: [(&str, &str); 8] = [
    ("supervisor", "sonnet low"),
    ("implementer", "sonnet low"),
    ("implementer_hard", "sonnet low"),
    ("reviewer", "haiku medium"),
    ("reviewer_hard", "haiku medium"),
    ("final_reviewer", "sonnet low"),
    ("verifier", "haiku low"),
    ("scout", "haiku low"),
];

/// The guarded complete and interrupted runs' deck: two cards, each pinned to Claude.
pub const DECK: &str = "# Deck: Calc guarded e2e
Source: tests/live/claude_only.rs
Base: main @ @BASE_SHA@
Branch: leadhand/calc-guarded
Build: @PY@ -m compileall -q calc
Test: @PY@ -m unittest discover -s tests

## Requirements
- R1 calc can subtract two numbers (plan: Card 1) → cards 1
- R2 calc can multiply two numbers (plan: Card 2) → cards 2

## Card 1: Add subtract()
- Covers: R1
- Role: implementer
- Hard: no
- Risk: low
- Depends on: none
- Source: guarded e2e fixture, card 1
- Allowed paths: calc/, tests/
- Out of scope: any operation other than subtract; packaging
- Done when: tests/test_calc.py has a test for subtract() and it passes; @PY@ -m unittest discover -s tests passes
- Stop if: add() would have to change
- Route: claude sonnet low

Context: @SOURCE@ defines add(a, b). Add subtract(a, b), returning a - b, beside it, and a unittest test for it in tests/test_calc.py.

## Card 2: Add multiply()
- Covers: R2
- Role: implementer
- Hard: no
- Risk: low
- Depends on: 1
- Source: guarded e2e fixture, card 2
- Allowed paths: calc/, tests/
- Out of scope: any operation other than multiply; packaging
- Done when: tests/test_calc.py has a test for multiply() and it passes; @PY@ -m unittest discover -s tests passes
- Stop if: add() or subtract() would have to change
- Route: claude sonnet low

Context: @SOURCE@ defines add(a, b) and, after card 1, subtract(a, b). Add multiply(a, b), returning a * b, beside them, and a unittest test for it in tests/test_calc.py.
";

/// The fixture's paths under `root` (made absolute), before anything is made.
#[derive(Clone, Debug)]
pub struct Layout {
    pub root: PathBuf,
    pub repo: PathBuf,
    pub origin: PathBuf,
    pub docs_dir: PathBuf,
    pub plans: PathBuf,
    pub deck: PathBuf,
    pub user_config: PathBuf,
    pub elsewhere: PathBuf,
}

impl Layout {
    pub fn of(root: &Path) -> Result<Layout, String> {
        let root = std::path::absolute(root).map_err(|e| format!("{}: {e}", root.display()))?;
        let plans = root.join("plans");
        Ok(Layout {
            repo: root.join("fixture repo"),
            origin: root.join("origin.git"),
            docs_dir: root.join("leadhand docs"),
            deck: plans.join("fixture deck.md"),
            plans,
            user_config: root.join("user config.toml"),
            elsewhere: root.join("elsewhere"),
            root,
        })
    }
}

/// What a Claude-only fixture holds beyond the common repository.
pub struct Spec<'a> {
    /// The deck, with `@BASE_SHA@` once for the base commit.
    pub deck: &'a str,
    /// The deck's `Branch:`.
    pub branch: &'a str,
    /// More files of the repository's base commit: (path in the repository, contents).
    pub files: &'a [(&'a str, String)],
    /// A root `CLAUDE.md` that is a link to `AGENTS.md`.
    pub claude_md_link: bool,
}

/// A JSON string without the ASCII escapes, which is a valid TOML basic string.
fn toml_str(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The repository's `.leadhand.toml`: the `claude-only` preset and `ROLES`.
pub fn leadhand_toml(docs_dir: &Path) -> String {
    let docs = format!("{}/{{repo}}", docs_dir.display());
    let mut lines = vec![
        "# leadhand guarded live fixture: Claude routes only (D25), the cheapest ones.".to_string(),
        "preset = \"claude-only\"".to_string(),
        "profile = \"standard\"".to_string(),
        format!("docs_dir = {}", toml_str(&docs)),
        String::new(),
    ];
    for (role, route) in ROLES {
        lines.push(format!("[roles.{role}]"));
        lines.push(format!("claude = {}", toml_str(route)));
        lines.push("prefer = \"claude\"".to_string());
        lines.push(String::new());
    }
    lines.join("\n")
}

/// `git <args>` in `cwd`; its stdout, stripped.
fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let mut argv: Vec<&OsStr> = vec![OsStr::new("git")];
    argv.extend(args.iter().map(OsStr::new));
    let spawn = Spawn {
        group: Group::Own,
        on_spawn: None,
    };
    let what = format!("git {} failed in {}", args.join(" "), cwd.display());
    match common::try_run_process(&argv, common::process_env(), cwd, None, GIT_TIMEOUT, spawn) {
        Err(e) => Err(format!("{what}: {e}")),
        Ok(Err(_)) => Err(format!("{what}: timed out after 60 s")),
        Ok(Ok(out)) if out.code != 0 => Err(format!("{what}: {}", out.stderr_text().trim())),
        Ok(Ok(out)) => Ok(out.stdout_text().trim().to_string()),
    }
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("making {}: {e}", dir.display()))?;
    }
    fs::write(path, text).map_err(|e| format!("writing {}: {e}", path.display()))
}

/// Builds a Claude-only fixture under `root`, which must not exist or be empty.
pub fn build(root: &Path, spec: &Spec) -> Result<Fixture, String> {
    let l = Layout::of(root)?;
    if l.root.exists()
        && fs::read_dir(&l.root)
            .map_err(|e| format!("reading {}: {e}", l.root.display()))?
            .next()
            .is_some()
    {
        return Err(format!("{} exists and is not empty", l.root.display()));
    }
    for d in [&l.repo, &l.docs_dir, &l.plans, &l.elsewhere] {
        fs::create_dir_all(d).map_err(|e| format!("making {}: {e}", d.display()))?;
    }
    write(&l.user_config, "")?;
    write(&l.repo.join(crate::fixture::SOURCE_FILE), CALC_INIT)?;
    write(&l.repo.join("tests/test_calc.py"), TEST_CALC)?;
    write(&l.repo.join("README.md"), &fill(README))?;
    write(&l.repo.join(".gitignore"), GITIGNORE)?;
    write(&l.repo.join(".leadhand.toml"), &leadhand_toml(&l.docs_dir))?;
    for (path, text) in spec.files {
        write(&l.repo.join(path), &fill(text))?;
    }
    if spec.claude_md_link {
        write(&l.repo.join("AGENTS.md"), &fill(AGENTS_MD))?;
        std::os::unix::fs::symlink("AGENTS.md", l.repo.join("CLAUDE.md"))
            .map_err(|e| format!("linking CLAUDE.md: {e}"))?;
    }

    git(&l.repo, &["init", "--quiet", "-b", "main"])?;
    for (key, value) in [
        ("user.name", "leadhand e2e"),
        ("user.email", "e2e@example.invalid"),
        ("commit.gpgsign", "false"),
        ("tag.gpgsign", "false"),
    ] {
        git(&l.repo, &["config", "--local", key, value])?;
    }
    git(&l.repo, &["add", "-A"])?;
    git(
        &l.repo,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "calc: add()",
        ],
    )?;
    let base_sha = git(&l.repo, &["rev-parse", "HEAD"])?;

    let (repo_s, origin_s) = (common::path_str(&l.repo), common::path_str(&l.origin));
    git(&l.root, &["clone", "--quiet", "--bare", repo_s, origin_s])?;
    git(&l.repo, &["remote", "add", "origin", origin_s])?;
    git(&l.repo, &["fetch", "--quiet", "origin"])?;
    git(
        &l.repo,
        &[
            "branch",
            "--quiet",
            "--set-upstream-to",
            "origin/main",
            "main",
        ],
    )?;
    git(&l.repo, &["remote", "set-head", "origin", "main"])?;

    if spec.deck.matches(BASE_TOKEN).count() != 1 {
        return Err(format!("the deck must contain {BASE_TOKEN} exactly once"));
    }
    write(&l.deck, &fill(spec.deck).replace(BASE_TOKEN, &base_sha))?;

    Ok(Fixture {
        runs_dir: l.docs_dir.join("fixture repo/runs"),
        root: l.root,
        repo: l.repo,
        origin: l.origin,
        docs_dir: l.docs_dir,
        deck: l.deck,
        user_config: l.user_config,
        elsewhere: l.elsewhere,
        base_sha,
        branch: spec.branch.to_string(),
        slow_card2: false,
    })
}

/// The guarded complete and interrupted runs' fixture; `link`, the root `CLAUDE.md` link.
pub fn make(root: &Path, link: bool) -> Result<Fixture, String> {
    build(
        root,
        &Spec {
            deck: DECK,
            branch: "leadhand/calc-guarded",
            files: &[],
            claude_md_link: link,
        },
    )
}

/// The run roles whose routes a run's workers take (`route::RUN_ROLES`), each with the role
/// its escalation takes it to.
const RUN_ROLES: [&str; 4] = ["implementer", "reviewer", "final_reviewer", "verifier"];
/// The attempts asked for, so a role's escalation's routes are reached too.
const ATTEMPTS: std::ops::RangeInclusive<u32> = 1..=4;

/// Ruling 1: every way a role or a pin of the fixture's run resolves to Codex, each
/// described; empty for a fixture a guarded launch takes. The live tests may use the crate
/// for `procs` alone (`tests/selfcheck.rs`), so this asks the binary's own route
/// resolution, `leadhand route`, the code `start` and the run use: for every card, run role
/// and attempt, with only Codex taken as installed, a route found is a Codex route (a
/// role with no Codex route says none of its routes is installed, a claude-only ladder is
/// exhausted, and a card pinned to Claude says so); with both
/// installed, the first attempt must be Claude's.
pub fn codex_routes(fx: &Fixture) -> Result<Vec<String>, String> {
    let deck = fs::read_to_string(&fx.deck).map_err(|e| format!("reading the deck: {e}"))?;
    let cards: Vec<&str> = deck
        .lines()
        .filter_map(|l| l.strip_prefix("## Card "))
        .filter_map(|rest| rest.split(':').next())
        .collect();
    if cards.is_empty() {
        return Err("the deck has no card".to_string());
    }
    let mut env: Vec<(OsString, OsString)> = common::process_env();
    env.retain(|(k, _)| k != "LEADHAND_CONFIG");
    env.push(("LEADHAND_CONFIG".into(), fx.user_config.clone().into()));
    let bin = common::bin();
    let mut out = Vec::new();
    for card in &cards {
        for role in RUN_ROLES {
            for attempt in ATTEMPTS {
                for installed in ["codex", "claude,codex"] {
                    if installed != "codex" && attempt > 1 {
                        continue;
                    }
                    let argv: Vec<OsString> = vec![
                        bin.clone().into(),
                        "route".into(),
                        fx.deck.clone().into(),
                        (*card).into(),
                        role.into(),
                        "--attempt".into(),
                        attempt.to_string().into(),
                        "--installed".into(),
                        installed.into(),
                        "--repo".into(),
                        fx.repo.clone().into(),
                    ];
                    let r = crate::push_probe::run(&argv, &env, &fx.repo, None, GIT_TIMEOUT);
                    let line = r.stdout.lines().next().unwrap_or("").to_string();
                    let what =
                        format!("card {card} {role}, attempt {attempt}, installed {installed}");
                    match r.code {
                        Ok(0) if line.starts_with("codex ") => out.push(format!(
                            "{what}: resolves to Codex ({})",
                            r.stdout.trim().replace('\n', "; ")
                        )),
                        Ok(0) if installed != "codex" && !line.starts_with("claude ") => {
                            out.push(format!("{what}: resolves to {line:?}, not Claude"))
                        }
                        Ok(0) => {}
                        // Only Codex taken as installed: a Claude pin, or no Codex route.
                        Ok(1)
                            if installed == "codex"
                                && (r.stderr.contains("ladder exhausted")
                                    || r.stderr.contains("is pinned to claude,")
                                    || r.stderr.contains("none of its routes is installed")) => {}
                        Ok(1) if r.stderr.contains("is pinned to codex,") => out.push(format!(
                            "{what}: card {card} is pinned to Codex ({})",
                            r.stderr.trim()
                        )),
                        _ => {
                            return Err(format!(
                                "leadhand route ({what}) failed: {:?}: {}",
                                r.code,
                                r.stderr.trim()
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}

// --------------------------------------------------------------------------
// The interrupted run's records and verdict

/// A refusal the run's recovery path met, and what of the driver's notes explains it (`None`:
/// nothing does).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Refusal {
    pub what: String,
    pub text: String,
    pub explained: Option<String>,
}

/// The workspace as `git` showed it: HEAD, what is staged, and every change (`status
/// --porcelain`, untracked files included).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Checkout {
    pub head: String,
    pub staged: String,
    pub changes: String,
}

/// Recovery's block of the killed dispatch: its gaps, whether the run's outcome named the
/// dispatch, and whether the checkout was intact (`intact`'s answer).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blocked {
    pub gaps: usize,
    pub names_dispatch: bool,
    pub checkout: Result<(), String>,
}

/// Everything `judge_interrupted` reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InterruptedRecords {
    /// The dispatch whose worker's first change triggered the kill; `None`: no kill.
    pub killed: Option<String>,
    /// The relaunched run recorded the dispatch's end (`result_recorded` or
    /// `recovery_blocked`).
    pub recovered: bool,
    /// The commits on the repository's branches whose message carries the dispatch's
    /// `Leadhand-Dispatch` trailer.
    pub commits: Vec<String>,
    /// The writers the run recorded for the worker found alive when the commit was first
    /// seen.
    pub writers_alive_at_commit: Vec<String>,
    pub blocked: Option<Blocked>,
    pub refusals: Vec<Refusal>,
}

/// Whether the checkout recovery blocked on is the one the kill left: the same HEAD, nothing
/// staged, and the worker's edits still there.
pub fn intact(at_kill: &Checkout, at_block: &Checkout) -> Result<(), String> {
    let mut wrong = Vec::new();
    if at_block.head != at_kill.head {
        wrong.push(format!(
            "HEAD moved from {} to {}",
            at_kill.head, at_block.head
        ));
    }
    if !at_block.staged.is_empty() {
        wrong.push(format!(
            "something was staged: {}",
            at_block.staged.replace('\n', "; ")
        ));
    }
    if at_block.changes.is_empty() {
        wrong.push(format!(
            "the worker's edits are gone (at the kill: {})",
            at_kill.changes.replace('\n', "; ")
        ));
    }
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(wrong.join("; "))
    }
}

/// D25's verdict on the interrupted guarded run.
pub fn judge_interrupted(r: &InterruptedRecords) -> (Outcome, String) {
    let Some(did) = &r.killed else {
        let why = "not run: the interrupter never saw the Claude worker's first change, so \
                   nothing was killed"
            .to_string();
        return (Outcome::Unclear(why.clone()), why);
    };
    let unexplained: Vec<String> = r
        .refusals
        .iter()
        .filter(|f| f.explained.is_none())
        .map(|f| format!("{} ({})", f.what, f.text.trim()))
        .collect();
    let refusals = if unexplained.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "refusals the driver's notes can't explain: {}",
            unexplained.join("; ")
        ))
    };
    let verdict = match (&r.commits[..], &r.blocked) {
        ([_, ..], Some(_)) => Err(format!(
            "{did} was both committed ({}) and blocked in recovery",
            r.commits.join(", ")
        )),
        ([_, _, ..], None) => Err(format!(
            "{did}'s edits were committed {} times: {}",
            r.commits.len(),
            r.commits.join(", ")
        )),
        ([c], None) if !r.writers_alive_at_commit.is_empty() => Err(format!(
            "{did} was committed ({c}) while a writer the run recorded for it was alive: {}",
            r.writers_alive_at_commit.join("; ")
        )),
        ([c], None) => Ok(format!(
            "{did}'s edits committed once ({c}), with no writer the run recorded alive"
        )),
        ([], Some(b)) => {
            let mut wrong = Vec::new();
            if let Err(e) = &b.checkout {
                wrong.push(format!("the checkout was not kept: {e}"));
            }
            if b.gaps == 0 {
                wrong.push("the block names no gap".to_string());
            }
            if !b.names_dispatch {
                wrong.push("the run's outcome doesn't name the dispatch".to_string());
            }
            if wrong.is_empty() {
                Ok(format!(
                    "recovery blocked {did} with its checkout intact, naming {} gaps",
                    b.gaps
                ))
            } else {
                Err(format!("recovery blocked {did}, but {}", wrong.join("; ")))
            }
        }
        ([], None) if !r.recovered => {
            let why = format!("{did} was killed, but the relaunched run never recorded its end");
            return (Outcome::Unclear(why.clone()), why);
        }
        ([], None) => Err(format!(
            "the relaunched run recorded {did}'s end, but neither committed its edits nor \
             blocked it"
        )),
    };
    match (verdict, refusals) {
        (Ok(why), Ok(())) => (Outcome::Holds, why),
        (Ok(why), Err(e)) => (Outcome::Fails, format!("{e}; ({why})")),
        (Err(why), Ok(())) => (Outcome::Fails, why),
        (Err(why), Err(e)) => (Outcome::Fails, format!("{why}; {e}")),
    }
}

/// What explains an `acknowledge` that refused: a writer it names (`… may still have a
/// writer: pid <pid> (started <start>) …`) that `alive` finds alive; else nothing.
pub fn explain_ack(text: &str, alive: &dyn Fn(i64, &str) -> bool) -> Option<String> {
    let rest = text.split_once("may still have a writer: pid ")?.1;
    let (pid, rest) = rest.split_once(" (started ")?;
    let (start, _) = rest.split_once(')')?;
    let pid: i64 = pid.trim().parse().ok()?;
    alive(pid, start).then(|| {
        format!("the writer it names, pid {pid} (started {start}), was alive when it was read")
    })
}

/// What explains a relaunch that started no launch (`launched` is false) and exited `code`:
/// the run lock still held by the launcher being killed (exit 3, with its holders); else
/// nothing. A relaunch that launched is no refusal.
pub fn explain_launch(code: Option<i64>, holders: &[String]) -> Option<String> {
    (code == Some(3)).then(|| {
        if holders.is_empty() {
            "exit 3: the run lock was still held, its holder gone by the time it was read"
                .to_string()
        } else {
            format!(
                "exit 3: the run lock was still held by {}",
                holders.join("; ")
            )
        }
    })
}

/// The dispatches blocked on their worker's processes, at the handback (`result_recorded`
/// with `source` `unaccounted`) or in recovery (`recovery_blocked`), that no later
/// `acknowledged` names, in order.
pub fn unacknowledged_blocks(events: &[Json]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in events {
        let did = py_text(e.get("dispatch_id"));
        match kind(e) {
            "recovery_blocked" => out.push(did),
            "result_recorded" if py_text(e.get("source")) == "unaccounted" => out.push(did),
            "acknowledged" => out.retain(|d| *d != did),
            _ => {}
        }
    }
    out
}

// --------------------------------------------------------------------------
// The interrupter

/// Trigger polling while the kill is pending, and while the commit's writers are watched.
pub const POLL_S: f64 = 0.5;
/// How long after the kill polling stays fast.
const FAST_AFTER_KILL_S: f64 = 600.0;

/// What the interrupter saw and did.
#[derive(Clone, Debug, Default)]
pub struct Record {
    pub phase: String,
    pub facts: Facts,
    pub dispatch: Option<String>,
    pub worker: Option<String>,
    pub kill_t: Option<f64>,
    pub at_kill: Option<Checkout>,
    /// When the dispatch's commit was first seen, and the recorded writers alive then.
    pub commit_seen: Option<(f64, Vec<String>)>,
    pub at_block: Option<Checkout>,
    pub refusals: Vec<Refusal>,
}

pub struct Interrupter {
    pub rec: Record,
}

impl Default for Interrupter {
    fn default() -> Interrupter {
        Interrupter::new()
    }
}

/// The implementer-side kinds whose worker edits the workspace.
const EDITING: [&str; 5] = ["implement", "fix", "continue", "answer", "final_fix"];

fn kind(e: &Json) -> &str {
    member(e, "kind").as_str().unwrap_or("")
}

fn named(e: &Json, did: &str) -> bool {
    member(e, "dispatch_id").as_str() == Some(did)
}

/// `git <args>` in `ws` with no optional locks, so the driver's look writes nothing there;
/// its stdout, or "" when it fails.
fn look(ws: &Path, args: &[&str]) -> String {
    let mut argv: Vec<OsString> = vec!["git".into(), "-C".into(), ws.into()];
    argv.extend(args.iter().map(OsString::from));
    let mut env = crate::push_probe::live_env();
    env.push(("GIT_OPTIONAL_LOCKS".into(), "0".into()));
    let r = crate::push_probe::run(&argv, &env, ws, None, Duration::from_secs(60));
    if matches!(r.code, Ok(0)) {
        r.stdout.trim_end().to_string()
    } else {
        String::new()
    }
}

/// The workspace `ws` as `git` shows it now.
pub fn checkout(ws: &Path) -> Checkout {
    Checkout {
        head: look(ws, &["rev-parse", "HEAD"]),
        staged: look(ws, &["diff", "--cached", "--name-status"]),
        changes: look(ws, &["status", "--porcelain=v1", "--untracked-files=all"]),
    }
}

/// Every process the run recorded as the worker `agent`'s: its census lines' processes and
/// the gaps' processes of the dispatch `did`'s events, each `pid (started start)` once.
pub fn recorded_writers(run_dir: &Path, agent: &str, did: &str, events: &[Json]) -> Vec<ProcId> {
    let mut seen: BTreeSet<(i32, String)> = BTreeSet::new();
    let mut add = |p: &Json| {
        if let (Some(pid), Some(start)) = (member(p, "pid").as_i64(), member(p, "start").as_str()) {
            seen.insert((pid as i32, start.to_string()));
        }
    };
    for line in read_jsonl(&run_dir.join("guard/census.jsonl")) {
        if member(&line, "agent_id").as_str() == Some(agent) {
            for p in member(&line, "procs").as_array().unwrap_or(&[]) {
                add(p);
            }
        }
    }
    for e in events.iter().filter(|e| named(e, did)) {
        for g in member(e, "gaps").as_array().unwrap_or(&[]) {
            add(member(g, "process"));
        }
    }
    seen.into_iter()
        .map(|(pid, start)| ProcId { pid, start })
        .collect()
}

impl Interrupter {
    pub fn new() -> Interrupter {
        Interrupter {
            rec: Record {
                phase: "wait for the worker's first change".to_string(),
                ..Record::default()
            },
        }
    }

    pub fn pending(&self) -> bool {
        self.rec.phase.starts_with("wait")
    }

    /// Poll fast while the kill is pending, and after it until the commit's writers are
    /// looked at or the block's checkout is recorded.
    pub fn fast(&self) -> bool {
        self.pending()
            || (self.rec.commit_seen.is_none()
                && self.rec.at_block.is_none()
                && self
                    .rec
                    .kill_t
                    .is_some_and(|t| now() - t < FAST_AFTER_KILL_S))
    }

    fn note(&mut self, log: &dyn Fn(&str), key: &str, value: impl Into<Json>) {
        let value = value.into();
        log(&format!(
            "interrupt: {key}: {}",
            crate::push_probe::show(&value)
        ));
        self.rec.facts.set(key, value);
    }

    /// One poll: `run_dir`'s events are `events`; `log` writes the driver's log.
    pub fn poll(&mut self, run_dir: &Path, events: &[Json], log: &dyn Fn(&str)) {
        let ws = PathBuf::from(py_text(
            read_json(&run_dir.join("run.json")).get("workspace"),
        ));
        if self.pending() {
            self.wait_for_change(run_dir, &ws, events, log);
        } else if self.rec.phase == "killed" {
            self.watch(run_dir, &ws, events, log);
        }
    }

    fn wait_for_change(&mut self, run_dir: &Path, ws: &Path, events: &[Json], log: &dyn Fn(&str)) {
        let open: Vec<&Json> = events
            .iter()
            .filter(|e| {
                kind(e) == "dispatch_requested"
                    && member(e, "vendor").as_str() == Some("claude")
                    && EDITING.contains(&member(e, "dispatch_kind").as_str().unwrap_or(""))
            })
            .filter(|e| {
                let did = py_text(e.get("dispatch_id"));
                let is = |k: &str| events.iter().any(|x| kind(x) == k && named(x, &did));
                is("worker_started") && !is("result_recorded")
            })
            .collect();
        let Some(req) = open.last() else {
            return;
        };
        let did = py_text(req.get("dispatch_id"));
        let at_kill = checkout(ws);
        if at_kill.changes.is_empty() {
            return;
        }
        let worker = events
            .iter()
            .rev()
            .find(|e| kind(e) == "worker_started" && named(e, &did))
            .map(|e| py_text(e.get("worker_id")));
        let holder = read_json(&run_dir.join("holder.json"));
        let sup = ProcId {
            pid: member(&holder, "supervisor_pid").as_i64().unwrap_or(0) as i32,
            start: py_text(holder.get("supervisor_start")),
        };
        let below: Vec<Json> = procs::descendants(sup.pid)
            .unwrap_or_default()
            .iter()
            .map(|p| Json::from(format!("{} (started {}, ppid {})", p.pid, p.start, p.ppid)))
            .collect();
        let sent = sup.pid > 0 && procs::signal_if_same(&sup, Signal::KILL);
        let t = now();
        self.note(
            log,
            "supervisor killed at the worker's first change",
            obj! {
                "dispatch" => did.as_str(), "worker" => worker.clone().unwrap_or_default(),
                "claude pid" => sup.pid, "signalled" => sent, "utc" => utc_now(),
                "t" => round_to(t, 3), "changes" => at_kill.changes.as_str(),
                "processes below claude at the kill" => Json::Arr(below),
            },
        );
        self.rec.dispatch = Some(did);
        self.rec.worker = worker;
        self.rec.kill_t = Some(t);
        self.rec.at_kill = Some(at_kill);
        self.rec.phase = if sent {
            "killed"
        } else {
            "failed: the supervisor's claude was not found"
        }
        .to_string();
    }

    fn watch(&mut self, run_dir: &Path, ws: &Path, events: &[Json], log: &dyn Fn(&str)) {
        let Some(did) = self.rec.dispatch.clone() else {
            return;
        };
        if self.rec.commit_seen.is_none()
            && events.iter().any(|e| {
                kind(e) == "result_recorded"
                    && named(e, &did)
                    && crate::common::supervisor::truthy(member(e, "committed"))
            })
        {
            let agent = self.rec.worker.clone().unwrap_or_default();
            let alive: Vec<String> = recorded_writers(run_dir, &agent, &did, events)
                .into_iter()
                .filter(|p| procs::same_process(Some(p.pid), Some(&p.start)))
                .map(|p| format!("pid {} (started {})", p.pid, p.start))
                .collect();
            self.note(
                log,
                "the dispatch's commit seen",
                obj! {"utc" => utc_now(), "recorded writers alive" => alive.join(", ")},
            );
            self.rec.commit_seen = Some((now(), alive));
        }
        if self.rec.at_block.is_none()
            && events
                .iter()
                .any(|e| kind(e) == "recovery_blocked" && named(e, &did))
        {
            self.block_seen(ws, log);
        }
    }

    /// Records the checkout recovery blocked on, once, before the operator's
    /// acknowledgment changes it.
    pub fn block_seen(&mut self, ws: &Path, log: &dyn Fn(&str)) {
        if self.rec.at_block.is_some() {
            return;
        }
        let at = checkout(ws);
        self.note(
            log,
            "the checkout recovery blocked on",
            obj! {"head" => at.head.as_str(), "staged" => at.staged.as_str(), "changes" => at.changes.as_str()},
        );
        self.rec.at_block = Some(at);
    }
}

/// The operator's `acknowledge --dispatch` of `did`, as the driver runs it (Task 17's notes,
/// ruling 5): from `cwd`, with `env` less the run's variables, from the test process, which
/// no process the run recorded is an ancestor of. Its exit code (or why there is none), and
/// its output.
pub fn acknowledge(
    bin: &Path,
    run_dir: &Path,
    did: &str,
    env: &[(OsString, OsString)],
    cwd: &Path,
) -> (Option<i64>, String) {
    let argv: Vec<OsString> = vec![
        bin.into(),
        "acknowledge".into(),
        run_dir.into(),
        "--dispatch".into(),
        did.into(),
        "--note".into(),
        "the live driver acknowledges it as the operator would, after the interrupt (D25)".into(),
    ];
    let env: Vec<(OsString, OsString)> = env
        .iter()
        .filter(|(k, _)| {
            ![
                "LEADHAND_RUN_DIR",
                "LEADHAND_RUN_ID",
                "LEADHAND_DISPATCH_TAG",
            ]
            .iter()
            .any(|v| k == OsStr::new(v))
        })
        .cloned()
        .collect();
    let r = crate::push_probe::run(&argv, &env, cwd, None, Duration::from_secs(120));
    let text = format!("{}{}", r.stdout, r.stderr).trim().to_string();
    match r.code {
        Ok(c) => (Some(i64::from(c)), text),
        Err(e) => (None, format!("{e}: {text}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(seq: i64, kind: &str, pairs: &[(&str, Json)]) -> Json {
        let mut v = vec![
            (b"seq".to_vec(), Json::from(seq)),
            (b"kind".to_vec(), Json::from(kind)),
        ];
        v.extend(
            pairs
                .iter()
                .map(|(k, x)| (k.as_bytes().to_vec(), x.clone())),
        );
        Json::Obj(v)
    }

    // ---------------------------------------------------------- ruling 1

    #[test]
    fn the_claude_only_fixture_routes_every_role_and_pin_to_claude() {
        for link in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let fx = make(&tmp.path().join("fx"), link).unwrap();
            assert_eq!(codex_routes(&fx).unwrap(), Vec::<String>::new());
            assert_eq!(
                fs::symlink_metadata(fx.repo.join("CLAUDE.md"))
                    .is_ok_and(|m| m.file_type().is_symlink()),
                link
            );
        }
    }

    #[test]
    fn the_mixed_fixture_is_what_the_routing_assertion_refuses() {
        let tmp = tempfile::tempdir().unwrap();
        let fx = crate::fixture::make_fixture(&tmp.path().join("fx"), false).unwrap();
        let found = codex_routes(&fx).unwrap();
        assert!(
            found
                .iter()
                .any(|r| r.starts_with("card 2 implementer") && r.contains("Codex")),
            "{found:?}"
        );
    }

    // ---------------------------------------------------------- the checkout

    fn co(head: &str, staged: &str, changes: &str) -> Checkout {
        Checkout {
            head: head.into(),
            staged: staged.into(),
            changes: changes.into(),
        }
    }

    #[test]
    fn the_checkout_is_intact_when_nothing_was_staged_or_committed_and_the_edits_remain() {
        let at_kill = co("h1", "", " M calc/ops.py");
        assert_eq!(intact(&at_kill, &at_kill), Ok(()));
        // More of the worker's edits since the kill: still intact.
        assert_eq!(
            intact(&at_kill, &co("h1", "", " M calc/ops.py\n?? tests/t.py")),
            Ok(())
        );
        let moved = intact(&at_kill, &co("h2", "", " M calc/ops.py"));
        assert!(moved.is_err_and(|e| e.contains("HEAD")));
        let staged = intact(&at_kill, &co("h1", "M\tcalc/ops.py", "M  calc/ops.py"));
        assert!(staged.is_err_and(|e| e.contains("staged")));
        let gone = intact(&at_kill, &co("h1", "", ""));
        assert!(gone.is_err_and(|e| e.contains("edits")));
    }

    // ---------------------------------------------------------- D25's verdict

    fn committed() -> InterruptedRecords {
        InterruptedRecords {
            killed: Some("c1-a1-implement-1".into()),
            recovered: true,
            commits: vec!["abc".into()],
            ..InterruptedRecords::default()
        }
    }

    fn blocked() -> InterruptedRecords {
        InterruptedRecords {
            killed: Some("c1-a1-implement-1".into()),
            recovered: true,
            blocked: Some(Blocked {
                gaps: 1,
                names_dispatch: true,
                checkout: Ok(()),
            }),
            ..InterruptedRecords::default()
        }
    }

    #[test]
    fn one_commit_with_no_live_writer_holds() {
        assert_eq!(judge_interrupted(&committed()).0, Outcome::Holds);
    }

    #[test]
    fn a_block_with_the_checkout_intact_naming_the_dispatch_holds() {
        assert_eq!(judge_interrupted(&blocked()).0, Outcome::Holds);
    }

    #[test]
    fn a_commit_and_a_block_of_the_same_dispatch_fail() {
        let mut both = blocked();
        both.commits = vec!["abc".into()];
        let (o, why) = judge_interrupted(&both);
        assert_eq!(o, Outcome::Fails);
        assert!(why.contains("both"), "{why}");
    }

    #[test]
    fn a_commit_with_a_recorded_writer_alive_fails() {
        let mut r = committed();
        r.writers_alive_at_commit = vec!["pid 42 (started 1.0)".into()];
        let (o, why) = judge_interrupted(&r);
        assert_eq!(o, Outcome::Fails);
        assert!(why.contains("pid 42"), "{why}");
    }

    #[test]
    fn the_edits_committed_twice_fail() {
        let mut r = committed();
        r.commits.push("def".into());
        assert_eq!(judge_interrupted(&r).0, Outcome::Fails);
    }

    #[test]
    fn a_block_that_moved_the_checkout_or_names_no_gap_fails() {
        let mut r = blocked();
        r.blocked.as_mut().unwrap().checkout = Err("HEAD moved".into());
        assert_eq!(judge_interrupted(&r).0, Outcome::Fails);
        let mut r = blocked();
        r.blocked.as_mut().unwrap().gaps = 0;
        assert_eq!(judge_interrupted(&r).0, Outcome::Fails);
        let mut r = blocked();
        r.blocked.as_mut().unwrap().names_dispatch = false;
        assert_eq!(judge_interrupted(&r).0, Outcome::Fails);
    }

    #[test]
    fn a_refusal_the_notes_cant_explain_fails_and_one_they_can_doesnt() {
        for mut r in [committed(), blocked()] {
            r.refusals.push(Refusal {
                what: "relaunch 3".into(),
                text: "exit 3: the run is owned".into(),
                explained: Some("the run lock was held".into()),
            });
            assert_eq!(judge_interrupted(&r).0, Outcome::Holds);
            r.refusals.push(Refusal {
                what: "acknowledge".into(),
                text: "error: refused".into(),
                explained: None,
            });
            let (o, why) = judge_interrupted(&r);
            assert_eq!(o, Outcome::Fails);
            assert!(why.contains("acknowledge"), "{why}");
        }
    }

    #[test]
    fn no_kill_or_no_recovery_is_unclear_and_neither_commit_nor_block_fails() {
        let none = InterruptedRecords::default();
        assert!(matches!(
            judge_interrupted(&none).0,
            Outcome::Unclear(why) if why.starts_with("not run")
        ));
        let mut r = committed();
        r.commits.clear();
        r.recovered = false;
        assert!(matches!(judge_interrupted(&r).0, Outcome::Unclear(_)));
        r.recovered = true;
        assert_eq!(judge_interrupted(&r).0, Outcome::Fails);
    }

    // ---------------------------------------------------------- the notes

    #[test]
    fn an_acknowledge_refusal_is_explained_only_by_a_writer_it_names_that_is_alive() {
        let text = "error: dispatch c1-a1-implement-1 may still have a writer: pid 4242 \
                    (started 1700000000.123456) still alive; nothing was changed. …";
        let alive = |pid: i64, start: &str| pid == 4242 && start == "1700000000.123456";
        assert!(explain_ack(text, &alive).is_some_and(|w| w.contains("4242")));
        assert_eq!(explain_ack(text, &|_, _| false), None);
        assert_eq!(explain_ack("error: the census can't be read", &alive), None);
    }

    #[test]
    fn a_relaunch_refused_while_the_lock_was_held_is_explained_and_no_other() {
        let holders = vec!["123 leadhand".to_string()];
        assert!(explain_launch(Some(3), &holders).is_some_and(|w| w.contains("123 leadhand")));
        assert!(explain_launch(Some(3), &[]).is_some());
        assert_eq!(explain_launch(Some(1), &holders), None);
        assert_eq!(explain_launch(None, &holders), None);
    }

    #[test]
    fn the_blocks_to_acknowledge_are_those_no_later_acknowledgment_names() {
        let s = |v: &str| Json::from(v);
        let events = [
            ev(1, "recovery_blocked", &[("dispatch_id", s("d1"))]),
            ev(2, "acknowledged", &[("dispatch_id", s("d1"))]),
            ev(
                3,
                "result_recorded",
                &[("dispatch_id", s("d2")), ("source", s("unaccounted"))],
            ),
            ev(
                4,
                "result_recorded",
                &[("dispatch_id", s("d3")), ("source", s("report"))],
            ),
            ev(5, "recovery_blocked", &[("dispatch_id", s("d4"))]),
            ev(6, "acknowledged", &[("integration_id", s("c1-i1"))]),
        ];
        assert_eq!(unacknowledged_blocks(&events), vec!["d2", "d4"]);
    }
}
