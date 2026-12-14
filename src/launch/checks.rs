//! The launch's refusals (spec 1.7, C40; D3, D14): what decides, before the supervisor starts,
//! whether a guarded launch may go on.
//!
//! `before_launch` makes them in this order (ruling 4), each refusal naming only what it found:
//! the platform, the Codex routes, the guard's planning of the session (`launch::Session`, whose
//! refusal is the launch's), Claude Code's version, the managed policy, the login. The first two
//! need nothing of the session; the version and the login ask `claude`, which only they run
//! before every refusal has passed. An unguarded launch makes the same checks and refuses none:
//! it records the ID of each a guarded launch would have refused (ruling 5), and a check it
//! can't make is one of those.
//!
//! **The platform** (`platform_problem`, D14): a guarded launch is refused anywhere but macOS
//! until a live probe has observed the run guard there. A testing build's
//! `LEADHAND_TEST_PLATFORM` names the system it takes this one for.
//!
//! **The Codex routes** (`codex_routes`, D3): until the Codex worker's guard exists (PR 2), a
//! run any of whose roles can resolve to Codex, by its own routes, by escalation or by a card's
//! `Route:` pin, is refused, naming them, with the `claude-only` preset as the way on for a new
//! run.
//!
//! **Claude Code's version** (`versions`): `claude --version`, run as the session's `claude`
//! runs, must name `MIN_CLAUDE` or later; a version it can't tell is refused too. Codex's floor
//! is the Codex route's (PR 2): a guarded launch with any Codex route is refused before
//! versions are read (D3).
//!
//! **The managed policy** (`policy_problem`): every managed source Claude Code reads on this
//! platform, which leadhand must be able to read and find compatible. A cached policy a server
//! delivered (`remote-settings.json` or `policy-limits.json` in Claude Code's folder), an MDM
//! profile (`com.anthropic.claudecode` in macOS's managed preferences, which leadhand can't
//! read) and a managed MCP configuration (whose servers run outside the sandbox) are refused
//! wherever they are. The managed settings files (`managed-settings.json`, then each
//! `managed-settings.d/*.json` but hidden ones, in name order) may hold only what takes away
//! and nothing the guard needs: `permissions.deny`, the sandbox's `denyWrite`, `denyRead` and
//! `deniedDomains`, the sandbox on and unescapable (`enabled` and `failIfUnavailable` true,
//! `allowUnsandboxedCommands` false, `filesystem.disabled` false) and hooks on
//! (`disableAllHooks` and `allowManagedHooksOnly` false). Any other key refuses the launch,
//! naming it: an exclusion, a grant, a helper program that computes the policy
//! (`policyHelper`), a key leadhand doesn't know. So does a source that can't be read or isn't
//! a JSON object, a denial that would deny a folder the run's workers must write
//! (`settings::denied_grant`), and a relative sandbox path, whose folder the documentation
//! doesn't give.
//!
//! **The login** (`login_problem`): `claude auth status`'s answer, read strictly. A login goes
//! on when it is an individual claude.ai subscription (`authMethod` `claude.ai`, `apiProvider`
//! `firstParty`, `subscriptionType` `pro`, `max` or `ultra`), or a cloud provider used
//! directly (`authMethod` `third_party`, one provider's own switch on in the session's
//! environment, and `apiProvider` that provider's), and nothing names a Claude apps gateway: no
//! settings source sets `forceLoginMethod` to `gateway`, `forceLoginGatewayUrl` or
//! `gatewayInternalNetworks`, and the answer mentions no gateway. A Team or Enterprise
//! subscription, an API key (or its helper) and an OAuth token can all receive managed
//! settings from a server, so they are refused; so is an answer leadhand can't read or doesn't
//! know (`CANNOT_TELL`). `docs/compatibility.md`, "The launch's refusals", cites the
//! documentation each rule comes from.

use std::ffi::{OsStr, OsString};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use super::settings::{denied_grant, user_settings_path};
use super::trusted::{Trusted, claude_dir_in, home_in, shown};
use super::{CLAUDE_BIN, SIGNING_SOCKETS, Session};
use crate::engine::cards::Run;
use crate::error::{Error, Result};
use crate::route::{RoleRoute, Via, routes_to};
use crate::testing;

