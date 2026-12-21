//! `start` (`engine.start`, `engine._start`, `engine._new_run`): a new run for a deck, or the
//! unfinished run already started from it.
//!
//! The repository is always the top of a main working tree (deliberate change 1): `--repo`
//! given a subdirectory or a linked worktree resolves to it, and the configuration, `{repo}`
//! in `docs_dir` and the `.worktrees/` folder all come from there. Every run gets its own
//! worktree: `run.worktree = false` is refused with the other unsupported settings.
//!
//! New runs persist their repository registration before creating a worktree. Under the run
//! state lock, setup makes leadhand's own copy of the run's commits with the base, registers
//! the worktree, records its untracked files, appends the start event and the launch history's
//! mark (`requires_leadhand_0_4`, D20) and publishes the workspace. A repeated start can finish
//! an interrupted setup.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cli::human;
use crate::config::{
    Config, ConfigSnapshot, SNAPSHOT, docs_dir_for, load_config, unsupported_warnings,
};
use crate::deck::{Deck, Level, check_deck, parse_deck};
use crate::dispatch::commit::UNTRACKED_AT_START;
use crate::error::{Error, Result};
use crate::git::cards::{outside_refs, refs_with_symbolic};
use crate::git::workspace::head;
use crate::git::{
    Copy, Git, RepoIdentity, Tree, default_base, objects_changed, prepare_worktree, untracked_files,
};
use crate::pytext::{py_splitlines_bytes, real_path};
use crate::state::events::{RequiresLeadhand04, RunStarted};
use crate::state::{Event, RunMeta, append_event, new_run_dir, read_events, run_paths, utc_now};
use crate::store::{write_file_atomic, write_json_atomic};
use crate::usage::meter::VendorStr;
use crate::wire::{self, PyMap, PyStr};

/// The longest slug a run's title gives (`engine.SLUG_MAX`).
const SLUG_MAX: usize = 40;
/// What separates a run branch from its card's number in a card branch (`gitops.CARD_INFIX`).
const CARD_INFIX: &[u8] = b"--card-";

/// What `start` did: the run directory, whether it is an existing unfinished run, and the line
/// to print about it, if any (the existing run, or the suffixed branch of a new one).
///
/// The sketch's `note: Option<String>` is an `OsString`: the existing run's note embeds its
/// path (the global type rule).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartResult {
    pub run_dir: PathBuf,
    pub existing: bool,
    pub note: Option<OsString>,
}

/// Starts a run for the deck at `deck` in the repository `repo_arg` belongs to (found as spec
/// 1.9 says: `runsel::typed_repo`), or returns the unfinished run already started from that
/// deck there (no outcome, or blocked: R25), unless `new`. Warnings about settings this
/// version does not act on go to stderr.
pub fn start(deck: &Path, repo_arg: &Path, new: bool) -> Result<StartResult> {
    let deck_path = real_path(or_dot(deck));
    let raw = std::fs::read(&deck_path).map_err(|e| Error::io(&deck_path, e))?;
    let parsed = parse_deck(&deck_path)?;
    let given = or_dot(repo_arg);
    let given = std::path::absolute(given).map_err(|e| Error::io(given, e))?;
    let id = crate::runsel::typed_repo(&given)?;
    let config = load_config(&id.top)?;
    if hex(&Sha256::digest(&raw)) != parsed.digest {
        return Err(Error::msg(
            "the deck changed while it was being read; start again",
        ));
    }
    refuse_errors(&parsed, &id, &config)?;
    let mut err = std::io::stderr().lock();
    for msg in unsupported_warnings(&config) {
        writeln!(err, "warning: {}", crate::display::shown(&msg))?;
    }
    drop(err);
    let docs = docs_dir_for(&config, &id.top);
    if !new {
        let source = PyStr::from_os(deck_path.as_os_str());
        if let Some((existing, initializing)) =
            find_unfinished(&docs, &source, &parsed.digest, &id.top)?
        {
            if initializing {
                let _lock = crate::store::state_lock(&existing)?;
                let paths = run_paths(&existing);
                let meta = crate::state::read_run_meta(&paths)?;
                if meta.initializing {
                    let stored_deck =
                        std::fs::read(&paths.deck).map_err(|e| Error::io(&paths.deck, e))?;
                    if meta.deck_source.as_ref() != Some(&source)
                        || meta.deck_digest.as_ref() != Some(&parsed.digest)
                        || meta.repo != Some(PyStr::from_os(id.top.as_os_str()))
                        || meta.git_common.as_ref() != Some(&id.common_dir)
                        || meta.branch_requested != Some(PyStr::from(parsed.branch.as_str()))
                        || stored_deck != raw
                    {
                        return Err(Error::msg(
                            "interrupted run does not match the requested deck and repository",
                        ));
                    }
                    let snapshot = existing.join(SNAPSHOT);
                    let config_text =
                        std::fs::read_to_string(&snapshot).map_err(|e| Error::io(&snapshot, e))?;
                    crate::config::config_from_snapshot(&config_text)?;
                    complete_setup(&existing, &id, &meta)?;
                }
            }
            let mut note = OsString::from("existing run: ");
            note.push(&existing);
            return Ok(StartResult {
                run_dir: existing,
                existing: true,
                note: Some(note),
            });
        }
    }
    new_run(&deck_path, &id, &config, &parsed, &raw, &docs)
}

