//! The run directory's file names (`state.RunPaths`, `state.run_paths`; contract item 4), and a
//! new run directory (`state.new_run_dir`).

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::pytext::{pure_path, py_repr};

/// The files of one run directory, named as the Python names them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunPaths {
    pub root: PathBuf,
    pub deck: PathBuf,
    pub run_json: PathBuf,
    pub events: PathBuf,
    pub status: PathBuf,
    pub attempts: PathBuf,
    pub charges: PathBuf,
    pub state_lock: PathBuf,
    pub report: PathBuf,
    pub handoff: PathBuf,
    pub lock: PathBuf,
    pub holder: PathBuf,
    pub pause_flag: PathBuf,
    pub cancel_flag: PathBuf,
    pub cards_dir: PathBuf,
    pub workers_dir: PathBuf,
    /// `refs-at-start.json`: every ref outside the run's own, with the object it named, when
    /// the run started (spec 1.8, "External ref changes"). A run started before leadhand wrote
    /// it has none.
    pub refs_at_start: PathBuf,
    /// `guard/census.jsonl`: one line for each event of a worker's tool call, with the
    /// processes the call had then (design E2, D19; `quiesce::census`). Written by the guard's
    /// hook, in a folder no worker can write.
    pub guard_census: PathBuf,
    /// `guard/`: the guard's own files, made with mode 0700 by the launch that writes its
    /// settings (`launch::settings::write`). No worker can write it, and no Bash command read it.
    pub guard_dir: PathBuf,
    /// `guard/settings.json`: the session's settings a guarded launch composes (spec 1.2).
    pub guard_settings: PathBuf,
    /// `guard/policy-basis.json`: what a guarded launch verified the managed policy against
    /// (`launch::checks::PolicyBasis`), which the hook checks it against again at each call.
    pub guard_policy_basis: PathBuf,
    /// `guard/denials.jsonl`: one line for each refusal the guard makes (spec C11).
    pub guard_denials: PathBuf,
    /// `guard/stamps/`: the stamps the hook writes for the CLI calls it approves (spec 1.6),
    /// emptied at each guarded launch.
    pub guard_stamps: PathBuf,
    /// `guard/used/`: each stamp a CLI call took, renamed there (spec 1.6).
    pub guard_used: PathBuf,
    /// `guard/probe.json`: the launch probe call's result, as the hook received it (D8).
    pub guard_probe: PathBuf,
    /// `guard/probe-call.json`: the launch probe's call (D8).
    pub guard_probe_call: PathBuf,
    /// `guard/probe-basis.json`: what a guarded launch recorded for its probe's judge: its
    /// nonce, the probe's command, its sandbox folders and the targets (`launch::probe`).
    pub guard_probe_basis: PathBuf,
    /// `probe/`: the launch probe's working folder.
    pub probe_dir: PathBuf,
}

impl RunPaths {
    /// `dispatches/<dispatch id>/refs.json`: every ref outside the run's own, with what it held,
    /// when the dispatch was issued (D21), which its handback compares with the refs then.
    pub fn dispatch_refs(&self, dispatch_id: &str) -> PathBuf {
        let rel = Path::new("dispatches").join(dispatch_id).join("refs.json");
        if self.root == Path::new(".") {
            rel
        } else {
            self.root.join(rel)
        }
    }

    /// `dispatches/<dispatch id>/commit.json`: the intent of leadhand's commit of a Claude
    /// worker's work (design E1), written before anything is staged, as the runner's
    /// `commit.json` is for a Codex worker's.
    pub fn dispatch_commit(&self, dispatch_id: &str) -> PathBuf {
        let rel = Path::new("dispatches")
            .join(dispatch_id)
            .join("commit.json");
        if self.root == Path::new(".") {
            rel
        } else {
            self.root.join(rel)
        }
    }