/// The refusals' IDs, as an unguarded launch records them in `launched`'s `passed`.
pub const PLATFORM_ID: &str = "unobserved_platform";
pub const CODEX_ID: &str = "codex_routes";
pub const VERSION_ID: &str = "claude_version";
pub const POLICY_ID: &str = "managed_policy";
pub const LOGIN_ID: &str = "login";

/// The oldest Claude Code a guarded launch takes.
pub const MIN_CLAUDE: &str = "2.1.322";
/// The refusal off macOS (D14).
pub const NOT_OBSERVED: &str = "the run guard has not been observed on Linux yet";
/// How long `claude --version` and `claude auth status` may take each.
const ASK_DEADLINE: Duration = Duration::from_secs(30);

/// The refusal of a login leadhand can't place.
pub const CANNOT_TELL: &str = "cannot tell whether this login can receive managed settings";

/// The individual claude.ai subscriptions, as `subscriptionType` names them.
const INDIVIDUAL_PLANS: [&str; 3] = ["pro", "max", "ultra"];
/// The subscriptions of an organization, which its server can send managed settings to.
const ORGANIZATION_PLANS: [&str; 2] = ["team", "enterprise"];
/// The cloud providers' own switches, each with the `apiProvider` it gives.
const PROVIDER_SWITCHES: [(&str, &str); 3] = [
    ("CLAUDE_CODE_USE_BEDROCK", "bedrock"),
    ("CLAUDE_CODE_USE_VERTEX", "vertex"),
    ("CLAUDE_CODE_USE_FOUNDRY", "foundry"),
];
/// The settings keys that send a login to a Claude apps gateway.
const GATEWAY_KEYS: [&str; 2] = ["forceLoginGatewayUrl", "gatewayInternalNetworks"];

/// The cached policies a server delivers, in Claude Code's folder.
const SERVER_CACHES: [&str; 2] = ["remote-settings.json", "policy-limits.json"];
/// The MDM profile's file, in macOS's managed preferences folder or a user's folder there.
const MDM_PROFILE: &str = "com.anthropic.claudecode.plist";

/// A variable of the session's environment, by name.
type Var<'e> = &'e dyn Fn(&str) -> Option<OsString>;

/// One refusal of a guarded launch's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// The ID an unguarded launch records it by in `passed`; `None` for the guard's planning of
    /// the session, whose refusal the launch makes in its place here.
    pub id: Option<&'static str>,
    pub text: String,
    /// Whether a new run of the deck could be guarded: the Codex route's, once the preset is
    /// changed.
    pub start_new: bool,
}

/// A check of `before_launch`'s: the refusals it finds, when it is reached.
type Check<'a> = Box<dyn FnOnce() -> Vec<Refusal> + 'a>;

/// The refusals a guarded launch of `run` meets, in their order (the module's): `run` is `None`
/// when the run can't be loaded (an unguarded launch goes on all the same), and `planned` is
/// the guarded session as `launch` plans it, or its planning's refusal. Lazy: each check is
/// made when the iterator reaches it, so a guarded launch, which stops at the first refusal,
/// runs nothing after it.
pub(crate) fn before_launch<'a>(
    run: Option<&'a Run>,
    planned: &'a std::result::Result<Session, String>,
) -> impl Iterator<Item = Refusal> + 'a {
    let refusal = |id, text| Refusal {
        id: Some(id),
        text,
        start_new: false,
    };
    let session = planned.as_ref().ok();
    let checks: Vec<Check<'a>> = vec![
        Box::new(move || {
            platform_problem()
                .map(|t| refusal(PLATFORM_ID, t))
                .into_iter()
                .collect()
        }),
        Box::new(move || {
            let text = match run {
                Some(run) => codex_problem(&codex_routes(run)),
                None => Some("cannot tell which routes this run can take".into()),
            };
            text.map(|text| Refusal {
                id: Some(CODEX_ID),
                text,
                start_new: true,
            })
            .into_iter()
            .collect()
        }),
        Box::new(move || match planned {
            Ok(_) => Vec::new(),
            // What needs the session can't be checked.
            Err(text) => std::iter::once(Refusal {
                id: None,
                text: text.clone(),
                start_new: false,
            })
            .chain([VERSION_ID, POLICY_ID, LOGIN_ID].map(|id| {
                refusal(
                    id,
                    format!("the session can't be planned to check it: {text}"),
                )
            }))
            .collect(),
        }),
        Box::new(move || {
            session
                .and_then(|s| versions(&s.env).err())
                .map(|e| refusal(VERSION_ID, e.message))
                .into_iter()
                .collect()
        }),
        Box::new(move || {
            session
                .and_then(|s| {
                    policy_problem(&s.trusted, &|name| {
                        s.session_env.get(name).map(OsStr::to_os_string)
                    })
                })
                .map(|t| refusal(POLICY_ID, t))
                .into_iter()
                .collect()
        }),
        Box::new(move || {
            session
                .and_then(|s| {
                    let var = |name: &str| s.session_env.get(name).map(OsStr::to_os_string);
                    login(&s.env, &var, &ManagedPlaces::here())
                })
                .map(|t| refusal(LOGIN_ID, t))
                .into_iter()
                .collect()
        }),
    ];
    checks.into_iter().flat_map(|check| check())
}