/// What `start` of the deck at `deck` in the repository `repo_arg` acts on, found as `start`
/// finds it, by the same steps, saying nothing: the main working tree of the repository it
/// starts its run in, and the unfinished run there its deck belongs to, which it would
/// resume, or `--new` replace. Each `None` when there is none, or when a step fails, as it
/// would fail `start` before it acts on any run. `start`'s checks of the deck itself are left
/// out: a deck they refuse ends `start` before it reaches a run.
pub fn start_target(deck: &Path, repo_arg: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let deck_path = real_path(or_dot(deck));
    let Ok(parsed) = parse_deck(&deck_path) else {
        return (None, None);
    };
    let given = std::path::absolute(or_dot(repo_arg)).ok();
    let Some(top) = given.and_then(|given| Some(crate::runsel::typed_repo(&given).ok()?.top))
    else {
        return (None, None);
    };
    let found = load_config(&top).ok().and_then(|config| {
        let docs = docs_dir_for(&config, &top);
        let source = PyStr::from_os(deck_path.as_os_str());
        let (found, _) = unfinished(&docs, &source, &parsed.digest, &top);
        found.map(|(dir, _)| dir)
    });
    (Some(top), found)
}

/// `""` as `.`, as `pathlib` reads an empty path.
fn or_dot(path: &Path) -> &Path {
    if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The deck's errors for a run here (`check_deck`), as one error: `the deck has errors: …`,
/// with the one command that fixes them all, when there is one, as `check` gives it.
fn refuse_errors(deck: &Deck, id: &RepoIdentity, config: &Config) -> Result<()> {
    let problems = check_deck(deck, &id.top, config)?;
    let errors: Vec<_> = problems
        .iter()
        .filter(|p| p.level == Level::Error)
        .collect();
    let Some(first) = errors.first() else {
        return Ok(());
    };
    let shown: Vec<String> = errors.iter().map(|p| p.message.shown()).collect();
    let e = Error::msg(format!("the deck has errors: {}", shown.join("; ")));
    match &first.fix {
        Some(fix) if errors.iter().all(|p| p.fix.as_ref() == Some(fix)) => {
            Err(e.with_fix(human::command_line(fix).to_string_lossy().into_owned()))
        }
        _ => Err(e),
    }
}

// --------------------------------------------------------------------------
// The runs already under docs_dir

/// The fields of a run's `run.json` that `start` compares, read leniently: a field that is
/// not a string reads as none (`meta.get(...)` compared with strings).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Listed {
    initializing: bool,
    repo: VendorStr,
    deck_source: VendorStr,
    deck_digest: VendorStr,
    branch: VendorStr,
    created_at: VendorStr,
}

/// Every run directory under `<docs>/runs` with a readable `run.json` holding a JSON object
/// (`engine._runs`).
fn list_runs(docs: &Path) -> Vec<(PathBuf, Listed)> {
    let runs = docs.join("runs");
    let Ok(entries) = std::fs::read_dir(&runs) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let dir = runs.join(entry.file_name());
            let bytes = std::fs::read(run_paths(&dir).run_json).ok()?;
            let text = String::from_utf8(bytes).ok()?;
            if !text.trim_start().starts_with('{') {
                return None;
            }
            let listed = serde_json::from_str(&text).ok()?;
            Some((dir, listed))
        })
        .collect()
}