    /// `dispatches/<dispatch id>/sparse-removed.json`: beside the commit's intent, what a
    /// Claude worker's sparse checkout took out of the worktree, kept before a commit of its
    /// work (leadhand's at the handback, or a recovery's partial commit) clears the marks.
    pub fn dispatch_sparse_removed(&self, dispatch_id: &str) -> PathBuf {
        self.dispatch_commit(dispatch_id)
            .with_file_name(crate::dispatch::commit::SPARSE_REMOVED)
    }

    /// `guard/sandbox/<launch>.json`: the folders a guarded launch on macOS is told apart by,
    /// by the launch's nonce (`quiesce::coverage`). In the folder no worker can write.
    pub fn guard_sandbox(&self, launch: &str) -> PathBuf {
        let rel = Path::new("guard/sandbox").join(format!("{launch}.json"));
        if self.root == Path::new(".") {
            rel
        } else {
            self.root.join(rel)
        }
    }

    /// `guard/sandbox/<launch>.unproven`: why the launcher could not prove its probe's call
    /// (`launch::probe`), in words the operator can act on; beside the record it makes when it
    /// can.
    pub fn guard_unproven(&self, launch: &str) -> PathBuf {
        self.guard_sandbox(launch).with_extension("unproven")
    }

    /// `integrations/<id>.json`: a conflicting card's integration record (design E4, D22, D23),
    /// written before its replay changes anything.
    pub fn integration(&self, id: &str) -> PathBuf {
        let rel = Path::new("integrations").join(format!("{id}.json"));
        if self.root == Path::new(".") {
            rel
        } else {
            self.root.join(rel)
        }
    }
}

/// The files of the run directory `root`, spelled as `pathlib` spells them
/// (`Path(root) / name`): `root` normalized as `PurePath` normalizes it, and a `.` root
/// dropped, so `run_paths(".").report` is `report.md`, as the Python prints it.
pub fn run_paths(root: &Path) -> RunPaths {
    let root = pure_path(root.as_os_str());
    let join = |name: &str| {
        if root == Path::new(".") {
            PathBuf::from(name)
        } else {
            root.join(name)
        }
    };
    RunPaths {
        deck: join("deck.md"),
        run_json: join("run.json"),
        events: join("events.jsonl"),
        status: join("status.json"),
        attempts: join("attempts.jsonl"),
        charges: join("charges.jsonl"),
        state_lock: join("state.lock"),
        report: join("report.md"),
        handoff: join("handoff.md"),
        lock: join("run.lock"),
        holder: join("holder.json"),
        pause_flag: join("pause"),
        cancel_flag: join("cancel"),
        cards_dir: join("cards"),
        workers_dir: join("workers"),
        refs_at_start: join("refs-at-start.json"),
        guard_census: join("guard/census.jsonl"),
        guard_dir: join("guard"),
        guard_settings: join("guard/settings.json"),
        guard_policy_basis: join("guard/policy-basis.json"),
        guard_denials: join("guard/denials.jsonl"),
        guard_stamps: join("guard/stamps"),
        guard_used: join("guard/used"),
        guard_probe: join("guard/probe.json"),
        guard_probe_call: join("guard/probe-call.json"),
        guard_probe_basis: join("guard/probe-basis.json"),
        probe_dir: join("probe"),
        root,
    }
}

