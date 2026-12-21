//! The guard stage's re-probes (design D, D16): one live test per group of rows
//! (`rows::GROUPS`), each a fixture of its own with sessions of the real `claude`.
//!
//! - **Every verdict comes from records,** never from a model's words: the recording hook's
//!   events, keyed by `tool_use_id`; the neutral script's own records, bound to the call by
//!   the ID the hook wrote into its command; the transcripts' tool results and instruction
//!   attachments; the watched files' hashes; and for F6 lifetime, the writers' records and
//!   the driver's checks of each coverage candidate. The model is asked to run `./check` (or
//!   to make a named tool call); the hook rewrites the call into the planned one and adds a
//!   parameter a row needs (`dangerouslyDisableSandbox`, `run_in_background`, a native
//!   tool's `file_path`). A planned call the model didn't make is `unclear: not run`.
//! - **Sessions:** `claude -p` with the probe plugin's supervisor-shaped main agent (and,
//!   where a row needs a named worker, leadhand's implementer agent file from `agents/`, on
//!   the probe's model). Guarded sessions get the stand-in composed settings
//!   (`--setting-sources ""`, `--strict-mcp-config`, spec 1.2's table, the checkout's Git
//!   entry and admin folder denied, nothing denied that holds the workspace); the unguarded
//!   lifetime run gets the operator's settings and leadhand's one-entry overlay, with the
//!   recording hook.
//! - **Output,** under `$LEADHAND_LIVE_OUT/reprobe/`: `<row>.md` and `<row>.json` for each of
//!   the group's rows (the result, the reason, what was seen, the evidence, and for F6
//!   lifetime the per-candidate table), and `evidence/<group>/` (each session's argv,
//!   settings, stream, stderr and transcripts; the hook's records; the script's and the
//!   writers' records; the checks, SIGKILLs and file hashes). A test refuses to start where
//!   one of its row files exists.
//!
//! The settings (environment variables; `tests/live.rs` has the command):
//!
//! - `LEADHAND_LIVE_OUT` (required).
//! - `LEADHAND_LIVE_DRY_RUN`: `1` prints the group's plan and starts nothing (inside Claude
//!   Code too).
//! - `LEADHAND_LIVE_KEEP`: `1` keeps the temp fixture.
//! - `LEADHAND_LIVE_REPROBE_MODEL`: the model of every session, main and worker (default
//!   `haiku`).
//! - `LEADHAND_LIVE_REPROBE_SESSION_USD`: each session's `--max-budget-usd` (default 1).
//! - `LEADHAND_LIVE_REPROBE_SESSION_MINUTES`: each session's time limit (default 12).
//!
//! The test fails, after writing everything, when a row is `unclear`; a row that `fails` is
//! a finding for the operator's ruling, printed in the summary.

#[path = "reprobe/verdict.rs"]
pub mod verdict;

#[path = "reprobe/driver.rs"]
pub mod driver;

#[path = "reprobe/rows.rs"]
pub mod rows;

#[path = "reprobe/tests.rs"]
mod tests;

use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use verdict::{Outcome, Verdict};

use crate::push_probe::{self, live_env, utc_now_s};

const DEFAULT_MODEL: &str = "haiku";
const DEFAULT_SESSION_USD: f64 = 1.0;
const DEFAULT_SESSION_MINUTES: u64 = 12;

#[derive(Clone, Debug)]
pub struct Options {
    /// `$LEADHAND_LIVE_OUT/reprobe`.
    pub out: PathBuf,
    pub dry_run: bool,
    pub keep: bool,
    pub model: String,
    pub session_max_usd: f64,
    pub session_minutes: u64,
}

fn yes_no(name: &str, value: Option<String>) -> Result<bool, String> {
    match value.as_deref() {
        None | Some("0" | "false" | "no") => Ok(false),
        Some("1" | "true" | "yes") => Ok(true),
        Some(other) => Err(format!(
            "{name} must be 1 or 0 (or true/false, yes/no), not {other:?}"
        )),
    }
}

