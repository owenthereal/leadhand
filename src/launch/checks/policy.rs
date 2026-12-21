//! The managed policy (`policy_problem`, spec 1.7, C40): every managed source Claude Code reads
//! on this platform, as the parent module's doc describes them, checked against the session's
//! Claude Code folder and the trusted list's grants (`PolicyBasis`). A guarded launch records
//! the basis it checked in `guard/policy-basis.json`, and the run guard's hook checks the
//! policy again against that record at every call (`basis_problem`), never against an
//! environment of its own.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::Var;
use crate::error::{Error, Result};
use crate::launch::settings::{Grants, denied_grant};
use crate::launch::trusted::{Trusted, claude_dir_in, home_in, shown};
use crate::state::RunPaths;
use crate::testing;
use crate::wire::{self, PyStr};

/// The cached policies a server delivers, in Claude Code's folder.
const SERVER_CACHES: [&str; 2] = ["remote-settings.json", "policy-limits.json"];
/// The MDM profile's file, in macOS's managed preferences folder or a user's folder there.
const MDM_PROFILE: &str = "com.anthropic.claudecode.plist";

/// Where this platform keeps the managed policy: the system folder of the managed settings
/// files and the managed MCP configuration, and macOS's managed preferences folder.
#[derive(Clone, Debug)]
pub(crate) struct ManagedPlaces {
    pub folder: PathBuf,
    pub preferences: Option<PathBuf>,
}

impl ManagedPlaces {
    /// This platform's, or a testing build's `LEADHAND_TEST_MANAGED_DIR`'s.
    pub(crate) fn here() -> ManagedPlaces {
        if let Some(dir) = testing::managed_dir() {
            ManagedPlaces {
                folder: dir.join("ClaudeCode"),
                preferences: Some(dir.join("Managed Preferences")),
            }
        } else if cfg!(target_os = "macos") {
            ManagedPlaces {
                folder: "/Library/Application Support/ClaudeCode".into(),
                preferences: Some("/Library/Managed Preferences".into()),
            }
        } else {
            ManagedPlaces {
                folder: "/etc/claude-code".into(),
                preferences: None,
            }
        }
    }
}

/// What the managed policy is checked against: Claude Code's folder, where a server's cached
/// policy is kept, and the trusted list's grants, which no managed denial may take away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PolicyBasis {
    /// Claude Code's folder as the session has it: `CLAUDE_CONFIG_DIR`, else `~/.claude`.
    pub claude_dir: PathBuf,
    pub grants: Grants,
}

/// A `PolicyBasis` as `guard/policy-basis.json` holds it, each path's bytes as text.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    claude_dir: PyStr,
    home: PyStr,
    workspace: PyStr,
    grants: Vec<PyStr>,
}

impl PolicyBasis {
    /// The basis of a session with the trusted list `t` and the environment `env`.
    pub(crate) fn of(t: &Trusted, env: Var) -> Result<PolicyBasis> {
        Ok(PolicyBasis {
            claude_dir: claude_dir_in(env, &home_in(env)?)?,
            grants: Grants::of(t),
        })
    }

    /// Records the basis in `guard/policy-basis.json`, atomically, readable by the owner alone.
    pub(crate) fn write(&self, paths: &RunPaths) -> Result<()> {
        let text = |p: &Path| PyStr::from_os(p.as_os_str());
        let record = Record {
            claude_dir: text(&self.claude_dir),
            home: text(&self.grants.home),
            workspace: text(&self.grants.workspace),
            grants: self.grants.roots.iter().map(|p| text(p)).collect(),
        };
        let mut data = wire::to_pretty(&record)?.into_bytes();
        data.push(b'\n');
        crate::store::write_file_atomic_mode(&paths.guard_policy_basis, &data, 0o600)
    }