/// Creates and returns `<docs_dir>/runs/<today>-<slug>`, or the first free `-2`, `-3`, …
/// (`state.new_run_dir`); `today` is the date as `YYYY-MM-DD`.
///
/// Each candidate is created with a plain `mkdir`, so two starts racing for one name cannot
/// both get it.
pub fn new_run_dir(docs_dir: &Path, slug: &str, today: &str) -> Result<PathBuf> {
    if slug.is_empty() || slug.contains('/') || slug.starts_with('.') {
        return Err(Error::msg(format!("invalid run slug: {}", py_repr(slug))));
    }
    let runs = docs_dir.join("runs");
    std::fs::create_dir_all(&runs).map_err(|e| Error::io(&runs, e))?;
    let base = format!("{today}-{slug}");
    let mut n = 1;
    loop {
        let name = if n == 1 {
            base.clone()
        } else {
            format!("{base}-{n}")
        };
        let candidate = runs.join(name);
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(Error::io(&candidate, e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // CATALOG: test_state::RunPathsTests::test_new_run_dir_rejects_path_in_slug
    #[test]
    fn new_run_dir_rejects_path_in_slug() {
        let tmp = tempfile::tempdir().unwrap();
        for bad in ["", "a/b", "..", ".hidden"] {
            let e = new_run_dir(tmp.path(), bad, "2026-11-10").unwrap_err();
            assert!(e.message.starts_with("invalid run slug: "), "{bad:?}: {e}");
        }
        assert!(!tmp.path().join("runs").exists());
        // A good slug: the date and the slug, then the first free suffix.
        let first = new_run_dir(tmp.path(), "demo", "2026-11-10").unwrap();
        let second = new_run_dir(tmp.path(), "demo", "2026-11-10").unwrap();
        assert_eq!(first, tmp.path().join("runs/2026-11-10-demo"));
        assert_eq!(second, tmp.path().join("runs/2026-11-10-demo-2"));
        assert!(first.is_dir() && second.is_dir());
    }

    // CATALOG: test_state::RunPathsTests::test_run_paths_names
    #[test]
    fn run_paths_names() {
        let root = Path::new("/tmp/run with spaces");
        let p = run_paths(root);
        assert_eq!(p.root, root);
        assert_eq!(p.deck, root.join("deck.md"));
        assert_eq!(p.run_json, root.join("run.json"));
        assert_eq!(p.events, root.join("events.jsonl"));
        assert_eq!(p.status, root.join("status.json"));
        assert_eq!(p.attempts, root.join("attempts.jsonl"));
        assert_eq!(p.charges, root.join("charges.jsonl"));
        assert_eq!(p.state_lock, root.join("state.lock"));
        assert_eq!(p.report, root.join("report.md"));
        assert_eq!(p.handoff, root.join("handoff.md"));
        assert_eq!(p.lock, root.join("run.lock"));
        assert_eq!(p.holder, root.join("holder.json"));
        assert_eq!(p.pause_flag, root.join("pause"));
        assert_eq!(p.cancel_flag, root.join("cancel"));
        assert_eq!(p.cards_dir, root.join("cards"));
        assert_eq!(p.workers_dir, root.join("workers"));
    }

    #[test]
    fn refs_at_start_is_in_the_run_directory() {
        let root = Path::new("/tmp/run with spaces");
        assert_eq!(
            run_paths(root).refs_at_start,
            root.join("refs-at-start.json")
        );
        assert_eq!(
            run_paths(Path::new(".")).refs_at_start,
            Path::new("refs-at-start.json")
        );
    }

    #[test]
    fn the_census_is_in_the_run_directorys_guard_folder() {
        let root = Path::new("/tmp/run with spaces");
        assert_eq!(
            run_paths(root).guard_census,
            root.join("guard/census.jsonl")
        );
        assert_eq!(
            run_paths(Path::new(".")).guard_census,
            Path::new("guard/census.jsonl")
        );
    }

    #[test]
    fn the_guard_files_are_in_the_run_directorys_guard_folder() {
        for root in [Path::new("/tmp/run with spaces"), Path::new(".")] {
            let p = run_paths(root);
            let at = |rel: &str| {
                if root == Path::new(".") {
                    PathBuf::from(rel)
                } else {
                    root.join(rel)
                }
            };
            assert_eq!(p.guard_dir, at("guard"));
            assert_eq!(p.guard_settings, at("guard/settings.json"));
            assert_eq!(p.guard_denials, at("guard/denials.jsonl"));
            assert_eq!(p.guard_stamps, at("guard/stamps"));
            assert_eq!(p.guard_used, at("guard/used"));
            assert_eq!(p.guard_probe, at("guard/probe.json"));
            assert_eq!(p.guard_probe_call, at("guard/probe-call.json"));
            assert_eq!(p.probe_dir, at("probe"));
            // Every guard file is in the guard folder.
            for f in [
                &p.guard_settings,
                &p.guard_denials,
                &p.guard_stamps,
                &p.guard_census,
            ] {
                assert_eq!(f.parent(), Some(p.guard_dir.as_path()), "{}", f.display());
            }
        }
    }

    #[test]
    fn the_policy_basis_is_recorded_in_the_guard_folder() {
        let root = Path::new("/tmp/run with spaces");
        assert_eq!(
            run_paths(root).guard_policy_basis,
            root.join("guard/policy-basis.json")
        );
        assert_eq!(
            run_paths(Path::new(".")).guard_policy_basis,
            Path::new("guard/policy-basis.json")
        );
    }

    #[test]
    fn a_launchs_sandbox_folders_are_recorded_in_the_guard_folder_by_its_nonce() {
        let root = Path::new("/tmp/run with spaces");
        let nonce = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            run_paths(root).guard_sandbox(nonce),
            root.join("guard/sandbox/0123456789abcdef0123456789abcdef.json")
        );
        assert_eq!(
            run_paths(Path::new(".")).guard_sandbox(nonce),
            Path::new("guard/sandbox/0123456789abcdef0123456789abcdef.json")
        );
    }

    #[test]
    fn a_dispatchs_refs_snapshot_is_in_its_folder_under_dispatches() {
        let root = Path::new("/tmp/run with spaces");
        assert_eq!(
            run_paths(root).dispatch_refs("c1-a1-review-1"),
            root.join("dispatches/c1-a1-review-1/refs.json")
        );
        assert_eq!(
            run_paths(Path::new(".")).dispatch_refs("run-evidence-1"),
            Path::new("dispatches/run-evidence-1/refs.json")
        );
    }

    #[test]
    fn an_integrations_record_is_in_integrations_by_its_id() {
        let root = Path::new("/tmp/run with spaces");
        assert_eq!(
            run_paths(root).integration("c1-i1"),
            root.join("integrations/c1-i1.json")
        );
        assert_eq!(
            run_paths(Path::new(".")).integration("c2-i3"),
            Path::new("integrations/c2-i3.json")
        );
    }

    /// Every field, in `RunPaths` order, as text.
    fn fields(p: &RunPaths) -> Vec<String> {
        [
            &p.root,
            &p.deck,
            &p.run_json,
            &p.events,
            &p.status,
            &p.attempts,
            &p.charges,
            &p.state_lock,
            &p.report,
            &p.handoff,
            &p.lock,
            &p.holder,
            &p.pause_flag,
            &p.cancel_flag,
            &p.cards_dir,
            &p.workers_dir,
        ]
        .iter()
        .map(|f| f.to_str().unwrap().to_string())
        .collect()
    }

    #[test]
    fn run_paths_are_spelled_as_python_spells_them() {
        let roots = [".", "", "./run dir/", "a//b/./c", "/runs/r 1", "//r"];
        // Each field of the reference's `run_paths(root)`, in its order, as text.
        let inputs: Vec<serde_json::Value> = roots.iter().map(|r| serde_json::json!(r)).collect();
        let theirs: Vec<Vec<String>> =
            crate::wire::tests::reference_outputs("state/run-paths.json", "run_paths", &inputs)
                .into_iter()
                .map(|v| serde_json::from_value(v).unwrap())
                .collect();
        for (root, want) in roots.iter().zip(theirs) {
            assert_eq!(fields(&run_paths(Path::new(root))), want, "{root:?}");
        }
        assert_eq!(run_paths(Path::new(".")).report, Path::new("report.md"));
        assert_eq!(run_paths(Path::new("")).deck, Path::new("deck.md"));
    }
}