/// Every way a role of `run` can resolve to Codex (D3): by its own routes in the run's
/// configuration, by escalation, or by a card's `Route:` pin.
pub fn codex_routes(run: &Run) -> Vec<RoleRoute> {
    routes_to(&run.config, &run.deck.cards, "codex")
}

/// The Codex route's refusal (D3) of a run whose roles can resolve to Codex by `routes`: the
/// roles, each with how, and the `claude-only` preset as the way on; `None` for no route.
fn codex_problem(routes: &[RoleRoute]) -> Option<String> {
    if routes.is_empty() {
        return None;
    }
    let mut text = String::from(
        "this run can route workers to Codex, which the run guard doesn't hold yet. These of \
         its roles can resolve to Codex:",
    );
    let mut roles: Vec<&str> = Vec::new();
    for route in routes {
        if !roles.contains(&route.role) {
            roles.push(route.role);
        }
    }
    for role in roles {
        let ways: Vec<String> = routes
            .iter()
            .filter(|route| route.role == role)
            .map(|route| match route.via {
                Via::Own => "its own routes".to_string(),
                Via::Escalation(to) => format!("escalation to {to}"),
                Via::Pin(card) => format!("card {card}'s Route pin"),
            })
            .collect();
        text.push_str(&format!("\n  {role}: {}", ways.join(", ")));
    }
    // The preset as `docs/cli-contract.md` (section 4) documents choosing it.
    text.push_str(
        "\nTo launch guarded, choose the claude-only preset: set preset = \"claude-only\" in \
         leadhand's configuration file ($LEADHAND_CONFIG, else ~/.config/leadhand/config.toml) \
         or in the repository's .leadhand.toml, with no Codex route of your own and no card's \
         Route pinned to Codex. A run keeps the configuration it started with, so then start a \
         new run of its deck.",
    );
    Some(text)
}

/// The login check as the session would make it (`login_problem`): `claude auth status` asked as
/// `ask` runs it with `env`; the settings sources a gateway can be named in, the managed
/// settings files in `places` and the user settings of the launcher's and the session's Claude
/// Code folders; and the session's environment `session`. A source that can't be read, and an
/// answer that doesn't come, leave the login one leadhand can't place.
fn login(env: &[(OsString, OsString)], session: Var, places: &ManagedPlaces) -> Option<String> {
    let cannot = |why: String| Some(format!("{CANNOT_TELL}: {why}"));
    let mut sources: Vec<Value> = match managed_documents(&places.folder) {
        Ok(documents) => documents
            .into_iter()
            .map(|(_, doc)| Value::Object(doc))
            .collect(),
        Err(why) => return cannot(why),
    };
    let mut files = vec![user_settings_path()];
    match home_in(session).and_then(|home| claude_dir_in(session, &home)) {
        Ok(dir) if files.contains(&dir.join("settings.json")) => {}
        Ok(dir) => files.push(dir.join("settings.json")),
        Err(e) => return cannot(e.message),
    }
    for file in files {
        match std::fs::read(&file) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(source) => sources.push(source),
                Err(e) => return cannot(format!("{} is not JSON: {e}", shown(&file))),
            },
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return cannot(format!("{} can't be read: {e}", shown(&file))),
        }
    }
    match ask(
        OsStr::new(CLAUDE_BIN),
        &["auth", "status"],
        env,
        ASK_DEADLINE,
    ) {
        Ok(answer) => login_problem(&answer, &sources, session),
        Err(why) => cannot(why),
    }
}