    /// The basis a guarded launch recorded in `guard/policy-basis.json`. A record that is
    /// missing, can't be read, or isn't one a launch writes (every path absolute, a grant at
    /// least) is an error.
    pub(crate) fn read(paths: &RunPaths) -> Result<PolicyBasis> {
        let file = &paths.guard_policy_basis;
        let bytes = std::fs::read(file).map_err(|e| Error::io(file, e))?;
        let bad = |why: String| Error::msg(format!("{}: {why}", shown(file)));
        let record: Record = serde_json::from_slice(&bytes)
            .map_err(|e| bad(format!("it isn't the launch's record ({e})")))?;
        let place = |text: &PyStr| -> Result<PathBuf> {
            let path = PathBuf::from(text.to_os().map_err(|e| bad(e.message))?);
            if path.is_absolute() {
                Ok(path)
            } else {
                Err(bad(format!("{} is not an absolute path", shown(&path))))
            }
        };
        let roots = record
            .grants
            .iter()
            .map(place)
            .collect::<Result<Vec<_>>>()?;
        if roots.is_empty() {
            return Err(bad("it names no folder the run's workers must write".into()));
        }
        Ok(PolicyBasis {
            claude_dir: place(&record.claude_dir)?,
            grants: Grants {
                roots,
                workspace: place(&record.workspace)?,
                home: place(&record.home)?,
            },
        })
    }
}

/// The start of every reason the managed policy can't be verified.
fn cannot_verify(what: &str) -> String {
    format!("leadhand can't verify the managed policy: {what}")
}

/// Why the managed policy can't be verified for a session with the trusted list `t` and the
/// environment `env`, read from every managed source of this platform; `None` when it can.
pub fn policy_problem(t: &Trusted, env: Var) -> Option<String> {
    policy_problem_at(t, env, &ManagedPlaces::here())
}

/// `policy_problem`, with the managed sources in `places`.
pub(crate) fn policy_problem_at(t: &Trusted, env: Var, places: &ManagedPlaces) -> Option<String> {
    match PolicyBasis::of(t, env) {
        Ok(basis) => basis_problem_at(&basis, places),
        Err(e) => Some(cannot_verify(&e.message)),
    }
}

/// Why the managed policy can't be verified against `basis`, read from every managed source of
/// this platform; `None` when it can. The run guard's hook asks it at every call, of the basis
/// its launch recorded.
pub(crate) fn basis_problem(basis: &PolicyBasis) -> Option<String> {
    basis_problem_at(basis, &ManagedPlaces::here())
}

/// `basis_problem`, with the managed sources in `places`.
fn basis_problem_at(basis: &PolicyBasis, places: &ManagedPlaces) -> Option<String> {
    let found = |what: String| Some(cannot_verify(&what));
    // What a server delivered, kept in Claude Code's folder.
    let claude = &basis.claude_dir;
    for name in SERVER_CACHES {
        let path = claude.join(name);
        match present(&path) {
            Ok(false) => {}
            Ok(true) => {
                return found(format!(
                    "{} holds a policy a server delivered, which can change while a session \
                     runs",
                    shown(&path)
                ));
            }
            Err(why) => return found(why),
        }
    }
    // An MDM profile, computer-wide or a user's: at the top, or in a folder there (a link to
    // one included). The plain files beside the users' folders hold none.
    if let Some(prefs) = &places.preferences {
        let mut profiles = vec![prefs.join(MDM_PROFILE)];
        match std::fs::read_dir(prefs) {
            Ok(entries) => {
                for entry in entries {
                    let path = match entry {
                        Ok(entry) => entry.path(),
                        Err(e) => return found(format!("{} can't be listed: {e}", shown(prefs))),
                    };
                    match std::fs::metadata(&path) {
                        Ok(meta) if meta.is_dir() => profiles.push(path.join(MDM_PROFILE)),
                        Ok(_) => {}
                        Err(e) => {
                            return found(format!("{} can't be checked: {e}", shown(&path)));
                        }
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return found(format!("{} can't be listed: {e}", shown(prefs))),
        }
        for path in profiles {
            match present(&path) {
                Ok(false) => {}
                Ok(true) => {
                    return found(format!(
                        "{} is an MDM profile of Claude Code's managed settings, which leadhand \
                         can't read",
                        shown(&path)
                    ));
                }
                Err(why) => return found(why),
            }
        }
    }
    let mcp = places.folder.join("managed-mcp.json");
    match present(&mcp) {
        Ok(false) => {}
        Ok(true) => {
            return found(format!(
                "{} is a managed MCP configuration, whose servers run outside the session's \
                 sandbox",
                shown(&mcp)
            ));
        }
        Err(why) => return found(why),
    }
    let documents = match managed_documents(&places.folder) {
        Ok(documents) => documents,
        Err(why) => return found(why),
    };
    for (path, doc) in &documents {
        if let Some(why) = document_problem(&basis.grants, doc) {
            return found(format!("{} {why}", shown(path)));
        }
    }
    None
}

/// Whether something is at `path` (a link counts, whatever it points at); the reason as text
/// when that can't be told.
fn present(path: &Path) -> std::result::Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("{} can't be checked: {e}", shown(path))),
    }
}