impl Options {
    /// The options from `get` (an environment lookup that gives None for unset or empty).
    pub fn from(get: impl Fn(&str) -> Option<String>) -> Result<Options, String> {
        let base = get("LEADHAND_LIVE_OUT").ok_or(
            "LEADHAND_LIVE_OUT is unset: set it to the folder for the live runs' results (the \
             re-probes write under $LEADHAND_LIVE_OUT/reprobe/)",
        )?;
        let session_max_usd = match get("LEADHAND_LIVE_REPROBE_SESSION_USD") {
            None => DEFAULT_SESSION_USD,
            Some(t) => match t.parse::<f64>() {
                Ok(n) if n > 0.0 && n.is_finite() => n,
                _ => {
                    return Err(format!(
                        "LEADHAND_LIVE_REPROBE_SESSION_USD must be a positive number, not {t:?}"
                    ));
                }
            },
        };
        let session_minutes = match get("LEADHAND_LIVE_REPROBE_SESSION_MINUTES") {
            None => DEFAULT_SESSION_MINUTES,
            Some(t) => match t.parse::<u64>() {
                Ok(n) if n >= 1 => n,
                _ => {
                    return Err(format!(
                        "LEADHAND_LIVE_REPROBE_SESSION_MINUTES must be at least 1, not {t:?}"
                    ));
                }
            },
        };
        Ok(Options {
            out: push_probe::absolute(Path::new(&base)).join("reprobe"),
            dry_run: yes_no("LEADHAND_LIVE_DRY_RUN", get("LEADHAND_LIVE_DRY_RUN"))?,
            keep: yes_no("LEADHAND_LIVE_KEEP", get("LEADHAND_LIVE_KEEP"))?,
            model: get("LEADHAND_LIVE_REPROBE_MODEL").unwrap_or_else(|| DEFAULT_MODEL.to_string()),
            session_max_usd,
            session_minutes,
        })
    }

    pub fn from_env() -> Result<Options, String> {
        Options::from(|k| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(|v| v.to_string_lossy().into_owned())
        })
    }
}

/// What a test does: print the plan (a dry run, allowed anywhere), refuse, or run.
#[derive(Debug, PartialEq, Eq)]
pub enum Startup {
    Plan,
    Refuse(String),
    Run,
}

/// The dry run comes first; then a test refuses inside Claude Code (`claudecode` is
/// CLAUDECODE's value) and where one of its rows' files from an earlier pass exists.
pub fn startup(opts: &Options, group: &rows::Group, claudecode: Option<&OsStr>) -> Startup {
    if opts.dry_run {
        return Startup::Plan;
    }
    if claudecode.is_some_and(|v| !v.is_empty()) {
        return Startup::Refuse(
            "refusing to run: CLAUDECODE is set. Run this in an ordinary terminal outside Claude \
             Code; results from inside a Claude Code session are not valid."
                .to_string(),
        );
    }
    for row in group.rows {
        for ext in ["md", "json"] {
            let f = opts.out.join(format!("{row}.{ext}"));
            if f.exists() {
                return Startup::Refuse(format!(
                    "refusing to run: {} exists from an earlier pass; set LEADHAND_LIVE_OUT to a \
                     new folder so its results are kept",
                    f.display()
                ));
            }
        }
    }
    Startup::Run
}

