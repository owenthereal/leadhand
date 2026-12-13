//! The launch's refusals (spec 1.7, C40; D3, D14): what decides, before the supervisor starts,
//! whether a guarded launch may go on.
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

use std::ffi::OsString;

use serde_json::Value;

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
}
