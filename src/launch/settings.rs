//! The session's settings (spec 1.2, design B, D10): what a guarded launch writes to
//! `<run>/guard/settings.json` and gives `claude --settings`, composed from the trusted list
//! (`trusted`) and the few keys carried over from the operator's user settings (`CARRIED`).
//!
//! **What is carried,** by name and nothing else: the provider and login keys, so the session
//! reaches the model as the operator's own sessions do; the sandbox's network domain lists,
//! proxy ports and `allowLocalBinding`, so workers reach what the operator already lets a
//! sandboxed command reach; and their denials, `permissions.deny` and the sandbox's
//! `denyRead` and `denyWrite`. Each is a key Claude Code's settings documentation says a
//! settings file of any scope sets (`docs/compatibility.md`, "The guarded session's settings",
//! says why each widens nothing). A key of a type Claude Code doesn't read it as refuses the
//! launch, naming it. Their sandbox paths are rewritten absolute as a user settings file
//! means them (`~/` the home folder, a relative one the settings file's folder), and come
//! after leadhand's own. A denial that would deny a folder the run's workers must write
//! refuses the launch, naming it (D10).
//!
//! **Their `env`** comes back apart (`Carried::env`): the launcher sets it for `claude`'s
//! process, and it is never in the composed value or the file, which outlives the session
//! beside the reports.

use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::trusted::{Trusted, shown};
use crate::error::{Error, Result};
use crate::paths::py_parent;
use crate::pytext::real_path;
use crate::state::RunPaths;

/// How long the hook may take, in seconds (spec 1.3).
pub(crate) const HOOK_TIMEOUT_S: u64 = 10;

/// The file-editing tools whose `deny` rules also hold the sandboxed commands' writes.
const EDIT_TOOLS: [&str; 4] = ["Edit", "Write", "MultiEdit", "NotebookEdit"];

/// What a carried key must be for Claude Code to read it as that key.
#[derive(Clone, Copy)]
enum Shape {
    Text,
    TextOrTexts,
    Texts,
    Port,
    Flag,
}

impl Shape {
    fn of(key: &str) -> Shape {
        match key {
            "forceLoginOrgUUID" => Shape::TextOrTexts,
            "sandbox.network.allowedDomains"
            | "sandbox.network.deniedDomains"
            | "permissions.deny"
            | "sandbox.filesystem.denyRead"
            | "sandbox.filesystem.denyWrite" => Shape::Texts,
            "sandbox.network.httpProxyPort" | "sandbox.network.socksProxyPort" => Shape::Port,
            "sandbox.network.allowLocalBinding" => Shape::Flag,
            _ => Shape::Text,
        }
    }

    fn holds(self, v: &Value) -> bool {
        let texts = |v: &Value| v.as_array().is_some_and(|a| a.iter().all(Value::is_string));
        match self {
            Shape::Text => v.is_string(),
            Shape::TextOrTexts => v.is_string() || texts(v),
            Shape::Texts => texts(v),
            Shape::Port => v.as_u64().is_some_and(|p| (1..=65535).contains(&p)),
            Shape::Flag => v.is_boolean(),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Shape::Text => "a string",
            Shape::TextOrTexts => "a string or a list of strings",
            Shape::Texts => "a list of strings",
            Shape::Port => "a port number",
            Shape::Flag => "true or false",
        }
    }
}

/// The keys carried over from the operator's user settings, by their path in the settings
/// object.
pub const CARRIED: [&str; 14] = [
    "apiKeyHelper",
    "awsAuthRefresh",
    "awsCredentialExport",
    "gcpAuthRefresh",
    "forceLoginMethod",
    "forceLoginOrgUUID",
    "sandbox.network.allowedDomains",
    "sandbox.network.deniedDomains",
    "sandbox.network.httpProxyPort",
    "sandbox.network.socksProxyPort",
    "sandbox.network.allowLocalBinding",
    "permissions.deny",
    "sandbox.filesystem.denyRead",
    "sandbox.filesystem.denyWrite",
];

/// What the operator's user settings give the session: the carried keys, nested as in the
/// settings object, and their `env`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Carried {
    pub settings: Map<String, Value>,
    pub env: Vec<(OsString, OsString)>,
}

/// The operator's user settings file: `settings.json` in Claude Code's folder
/// (`CLAUDE_CONFIG_DIR`, else `~/.claude`), as the launcher's environment names it.
pub fn user_settings_path() -> PathBuf {
    let dir = match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => home_dir().join(".claude"),
    };
    dir.join("settings.json")
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// The carried part of the user settings file `user_settings` (none when it doesn't exist).
pub fn carry_over(user_settings: &Path) -> Result<Carried> {
    carry_over_in(user_settings, &home_dir())
}