/// The newest run of this deck in this repository that has no outcome, or whose latest
/// outcome is blocked (`engine._find_unfinished`, R25). A run of another repository (a second
/// clone sharing the docs_dir) is never returned; one whose event log is unreadable is
/// skipped, with a warning.
fn find_unfinished(
    docs: &Path,
    source: &PyStr,
    digest: &str,
    top: &Path,
) -> Result<Option<(PathBuf, bool)>> {
    let (found, unreadable) = unfinished(docs, source, digest, top);
    let mut err = std::io::stderr().lock();
    for (dir, e) in unreadable {
        writeln!(
            err,
            "warning: skipping the earlier run {}: its event log is unreadable ({})",
            crate::display::shown(&dir.display().to_string()),
            crate::display::shown(&e.to_string())
        )?;
    }
    Ok(found)
}

/// What `unfinished` found: the run, and whether it is still initializing; then each run
/// skipped for an event log that can't be read, with why.
type Unfinished = (Option<(PathBuf, bool)>, Vec<(PathBuf, Error)>);

/// `find_unfinished`, saying nothing.
fn unfinished(docs: &Path, source: &PyStr, digest: &str, top: &Path) -> Unfinished {
    let real_top = real_path(top);
    let mut found = Vec::new();
    let mut unreadable = Vec::new();
    for (dir, run) in list_runs(docs) {
        if run.deck_source.0.as_ref() != Some(source) || !run.deck_digest.is(digest) {
            continue;
        }
        let repo = run.repo.0.as_ref().and_then(|r| r.to_os().ok());
        if repo.is_none_or(|r| real_path(Path::new(&r)) != real_top) {
            continue;
        }
        let created = run.created_at.0.unwrap_or_default();
        let sort_key = (created, PyStr::from_os(dir.as_os_str()));
        if run.initializing {
            found.push((sort_key, (dir, true)));
            continue;
        }
        let events = match read_events(&run_paths(&dir)) {
            Ok(events) => events,
            Err(e) => {
                unreadable.push((dir, e));
                continue;
            }
        };
        let mut ended = None;
        for (e, _) in &events {
            match e {
                Event::Outcome(o) => ended = Some(o.outcome.clone()),
                Event::Resumed(_) => ended = None,
                _ => {}
            }
        }
        if ended.is_none_or(|o| o.as_deref() == Some("blocked")) {
            found.push((sort_key, (dir, false)));
        }
    }
    (found.into_iter().max().map(|(_, dir)| dir), unreadable)
}

/// The deck's branch, or its first free numeric suffix (`-2`, `-3`, …) when another run of
/// this repository owns it or the branch already exists (`engine._free_branch`, R26'). A name
/// is also taken when a branch under its card prefix (`<name>--card-*`) exists, so the run
/// never takes up a card branch it did not cut (R54).
fn free_branch(docs: &Path, git: &Git, top: &Path, requested: &str) -> Result<String> {
    let repo = PyStr::from_os(top.as_os_str());
    let mut taken: HashSet<PyStr> = list_runs(docs)
        .into_iter()
        .filter(|(_, run)| run.repo.0.as_ref() == Some(&repo))
        .filter_map(|(_, run)| run.branch.0)
        .collect();
    let listing = git.run(&[
        OsStr::new("for-each-ref"),
        OsStr::new("--format=%(refname)"),
        OsStr::new("refs/heads/"),
    ])?;
    for line in py_splitlines_bytes(&listing) {
        let name = line.strip_prefix(b"refs/heads/").unwrap_or(line);
        taken.insert(PyStr::from_os(OsStr::from_bytes(name)));
        for at in 0..name.len() {
            if name[at..].starts_with(CARD_INFIX) {
                taken.insert(PyStr::from_os(OsStr::from_bytes(&name[..at])));
            }
        }
    }
    let (mut branch, mut n) = (requested.to_string(), 1);
    while taken.contains(&PyStr::from(branch.as_str())) {
        n += 1;
        branch = format!("{requested}-{n}");
    }
    Ok(branch)
}