/// Why a guarded launch can't run on this system: anywhere but macOS (D14). A testing build's
/// `LEADHAND_TEST_PLATFORM` names the system it takes this one for.
pub fn platform_problem() -> Option<String> {
    platform_problem_on(testing::platform().unwrap_or(std::env::consts::OS))
}

fn platform_problem_on(os: &str) -> Option<String> {
    (os != "macos").then(|| NOT_OBSERVED.to_string())
}

/// Refuses a Claude Code older than `MIN_CLAUDE`, or one whose version can't be told: the
/// error is the refusal's text. `claude --version` runs as the session's `claude` does, with
/// `env` set over the launcher's environment (`ask`).
pub fn versions(env: &[(OsString, OsString)]) -> Result<()> {
    let printed = ask(OsStr::new(CLAUDE_BIN), &["--version"], env, ASK_DEADLINE)
        .map_err(|why| Error::msg(format!("cannot tell Claude Code's version: {why}")))?;
    match version_problem(&printed) {
        None => Ok(()),
        Some(text) => Err(Error::msg(text)),
    }
}

/// Why the version `claude --version` printed (`printed`) isn't one a guarded launch takes.
fn version_problem(printed: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(printed);
    let word = text.split_whitespace().next().unwrap_or("");
    let (Some(version), Some(floor)) = (triple(word), triple(MIN_CLAUDE)) else {
        return Some(format!(
            "cannot tell Claude Code's version: `claude --version` printed {:?}",
            text.trim_end()
        ));
    };
    (version < floor).then(|| {
        format!(
            "Claude Code {word} is older than {MIN_CLAUDE}, the oldest a guarded launch takes; \
             update it with: claude update"
        )
    })
}

/// `major.minor.patch`, each a plain number.
fn triple(word: &str) -> Option<[u64; 3]> {
    let mut parts = word.split('.').map(|p| {
        p.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| p.parse::<u64>().ok())
            .flatten()
    });
    let triple = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(triple)
}

/// What `program args` printed on its standard output, run as the session's `claude` runs: the
/// launcher's environment with `env` set over it and the signing sockets removed. It runs in
/// `/`, where no project's settings apply (the guarded session reads none), with nothing on
/// its standard input and its standard error dropped. The reason as text when it can't be run,
/// exits unsuccessfully, or doesn't finish and close its output within `deadline`.
fn ask(
    program: &OsStr,
    args: &[&str],
    env: &[(OsString, OsString)],
    deadline: Duration,
) -> std::result::Result<Vec<u8>, String> {
    let mut words = vec![program.to_string_lossy().into_owned()];
    words.extend(args.iter().map(|a| a.to_string()));
    let named = format!("`{}`", words.join(" "));
    let mut cmd = Command::new(program);
    cmd.args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for name in SIGNING_SOCKETS {
        cmd.env_remove(name);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("{named} can't be run: {e}"))?;
    let mut out = child.stdout.take().expect("its output is piped");
    let (tx, rx) = mpsc::channel();
    // Read apart, so an answer longer than the pipe holds can't stall the program.
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = tx.send(out.read_to_end(&mut bytes).map(|_| bytes));
    });
    let end = Instant::now() + deadline;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{named} did not finish within {} s",
                    deadline.as_secs_f64()
                ));
            }
            Err(e) => return Err(format!("{named} can't be waited for: {e}")),
        }
    };
    // Something it started may still hold its output open.
    let left = end.saturating_duration_since(Instant::now());
    let bytes = match rx.recv_timeout(left.max(Duration::from_secs(1))) {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(e)) => return Err(format!("{named}'s output can't be read: {e}")),
        Err(_) => {
            return Err(format!(
                "{named} did not finish within {} s",
                deadline.as_secs_f64()
            ));
        }
    };
    if !status.success() {
        return Err(format!("{named} failed ({status})"));
    }
    Ok(bytes)
}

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

/// Why the managed policy can't be verified for a session with the trusted list `t` and the
/// environment `env`, read from every managed source of this platform; `None` when it can.
pub fn policy_problem(t: &Trusted, env: Var) -> Option<String> {
    policy_problem_at(t, env, &ManagedPlaces::here())
}