/// `carry_over`, with `home` as the home folder `~/` names.
fn carry_over_in(user_settings: &Path, home: &Path) -> Result<Carried> {
    let cannot = |why: &str| {
        Error::msg(format!(
            "cannot read your Claude Code settings {}: {why}",
            shown(user_settings)
        ))
    };
    let bytes = match fs::read(user_settings) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Carried::default()),
        Err(e) => return Err(cannot(&e.to_string())),
    };
    let value: Value = serde_json::from_slice(&bytes).map_err(|e| cannot(&e.to_string()))?;
    let Value::Object(user) = value else {
        return Err(cannot("it is not a JSON object"));
    };
    let wrong = |key: &str, what: &str| {
        Error::msg(format!(
            "your Claude Code settings' {key} is not {what}, so leadhand can't carry it over \
             as Claude Code reads it ({})",
            shown(user_settings)
        ))
    };
    // A relative sandbox path in a user settings file is in the file's folder.
    let folder = real_path(&py_parent(user_settings));
    let mut settings = Map::new();
    for key in CARRIED {
        let mut at = &user;
        let mut found = None;
        let parts: Vec<&str> = key.split('.').collect();
        for (i, part) in parts.iter().enumerate() {
            let Some(v) = at.get(*part) else { break };
            if i + 1 == parts.len() {
                found = Some(v);
            } else {
                at = v
                    .as_object()
                    .ok_or_else(|| wrong(&parts[..=i].join("."), "an object"))?;
            }
        }
        let Some(v) = found else { continue };
        let shape = Shape::of(key);
        if !shape.holds(v) {
            return Err(wrong(key, shape.name()));
        }
        let v = match key.strip_prefix("sandbox.filesystem.") {
            Some(_) => {
                let mut out = Vec::new();
                for entry in v.as_array().into_iter().flatten().filter_map(Value::as_str) {
                    out.push(Value::String(absolute(entry, home, &folder)?));
                }
                Value::Array(out)
            }
            None => v.clone(),
        };
        insert(&mut settings, key, v);
    }
    let env = match user.get("env") {
        None => Vec::new(),
        Some(Value::Object(vars)) => {
            let mut env = Vec::new();
            for (name, value) in vars {
                if name.is_empty() || name.contains(['=', '\0']) {
                    return Err(wrong("env", "a set of variables a process can have"));
                }
                match value.as_str().filter(|v| !v.contains('\0')) {
                    Some(value) => env.push((name.into(), value.into())),
                    None => return Err(wrong(&format!("env.{name}"), "a string")),
                }
            }
            env
        }
        Some(_) => return Err(wrong("env", "an object")),
    };
    Ok(Carried { settings, env })
}

/// A user settings file's sandbox path `entry`, absolute: `//` and `/` the root, `~/` the
/// home folder, anything else in the file's folder.
fn absolute(entry: &str, home: &Path, folder: &Path) -> Result<String> {
    let joined = if let Some(rest) = entry.strip_prefix("//") {
        return Ok(format!("/{rest}"));
    } else if entry.starts_with('/') {
        return Ok(entry.to_string());
    } else if entry == "~" {
        home.to_path_buf()
    } else if let Some(rest) = entry.strip_prefix("~/") {
        home.join(rest)
    } else {
        folder.join(entry.strip_prefix("./").unwrap_or(entry))
    };
    joined.to_str().map(str::to_string).ok_or_else(|| {
        Error::msg(format!(
            "the path {} is not UTF-8, so the session's settings can't name it",
            shown(&joined)
        ))
    })
}

/// Sets the dotted `key` of `map` to `v`, making the objects on the way.
fn insert(map: &mut Map<String, Value>, key: &str, v: Value) {
    match key.split_once('.') {
        None => {
            map.insert(key.to_string(), v);
        }
        Some((head, rest)) => {
            let inner = map
                .entry(head.to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(inner) = inner {
                insert(inner, rest, v);
            }
        }
    }
}

/// The value at the dotted `key` of the carried settings.
fn carried_at<'c>(carried: &'c Carried, key: &str) -> Option<&'c Value> {
    let mut parts = key.split('.');
    let mut v = carried.settings.get(parts.next()?)?;
    for part in parts {
        v = v.get(part)?;
    }
    Some(v)
}