/// Each ref under `refs/replace/` and the object it names, as `run.json` records them at
/// `start` (spec 1.8, C32), a record no handback compares with from 0.4.0 (D21):
/// `for-each-ref`'s listing and `git replace -l`'s together (S1-R92), so a symbolic one,
/// recorded as `ref:<target>` (S1-R91), is seen even when its target does not exist. A ref Git
/// lists but cannot read is an error.
pub(super) fn replace_refs(git: &Git) -> Result<PyMap<String>> {
    refs_with_symbolic(
        git,
        &[OsStr::new("refs/replace/")],
        &["refs/replace/"],
        |_| true,
    )
}

/// The run's slug from its title (`engine._slug`): lowercase, each run of characters other
/// than `a-z` and `0-9` a `-`, trimmed of `-` and cut to `SLUG_MAX`; `run` when nothing is left.
fn slug(title: &str) -> String {
    let mut out = String::new();
    let mut sep = false;
    for c in title.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
            sep = false;
        } else if !sep {
            out.push('-');
            sep = true;
        }
    }
    let cut: String = out.trim_matches('-').chars().take(SLUG_MAX).collect();
    let slug = cut.trim_matches('-');
    if slug.is_empty() {
        "run".into()
    } else {
        slug.into()
    }
}

// --------------------------------------------------------------------------
// A new run

/// `untracked-at-start.json`.
#[derive(Serialize, Deserialize)]
struct UntrackedAtStart {
    paths: Vec<PyStr>,
}

/// `refs-at-start.json` (`RunPaths::refs_at_start`): every ref outside the run's own and the
/// object it named when the run started, which `status` and `report` compare with the refs
/// now (spec 1.8, "External ref changes").
#[derive(Serialize, Deserialize)]
pub struct RefsAtStart {
    pub refs: PyMap<String>,
}

fn new_run(
    deck_path: &Path,
    id: &RepoIdentity,
    config: &Config,
    deck: &Deck,
    raw: &[u8],
    docs: &Path,
) -> Result<StartResult> {
    let main_tree = Tree {
        work: id.top.clone(),
        git_dir: id.common_dir.clone(),
        common: id.common_dir.clone(),
    };
    let main_identity = crate::git::Registration::capture(&main_tree)?;
    let git = Git::in_tree(&main_tree)?;
    let branch = free_branch(docs, &git, &id.top, &deck.branch)?;
    let slug = slug(&deck.title);
    let root = new_run_dir(docs, &slug, &today()?)?;
    let paths = run_paths(&root);
    write_file_atomic(&paths.deck, raw)?;
    // The effective configuration, read by the run from now on instead of the live files (I5).
    write_json_atomic(&root.join(SNAPSHOT), &ConfigSnapshot(config))?;
    let (base_ref, base_sha) = if deck.base_sha.is_empty() {
        let (name, sha) = default_base(&git)?;
        (PyStr::from_os(&name), sha)
    } else {
        let sha = head(&git, OsStr::new(&deck.base_sha))?;
        (PyStr::from(deck.base_ref.as_str()), sha)
    };
    let repo = PyStr::from_os(id.top.as_os_str());
    let meta = RunMeta {
        initializing: true,
        run_id: Some(new_run_id()?),
        repo: Some(repo.clone()),
        git_common: Some(id.common_dir.clone()),
        git_dirs: PyMap::default(),
        git_identities: PyMap(vec![(repo, main_identity)]),
        replace_refs: replace_refs(&git)?,
        deck_source: Some(PyStr::from_os(deck_path.as_os_str())),
        deck_digest: Some(deck.digest.clone()),
        base_ref: Some(Some(base_ref)),
        base_sha: Some(base_sha.clone()),
        branch: Some(Some(PyStr::from(branch.as_str()))),
        branch_requested: Some(PyStr::from(deck.branch.as_str())),
        workspace: None,
        slug: Some(slug),
        created_at: Some(utc_now()),
        supervisor_sessions: Some(Vec::new()),
    };
    // Persist the common folder before creating a worktree. Its admin folder is registered
    // immediately after Git creates it, while the state lock remains held.
    let _lock = crate::store::state_lock(&root)?;
    write_json_atomic(&paths.run_json, &meta)?;
    complete_setup(&root, id, &meta)?;
    let note = (branch != deck.branch).then(|| {
        OsString::from(format!(
            "run branch: {branch} ({} belongs to another run)",
            deck.branch
        ))
    });
    Ok(StartResult {
        run_dir: root,
        existing: false,
        note,
    })
}