/// `policy_problem`, with the managed sources in `places`.
pub(crate) fn policy_problem_at(t: &Trusted, env: Var, places: &ManagedPlaces) -> Option<String> {
    let found = |what: String| Some(format!("leadhand can't verify the managed policy: {what}"));
    // What a server delivered, kept in Claude Code's folder.
    let claude = match home_in(env).and_then(|home| claude_dir_in(env, &home)) {
        Ok(dir) => dir,
        Err(e) => return found(e.message),
    };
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
        if let Some(why) = document_problem(t, doc) {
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
type Document = (PathBuf, Map<String, Value>);

/// The managed settings files in `folder`, in the order Claude Code merges them:
/// `managed-settings.json`, then each `managed-settings.d/*.json` that isn't hidden, by name.
/// Each must be a JSON object (an empty file is `{}`); the reason as text when one isn't, or
/// can't be read.
fn managed_documents(folder: &Path) -> std::result::Result<Vec<Document>, String> {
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

/// Why the managed settings `doc` can't be verified for a session with the trusted list `t`,
/// as the end of a sentence naming its file; `None` when it only takes away.
fn document_problem(t: &Trusted, doc: &Map<String, Value>) -> Option<String> {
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
    let home = t.home().to_string_lossy();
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
    let (entry, key, root) = denied_grant(t, &absolute, &rules)?;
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

/// Why the login `claude auth status` reported (`auth_status`, its standard output) can receive
/// managed settings, or can't be placed; `None` when it goes on. `sources` are the settings
/// sources leadhand can read, searched for a gateway; `env` is the session's environment.
pub fn login_problem(auth_status: &[u8], sources: &[Value], env: Var) -> Option<String> {
    let cannot = |found: String| Some(format!("{CANNOT_TELL}: {found}"));
    let can = |found: String| {
        Some(format!(
            "this login can receive managed settings from a server or a gateway: {found}"
        ))
    };
    // A gateway named in a settings source sends the login there, whatever it reports.
    for source in sources {
        if source.get("forceLoginMethod").and_then(Value::as_str) == Some("gateway") {
            return can(
                "a settings source sets forceLoginMethod to \"gateway\", a Claude apps gateway's \
                 sign-in"
                    .into(),
            );
        }
        if let Some(key) = GATEWAY_KEYS.iter().find(|k| source.get(**k).is_some()) {
            return can(format!(
                "a settings source sets {key}, which names a Claude apps gateway"
            ));
        }
    }
    let Ok(answer) = serde_json::from_slice::<Value>(auth_status) else {
        return cannot("`claude auth status` did not print JSON".into());
    };
    if !answer.is_object() {
        return cannot("`claude auth status` did not print a JSON object".into());
    }
    if mentions_gateway(&answer) {
        return can("`claude auth status` reports a gateway".into());
    }
    let field = |name: &str| -> std::result::Result<&str, Option<String>> {
        match answer.get(name) {
            None => Err(cannot(format!("`claude auth status` gives no {name}"))),
            Some(Value::String(v)) => Ok(v),
            Some(v) => Err(cannot(format!(
                "`claude auth status` gives {name} {v}, which is not a string"
            ))),
        }
    };
    let unknown = |name: &str, v: &str| cannot(format!("{name} {v:?} is not one leadhand knows"));
    let switch = match provider_switch(env) {
        Ok(switch) => switch,
        Err(found) => return cannot(found),
    };
    let method = match field("authMethod") {
        Ok(method) => method,
        Err(problem) => return problem,
    };
    let provider = match field("apiProvider") {
        Ok(provider) => provider,
        Err(problem) => return problem,
    };
    match method {
        "claude.ai" => {
            if let Some((name, _)) = switch {
                return cannot(format!(
                    "{name} is on, yet `claude auth status` reports a claude.ai login"
                ));
            }
            if provider != "firstParty" {
                return unknown("apiProvider", provider);
            }
            let plan = match field("subscriptionType") {
                Ok(plan) => plan,
                Err(problem) => return problem,
            };
            if INDIVIDUAL_PLANS.contains(&plan) {
                None
            } else if ORGANIZATION_PLANS.contains(&plan) {
                can(format!(
                    "it is a claude.ai {plan} subscription (subscriptionType {plan:?}), whose \
                     organization's server can send managed settings"
                ))
            } else {
                unknown("subscriptionType", plan)
            }
        }
        "api_key" | "api_key_helper" => can(format!("it is an API key (authMethod {method:?})")),
        "oauth_token" => can(format!("it is an OAuth token (authMethod {method:?})")),
        "third_party" => match switch {
            None => cannot(format!(
                "`claude auth status` reports a cloud provider, and no provider's own switch \
                 ({}) is on",
                PROVIDER_SWITCHES.map(|(name, _)| name).join(", ")
            )),
            Some((name, expected)) if provider != expected => cannot(format!(
                "apiProvider {provider:?} is not {expected:?}, the provider {name} turns on"
            )),
            Some(_) => None,
        },
        other => unknown("authMethod", other),
    }
}

/// The provider whose own switch is on in `env` (its variable and its `apiProvider`), `None`
/// when none is; the reason as text when the switches can't be read: one set to a value that is
/// neither on (`1`, `true`) nor off (`0`, `false`, empty), or two on.
fn provider_switch(env: Var) -> std::result::Result<Option<(&'static str, &'static str)>, String> {
    let mut on = None;
    for (name, provider) in PROVIDER_SWITCHES {
        let Some(value) = env(name) else { continue };
        match value.to_str() {
            Some("" | "0" | "false") => {}
            Some("1" | "true") => {
                if let Some((first, _)) = on {
                    return Err(format!("both {first} and {name} are on"));
                }
                on = Some((name, provider));
            }
            _ => {
                return Err(format!(
                    "{name} is {:?}, neither on nor off",
                    value.to_string_lossy()
                ));
            }
        }
    }
    Ok(on)
}

/// Whether a key or a string anywhere in `v` mentions a gateway.
fn mentions_gateway(v: &Value) -> bool {
    let named = |text: &str| text.to_ascii_lowercase().contains("gateway");
    match v {
        Value::String(text) => named(text),
        Value::Array(items) => items.iter().any(mentions_gateway),
        Value::Object(map) => map.iter().any(|(k, v)| named(k) || mentions_gateway(v)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    fn vars(pairs: &[(&str, &str)]) -> HashMap<String, OsString> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect()
    }

    /// `login_problem` of the answer `answer` with the sources `sources`, in an environment of
    /// `pairs`.
    fn login(answer: &Value, sources: &[Value], pairs: &[(&str, &str)]) -> Option<String> {
        let env = vars(pairs);
        let text = serde_json::to_vec(answer).unwrap();
        login_problem(&text, sources, &|name| env.get(name).cloned())
    }

    fn subscription(plan: &str) -> Value {
        json!({
            "loggedIn": true,
            "authMethod": "claude.ai",
            "apiProvider": "firstParty",
            "subscriptionType": plan,
            "configDirectory": "/home/someone/.claude",
        })
    }

    fn provider(name: &str) -> Value {
        json!({"loggedIn": true, "authMethod": "third_party", "apiProvider": name})
    }

    #[track_caller]
    fn refused(problem: Option<String>, naming: &str) {
        let text = problem.expect("refused");
        assert!(!text.starts_with(CANNOT_TELL), "{text}");
        assert!(text.contains(naming), "{naming}: {text}");
    }

    #[track_caller]
    fn cannot_tell(problem: Option<String>, naming: &str) {
        let text = problem.expect("refused");
        assert!(text.starts_with(&format!("{CANNOT_TELL}: ")), "{text}");
        assert!(text.contains(naming), "{naming}: {text}");
    }

    #[test]
    fn an_individual_claude_ai_subscription_goes_on() {
        for plan in ["pro", "max", "ultra"] {
            assert_eq!(login(&subscription(plan), &[], &[]), None, "{plan}");
        }
        // Settings that name no gateway change nothing.
        let sources = [
            json!({"forceLoginMethod": "claudeai", "model": "opus"}),
            json!({}),
        ];
        assert_eq!(login(&subscription("max"), &sources, &[]), None);
    }

    #[test]
    fn a_team_or_enterprise_subscription_is_refused() {
        for plan in ["team", "enterprise"] {
            refused(login(&subscription(plan), &[], &[]), plan);
        }
    }

    #[test]
    fn an_api_key_its_helper_and_an_oauth_token_are_refused() {
        for method in ["api_key", "api_key_helper", "oauth_token"] {
            let answer =
                json!({"loggedIn": true, "authMethod": method, "apiProvider": "firstParty"});
            refused(login(&answer, &[], &[]), method);
        }
    }

    #[test]
    fn a_provider_used_directly_goes_on_when_nothing_names_a_gateway() {
        for (switch, name) in PROVIDER_SWITCHES {
            for on in ["1", "true"] {
                assert_eq!(
                    login(&provider(name), &[json!({"model": "x"})], &[(switch, on)]),
                    None,
                    "{switch}={on}"
                );
            }
        }
    }

    #[test]
    fn a_gateway_named_anywhere_is_refused() {
        let on = [("CLAUDE_CODE_USE_BEDROCK", "1")];
        let answer = provider("bedrock");
        for source in [
            json!({"forceLoginMethod": "gateway"}),
            json!({"forceLoginGatewayUrl": "https://gateway.example"}),
            json!({"gatewayInternalNetworks": ["10.0.0.0/8"]}),
        ] {
            let key = source.as_object().unwrap().keys().next().unwrap().clone();
            refused(login(&answer, &[json!({}), source.clone()], &on), &key);
            // An individual subscription too: the gateway would be its login.
            refused(login(&subscription("max"), &[source], &[]), &key);
        }
        // A gateway sign-in the answer reports, by a key or a value.
        let mut signed_in = provider("bedrock");
        signed_in["gatewayUrl"] = json!("https://gw.example");
        refused(login(&signed_in, &[], &on), "gateway");
        let mut signed_in = subscription("max");
        signed_in["loginMethod"] = json!("Claude apps Gateway");
        refused(login(&signed_in, &[], &on), "gateway");
    }

    #[test]
    fn an_answer_leadhand_cant_read_or_doesnt_know_is_refused() {
        let env = HashMap::<String, OsString>::new();
        let var = |name: &str| env.get(name).cloned();
        for text in [&b"not json"[..], b"", b"[1, 2]", b"\"claude.ai\""] {
            let problem = login_problem(text, &[], &var);
            cannot_tell(problem, "");
        }
        // A field missing.
        for field in ["authMethod", "apiProvider", "subscriptionType"] {
            let mut answer = subscription("max");
            answer.as_object_mut().unwrap().remove(field);
            cannot_tell(login(&answer, &[], &[]), field);
        }
        cannot_tell(
            login(
                &json!({"authMethod": "third_party"}),
                &[],
                &[("CLAUDE_CODE_USE_VERTEX", "1")],
            ),
            "apiProvider",
        );
        // A value not on the list.
        cannot_tell(login(&subscription("free"), &[], &[]), "free");
        cannot_tell(login(&subscription(""), &[], &[]), "subscriptionType");
        let mut answer = subscription("max");
        answer["apiProvider"] = json!("bedrock");
        cannot_tell(login(&answer, &[], &[]), "bedrock");
        for method in ["none", "sso", ""] {
            let answer = json!({"authMethod": method, "apiProvider": "firstParty"});
            cannot_tell(login(&answer, &[], &[]), "authMethod");
        }
        let mut answer = subscription("max");
        answer["authMethod"] = json!(1);
        cannot_tell(login(&answer, &[], &[]), "authMethod");
        // A provider without its switch, or with another provider's, or two switches on.
        cannot_tell(login(&provider("bedrock"), &[], &[]), "CLAUDE_CODE_USE_");
        cannot_tell(
            login(
                &provider("bedrock"),
                &[],
                &[("CLAUDE_CODE_USE_VERTEX", "1")],
            ),
            "bedrock",
        );
        cannot_tell(
            login(
                &provider("bedrock"),
                &[],
                &[
                    ("CLAUDE_CODE_USE_BEDROCK", "1"),
                    ("CLAUDE_CODE_USE_VERTEX", "1"),
                ],
            ),
            "CLAUDE_CODE_USE_VERTEX",
        );
        cannot_tell(
            login(
                &provider("bedrock"),
                &[],
                &[("CLAUDE_CODE_USE_BEDROCK", "yes")],
            ),
            "CLAUDE_CODE_USE_BEDROCK",
        );
        // A claude.ai login with a provider's switch on is not one the documentation describes.
        cannot_tell(
            login(
                &subscription("max"),
                &[],
                &[("CLAUDE_CODE_USE_FOUNDRY", "1")],
            ),
            "CLAUDE_CODE_USE_FOUNDRY",
        );
        // A switch set off is no switch.
        assert_eq!(
            login(
                &subscription("max"),
                &[],
                &[
                    ("CLAUDE_CODE_USE_BEDROCK", "0"),
                    ("CLAUDE_CODE_USE_VERTEX", "")
                ]
            ),
            None
        );
    }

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

    // -- The Codex routes

    #[test]
    fn the_codex_refusal_names_each_role_with_every_way_it_resolves_to_codex() {
        let route = |role, via| RoleRoute { role, via };
        let routes = [
            route("implementer", Via::Escalation("implementer_hard")),
            route("implementer", Via::Pin(2)),
            route("implementer", Via::Pin(5)),
            route("verifier", Via::Own),
        ];
        let text = codex_problem(&routes).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.get(1..3),
            Some(
                &[
                    "  implementer: escalation to implementer_hard, card 2's Route pin, card 5's \
                     Route pin",
                    "  verifier: its own routes",
                ][..]
            )
        );
        assert_eq!(lines.len(), 4, "{text}");
        assert!(lines[3].starts_with("To launch guarded, choose the claude-only preset"));
        assert_eq!(codex_problem(&[]), None);
    }

    // -- The platform, the version, and asking `claude`

    #[test]
    fn a_system_other_than_macos_is_refused() {
        assert_eq!(platform_problem_on("macos"), None);
        for os in ["linux", "freebsd", ""] {
            assert_eq!(
                platform_problem_on(os).as_deref(),
                Some(NOT_OBSERVED),
                "{os}"
            );
        }
        assert_eq!(
            NOT_OBSERVED,
            "the run guard has not been observed on Linux yet"
        );
    }

    #[test]
    fn a_claude_code_older_than_the_floor_or_of_a_version_it_cant_tell_is_refused() {
        assert_eq!(MIN_CLAUDE, "2.1.322");
        for printed in [
            "2.1.322 (Claude Code)\n",
            "2.1.346 (Claude Code)\n",
            "2.2.0 (Claude Code)",
            "3.0.0\n",
            "2.1.1000 (Claude Code)\n",
        ] {
            assert_eq!(version_problem(printed.as_bytes()), None, "{printed}");
        }
        for printed in [
            "2.1.321 (Claude Code)\n",
            "2.0.999 (Claude Code)",
            "1.9.400",
        ] {
            let text = version_problem(printed.as_bytes()).expect(printed);
            let shown = printed.split(' ').next().unwrap().trim();
            assert_eq!(
                text,
                format!(
                    "Claude Code {shown} is older than {MIN_CLAUDE}, the oldest a guarded \
                     launch takes; update it with: claude update"
                ),
                "{printed}"
            );
        }
        for printed in [
            "",
            "Claude Code\n",
            "2.1 (Claude Code)",
            "2.1.x",
            "v2.1.346",
            "2.1.346.1",
        ] {
            let text = version_problem(printed.as_bytes()).expect(printed);
            assert!(
                text.starts_with("cannot tell Claude Code's version: "),
                "{printed:?}: {text}"
            );
        }
    }

    #[test]
    fn asking_takes_the_answer_of_a_command_that_finishes_and_refuses_any_other() {
        let sh = OsStr::new("/bin/sh");
        let env = [(
            OsString::from("ANSWER"),
            OsString::from("2.1.346 (Claude Code)"),
        )];
        let second = Duration::from_secs(10);
        // The variables set over the launcher's, in `/`.
        let out = ask(
            sh,
            &["-c", "printf '%s|%s' \"$ANSWER\" \"$PWD\""],
            &env,
            second,
        );
        assert_eq!(out.unwrap(), b"2.1.346 (Claude Code)|/");
        // An unsuccessful exit, a program that can't run, and one that doesn't finish in time.
        let why = ask(sh, &["-c", "echo answer; exit 3"], &env, second).unwrap_err();
        assert!(why.contains("exit"), "{why}");
        let why = ask(
            OsStr::new("/nonexistent/claude"),
            &["--version"],
            &env,
            second,
        )
        .unwrap_err();
        assert!(why.contains("/nonexistent/claude"), "{why}");
        let started = Instant::now();
        let why = ask(sh, &["-c", "sleep 30"], &env, Duration::from_millis(300)).unwrap_err();
        assert!(why.contains("did not finish"), "{why}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }
}