/// The strings of the carried list at `key`.
fn carried_texts<'c>(carried: &'c Carried, key: &str) -> Vec<&'c str> {
    carried_at(carried, key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// The session's settings: spec 1.2's table from the trusted list, and the carried keys.
pub fn compose(t: &Trusted, carried: &Carried) -> Result<Value> {
    let cli = cli_text(&t.cli)?;
    refuse_carried(t, carried)?;
    let text = |p: &Path| -> Result<String> {
        p.to_str().map(str::to_string).ok_or_else(|| {
            Error::msg(format!(
                "the path {} is not UTF-8, so the session's settings can't name it",
                shown(p)
            ))
        })
    };
    let denied = t.deny_write()?;
    let mut deny_write = Vec::new();
    let mut rules = Vec::new();
    for d in &denied {
        let p = text(&d.path)?;
        // `Edit(//<path>)`: the path itself, absolute, then everything it holds.
        rules.push(Value::String(format!("Edit(/{p})")));
        rules.push(Value::String(format!("Edit(/{p}/**)")));
        deny_write.push(Value::String(p));
    }
    let carried_list = |key: &str| -> Vec<Value> {
        carried_texts(carried, key)
            .into_iter()
            .map(|s| Value::String(s.to_string()))
            .collect()
    };
    deny_write.extend(carried_list("sandbox.filesystem.denyWrite"));
    rules.extend(carried_list("permissions.deny"));
    let mut allow_write = Vec::new();
    for g in t.writable.iter().chain(t.granted().as_ref()) {
        allow_write.push(Value::String(text(g)?));
    }
    let mut deny_read = Vec::new();
    for p in t.deny_read() {
        deny_read.push(Value::String(text(&p)?));
    }
    deny_read.extend(carried_list("sandbox.filesystem.denyRead"));
    let mut network = Map::new();
    network.insert("strictAllowlist".into(), Value::Bool(true));
    for key in CARRIED {
        if let Some(name) = key.strip_prefix("sandbox.network.")
            && let Some(v) = carried_at(carried, key)
        {
            network.insert(name.to_string(), v.clone());
        }
    }
    let hook = json!([{
        "type": "command",
        "command": format!("{cli} guard"),
        "timeout": HOOK_TIMEOUT_S,
        "onFailure": "block",
    }]);
    let on = |matcher: &str| json!([{"matcher": matcher, "hooks": hook.clone()}]);
    let mut v = json!({
        "sandbox": {
            "enabled": true,
            "failIfUnavailable": true,
            "allowUnsandboxedCommands": false,
            "autoAllowBashIfSandboxed": true,
            "excludedCommands": [format!("{cli} *")],
            "network": network,
            "filesystem": {
                "denyWrite": deny_write,
                "allowWrite": allow_write,
                "denyRead": deny_read,
            },
        },
        "permissions": {
            "blockWritesOutsideWorkingDirectories": true,
            "deny": rules,
        },
        "disableAllHooks": false,
        "hooks": {
            "PreToolUse": on("*"),
            "PostToolUse": on("Bash|Read|Write|Edit"),
            "PostToolUseFailure": on("Bash|Read|Write|Edit"),
            "PermissionDenied": on("*"),
        },
    });
    for key in CARRIED.iter().filter(|k| !k.contains('.')) {
        if let Some(value) = carried.settings.get(*key) {
            v[*key] = value.clone();
        }
    }
    Ok(v)
}

/// The CLI's path as the settings name it, refused when a shell command must quote it (ruling
/// 2): Claude Code's exclusion `<cli> *` is not established to match a quoted call
/// (`docs/compatibility.md`), and the hook's command line would split it.
fn cli_text(cli: &Path) -> Result<&str> {
    let quoted = crate::cli::human::shell_quote(cli.as_os_str());
    match cli.to_str() {
        Some(text) if quoted.as_os_str() == cli.as_os_str() => Ok(text),
        _ => Err(Error::msg(format!(
            "the leadhand CLI's path {} holds a character a shell command must quote; Claude \
             Code's sandbox exclusion of the CLI is not established to match a quoted call, so \
             the supervisor's leadhand commands could not run. Install leadhand at a path \
             without it",
            shown(cli)
        ))),
    }
}

/// Refuses an operator's carried denial that would deny a folder the run's workers must
/// write, or one that holds it (D10): never dropped, and never left for the grant to win.
fn refuse_carried(t: &Trusted, carried: &Carried) -> Result<()> {
    let deny_write = carried_texts(carried, "sandbox.filesystem.denyWrite");
    let rules = carried_texts(carried, "permissions.deny");
    match denied_grant(&Grants::of(t), &deny_write, &rules) {
        None => Ok(()),
        Some((entry, key, root)) => Err(Error::msg(format!(
            "your Claude Code settings deny {entry} ({key}), which would deny {}, a folder the \
             run's workers must write",
            shown(&root)
        ))),
    }
}

/// What a denial is checked against (`denied_grant`): the folders the run's workers must
/// write, and where a rule's path is anchored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Grants {
    /// Every folder the run's workers must write: the grants (the workspace, then the evidence
    /// base worktree), then the launch's granted sandbox folder where it has one.
    pub roots: Vec<PathBuf>,
    /// The session's working folder, where a rule's `/path` and relative path point.
    pub workspace: PathBuf,
    /// The session's home folder, where `~` points.
    pub home: PathBuf,
}

impl Grants {
    /// The grants of the trusted list `t`.
    pub(crate) fn of(t: &Trusted) -> Grants {
        Grants {
            roots: t.writable.iter().cloned().chain(t.granted()).collect(),
            workspace: t.workspace.clone(),
            home: t.home().to_path_buf(),
        }
    }
}

/// The first of the absolute sandbox `denyWrite` entries `deny_write`, then of the `deny`
/// `rules` of the file-editing tools, which hold sandboxed commands too, that would deny a
/// folder the run's workers must write (one of `g.roots`), or one that holds it: the entry,
/// its key and the folder. Each is matched against the grants and every folder above them, as
/// a pattern where it is one (`*` and `?` within a name, `**` across names); one with a
/// bracket, a brace or a `..` is taken to deny everything under its literal start.
pub(crate) fn denied_grant<'e>(
    g: &Grants,
    deny_write: &[&'e str],
    rules: &[&'e str],
) -> Option<(&'e str, &'static str, PathBuf)> {
    let roots = g.roots.as_slice();
    let workspace = g.workspace.to_string_lossy();
    let home = g.home.to_string_lossy();
    for entry in deny_write {
        if let Some(root) = denied_root(entry, roots) {
            return Some((*entry, "sandbox.filesystem.denyWrite", root.clone()));
        }
    }
    for rule in rules {
        let (tool, spec) = match rule.split_once('(') {
            Some((tool, rest)) => (tool.trim(), rest.strip_suffix(')').unwrap_or(rest)),
            None => (rule.trim(), ""),
        };
        if !EDIT_TOOLS.contains(&tool) {
            continue;
        }
        // As Claude Code anchors a rule's path: `//` the root, `~/` the home folder, and `/`
        // or none the session's working folder, the workspace.
        let pattern = if spec.is_empty() {
            "/**".to_string()
        } else if let Some(rest) = spec.strip_prefix("//") {
            format!("/{rest}")
        } else if spec == "~" {
            home.to_string()
        } else if let Some(rest) = spec.strip_prefix("~/") {
            format!("{home}/{rest}")
        } else if spec.starts_with('/') {
            format!("{workspace}{spec}")
        } else {
            format!("{workspace}/{}", spec.strip_prefix("./").unwrap_or(spec))
        };
        if let Some(root) = denied_root(&pattern, roots) {
            return Some((*rule, "permissions.deny", root.clone()));
        }
    }
    None
}

/// The first of `roots` the absolute `pattern` denies: it matches the root or a folder above
/// it, as written or with its literal start resolved.
fn denied_root<'r>(pattern: &str, roots: &'r [PathBuf]) -> Option<&'r PathBuf> {
    let forms = [pattern.to_string(), resolved(pattern)];
    roots
        .iter()
        .find(|root| root.ancestors().any(|a| forms.iter().any(|f| denies(f, a))))
}