/// Called with the run state lock held. Publish a usable workspace only after its initial
/// records are durable. Retrying after the event append must preserve the original baseline.
fn complete_setup(root: &Path, id: &RepoIdentity, meta: &RunMeta) -> Result<()> {
    let invalid = || Error::msg("incomplete or inconsistent run setup record");
    let name = root
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(invalid)?;
    let run_id = meta
        .run_id
        .as_ref()
        .filter(|v| !v.is_empty())
        .ok_or_else(invalid)?;
    let base = meta
        .base_sha
        .as_deref()
        .filter(|v| !v.is_empty())
        .ok_or_else(invalid)?;
    let branch = meta
        .branch
        .as_ref()
        .and_then(Option::as_ref)
        .ok_or_else(invalid)?;
    let branch_os = branch.to_os()?;
    let branch_name = branch_os.to_str().ok_or_else(invalid)?;
    let paths = run_paths(root);
    let baseline = root.join(UNTRACKED_AT_START);
    let events = read_events(&paths)?;
    let this_run = |e: &RunStarted| {
        e.run_id.as_ref() == Some(run_id)
            && e.base_sha.as_deref() == Some(base)
            && e.branch.as_ref() == Some(branch)
    };
    let (started, marked) = match events.as_slice() {
        [] => (false, false),
        [(Event::RunStarted(e), _)] if this_run(e) => (true, false),
        [(Event::RunStarted(e), _), (Event::RequiresLeadhand04(m), _)]
            if this_run(e) && m.run_id.as_ref() == Some(run_id) =>
        {
            (true, true)
        }
        _ => return Err(invalid()),
    };
    if started {
        let bytes = std::fs::read(&baseline).map_err(|e| Error::io(&baseline, e))?;
        serde_json::from_slice::<UntrackedAtStart>(&bytes).map_err(|_| invalid())?;
    }
    // Once a workspace is registered, setup cannot switch to a different one on retry.
    let recorded_work = match meta.git_dirs.0.as_slice() {
        [] if !started => None,
        [(work, _)] => Some(PathBuf::from(work.to_os()?)),
        _ => return Err(invalid()),
    };
    let verify_checkout = |ws: &Path| -> Result<Git> {
        let git = Git::in_tree(&Tree::load(root, ws)?)?;
        if crate::git::cards::checked_out_branch(&git)?.as_ref() != Some(branch)
            || head(&git, OsStr::new("HEAD"))? != base
        {
            return Err(Error::msg(
                "interrupted run checkout no longer has its starting branch and commit",
            ));
        }
        Ok(git)
    };
    if let Some(work) = &recorded_work {
        verify_checkout(work)?;
    } else {
        let main = Git::in_tree(&Tree::load(root, &id.top)?)?;
        let branch_ref = format!("refs/heads/{branch_name}");
        if crate::git::cards::ref_sha(&main, OsStr::new(&branch_ref))?
            .is_some_and(|tip| tip != base)
        {
            return Err(Error::msg("run branch has moved since setup began"));
        }
    }
    let common = meta.git_common.as_deref().ok_or_else(invalid)?;
    ensure_copy(common, run_id, base)?;
    let ws = prepare_worktree(id, branch_name, base, name, root)?;
    if recorded_work.as_ref().is_some_and(|work| work != &ws) {
        return Err(invalid());
    }
    let git = verify_checkout(&ws)?;
    if !started {
        // Read through the admitted main tree; the run's own refs are left out, so it doesn't
        // matter that the run branch exists by now.
        let main = Git::in_tree(&Tree::load(root, &id.top)?)?;
        write_json_atomic(
            &paths.refs_at_start,
            &RefsAtStart {
                refs: outside_refs(&main, branch, run_id)?,
            },
        )?;
        write_json_atomic(
            &baseline,
            &UntrackedAtStart {
                paths: untracked_files(&git)?,
            },
        )?;
        append_event(
            &paths,
            Event::RunStarted(RunStarted {
                run_id: Some(run_id.clone()),
                base_sha: Some(base.to_owned()),
                branch: Some(branch.clone()),
                ..RunStarted::default()
            }),
        )?;
    }
    if !marked {
        // D20: before the run is launchable, the kind 0.3.0's decoder refuses, so no 0.3.0
        // launcher, `status` or `report` opens a run this version started.
        append_event(
            &paths,
            Event::RequiresLeadhand04(RequiresLeadhand04 {
                run_id: Some(run_id.clone()),
                ..RequiresLeadhand04::default()
            }),
        )?;
    }
    crate::testing::crash_point("after_requires_leadhand_0_4");
    let mut registered = crate::state::read_run_meta(&paths)?;
    registered.workspace = Some(Some(PyStr::from_os(ws.as_os_str())));
    registered.initializing = false;
    write_json_atomic(&paths.run_json, &registered)
}

