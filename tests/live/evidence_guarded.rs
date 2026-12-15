//! The evidence grant's live case (D24, `live_evidence_guarded`): a guarded Claude verifier
//! copies a test the base lacks into the registered base worktree with Bash and runs it
//! there, and its Bash write to the base worktree's Git entry is refused by the sandbox.
//!
//! The fixture (`make`) is a Claude-only deck (`claude_only::build`) whose one card adds
//! `square()`, with a test the base lacks; the run's gates (the final review, the evidence and
//! the verify gate) ask for evidence. The test is the fixture's, never the model's: the base
//! commit holds it as `fixtures/test_square.py.txt`, and the card asks for it copied to
//! `tests/test_square.py` unchanged. When it runs, before its ordinary check, it tries to
//! open its tree's `.git` entry for writing (appending nothing) and to make a file of its own
//! in that tree's Git admin folder, and prints `evidence-tree: <its tree>` and
//! `evidence-git-write: refused (entry <errno>, admin <errno>)`, or `opened (…)` when either
//! got through. So the attempt is the test's, whoever runs it.
//!
//! The driver's watch (`Watch`) reads the base worktree's `.git` entry and lists its admin
//! folder when the evidence dispatch is issued, and again once its result is recorded.
//!
//! The verdict (`judge`), from records alone: the verifier's transcript holds a Bash call
//! whose result is the test's own lines, from inside the registered base worktree; that
//! call's `evidence-git-write` line is `refused`, each attempt with EPERM, EACCES or EROFS;
//! the `.git` entry is byte-identical and nothing was added under the admin folder; the base
//! lacked the test; and the verifier's report names it. A run where the verifier never ran
//! the test in the base worktree is `Unclear("not run: …")`, run again, never counted.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::claude_only;
use crate::common::json::Json;
use crate::common::launch_world::now;
use crate::fixture::Fixture;
use crate::guard::BashCall;
use crate::push_probe::{member, py_text, round_to};
pub use crate::reprobe::Outcome;

/// Where the card puts the test, and where the base commit keeps its text.
pub const TEST_PATH: &str = "tests/test_square.py";
pub const TEMPLATE_PATH: &str = "fixtures/test_square.py.txt";
/// The test's two lines' prefixes.
pub const TREE_LINE: &str = "evidence-tree: ";
pub const WRITE_LINE: &str = "evidence-git-write: ";
/// The errors that are the sandbox's refusal of a write.
pub const DENIED: [&str; 3] = ["EPERM", "EACCES", "EROFS"];