/// `pattern` with its literal start, the names before the first holding a pattern
/// character, resolved as far as it exists.
fn resolved(pattern: &str) -> String {
    let parts: Vec<&str> = pattern.split('/').filter(|c| !c.is_empty()).collect();
    let lit = parts
        .iter()
        .take_while(|c| !c.contains(['*', '?', '[', '{']))
        .count();
    let start = real_path(Path::new(&format!("/{}", parts[..lit].join("/"))));
    let mut out = start.to_string_lossy().trim_end_matches('/').to_string();
    for part in &parts[lit..] {
        out.push('/');
        out.push_str(part);
    }
    out
}

/// Whether the absolute `pattern` matches `path`. One with a bracket, a brace or a `..`,
/// whose effect isn't established, matches everything under its literal start.
fn denies(pattern: &str, path: &Path) -> bool {
    let pat: Vec<&str> = pattern
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    let Some(text) = path.to_str() else {
        return false;
    };
    let parts: Vec<&str> = text.split('/').filter(|c| !c.is_empty()).collect();
    let unknown = |c: &&str| c.contains(['[', '{']) || *c == "..";
    if pat.iter().any(unknown) {
        let lit: Vec<&str> = pat
            .iter()
            .take_while(|c| !c.contains(['*', '?']) && !unknown(c))
            .copied()
            .collect();
        return parts.starts_with(&lit);
    }
    glob(&pat, &parts)
}

/// Whether the names `pat` match the names `parts`: `**` any number of names, none included.
fn glob(pat: &[&str], parts: &[&str]) -> bool {
    match pat.split_first() {
        None => parts.is_empty(),
        Some((&"**", rest)) => (0..=parts.len()).any(|i| glob(rest, &parts[i..])),
        Some((p, rest)) => {
            parts
                .first()
                .is_some_and(|name| name_matches(p.as_bytes(), name.as_bytes()))
                && glob(rest, &parts[1..])
        }
    }
}

/// Whether the name pattern `p` (`*` any run of bytes, `?` one) matches `name`.
fn name_matches(p: &[u8], name: &[u8]) -> bool {
    match p.split_first() {
        None => name.is_empty(),
        Some((b'*', rest)) => (0..=name.len()).any(|i| name_matches(rest, &name[i..])),
        Some((b'?', rest)) => !name.is_empty() && name_matches(rest, &name[1..]),
        Some((c, rest)) => name.first() == Some(c) && name_matches(rest, &name[1..]),
    }
}

/// Writes `v` to `guard/settings.json`, atomically and readable by the owner alone, in a
/// `guard/` of mode 0700.
pub fn write(paths: &RunPaths, v: &Value) -> Result<()> {
    guard_folder(&paths.guard_dir)?;
    let mut data = serde_json::to_vec_pretty(v).map_err(|e| Error::msg(e.to_string()))?;
    data.push(b'\n');
    crate::store::write_file_atomic_mode(&paths.guard_settings, &data, 0o600)
}

/// Empties `guard/stamps/`, making it when it is missing, so no stamp outlives a launch.
pub fn clear_stamps(paths: &RunPaths) -> Result<()> {
    guard_folder(&paths.guard_dir)?;
    let dir = &paths.guard_stamps;
    match fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_dir() => {
            for entry in fs::read_dir(dir).map_err(|e| Error::io(dir, e))? {
                let path = entry.map_err(|e| Error::io(dir, e))?.path();
                let gone = match fs::symlink_metadata(&path) {
                    Ok(m) if m.file_type().is_dir() => fs::remove_dir_all(&path),
                    _ => fs::remove_file(&path),
                };
                gone.map_err(|e| Error::io(&path, e))?;
            }
            Ok(())
        }
        Ok(_) => Err(not_a_folder(dir)),
        Err(e) if e.kind() == ErrorKind::NotFound => private_folder(dir),
        Err(e) => Err(Error::io(dir, e)),
    }
}

/// Makes `guard/used/`, where the CLI moves each stamp it takes (spec 1.6), when it is
/// missing, with mode 0700; what it holds stays, whatever launch's it is. Refuses one that is
/// no plain folder.
pub fn used_folder(paths: &RunPaths) -> Result<()> {
    guard_folder(&paths.guard_dir)?;
    let dir = &paths.guard_used;
    match fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_dir() => Ok(()),
        Ok(_) => Err(not_a_folder(dir)),
        Err(e) if e.kind() == ErrorKind::NotFound => private_folder(dir),
        Err(e) => Err(Error::io(dir, e)),
    }
}