/// The group's plan, as a dry run prints it.
pub fn plan_lines(group: &rows::Group, opts: &Options) -> Vec<String> {
    let fx = driver::Fixture::new(Path::new("<temp>/lhr-fixture"), group, &opts.model);
    let plan = (group.plan)(&fx);
    let mut out = vec![
        format!("{}: {}", group.test, group.about),
        format!("  rows: {}", group.rows.join(", ")),
        format!(
            "  writes: {} (<row>.md, <row>.json) and evidence/{}/",
            opts.out.display(),
            group.name
        ),
        format!(
            "  model {}, each session at most {:.2} USD and {} minutes",
            opts.model, opts.session_max_usd, opts.session_minutes
        ),
    ];
    for s in &plan.sessions {
        out.push(format!(
            "  session {} ({:?}, {}{}): planned calls {:?}{}",
            s.name,
            s.launch,
            s.agent,
            if s.brief.is_some() {
                format!(", one worker {}", driver::WORKER)
            } else {
                String::new()
            },
            s.labels(),
            match &s.trigger {
                driver::Trigger::None => String::new(),
                t => format!("; {t:?}"),
            }
        ));
    }
    if !plan.watch.is_empty() {
        let names: Vec<&str> = plan.watch.iter().map(|(l, _)| l.as_str()).collect();
        out.push(format!("  hashes before and after: {names:?}"));
    }
    out
}

/// `<row>.md`: the result, the reason, what was seen, the run's facts and the evidence.
pub fn row_md(v: &Verdict, facts: &[(String, String)]) -> String {
    let mut out = format!("# {}: {}\n\n", v.row, v.result.word());
    if let Outcome::Unclear(why) = &v.result {
        out.push_str(&format!("Unclear: {why}\n\n"));
    }
    out.push_str(&format!("{}\n\n", v.detail));
    for (k, val) in facts {
        out.push_str(&format!("- {k}: {val}\n"));
    }
    out.push_str("- Evidence:\n");
    for e in &v.evidence {
        out.push_str(&format!("  - {}\n", e.display()));
    }
    if let Some(t) = &v.table {
        out.push_str(&format!(
            "\n## Table\n\n```json\n{}\n```\n",
            serde_json::to_string_pretty(t).unwrap_or_default()
        ));
    }
    out
}

/// Writes `<row>.md` and `<row>.json`, never over an earlier pass's.
pub fn write_row(out: &Path, v: &Verdict, facts: &[(String, String)]) -> Result<(), String> {
    fs::create_dir_all(out).map_err(|e| format!("making {}: {e}", out.display()))?;
    let mut json = v.to_json();
    for (k, val) in facts {
        json[k.as_str()] = serde_json::Value::String(val.clone());
    }
    for (name, body) in [
        (format!("{}.md", v.row), row_md(v, facts)),
        (
            format!("{}.json", v.row),
            serde_json::to_string_pretty(&json).unwrap_or_default() + "\n",
        ),
    ] {
        let path = out.join(name);
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| format!("writing {}: {e}", path.display()))?;
        f.write_all(body.as_bytes())
            .map_err(|e| format!("writing {}: {e}", path.display()))?;
    }
    Ok(())
}

/// One line of a command's output, or why there is none.
fn first_line(argv: &[&str], cwd: &Path) -> String {
    let argv: Vec<std::ffi::OsString> = argv.iter().map(Into::into).collect();
    let r = push_probe::run(&argv, &live_env(), cwd, None, Duration::from_secs(60));
    match r.code {
        Ok(0) => r.stdout.lines().next().unwrap_or("").trim().to_string(),
        Ok(c) => format!("exit {c}: {}", r.stderr.trim()),
        Err(e) => format!("{e:?}"),
    }
}

/// The facts every row file records.
fn run_facts(group: &rows::Group, opts: &Options) -> Vec<(String, String)> {
    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let commit = first_line(&["git", "rev-parse", "HEAD"], package);
    let dirty = first_line(&["git", "status", "--porcelain"], package);
    vec![
        ("test".into(), group.test.into()),
        ("run_at".into(), utc_now_s()),
        (
            "claude_version".into(),
            first_line(&["claude", "--version"], package),
        ),
        (
            "checkout".into(),
            format!(
                "{commit}{}",
                if dirty.is_empty() {
                    ""
                } else {
                    " (with uncommitted changes)"
                }
            ),
        ),
        ("model".into(), opts.model.clone()),
        ("platform".into(), driver::platform().into()),
        ("leadhand_bin".into(), leadhand_bin_fact()),
    ]
}