/// A managed settings file, and the object it holds.
pub(super) type Document = (PathBuf, Map<String, Value>);

/// The managed settings files in `folder`, in the order Claude Code merges them:
/// `managed-settings.json`, then each `managed-settings.d/*.json` that isn't hidden, by name.
/// Each must be a JSON object (an empty file is `{}`); the reason as text when one isn't, or
/// can't be read.
pub(super) fn managed_documents(folder: &Path) -> std::result::Result<Vec<Document>, String> {
    let mut files = Vec::new();
    let main = folder.join("managed-settings.json");
    if present(&main)? {
        files.push(main);
    }
    let drop_ins = folder.join("managed-settings.d");
    if present(&drop_ins)? {
        let cannot = |e: std::io::Error| format!("{} can't be listed: {e}", shown(&drop_ins));
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&drop_ins).map_err(cannot)? {
            let name = entry.map_err(cannot)?.file_name();
            let bytes = name.as_encoded_bytes();
            if !bytes.starts_with(b".") && bytes.ends_with(b".json") {
                names.push(name);
            }
        }
        names.sort_by(|a, b| a.as_encoded_bytes().cmp(b.as_encoded_bytes()));
        files.extend(names.into_iter().map(|name| drop_ins.join(name)));
    }
    let mut out = Vec::new();
    for path in files {
        let bytes =
            std::fs::read(&path).map_err(|e| format!("{} can't be read: {e}", shown(&path)))?;
        if bytes.is_empty() {
            out.push((path, Map::new()));
            continue;
        }
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(doc)) => out.push((path, doc)),
            Ok(_) => return Err(format!("{} is not a JSON object", shown(&path))),
            Err(e) => return Err(format!("{} is not JSON: {e}", shown(&path))),
        }
    }
    Ok(out)
}

/// The objects of a managed settings document whose keys are read one by one; any other
/// value is a leaf, whose key the document must be allowed to set.
const NESTED: [&str; 4] = [
    "permissions",
    "sandbox",
    "sandbox.filesystem",
    "sandbox.network",
];

