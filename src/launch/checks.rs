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
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::settings::user_settings_path;
use super::trusted::{claude_dir_in, home_in, shown};
use super::{CLAUDE_BIN, SIGNING_SOCKETS, Session};
use crate::engine::cards::Run;
use crate::error::{Error, Result};
use crate::route::{RoleRoute, Via, routes_to};
use crate::testing;

mod policy;

pub(crate) use policy::ManagedPlaces;
use policy::managed_documents;
pub use policy::policy_problem;
pub(crate) use policy::{PolicyBasis, basis_problem};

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
                .and_then(|s| versions(s.claude.as_os_str(), &s.env).err())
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
                    login(s.claude.as_os_str(), &s.env, &var, &ManagedPlaces::here())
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
fn login(
    program: &OsStr,
    env: &[(OsString, OsString)],
    session: Var,
    places: &ManagedPlaces,
) -> Option<String> {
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
    match ask(program, &["auth", "status"], env, ASK_DEADLINE) {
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
fn versions(program: &OsStr, env: &[(OsString, OsString)]) -> Result<()> {
    let printed = ask(program, &["--version"], env, ASK_DEADLINE)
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
    // Keep naming the CLI command in refusals, even for a versioned installation.
    let named = format!("`{CLAUDE_BIN} {}`", args.join(" "));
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
        .map_err(|e| format!("{named} can't be run at {}: {e}", shown(program.as_ref())))?;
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

    pub(super) fn vars(pairs: &[(&str, &str)]) -> HashMap<String, OsString> {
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