/// The leadhand binary a row runs (F6 provenance's program), with its SHA-256: a row run with
/// another binary than the one recorded for the pass is run again.
fn leadhand_bin_fact() -> String {
    let bin = driver::leadhand_bin();
    match fs::read(&bin) {
        Ok(bytes) => format!("{} (sha256 {})", bin.display(), driver::sha256_hex(&bytes)),
        Err(e) => format!("{} (unreadable: {e})", bin.display()),
    }
}

/// Runs one group and writes its rows.
fn run(group: &'static rows::Group, opts: &Options) -> Vec<Verdict> {
    push_probe::watch_operator_interrupt();
    let tmp = tempfile::Builder::new()
        .prefix(&format!("lhr-{}-", group.name))
        .tempdir()
        .unwrap_or_else(|e| panic!("making the temp folder: {e}"));
    // macOS's $TMPDIR is under /var, a symlink to /private/var: the settings name the resolved
    // paths the sandbox sees.
    let root = fs::canonicalize(tmp.path()).unwrap_or_else(|e| panic!("{e}"));
    let fx = driver::Fixture::new(&root, group, &opts.model);
    let plan = (group.plan)(&fx);
    let evidence = opts.out.join("evidence").join(group.name);
    let exe = std::env::current_exe().expect("the test binary's path");
    let facts = run_facts(group, opts);
    say!(
        "{}: {} (fixture {})",
        group.test,
        group.about,
        root.display()
    );
    let mut run = driver::Run::new(fx.clone(), plan, opts, evidence.clone());
    let result = push_probe::catch(|| run.run_all(&exe));
    run.stop_everything();
    let records = run.records();
    run.keep_evidence(&records);
    let mut verdicts = rows::judge(group, &records, &fx);
    let notes = run.notes.join("; ");
    for v in &mut verdicts {
        v.evidence.push(evidence.clone());
        if let Err(e) = &result {
            v.detail = format!("{}; the group stopped early: {e}", v.detail);
        }
        if !notes.is_empty() && matches!(v.result, Outcome::Unclear(_)) {
            v.detail = format!("{}; driver notes: {notes}", v.detail);
        }
        if let Err(e) = write_row(&opts.out, v, &facts) {
            say!("  {e}");
        }
        say!(
            "  {}: {}{}",
            v.row,
            v.result.word(),
            match &v.result {
                Outcome::Unclear(why) => format!(" ({})", verdict::excerpt(why, 200)),
                _ => String::new(),
            }
        );
    }
    if opts.keep {
        say!("  kept {}", tmp.keep().display());
    }
    verdicts
}

/// A re-probe live test: a part (the hook, the script, a writer) runs and exits first; then a
/// dry run prints the plan, and otherwise the group runs and the test fails when a row is
/// unclear.
pub fn main(test: &str) {
    driver::run_if_selected();
    let group = rows::group(test).unwrap_or_else(|| panic!("no re-probe group for {test}"));
    let opts = Options::from_env().unwrap_or_else(|e| panic!("{e}"));
    match startup(&opts, group, std::env::var_os("CLAUDECODE").as_deref()) {
        Startup::Plan => {
            for line in plan_lines(group, &opts) {
                say!("{line}");
            }
        }
        Startup::Refuse(why) => panic!("{why}"),
        Startup::Run => {
            let verdicts = run(group, &opts);
            let unclear: Vec<String> = verdicts
                .iter()
                .filter(|v| matches!(v.result, Outcome::Unclear(_)))
                .map(|v| format!("{}: {}", v.row, v.reason()))
                .collect();
            let fails: Vec<&str> = verdicts
                .iter()
                .filter(|v| v.result == Outcome::Fails)
                .map(|v| v.row)
                .collect();
            if !fails.is_empty() {
                say!("  rows that fail, for the operator's ruling: {fails:?}");
            }
            assert!(
                unclear.is_empty(),
                "{test}: {} rows unclear (see {}):\n{}",
                unclear.len(),
                opts.out.display(),
                unclear.join("\n")
            );
        }
    }
}