/// Why the managed settings `doc` can't be verified for a session with the grants `g`, as the
/// end of a sentence naming its file; `None` when it only takes away.
fn document_problem(g: &Grants, doc: &Map<String, Value>) -> Option<String> {
    let mut leaves = Vec::new();
    flatten("", doc, &mut leaves);
    for (key, v) in &leaves {
        if let Some(why) = key_problem(key, v) {
            return Some(why);
        }
    }
    let texts = |key: &str| -> Vec<&str> {
        leaves
            .iter()
            .filter(|(k, _)| k == key)
            .flat_map(|(_, v)| v.as_array().into_iter().flatten().filter_map(Value::as_str))
            .collect()
    };
    let rules = texts("permissions.deny");
    let mut deny_write = Vec::new();
    for entry in texts("sandbox.filesystem.denyWrite") {
        // A managed file's sandbox path is absolute (`/`, `//`) or in the home folder (`~`);
        // where a relative one points the documentation doesn't say.
        if entry.starts_with('/') || entry == "~" || entry.starts_with("~/") {
            deny_write.push(entry);
        } else {
            return Some(format!(
                "denies {entry} (sandbox.filesystem.denyWrite), a relative path whose folder \
                 leadhand can't tell"
            ));
        }
    }
    let home = g.home.to_string_lossy();
    let absolute: Vec<String> = deny_write
        .iter()
        .map(|entry| match entry.strip_prefix("//") {
            Some(rest) => format!("/{rest}"),
            None if *entry == "~" => home.to_string(),
            None => match entry.strip_prefix("~/") {
                Some(rest) => format!("{home}/{rest}"),
                None => entry.to_string(),
            },
        })
        .collect();
    let absolute: Vec<&str> = absolute.iter().map(String::as_str).collect();
    let (entry, key, root) = denied_grant(g, &absolute, &rules)?;
    let written = deny_write
        .iter()
        .zip(&absolute)
        .find(|(_, a)| **a == entry)
        .map_or(entry, |(w, _)| *w);
    Some(format!(
        "denies {written} ({key}), which would deny {}, a folder the run's workers must write",
        shown(&root)
    ))
}

/// The leaves of `doc` under `prefix`, by their dotted key: the objects `NESTED` names are
/// read key by key.
fn flatten(prefix: &str, doc: &Map<String, Value>, out: &mut Vec<(String, Value)>) {
    for (key, v) in doc {
        let dotted = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match v {
            Value::Object(inner) if NESTED.contains(&dotted.as_str()) => {
                flatten(&dotted, inner, out);
            }
            _ => out.push((dotted, v.clone())),
        }
    }
}