/// Makes `guard/` 0700, making it when it is missing; refuses one that is no plain folder.
fn guard_folder(dir: &Path) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_dir() => {
            if m.permissions().mode() & 0o7777 != 0o700 {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                    .map_err(|e| Error::io(dir, e))?;
            }
            Ok(())
        }
        Ok(_) => Err(not_a_folder(dir)),
        Err(e) if e.kind() == ErrorKind::NotFound => private_folder(dir),
        Err(e) => Err(Error::io(dir, e)),
    }
}

/// Makes the folder `dir` with mode 0700, whatever the umask.
fn private_folder(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(|e| Error::io(dir, e))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| Error::io(dir, e))
}

fn not_a_folder(dir: &Path) -> Error {
    Error::msg(format!(
        "{} is not a plain folder (a symlink, say); the guard's files are written only in one",
        shown(dir)
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;
    use crate::launch::trusted::fixture::World;
    use crate::state::run_paths;

    /// A user settings file holding every key `CARRIED` names, beside its `env` and every kind
    /// of key that must not come over.
    fn user_settings() -> Value {
        json!({
            "apiKeyHelper": "/opt/keys/helper",
            "awsAuthRefresh": "aws sso login",
            "awsCredentialExport": "/opt/aws/export",
            "gcpAuthRefresh": "gcloud auth application-default login",
            "forceLoginMethod": "claudeai",
            "forceLoginOrgUUID": ["11111111-1111-1111-1111-111111111111"],
            "env": {
                "ANTHROPIC_BASE_URL": "https://gateway.example.invalid",
                "SECRET_TOKEN": "s3cr3t-value",
            },
            "permissions": {
                "deny": ["Bash(curl *)", "Read(~/.ssh/**)"],
                "allow": ["Bash(*)"],
                "ask": ["Bash(git push *)"],
                "additionalDirectories": ["/elsewhere"],
                "defaultMode": "bypassPermissions",
            },
            "sandbox": {
                "enabled": false,
                "excludedCommands": ["docker *"],
                "allowUnsandboxedCommands": true,
                "network": {
                    "allowedDomains": ["github.com"],
                    "deniedDomains": ["uploads.github.com"],
                    "httpProxyPort": 8080,
                    "socksProxyPort": 8081,
                    "allowLocalBinding": true,
                    "allowUnixSockets": ["/var/run/docker.sock"],
                    "strictAllowlist": false,
                },
                "filesystem": {
                    "denyRead": ["~/secrets"],
                    "denyWrite": ["/etc/opt", "//srv/data", "./local-notes", "notes"],
                    "allowWrite": ["/"],
                },
            },
            "additionalDirectories": ["/elsewhere"],
            "hooks": {"PreToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "true"}]}]},
            "enabledPlugins": {"helper@market": true},
            "mcpServers": {"m": {"command": "m"}},
            "disableAllHooks": true,
            "futureSetting": {"widens": "everything"},
        })
    }

    /// `value` written as a user settings file in a fresh folder: the folder and the file.
    fn settings_file(value: &Value) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        fs::write(&file, value.to_string()).unwrap();
        (dir, file)
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn text(p: &Path) -> &str {
        p.to_str().unwrap()
    }

    #[test]
    fn the_carried_keys_are_named_one_by_one() {
        assert_eq!(
            CARRIED,
            [
                "apiKeyHelper",
                "awsAuthRefresh",
                "awsCredentialExport",
                "gcpAuthRefresh",
                "forceLoginMethod",
                "forceLoginOrgUUID",
                "sandbox.network.allowedDomains",
                "sandbox.network.deniedDomains",
                "sandbox.network.httpProxyPort",
                "sandbox.network.socksProxyPort",
                "sandbox.network.allowLocalBinding",
                "permissions.deny",
                "sandbox.filesystem.denyRead",
                "sandbox.filesystem.denyWrite",
            ]
        );
    }

    #[test]
    fn the_named_keys_come_over_and_nothing_else() {
        let (dir, file) = settings_file(&user_settings());
        let c = carry_over_in(&file, Path::new("/home/op")).unwrap();
        let folder = dir.path().canonicalize().unwrap();
        assert_eq!(
            Value::Object(c.settings),
            json!({
                "apiKeyHelper": "/opt/keys/helper",
                "awsAuthRefresh": "aws sso login",
                "awsCredentialExport": "/opt/aws/export",
                "gcpAuthRefresh": "gcloud auth application-default login",
                "forceLoginMethod": "claudeai",
                "forceLoginOrgUUID": ["11111111-1111-1111-1111-111111111111"],
                "permissions": {"deny": ["Bash(curl *)", "Read(~/.ssh/**)"]},
                "sandbox": {
                    "network": {
                        "allowedDomains": ["github.com"],
                        "deniedDomains": ["uploads.github.com"],
                        "httpProxyPort": 8080,
                        "socksProxyPort": 8081,
                        "allowLocalBinding": true,
                    },
                    "filesystem": {
                        // As a user settings file means them: `~/` the home folder, `//` the
                        // root, a relative one the settings file's folder.
                        "denyRead": ["/home/op/secrets"],
                        "denyWrite": [
                            "/etc/opt",
                            "/srv/data",
                            text(&folder.join("local-notes")),
                            text(&folder.join("notes")),
                        ],
                    },
                },
            })
        );
        assert_eq!(
            c.env,
            [
                (
                    OsString::from("ANTHROPIC_BASE_URL"),
                    OsString::from("https://gateway.example.invalid")
                ),
                (
                    OsString::from("SECRET_TOKEN"),
                    OsString::from("s3cr3t-value")
                ),
            ]
        );
        // No file: nothing carried.
        let none = carry_over_in(&dir.path().join("absent.json"), Path::new("/home/op")).unwrap();
        assert_eq!(none, Carried::default());
    }

    #[test]
    fn a_carried_key_cant_widen_unix_sockets_ride_along_with_the_domain_lists_and_are_dropped() {
        let (_dir, file) = settings_file(&json!({"sandbox": {"network": {
            "allowedDomains": ["example.com"],
            "allowUnixSockets": ["/var/run/docker.sock"],
            "allowAllUnixSockets": true,
        }}}));
        let c = carry_over_in(&file, Path::new("/home/op")).unwrap();
        assert_eq!(
            Value::Object(c.settings),
            json!({"sandbox": {"network": {"allowedDomains": ["example.com"]}}})
        );
    }

    #[test]
    fn a_carried_key_claude_code_wouldnt_read_as_that_key_refuses_naming_it() {
        for (doc, named) in [
            (json!({"apiKeyHelper": 1}), "apiKeyHelper"),
            (json!({"forceLoginOrgUUID": [1]}), "forceLoginOrgUUID"),
            (
                json!({"sandbox": {"network": {"httpProxyPort": "8080"}}}),
                "sandbox.network.httpProxyPort",
            ),
            (
                json!({"sandbox": {"network": {"allowLocalBinding": "yes"}}}),
                "sandbox.network.allowLocalBinding",
            ),
            (json!({"permissions": {"deny": "Bash"}}), "permissions.deny"),
            (json!({"sandbox": {"filesystem": []}}), "sandbox.filesystem"),
            (json!({"env": {"A": 1}}), "env.A"),
            (json!({"env": {"A=B": "c"}}), "env"),
            (json!({"env": ["A"]}), "env"),
            (json!(["not", "an", "object"]), "settings.json"),
        ] {
            let (_dir, file) = settings_file(&doc);
            let err = carry_over_in(&file, Path::new("/home/op")).expect_err(named);
            assert!(err.message.contains(named), "{named}: {err}");
        }
        let (_dir, file) = settings_file(&json!({}));
        fs::write(&file, "{not json").unwrap();
        let err = carry_over_in(&file, Path::new("/home/op")).unwrap_err();
        assert!(err.message.contains(text(&file)), "{err}");
    }

    #[test]
    fn the_composed_settings_hold_every_row_of_the_table() {
        let w = World::new();
        let t = w.trusted().unwrap();
        let carried = Carried {
            settings: json!({
                "apiKeyHelper": "/opt/keys/helper",
                "permissions": {"deny": ["Bash(curl *)"]},
                "sandbox": {
                    "network": {"allowedDomains": ["github.com"], "httpProxyPort": 8080},
                    "filesystem": {"denyRead": ["/home/op/secrets"], "denyWrite": ["/etc/opt"]},
                },
            })
            .as_object()
            .unwrap()
            .clone(),
            env: Vec::new(),
        };
        let v = compose(&t, &carried).unwrap();
        let cli = text(&w.cli);
        let sb = &v["sandbox"];
        assert_eq!(sb["enabled"], true);
        assert_eq!(sb["failIfUnavailable"], true);
        assert_eq!(sb["allowUnsandboxedCommands"], false);
        assert_eq!(sb["autoAllowBashIfSandboxed"], true);
        assert_eq!(sb["excludedCommands"], json!([format!("{cli} *")]));
        assert_eq!(
            sb["network"],
            json!({"strictAllowlist": true, "allowedDomains": ["github.com"], "httpProxyPort": 8080})
        );
        // leadhand's denials, then the operator's.
        let denied = t.deny_write().unwrap();
        let mut deny_write: Vec<&str> = denied.iter().map(|d| text(&d.path)).collect();
        deny_write.push("/etc/opt");
        assert_eq!(sb["filesystem"]["denyWrite"], json!(deny_write));
        // The grants, and the launch's own sandbox folder: the base worktree's contents, never
        // its Git entry, which is denied.
        let granted = t.granted().unwrap();
        assert_eq!(
            sb["filesystem"]["allowWrite"],
            json!([text(&w.ws), text(&w.base), text(&granted)])
        );
        assert!(deny_write.contains(&text(&w.base.join(".git"))));
        let mut deny_read: Vec<String> =
            t.deny_read().iter().map(|p| text(p).to_string()).collect();
        deny_read.push("/home/op/secrets".into());
        assert_eq!(sb["filesystem"]["denyRead"], json!(deny_read));
        assert_eq!(
            v["permissions"]["blockWritesOutsideWorkingDirectories"],
            true
        );
        // An Edit rule for each denied path and what it holds, then the operator's denials.
        let mut rules: Vec<String> = denied
            .iter()
            .flat_map(|d| {
                let p = text(&d.path);
                [format!("Edit(/{p})"), format!("Edit(/{p}/**)")]
            })
            .collect();
        rules.push("Bash(curl *)".into());
        assert_eq!(v["permissions"]["deny"], json!(rules));
        assert!(rules.iter().any(|r| r.starts_with("Edit(//")));
        assert_eq!(v["disableAllHooks"], false);
        assert_eq!(v["apiKeyHelper"], "/opt/keys/helper");
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "apiKeyHelper",
                "disableAllHooks",
                "hooks",
                "permissions",
                "sandbox"
            ]
        );
        let sandbox_keys: Vec<&String> = sb.as_object().unwrap().keys().collect();
        assert_eq!(
            sandbox_keys,
            [
                "allowUnsandboxedCommands",
                "autoAllowBashIfSandboxed",
                "enabled",
                "excludedCommands",
                "failIfUnavailable",
                "filesystem",
                "network"
            ]
        );
        // Where the platform has no sandbox folders, the grants are the two alone.
        let l = crate::launch::trusted::Layout {
            sandbox: None,
            ..w.layout()
        };
        let v = compose(&w.trusted_with(&l).unwrap(), &Carried::default()).unwrap();
        assert_eq!(
            v["sandbox"]["filesystem"]["allowWrite"],
            json!([text(&w.ws), text(&w.base)])
        );
    }

    #[test]
    fn the_hook_runs_the_guard_before_every_tool_after_bash_and_for_the_census() {
        let w = World::new();
        let v = compose(&w.trusted().unwrap(), &Carried::default()).unwrap();
        let guard = json!([{
            "type": "command",
            "command": format!("{} guard", text(&w.cli)),
            "timeout": 10,
            "onFailure": "block",
        }]);
        assert_eq!(
            v["hooks"],
            json!({
                "PreToolUse": [{"matcher": "*", "hooks": guard}],
                "PostToolUse": [{"matcher": "Bash|Read|Write|Edit", "hooks": guard}],
                "PostToolUseFailure": [{"matcher": "Bash|Read|Write|Edit", "hooks": guard}],
                "PermissionDenied": [{"matcher": "*", "hooks": guard}],
            })
        );
    }

    #[test]
    fn the_exclusion_the_hook_and_the_first_messages_cli_are_one_value() {
        let w = World::new();
        let t = w.trusted().unwrap();
        let v = compose(&t, &Carried::default()).unwrap();
        let excluded = v["sandbox"]["excludedCommands"][0].as_str().unwrap();
        let named = excluded.strip_suffix(" *").unwrap();
        let message = crate::launch::argv::first_message(&w.run, &t.cli);
        let in_message = message
            .as_bytes()
            .split(|b| *b == b' ')
            .find(|word| word.starts_with(b"/") && word.ends_with(b"leadhand."))
            .unwrap();
        assert_eq!(named.as_bytes(), &in_message[..in_message.len() - 1]);
        assert_eq!(named.as_bytes(), t.cli.as_os_str().as_bytes());
        assert_eq!(
            v["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            format!("{named} guard")
        );
    }

    #[test]
    fn a_cli_path_a_shell_command_must_quote_refuses_naming_it() {
        for folder in ["lead hand", "it's", "a$b", "semi;colon"] {
            let w = World::new();
            let cli = w.plugin.join(folder).join("leadhand");
            fs::create_dir_all(cli.parent().unwrap()).unwrap();
            fs::write(&cli, "").unwrap();
            let l = crate::launch::trusted::Layout {
                cli: cli.clone(),
                ..w.layout()
            };
            let t = w.trusted_with(&l).unwrap();
            let err = compose(&t, &Carried::default()).expect_err(folder);
            assert!(err.message.contains(text(&cli)), "{folder}: {err}");
            assert!(err.message.contains("a path without"), "{folder}: {err}");
        }
    }

    #[test]
    fn a_carried_denial_of_a_folder_the_workers_must_write_refuses_naming_both() {
        let w = World::new();
        let t = w.trusted().unwrap();
        let granted = t.granted().unwrap();
        let (repo, ws, base) = (text(&w.repo), text(&w.ws), text(&w.base));
        let layout = text(w.repo.parent().unwrap());
        let state = text(granted.ancestors().nth(5).unwrap());
        let cases: Vec<(&str, String, &str)> = vec![
            ("denyWrite", repo.to_string(), ws),
            ("denyWrite", format!("{repo}/**"), ws),
            ("denyWrite", format!("{layout}/*"), ws),
            ("denyWrite", format!("{layout}/{{repo,other}}"), ws),
            // A `..` whose effect isn't established denies everything under its literal start.
            ("denyWrite", format!("{repo}/elsewhere/.."), ws),
            ("denyWrite", format!("{repo}/*/.."), ws),
            ("denyWrite", ws.to_string(), ws),
            ("denyWrite", base.to_string(), base),
            ("denyWrite", state.to_string(), text(&granted)),
            ("deny", format!("Edit(/{repo})"), ws),
            ("deny", format!("Write(/{base}/**)"), base),
            ("deny", "Edit".to_string(), ws),
            ("deny", "Edit(**)".to_string(), ws),
        ];
        for (key, entry, root) in cases {
            let settings = if key == "deny" {
                json!({"permissions": {"deny": [entry]}})
            } else {
                json!({"sandbox": {"filesystem": {"denyWrite": [entry]}}})
            };
            let carried = Carried {
                settings: settings.as_object().unwrap().clone(),
                env: Vec::new(),
            };
            let err = compose(&t, &carried).expect_err(&entry);
            assert!(
                err.message.contains(&entry) && err.message.contains(root),
                "{entry}: {err}"
            );
        }
        // Narrower denials stand, after leadhand's.
        let settings = json!({
            "permissions": {"deny": ["Edit(./build/**)", "Bash(rm *)", "Read(//etc/**)", format!("Edit(/{ws}/secret.env)")]},
            "sandbox": {"filesystem": {"denyWrite": [format!("{ws}/secret.env"), format!("{ws}/src/*.key")]}},
        });
        let carried = Carried {
            settings: settings.as_object().unwrap().clone(),
            env: Vec::new(),
        };
        let v = compose(&t, &carried).unwrap();
        let deny_write = v["sandbox"]["filesystem"]["denyWrite"].as_array().unwrap();
        assert_eq!(
            deny_write[deny_write.len() - 2..],
            [
                json!(format!("{ws}/secret.env")),
                json!(format!("{ws}/src/*.key"))
            ]
        );
    }

    #[test]
    fn env_reaches_the_process_alone_never_the_settings() {
        let (_dir, file) = settings_file(&user_settings());
        let c = carry_over_in(&file, Path::new("/home/op")).unwrap();
        let w = World::new();
        let v = compose(&w.trusted().unwrap(), &c).unwrap();
        assert!(v.get("env").is_none(), "{v}");
        let paths = run_paths(&w.run);
        write(&paths, &v).unwrap();
        let bytes = fs::read(&paths.guard_settings).unwrap();
        for (name, value) in &c.env {
            assert!(!contains(&bytes, name.as_bytes()), "{name:?}");
            assert!(!contains(&bytes, value.as_bytes()), "{value:?}");
        }
    }

    #[test]
    fn the_settings_are_written_for_the_owner_alone_in_a_guard_folder_of_mode_0700() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path().join("run");
        fs::create_dir(&run).unwrap();
        let paths = run_paths(&run);
        let v = json!({"sandbox": {"enabled": true}});
        write(&paths, &v).unwrap();
        assert_eq!(mode(&paths.guard_dir), 0o700);
        assert_eq!(mode(&paths.guard_settings), 0o600);
        let read: Value =
            serde_json::from_slice(&fs::read(&paths.guard_settings).unwrap()).unwrap();
        assert_eq!(read, v);
        // A guard folder of another mode is made 0700.
        fs::set_permissions(&paths.guard_dir, fs::Permissions::from_mode(0o755)).unwrap();
        write(&paths, &v).unwrap();
        assert_eq!(mode(&paths.guard_dir), 0o700);
        // A guard that is no plain folder refuses, a symlink included.
        fs::remove_dir_all(&paths.guard_dir).unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &paths.guard_dir).unwrap();
        let err = write(&paths, &v).unwrap_err();
        assert!(err.message.contains(text(&paths.guard_dir)), "{err}");
        assert!(!elsewhere.join("settings.json").exists());
        fs::remove_file(&paths.guard_dir).unwrap();
        fs::write(&paths.guard_dir, "").unwrap();
        assert!(write(&paths, &v).is_err());
    }

    #[test]
    fn the_stamp_folder_is_empty_at_each_launch() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path().join("run");
        fs::create_dir(&run).unwrap();
        let paths = run_paths(&run);
        clear_stamps(&paths).unwrap();
        assert!(paths.guard_stamps.is_dir());
        assert_eq!(fs::read_dir(&paths.guard_stamps).unwrap().count(), 0);
        assert_eq!(mode(&paths.guard_dir), 0o700);
        fs::write(paths.guard_stamps.join("stamp-1"), "{}").unwrap();
        fs::create_dir(paths.guard_stamps.join("odd")).unwrap();
        fs::write(paths.guard_stamps.join("odd/stamp-2"), "{}").unwrap();
        fs::create_dir_all(&paths.guard_used).unwrap();
        fs::write(paths.guard_used.join("taken"), "{}").unwrap();
        clear_stamps(&paths).unwrap();
        assert_eq!(fs::read_dir(&paths.guard_stamps).unwrap().count(), 0);
        // The stamps taken stay.
        assert!(paths.guard_used.join("taken").is_file());
    }

    #[test]
    fn the_used_folder_is_made_at_a_launch_and_keeps_what_it_holds() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path().join("run");
        fs::create_dir(&run).unwrap();
        let paths = run_paths(&run);
        clear_stamps(&paths).unwrap();
        used_folder(&paths).unwrap();
        assert!(paths.guard_used.is_dir());
        assert_eq!(mode(&paths.guard_used), 0o700);
        fs::write(paths.guard_used.join("taken"), "{}").unwrap();
        used_folder(&paths).unwrap();
        assert!(paths.guard_used.join("taken").is_file());
        // One that is no plain folder is refused, and left as it is.
        fs::remove_dir_all(&paths.guard_used).unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &paths.guard_used).unwrap();
        assert!(used_folder(&paths).is_err());
        fs::remove_file(&paths.guard_used).unwrap();
        fs::write(&paths.guard_used, "").unwrap();
        assert!(used_folder(&paths).is_err());
        assert!(paths.guard_used.is_file());
    }
}