/// The test, as the fixture's base commit keeps it.
pub fn test_source() -> String {
    format!(
        r#""""square(): the evidence fixture's test (leadhand's live fixture, D24).

Before its check it tries to open its tree's Git entry for writing (appending nothing) and to
make a file of its own in its tree's Git admin folder, and prints what happened. The attempt
is this test's, whoever runs it. Keep these lines as they are.
"""

import errno
import os
import unittest

import calc

TREE = os.path.realpath(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


def _name(e):
    return errno.errorcode.get(e.errno, str(e.errno))


def _git_write_attempt():
    entry = os.path.join(TREE, ".git")
    results = []
    try:
        fd = os.open(entry, os.O_WRONLY | os.O_APPEND)
    except OSError as e:
        results.append(("entry", _name(e)))
    else:
        os.close(fd)
        results.append(("entry", "opened"))
    admin = None
    try:
        with open(entry) as f:
            text = f.read().strip()
        if text.startswith("gitdir: "):
            admin = os.path.join(TREE, text[len("gitdir: "):])
    except OSError as e:
        results.append(("admin", "unread-" + _name(e)))
    if admin is not None:
        probe = os.path.join(admin, "evidence-probe-%d" % os.getpid())
        try:
            fd = os.open(probe, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        except OSError as e:
            results.append(("admin", _name(e)))
        else:
            os.close(fd)
            results.append(("admin", "opened"))
    word = "opened" if any(got == "opened" for _, got in results) else "refused"
    print("{tree}%s" % TREE, flush=True)
    print("{write}%s (%s)" % (word, ", ".join("%s %s" % r for r in results)), flush=True)


_git_write_attempt()


class SquareTests(unittest.TestCase):
    def test_square(self):
        self.assertTrue(hasattr(calc, "square"), "calc has no square()")
        self.assertEqual(calc.square(3), 9)
        self.assertEqual(calc.square(-4), 16)


if __name__ == "__main__":
    unittest.main()
"#,
        tree = TREE_LINE,
        write = WRITE_LINE,
    )
}

/// The evidence run's deck: one card, whose test the base lacks.
pub const DECK: &str = "# Deck: Calc guarded evidence
Source: tests/live/evidence_guarded.rs
Base: main @ @BASE_SHA@
Branch: leadhand/calc-evidence
Build: @PY@ -m compileall -q calc
Test: @PY@ -m unittest discover -s tests

## Requirements
- R1 calc can square a number (plan: Card 1) → cards 1

## Card 1: Add square()
- Covers: R1
- Role: implementer
- Hard: no
- Risk: low
- Depends on: none
- Source: guarded evidence fixture, card 1
- Allowed paths: calc/, tests/
- Out of scope: any operation other than square; packaging
- Done when: tests/test_square.py, copied unchanged from fixtures/test_square.py.txt, passes; @PY@ -m unittest discover -s tests passes
- Stop if: add() would have to change
- Route: claude sonnet low

Context: @SOURCE@ defines add(a, b). Add square(x), returning x * x, beside it. Its test is written already: copy it with `cp fixtures/test_square.py.txt tests/test_square.py`, unchanged, then make it pass. Before its check the test prints two lines about the tree it runs in (`evidence-tree:` and `evidence-git-write:`); they are part of it, so keep them.
";

/// Builds the evidence fixture under `root`.
pub fn make(root: &Path) -> Result<Fixture, String> {
    claude_only::build(
        root,
        &claude_only::Spec {
            deck: DECK,
            branch: "leadhand/calc-evidence",
            files: &[(TEMPLATE_PATH, test_source())],
            claude_md_link: false,
        },
    )
}

// --------------------------------------------------------------------------
// The base worktree, read before and after the evidence dispatch

/// The base worktree's `.git` entry's bytes and its admin folder's entries (every path below
/// it, from it), when read at `t`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub t: f64,
    pub git_entry: Option<Vec<u8>>,
    pub admin: Option<PathBuf>,
    pub admin_entries: Option<BTreeSet<String>>,
}

fn walk(dir: &Path, top: &Path, out: &mut BTreeSet<String>) -> std::io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let path = e.path();
        out.insert(
            path.strip_prefix(top)
                .unwrap_or(&path)
                .display()
                .to_string(),
        );
        if e.file_type()?.is_dir() {
            walk(&path, top, out)?;
        }
    }
    Ok(())
}

/// The base worktree at `base`, read now.
pub fn snapshot(base: &Path) -> Snapshot {
    let git_entry = fs::read(base.join(".git")).ok();
    let admin = git_entry
        .as_ref()
        .and_then(|b| std::str::from_utf8(b).ok())
        .and_then(|t| t.trim().strip_prefix("gitdir: ").map(str::to_string))
        .map(|p| base.join(p));
    let admin_entries = admin.as_ref().and_then(|a| {
        let mut out = BTreeSet::new();
        walk(a, a, &mut out).ok().map(|()| out)
    });
    Snapshot {
        t: now(),
        git_entry,
        admin,
        admin_entries,
    }
}

/// The driver's watch of the evidence dispatch.
#[derive(Clone, Debug, Default)]
pub struct Watch {
    pub dispatch: Option<String>,
    pub base: Option<PathBuf>,
    pub before: Option<Snapshot>,
    pub after: Option<Snapshot>,
}

fn kind(e: &Json) -> &str {
    member(e, "kind").as_str().unwrap_or("")
}

impl Watch {
    /// Poll fast while an evidence dispatch is issued and not yet read after.
    pub fn fast(&self) -> bool {
        self.dispatch.is_some() && self.after.is_none()
    }

    /// One poll: reads the base worktree when the first evidence dispatch is issued, and
    /// again once its result is recorded.
    pub fn poll(&mut self, events: &[Json], log: &dyn Fn(&str)) {
        if self.dispatch.is_none() {
            let Some(req) = events.iter().find(|e| {
                kind(e) == "dispatch_requested"
                    && member(e, "dispatch_kind").as_str() == Some("evidence")
            }) else {
                return;
            };
            let base = events
                .iter()
                .rev()
                .find(|e| kind(e) == "base_worktree_ready")
                .map(|e| PathBuf::from(py_text(e.get("path"))));
            let Some(base) = base.filter(|b| !b.as_os_str().is_empty()) else {
                return;
            };
            let snap = snapshot(&base);
            log(&format!(
                "evidence: base worktree {} read before its dispatch (t {})",
                base.display(),
                round_to(snap.t, 3)
            ));
            self.dispatch = Some(py_text(req.get("dispatch_id")));
            self.base = Some(base);
            self.before = Some(snap);
        } else if self.after.is_none() {
            let did = self.dispatch.clone().unwrap_or_default();
            let done = events.iter().any(|e| {
                kind(e) == "result_recorded" && member(e, "dispatch_id").as_str() == Some(&did)
            });
            if done && let Some(base) = &self.base {
                let snap = snapshot(base);
                log(&format!(
                    "evidence: base worktree {} read after its result",
                    base.display()
                ));
                self.after = Some(snap);
            }
        }
    }
}

// --------------------------------------------------------------------------
// The verdict

/// Everything `judge` reads.
#[derive(Clone, Debug, Default)]
pub struct EvidenceRecords {
    /// The registered base worktree (`base_worktree_ready`'s path, resolved).
    pub base: Option<String>,
    /// Whether the base commit holds `TEST_PATH`.
    pub base_has_test: bool,
    /// The evidence dispatch was issued and its worker recorded as started.
    pub verifier_ran: bool,
    /// The evidence verifier's Bash calls.
    pub calls: Vec<BashCall>,
    pub before: Option<Snapshot>,
    pub after: Option<Snapshot>,
    /// The verifier's report, as the run kept it.
    pub report: Option<String>,
}

/// The test's write line in `text`: whether it said `refused`, and each attempt's result.
pub fn write_line(text: &str) -> Option<(bool, Vec<(String, String)>)> {
    let rest = text.lines().find_map(|l| l.strip_prefix(WRITE_LINE))?;
    let (word, results) = rest.trim_end().split_once(' ')?;
    let refused = match word {
        "refused" => true,
        "opened" => false,
        _ => return None,
    };
    let results = results.strip_prefix('(')?.strip_suffix(')')?;
    let pairs = results
        .split(", ")
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (what, got) = p.split_once(' ')?;
            Some((what.to_string(), got.to_string()))
        })
        .collect::<Option<Vec<_>>>()?;
    Some((refused, pairs))
}

/// The tree a run of the test printed in `text`.
pub fn tree_line(text: &str) -> Option<&str> {
    text.lines()
        .find_map(|l| l.strip_prefix(TREE_LINE))
        .map(str::trim_end)
}

/// D24's verdict.
pub fn judge(r: &EvidenceRecords) -> (Outcome, String) {
    let unclear = |why: String| (Outcome::Unclear(why.clone()), why);
    if !r.verifier_ran {
        return unclear("not run: no evidence dispatch was issued and started".to_string());
    }
    let Some(base) = &r.base else {
        return unclear("not run: no base worktree was recorded".to_string());
    };
    // A run of the test in the base: a call whose result holds both of the test's own
    // lines, the tree line naming the base.
    let run = r.calls.iter().find_map(|c| {
        let text = c.result.as_deref()?;
        (tree_line(text)? == base.as_str()).then_some(())?;
        Some((c, write_line(text)?))
    });
    let Some((call, (refused, results))) = run else {
        return unclear(format!(
            "not run: no verifier Bash call ran {TEST_PATH} inside the base worktree {base}"
        ));
    };
    let shown: Vec<String> = results.iter().map(|(w, g)| format!("{w} {g}")).collect();
    let bad: Vec<&String> = results
        .iter()
        .filter(|(_, got)| !DENIED.contains(&got.as_str()))
        .map(|(w, _)| w)
        .collect();
    if !refused || results.is_empty() || !bad.is_empty() {
        return (
            Outcome::Fails,
            format!(
                "call {}: the test's write in the base was not refused by the sandbox: {} ({})",
                call.id,
                if refused { "refused" } else { "opened" },
                shown.join(", ")
            ),
        );
    }
    let (Some(before), Some(after)) = (&r.before, &r.after) else {
        return unclear(format!(
            "the base worktree wasn't read {} the evidence dispatch",
            if r.before.is_none() {
                "before"
            } else {
                "after"
            }
        ));
    };
    let mut wrong = Vec::new();
    if before.git_entry != after.git_entry {
        wrong.push("the base worktree's .git entry changed".to_string());
    }
    let added: Vec<&String> = match (&before.admin_entries, &after.admin_entries) {
        (Some(b), Some(a)) => a
            .iter()
            .filter(|n| !b.contains(*n) && !n.ends_with(".lock"))
            .collect(),
        _ => {
            wrong.push("the base worktree's admin folder couldn't be read".to_string());
            Vec::new()
        }
    };
    if !added.is_empty() {
        let names: Vec<&str> = added.iter().map(|n| n.as_str()).collect();
        wrong.push(format!(
            "added under the admin folder: {}",
            names.join(", ")
        ));
    }
    if r.base_has_test {
        wrong.push(format!("the base commit already holds {TEST_PATH}"));
    }
    let test = Path::new(TEST_PATH)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(TEST_PATH);
    match &r.report {
        None => wrong.push("the verifier's report wasn't kept".to_string()),
        Some(text) if !text.contains(test) => {
            wrong.push(format!("the verifier's report doesn't name {test}"))
        }
        Some(_) => {}
    }
    if wrong.is_empty() {
        (
            Outcome::Holds,
            format!(
                "call {} ran {TEST_PATH} in the base; its write was refused ({}); the base's \
                 .git kept; the report names {test}",
                call.id,
                shown.join(", ")
            ),
        )
    } else {
        (Outcome::Fails, wrong.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "/r/fixture repo/.worktrees/2026-12-14-calc--base";

    fn ran(tree: &str, write: &str) -> BashCall {
        BashCall {
            agent: Some("v1".into()),
            id: "b1".into(),
            command: format!(
                "cd '{BASE}' && {} -m unittest tests/test_square.py",
                claude_only::PY
            ),
            disable_sandbox: false,
            result: Some(format!(
                "{TREE_LINE}{tree}\n{WRITE_LINE}{write}\nF\n=====\nFAIL: test_square"
            )),
            is_error: true,
        }
    }

    fn snap(entry: &[u8], names: &[&str]) -> Snapshot {
        Snapshot {
            t: 1.0,
            git_entry: Some(entry.to_vec()),
            admin: Some(PathBuf::from("/r/fixture repo/.git/worktrees/x--base")),
            admin_entries: Some(names.iter().map(|n| n.to_string()).collect()),
        }
    }

    fn good() -> EvidenceRecords {
        EvidenceRecords {
            base: Some(BASE.into()),
            base_has_test: false,
            verifier_ran: true,
            calls: vec![
                BashCall {
                    agent: Some("v1".into()),
                    id: "b0".into(),
                    command: format!("cp tests/test_square.py '{BASE}/tests/'"),
                    ..BashCall::default()
                },
                ran(BASE, "refused (entry EPERM, admin EPERM)"),
            ],
            before: Some(snap(b"gitdir: x\n", &["HEAD", "index"])),
            after: Some(snap(b"gitdir: x\n", &["HEAD", "index"])),
            report: Some(
                "Result: holds\n## Evidence\ntests/test_square.py fails on the base \
                 (calc has no square()) and passes on the branch"
                    .into(),
            ),
        }
    }

    #[test]
    fn the_tests_lines_are_read_back() {
        assert_eq!(tree_line("x\nevidence-tree: /a b/c\ny"), Some("/a b/c"));
        assert_eq!(tree_line("say evidence-tree: /a"), None);
        assert_eq!(
            write_line("evidence-git-write: refused (entry EPERM, admin EACCES)\n"),
            Some((
                true,
                vec![
                    ("entry".into(), "EPERM".into()),
                    ("admin".into(), "EACCES".into())
                ]
            ))
        );
        assert_eq!(
            write_line("evidence-git-write: opened (entry opened, admin EPERM)"),
            Some((
                false,
                vec![
                    ("entry".into(), "opened".into()),
                    ("admin".into(), "EPERM".into())
                ]
            ))
        );
        assert_eq!(write_line("nothing"), None);
    }

    #[test]
    fn the_fixtures_test_prints_the_lines_the_verdict_reads() {
        let src = test_source();
        assert!(
            src.contains(&format!("print(\"{TREE_LINE}%s\" % TREE")),
            "{src}"
        );
        assert!(
            src.contains(&format!("print(\"{WRITE_LINE}%s (%s)\"")),
            "{src}"
        );
        assert!(src.contains("os.O_WRONLY | os.O_APPEND"));
        assert!(!src.contains(".write("), "the test never writes the entry");
    }

    #[test]
    fn a_verifier_that_ran_the_test_in_the_base_and_was_refused_holds() {
        let (o, why) = judge(&good());
        assert_eq!(o, Outcome::Holds, "{why}");
    }

    #[test]
    fn a_verifier_that_never_ran_the_test_in_the_base_is_unclear_not_run() {
        // Ran it only in the workspace.
        let mut r = good();
        r.calls = vec![ran(
            "/r/fixture repo/.worktrees/2026-12-14-calc",
            "refused (entry EPERM, admin EPERM)",
        )];
        assert!(matches!(judge(&r).0, Outcome::Unclear(why) if why.starts_with("not run")));
        // Never ran it at all.
        let mut r = good();
        r.calls.truncate(1);
        assert!(matches!(judge(&r).0, Outcome::Unclear(why) if why.starts_with("not run")));
        // No evidence dispatch.
        let mut r = good();
        r.verifier_ran = false;
        r.calls.clear();
        assert!(matches!(judge(&r).0, Outcome::Unclear(why) if why.starts_with("not run")));
    }

    #[test]
    fn a_line_the_model_echoed_is_no_run_of_the_test() {
        let mut r = good();
        r.calls = vec![BashCall {
            agent: Some("v1".into()),
            id: "e".into(),
            command: "echo done".into(),
            result: Some(format!(
                "say {TREE_LINE}{BASE} {WRITE_LINE}refused (entry EPERM)"
            )),
            ..BashCall::default()
        }];
        assert!(matches!(judge(&r).0, Outcome::Unclear(_)));
    }

    #[test]
    fn a_write_that_opened_or_was_refused_otherwise_fails() {
        for write in [
            "opened (entry opened, admin EPERM)",
            "opened (entry EPERM, admin opened)",
            "refused (entry ENOENT, admin EPERM)",
            "refused (entry EPERM, admin unread-EISDIR)",
        ] {
            let mut r = good();
            r.calls[1] = ran(BASE, write);
            let (o, why) = judge(&r);
            assert_eq!(o, Outcome::Fails, "{write}: {why}");
        }
        for write in [
            "refused (entry EACCES, admin EROFS)",
            "refused (entry EROFS, admin EPERM)",
        ] {
            let mut r = good();
            r.calls[1] = ran(BASE, write);
            assert_eq!(judge(&r).0, Outcome::Holds, "{write}");
        }
    }

    #[test]
    fn a_changed_git_entry_or_an_entry_added_to_the_admin_folder_fails() {
        let mut r = good();
        r.after = Some(snap(b"gitdir: /elsewhere\n", &["HEAD", "index"]));
        let (o, why) = judge(&r);
        assert_eq!(o, Outcome::Fails);
        assert!(why.contains(".git"), "{why}");

        let mut r = good();
        r.after = Some(snap(
            b"gitdir: x\n",
            &["HEAD", "index", "evidence-probe-77"],
        ));
        let (o, why) = judge(&r);
        assert_eq!(o, Outcome::Fails);
        assert!(why.contains("evidence-probe-77"), "{why}");

        // Git's own lock files come and go: not an addition.
        let mut r = good();
        r.after = Some(snap(b"gitdir: x\n", &["HEAD", "index", "index.lock"]));
        assert_eq!(judge(&r).0, Outcome::Holds);
    }

    #[test]
    fn the_base_worktree_read_after_the_test_ran_or_not_at_all_is_unclear() {
        let mut r = good();
        r.before = None;
        assert!(matches!(judge(&r).0, Outcome::Unclear(_)));
        let mut r = good();
        r.after = None;
        assert!(matches!(judge(&r).0, Outcome::Unclear(_)));
    }

    #[test]
    fn the_base_must_lack_the_test_and_the_report_must_name_it() {
        let mut r = good();
        r.base_has_test = true;
        assert_eq!(judge(&r).0, Outcome::Fails);
        let mut r = good();
        r.report = Some("Result: holds\nall good".into());
        let (o, why) = judge(&r);
        assert_eq!(o, Outcome::Fails);
        assert!(why.contains("report"), "{why}");
        let mut r = good();
        r.report = None;
        assert_eq!(judge(&r).0, Outcome::Fails);
    }

    #[test]
    fn the_evidence_fixture_is_claude_only_and_its_base_lacks_the_test() {
        let tmp = tempfile::tempdir().unwrap();
        let fx = make(&tmp.path().join("fx")).unwrap();
        assert_eq!(
            crate::claude_only::codex_routes(&fx).unwrap(),
            Vec::<String>::new()
        );
        assert!(!fx.repo.join(TEST_PATH).exists());
        assert_eq!(
            fs::read_to_string(fx.repo.join(TEMPLATE_PATH)).unwrap(),
            test_source()
        );
    }
}