/// Why a managed settings document may not set `key` to `v`, as the end of a sentence naming
/// its file; `None` when it only takes away.
fn key_problem(key: &str, v: &Value) -> Option<String> {
    let lock = |want: bool, does: &str| {
        (v.as_bool() != Some(want)).then(|| format!("sets {key} to {v}, which {does}"))
    };
    match key {
        "$schema" => None,
        "permissions.deny"
        | "sandbox.filesystem.denyWrite"
        | "sandbox.filesystem.denyRead"
        | "sandbox.network.deniedDomains" => {
            (!v.as_array().is_some_and(|a| a.iter().all(Value::is_string)))
                .then(|| format!("sets {key} to {v}, which is not a list of strings"))
        }
        "sandbox.enabled" => lock(true, "can turn the sandbox off"),
        "sandbox.failIfUnavailable" => lock(true, "can let the session run unsandboxed"),
        "sandbox.allowUnsandboxedCommands" => lock(false, "can let commands run unsandboxed"),
        "sandbox.filesystem.disabled" => lock(false, "can turn the sandbox's file limits off"),
        "disableAllHooks" => lock(false, "can turn the run guard's hook off"),
        "allowManagedHooksOnly" => lock(false, "can keep the run guard's hook from running"),
        "sandbox.excludedCommands" => Some(format!(
            "sets {key}, which runs the commands it names outside the sandbox"
        )),
        "sandbox.filesystem.allowWrite" | "permissions.additionalDirectories" => Some(format!(
            "sets {key}, which grants writes beyond the run's own folders"
        )),
        "policyHelper" => Some(
            "names a helper program that computes managed settings (policyHelper), which \
             leadhand can't read"
                .into(),
        ),
        _ => Some(format!(
            "sets {key}, which is not a key leadhand can verify leaves the run guard's \
             boundary as it is"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::checks::tests::vars;
    use serde_json::json;
    use std::collections::HashMap;
    use std::ffi::OsString;

    // -- The managed policy

    use crate::launch::trusted::fixture::World;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    /// A trusted list, its world, and a made-up platform's managed places, empty, beside a
    /// Claude Code folder that `CLAUDE_CONFIG_DIR` names.
    struct Policy {
        w: World,
        t: Trusted,
        places: ManagedPlaces,
        claude: PathBuf,
        env: HashMap<String, OsString>,
    }

    impl Policy {
        fn new() -> Policy {
            let w = World::new();
            let t = w.trusted().unwrap();
            let root = w.f.root().join("managed");
            let places = ManagedPlaces {
                folder: root.join("ClaudeCode"),
                preferences: Some(root.join("Managed Preferences")),
            };
            let claude = w.home.join("claude config");
            let env = vars(&[
                ("HOME", w.home.to_str().unwrap()),
                ("CLAUDE_CONFIG_DIR", claude.to_str().unwrap()),
            ]);
            Policy {
                w,
                t,
                places,
                claude,
                env,
            }
        }

        fn problem(&self) -> Option<String> {
            policy_problem_at(&self.t, &|name| self.env.get(name).cloned(), &self.places)
        }

        /// Writes `text` at `name` in the managed settings folder.
        fn write(&self, name: &str, text: &str) -> PathBuf {
            let path = self.places.folder.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        /// Writes `v` as the managed settings file.
        fn settings(&self, v: &Value) -> PathBuf {
            self.write("managed-settings.json", &v.to_string())
        }

        #[track_caller]
        fn refused(&self, naming: &[&str]) -> String {
            let text = self.problem().expect("refused");
            assert!(
                text.starts_with("leadhand can't verify the managed policy: "),
                "{text}"
            );
            for name in naming {
                assert!(text.contains(name), "{name}: {text}");
            }
            text
        }
    }

    fn text(p: &Path) -> &str {
        p.to_str().unwrap()
    }

    #[test]
    fn no_managed_source_is_no_problem() {
        let p = Policy::new();
        assert_eq!(p.problem(), None);
        fs::create_dir_all(&p.places.folder).unwrap();
        fs::create_dir_all(p.places.preferences.as_ref().unwrap()).unwrap();
        fs::create_dir_all(&p.claude).unwrap();
        assert_eq!(p.problem(), None);
        // An empty file is `{}`; an empty drop-in folder holds nothing.
        p.write("managed-settings.json", "");
        fs::create_dir_all(p.places.folder.join("managed-settings.d")).unwrap();
        assert_eq!(p.problem(), None);
    }

    #[test]
    fn a_source_that_isnt_a_json_object_or_cant_be_opened_is_refused() {
        for (name, body) in [
            ("managed-settings.json", "not json"),
            ("managed-settings.json", "[1]"),
            ("managed-settings.json", " "),
            ("managed-settings.d/10-team.json", "{\"sandbox\": "),
            ("managed-settings.d/10-team.json", "null"),
        ] {
            let p = Policy::new();
            let path = p.write(name, body);
            p.refused(&[text(&path)]);
        }
        // A file that can't be read: a folder in its place, one of mode 0, a drop-in folder
        // that is a file.
        let p = Policy::new();
        let path = p.places.folder.join("managed-settings.json");
        fs::create_dir_all(&path).unwrap();
        p.refused(&[text(&path)]);
        let p = Policy::new();
        let path = p.settings(&json!({}));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&path).is_err() {
            p.refused(&[text(&path)]);
        }
        let p = Policy::new();
        let path = p.write("managed-settings.d", "{}");
        p.refused(&[text(&path)]);
    }

    #[test]
    fn a_key_that_takes_away_what_the_guard_needs_or_grants_is_refused_naming_it() {
        let p = Policy::new();
        let (ws, base, repo) = (text(&p.w.ws), text(&p.w.base), text(&p.w.repo));
        let cases = [
            (
                json!({"sandbox": {"excludedCommands": ["docker *"]}}),
                "sandbox.excludedCommands",
            ),
            (json!({"sandbox": {"enabled": false}}), "sandbox.enabled"),
            (
                json!({"sandbox": {"failIfUnavailable": false}}),
                "sandbox.failIfUnavailable",
            ),
            (
                json!({"sandbox": {"allowUnsandboxedCommands": true}}),
                "sandbox.allowUnsandboxedCommands",
            ),
            (
                json!({"sandbox": {"filesystem": {"disabled": true}}}),
                "sandbox.filesystem.disabled",
            ),
            (json!({"disableAllHooks": true}), "disableAllHooks"),
            (
                json!({"allowManagedHooksOnly": true}),
                "allowManagedHooksOnly",
            ),
            (
                json!({"sandbox": {"filesystem": {"allowWrite": [ws]}}}),
                "sandbox.filesystem.allowWrite",
            ),
            (
                json!({"sandbox": {"filesystem": {"allowWrite": [repo]}}}),
                "sandbox.filesystem.allowWrite",
            ),
            (
                json!({"sandbox": {"filesystem": {"allowWrite": [base]}}}),
                "sandbox.filesystem.allowWrite",
            ),
            (
                json!({"permissions": {"additionalDirectories": [repo]}}),
                "permissions.additionalDirectories",
            ),
            (
                json!({"permissions": {"allow": ["Edit(//tmp/**)"]}}),
                "permissions.allow",
            ),
            (
                json!({"policyHelper": {"path": "/opt/policy-helper"}}),
                "policyHelper",
            ),
            (json!({"model": "opus"}), "model"),
            (
                json!({"env": {"ANTHROPIC_BASE_URL": "https://example.invalid"}}),
                "env",
            ),
            (json!({"sandbox": "on"}), "sandbox"),
            (
                json!({"sandbox": {"network": {"allowedDomains": ["example.com"]}}}),
                "sandbox.network.allowedDomains",
            ),
            (json!({"permissions": {"deny": "Edit"}}), "permissions.deny"),
            (json!({"sandbox": {"enabled": "true"}}), "sandbox.enabled"),
        ];
        for (v, key) in cases {
            let p = Policy::new();
            let path = p.settings(&v);
            p.refused(&[text(&path), key]);
            // In a drop-in file too, which is named.
            let p = Policy::new();
            let path = p.write("managed-settings.d/20-team.json", &v.to_string());
            p.refused(&[text(&path), key]);
        }
    }

    #[test]
    fn a_source_that_only_adds_compatible_denials_is_no_problem() {
        let p = Policy::new();
        p.settings(&json!({
            "$schema": "https://json.schemastore.org/claude-code-settings.json",
            "permissions": {"deny": ["Bash(curl *)", "Read(~/.ssh/**)", "Edit(//etc/**)", "Edit(./build/**)"]},
            "sandbox": {
                "enabled": true,
                "failIfUnavailable": true,
                "allowUnsandboxedCommands": false,
                "filesystem": {
                    "denyWrite": ["/etc/opt", "//srv/data", "~/secrets", format!("{}/secret.env", text(&p.w.ws))],
                    "denyRead": ["~/.aws", "relative/is/only/read"],
                    "disabled": false,
                },
                "network": {"deniedDomains": ["uploads.example.com"]},
            },
            "disableAllHooks": false,
            "allowManagedHooksOnly": false,
        }));
        p.write(
            "managed-settings.d/10-more.json",
            r#"{"permissions": {"deny": ["Bash(rm *)"]}}"#,
        );
        // Hidden files and files that don't end in `.json` are not read.
        p.write(
            "managed-settings.d/.hidden.json",
            r#"{"disableAllHooks": true}"#,
        );
        p.write("managed-settings.d/notes.txt", "not json");
        assert_eq!(p.problem(), None);
    }

    #[test]
    fn a_denial_of_a_folder_the_workers_must_write_or_a_relative_one_is_refused() {
        // Each entry, made from a world's paths, with the grant it would deny.
        type Case = fn(&Policy) -> (Value, String, PathBuf);
        let cases: [Case; 4] = [
            |p| {
                let repo = text(&p.w.repo).to_string();
                let v = json!({"sandbox": {"filesystem": {"denyWrite": [repo]}}});
                (v, repo, p.t.workspace.clone())
            },
            |p| {
                let base = format!("/{}", text(&p.w.base));
                let v = json!({"sandbox": {"filesystem": {"denyWrite": [base]}}});
                (v, base, p.t.base_worktree.clone())
            },
            |p| {
                let rule = format!("Edit(/{}/**)", text(&p.w.repo));
                let v = json!({"permissions": {"deny": [rule]}});
                (v, rule, p.t.workspace.clone())
            },
            |p| {
                let v = json!({"permissions": {"deny": ["Write"]}});
                (v, "Write".to_string(), p.t.workspace.clone())
            },
        ];
        for case in cases {
            let p = Policy::new();
            let (v, entry, root) = case(&p);
            let path = p.settings(&v);
            p.refused(&[text(&path), &entry, text(&root)]);
        }
        for entry in ["notes", "./notes", "../notes"] {
            let p = Policy::new();
            let path = p.settings(&json!({"sandbox": {"filesystem": {"denyWrite": [entry]}}}));
            p.refused(&[text(&path), entry, "sandbox.filesystem.denyWrite"]);
        }
    }

    #[test]
    fn a_cached_server_policy_is_refused() {
        for name in SERVER_CACHES {
            let p = Policy::new();
            fs::create_dir_all(&p.claude).unwrap();
            let path = p.claude.join(name);
            fs::write(&path, "{}").unwrap();
            p.refused(&[text(&path)]);
            // In `~/.claude` when no CLAUDE_CONFIG_DIR is set.
            let mut p = Policy::new();
            p.env.remove("CLAUDE_CONFIG_DIR");
            let folder = p.w.home.join(".claude");
            fs::create_dir_all(&folder).unwrap();
            let path = folder.join(name);
            fs::write(&path, "{}").unwrap();
            p.refused(&[text(&path)]);
        }
    }

    #[test]
    fn an_mdm_profile_or_a_managed_mcp_configuration_is_refused() {
        let p = Policy::new();
        let prefs = p.places.preferences.clone().unwrap();
        fs::create_dir_all(&prefs).unwrap();
        let path = prefs.join(MDM_PROFILE);
        fs::write(&path, "<plist/>").unwrap();
        p.refused(&[text(&path)]);
        let p = Policy::new();
        let user = p.places.preferences.as_ref().unwrap().join("someone");
        fs::create_dir_all(&user).unwrap();
        let path = user.join(MDM_PROFILE);
        fs::write(&path, "<plist/>").unwrap();
        p.refused(&[text(&path)]);
        let p = Policy::new();
        let path = p.write("managed-mcp.json", r#"{"mcpServers": {}}"#);
        p.refused(&[text(&path)]);
    }

    /// An enrolled Mac's managed preferences hold plain files beside the users' folders: a
    /// plain file is no folder a profile can be in, so it refuses nothing, while a profile
    /// beside it, or in a folder or a link to one, still refuses. An entry whose type can't be
    /// read refuses, naming it.
    #[test]
    fn a_plain_file_in_the_managed_preferences_hides_no_profile() {
        let p = Policy::new();
        let prefs = p.places.preferences.clone().unwrap();
        fs::create_dir_all(&prefs).unwrap();
        fs::write(prefs.join("com.apple.loginwindow.plist"), "<plist/>").unwrap();
        assert_eq!(p.problem(), None);
        let path = prefs.join(MDM_PROFILE);
        fs::write(&path, "<plist/>").unwrap();
        p.refused(&[text(&path)]);
        // In a user's folder, reached through a link, beside a plain file.
        let p = Policy::new();
        let prefs = p.places.preferences.clone().unwrap();
        let user = p.places.folder.parent().unwrap().join("someone");
        fs::create_dir_all(&user).unwrap();
        fs::create_dir_all(&prefs).unwrap();
        fs::write(prefs.join("com.apple.loginwindow.plist"), "<plist/>").unwrap();
        std::os::unix::fs::symlink(&user, prefs.join("someone")).unwrap();
        fs::write(user.join(MDM_PROFILE), "<plist/>").unwrap();
        p.refused(&[text(&prefs.join("someone").join(MDM_PROFILE))]);
        // A link to nothing: what it is can't be told.
        let p = Policy::new();
        let prefs = p.places.preferences.clone().unwrap();
        fs::create_dir_all(&prefs).unwrap();
        let link = prefs.join("gone");
        std::os::unix::fs::symlink(prefs.join("nowhere"), &link).unwrap();
        assert!(p.refused(&[text(&link)]).contains("can't be checked"));
    }

    #[test]
    fn the_first_source_claude_code_merges_is_the_one_named() {
        let p = Policy::new();
        let first = p.settings(&json!({"model": "opus"}));
        p.write(
            "managed-settings.d/20-b.json",
            r#"{"sandbox": {"enabled": false}}"#,
        );
        p.write(
            "managed-settings.d/10-a.json",
            r#"{"disableAllHooks": true}"#,
        );
        p.refused(&[text(&first), "model"]);
        fs::write(&first, "{}").unwrap();
        p.refused(&["10-a.json", "disableAllHooks"]);
    }

    // -- The basis a guarded launch records for the hook

    /// The paths of a run folder in `p`'s world, its `guard/` made as `settings::write` makes
    /// it.
    fn guard_paths(p: &Policy) -> RunPaths {
        let run = p.w.f.root().join("run");
        fs::create_dir_all(run.join("guard")).unwrap();
        crate::state::run_paths(&run)
    }

    /// What the launch verified the managed policy against is Claude Code's folder and the
    /// trusted list's grants, and reads back from its record as it was, byte for byte, from a
    /// file only the owner can read.
    #[test]
    fn the_recorded_basis_reads_back_as_the_launch_made_it() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let p = Policy::new();
        let paths = guard_paths(&p);
        let basis = PolicyBasis::of(&p.t, &|name| p.env.get(name).cloned()).unwrap();
        assert_eq!(basis.claude_dir, p.claude);
        assert_eq!(basis.grants, Grants::of(&p.t));
        basis.write(&paths).unwrap();
        assert_eq!(PolicyBasis::read(&paths).unwrap(), basis);
        let mode = fs::metadata(&paths.guard_policy_basis)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o600);
        // A path that isn't UTF-8 is kept as its bytes.
        let odd = PolicyBasis {
            claude_dir: PathBuf::from(OsStr::from_bytes(b"/c/\xffclaude")),
            ..basis
        };
        odd.write(&paths).unwrap();
        assert_eq!(PolicyBasis::read(&paths).unwrap(), odd);
    }

    /// A record that is missing, isn't JSON, or isn't one a launch writes (a key it doesn't
    /// write, one missing, a path that isn't absolute, no grant) is an error naming it.
    #[test]
    fn a_record_the_launch_did_not_write_is_an_error() {
        let p = Policy::new();
        let paths = guard_paths(&p);
        let file = &paths.guard_policy_basis;
        let named = |text: &str| {
            let e = PolicyBasis::read(&paths).expect_err(text);
            assert!(
                e.message.contains("policy-basis.json"),
                "{text}: {}",
                e.message
            );
        };
        named("missing");
        let good = json!({"claude_dir": "/c", "home": "/h", "workspace": "/w", "grants": ["/w"]});
        fs::write(file, good.to_string()).unwrap();
        assert!(PolicyBasis::read(&paths).is_ok());
        let mut cases = vec!["not json".to_string(), "{}".to_string()];
        for (key, value) in [
            ("extra", json!(1)),
            ("claude_dir", json!("c")),
            ("home", json!("")),
            ("workspace", json!(7)),
            ("grants", json!([])),
            ("grants", json!(["/w", "w"])),
        ] {
            let mut v = good.clone();
            v[key] = value;
            cases.push(v.to_string());
        }
        let mut v = good.clone();
        v.as_object_mut().unwrap().remove("home");
        cases.push(v.to_string());
        for text in cases {
            fs::write(file, &text).unwrap();
            named(&text);
        }
    }
}