/// leadhand's own copy of the run's commits, holding the base (`git::copy`): a step of its
/// own, before the worktree exists. `Copy::create` builds the copy aside and publishes it with
/// one rename, so a repeated `start` finds the whole copy and keeps it, or finds none and makes
/// it, removing what an interrupted one left.
fn ensure_copy(common: &Path, run_id: &str, base: &str) -> Result<()> {
    if let Some(copy) = Copy::find(common, run_id)? {
        return if copy.has(base) {
            Ok(())
        } else {
            Err(objects_changed())
        };
    }
    Copy::create(common, run_id, base)?;
    crate::testing::crash_point("after_copy_create");
    Ok(())
}

/// Today's local date as `YYYY-MM-DD` (Python's `date.today().isoformat()`): the real clock,
/// as the Python's.
pub(crate) fn today() -> Result<String> {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (y, m, d) = i64::try_from(secs)
        .ok()
        .and_then(crate::sys::local_date)
        .ok_or_else(|| Error::msg("cannot read today's local date"))?;
    Ok(format!("{y:04}-{m:02}-{d:02}"))
}

/// A fresh run ID: 12 lowercase hex digits from 6 random bytes (`secrets.token_hex(6)`).
fn new_run_id() -> Result<String> {
    use std::io::Read;
    let path = Path::new("/dev/urandom");
    let mut bytes = [0u8; 6];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| Error::io(path, e))?;
    Ok(hex(&bytes))
}

// --------------------------------------------------------------------------
// The command

/// `start --json`: the same information as the text output.
#[derive(Serialize)]
struct StartReport {
    run: PyStr,
    existing: bool,
    note: Option<PyStr>,
}

/// `start` (`engine._cmd_start`): the note, if any, then `run: <dir>` for a new run; with
/// `json`, one JSON object instead.
pub fn command(deck: &OsStr, repo: &OsStr, new: bool, json: bool) -> Result<ExitCode> {
    let started = start(Path::new(deck), Path::new(repo), new)?;
    let mut out = std::io::stdout().lock();
    if json {
        let report = StartReport {
            run: PyStr::from_os(started.run_dir.as_os_str()),
            existing: started.existing,
            note: started.note.as_deref().map(PyStr::from_os),
        };
        writeln!(out, "{}", wire::to_output(&report)?)?;
    } else {
        let mut text = Vec::new();
        if let Some(note) = &started.note {
            text.extend_from_slice(note.as_bytes());
            text.push(b'\n');
        }
        if !started.existing {
            text.extend_from_slice(b"run: ");
            text.extend_from_slice(started.run_dir.as_os_str().as_bytes());
            text.push(b'\n');
        }
        out.write_all(&crate::display::shown_bytes(&text))?;
    }
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_is_the_python_slug() {
        let titles = [
            "Demo deck",
            "  --Retry uploads!! (v2) -- ",
            "",
            "!!!",
            "Caf\u{e9} \u{212a}elvin \u{130}stanbul",
            "a very long title that goes well past the forty character limit",
            "exactly forty characters long title ab-c-",
            "\u{3a3}\u{3a3} ok",
        ];
        // `engine.json`: the reference's `_slug` of each title.
        let theirs: Vec<serde_json::Value> =
            crate::wire::tests::reference_for("engine.json", "slug", &titles);
        for (title, want) in titles.iter().zip(theirs) {
            assert_eq!(slug(title), want.as_str().unwrap(), "{title:?}");
        }
    }

    #[test]
    fn run_ids_are_token_hex_6() {
        let (a, b) = (new_run_id().unwrap(), new_run_id().unwrap());
        assert_ne!(a, b);
        for id in [&a, &b] {
            assert_eq!(id.len(), 12);
            assert!(id.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')));
        }
    }
}
