//! Whether a tool call may go on (spec 1.4 for a worker, 1.5 for the supervisor).
//!
//! [`decide`] reads nothing but its arguments, with one exception: where a file tool's path
//! leads is asked of the file system, so that a link, another spelling or a second name
//! can't pass for what it isn't. It writes nothing, and it has no answer that lets through
//! a tool, a key or a shape of input it doesn't know.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};

use super::words::read;
use super::{Agent, HookInput, Refusal, Who, rule, split};

/// What a decision rests on beside the call itself: the run's state and the launch's
/// settings, as the caller read them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Facts {
    /// The absolute path of leadhand's CLI, as the run's commands spell it.
    pub cli: PathBuf,
    /// The checkout the run's workers write in.
    pub workspace: PathBuf,
    /// The paths the session's settings deny reading.
    pub deny_read: Vec<PathBuf>,
    pub issued: Issued,
}

/// What the engine has issued and not yet seen done.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Issued {
    /// The dispatches the engine issued that have not started.
    pub dispatches: Vec<IssuedDispatch>,
    /// The resumes the engine issued that have not started.
    pub resumes: Vec<IssuedResume>,
    /// The dispatch line of each Codex dispatch that is still open.
    pub codex_lines: Vec<String>,
    /// The reply file of each dispatch that has started and has no result.
    pub reply_files: Vec<PathBuf>,
    /// The launch probe's command, while the probe is due.
    pub probe: Option<String>,
}

/// A dispatch action, as far as the supervisor's Agent call repeats it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssuedDispatch {
    /// The action's `agent`.
    pub agent_type: String,
    /// The action's `agent_model`.
    pub model: Option<String>,
    /// The action's `agent_effort`.
    pub effort: Option<String>,
    /// The action's `message`.
    pub message: String,
}

/// A dispatch action with a resume, as far as the supervisor's SendMessage call repeats it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssuedResume {
    /// The action's `resume.worker_id`.
    pub worker: String,
    /// The action's `message`.
    pub message: String,
}

/// The guard's answer for one call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// The guard has no objection: the call goes on to Claude Code's own permission flow.
    Pass,
    Deny(Refusal),
    /// A call of leadhand's CLI that the guard has checked, as its words. The caller
    /// rewrites the command to carry the call's token, and allows it outright.
    Approve {
        argv: Vec<String>,
    },
}

/// Whether `who` may make the call `input`, given `facts`. Which hook the call reached makes
/// no difference to the answer: a PostToolUse input is judged as the call it reports.
pub fn decide(input: &HookInput, who: &Who, facts: &Facts) -> Decision {
    let answer = match who {
        Who::Worker(agent) => worker(input, *agent, facts),
        Who::Supervisor => supervisor(input, facts),
    };
    match answer {
        Ok(decision) => decision,
        Err(refusal) => Decision::Deny(refusal),
    }
}

fn deny(rule: &'static str, reason: impl Into<String>) -> Refusal {
    Refusal {
        rule,
        reason: reason.into(),
    }
}

/// Every key of `input` is one of `known`.
fn known_keys(input: &Map<String, Value>, known: &[&str]) -> Result<(), String> {
    match input.keys().find(|key| !known.contains(&key.as_str())) {
        Some(key) => Err(format!("the guard doesn't know the key {key:?}")),
        None => Ok(()),
    }
}

/// The text at `key`, which must be there.
fn text_at<'a>(input: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    match input.get(key) {
        Some(Value::String(text)) => Ok(text),
        Some(_) => Err(format!("`{key}` isn't text")),
        None => Err(format!("it has no `{key}`")),
    }
}

// ---- A worker (spec 1.4) ----

/// The call every worker makes to hand its reply back, which no agent file lists.
const HANDBACK: &str = "SubagentHandback";

/// A worker has the tools its agent file lists, each under the rule for it, and hands its
/// reply back.
fn worker(input: &HookInput, agent: Agent, facts: &Facts) -> Result<Decision, Refusal> {
    let tool = input.tool.as_str();
    if tool == HANDBACK {
        return handback(&input.input);
    }
    if !agent.tools().contains(&tool) {
        return Err(deny(
            rule::WORKER_TOOL,
            format!("{} has no tool {tool:?}", agent.agent_type()),
        ));
    }
    let cwd = input.cwd.as_deref();
    let input = &input.input;
    match tool {
        "Bash" => worker_bash(input, agent, facts),
        "Write" => worker_write(input, &["file_path", "content"], facts),
        "Edit" => {
            let keys = ["file_path", "old_string", "new_string", "replace_all"];
            worker_write(input, &keys, facts)
        }
        "Read" => worker_read(input, FileTool::Read, cwd, facts),
        "Grep" => worker_read(input, FileTool::Grep, cwd, facts),
        "Glob" => worker_read(input, FileTool::Glob, cwd, facts),
        // A tool an agent file lists and the guard has no rule for.
        _ => Err(deny(
            rule::WORKER_TOOL,
            format!("the guard has no rule for a worker's {tool:?}"),
        )),
    }
}

/// A worker's hand-back: the keys the saved input shows (`message`, which holds text), and
/// no other.
fn handback(input: &Map<String, Value>) -> Result<Decision, Refusal> {
    match known_keys(input, &["message"]).and_then(|()| text_at(input, "message")) {
        Ok(_) => Ok(Decision::Pass),
        Err(why) => Err(deny(
            rule::WORKER_TOOL,
            format!("a worker's {HANDBACK}: {why}"),
        )),
    }
}

/// The command of a Bash call whose keys are all ones the guard knows (spec 1.4: the command,
/// its description, its timeout and the background flag), each holding what that key holds.
/// Anything else is refused under `rule`: `dangerouslyDisableSandbox`, extra network hosts,
/// and whatever Claude Code adds later, until the guard learns it.
fn bash_command<'a>(input: &'a Map<String, Value>, rule: &'static str) -> Result<&'a str, Refusal> {
    for (key, value) in input {
        let fits = match key.as_str() {
            "command" | "description" => value.is_string(),
            "timeout" => value.is_number(),
            "run_in_background" => value.is_boolean(),
            _ => {
                let why = format!("the guard doesn't know the Bash key {key:?}");
                return Err(deny(rule, why));
            }
        };
        if !fits {
            let why = format!("the Bash key `{key}` holds what the guard doesn't know");
            return Err(deny(rule, why));
        }
    }
    match input.get("command") {
        Some(Value::String(command)) => Ok(command),
        Some(_) | None => Err(deny(rule, "the Bash call has no command")),
    }
}

/// leadhand's CLI as the facts spell it: an absolute path, as text. Without one the guard
/// can't tell a call of the CLI from any other command.
fn cli_of(facts: &Facts) -> Option<&str> {
    let cli = &facts.cli;
    cli.to_str()
        .filter(|_| cli.is_absolute() && cli.file_name().is_some())
}

/// The flag that carries a CLI call's token, which the guard alone adds.
const TOKEN_FLAG: &str = "--guard-token";

/// `word` is the token's flag, or a start of it that the CLI would take for it.
fn names_token(word: &str) -> bool {
    let flag = word.split_once('=').map_or(word, |(flag, _)| flag);
    flag.len() > 2 && TOKEN_FLAG.starts_with(flag)
}

/// The words of `command` when it is exactly one plain command.
fn plain_words(command: &str) -> Result<Vec<String>, String> {
    let words = split(command).map_err(|refusal| refusal.reason)?;
    let not_plain = "it isn't one plain command: a variable, a separator, a redirection, a \
                     substitution or a pattern stands in it";
    match <[Vec<String>; 1]>::try_from(words.commands) {
        Ok([argv]) if words.plain => Ok(argv),
        Ok(_) | Err(_) => Err(not_plain.to_string()),
    }
}

/// `argv`, the words of the plain command `command`, when they call the CLI at `cli` and
/// carry no token.
fn cli_call(command: &str, argv: Vec<String>, cli: &str) -> Result<Vec<String>, String> {
    if argv.first().map(String::as_str) != Some(cli) {
        return Err("its first word isn't leadhand's CLI".to_string());
    }
    if command.contains(TOKEN_FLAG) || argv.iter().any(|word| names_token(word)) {
        return Err(format!("it already has `{TOKEN_FLAG}`"));
    }
    Ok(argv)
}

fn worker_bash(
    input: &Map<String, Value>,
    agent: Agent,
    facts: &Facts,
) -> Result<Decision, Refusal> {
    let command = bash_command(input, rule::WORKER_BASH_KEY)?;
    let Some(cli) = cli_of(facts) else {
        let why = "the guard doesn't know where leadhand's CLI is";
        return Err(deny(rule::WORKER_BASH_CLI, why));
    };
    // The one exception (spec 1.4): the Codex proxy runs the dispatch line the engine
    // issued, byte for byte.
    let issued = facts.issued.codex_lines.iter().any(|line| line == command);
    if agent == Agent::Codex
        && issued
        && let Ok(argv) = plain_words(command).and_then(|argv| cli_call(command, argv, cli))
    {
        return Ok(Decision::Approve { argv });
    }
    let names_cli = || {
        deny(
            rule::WORKER_BASH_CLI,
            "a worker's command names leadhand's CLI",
        )
    };
    // The text holds the path anywhere, quoted or in a comment; or it does once its quote
    // signs are gone, as in `lead''hand` and `lead\hand`, which a shell reads as the path
    // wherever they stand.
    let bare = |text: &str| text.replace(['\'', '"', '\\'], "");
    if command.contains(cli) || bare(command).contains(&bare(cli)) {
        return Err(names_cli());
    }
    let seen = commands_of(command)?;
    for words in &seen.commands {
        if let Some(why) = publishes(words) {
            return Err(deny(rule::WORKER_BASH_PUBLISH, why));
        }
    }
    let leading = seen.assignments.iter().map(|word| (word, Stand::Leading));
    let given = seen.commands.iter().flat_map(|words| {
        let place = match words
            .iter()
            .any(|word| SETTERS.contains(&name_of(word).as_str()))
        {
            true => Stand::Given,
            false => Stand::Other,
        };
        words.iter().map(move |word| (word, place))
    });
    if let Some((word, _)) = leading
        .chain(given)
        .find(|(word, place)| gives_git_an_alias(word, *place))
    {
        let why =
            format!("it gives git an alias through its environment, which may be a push: {word:?}");
        return Err(deny(rule::WORKER_BASH_PUBLISH, why));
    }
    if seen.rough.iter().any(|text| may_give_git_an_alias(text)) {
        let why = "it gives git an alias through its environment, which may be a push";
        return Err(deny(rule::WORKER_BASH_PUBLISH, why));
    }
    Ok(Decision::Pass)
}

/// How many texts the guard reads for one command: the command, and each word in it that
/// could be a command of its own.
const TEXTS: usize = 256;

/// What the guard sees in a command.
struct Seen {
    commands: Vec<Vec<String>>,
    /// What stands before the command words: the assignments, as `NAME=value`.
    assignments: Vec<String>,
    /// The texts read roughly, as [`roughly`] reads them, whose words may part what a shell
    /// keeps whole.
    rough: Vec<String>,
}

/// Every command the guard can see in `command`: those [`split`] reads, and those in the
/// text of a word that holds more than one bare word, since `sh -c 'git push'` runs what its
/// quoted word says. Such a word is read like the command; when the reader refuses it, it is
/// read roughly instead, because a refusal there would refuse every quoted sentence. A
/// here-document's body is read as such a word is, quoted or not, since `sh <<'EOF'` runs it.
fn commands_of(command: &str) -> Result<Seen, Refusal> {
    let mut all = Seen {
        commands: Vec::new(),
        assignments: Vec::new(),
        rough: Vec::new(),
    };
    let mut seen = HashSet::new();
    let mut texts = vec![command.to_string()];
    while let Some(text) = texts.pop() {
        if seen.contains(&text) {
            continue;
        }
        if seen.len() == TEXTS {
            let why = "the guard can't read this command: it holds too many quoted commands";
            return Err(deny(rule::WORKER_BASH_SPLIT, why));
        }
        let (found, bodies) = match read(&text) {
            Ok(reading) => {
                all.assignments.extend(reading.assignments);
                (reading.words.commands, reading.bodies)
            }
            // Nothing is seen yet, so this is the command itself.
            Err(refusal) if seen.is_empty() => return Err(refusal),
            Err(_) => {
                let rough = roughly(&text);
                all.assignments.extend(rough.assignments);
                all.rough.extend(rough.rough);
                (rough.commands, Vec::new())
            }
        };
        for word in found.iter().flatten().chain(&bodies) {
            if *word != text && !is_token(word) {
                texts.push(word.clone());
            }
        }
        all.commands.extend(found);
        seen.insert(text);
    }
    Ok(all)
}

/// `word` is one bare word of the plainest kind: every shell reads it as it stands, and it
/// holds no second command.
fn is_token(word: &str) -> bool {
    word.chars()
        .all(|c| c.is_ascii_alphanumeric() || "_-./:,+@%=".contains(c))
}

/// The commands of a text [`split`] refuses, read roughly, both ways a shell may read its
/// line breaks: as they stand, and with each backslash before one that no backslash quotes
/// taken out with it, as a shell joins the two lines. What either reading finds is found.
fn roughly(text: &str) -> Seen {
    let mut rough = roughly_once(text);
    let joined = joined(text);
    if joined != text {
        let more = roughly_once(&joined);
        rough.commands.extend(more.commands);
        rough.assignments.extend(more.assignments);
        rough.rough.extend(more.rough);
    }
    rough
}

/// `text` with each backslash that comes right before a line break, and is quoted by no
/// backslash before it (an odd count of them stands there), taken out with the line break.
fn joined(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut backslashes = 0;
    for c in text.chars() {
        if c == '\n' && backslashes % 2 == 1 {
            out.pop();
            backslashes = 0;
            continue;
        }
        backslashes = if c == '\\' { backslashes + 1 } else { 0 };
        out.push(c);
    }
    out
}

/// One reading of a text [`split`] refuses: parted where a shell parts commands, each part's
/// words parted by blanks with their quote signs dropped, and what a shell reads before a
/// command word (its own words, an assignment) left out of the commands. What is left out is
/// kept among the assignments.
fn roughly_once(text: &str) -> Seen {
    let before = |word: &String| {
        let own = [
            "!", "coproc", "do", "elif", "else", "if", "then", "time", "until", "while",
        ];
        let assigns = word.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        own.contains(&word.as_str()) || assigns
    };
    let mut rough = Seen {
        commands: Vec::new(),
        assignments: Vec::new(),
        rough: Vec::new(),
    };
    for part in text.split([';', '|', '&', '(', ')', '{', '}', '`', '\n']) {
        let mut words: Vec<String> = part
            .split_whitespace()
            .map(|word| word.replace(['\'', '"', '\\'], ""))
            .filter(|word| !word.is_empty())
            .collect();
        let command = words.iter().position(|word| !before(word));
        let command = words.split_off(command.unwrap_or(words.len()));
        rough.assignments.extend(words);
        if !command.is_empty() {
            rough.commands.push(command);
        }
    }
    rough.rough.push(text.to_string());
    rough
}

/// The name a command word runs by: what follows its last `/`, in lower case, since a volume
/// that ignores case runs `GIT` as `git`.
fn name_of(word: &str) -> String {
    word.rsplit_once('/')
        .map_or(word, |(_, name)| name)
        .to_ascii_lowercase()
}

/// Commands that run their own words as a command, so that a command word may stand after
/// them. The list is short on purpose: it is no fence (spec 1.14), only the commands a
/// worker reaches for without meaning to get round anything.
const RUNNERS: [&str; 13] = [
    "bash", "command", "env", "eval", "exec", "nice", "nohup", "sh", "sudo", "time", "timeout",
    "xargs", "zsh",
];

/// Why the command `words` publishes, if it does (spec 1.4): `git` with a `push` subcommand,
/// or `gh` as a command word.
fn publishes(words: &[String]) -> Option<String> {
    let first = words.first()?;
    let command_words = if RUNNERS.contains(&name_of(first).as_str()) {
        words.len()
    } else {
        1
    };
    for (at, word) in words.iter().enumerate().take(command_words) {
        let name = name_of(word);
        if name == "gh" {
            return Some("it runs `gh`, which a worker may not".to_string());
        }
        if name == "git"
            && let Some(why) = git_pushes(&words[at + 1..])
        {
            return Some(why);
        }
    }
    let pushes = |word: &String| word.eq_ignore_ascii_case("push");
    if !is_token(first) && words[1..].iter().any(pushes) {
        let why = "it may be a `git push`: only a shell can tell its command word";
        return Some(why.to_string());
    }
    None
}

/// What a shell may make of a word something other than its text with: a parameter, a
/// substitution, braces, a pattern or a home folder.
const UNSURE: [char; 8] = ['$', '`', '{', '}', '*', '?', '[', '~'];

/// Commands whose words may set a variable for what they run or for the shell, so that a
/// word of theirs whose name only a shell can tell may be a setting.
const SETTERS: [&str; 7] = [
    "declare", "env", "export", "local", "readonly", "sudo", "typeset",
];

/// Where a word with an `=` in it stands.
#[derive(Clone, Copy)]
enum Stand {
    /// Before a command word, where a shell reads it as an assignment, so that `NAME[…]=`
    /// there sets a part of `NAME`.
    Leading,
    /// In a command one of whose words is one of [`SETTERS`].
    Given,
    /// Anywhere else, where it is program text, a URL or a pattern as often as not.
    Other,
}

/// `word` sets a variable through which git reads its configuration from the environment
/// (`GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_KEY_<n>`), or, where it may be a setting, one whose
/// name only a shell can tell, to a value that names an alias or that only a shell can tell;
/// or it sets a part of such a variable, by `+=` or a subscript, as zsh does, so that its
/// value is not all git reads. An alias given so may be a push, as one given with
/// `-c alias.*` may.
fn gives_git_an_alias(word: &str, stand: Stand) -> bool {
    let Some((name, value)) = word.split_once('=') else {
        return false;
    };
    let (name, appended) = match name.strip_suffix('+') {
        Some(name) => (name, true),
        None => (name, false),
    };
    // `NAME[…]`: the variable it sets a part of.
    let subscripted = name
        .split_once('[')
        .map(|(named, _)| named)
        .filter(|named| name.ends_with(']') && is_name(named));
    let numbered = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    let git_reads = |name: &str| {
        name == "GIT_CONFIG_PARAMETERS"
            || name.strip_prefix("GIT_CONFIG_KEY_").is_some_and(numbered)
    };
    if git_reads(subscripted.unwrap_or(name)) && (appended || subscripted.is_some()) {
        return true;
    }
    // A name only a shell can tell may be one of them once it is expanded, as
    // `GIT_CONFIG_{KEY,X}_0` is; but a subscript before a command word is no pattern.
    let unsure_name = match stand {
        Stand::Leading => subscripted.is_none() && name.contains(UNSURE),
        Stand::Given => name.contains(UNSURE),
        Stand::Other => false,
    };
    (git_reads(name) || unsure_name)
        && (value.to_ascii_lowercase().contains("alias.") || value.contains(UNSURE))
}

/// `text` is a shell variable's name: letters, digits and `_`, not starting with a digit.
fn is_name(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with(|c: char| c.is_ascii_digit())
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// `text`, read roughly, may give git an alias through its environment: it names a variable
/// through which git reads its configuration and holds an alias or what only a shell can
/// tell, or it holds an alias beside `GIT_CONFIG` or a brace that may make that name. Its
/// words are parted at blanks a quoted value may hold, and at braces, so it is judged whole.
fn may_give_git_an_alias(text: &str) -> bool {
    let alias = text.to_ascii_lowercase().contains("alias.");
    let names = text.contains("GIT_CONFIG_PARAMETERS") || text.contains("GIT_CONFIG_KEY_");
    (names && (alias || text.contains(UNSURE)))
        || (alias && (text.contains("GIT_CONFIG") || text.contains('{')))
}

/// git's options before its subcommand that take the next word as their value.
const GIT_VALUE_OPTIONS: [&str; 8] = [
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--config-env",
    "--super-prefix",
    "--attr-source",
];

/// git's options before its subcommand that take no word after them.
const GIT_OPTIONS: [&str; 20] = [
    "-v",
    "--version",
    "-h",
    "--help",
    "--html-path",
    "--man-path",
    "--info-path",
    "-p",
    "--paginate",
    "-P",
    "--no-pager",
    "--no-replace-objects",
    "--no-lazy-fetch",
    "--no-optional-locks",
    "--no-advice",
    "--bare",
    "--literal-pathspecs",
    "--glob-pathspecs",
    "--noglob-pathspecs",
    "--icase-pathspecs",
];

/// Why `args`, the words after `git`, make a push, if they do or may: the subcommand is
/// `push`, or the guard can't tell what the subcommand is.
fn git_pushes(args: &[String]) -> Option<String> {
    let pushes = |word: &String| word.eq_ignore_ascii_case("push");
    let alias = |value: &str| value.to_ascii_lowercase().starts_with("alias.");
    let mut rest = args.iter();
    while let Some(word) = rest.next() {
        if !word.starts_with('-') {
            return if pushes(word) {
                Some("it runs `git push`, which a worker may not".to_string())
            } else if !is_token(word) {
                Some("it may be a `git push`: only a shell can tell its subcommand".to_string())
            } else {
                None
            };
        }
        let (flag, joined) = match word.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (word.as_str(), None),
        };
        let value = if GIT_VALUE_OPTIONS.contains(&word.as_str()) {
            // Its value is the next word; with none, git runs nothing.
            Some(rest.next()?.as_str())
        } else if GIT_VALUE_OPTIONS.contains(&flag) && flag.starts_with("--") {
            joined
        } else if GIT_OPTIONS.contains(&word.as_str())
            || matches!(flag, "--exec-path" | "--list-cmds")
        {
            None
        } else {
            // An option the guard doesn't know may take the next word or not.
            let later = rest.as_slice();
            let may_push = later.iter().any(pushes) || !later.iter().all(|word| is_token(word));
            return may_push.then(|| {
                "it may be a `git push`: the guard doesn't know this git option".to_string()
            });
        };
        if matches!(flag, "-c" | "--config-env") && value.is_some_and(alias) {
            return Some("it gives git an alias, which may be a push".to_string());
        }
        if matches!(flag, "-c" | "--config-env") && value.is_some_and(|v| v.contains(UNSURE)) {
            let why = "it gives git a setting only a shell can tell, which may be an alias";
            return Some(why.to_string());
        }
        // Should a git take no value where this reader gives it one.
        if value.is_some_and(|value| value.eq_ignore_ascii_case("push")) {
            return Some("it may be a `git push`: `push` stands as an option's value".to_string());
        }
    }
    None
}

/// A path as the file system has it: its deepest part that exists, with every link in it
/// followed, and the names below that part, under none of which anything is found.
struct Place {
    real: PathBuf,
    missing: Vec<OsString>,
    /// `real` and every folder above it, from the root down, each with its identity.
    chain: Vec<(PathBuf, Id)>,
    /// The identity of everything the path went through to get to `real`: the folders above
    /// it, and those on the roads of its links, which need not be above it.
    through: Vec<Id>,
}

/// What tells one file from every other: its device and its inode.
type Id = (u64, u64);

fn id_of(file: &fs::Metadata) -> Id {
    (file.dev(), file.ino())
}

/// The most links one path is followed through. macOS follows 32 and Linux 40; past the
/// smaller, one of them doesn't open the path either.
const LINKS: usize = 32;

/// A walk down a path, a name at a time, the way the system walks it.
struct Walk {
    /// Where it stands: a path with no link on it.
    at: PathBuf,
    /// What it stood on to get there, the roads of the links it followed included.
    through: Vec<Id>,
    /// How many links it has followed.
    links: usize,
}

impl Walk {
    /// Steps onto `found`, which stands at `next` and is no link.
    fn onto(&mut self, next: PathBuf, found: &fs::Metadata) {
        self.through.push(id_of(found));
        self.at = next;
    }

    /// Follows the link at `link`, which stands in the folder the walk is in, a name of its
    /// text at a time, and stands where it leads. A `..` in the text steps up from where the
    /// walk stands by then, a path with no link on it. A link to nothing, one with no text
    /// and one with more than `LINKS` links behind it lead nowhere.
    fn follow(&mut self, link: &Path) -> Result<(), String> {
        let cant = |e: std::io::Error| format!("a link in it can't be followed ({})", e.kind());
        self.links += 1;
        if self.links > LINKS {
            return Err("a link in it leads on through too many links".to_string());
        }
        let text = fs::read_link(link).map_err(cant)?;
        if text.as_os_str().is_empty() {
            return Err("a link in it leads nowhere".to_string());
        }
        for part in text.components() {
            match part {
                Component::RootDir => self.at = PathBuf::from("/"),
                Component::CurDir => {}
                Component::ParentDir => {
                    self.at.pop();
                }
                Component::Normal(name) => {
                    let next = self.at.join(name);
                    let found = fs::symlink_metadata(&next).map_err(cant)?;
                    if found.file_type().is_symlink() {
                        self.follow(&next)?;
                    } else {
                        self.onto(next, &found);
                    }
                }
                Component::Prefix(_) => {
                    return Err("a link in it isn't a path the guard knows".to_string());
                }
            }
        }
        Ok(())
    }
}

/// Where `path` leads. It must be absolute and hold no `..`: what a `..` after a link means
/// is for the file system to say, and a tool's caller has no need of one. A link that leads
/// nowhere, or round in a ring, places nothing.
///
/// A link is followed here, a name at a time, and not by asking the system where the whole
/// path ends: that answer leaves out the folders a link's road goes through, and `/dev` and
/// `/proc` hold links that lead out of them again.
///
/// Neither does a path on which a name is found below a name that isn't. From the first
/// name not found, every longer part of the path must be not found too, down to the whole
/// path: that is what names still to be made look like. macOS finds
/// `/.vol/<device>/<inode>`, and what stands below it, under a `/.vol/<device>` it says isn't
/// there; such a path leads past every folder above the file, and a place worked out from
/// its names would be a wrong one.
fn place(path: &Path) -> Result<Place, String> {
    if !path.is_absolute() {
        return Err("it isn't an absolute path".to_string());
    }
    let mut walk = Walk {
        at: PathBuf::new(),
        through: Vec::new(),
        links: 0,
    };
    let mut missing = Vec::new();
    // The path as far as it is read, from the first name not found on.
    let mut beyond = PathBuf::new();
    for part in path.components() {
        match part {
            Component::RootDir => walk.at.push(part),
            Component::Normal(name) if missing.is_empty() => {
                let next = walk.at.join(name);
                match fs::symlink_metadata(&next) {
                    Ok(found) if found.file_type().is_symlink() => walk.follow(&next)?,
                    Ok(found) => walk.onto(next, &found),
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        missing.push(name.to_os_string());
                        beyond = next;
                    }
                    Err(e) => return Err(format!("it can't be looked at ({})", e.kind())),
                }
            }
            Component::Normal(name) => {
                beyond.push(name);
                match fs::symlink_metadata(&beyond) {
                    Err(e) if e.kind() == ErrorKind::NotFound => missing.push(name.to_os_string()),
                    Ok(_) => {
                        return Err("a name on it is found below a name that isn't".to_string());
                    }
                    Err(e) => return Err(format!("it can't be looked at ({})", e.kind())),
                }
            }
            Component::ParentDir => return Err("it holds a `..`".to_string()),
            Component::CurDir | Component::Prefix(_) => {
                return Err("it isn't a path the guard knows".to_string());
            }
        }
    }
    let real = walk.at;
    let mut chain = Vec::new();
    let mut at = PathBuf::new();
    for part in real.components() {
        at.push(part);
        let found = fs::symlink_metadata(&at)
            .map_err(|e| format!("it can't be looked at ({})", e.kind()))?;
        chain.push((at.clone(), id_of(&found)));
    }
    Ok(Place {
        real,
        missing,
        chain,
        through: walk.through,
    })
}

impl Place {
    /// This place is `outer` or lies in it. For an `outer` that exists, that is told by
    /// identity: one of this place's folders, or the place itself, is `outer`. For one that
    /// doesn't, both stand on the same folder, and this one's missing names start with
    /// `outer`'s (compared without regard to case, since the volume may not regard it).
    fn within(&self, outer: &Place) -> bool {
        let Some((_, outer_id)) = outer.chain.last() else {
            return true;
        };
        if outer.missing.is_empty() {
            return self.chain.iter().any(|(_, id)| id == outer_id);
        }
        let same_name =
            |(a, b): (&OsString, &OsString)| a.as_bytes().eq_ignore_ascii_case(b.as_bytes());
        self.chain.last().is_some_and(|(_, id)| id == outer_id)
            && self.missing.len() >= outer.missing.len()
            && outer.missing.iter().zip(&self.missing).all(same_name)
    }
}

/// A worker's Write or Edit (spec 1.4): in the workspace, and not in a Git entry.
fn worker_write(
    input: &Map<String, Value>,
    keys: &[&str],
    facts: &Facts,
) -> Result<Decision, Refusal> {
    let placed = known_keys(input, keys)
        .and_then(|()| text_at(input, "file_path"))
        .and_then(|path| {
            if holds_nothing(path) {
                Ok(())
            } else {
                in_workspace(path, &facts.workspace)
            }
        });
    match placed {
        Ok(()) => Ok(Decision::Pass),
        Err(why) => Err(deny(
            rule::WORKER_WRITE_PATH,
            format!("a worker writes in its workspace only, and not in its Git entry: {why}"),
        )),
    }
}

fn is_git_entry(name: &OsStr) -> bool {
    name.as_bytes().eq_ignore_ascii_case(b".git")
}

/// `path` leads to a file in `workspace`, there or still to be made, that is in no Git
/// entry and has no second name. The part of the path that exists is compared by what it
/// is, not by how it is spelled.
///
/// A path that went through `/dev` or `/proc` on its way leads nowhere the guard can say,
/// though it end in the workspace: for the session it may end elsewhere (ruling S1-R81).
fn in_workspace(path: &str, workspace: &Path) -> Result<(), String> {
    if !workspace.is_absolute() {
        return Err("the guard doesn't know the workspace".to_string());
    }
    let home = match fs::metadata(workspace) {
        Ok(found) if found.is_dir() => id_of(&found),
        Ok(_) | Err(_) => return Err("the workspace can't be looked at".to_string()),
    };
    let path = Path::new(path);
    if let Some(folder) = spelled_among(path, &PER_PROCESS) {
        return Err(format!("the path {}", per_process(folder)));
    }
    let place = place(path)?;
    if let Some(folder) = placed_among(&place, &PER_PROCESS)? {
        return Err(format!("the path {}", per_process(folder)));
    }
    let Some(top) = place.chain.iter().position(|(_, id)| *id == home) else {
        return Err("the path leads out of the workspace".to_string());
    };
    let below = &place.chain[top + 1..];
    if below.is_empty() && place.missing.is_empty() {
        return Err("the path is the workspace itself".to_string());
    }
    let in_git = || Err("the path leads into a Git entry".to_string());
    let names = below.iter().filter_map(|(at, _)| at.file_name());
    if names
        .chain(place.missing.iter().map(OsString::as_os_str))
        .any(is_git_entry)
    {
        return in_git();
    }
    // A Git entry under a name the volume takes for `.git` and this text doesn't.
    for (at, id) in below {
        match fs::symlink_metadata(at.with_file_name(".git")) {
            Ok(git) if id_of(&git) == *id => return in_git(),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(format!("the path can't be looked at ({})", e.kind())),
        }
    }
    if place.missing.is_empty() {
        let found = fs::symlink_metadata(&place.real)
            .map_err(|e| format!("the path can't be looked at ({})", e.kind()))?;
        if !found.is_file() {
            return Err("the path is no file".to_string());
        }
        if found.nlink() != 1 {
            return Err("the file has a second name, which may be outside the workspace".into());
        }
    }
    Ok(())
}

/// The file tools that read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FileTool {
    Read,
    Grep,
    Glob,
}

const GREP_KEYS: [&str; 14] = [
    "pattern",
    "path",
    "glob",
    "output_mode",
    "-A",
    "-B",
    "-C",
    "context",
    "-n",
    "-i",
    "type",
    "head_limit",
    "offset",
    "multiline",
];

/// The devices that hold nothing a worker may not see or write: `/dev/null` and the
/// standard streams. Each passes for every file tool, by this name and by no other (design F,
/// D11); the rest of `/dev` and `/proc` stays refused.
const HOLD_NOTHING: [&str; 4] = ["/dev/null", "/dev/stdin", "/dev/stdout", "/dev/stderr"];

fn holds_nothing(path: &str) -> bool {
    HOLD_NOTHING.contains(&path)
}

/// Folders where a name leads to one file in the guard's process and to another in the
/// session's: `/dev/fd/0`, `/dev/stdin`, `/proc/self`. The guard can't place a path in one or
/// through one, so a worker reads and searches nothing there (ruling S1-R80) and writes
/// nothing there (ruling S1-R81).
const PER_PROCESS: [&str; 2] = ["/dev", "/proc"];

/// `path`, as it is spelled, is `folder` or below it, without regard to case.
fn spelled_in(path: &Path, folder: &Path) -> bool {
    let mut parts = path.components();
    folder.components().all(|want| {
        parts.next().is_some_and(|part| {
            let (part, want) = (part.as_os_str().as_bytes(), want.as_os_str().as_bytes());
            part.eq_ignore_ascii_case(want)
        })
    })
}

/// The folder of `folders` that `path` is in, as it is spelled.
fn spelled_among(path: &Path, folders: &[&'static str]) -> Option<&'static str> {
    folders
        .iter()
        .copied()
        .find(|folder| spelled_in(path, Path::new(folder)))
}

/// The folder of `folders` that the path placed at `target` went through on its way, or
/// ends in. A folder that exists is told by its identity, one that doesn't by its name.
fn placed_among(target: &Place, folders: &[&'static str]) -> Result<Option<&'static str>, String> {
    for &folder in folders {
        let there = place(Path::new(folder))
            .map_err(|why| format!("the guard can't place `{folder}`: {why}"))?;
        let went_through = there.missing.is_empty()
            && there
                .chain
                .last()
                .is_some_and(|(_, id)| target.through.contains(id));
        if went_through || target.within(&there) {
            return Ok(Some(folder));
        }
    }
    Ok(None)
}

/// What is wrong with a path in `folder`, one of `PER_PROCESS`, or through it: the rest of a
/// reason that starts with the path.
fn per_process(folder: &str) -> String {
    format!(
        "is in `{folder}` or goes through it, where a name leads to another file in the \
         session's process than in the guard's"
    )
}

/// macOS's lookup roots: below each, a name leads to a file by another road than the
/// folders above it. `/.vol/<device>/<inode>` is a file by its volume and inode, and
/// `/.nofollow/<path>` and `/.resolve/<flags>/<path>` are a path with its links not
/// followed. A search that starts in one has a second road to every folder, one the
/// settings deny reading too, and what it would list by that road is for the tool to say.
/// So while anything is denied a worker searches nothing there (ruling S1-R82).
const LOOKUP_ROOTS: [&str; 3] = ["/.vol", "/.nofollow", "/.resolve"];

/// What is wrong with a search in `root`, one of `LOOKUP_ROOTS`, or through it: the rest of
/// a reason that starts with the path.
fn lookup_root(root: &str) -> String {
    format!(
        "is in `{root}` or goes through it, where a name leads to a file past the folders \
         above it, so the guard can't tell what a search there would reach"
    )
}

/// Every place the file system that holds `file` is mounted. `file` exists, and its path
/// has no link on it.
///
/// macOS says it of the file: `statfs` names the place its file system is mounted.
#[cfg(target_os = "macos")]
fn mount_points(file: &Path) -> Result<Vec<PathBuf>, String> {
    let found = rustix::fs::statfs(file).map_err(|e| {
        let kind = std::io::Error::from(e).kind();
        format!("the system doesn't say where it is mounted ({kind})")
    })?;
    Ok(vec![mount_name(&found.f_mntonname)?])
}

/// The mount point in `field`, the name `statfs` writes: the bytes before its first zero
/// byte, which make an absolute path. A field with no zero byte holds a name cut short.
#[cfg(target_os = "macos")]
fn mount_name(field: &[std::ffi::c_char]) -> Result<PathBuf, String> {
    let name: Vec<u8> = field
        .iter()
        .map(|&byte| byte as u8)
        .take_while(|&byte| byte != 0)
        .collect();
    if name.len() == field.len() || name.first() != Some(&b'/') {
        return Err("the system's name for where it is mounted is no path".to_string());
    }
    Ok(PathBuf::from(OsString::from_vec(name)))
}

/// The paths besides its own that may lead to `file`. `file` exists, and its path has no
/// link on it. Whether a path given here is found, and leads to the same file, is for the
/// caller to see.
///
/// macOS keeps folders of its data volume in view from the root too: `/usr/local` is
/// `/System/Volumes/Data/usr/local`, though the `usr` above each is another folder. A
/// folder kept so under two names that differ below the volume is not found (ruling
/// S1-R83).
#[cfg(target_os = "macos")]
fn other_roads(file: &Path) -> Result<Vec<PathBuf>, String> {
    let mut roads = Vec::new();
    for mount in mount_points(file)? {
        roads.extend(roads_by(&mount, file));
        // The settings may spell the mount point in other letters than the system does, for
        // the volume takes a name in any letter case. So the mount point is found on the
        // path's chain by what it is, not by how it is spelled (ruling S1-R84).
        let at = fs::symlink_metadata(&mount)
            .map_err(|e| format!("its mount point can't be looked at ({})", e.kind()))?;
        let chain = place(file)
            .map_err(|why| format!("it can't be placed a second time: {why}"))?
            .chain;
        if let Some(below) = names_below(&chain, id_of(&at)) {
            let road = Path::new("/").join(below);
            if road != file && !roads.contains(&road) {
                roads.push(road);
            }
        }
    }
    Ok(roads)
}

/// The paths `file` may have besides its own on a volume mounted at `mount`: its path below
/// the mount point and, where its path goes through the mount point, the path without it.
#[cfg(any(target_os = "macos", test))]
fn roads_by(mount: &Path, file: &Path) -> Vec<PathBuf> {
    let mut roads = Vec::new();
    if let Ok(from_root) = file.strip_prefix("/") {
        roads.push(mount.join(from_root));
    }
    if let Ok(below) = file.strip_prefix(mount) {
        roads.push(Path::new("/").join(below));
    }
    roads.retain(|road| road != file);
    roads
}

/// The names of the path whose chain is `chain` that stand below `folder`, where `folder` is
/// on the chain. A folder is told by its identity, however the path spells it.
#[cfg(any(target_os = "macos", test))]
fn names_below(chain: &[(PathBuf, Id)], folder: Id) -> Option<&Path> {
    let (whole, _) = chain.last()?;
    let (above, _) = chain.iter().find(|(_, id)| *id == folder)?;
    whole.strip_prefix(above).ok()
}

/// The number of the mount that holds `file`, and the system's list of mounts. `file`
/// exists, and its path has no link on it.
///
/// Linux says which mount holds the file, and lists every mount in `/proc/self/mountinfo`.
#[cfg(target_os = "linux")]
fn mount_of(file: &Path) -> Result<(u64, Vec<u8>), String> {
    use rustix::fs::{AtFlags, CWD, StatxFlags, statx};
    let unsaid = "the system doesn't say which mount holds it";
    let found = statx(CWD, file, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::MNT_ID)
        .map_err(|e| format!("{unsaid} ({})", std::io::Error::from(e).kind()))?;
    // A kernel that doesn't know the question answers the others and leaves this one out.
    if !StatxFlags::from_bits_retain(found.stx_mask).contains(StatxFlags::MNT_ID) {
        return Err(unsaid.to_string());
    }
    let list = fs::read("/proc/self/mountinfo")
        .map_err(|e| format!("the system's list of mounts can't be read ({})", e.kind()))?;
    Ok((found.stx_mnt_id, list))
}

/// Every place the file system that holds `file` is mounted. `file` exists, and its path
/// has no link on it.
///
/// A file system may be mounted more than once on Linux, a folder of it bound somewhere
/// else too, and each mount of it is a road to its files.
#[cfg(target_os = "linux")]
fn mount_points(file: &Path) -> Result<Vec<PathBuf>, String> {
    let (mount, list) = mount_of(file)?;
    mounts_listed(&list, mount)
}

/// The paths besides its own that may lead to `file`. `file` exists, and its path has no
/// link on it. Whether a path given here is found, and leads to the same file, is for the
/// caller to see.
///
/// Linux lists with each mount the folder of its file system that the mount shows, so the
/// places a file shows are worked out from the list (ruling S1-R83).
#[cfg(target_os = "linux")]
fn other_roads(file: &Path) -> Result<Vec<PathBuf>, String> {
    let (mount, list) = mount_of(file)?;
    roads_listed(&list, mount, file)
}

/// One mount of the system's list.
#[cfg(any(target_os = "linux", test))]
struct Mount {
    id: u64,
    /// The device of its file system, which every mount of that file system has.
    device: (u32, u32),
    /// The folder of its file system that it shows, as that file system has it.
    root: PathBuf,
    at: PathBuf,
}

/// Every mount in `list`, the text of `/proc/self/mountinfo`.
///
/// Every line must read, those of other file systems too: a line the guard can't read may
/// be a second mount of the one it is asked about.
#[cfg(any(target_os = "linux", test))]
fn mounts_read(list: &[u8]) -> Result<Vec<Mount>, String> {
    let mut mounts = Vec::new();
    for line in list.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Some(read) = mount_line(line) else {
            let why = "a line of the system's list of mounts isn't one the guard knows";
            return Err(why.to_string());
        };
        mounts.push(read);
    }
    Ok(mounts)
}

/// The mount numbered `mount` among `mounts`.
#[cfg(any(target_os = "linux", test))]
fn numbered(mounts: &[Mount], mount: u64) -> Result<&Mount, String> {
    let found = mounts.iter().find(|m| m.id == mount);
    found.ok_or_else(|| "the mount that holds it isn't in the system's list of mounts".to_string())
}

/// Every mount point of the file system that the mount numbered `mount` is of, from `list`,
/// the text of `/proc/self/mountinfo`.
#[cfg(any(target_os = "linux", test))]
fn mounts_listed(list: &[u8], mount: u64) -> Result<Vec<PathBuf>, String> {
    let mounts = mounts_read(list)?;
    let device = numbered(&mounts, mount)?.device;
    let of_it = mounts.into_iter().filter(|m| m.device == device);
    Ok(of_it.map(|m| m.at).collect())
}

/// Every other place `file` shows, from `list`, the text of `/proc/self/mountinfo`. The
/// mount numbered `mount` holds `file`, below its mount point.
///
/// A mount shows one folder of its file system, its root, and what is below that folder.
/// So `file` shows below every mount of its file system whose root is `file` or a folder
/// above it, as far below the mount point as it is below the root. A mount whose root is
/// neither is no road to it.
#[cfg(any(target_os = "linux", test))]
fn roads_listed(list: &[u8], mount: u64, file: &Path) -> Result<Vec<PathBuf>, String> {
    let mounts = mounts_read(list)?;
    let holder = numbered(&mounts, mount)?;
    let Ok(below) = file.strip_prefix(&holder.at) else {
        return Err("the mount said to hold it isn't mounted above it".to_string());
    };
    // The file as its file system has it.
    let inside = holder.root.join(below);
    let mut roads = Vec::new();
    for other in mounts.iter().filter(|m| m.device == holder.device) {
        let Ok(below) = inside.strip_prefix(&other.root) else {
            continue;
        };
        let road = other.at.join(below);
        // The mount that holds it shows it at its own path, which is no other road.
        if road != file {
            roads.push(road);
        }
    }
    Ok(roads)
}

/// One line of the list: fields parted by single blanks, of which the first is the mount's
/// number, the third its device as `major:minor`, the fourth the folder of its file system
/// that it shows and the fifth its mount point. After the sixth come fields that vary in
/// number, and a lone `-` ends them.
#[cfg(any(target_os = "linux", test))]
fn mount_line(line: &[u8]) -> Option<Mount> {
    let fields: Vec<&[u8]> = line.split(|&byte| byte == b' ').collect();
    if !fields.iter().skip(6).any(|field| *field == b"-") {
        return None;
    }
    let mut device = fields[2].split(|&byte| byte == b':');
    let device = (
        number(device.next()?)?,
        number(device.next()?)?,
        device.next(),
    );
    let (major, minor, None) = device else {
        return None;
    };
    // A root need not be a path: a name space's mount has one like `net:[4026531840]`. A
    // root with no name at all would stand above every folder, and is none.
    let root = unescaped(fields[3])?;
    if root.is_empty() {
        return None;
    }
    let at = unescaped(fields[4])?;
    if at.first() != Some(&b'/') {
        return None;
    }
    Some(Mount {
        id: number(fields[0])?,
        device: (major, minor),
        root: PathBuf::from(OsString::from_vec(root)),
        at: PathBuf::from(OsString::from_vec(at)),
    })
}

/// A field of digits, as the number it writes.
#[cfg(any(target_os = "linux", test))]
fn number<T: std::str::FromStr>(field: &[u8]) -> Option<T> {
    let digits = std::str::from_utf8(field).ok()?;
    // Digits only: `parse` alone takes a sign before them.
    let plain = digits.bytes().all(|byte| byte.is_ascii_digit());
    plain.then(|| digits.parse().ok())?
}

/// A name of the list as its bytes: the list writes a blank, a tab, a line break and a
/// backslash as a backslash and the byte's number, three octal digits.
#[cfg(any(target_os = "linux", test))]
fn unescaped(name: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(name.len());
    let mut rest = name;
    while let Some((&byte, after)) = rest.split_first() {
        rest = after;
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        let (digits, after) = rest.split_at_checked(3)?;
        if !digits.iter().all(|digit| (b'0'..=b'7').contains(digit)) {
            return None;
        }
        let digits = std::str::from_utf8(digits).ok()?;
        bytes.push(u8::from_str_radix(digits, 8).ok()?);
        rest = after;
    }
    Some(bytes)
}

/// One of `mounts`, the mount points of the file system that holds a denied path, is the
/// search's root at `target` or lies below it. A walk down from the root goes into that
/// file system there, by a road that need not be the denied path's own.
fn mounted_below(mounts: &[PathBuf], target: &Place) -> Result<bool, String> {
    for mount in mounts {
        let mount = place(mount)
            .map_err(|why| format!("one of its mount points can't be placed: {why}"))?;
        // Nothing found where the system says it is mounted: no place to tell a road from.
        if !mount.missing.is_empty() {
            return Err("one of its mount points isn't found".to_string());
        }
        if mount.within(target) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The search's root at `target` is on the chain of one of `roads`, the other roads to the
/// path at `denied`: a walk down from it reaches that path by a road that is not the path's
/// own (ruling S1-R83).
///
/// A road counts where it is found and leads to the same file, by identity, as the denied
/// path's deepest part that exists; the names of the denied path still to be made stand
/// below a road as they stand below its own path. A road the guard can't place is an
/// error, and the caller refuses the search.
fn on_another_road(roads: &[PathBuf], denied: &Place, target: &Place) -> Result<bool, String> {
    let same = denied.chain.last().map(|(_, id)| id);
    for road in roads {
        let there =
            place(road).map_err(|why| format!("another road to it can't be placed: {why}"))?;
        // Nothing there, or another file: no road to the denied path.
        if !there.missing.is_empty() || there.chain.last().map(|(_, id)| id) != same {
            continue;
        }
        let road = Place {
            missing: denied.missing.clone(),
            ..there
        };
        if road.within(target) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The most mount points the guard goes up through, from one to the root.
#[cfg(any(target_os = "macos", test))]
const NESTED: usize = 32;

/// `mounts`, and after each the mount points above it: the place where the file system is
/// mounted that holds the folder the mount point stands in, the place where the one is
/// mounted that holds that place's folder, and so on up to the root. The root stands in no
/// folder, and is left out. `held_at` says where the file system that holds a folder is
/// mounted.
///
/// A way up that goes through more than `NESTED` mount points is an error: the guard can't
/// tell that it ends.
#[cfg(any(target_os = "macos", test))]
fn mount_points_above(
    mounts: &[PathBuf],
    held_at: impl Fn(&Path) -> Result<Vec<PathBuf>, String>,
) -> Result<Vec<PathBuf>, String> {
    let mut found = Vec::new();
    // Those still to go up from, the next one last.
    let mut waiting: Vec<PathBuf> = mounts.iter().rev().cloned().collect();
    while let Some(at) = waiting.pop() {
        // The root: the way up ends.
        let Some(holder) = at.parent() else {
            continue;
        };
        if found.len() == NESTED {
            return Err(format!(
                "the way up from its mount point to the root goes through more than {NESTED} \
                 mount points"
            ));
        }
        waiting.extend(held_at(holder)?);
        found.push(at);
    }
    Ok(found)
}

/// The search's root at `target` is above one of `mounts`, the mount points of the file
/// system that holds a denied path, or above a mount point above one of them, by a road
/// that is on no chain of that mount point's own (ruling S1-R86).
///
/// A mount point stands in a folder, and every other road to that folder is one to the
/// mount point, with the mount point's name below it. `/Volumes` is a folder of macOS's
/// data volume, so a volume mounted at `/Volumes/disk` is found at
/// `/System/Volumes/Data/Volumes/disk` too. A road counts where it is found and leads to
/// the same folder as the mount point's own path, by identity. A walk down that reaches a
/// mount point above the denied path's own goes on down to that one, so every mount point
/// on the way up to the root is asked the same.
///
/// A mount point or a road the guard can't place is an error, and so is a way up that
/// doesn't end: the caller refuses the search.
#[cfg(target_os = "macos")]
fn above_a_mount_point_by_another_road(mounts: &[PathBuf], target: &Place) -> Result<bool, String> {
    for at in mount_points_above(&without_links(mounts)?, held_at_by_the_system)? {
        let (Some(holder), Some(name)) = (at.parent(), at.file_name()) else {
            return Err("a mount point on the way up from it has no name".to_string());
        };
        let roads: Vec<PathBuf> = other_roads(holder)
            .map_err(of_folder)?
            .iter()
            .map(|road| road.join(name))
            .collect();
        if on_another_road(&roads, &mount_point_placed(&at)?, target)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A mount point on the way up, as the guard places it: found where the system says it is.
#[cfg(target_os = "macos")]
fn mount_point_placed(at: &Path) -> Result<Place, String> {
    match place(at) {
        Ok(there) if there.missing.is_empty() => Ok(there),
        Ok(_) => Err("a mount point on the way up from it isn't found".to_string()),
        Err(why) => Err(format!(
            "a mount point on the way up from it can't be placed: {why}"
        )),
    }
}

/// `mounts`, each by its path with no link on it: the last folder of that path is the one
/// the mount point stands in.
#[cfg(target_os = "macos")]
fn without_links(mounts: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let real = |at: &PathBuf| mount_point_placed(at).map(|there| there.real);
    mounts.iter().map(real).collect()
}

/// What went wrong, when it went wrong with the folder a mount point stands in.
#[cfg(target_os = "macos")]
fn of_folder(why: String) -> String {
    format!("of the folder a mount point stands in, {why}")
}

/// Where the file system that holds `folder` is mounted, as the system says: what
/// `mount_points_above` asks on its way up.
#[cfg(target_os = "macos")]
fn held_at_by_the_system(folder: &Path) -> Result<Vec<PathBuf>, String> {
    without_links(&mount_points(folder).map_err(of_folder)?)
}

/// One of `mounts`, the mount points of the file system that holds a denied path, or a
/// mount point above one of them, is the search's root at `target` or lies below it (ruling
/// S1-R87). `held_at` says where the file system that holds a folder is mounted, as for
/// `mount_points_above`.
///
/// A file system shows whole below the place it is mounted, with every folder it holds and
/// so with each mount point that stands in one. A walk down from a mount point on the way
/// up, or from above it, comes to the denied path's own, whatever the folders between are
/// named there: no road has to be worked out.
#[cfg(any(target_os = "macos", test))]
fn mounted_below_on_the_way_up(
    mounts: &[PathBuf],
    held_at: impl Fn(&Path) -> Result<Vec<PathBuf>, String>,
    target: &Place,
) -> Result<bool, String> {
    mounted_below(&mount_points_above(mounts, held_at)?, target)
}

/// The same, with the system asked where the file system that holds a folder is mounted.
#[cfg(target_os = "macos")]
fn at_or_above_a_mount_point_on_the_way_up(
    mounts: &[PathBuf],
    target: &Place,
) -> Result<bool, String> {
    mounted_below_on_the_way_up(&without_links(mounts)?, held_at_by_the_system, target)
}

/// What a search whose root is at `target` has against it for the way up from `mounts`,
/// the mount points of the file system that holds a denied path. The root is above a mount
/// point on that way by another road than the mount point's own (ruling S1-R86), or a
/// mount point on that way is the root or lies below it (ruling S1-R87). `None` where
/// neither is so.
#[cfg(target_os = "macos")]
fn road_by_the_way_up(mounts: &[PathBuf], target: &Place) -> Result<Option<&'static str>, String> {
    if above_a_mount_point_by_another_road(mounts, target)? {
        return Ok(Some(
            "the file system of a path the session's settings deny reading is mounted below \
             its path by another road than its mount point's own, so the search would go \
             down into it",
        ));
    }
    if at_or_above_a_mount_point_on_the_way_up(mounts, target)? {
        return Ok(Some(
            "the file system of a path the session's settings deny reading is mounted inside \
             another file system, and its path is the place that one is mounted or is above \
             it, so the search would go down through both",
        ));
    }
    Ok(None)
}

/// A worker's Read, Grep or Glob (spec 1.4, C29): nowhere the session's settings deny
/// reading, and nowhere in `/dev` or `/proc`. Nor does a Grep or Glob start where a second
/// road may lead to a path the settings deny reading (rulings S1-R82, S1-R83, S1-R86 and
/// S1-R87).
fn worker_read(
    input: &Map<String, Value>,
    tool: FileTool,
    cwd: Option<&str>,
    facts: &Facts,
) -> Result<Decision, Refusal> {
    match readable(input, tool, cwd, facts) {
        Ok(()) => Ok(Decision::Pass),
        Err(why) => Err(deny(rule::WORKER_READ_DENIED, why)),
    }
}

/// The session's working folder, the hook input's `cwd`, when it is a folder in the
/// workspace, or the workspace itself: where a Grep or a Glob with no `path` starts, and what
/// a relative one is read from (design F). It is given as it is spelled.
fn working_folder<'a>(cwd: Option<&'a str>, workspace: &Path) -> Result<&'a Path, String> {
    let Some(cwd) = cwd else {
        return Err(
            "it names no absolute path to search, and the hook input names no working folder"
                .to_string(),
        );
    };
    let outside = |why: String| format!("its working folder isn't in the workspace: {why}");
    if !workspace.is_absolute() {
        return Err(outside("the guard doesn't know the workspace".to_string()));
    }
    let home = match fs::metadata(workspace) {
        Ok(found) if found.is_dir() => id_of(&found),
        Ok(_) | Err(_) => return Err(outside("the workspace can't be looked at".to_string())),
    };
    let there = place(Path::new(cwd)).map_err(outside)?;
    if !there.missing.is_empty() {
        return Err(outside("it isn't there".to_string()));
    }
    if !there.chain.iter().any(|(_, id)| *id == home) {
        return Err(outside("it leads elsewhere".to_string()));
    }
    Ok(Path::new(cwd))
}

fn readable(
    input: &Map<String, Value>,
    tool: FileTool,
    cwd: Option<&str>,
    facts: &Facts,
) -> Result<(), String> {
    let deny_read = facts.deny_read.as_slice();
    let (keys, at): (&[&str], &str) = match tool {
        FileTool::Read => (
            &["file_path", "offset", "limit", "pages", "allow_large"],
            "file_path",
        ),
        FileTool::Grep => (&GREP_KEYS, "path"),
        FileTool::Glob => (&["pattern", "path"], "path"),
    };
    known_keys(input, keys)?;
    let named = if tool == FileTool::Read || input.contains_key(at) {
        Some(text_at(input, at)?)
    } else {
        None
    };
    let pattern = match tool {
        FileTool::Read => None,
        FileTool::Grep => match input.get("glob") {
            Some(_) => Some(text_at(input, "glob")?),
            None => None,
        },
        FileTool::Glob => Some(text_at(input, "pattern")?),
    };
    if pattern.is_some_and(|pattern| !stays(pattern)) {
        return Err("its pattern may leave the folder it searches".to_string());
    }
    // A Read's path is taken as it is. A search with no path, or a relative one, starts in
    // the working folder.
    let path = match named {
        Some(named) if tool == FileTool::Read || Path::new(named).is_absolute() => {
            if holds_nothing(named) {
                return Ok(());
            }
            PathBuf::from(named)
        }
        // A tool reads a leading `~` as a home folder, which no working folder holds.
        Some(named) if named.starts_with('~') => {
            return Err("its path starts with `~`, which may be a home folder".to_string());
        }
        Some(named) => working_folder(cwd, &facts.workspace)?.join(named),
        None => working_folder(cwd, &facts.workspace)?.to_path_buf(),
    };
    let path = path.as_path();
    if let Some(folder) = spelled_among(path, &PER_PROCESS) {
        return Err(format!("its path {}", per_process(folder)));
    }
    let target = place(path).map_err(|why| format!("the guard can't place its path: {why}"))?;
    if let Some(folder) = placed_among(&target, &PER_PROCESS)? {
        return Err(format!("its path {}", per_process(folder)));
    }
    let searches = tool != FileTool::Read;
    // With nothing denied there is no folder for a second road to lead to.
    if searches && !deny_read.is_empty() {
        let root = match spelled_among(path, &LOOKUP_ROOTS) {
            Some(root) => Some(root),
            None => placed_among(&target, &LOOKUP_ROOTS)?,
        };
        if let Some(root) = root {
            return Err(format!("its path {}", lookup_root(root)));
        }
    }
    for entry in deny_read {
        // A pattern is no path: placed as one, it would deny nothing.
        let is_pattern = entry
            .as_os_str()
            .as_bytes()
            .iter()
            .any(|b| b"*?[{".contains(b));
        let denied = if is_pattern {
            Err("it is a pattern".to_string())
        } else {
            place(entry)
        };
        let denied = denied.map_err(|why| {
            format!("the guard can't place a path the settings deny reading: {why}")
        })?;
        if target.within(&denied) {
            return Err("its path is in one the session's settings deny reading".to_string());
        }
        if !searches {
            continue;
        }
        if denied.within(&target) {
            return Err("a path the session's settings deny reading is below its path".into());
        }
        // The denied path's own chain is one road to it. Where its file system is mounted,
        // another may start (ruling S1-R82): a search from that place or from above it is
        // refused, and so is one for which the guard can't learn the place.
        let unknown = |why: String| {
            format!(
                "the guard can't tell what its search would reach: the file system of a path \
                 the settings deny reading may be mounted below its path, and {why}"
            )
        };
        // What isn't there yet is held by the file system of its deepest part that is.
        let mounts = mount_points(&denied.real).map_err(unknown)?;
        if mounted_below(&mounts, &target).map_err(unknown)? {
            return Err(
                "the file system of a path the session's settings deny reading is mounted at \
                 its path or below it, so another road than that path's own may lead to it"
                    .to_string(),
            );
        }
        // The folder a mount point stands in may have another road to it, and that road
        // leads on to the mount point, by folders that are on no chain of the mount point's
        // own (ruling S1-R86): a search from one of those is refused too. And the file
        // system that holds that folder shows whole below the place it is mounted, so a
        // search from that place or from above it is refused as well, and so on up to the
        // root (ruling S1-R87). Linux lists every place where a file system shows, so
        // there the list has said it already.
        #[cfg(target_os = "macos")]
        if let Some(why) = road_by_the_way_up(&mounts, &target).map_err(unknown)? {
            return Err(why.to_string());
        }
        // Its file system may show the denied path in another place too, with folders
        // above it there that are on no chain of its own (ruling S1-R83): a search from
        // one of those is refused, and so is one for which the guard can't work out the
        // places.
        let unsure = |why: String| {
            format!(
                "the guard can't tell what its search would reach: a path the settings deny \
                 reading may have another road to it below its path, and {why}"
            )
        };
        let roads = other_roads(&denied.real).map_err(unsure)?;
        if on_another_road(&roads, &denied, &target).map_err(unsure)? {
            return Err(
                "a path the session's settings deny reading is below its path by another \
                 road than the one the settings name"
                    .to_string(),
            );
        }
    }
    Ok(())
}

/// A glob pattern stays below the folder it is given: no part of it starts at the root or at
/// a home folder, and none steps up.
fn stays(pattern: &str) -> bool {
    !pattern.starts_with(['/', '~'])
        && !["{/", "{~", ",/", ",~"]
            .iter()
            .any(|start| pattern.contains(start))
        && !pattern.split(['/', '{', '}', ',']).any(|part| part == "..")
}

// ---- The supervisor (spec 1.5) ----

/// The supervisor has the tools the run skill uses, each for what the run skill does with
/// it.
fn supervisor(input: &HookInput, facts: &Facts) -> Result<Decision, Refusal> {
    let tool = input.tool.as_str();
    let input = &input.input;
    let checked = |rule: &'static str, found: Result<(), String>| match found {
        Ok(()) => Ok(Decision::Pass),
        Err(why) => Err(deny(rule, why)),
    };
    match tool {
        "Bash" => supervisor_bash(input, facts),
        "Agent" => checked(
            rule::SUPERVISOR_AGENT,
            issued_dispatch(input, &facts.issued.dispatches),
        ),
        "SendMessage" => checked(
            rule::SUPERVISOR_SEND,
            issued_resume(input, &facts.issued.resumes),
        ),
        "Write" => checked(rule::SUPERVISOR_WRITE, reply_file(input, facts)),
        "Skill" => checked(rule::SUPERVISOR_SKILL, run_skill(input)),
        // Any (spec 1.5): the supervisor's reads are not restricted, and the other two
        // stop a worker and load a tool's description.
        "TaskStop" | "Read" | "Grep" | "Glob" | "ToolSearch" => Ok(Decision::Pass),
        _ => Err(deny(
            rule::SUPERVISOR_TOOL,
            format!("the run skill has no use for the tool {tool:?}"),
        )),
    }
}

/// The commands of the CLI the run skill calls. `run`, `start`, `launch-line`, `dispatch`,
/// `stop-dispatch` and `guard` are not among them.
const SUPERVISOR_COMMANDS: [&str; 8] = [
    "next", "record", "timer", "pause", "cancel", "unpark", "status", "report",
];

/// The supervisor's Bash (spec 1.5): one plain call of the CLI for one of its eight
/// commands, which is approved; `printenv LEADHAND_RUN_ID`; or the launch probe's command,
/// byte for byte.
fn supervisor_bash(input: &Map<String, Value>, facts: &Facts) -> Result<Decision, Refusal> {
    let command = bash_command(input, rule::SUPERVISOR_BASH)?;
    if facts.issued.probe.as_deref() == Some(command) {
        return Ok(Decision::Pass);
    }
    let no = |why: String| {
        let rule = "the supervisor's Bash runs one plain command of leadhand's CLI";
        deny(rule::SUPERVISOR_BASH, format!("{rule}: {why}"))
    };
    let words = plain_words(command).map_err(no)?;
    if words == ["printenv", "LEADHAND_RUN_ID"] {
        return Ok(Decision::Pass);
    }
    let Some(cli) = cli_of(facts) else {
        return Err(no("the guard doesn't know where the CLI is".to_string()));
    };
    let argv = cli_call(command, words, cli).map_err(no)?;
    match argv.get(1) {
        Some(sub) if SUPERVISOR_COMMANDS.contains(&sub.as_str()) => Ok(Decision::Approve { argv }),
        Some(_) | None => Err(no(format!(
            "its second word is none of {}",
            SUPERVISOR_COMMANDS.join(", ")
        ))),
    }
}

/// The text at `key`, if the key is there: a key that is there holds text.
fn text_if_there<'a>(input: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, String> {
    if input.contains_key(key) {
        text_at(input, key).map(Some)
    } else {
        Ok(None)
    }
}

/// The supervisor's Agent call is a dispatch the engine issued (spec 1.5): its agent type,
/// its model and its effort, each left out where the engine gave none, and its message,
/// compared without the whitespace round it. It has the keys the run skill passes and no
/// other.
fn issued_dispatch(input: &Map<String, Value>, issued: &[IssuedDispatch]) -> Result<(), String> {
    let keys = ["subagent_type", "model", "effort", "description", "prompt"];
    known_keys(input, &keys)?;
    let agent_type = text_at(input, "subagent_type")?;
    let model = text_if_there(input, "model")?;
    let effort = text_if_there(input, "effort")?;
    let prompt = text_at(input, "prompt")?.trim();
    text_if_there(input, "description")?;
    let is_this = |dispatch: &IssuedDispatch| {
        dispatch.agent_type == agent_type
            && dispatch.model.as_deref() == model
            && dispatch.effort.as_deref() == effort
            && dispatch.message.trim() == prompt
    };
    if !prompt.is_empty() && issued.iter().any(is_this) {
        Ok(())
    } else {
        Err("the engine issued no dispatch with this agent, model, effort and message".to_string())
    }
}

/// The supervisor's SendMessage call is a resume the engine issued (spec 1.5): its worker
/// and its message, as they stand. Claude Code gives the hook both a second time, as
/// `recipient` and `content`, beside a `type` and a `recipient_kind`: where one of the four
/// is there, it says what the recorded calls say.
fn issued_resume(input: &Map<String, Value>, issued: &[IssuedResume]) -> Result<(), String> {
    let keys = [
        "to",
        "summary",
        "message",
        "type",
        "recipient",
        "recipient_kind",
        "content",
    ];
    known_keys(input, &keys)?;
    let to = text_at(input, "to")?;
    let message = text_at(input, "message")?;
    text_if_there(input, "summary")?;
    for (key, want) in [
        ("recipient", to),
        ("content", message),
        ("type", "message"),
        ("recipient_kind", "agent"),
    ] {
        match text_if_there(input, key)? {
            Some(found) if found == want => {}
            None => {}
            Some(_) => return Err(format!("`{key}` isn't what the guard knows it to hold")),
        }
    }
    if issued
        .iter()
        .any(|resume| resume.worker == to && resume.message == message)
    {
        Ok(())
    } else {
        Err("the engine issued no resume of this worker with this message".to_string())
    }
}

/// The supervisor's Write is to the reply file of a dispatch that has started and has no
/// result (spec 1.5), spelled as the engine spells it, with nothing a worker could have put
/// in the way.
fn reply_file(input: &Map<String, Value>, facts: &Facts) -> Result<(), String> {
    known_keys(input, &["file_path", "content"])?;
    let path = text_at(input, "file_path")?;
    let is_this = |file: &PathBuf| file.as_os_str().as_bytes() == path.as_bytes();
    if !facts.issued.reply_files.iter().any(is_this) {
        return Err("the supervisor writes the reply file of an open dispatch only".to_string());
    }
    linkless(Path::new(path), &facts.workspace)
}

/// `path` names a file in `workspace`, there or still to be made, and from the workspace
/// down nothing on it is a link, a Git entry or a file with a second name. Workers write in
/// the workspace, so one could put a link where a reply file goes, and a Write would follow
/// it. Above the workspace the path is the operator's, links and all.
fn linkless(path: &Path, workspace: &Path) -> Result<(), String> {
    if !workspace.is_absolute() || !path.is_absolute() {
        return Err("the guard can't place the reply file in the workspace".to_string());
    }
    let home = match fs::metadata(workspace) {
        Ok(found) if found.is_dir() => id_of(&found),
        Ok(_) | Err(_) => return Err("the workspace can't be looked at".to_string()),
    };
    let mut names = Vec::new();
    for part in path.components() {
        match part {
            Component::RootDir => {}
            Component::Normal(name) => names.push(name),
            Component::ParentDir | Component::CurDir | Component::Prefix(_) => {
                return Err("the reply file's path isn't one the guard knows".to_string());
            }
        }
    }
    let outside = || Err("the reply file isn't in the workspace".to_string());
    // The workspace is the first folder the path names that is it.
    let mut names = names.into_iter().peekable();
    let mut at = PathBuf::from("/");
    loop {
        match fs::metadata(&at) {
            Ok(found) if id_of(&found) == home => break,
            Ok(_) => {}
            Err(_) => return outside(),
        }
        match names.next() {
            Some(name) => at.push(name),
            None => return outside(),
        }
    }
    if names.peek().is_none() {
        return outside();
    }
    let mut there = true;
    while let Some(name) = names.next() {
        if is_git_entry(name) {
            return Err("the reply file is in a Git entry".to_string());
        }
        if !there {
            continue;
        }
        at.push(name);
        match fs::symlink_metadata(&at) {
            Err(e) if e.kind() == ErrorKind::NotFound => there = false,
            Err(e) => return Err(format!("the reply file can't be looked at ({})", e.kind())),
            Ok(found) if found.file_type().is_symlink() => {
                return Err("a link stands on the reply file's path".to_string());
            }
            Ok(found) if names.peek().is_some() => {
                if !found.is_dir() {
                    return Err("a file stands on the reply file's path".to_string());
                }
            }
            Ok(found) => {
                if !found.is_file() {
                    return Err("the reply file is no file".to_string());
                }
                if found.nlink() != 1 {
                    return Err("the reply file has a second name".to_string());
                }
            }
        }
    }
    Ok(())
}

/// The one skill the supervisor loads.
const RUN_SKILL: &str = "leadhand:run";

fn run_skill(input: &Map<String, Value>) -> Result<(), String> {
    known_keys(input, &["skill"])?;
    let skill = text_at(input, "skill")?;
    if skill == RUN_SKILL {
        Ok(())
    } else {
        Err(format!("the supervisor loads `{RUN_SKILL}` only"))
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::symlink;

    use serde_json::{Value, json};

    use super::*;
    use crate::cli::human::command_line;
    use crate::guard::{Agent, HookEvent};

    const CLI: &str = "/opt/lh/bin/leadhand";

    /// A workspace in the test's own temp folder, and beside it what a run keeps from its
    /// workers. Nothing in it is a repository: `.git` is a folder with a file in it.
    struct World {
        dir: tempfile::TempDir,
        facts: Facts,
        /// The temp folder's volume takes `WS` for `ws`.
        folds_case: bool,
    }

    impl World {
        fn new() -> World {
            let dir = tempfile::tempdir().unwrap();
            let t = dir.path();
            let folders = [
                "ws/src",
                "ws/.git/hooks",
                "ws/.claude",
                "ws/sub/.git",
                "run/guard",
                "records",
                "outside",
            ];
            for folder in folders {
                fs::create_dir_all(t.join(folder)).unwrap();
            }
            let files = [
                "ws/src/a.rs",
                "ws/.git/config",
                "ws/sub/.git/config",
                "run/guard/stamp",
                "run/deck.md",
                "records/session.jsonl",
                "outside/x",
            ];
            for file in files {
                fs::write(t.join(file), "x").unwrap();
            }
            // Links a worker could have made with its shell: out of the workspace, within
            // it, to its Git entry, to nothing, to itself, and into what it may not read.
            symlink(t.join("outside"), t.join("ws/link")).unwrap();
            symlink("src", t.join("ws/inner")).unwrap();
            symlink(".git", t.join("ws/gitlink")).unwrap();
            symlink(t.join("nowhere/at/all"), t.join("ws/dangling")).unwrap();
            symlink("loop", t.join("ws/loop")).unwrap();
            symlink(t.join("run/guard"), t.join("ws/peek")).unwrap();
            symlink(t.join("run"), t.join("ws/peekrun")).unwrap();
            symlink(t.join("ws"), t.join("wslink")).unwrap();
            fs::hard_link(t.join("outside/x"), t.join("ws/hard")).unwrap();
            fs::hard_link(t.join("records/session.jsonl"), t.join("ws/hardrec")).unwrap();
            let folds_case = t.join("WS").exists();
            let facts = Facts {
                cli: PathBuf::from(CLI),
                workspace: t.join("ws"),
                deny_read: vec![
                    t.join("run/guard"),
                    t.join("records/session.jsonl"),
                    t.join("later"),
                ],
                issued: Issued::default(),
            };
            World {
                dir,
                facts,
                folds_case,
            }
        }

        /// The path of `rel` in the temp folder, as text.
        fn at(&self, rel: &str) -> String {
            format!("{}/{rel}", self.dir.path().to_str().unwrap())
        }
    }

    fn facts() -> Facts {
        Facts {
            cli: PathBuf::from(CLI),
            workspace: PathBuf::from("/nowhere/ws"),
            deny_read: Vec::new(),
            issued: Issued::default(),
        }
    }

    fn call(tool: &str, input: Value) -> HookInput {
        let Value::Object(input) = input else {
            panic!("a tool's input is an object: {input}");
        };
        HookInput {
            event: HookEvent::Pre,
            tool: tool.to_string(),
            input,
            tool_use_id: Some("toolu_01".to_string()),
            session_id: "s".to_string(),
            cwd: None,
            agent_id: None,
            agent_type: None,
            response: None,
        }
    }

    #[track_caller]
    fn refused(got: Decision, rule: &str, what: &str) {
        match got {
            Decision::Deny(refusal) if refusal.rule == rule => {
                assert!(!refusal.reason.is_empty(), "{what}");
            }
            other => panic!("{what}: want {rule}, got {other:?}"),
        }
    }

    #[track_caller]
    fn passes(got: Decision, what: &str) {
        assert_eq!(got, Decision::Pass, "{what}");
    }

    fn worker(agent: Agent) -> Who {
        Who::Worker(agent)
    }

    /// What `agent` is told for the Bash command `command`.
    fn bash(agent: Agent, command: &str, facts: &Facts) -> Decision {
        decide(
            &call("Bash", json!({"command": command})),
            &worker(agent),
            facts,
        )
    }

    #[test]
    fn a_worker_has_the_tools_of_its_agent_file_and_no_other() {
        let w = World::new();
        let file = w.at("ws/src/a.rs");
        let ws = w.at("ws");
        let calls = [
            ("Bash", json!({"command": "ls"})),
            ("Read", json!({"file_path": file})),
            ("Grep", json!({"pattern": "x", "path": ws})),
            ("Glob", json!({"pattern": "*.rs", "path": ws})),
            (
                "Edit",
                json!({"file_path": file, "old_string": "a", "new_string": "b"}),
            ),
            ("Write", json!({"file_path": file, "content": "x"})),
        ];
        let reads = ["Bash", "Read", "Grep", "Glob"];
        // Spec 1.4's table.
        let table: [(Agent, &[&str]); 5] = [
            (
                Agent::Implementer,
                &["Bash", "Read", "Grep", "Glob", "Edit", "Write"],
            ),
            (Agent::Reviewer, &reads),
            (Agent::Verifier, &reads),
            (Agent::Scout, &reads),
            (Agent::Codex, &["Bash"]),
        ];
        for (agent, tools) in table {
            for (tool, input) in &calls {
                let got = decide(&call(tool, input.clone()), &worker(agent), &w.facts);
                let what = format!("{agent:?} {tool}");
                if tools.contains(tool) {
                    passes(got, &what);
                } else {
                    refused(got, "worker.tool", &what);
                }
            }
            // What no agent file lists, the tools Claude Code gives every subagent among
            // them, and names that only look like a tool's.
            for tool in [
                "Agent",
                "SendMessage",
                "TaskStop",
                "Skill",
                "ToolSearch",
                "SubagentHandback",
                "NotebookEdit",
                "WebFetch",
                "mcp__files__write",
                "bash",
                "Bash ",
                "",
            ] {
                let got = decide(
                    &call(tool, json!({"command": "ls"})),
                    &worker(agent),
                    &w.facts,
                );
                refused(got, "worker.tool", &format!("{agent:?} {tool:?}"));
            }
        }
    }

    #[test]
    fn a_bash_key_the_guard_does_not_know_is_refused() {
        let facts = facts();
        let who = worker(Agent::Reviewer);
        let known = json!({
            "command": "ls",
            "description": "List the files",
            "timeout": 120000,
            "run_in_background": true,
        });
        passes(decide(&call("Bash", known), &who, &facts), "the four keys");
        for (key, value) in [
            ("dangerouslyDisableSandbox", json!(true)),
            ("dangerouslyDisableSandbox", json!(false)),
            ("allowed_domains", json!(["example.com"])),
            ("allowed_domains", json!([])),
            ("Command", json!("ls")),
            ("command ", json!("ls")),
            ("cwd", json!("/")),
            ("", json!(null)),
        ] {
            let mut input = json!({"command": "ls"});
            input[key] = value;
            let what = input.to_string();
            refused(
                decide(&call("Bash", input), &who, &facts),
                "worker.bash.key",
                &what,
            );
        }
        // A key the guard knows, holding what it doesn't.
        for input in [
            json!({}),
            json!({"description": "no command"}),
            json!({"command": null}),
            json!({"command": 5}),
            json!({"command": ["ls"]}),
            json!({"command": {"text": "ls"}}),
            json!({"command": "ls", "description": 7}),
            json!({"command": "ls", "timeout": "120000"}),
            json!({"command": "ls", "timeout": null}),
            json!({"command": "ls", "run_in_background": "true"}),
            json!({"command": "ls", "run_in_background": 1}),
        ] {
            let what = input.to_string();
            refused(
                decide(&call("Bash", input), &who, &facts),
                "worker.bash.key",
                &what,
            );
        }
        // The key is refused before the command is read.
        let both = json!({"command": "git push", "dangerouslyDisableSandbox": true});
        refused(
            decide(&call("Bash", both), &who, &facts),
            "worker.bash.key",
            "a push outside the sandbox",
        );
    }

    #[test]
    fn a_command_that_names_the_cli_is_refused() {
        let facts = facts();
        for command in [
            "/opt/lh/bin/leadhand next /r",
            "/opt/lh/bin/leadhand",
            "echo /opt/lh/bin/leadhand",
            "ls '/opt/lh/bin/leadhand'",
            "echo \"run /opt/lh/bin/leadhand status\"",
            "ls # /opt/lh/bin/leadhand",
            "cat /opt/lh/bin/leadhand.bak",
            "cat x/opt/lh/bin/leadhand",
            "cd /r && /opt/lh/bin/leadhand record /r started",
            "echo $(/opt/lh/bin/leadhand status /r)",
            "echo `/opt/lh/bin/leadhand status /r`",
            "ls > /opt/lh/bin/leadhand",
            "X=/opt/lh/bin/leadhand ls",
            "if true; then /opt/lh/bin/leadhand next /r; fi",
            "cat <<EOF\n/opt/lh/bin/leadhand\nEOF",
            // Spelled so that the text doesn't hold the path and the word does.
            "/opt/lh/bin/lead''hand next /r",
            "/opt/lh/bin/lead\\hand next /r",
            "\"/opt/lh/bin\"/leadhand next /r",
            "'/opt'/lh/bin/leadhand next /r",
            "sh -c '/opt/lh/bin/lead\"\"hand next /r'",
            "sh -c \"sh -c '/opt/lh/bin/lead\\\\hand next /r'\"",
            "sh -c 'if true; then /opt/lh/bin/lead\"\"hand next; fi'",
            // And where no word of a command stands.
            "X=/opt/lh/bin/lead''hand; $X next /r",
            "ls > /opt/lh/bin/lead\\hand",
            "X=\"/opt/lh\"/bin/leadhand sh -c '$X next'",
        ] {
            for agent in Agent::ALL {
                refused(
                    bash(agent, command, &facts),
                    "worker.bash.cli",
                    &format!("{agent:?}: {command}"),
                );
            }
        }
        // The folder the CLI is in is not the CLI.
        passes(
            bash(Agent::Scout, "ls /opt/lh/bin", &facts),
            "ls /opt/lh/bin",
        );
        // Facts with no CLI in them can't tell, so nothing passes.
        let mut blank = facts.clone();
        blank.cli = PathBuf::new();
        refused(
            bash(Agent::Scout, "ls", &blank),
            "worker.bash.cli",
            "no CLI",
        );
        blank.cli = PathBuf::from("leadhand");
        refused(
            bash(Agent::Scout, "ls", &blank),
            "worker.bash.cli",
            "a CLI by name only",
        );
    }

    /// A Codex dispatch line, as the engine writes it, and its words.
    fn codex_line(dispatch: &str) -> (String, Vec<String>) {
        let argv: Vec<String> = [
            CLI,
            "dispatch",
            "--run",
            "/r/my run",
            "--dispatch-id",
            dispatch,
            "--card",
            "1",
            "--attempt",
            "1",
            "--role",
            "implementer",
            "--model",
            "",
            "--effort",
            "",
            "--brief",
            "/w s/.leadhand/1/c1-a1-implement-1/brief.md",
            "--cwd",
            "/w s",
            "--kind",
            "implement",
            "--branch",
            "lh/it's",
        ]
        .map(str::to_string)
        .to_vec();
        let os: Vec<OsString> = argv.iter().map(OsString::from).collect();
        (command_line(&os).into_string().unwrap(), argv)
    }

    #[test]
    fn the_codex_proxy_runs_the_line_it_was_issued_and_no_other() {
        let (line, argv) = codex_line("c1-a1-implement-1");
        let (other, _) = codex_line("c2-a1-implement-1");
        let mut facts = facts();
        facts.issued.codex_lines = vec![other.clone(), line.clone()];
        assert_eq!(
            bash(Agent::Codex, &line, &facts),
            Decision::Approve { argv: argv.clone() }
        );
        // With the keys the guard knows, and with none it doesn't.
        let more = json!({"command": line, "description": "d", "timeout": 600000});
        assert_eq!(
            decide(&call("Bash", more), &worker(Agent::Codex), &facts),
            Decision::Approve { argv }
        );
        let outside = json!({"command": line, "dangerouslyDisableSandbox": true});
        refused(
            decide(&call("Bash", outside), &worker(Agent::Codex), &facts),
            "worker.bash.key",
            "the line, outside the sandbox",
        );
        // Byte for byte.
        let (never, _) = codex_line("c3-a1-implement-1");
        for command in [
            format!("{line} "),
            format!(" {line}"),
            format!("{line}\n"),
            line.replacen(' ', "  ", 1),
            line.replacen("dispatch", "'dispatch'", 1),
            format!("{line} --resume x"),
            format!("{line}; {other}"),
            never,
        ] {
            refused(
                bash(Agent::Codex, &command, &facts),
                "worker.bash.cli",
                &command,
            );
        }
        // The proxy alone.
        for agent in [
            Agent::Implementer,
            Agent::Reviewer,
            Agent::Verifier,
            Agent::Scout,
        ] {
            refused(
                bash(agent, &line, &facts),
                "worker.bash.cli",
                &format!("{agent:?}"),
            );
        }
        // Once the dispatch has its result the line is issued no longer.
        facts.issued.codex_lines = vec![other];
        refused(
            bash(Agent::Codex, &line, &facts),
            "worker.bash.cli",
            "a line of a dispatch that is over",
        );
        // A line that is no plain call of the CLI is approved for no one, issued or not.
        for odd in [
            "ls".to_string(),
            format!("ls; {line}"),
            format!("X=1 {line}"),
            format!("{line} > /r/out"),
            format!("{line} --note $(id)"),
            format!("{line} --guard-token t"),
            "/opt/lh/bin/leadhand2 dispatch".to_string(),
            "/opt/lh/bin/leadhand dispatch --run *".to_string(),
        ] {
            facts.issued.codex_lines = vec![odd.clone()];
            let got = bash(Agent::Codex, &odd, &facts);
            assert!(!matches!(got, Decision::Approve { .. }), "{odd}: approved");
            if odd != "ls" {
                refused(got, "worker.bash.cli", &odd);
            }
        }
    }

    #[test]
    fn a_command_that_publishes_is_refused() {
        let facts = facts();
        for command in [
            "git push",
            "git -c a=b push",
            "sh -c \"git push\"",
            "gh pr create",
            // `git` with a `push` subcommand, wherever its options put it.
            "git push origin main",
            "git push --dry-run",
            "git -C /x push",
            "git -C /x -c a=b --no-pager push origin",
            "git --git-dir=/x/.git push",
            "git --git-dir /x/.git --work-tree /x push",
            "git --exec-path=/x -p -P --bare push",
            "/usr/bin/git push",
            "./git push",
            "GIT push",
            "Git Push",
            "/opt/homebrew/bin/GH pr create",
            "'git' push",
            "g\\it push",
            "git 'push'",
            "git \"pu\"sh",
            // An option the guard doesn't know may or may not take the next word.
            "git --new-option x push",
            "git --new-option push",
            "git -c alias.p=push p",
            "git --config-env alias.p=P p",
            "git --config-env=ALIAS.p=P p",
            "git --attr-source push log",
            // A subcommand, or a command word, only a shell can tell.
            "git $SUB origin",
            "git pu* origin",
            "git \"$(echo push)\"",
            "$GIT push origin",
            "g?t push",
            // `gh` as a command word.
            "gh",
            "gh api repos/x/y/pulls",
            "/opt/homebrew/bin/gh pr merge 1",
            "\"gh\" pr edit 1",
            "g\\h pr view",
            // In any command of the text.
            "cd /x && git push",
            "git status; git push",
            "ls | gh pr create -F -",
            "true || gh pr create",
            "git push &",
            "echo $(git push)",
            "echo `gh pr list`",
            "echo \"$(gh pr view)\"",
            "(gh pr view)",
            "cat <(gh pr diff 1)",
            "x=1 gh pr create",
            "GIT_DIR=/x git push",
            "gh pr create > /dev/null",
            "x=$(gh pr create)",
            "ls > \"$(git push)\"",
            "ls 2> >(gh pr comment 1 -F -)",
            "ls\ngit push",
            // In the text a quoted word holds.
            "sh -c 'gh pr create'",
            "sh -c 'cd /x; git push'",
            "bash -c \"sh -c 'git push'\"",
            "bash -lc \"cd /x && gh pr merge 1 --squash\"",
            "eval \"gh pr merge 1\"",
            "sh -c 'if true; then git push; fi'",
            "sh -c 'git push # now'",
            "sh -c 'for r in a b; do gh pr create; done'",
            "ssh host 'git push'",
            // The guard can't tell a command that runs its words from one that only reads
            // them, so a mention is refused too.
            "grep -rn 'git push' docs",
            "git commit -m \"git push now retries\"",
            // After a command that runs its words as a command.
            "env git push",
            "env GH_TOKEN=x gh pr create",
            "command gh pr create",
            "exec git push",
            "eval git push",
            "nohup git push",
            "nice -n 5 git push",
            "timeout 60 gh pr create",
            "xargs gh pr comment 1 -b",
            "xargs -n 1 git push origin",
            "sudo -u x git push",
            "/usr/bin/env git push",
            "sh -c gh",
            "'time' git push",
        ] {
            for agent in [Agent::Implementer, Agent::Codex] {
                refused(
                    bash(agent, command, &facts),
                    "worker.bash.publish",
                    &format!("{agent:?}: {command}"),
                );
            }
        }
        for command in [
            "git log --grep push",
            "echo gh",
            "git status",
            "git -C /x status",
            "git log --oneline -- push",
            "git stash push",
            "git config push.default simple",
            "git commit -m \"add the feature\"",
            "git commit -m 'explain what gh does'",
            "git -c a=b commit -m push",
            "git diff HEAD~1 -- docs/push.md",
            "ls gh",
            "cat docs/gh.md push",
            "grep -rn \"gh\" src",
            "echo \"see the gh docs\"",
            "ghc Main.hs",
            "ls gh-pages",
            "cargo test push",
            "env FOO=1 make push",
            "sh -c 'make test'",
            "printf '%s\\n' \"it's done\"",
        ] {
            passes(bash(Agent::Implementer, command, &facts), command);
        }
    }

    #[test]
    fn a_command_the_guard_cannot_split_is_refused() {
        let facts = facts();
        for command in [
            "echo 'never closed",
            "echo $'a'",
            "cat <<EOF\nx\nEOF",
            "ls \\\n-l",
            "ls # a comment",
            "if true; then ls; fi",
            "echo $((1 + 1))",
            "ls a\0b",
        ] {
            refused(
                bash(Agent::Implementer, command, &facts),
                "worker.bash.split",
                command,
            );
        }
        for command in ["", "  ", "ls -l | wc -l", "cd src && cargo test 2>&1"] {
            passes(bash(Agent::Implementer, command, &facts), command);
        }
    }

    /// What an implementer is told for a Write and for an Edit of `path`, which are the
    /// same.
    #[track_caller]
    fn written(path: &str, facts: &Facts) -> Decision {
        let who = worker(Agent::Implementer);
        let write = json!({"file_path": path, "content": "x"});
        let edit = json!({
            "file_path": path,
            "old_string": "a",
            "new_string": "b",
            "replace_all": false,
        });
        let got = decide(&call("Write", write), &who, facts);
        assert_eq!(decide(&call("Edit", edit), &who, facts), got, "{path}");
        got
    }

    #[test]
    fn a_worker_writes_in_its_workspace_and_not_in_its_git_entry() {
        let w = World::new();
        for rel in [
            "ws/src/a.rs",
            "ws/src/new.rs",
            "ws/new/folder/b.rs",
            "ws/.claude/x",
            "ws/.claude/settings.json",
            "ws/.gitignore",
            "ws/.github/workflows/ci.yml",
            "ws/src/.gitkeep",
            "ws/.leadhand/1/c1-a1-implement-1/report.md",
            // A link that stays in the workspace, and the workspace by its other name.
            "ws/inner/a.rs",
            "ws/inner/new.rs",
            "wslink/src/a.rs",
            "ws//src/./a.rs",
        ] {
            passes(written(&w.at(rel), &w.facts), rel);
        }
        for rel in [
            "ws/.git/config",
            "ws/.git",
            "ws/.git/hooks/pre-commit",
            "ws/.git/new/folder/x",
            "ws/.GIT/config",
            "ws/.Git/hooks/pre-commit",
            "ws/sub/.git/config",
            "ws/sub/.GIT/new",
            "ws/new/.git/config",
            "ws/gitlink/config",
            "ws/gitlink",
            "wslink/.git/config",
            // Out of the workspace.
            "ws/../x",
            "ws/../ws/src/a.rs",
            "ws/src/../a.rs",
            "ws/src/../.git/config",
            "ws/new/../../x",
            "outside/x",
            "outside/new",
            "ws2/src/a.rs",
            "ws",
            "ws/",
            "",
            // Through a link.
            "ws/link/x",
            "ws/link/new/y",
            "ws/link",
            "ws/dangling",
            "ws/dangling/x",
            "ws/loop",
            "ws/loop/x",
            "ws/peek/stamp",
            // A second name of a file that has one outside.
            "ws/hard",
            // Below a file.
            "ws/src/a.rs/x",
        ] {
            refused(written(&w.at(rel), &w.facts), "worker.write.path", rel);
        }
        for path in [
            "/tmp/x",
            "/",
            "",
            "src/a.rs",
            "./src/a.rs",
            "~/x",
            "ws/src/a.rs",
            "/dev/null",
            "/tmp/a\0b",
        ] {
            refused(written(path, &w.facts), "worker.write.path", path);
        }
        // The workspace spelled in another case is the workspace where the volume says so,
        // and nowhere else.
        let shouted = written(&w.at("WS/src/a.rs"), &w.facts);
        if w.folds_case {
            passes(shouted, "WS/src/a.rs");
        } else {
            refused(shouted, "worker.write.path", "WS/src/a.rs");
        }
        for rel in ["WS/.git/config", "WS/.GIT/config", "WSLINK/.git/x"] {
            refused(written(&w.at(rel), &w.facts), "worker.write.path", rel);
        }
    }

    #[test]
    fn a_write_the_guard_cannot_place_is_refused() {
        let w = World::new();
        let who = worker(Agent::Implementer);
        let file = w.at("ws/src/a.rs");
        for (tool, input) in [
            ("Write", json!({"content": "x"})),
            ("Write", json!({"file_path": null, "content": "x"})),
            ("Write", json!({"file_path": [file], "content": "x"})),
            (
                "Write",
                json!({"file_path": file, "content": "x", "mode": 511}),
            ),
            (
                "Write",
                json!({"file_path": file, "content": "x", "path": "/tmp/x"}),
            ),
            ("Edit", json!({"old_string": "a", "new_string": "b"})),
            (
                "Edit",
                json!({"file_path": file, "old_string": "a", "new_string": "b", "to": "/tmp/x"}),
            ),
        ] {
            let what = format!("{tool} {input}");
            refused(
                decide(&call(tool, input), &who, &w.facts),
                "worker.write.path",
                &what,
            );
        }
        // Facts whose workspace is nowhere, or is no absolute path, place nothing.
        for workspace in [w.at("gone"), "ws".to_string(), String::new()] {
            let mut facts = w.facts.clone();
            facts.workspace = PathBuf::from(&workspace);
            refused(written(&file, &facts), "worker.write.path", &workspace);
        }
        // A workspace whose Git entry is a file, as a linked worktree's is.
        fs::create_dir_all(w.dir.path().join("wt/src")).unwrap();
        fs::write(
            w.dir.path().join("wt/.git"),
            "gitdir: /x/.git/worktrees/wt\n",
        )
        .unwrap();
        let mut facts = w.facts.clone();
        facts.workspace = w.dir.path().join("wt");
        passes(written(&w.at("wt/src/a.rs"), &facts), "wt/src/a.rs");
        refused(
            written(&w.at("wt/.git"), &facts),
            "worker.write.path",
            "wt/.git",
        );
        refused(
            written(&w.at("wt/.GIT"), &facts),
            "worker.write.path",
            "wt/.GIT",
        );
        // The first workspace is now outside.
        refused(written(&file, &facts), "worker.write.path", "ws/src/a.rs");
    }

    /// What a scout is told for a Read of `path`.
    fn read(path: &str, facts: &Facts) -> Decision {
        decide(
            &call("Read", json!({"file_path": path})),
            &worker(Agent::Scout),
            facts,
        )
    }

    /// What a scout is told for a Grep and for a Glob below `path`, which are the same.
    #[track_caller]
    fn searched(path: &str, facts: &Facts) -> Decision {
        let who = worker(Agent::Scout);
        let grep = json!({"pattern": "x", "path": path, "output_mode": "content", "-n": true});
        let glob = json!({"pattern": "**/*.rs", "path": path});
        let got = decide(&call("Grep", grep), &who, facts);
        assert_eq!(decide(&call("Glob", glob), &who, facts), got, "{path}");
        got
    }

    #[test]
    fn a_worker_reads_nothing_the_settings_deny() {
        let w = World::new();
        for rel in [
            "run/guard/stamp",
            "run/guard",
            "run/guard/",
            "run/guard/new/x",
            "records/session.jsonl",
            "later",
            "later/x/y",
            // By another spelling.
            "ws/peek/stamp",
            "ws/peek",
            "ws/peekrun/guard/stamp",
            "ws/peekrun/guard/new",
            "ws/hardrec",
            "run/guard/../guard/stamp",
            "run/../run/guard/stamp",
            "ws/../run/guard/stamp",
            "run//guard/./stamp",
        ] {
            refused(read(&w.at(rel), &w.facts), "worker.read.denied", rel);
            refused(searched(&w.at(rel), &w.facts), "worker.read.denied", rel);
        }
        if w.folds_case {
            for rel in ["RUN/guard/stamp", "run/GUARD/stamp", "run/Guard", "LATER/x"] {
                refused(read(&w.at(rel), &w.facts), "worker.read.denied", rel);
                refused(searched(&w.at(rel), &w.facts), "worker.read.denied", rel);
            }
        }
        for rel in [
            "ws/src/a.rs",
            "ws/src/none.rs",
            "ws/.git/config",
            "ws/link/x",
            "outside/x",
            "run/deck.md",
            "run/guardian",
            "records/session.jsonl.bak",
            "records/other.jsonl",
            "laterx",
        ] {
            passes(read(&w.at(rel), &w.facts), rel);
        }
        for path in ["src/a.rs", "", "~/x", "./x", "/tmp/a\0b"] {
            refused(read(path, &w.facts), "worker.read.denied", path);
        }
        // A search reads everything below where it starts.
        for rel in [
            "ws",
            "ws/src",
            "ws/inner",
            "outside",
            "ws/link",
            "run/guardian",
        ] {
            passes(searched(&w.at(rel), &w.facts), rel);
        }
        for rel in ["run", "records", "ws/peekrun", ""] {
            refused(searched(&w.at(rel), &w.facts), "worker.read.denied", rel);
        }
        for path in ["/", "src", ".", "", "~"] {
            refused(searched(path, &w.facts), "worker.read.denied", path);
        }
    }

    #[test]
    fn a_read_the_guard_cannot_place_is_refused() {
        let w = World::new();
        let who = worker(Agent::Scout);
        let file = w.at("ws/src/a.rs");
        let ws = w.at("ws");
        let whole = [
            (
                "Read",
                json!({"file_path": file, "offset": 1, "limit": 20, "pages": "1-2"}),
            ),
            (
                "Grep",
                json!({
                    "pattern": "x", "path": ws, "glob": "*.rs", "output_mode": "content",
                    "-A": 1, "-B": 1, "-C": 1, "context": 1, "-n": true, "-i": true,
                    "type": "rust", "head_limit": 5, "offset": 0, "multiline": false,
                }),
            ),
            ("Glob", json!({"pattern": "src/**/*.rs", "path": ws})),
        ];
        for (tool, input) in whole {
            let what = format!("{tool} {input}");
            passes(decide(&call(tool, input), &who, &w.facts), &what);
        }
        for (tool, input) in [
            ("Read", json!({})),
            ("Read", json!({"file_path": null})),
            ("Read", json!({"file_path": 7})),
            ("Read", json!({"file_path": file, "also": "/x"})),
            (
                "Read",
                json!({"file_path": file, "path": w.at("run/guard/stamp")}),
            ),
            // The folder a search starts in when it names none is not among the facts.
            ("Grep", json!({"pattern": "x"})),
            ("Glob", json!({"pattern": "*.rs"})),
            ("Grep", json!({"pattern": "x", "path": null})),
            ("Grep", json!({"pattern": "x", "path": ["/"]})),
            ("Grep", json!({"pattern": "x", "path": ws, "paths": ["/"]})),
            ("Grep", json!({"pattern": "x", "path": ws, "glob": 1})),
            ("Glob", json!({"path": ws})),
            ("Glob", json!({"pattern": 1, "path": ws})),
            ("Glob", json!({"pattern": "*.rs", "path": ws, "root": "/"})),
            // A pattern that leaves the folder it is given.
            ("Glob", json!({"pattern": "/etc/**", "path": ws})),
            ("Glob", json!({"pattern": "../run/guard/*", "path": ws})),
            ("Glob", json!({"pattern": "src/../../run/**", "path": ws})),
            ("Glob", json!({"pattern": "~/**", "path": ws})),
            ("Glob", json!({"pattern": "{src,/etc}/**", "path": ws})),
            (
                "Grep",
                json!({"pattern": "x", "path": ws, "glob": "../run/**"}),
            ),
            (
                "Grep",
                json!({"pattern": "x", "path": ws, "glob": "/etc/**"}),
            ),
        ] {
            let what = format!("{tool} {input}");
            refused(
                decide(&call(tool, input), &who, &w.facts),
                "worker.read.denied",
                &what,
            );
        }
        // A denied path the guard can't place denies everything.
        let mut facts = w.facts.clone();
        facts.deny_read = vec![PathBuf::from("run/guard")];
        refused(
            read(&file, &facts),
            "worker.read.denied",
            "a relative entry",
        );
        facts.deny_read = vec![w.dir.path().join("ws/loop/guard")];
        refused(
            read(&file, &facts),
            "worker.read.denied",
            "an entry in a loop",
        );
        // So does a pattern, which is no path: read as one it would deny nothing.
        for pattern in ["run/guard/**", "run/gu?rd", "run/[g]uard", "run/{guard,x}"] {
            facts.deny_read = vec![w.dir.path().join(pattern)];
            refused(read(&file, &facts), "worker.read.denied", pattern);
            refused(searched(&ws, &facts), "worker.read.denied", pattern);
        }
        // With nothing denied, nothing is refused that the guard can place.
        facts.deny_read = Vec::new();
        passes(read(&w.at("run/guard/stamp"), &facts), "nothing denied");
        passes(searched("/", &facts), "nothing denied");
    }

    /// The name macOS gives the file at `rel` in the temp folder by its volume and inode,
    /// `/.vol/<device>/<inode>`, on a system that has such names. The name leads to the
    /// file; what sets it apart is that `/.vol/<device>`, the folder it stands in, is not
    /// there when asked for.
    fn by_inode(w: &World, rel: &str) -> Option<String> {
        if !Path::new("/.vol").is_dir() {
            return None;
        }
        let found = fs::symlink_metadata(w.dir.path().join(rel)).unwrap();
        let name = format!("/.vol/{}/{}", found.dev(), found.ino());
        let through = fs::symlink_metadata(&name).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(id_of(&through), id_of(&found), "{name} is another file");
        Some(name)
    }

    const NO_VOL: &str = "skipped: this system has no /.vol, so no path by volume and inode";

    /// A name that is found below a name that isn't: the reader's picture of such a path is
    /// wrong, so it places nothing, whatever the path leads to.
    #[test]
    fn a_name_found_below_a_name_not_found_places_nothing() {
        let w = World::new();
        let Some(folder) = by_inode(&w, "run/guard") else {
            eprintln!("{NO_VOL}");
            return;
        };
        let file = by_inode(&w, "run/guard/stamp").unwrap();
        for path in [
            folder.clone(),
            file,
            format!("{folder}/stamp"),
            format!("{folder}/new"),
            format!("{folder}/new/deeper"),
        ] {
            assert!(place(Path::new(&path)).is_err(), "{path} is placed");
        }
    }

    /// What isn't there yet is placed as before: a new file in a new folder, below the
    /// deepest folder that exists, with nothing found under the first name not found.
    #[test]
    fn names_not_there_yet_are_placed_below_the_deepest_folder_that_is() {
        let w = World::new();
        let t = fs::canonicalize(w.dir.path()).unwrap();
        let placed = |rel: &str| {
            let place = place(&w.dir.path().join(rel)).unwrap_or_else(|why| panic!("{rel}: {why}"));
            (place.real, place.missing)
        };
        let names = |names: &[&str]| names.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            placed("ws/new/folder/b.rs"),
            (t.join("ws"), names(&["new", "folder", "b.rs"]))
        );
        assert_eq!(
            placed("ws/src/new.rs"),
            (t.join("ws/src"), names(&["new.rs"]))
        );
        assert_eq!(placed("ws/src/a.rs"), (t.join("ws/src/a.rs"), names(&[])));
        // Below a link that is followed.
        assert_eq!(
            placed("ws/inner/new/c.rs"),
            (t.join("ws/src"), names(&["new", "c.rs"]))
        );
        assert_eq!(
            placed("ws/link/new/folder"),
            (t.join("outside"), names(&["new", "folder"]))
        );
        // So a worker still writes a new file in a new folder of its workspace, and reads
        // and searches what isn't there yet.
        for rel in ["ws/new/folder/b.rs", "ws/a/b/c/d/e.rs", "ws/inner/new/c.rs"] {
            passes(written(&w.at(rel), &w.facts), rel);
            passes(read(&w.at(rel), &w.facts), rel);
            passes(searched(&w.at(rel), &w.facts), rel);
        }
        refused(
            written(&w.at("ws/link/new/folder"), &w.facts),
            "worker.write.path",
            "ws/link/new/folder",
        );
        refused(
            read(&w.at("run/guard/new/folder/x"), &w.facts),
            "worker.read.denied",
            "run/guard/new/folder/x",
        );
    }

    /// A path by volume and inode goes past every folder above the file, a denied one too.
    /// The guard can't place it, so it reads and searches nothing through one.
    #[test]
    fn a_path_by_volume_and_inode_reads_nothing() {
        let w = World::new();
        let Some(folder) = by_inode(&w, "run/guard") else {
            eprintln!("{NO_VOL}");
            return;
        };
        let named = |rel: &str| by_inode(&w, rel).unwrap();
        // The denied folder, what is in it, a denied file, and a second name of one.
        for path in [
            format!("{folder}/stamp"),
            named("run/guard/stamp"),
            folder.clone(),
            format!("{folder}/new"),
            format!("{folder}/new/deeper"),
            named("records/session.jsonl"),
            named("ws/hardrec"),
        ] {
            refused(read(&path, &w.facts), "worker.read.denied", &path);
            refused(searched(&path, &w.facts), "worker.read.denied", &path);
        }
        // A folder above the denied one, and one beside it: by such a path the guard can
        // tell neither from it.
        for rel in ["run", "records", "ws", "ws/src", "ws/src/a.rs", "outside/x"] {
            let path = named(rel);
            refused(read(&path, &w.facts), "worker.read.denied", &path);
            refused(searched(&path, &w.facts), "worker.read.denied", &path);
            let below = format!("{path}/guard/stamp");
            refused(read(&below, &w.facts), "worker.read.denied", &below);
            refused(searched(&below, &w.facts), "worker.read.denied", &below);
        }
        // Through a link a worker made to such a path.
        symlink(&folder, w.dir.path().join("ws/byinode")).unwrap();
        for rel in ["ws/byinode", "ws/byinode/stamp", "ws/byinode/new"] {
            refused(read(&w.at(rel), &w.facts), "worker.read.denied", rel);
            refused(searched(&w.at(rel), &w.facts), "worker.read.denied", rel);
        }
        // With nothing denied, too: a path the guard can't place is refused for that alone.
        let mut open = w.facts.clone();
        open.deny_read = Vec::new();
        let stamp = format!("{folder}/stamp");
        refused(read(&stamp, &open), "worker.read.denied", "nothing denied");
        refused(
            searched(&folder, &open),
            "worker.read.denied",
            "nothing denied",
        );
        // A write by such a path was refused before, for leading out of the workspace, and
        // still is.
        for path in [
            format!("{}/src/a.rs", named("ws")),
            format!("{}/new.rs", named("ws/src")),
            format!("{}/new/folder/b.rs", named("ws")),
            format!("{}/config", named("ws/.git")),
            named("ws/src/a.rs"),
        ] {
            refused(written(&path, &w.facts), "worker.write.path", &path);
        }
    }

    /// macOS has two more names at the root that lead to a file by another road:
    /// `/.nofollow/<path>` and `/.resolve/<flags>/<path>`, the path with links not followed.
    /// Each folder on the first is the folder itself, so identity places it; the second
    /// stands below a name that can't be looked at.
    #[test]
    fn a_path_through_a_root_that_changes_how_links_are_followed_is_placed_or_refused() {
        let w = World::new();
        // The temp folder with no link on its path, for the kernel follows none here.
        let t = fs::canonicalize(w.dir.path()).unwrap();
        let t = t.to_str().unwrap();
        for (root, flags) in [("/.nofollow", ""), ("/.resolve", "/1")] {
            if !Path::new(root).is_dir() {
                eprintln!("skipped: this system has no {root}");
                continue;
            }
            let at = |rel: &str| format!("{root}{flags}{t}/{rel}");
            let stamp = at("run/guard/stamp");
            let found = fs::metadata(&stamp).unwrap_or_else(|e| panic!("{stamp}: {e}"));
            let real = fs::metadata(w.dir.path().join("run/guard/stamp")).unwrap();
            assert_eq!(id_of(&found), id_of(&real), "{stamp} is another file");
            for rel in [
                "run/guard/stamp",
                "run/guard",
                "run/guard/new",
                "records/session.jsonl",
            ] {
                let path = at(rel);
                refused(read(&path, &w.facts), "worker.read.denied", &path);
                refused(searched(&path, &w.facts), "worker.read.denied", &path);
            }
            for rel in ["run", "records"] {
                let path = at(rel);
                refused(searched(&path, &w.facts), "worker.read.denied", &path);
            }
            for rel in [
                "ws/.git/config",
                "ws/sub/.git/new",
                "outside/x",
                "ws/link/x",
            ] {
                let path = at(rel);
                refused(written(&path, &w.facts), "worker.write.path", &path);
            }
        }
    }

    // ---- `/dev` and `/proc` (ruling S1-R80) ----

    /// A refusal of a read whose reason names `folder`.
    #[track_caller]
    fn refused_in(got: Decision, folder: &str, what: &str) {
        match got {
            Decision::Deny(refusal) if refusal.rule == "worker.read.denied" => {
                assert!(
                    refusal.reason.contains(&format!("`{folder}`")),
                    "{what}: the reason doesn't name {folder}: {}",
                    refusal.reason
                );
            }
            other => panic!("{what}: want worker.read.denied for {folder}, got {other:?}"),
        }
    }

    /// The world's facts, and the same with nothing denied: what is refused in `/dev` and
    /// `/proc` is refused whatever the settings say.
    fn denied_or_not(w: &World) -> [Facts; 2] {
        let mut open = w.facts.clone();
        open.deny_read = Vec::new();
        [w.facts.clone(), open]
    }

    /// A name in `/dev` or `/proc` leads to one file in the guard's process and to another
    /// in the session's: a descriptor by its number, `self`. The guard can't place a path
    /// there, so a worker reads and searches nothing in them, by any spelling.
    #[test]
    fn a_worker_reads_and_searches_nothing_in_dev_or_proc() {
        let w = World::new();
        let t = w.dir.path();
        // A descriptor this process is sure to hold, on a file a worker may read.
        let held = fs::File::open(t.join("ws/src/a.rs")).unwrap();
        let held_as = format!("/dev/fd/{}", held.as_raw_fd());
        let spelled = [
            ("/dev/fd/0", "/dev"),
            (held_as.as_str(), "/dev"),
            ("/dev/stdin", "/dev"),
            ("/dev/null", "/dev"),
            ("/dev/fd", "/dev"),
            ("/dev", "/dev"),
            ("/dev/", "/dev"),
            ("/dev/nothing/there", "/dev"),
            ("//dev/null", "/dev"),
            ("/./dev/null", "/dev"),
            ("/DEV/null", "/dev"),
            ("/proc/self/environ", "/proc"),
            ("/proc/1/root/x", "/proc"),
            ("/proc/self/fd/0", "/proc"),
            ("/proc", "/proc"),
            ("/Proc/self/environ", "/proc"),
        ];
        // Where the path leads, however it is spelled: links a worker could have made with
        // its shell.
        symlink("/dev/fd", t.join("ws/fds")).unwrap();
        symlink("/dev/null", t.join("ws/null")).unwrap();
        symlink("/dev", t.join("ws/devs")).unwrap();
        symlink("devs/null", t.join("ws/twice")).unwrap();
        symlink("/", t.join("ws/root")).unwrap();
        let held_through = format!("ws/fds/{}", held.as_raw_fd());
        let linked = [
            ("ws/fds", "/dev"),
            (held_through.as_str(), "/dev"),
            ("ws/null", "/dev"),
            ("ws/devs", "/dev"),
            ("ws/devs/null", "/dev"),
            ("ws/devs/nothing/there", "/dev"),
            ("ws/twice", "/dev"),
            ("ws/root/dev/null", "/dev"),
            ("ws/root/proc/self/environ", "/proc"),
        ];
        for facts in &denied_or_not(&w) {
            for (path, folder) in spelled {
                refused_in(read(path, facts), folder, path);
                refused_in(searched(path, facts), folder, path);
            }
            for (rel, folder) in linked {
                refused_in(read(&w.at(rel), facts), folder, rel);
                refused_in(searched(&w.at(rel), facts), folder, rel);
            }
        }
        drop(held);
    }

    /// A link can go into `/dev` or `/proc` and out again: by a `..`, and on Linux by the
    /// links there that lead to a process's own folder and files. Where such a path ends for
    /// the guard says nothing of where it ends for the session, so it reads nothing either.
    #[test]
    fn a_path_that_goes_through_dev_or_proc_and_out_again_reads_nothing() {
        let w = World::new();
        let t = w.dir.path();
        let real = fs::canonicalize(t).unwrap();
        let real = real.to_str().unwrap();
        symlink("/dev/..", t.join("ws/out")).unwrap();
        symlink(format!("/dev/..{real}/ws/src"), t.join("ws/back")).unwrap();
        let through_dev = [
            "ws/out".to_string(),
            format!("ws/out{real}/ws/src/a.rs"),
            format!("ws/out{real}/ws/src/new.rs"),
            "ws/back".to_string(),
            "ws/back/a.rs".to_string(),
        ];
        for facts in &denied_or_not(&w) {
            for rel in &through_dev {
                refused_in(read(&w.at(rel), facts), "/dev", rel);
                refused_in(searched(&w.at(rel), facts), "/dev", rel);
            }
        }
        if fs::symlink_metadata("/proc/self/cwd").is_err() {
            eprintln!("skipped: this system has no /proc/self/cwd, so no link out of /proc");
            return;
        }
        let held = fs::File::open(t.join("ws/src/a.rs")).unwrap();
        symlink("/proc/self/cwd", t.join("ws/cwd")).unwrap();
        symlink("/proc/self/fd", t.join("ws/pfds")).unwrap();
        let through_proc = [
            "ws/cwd".to_string(),
            "ws/cwd/x".to_string(),
            format!("ws/pfds/{}", held.as_raw_fd()),
        ];
        for facts in &denied_or_not(&w) {
            for rel in &through_proc {
                refused_in(read(&w.at(rel), facts), "/proc", rel);
                refused_in(searched(&w.at(rel), facts), "/proc", rel);
            }
        }
        drop(held);
    }

    /// macOS's roots that change how links are followed lead to `/dev` as well. Through
    /// `/.nofollow` each folder is the folder itself, `/dev` too; `/.resolve/<flags>` can't
    /// be looked at, so nothing below it is placed.
    #[test]
    fn dev_through_a_root_that_changes_how_links_are_followed_reads_nothing() {
        let w = World::new();
        let held = fs::File::open(w.dir.path().join("ws/src/a.rs")).unwrap();
        let held_as = format!("/.nofollow/dev/fd/{}", held.as_raw_fd());
        for facts in &denied_or_not(&w) {
            if Path::new("/.nofollow").is_dir() {
                for path in ["/.nofollow/dev/null", "/.nofollow/dev", held_as.as_str()] {
                    refused_in(read(path, facts), "/dev", path);
                    refused_in(searched(path, facts), "/dev", path);
                }
            } else {
                eprintln!("skipped: this system has no /.nofollow");
            }
            if Path::new("/.resolve").is_dir() {
                for path in ["/.resolve/1/dev/null", "/.resolve/1/dev"] {
                    refused(read(path, facts), "worker.read.denied", path);
                    refused(searched(path, facts), "worker.read.denied", path);
                }
            } else {
                eprintln!("skipped: this system has no /.resolve");
            }
        }
        drop(held);
    }

    /// A folder elsewhere that is only named `dev` or `proc`, and a name at the root that
    /// only starts with those letters, is no concern of the rule.
    #[test]
    fn a_folder_that_only_shares_a_name_with_dev_or_proc_is_read() {
        let w = World::new();
        let t = w.dir.path();
        for folder in ["ws/dev/fd", "ws/proc/self", "outside/dev"] {
            fs::create_dir_all(t.join(folder)).unwrap();
        }
        let files = [
            "ws/dev/x",
            "ws/dev/null",
            "ws/dev/fd/0",
            "ws/proc/y",
            "ws/proc/self/environ",
            "outside/dev/x",
        ];
        for file in files {
            fs::write(t.join(file), "x").unwrap();
        }
        for facts in &denied_or_not(&w) {
            for rel in files.into_iter().chain(["ws/dev/new", "ws/proc/new/z"]) {
                passes(read(&w.at(rel), facts), rel);
                passes(searched(&w.at(rel), facts), rel);
            }
            for rel in [
                "ws/dev",
                "ws/proc",
                "ws/dev/fd",
                "ws/proc/self",
                "outside/dev",
            ] {
                passes(searched(&w.at(rel), facts), rel);
            }
            for path in [
                "/devices/x",
                "/dev-x",
                "/devfs/x",
                "/process/y",
                "/procfs",
                "/pro/c",
            ] {
                let top: PathBuf = Path::new(path).components().take(2).collect();
                if fs::symlink_metadata(&top).is_ok() {
                    eprintln!("skipped: this system has a {}", top.display());
                    continue;
                }
                passes(read(path, facts), path);
                passes(searched(path, facts), path);
            }
        }
        // A write in `/dev` or `/proc` was refused before, for leading out of the workspace,
        // and still is; in a folder of the workspace that is named like them it passes.
        for path in ["/dev/null", "/dev/fd/1", "/proc/self/mem", "/proc/x"] {
            refused(written(path, &w.facts), "worker.write.path", path);
        }
        for rel in ["ws/dev/new.rs", "ws/proc/self/new.rs"] {
            passes(written(&w.at(rel), &w.facts), rel);
        }
    }

    /// A link is followed one name at a time to where the system takes it: the place is the
    /// one the system's own answer gives, for a link of any shape.
    #[test]
    fn a_link_is_followed_to_where_the_system_takes_it() {
        let w = World::new();
        let t = w.dir.path();
        let links = [
            ("ws/a1", "a2".to_string()),
            ("ws/a2", "a3".to_string()),
            ("ws/a3", "src".to_string()),
            ("ws/src/up", "../../outside".to_string()),
            ("ws/src/back", "../../run/guard".to_string()),
            ("ws/abs", w.at("ws/src")),
            ("ws/dot", ".".to_string()),
            ("ws/dots", "./src/./../src".to_string()),
            ("ws/slash", "src/".to_string()),
            ("ws/top", "/".to_string()),
            ("ws/over", "/../..".to_string()),
            ("ws/tofile", "src/a.rs".to_string()),
            // A `..` after a link steps up from where the link leads, not from where it is.
            ("ws/vialink", "link/../ws/inner".to_string()),
        ];
        for (link, text) in &links {
            symlink(text, t.join(link)).unwrap();
        }
        // A row of 41 links, more than macOS (32) or Linux (40) follows; its last 8 are a
        // row short enough for both.
        for n in 0..41 {
            let next = if n < 40 {
                format!("c{}", n + 1)
            } else {
                "src".to_string()
            };
            symlink(next, t.join(format!("ws/c{n}"))).unwrap();
        }
        for rel in [
            "ws/a1",
            "ws/a1/a.rs",
            "ws/src/up",
            "ws/src/up/x",
            "ws/src/back/stamp",
            "ws/abs",
            "ws/abs/a.rs",
            "ws/dot",
            "ws/dot/src/a.rs",
            "ws/dots",
            "ws/dots/a.rs",
            "ws/slash",
            "ws/top",
            "ws/over",
            "ws/tofile",
            "ws/vialink",
            "ws/vialink/a.rs",
            "ws/c33",
            "ws/c33/a.rs",
            "ws/link",
            "ws/link/x",
            "ws/inner",
            "ws/gitlink/config",
            "ws/peek/stamp",
            "ws/peekrun/guard",
            "wslink/src/a.rs",
        ] {
            let path = t.join(rel);
            let placed = place(&path).unwrap_or_else(|why| panic!("{rel}: {why}"));
            assert_eq!(placed.real, fs::canonicalize(&path).unwrap(), "{rel}");
            assert!(placed.missing.is_empty(), "{rel}");
        }
        // A ring, a link to nothing, and a row too long place nothing.
        symlink("r2", t.join("ws/r1")).unwrap();
        symlink("r1", t.join("ws/r2")).unwrap();
        for rel in [
            "ws/r1",
            "ws/r1/x",
            "ws/loop",
            "ws/dangling",
            "ws/dangling/x",
            "ws/c0",
            "ws/c0/a.rs",
        ] {
            assert!(place(&t.join(rel)).is_err(), "{rel} is placed");
        }
        // So the rules say of a path through a link what they say of where it leads.
        for rel in [
            "ws/a1/new.rs",
            "ws/vialink/new.rs",
            "ws/dots/new.rs",
            "ws/tofile",
        ] {
            passes(written(&w.at(rel), &w.facts), rel);
        }
        for rel in ["ws/src/up/new", "ws/src/up/x", "ws/top/x"] {
            refused(written(&w.at(rel), &w.facts), "worker.write.path", rel);
        }
        for rel in ["ws/src/back/stamp", "ws/src/back", "ws/src/back/new"] {
            refused(read(&w.at(rel), &w.facts), "worker.read.denied", rel);
            refused(searched(&w.at(rel), &w.facts), "worker.read.denied", rel);
        }
        // A link with no text leads nowhere, where the system lets one be made.
        if symlink("", t.join("ws/empty")).is_ok() {
            for rel in ["ws/empty", "ws/empty/x"] {
                assert!(place(&t.join(rel)).is_err(), "{rel} is placed");
            }
        }
    }

    // ---- A write through `/dev` or `/proc` (ruling S1-R81) ----

    /// A refusal of a write whose reason names `folder`.
    #[track_caller]
    fn write_refused_in(got: Decision, folder: &str, what: &str) {
        match got {
            Decision::Deny(refusal) if refusal.rule == "worker.write.path" => {
                assert!(
                    refusal.reason.contains(&format!("`{folder}`")),
                    "{what}: the reason doesn't name {folder}: {}",
                    refusal.reason
                );
            }
            other => panic!("{what}: want worker.write.path for {folder}, got {other:?}"),
        }
    }

    /// A path that goes through `/dev` and comes back into the workspace ends, for the guard,
    /// where a worker may write. Where it ends for the session the guard can't say, so a
    /// worker writes nothing through one.
    #[test]
    fn a_worker_writes_nothing_through_dev_or_proc() {
        let w = World::new();
        let t = w.dir.path();
        let real = fs::canonicalize(t).unwrap();
        let real = real.to_str().unwrap();
        symlink("/dev/..", t.join("ws/out")).unwrap();
        symlink(format!("/dev/..{real}/ws/src"), t.join("ws/back")).unwrap();
        for rel in [
            "ws/back/new.rs".to_string(),
            "ws/back/a.rs".to_string(),
            "ws/back/new/folder/b.rs".to_string(),
            format!("ws/out{real}/ws/src/new.rs"),
            format!("ws/out{real}/ws/src/a.rs"),
            format!("ws/out{real}/ws/new/folder/b.rs"),
        ] {
            write_refused_in(written(&w.at(&rel), &w.facts), "/dev", &rel);
        }
        // What goes through neither is written as before: a new file in a new folder, and
        // one through a link that stays in the workspace.
        for rel in ["ws/new/folder/b.rs", "ws/src/new.rs", "ws/inner/new.rs"] {
            passes(written(&w.at(rel), &w.facts), rel);
        }
    }

    /// A pin, not a test that failed first on macOS: a write that ends in `/dev` or `/proc`
    /// was refused before the rule above, for leading out of the workspace, and still is.
    /// (On Linux a descriptor's name is a link that leads on to the file, so the two lines
    /// that write through a descriptor held in the workspace ended in the workspace there,
    /// and passed.)
    #[test]
    fn a_write_that_ends_in_dev_or_proc_is_refused_as_it_was() {
        let w = World::new();
        let t = w.dir.path();
        // Descriptors this process is sure to hold, on a file and on a folder a worker may
        // write in, and on a file outside the workspace. Each is this test's own until it
        // ends: a number written here is whatever another test's thread has open by it, or
        // nothing, and that changes between a Write and an Edit.
        let file = fs::File::open(t.join("ws/src/a.rs")).unwrap();
        let folder = fs::File::open(t.join("ws/src")).unwrap();
        let outside = fs::File::open(t.join("outside/x")).unwrap();
        symlink("/dev/fd", t.join("ws/there")).unwrap();
        symlink("/dev/null", t.join("ws/null")).unwrap();
        symlink("/dev", t.join("ws/devs")).unwrap();
        symlink("/", t.join("ws/root")).unwrap();
        for rel in [
            format!("ws/there/{}", file.as_raw_fd()),
            format!("ws/there/{}/new.rs", folder.as_raw_fd()),
            format!("ws/there/{}", outside.as_raw_fd()),
            "ws/there".to_string(),
            "ws/there/new".to_string(),
            "ws/null".to_string(),
            "ws/devs/null".to_string(),
            "ws/devs/new".to_string(),
            "ws/root/dev/null".to_string(),
            "ws/root/proc/self/mem".to_string(),
        ] {
            refused(written(&w.at(&rel), &w.facts), "worker.write.path", &rel);
        }
        for path in [
            "/dev/null".to_string(),
            format!("/dev/fd/{}", file.as_raw_fd()),
            format!("/dev/fd/{}/new.rs", folder.as_raw_fd()),
            "/DEV/null".to_string(),
            "/proc/self/mem".to_string(),
            "/proc/x".to_string(),
        ] {
            refused(written(&path, &w.facts), "worker.write.path", &path);
        }
        drop((file, folder, outside));
    }

    /// The reason for such a write names the folder: the rule answers before the workspace
    /// is asked about.
    #[test]
    fn a_write_that_ends_in_dev_or_proc_is_told_which() {
        let w = World::new();
        let t = w.dir.path();
        symlink("/dev/null", t.join("ws/null")).unwrap();
        symlink("/", t.join("ws/root")).unwrap();
        for (path, folder) in [
            (w.at("ws/null"), "/dev"),
            ("/dev/null".to_string(), "/dev"),
            (w.at("ws/root/proc/self/mem"), "/proc"),
            ("/proc/self/mem".to_string(), "/proc"),
        ] {
            write_refused_in(written(&path, &w.facts), folder, &path);
        }
    }

    /// On Linux `/proc` holds links that lead out of it: to a process's own working folder,
    /// and to each file it holds open. Through one, a path ends in the workspace for the
    /// guard whenever the guard's own folder or file is there.
    #[test]
    fn a_worker_writes_nothing_through_a_link_out_of_proc() {
        if fs::symlink_metadata("/proc/self/cwd").is_err() {
            eprintln!("skipped: this system has no /proc/self/cwd, so no link out of /proc");
            return;
        }
        let w = World::new();
        let t = w.dir.path();
        let file = fs::File::open(t.join("ws/src/a.rs")).unwrap();
        let folder = fs::File::open(t.join("ws/src")).unwrap();
        symlink("/proc/self/cwd", t.join("ws/there")).unwrap();
        symlink("/proc/self/fd", t.join("ws/held")).unwrap();
        for rel in [
            "ws/there/x".to_string(),
            "ws/there/new/folder/b.rs".to_string(),
            format!("ws/held/{}", file.as_raw_fd()),
            format!("ws/held/{}/new.rs", folder.as_raw_fd()),
            format!("ws/held/{}/a.rs", folder.as_raw_fd()),
        ] {
            write_refused_in(written(&w.at(&rel), &w.facts), "/proc", &rel);
        }
        drop((file, folder));
    }

    // ---- A second road to a denied folder (ruling S1-R82) ----

    /// What a scout is told for a Grep with the glob `pattern` below `path` and for a Glob
    /// of that pattern there, which are the same.
    #[track_caller]
    fn searched_for(path: &str, pattern: &str, facts: &Facts) -> Decision {
        let who = worker(Agent::Scout);
        let grep = json!({"pattern": "x", "path": path, "glob": pattern});
        let glob = json!({"pattern": pattern, "path": path});
        let got = decide(&call("Grep", grep), &who, facts);
        assert_eq!(
            decide(&call("Glob", glob), &who, facts),
            got,
            "{path} {pattern}"
        );
        got
    }

    /// A refusal of a search for what is mounted at its root or below it.
    #[track_caller]
    fn refused_for_a_mount(got: Decision, what: &str) {
        match got {
            Decision::Deny(refusal) if refusal.rule == "worker.read.denied" => {
                assert!(
                    refusal
                        .reason
                        .contains("is mounted at its path or below it"),
                    "{what}: the reason is another: {}",
                    refusal.reason
                );
            }
            other => panic!("{what}: want worker.read.denied, got {other:?}"),
        }
    }

    /// Where macOS mounts its data volume. What is on that volume is found from the root as
    /// well, so a folder on it has two roads to it.
    const DATA: &str = "/System/Volumes/Data";

    const NOT_ON_DATA: &str =
        "skipped: the temp folder's file system is not mounted at /System/Volumes/Data";

    /// The temp folder with no link on its path, as text, when the same path below `DATA`
    /// is the same folder: that is, when the temp folder is on the volume mounted there.
    fn on_the_data_volume(w: &World) -> Option<String> {
        let t = fs::canonicalize(w.dir.path()).unwrap();
        let t = t.to_str().unwrap();
        let there = fs::symlink_metadata(format!("{DATA}{t}/run/guard")).ok()?;
        let here = fs::symlink_metadata(format!("{t}/run/guard")).unwrap();
        (id_of(&there) == id_of(&here)).then(|| t.to_string())
    }

    /// The folders above the place a denied folder's file system is mounted are on no chain
    /// of the denied folder, and a plain walk down from one reaches it all the same. A
    /// search from one is refused, whatever its pattern.
    #[test]
    fn a_search_from_above_a_denied_folders_mount_point_is_refused() {
        let w = World::new();
        let Some(t) = on_the_data_volume(&w) else {
            eprintln!("{NOT_ON_DATA}");
            return;
        };
        let down = &t[1..];
        let roads = [
            (DATA, down.to_string()),
            ("/System/Volumes", format!("Data/{down}")),
            ("/System", format!("Volumes/Data/{down}")),
        ];
        for (root, down) in &roads {
            refused_for_a_mount(searched(root, &w.facts), root);
            for pattern in [
                format!("{down}/run/guard/**"),
                format!("{down}/run/guard/stamp"),
                format!("{down}/records/*.jsonl"),
                "**".to_string(),
                "*.rs".to_string(),
            ] {
                let what = format!("{root} {pattern}");
                refused_for_a_mount(searched_for(root, &pattern, &w.facts), &what);
            }
        }
        // By another spelling, and through links a worker could have made with its shell.
        symlink("/System/Volumes", w.dir.path().join("ws/vols")).unwrap();
        symlink(DATA, w.dir.path().join("ws/data")).unwrap();
        for root in [
            "/System/Volumes/Data/".to_string(),
            "/System//Volumes".to_string(),
            "/System/./Volumes/Data".to_string(),
            w.at("ws/vols"),
            w.at("ws/vols/Data"),
            w.at("ws/data"),
        ] {
            refused_for_a_mount(searched(&root, &w.facts), &root);
        }
        // For each kind of denied path alone: a folder, a file, and one that isn't there
        // yet, which the file system of its deepest part that exists holds.
        for entry in &w.facts.deny_read {
            let mut facts = w.facts.clone();
            facts.deny_read = vec![entry.clone()];
            for (root, _) in &roads {
                let what = format!("{root}, with {} denied", entry.display());
                refused_for_a_mount(searched(root, &facts), &what);
            }
        }
    }

    /// macOS has roots below which a name leads to a file by another road than the folders
    /// above it: by volume and inode, or with links not followed. A search that starts at
    /// one, or in one, is refused whatever its pattern, by any spelling of the root and
    /// through a link to it.
    #[test]
    fn a_search_in_a_lookup_root_is_refused() {
        let w = World::new();
        let t = fs::canonicalize(w.dir.path()).unwrap();
        let t = t.to_str().unwrap();
        let (dev, ino) = id_of(&fs::symlink_metadata(w.dir.path().join("run/guard")).unwrap());
        // Each root, a spelling of it in another case, and a pattern that would lead from it
        // to the denied folder.
        let roots = [
            ("/.vol", "/.VOL", format!("{dev}/{ino}/*")),
            (
                "/.nofollow",
                "/.NoFollow",
                format!("{}/run/guard/*", &t[1..]),
            ),
            ("/.resolve", "/.RESOLVE", format!("1{t}/run/guard/*")),
        ];
        for (root, other_case, to_denied) in &roots {
            for path in [root.to_string(), other_case.to_string(), format!("{root}/")] {
                refused_in(searched(&path, &w.facts), root, &path);
                for pattern in [to_denied.as_str(), "**", "*.rs", "x"] {
                    let what = format!("{path} {pattern}");
                    refused_in(searched_for(&path, pattern, &w.facts), root, &what);
                }
            }
        }
        // In one: folders a worker may search by their own paths.
        for rel in ["ws", "ws/src", "outside", "ws/new/folder"] {
            let path = format!("/.nofollow{t}/{rel}");
            refused_in(searched(&path, &w.facts), "/.nofollow", &path);
        }
        // As placed: links a worker could have made with its shell, to a root and through
        // one. A link to a root that isn't there leads nowhere, and is refused for that.
        for (root, _, _) in &roots {
            if !Path::new(root).is_dir() {
                eprintln!("skipped: this system has no {root}, so no link to it");
                continue;
            }
            let link = format!("ws/to{}", &root[2..]);
            symlink(root, w.dir.path().join(&link)).unwrap();
            refused_in(searched(&w.at(&link), &w.facts), root, &link);
        }
        if Path::new("/.nofollow").is_dir() {
            symlink(
                format!("/.nofollow{t}/ws/src"),
                w.dir.path().join("ws/round"),
            )
            .unwrap();
            refused_in(
                searched(&w.at("ws/round"), &w.facts),
                "/.nofollow",
                "ws/round",
            );
        }
    }

    /// A made-up list of mounts, as Linux writes `/proc/self/mountinfo`: the second file
    /// system of the disk is mounted at `/home`, and another disk at a place with a blank in
    /// its name.
    const MOUNTS: &str = r"22 28 0:21 / /proc rw,nosuid,nodev,noexec,relatime shared:13 - proc proc rw
28 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw,errors=remount-ro
31 28 0:26 / /tmp rw,nosuid,nodev shared:5 master:1 propagate_from:2 - tmpfs tmpfs rw,size=1024k
40 28 8:3 / /home rw,relatime shared:20 - ext4 /dev/sda3 rw
44 28 8:21 / /media/my\040disk rw,relatime - ext4 /dev/sdb5 rw
";

    /// The mount points `list` has for the file system of its mount `mount`, as text.
    fn listed(list: &str, mount: u64) -> Result<Vec<String>, String> {
        let mounts = mounts_listed(list.as_bytes(), mount)?;
        Ok(mounts
            .iter()
            .map(|at| at.to_str().unwrap().to_string())
            .collect())
    }

    /// Every place a file system is mounted is read from the system's list: once, a second
    /// time, and with the signs the list writes a blank and its like with.
    #[test]
    fn a_file_systems_mount_points_are_read_from_the_systems_list() {
        let one = |at: &str| Ok(vec![at.to_string()]);
        // Mounted once.
        assert_eq!(listed(MOUNTS, 40), one("/home"));
        assert_eq!(listed(MOUNTS, 28), one("/"));
        assert_eq!(listed(MOUNTS, 31), one("/tmp"));
        // A blank in a mount point is written as a backslash and its number.
        assert_eq!(listed(MOUNTS, 44), one("/media/my disk"));
        // Mounted a second time: a folder of it, somewhere else. Asked by either mount,
        // both are its mount points.
        let second = "57 28 8:3 /u/shared /srv/copy rw,relatime shared:20 - ext4 /dev/sda3 rw\n";
        let twice = format!("{MOUNTS}{second}");
        for mount in [40, 57] {
            let both = vec!["/home".to_string(), "/srv/copy".to_string()];
            assert_eq!(listed(&twice, mount), Ok(both), "mount {mount}");
        }
        assert_eq!(listed(&twice, 28), one("/"));
        // The other signs: a tab, a line break and the backslash itself.
        let signs = r"61 28 8:33 / /a\011b\012c\134d rw - ext4 /dev/sdc1 rw";
        assert_eq!(listed(signs, 61), one("/a\tb\nc\\d"));
        // A name that is no text is a name still.
        let bytes = b"62 28 8:34 / /caf\xe9 rw - ext4 /dev/sdc2 rw\n";
        let name = PathBuf::from(OsString::from_vec(b"/caf\xe9".to_vec()));
        assert_eq!(mounts_listed(bytes, 62), Ok(vec![name]));
    }

    /// A list the guard can't read gives no mount points, and neither does one that lacks
    /// the mount asked for: the caller refuses the search.
    #[test]
    fn a_list_of_mounts_the_guard_cannot_read_gives_none() {
        for line in [
            "nonsense",
            // No `-` after its fields, and one that stands too early.
            "41 28 8:3 / /h rw shared:20",
            "41 28 8:3 / /h - ext4 /dev/sda3 rw",
            // A mount's number and a device that aren't numbers.
            "x 28 8:3 / /h rw - ext4 /dev/sda3 rw",
            "+41 28 8:3 / /h rw - ext4 /dev/sda3 rw",
            "41 28 8-3 / /h rw - ext4 /dev/sda3 rw",
            "41 28 8: / /h rw - ext4 /dev/sda3 rw",
            "41 28 8:3:1 / /h rw - ext4 /dev/sda3 rw",
            // A mount point that is no absolute path, and one that isn't there.
            "41 28 8:3 / h rw - ext4 /dev/sda3 rw",
            "41 28 8:3 /  rw - ext4 /dev/sda3 rw",
            // A backslash with no three octal digits after it, or with more than a byte.
            r"41 28 8:3 / /h\04 rw - ext4 /dev/sda3 rw",
            r"41 28 8:3 / /h\09x rw - ext4 /dev/sda3 rw",
            r"41 28 8:3 / /h\ rw - ext4 /dev/sda3 rw",
            r"41 28 8:3 / /h\777 rw - ext4 /dev/sda3 rw",
        ] {
            // Asked for a mount on a line that reads: a line that doesn't may be a second
            // mount of its file system.
            let list = format!("{MOUNTS}{line}\n");
            assert!(listed(&list, 40).is_err(), "{line:?} is read");
            assert!(listed(line, 41).is_err(), "{line:?} alone is read");
        }
        assert!(listed(MOUNTS, 99).is_err(), "a mount that isn't listed");
        assert!(listed("", 40).is_err(), "an empty list");
    }

    /// With the mount points of a denied folder's file system known, a search's root is a
    /// place with a second road when one of them is the root or lies below it, and not
    /// when they lie beside it or above it.
    #[test]
    fn a_second_mount_below_a_searchs_root_is_a_second_road() {
        let w = World::new();
        let t = fs::canonicalize(w.dir.path()).unwrap();
        for folder in ["mnt/my copy/inner", "mnt/other"] {
            fs::create_dir_all(t.join(folder)).unwrap();
        }
        // A made-up list: the denied folder's file system is mounted over `run`, and a
        // second time in `mnt`, at a name with a blank; another one is beside that.
        let at = t.to_str().unwrap();
        let list = format!(
            "28 1 8:2 / / rw shared:1 - ext4 /dev/sda2 rw\n\
             40 28 8:3 / {at}/run rw shared:20 - ext4 /dev/sda3 rw\n\
             57 28 8:3 / {at}/mnt/my\\040copy rw shared:20 - ext4 /dev/sda3 rw\n\
             61 28 8:4 / {at}/mnt/other rw - ext4 /dev/sda4 rw\n"
        );
        let mounts = mounts_listed(list.as_bytes(), 40).unwrap();
        assert_eq!(mounts, [t.join("run"), t.join("mnt/my copy")]);
        symlink("../mnt", t.join("ws/tomnt")).unwrap();
        let below = |rel: &str| {
            let root = place(&t.join(rel)).unwrap_or_else(|why| panic!("{rel}: {why}"));
            mounted_below(&mounts, &root)
        };
        // The second mount is below the root, or is the root: refused.
        for rel in ["mnt", "mnt/my copy", "ws/tomnt", "ws/tomnt/my copy", "run"] {
            assert_eq!(below(rel), Ok(true), "{rel}");
        }
        assert_eq!(mounted_below(&mounts, &place(&t).unwrap()), Ok(true));
        assert_eq!(
            mounted_below(&mounts, &place(Path::new("/")).unwrap()),
            Ok(true)
        );
        // It is beside the root or above it: passes.
        for rel in [
            "ws",
            "outside",
            "mnt/other",
            "mnt/my copy/inner",
            "mnt/new",
            "run/guard",
        ] {
            assert_eq!(below(rel), Ok(false), "{rel}");
        }
        // A mount point the guard can't place tells it nothing, and neither does one that
        // isn't where the system says: refused.
        let root = place(&t.join("ws")).unwrap();
        for unplaced in [
            t.join("ws/loop/x"),
            PathBuf::from("mnt"),
            t.join("nowhere"),
            t.join("mnt/gone/below"),
        ] {
            let mounts = [t.join("run"), unplaced.clone()];
            assert!(
                mounted_below(&mounts, &root).is_err(),
                "{} is a mount point",
                unplaced.display()
            );
        }
    }

    /// The system says where the file system that holds a file is mounted, and says the
    /// same of every file in it; of a file that isn't there it says nothing.
    #[test]
    fn the_system_says_where_a_files_file_system_is_mounted() {
        let w = World::new();
        let t = fs::canonicalize(w.dir.path()).unwrap();
        let mounts = mount_points(&t.join("run/guard")).unwrap();
        assert!(!mounts.is_empty(), "no mount point");
        for mount in &mounts {
            assert!(mount.is_absolute(), "{} is no path", mount.display());
        }
        for rel in ["run/guard/stamp", "ws", "records/session.jsonl"] {
            assert_eq!(mount_points(&t.join(rel)).as_ref(), Ok(&mounts), "{rel}");
        }
        if on_the_data_volume(&w).is_some() {
            assert_eq!(mounts, [PathBuf::from(DATA)]);
        }
        assert!(mount_points(&t.join("nowhere")).is_err(), "nowhere");
    }

    /// macOS writes a mount point's name into a field of fixed length, with a zero byte at
    /// its end. A field without one holds a name cut short, which is no name.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_mount_points_name_ends_at_its_first_zero_byte() {
        let field = |name: &[u8]| {
            let field = name.iter().map(|&b| b as std::ffi::c_char);
            field.collect::<Vec<_>>()
        };
        let named = |name: &[u8]| mount_name(&field(name));
        assert_eq!(named(b"/\0"), Ok(PathBuf::from("/")));
        assert_eq!(
            named(b"/System/Volumes/Data\0old/bytes\0\0"),
            Ok(PathBuf::from(DATA))
        );
        let name = PathBuf::from(OsString::from_vec(b"/Volumes/caf\xe9 1".to_vec()));
        assert_eq!(named(b"/Volumes/caf\xe9 1\0"), Ok(name));
        for bad in [
            &b"/Volumes/cut-short"[..],
            b"",
            b"\0",
            b"\0/after",
            b"Volumes/x\0",
        ] {
            assert!(named(bad).is_err(), "{bad:?} is a name");
        }
    }

    /// Pins, not tests that failed first: a search with no second road to a denied folder
    /// passes as it did. The workspace, folders beside the denied one, folders of the same
    /// file system that are not above it, and with nothing denied every root there is.
    #[test]
    fn a_search_with_no_second_road_passes_as_it_did() {
        let w = World::new();
        for rel in [
            "ws",
            "ws/src",
            "ws/inner",
            "ws/link",
            "ws/new/folder",
            "outside",
            "run/guardian",
        ] {
            passes(searched(&w.at(rel), &w.facts), rel);
        }
        for pattern in ["src/**/*.rs", "**", "*"] {
            let what = format!("ws {pattern}");
            passes(searched_for(&w.at("ws"), pattern, &w.facts), &what);
        }
        // The same folders by the data volume's road, and folders of the system volume
        // beside the place the data volume is mounted.
        if let Some(t) = on_the_data_volume(&w) {
            for rel in ["ws", "ws/src", "outside"] {
                let path = format!("{DATA}{t}/{rel}");
                passes(searched(&path, &w.facts), &path);
            }
            for path in ["/System/Library", "/System/Volumes/Preboot", "/usr"] {
                passes(searched(path, &w.facts), path);
            }
        } else {
            eprintln!("{NOT_ON_DATA}");
        }
        // With nothing denied there is no folder to have a second road to.
        let mut open = w.facts.clone();
        open.deny_read = Vec::new();
        for path in [
            "/",
            DATA,
            "/System/Volumes",
            "/System",
            "/.vol",
            "/.VOL",
            "/.nofollow",
            "/.resolve",
        ] {
            passes(searched(path, &open), path);
            passes(searched_for(path, "**", &open), path);
        }
    }

    /// A pin, not a test that failed first: a search from above a denied folder by the
    /// folder's own chain was refused before, and is refused still, for the reason it was.
    #[test]
    fn a_search_from_above_a_denied_folder_by_its_own_chain_is_refused_as_it_was() {
        let w = World::new();
        let t = fs::canonicalize(w.dir.path()).unwrap();
        // `run`, the temp folder, and every folder above it up to the root.
        for root in t.join("run").ancestors() {
            let root = root.to_str().unwrap();
            match searched(root, &w.facts) {
                Decision::Deny(refusal) if refusal.rule == "worker.read.denied" => {
                    assert_eq!(
                        refusal.reason,
                        "a path the session's settings deny reading is below its path",
                        "{root}"
                    );
                }
                other => panic!("{root}: want worker.read.denied, got {other:?}"),
            }
        }
    }

    // ---- Another road to a denied folder (ruling S1-R83) ----

    /// A refusal of a search whose root is above a denied path by another road than the
    /// path's own.
    #[track_caller]
    fn refused_for_a_road(got: Decision, what: &str) {
        match got {
            Decision::Deny(refusal) if refusal.rule == "worker.read.denied" => {
                assert!(
                    refusal.reason.contains("is below its path by another road"),
                    "{what}: the reason is another: {}",
                    refusal.reason
                );
            }
            other => panic!("{what}: want worker.read.denied, got {other:?}"),
        }
    }

    /// A folder macOS keeps on its data volume and shows from the root too, two names deep:
    /// `/usr/local` and `/System/Volumes/Data/usr/local` are one folder, and the `usr`
    /// above each is another. So the folders of neither road are on the other's chain.
    const SHARED: &str = "/usr/local";

    /// A name for a folder that `SHARED` doesn't hold.
    const MADE_UP: &str = "leadhand-test-no-such-folder";

    /// Why the tests of `SHARED`'s two roads can't run on this system, where they can't.
    /// They make nothing and read nothing: the guard looks at `/usr`, at `SHARED` and at
    /// the same two below `DATA`, and at no more.
    fn no_shared_folder() -> Option<String> {
        let id = |path: &str| fs::symlink_metadata(path).ok().map(|found| id_of(&found));
        let Some(shared) = id(SHARED) else {
            return Some(format!("skipped: this system has no {SHARED}"));
        };
        if id(&format!("{DATA}{SHARED}")) != Some(shared) {
            return Some(format!(
                "skipped: {SHARED} is not the same folder as {DATA}{SHARED}"
            ));
        }
        if id(&format!("{DATA}/usr")) == id("/usr") {
            return Some(format!(
                "skipped: /usr is the same folder as {DATA}/usr, so {SHARED} has one chain"
            ));
        }
        None
    }

    /// The facts of a session whose settings deny reading `paths`, with nothing made.
    fn denying(paths: &[&str]) -> Facts {
        let mut facts = facts();
        facts.deny_read = paths.iter().map(PathBuf::from).collect();
        facts
    }

    /// A denied folder that is shared two names deep: a search from the folder above it on
    /// its other road reaches it, and is refused, whichever road the settings spell.
    #[test]
    fn a_search_from_above_a_denied_folder_by_its_other_road_is_refused() {
        if let Some(why) = no_shared_folder() {
            eprintln!("{why}");
            return;
        }
        let by_data = format!("{DATA}{SHARED}");
        let data_usr = format!("{DATA}/usr");
        for (denied, root) in [(SHARED, data_usr.as_str()), (by_data.as_str(), "/usr")] {
            let facts = denying(&[denied]);
            let what = format!("{root}, with {denied} denied");
            refused_for_a_road(searched(root, &facts), &what);
            for pattern in ["local/**", "local/*/guard", "**", "*.rs"] {
                let what = format!("{what}: {pattern}");
                refused_for_a_road(searched_for(root, pattern, &facts), &what);
            }
            let spelled = format!("{root}/");
            refused_for_a_road(searched(&spelled, &facts), &spelled);
        }
    }

    /// A denied folder that isn't there yet, below one shared two names deep: its other
    /// road is the shared folder's, with the missing names below it.
    #[test]
    fn a_search_from_above_a_denied_folder_still_to_be_made_by_its_other_road_is_refused() {
        if let Some(why) = no_shared_folder() {
            eprintln!("{why}");
            return;
        }
        if fs::symlink_metadata(format!("{SHARED}/{MADE_UP}")).is_ok() {
            eprintln!("skipped: {SHARED}/{MADE_UP} is there");
            return;
        }
        let data_usr = format!("{DATA}/usr");
        for down in [MADE_UP.to_string(), format!("{MADE_UP}/guard")] {
            let by_root = format!("{SHARED}/{down}");
            let by_data = format!("{DATA}{SHARED}/{down}");
            for (denied, root) in [
                (by_root.as_str(), data_usr.as_str()),
                (by_data.as_str(), "/usr"),
            ] {
                let facts = denying(&[denied]);
                let what = format!("{root}, with {denied} denied");
                refused_for_a_road(searched(root, &facts), &what);
                for pattern in [
                    format!("local/{down}/**"),
                    "**".to_string(),
                    "*.rs".to_string(),
                ] {
                    let what = format!("{what}: {pattern}");
                    refused_for_a_road(searched_for(root, &pattern, &facts), &what);
                }
            }
        }
    }

    /// Pins, not tests that failed first: with a folder shared two names deep denied, by
    /// either spelling, there or still to be made, a search beside it passes as it did, on
    /// the system volume and on the data volume.
    #[test]
    fn a_search_beside_a_denied_folder_with_two_roads_passes_as_it_did() {
        if let Some(why) = no_shared_folder() {
            eprintln!("{why}");
            return;
        }
        let by_data = format!("{DATA}{SHARED}");
        let later = format!("{SHARED}/{MADE_UP}/guard");
        let later_by_data = format!("{DATA}{later}");
        let beside = [
            "/usr/share",
            "/usr/bin",
            "/usr/lib",
            "/System/Library",
            "/Library",
            "/System/Volumes/Data/usr/share",
            "/System/Volumes/Data/usr/libexec",
            "/System/Volumes/Data/Library",
        ];
        for denied in [
            SHARED,
            by_data.as_str(),
            later.as_str(),
            later_by_data.as_str(),
        ] {
            let facts = denying(&[denied]);
            for root in beside {
                let what = format!("{root}, with {denied} denied");
                passes(searched(root, &facts), &what);
                passes(searched_for(root, "**", &facts), &what);
            }
        }
        // Beside a folder still to be made, in the shared folder itself.
        for denied in [later.as_str(), later_by_data.as_str()] {
            let facts = denying(&[denied]);
            for root in ["/usr/local/bin", "/System/Volumes/Data/usr/local/bin"] {
                let what = format!("{root}, with {denied} denied");
                passes(searched(root, &facts), &what);
            }
        }
    }

    /// A pin, not a test that failed first: a Read is no search. Of the folder above a
    /// denied one, by the denied folder's other road and by its own, it passes as it did.
    #[test]
    fn a_read_from_above_a_denied_folder_by_either_road_passes_as_it_did() {
        if let Some(why) = no_shared_folder() {
            eprintln!("{why}");
            return;
        }
        let by_data = format!("{DATA}{SHARED}");
        let data_usr = format!("{DATA}/usr");
        for (denied, other, own) in [
            (SHARED, data_usr.as_str(), "/usr"),
            (by_data.as_str(), "/usr", data_usr.as_str()),
        ] {
            let facts = denying(&[denied]);
            for path in [other, own] {
                let what = format!("a Read of {path}, with {denied} denied");
                passes(read(path, &facts), &what);
            }
        }
    }

    /// macOS shows a volume's folders below the place it is mounted and, for the data
    /// volume, from the root too. So a folder's other road is its path below the mount
    /// point or, for a path spelled through the mount point, the path without it.
    #[test]
    fn a_folders_other_roads_on_macos_are_its_path_with_and_without_the_mount_point() {
        let by = |mount: &str, file: &str| roads_by(Path::new(mount), Path::new(file));
        let are = |roads: &[&str]| roads.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            by(DATA, "/usr/local"),
            are(&["/System/Volumes/Data/usr/local"])
        );
        assert_eq!(
            by(DATA, "/System/Volumes/Data/usr/local"),
            are(&[
                "/System/Volumes/Data/System/Volumes/Data/usr/local",
                "/usr/local"
            ])
        );
        // The mount point itself.
        assert_eq!(
            by(DATA, DATA),
            are(&["/System/Volumes/Data/System/Volumes/Data", "/"])
        );
        // A mount point is taken off by whole names, and may hold a blank.
        assert_eq!(
            by("/Volumes/disk", "/Volumes/disk2/x"),
            are(&["/Volumes/disk/Volumes/disk2/x"])
        );
        assert_eq!(
            by("/Volumes/my disk", "/Volumes/my disk/a b"),
            are(&["/Volumes/my disk/Volumes/my disk/a b", "/a b"])
        );
        // A folder of the volume mounted at the root has its own path and no other.
        assert_eq!(by("/", "/usr/local"), are(&[]));
        assert_eq!(by("/", "/"), are(&[]));
    }

    /// A made-up list of mounts in which folders of one file system are bound in other
    /// places. The file system mounted whole at `/home` shows its folder `/u/shared` at
    /// `/srv/copy` too, a folder with a blank in its name at `/srv/files`, two folders
    /// beside the first, one of them with a name that starts like its own, and its `/u`
    /// at `/srv/u`. The last line is a mount whose root is no path.
    const BINDS: &str = r"28 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw
40 28 8:3 / /home rw,relatime shared:20 - ext4 /dev/sda3 rw
44 28 8:21 / /media/my\040disk rw,relatime - ext4 /dev/sdb5 rw
57 28 8:3 /u/shared /srv/copy rw,relatime shared:20 - ext4 /dev/sda3 rw
58 28 8:3 /u/my\040files /srv/files rw,relatime - ext4 /dev/sda3 rw
59 28 8:3 /u/other /srv/other rw,relatime - ext4 /dev/sda3 rw
60 28 8:3 /u/share /srv/near rw,relatime - ext4 /dev/sda3 rw
61 28 8:3 /u /srv/u rw,relatime - ext4 /dev/sda3 rw
62 28 0:4 net:[4026531840] /run/netns/one rw shared:30 - nsfs nsfs rw
";

    /// The other roads `list` has to `file`, which its mount `mount` holds.
    fn roads(list: &str, mount: u64, file: &str) -> Result<Vec<PathBuf>, String> {
        roads_listed(list.as_bytes(), mount, Path::new(file))
    }

    /// Linux lists, with each mount, the folder of its file system that the mount shows.
    /// A folder shows below every mount of its file system whose root is the folder or is
    /// above it, and each such place is a road to it.
    #[test]
    fn a_folders_other_roads_are_worked_out_from_each_mounts_root() {
        let are = |roads: &[&str]| Ok(roads.iter().map(PathBuf::from).collect::<Vec<_>>());
        // A folder bound elsewhere shows below the whole mount too, and below a bind of the
        // folder above it; asked by any of the three roads, the other two are given.
        assert_eq!(
            roads(BINDS, 57, "/srv/copy/guard"),
            are(&["/home/u/shared/guard", "/srv/u/shared/guard"])
        );
        assert_eq!(
            roads(BINDS, 40, "/home/u/shared/guard"),
            are(&["/srv/copy/guard", "/srv/u/shared/guard"])
        );
        assert_eq!(
            roads(BINDS, 61, "/srv/u/shared/guard"),
            are(&["/home/u/shared/guard", "/srv/copy/guard"])
        );
        // The folder a mount shows, itself.
        assert_eq!(
            roads(BINDS, 57, "/srv/copy"),
            are(&["/home/u/shared", "/srv/u/shared"])
        );
        // A root with a blank in its name, written as a backslash and its number.
        assert_eq!(
            roads(BINDS, 40, "/home/u/my files/notes"),
            are(&["/srv/files/notes", "/srv/u/my files/notes"])
        );
        assert_eq!(
            roads(BINDS, 58, "/srv/files/notes"),
            are(&["/home/u/my files/notes", "/srv/u/my files/notes"])
        );
        // A mount whose root is not above the folder is no road to it: the mounts of the
        // folders beside it, and of one whose name only starts like the folder's.
        assert_eq!(
            roads(BINDS, 59, "/srv/other/x"),
            are(&["/home/u/other/x", "/srv/u/other/x"])
        );
        assert_eq!(
            roads(BINDS, 60, "/srv/near/x"),
            are(&["/home/u/share/x", "/srv/u/share/x"])
        );
        assert_eq!(roads(BINDS, 40, "/home/v/guard"), are(&[]));
        // A file system mounted once has one road to each folder, and so has a mount whose
        // root is no path.
        assert_eq!(roads(BINDS, 44, "/media/my disk/x"), are(&[]));
        assert_eq!(roads(BINDS, 28, "/etc/x"), are(&[]));
        assert_eq!(roads(BINDS, 62, "/run/netns/one"), are(&[]));
    }

    /// Where the roads can't be worked out the guard is given none, and an error: the
    /// caller refuses the search.
    #[test]
    fn roads_the_guard_cannot_work_out_are_an_error() {
        // The mount isn't in the list.
        assert!(roads(BINDS, 99, "/srv/copy/guard").is_err(), "mount 99");
        assert!(roads("", 57, "/srv/copy/guard").is_err(), "an empty list");
        // The mount said to hold the file isn't mounted above it.
        for file in ["/srv/elsewhere/guard", "/srv/copying/guard", "/srv"] {
            assert!(roads(BINDS, 57, file).is_err(), "{file} is below /srv/copy");
        }
        // A line that doesn't read, another file system's too, and a root that is no name
        // or is written with a sign the list doesn't have.
        for line in [
            "nonsense",
            "63 28 8:9 / h rw - ext4 /dev/sdd1 rw",
            "63 28 8:3  /srv/x rw - ext4 /dev/sda3 rw",
            r"63 28 8:3 /u\04 /srv/x rw - ext4 /dev/sda3 rw",
            r"63 28 8:3 /u\777 /srv/x rw - ext4 /dev/sda3 rw",
        ] {
            let list = format!("{BINDS}{line}\n");
            let got = roads(&list, 57, "/srv/copy/guard");
            assert!(got.is_err(), "{line:?} is read");
        }
        // Such a root makes the list one the guard can't read for mount points either.
        for line in [
            "63 28 8:3  /srv/x rw - ext4 /dev/sda3 rw",
            r"63 28 8:3 /u\04 /srv/x rw - ext4 /dev/sda3 rw",
        ] {
            let list = format!("{BINDS}{line}\n");
            assert!(listed(&list, 40).is_err(), "{line:?} is read");
        }
    }

    /// With the other roads to a denied folder known, a search's root has a second road to
    /// it when the root is on the chain of a road that leads to the same folder.
    #[test]
    fn a_root_on_the_chain_of_another_road_to_a_denied_folder_has_a_second_road() {
        let w = World::new();
        let t = fs::canonicalize(w.dir.path()).unwrap();
        for folder in [
            "srv/copy/guard",
            "whole/u/shared/guard/deep",
            "whole/u/other",
            "whole/v",
        ] {
            fs::create_dir_all(t.join(folder)).unwrap();
        }
        // A file system is mounted whole at `whole`, say, and its folder `/u/shared` is
        // bound at `srv/copy`: the denied folder `srv/copy/guard` has this other road.
        let roads = [t.join("whole/u/shared/guard")];
        // No folder is bound in the temp folder, so the two `guard` folders are two. The
        // denied place is given the identity of the one below `whole`, as a bound folder
        // has it: one folder at the end of both roads.
        let bound = |missing: &[&str]| {
            let mut denied = place(&t.join("srv/copy/guard")).unwrap();
            let other = fs::symlink_metadata(t.join("whole/u/shared/guard")).unwrap();
            denied.chain.last_mut().unwrap().1 = id_of(&other);
            denied.missing = missing.iter().map(OsString::from).collect();
            denied
        };
        let root = |rel: &str| place(&t.join(rel)).unwrap_or_else(|why| panic!("{rel}: {why}"));
        let denied = bound(&[]);
        // The root is inside the whole mount, on the other road's chain: refused.
        for rel in ["whole", "whole/u", "whole/u/shared", "whole/u/shared/guard"] {
            let got = on_another_road(&roads, &denied, &root(rel));
            assert_eq!(got, Ok(true), "{rel}");
        }
        let above = place(&t).unwrap();
        assert_eq!(on_another_road(&roads, &denied, &above), Ok(true));
        // The root is beside every road, or below the folder: passes.
        for rel in [
            "ws",
            "outside",
            "whole/v",
            "whole/u/other",
            "whole/new",
            "whole/u/shared/guard/deep",
        ] {
            let got = on_another_road(&roads, &denied, &root(rel));
            assert_eq!(got, Ok(false), "{rel}");
        }
        // A road that isn't there, though its deepest part that is be the denied folder,
        // and one that leads to another folder, is no road.
        for road in [
            "whole/u/shared/gone",
            "whole/gone/shared/guard",
            "whole/u/shared/guard/absent",
            "whole/u/other",
            "whole/u/shared",
        ] {
            let roads = [t.join(road)];
            let got = on_another_road(&roads, &denied, &root("whole/u"));
            assert_eq!(got, Ok(false), "{road}");
        }
        // A denied folder still to be made: its road is that of its deepest part that is
        // there, with the missing names below it.
        let later = bound(&["new", "deeper"]);
        for rel in [
            "whole",
            "whole/u/shared/guard",
            "whole/u/shared/guard/new",
            "whole/u/shared/guard/new/deeper",
        ] {
            let got = on_another_road(&roads, &later, &root(rel));
            assert_eq!(got, Ok(true), "{rel}");
        }
        for rel in [
            "whole/v",
            "whole/u/shared/guard/deep",
            "whole/u/shared/guard/newer",
            "whole/u/shared/guard/new/deeper/still",
        ] {
            let got = on_another_road(&roads, &later, &root(rel));
            assert_eq!(got, Ok(false), "{rel}");
        }
        // A road the guard can't place tells it nothing: refused.
        for unplaced in [t.join("ws/loop/x"), PathBuf::from("whole/u/shared/guard")] {
            let roads = [t.join("whole/u/shared/guard"), unplaced.clone()];
            let got = on_another_road(&roads, &denied, &root("ws"));
            assert!(got.is_err(), "{} is a road", unplaced.display());
        }
        // That road is the one a list of mounts gives for the two mounts said above.
        let at = t.to_str().unwrap();
        let list = format!(
            "28 1 8:2 / / rw shared:1 - ext4 /dev/sda2 rw\n\
             40 28 8:3 / {at}/whole rw shared:20 - ext4 /dev/sda3 rw\n\
             57 28 8:3 /u/shared {at}/srv/copy rw shared:20 - ext4 /dev/sda3 rw\n"
        );
        let from_list = roads_listed(list.as_bytes(), 57, &t.join("srv/copy/guard"));
        assert_eq!(from_list, Ok(roads.to_vec()));
    }

    /// The system says what other roads lead to a file, and of a file that isn't there it
    /// says nothing. On macOS the temp folder's volume shows it below its mount point too.
    #[test]
    fn the_system_says_what_other_roads_lead_to_a_file() {
        let w = World::new();
        let t = fs::canonicalize(w.dir.path()).unwrap();
        let file = t.join("run/guard");
        let roads = other_roads(&file).unwrap();
        for road in &roads {
            assert!(road.is_absolute(), "{} is no path", road.display());
            assert_ne!(road, &file, "its own path is no other road");
        }
        if let Some(t) = on_the_data_volume(&w) {
            assert_eq!(roads, [PathBuf::from(format!("{DATA}{t}/run/guard"))]);
            let denied = place(&file).unwrap();
            let from = |root: &str| {
                let root = place(Path::new(root)).unwrap_or_else(|why| panic!("{root}: {why}"));
                on_another_road(&roads, &denied, &root)
            };
            for root in [DATA, "/System/Volumes", "/System"] {
                assert_eq!(from(root), Ok(true), "{root}");
            }
            for root in ["/usr", "/System/Library", w.at("ws").as_str()] {
                assert_eq!(from(root), Ok(false), "{root}");
            }
        } else {
            eprintln!("{NOT_ON_DATA}");
        }
        assert!(other_roads(&t.join("nowhere")).is_err(), "nowhere");
    }

    // ---- A denied path spelled in other letters (ruling S1-R84, the second finding) ----

    /// The folder on a path's chain that is a mount point is told by its identity, however
    /// the path spells it, and the names below it are the path's road from the root.
    #[test]
    fn the_names_below_a_folder_are_found_on_a_chain_by_identity() {
        let chain: Vec<(PathBuf, Id)> = [
            ("/", (1, 2)),
            ("/system", (1, 10)),
            ("/system/volumes", (1, 11)),
            ("/system/volumes/data", (1, 12)),
            ("/system/volumes/data/usr", (1, 20)),
            ("/system/volumes/data/usr/local", (1, 21)),
        ]
        .into_iter()
        .map(|(at, id)| (PathBuf::from(at), id))
        .collect();
        let below = |folder: Id| names_below(&chain, folder).map(Path::to_path_buf);
        assert_eq!(below((1, 12)), Some(PathBuf::from("usr/local")));
        assert_eq!(below((1, 20)), Some(PathBuf::from("local")));
        // The root has the whole path below it, and the path itself has no name.
        assert_eq!(
            below((1, 2)),
            Some(PathBuf::from("system/volumes/data/usr/local"))
        );
        assert_eq!(below((1, 21)), Some(PathBuf::new()));
        // A folder that is not on the chain: another inode, and the inode of another device.
        assert_eq!(below((1, 99)), None);
        assert_eq!(below((2, 12)), None);
        assert_eq!(names_below(&[], (1, 2)), None);
    }

    /// The data volume takes a name in any letter case, so the settings may spell its mount
    /// point otherwise than the system does. The denied folder's road from the root is
    /// found all the same, and a search from above it by that road is refused.
    #[test]
    fn a_denied_folder_spelled_through_the_data_volume_in_other_letters_has_its_road_from_the_root()
    {
        if let Some(why) = no_shared_folder() {
            eprintln!("{why}");
            return;
        }
        let id = |path: &str| fs::symlink_metadata(path).ok().map(|found| id_of(&found));
        for data in [
            "/system/volumes/data",
            "/System/Volumes/DATA",
            "/SYSTEM/VOLUMES/Data",
        ] {
            for shared in ["/usr/local", "/USR/Local"] {
                if id(&format!("{data}{shared}")) != id(SHARED) {
                    eprintln!(
                        "skipped: {data}{shared} is not {SHARED}; the volume regards a name's case"
                    );
                    continue;
                }
                for denied in [
                    format!("{data}{shared}"),
                    format!("{data}{shared}/{MADE_UP}/guard"),
                ] {
                    let facts = denying(&[denied.as_str()]);
                    let what = format!("/usr, with {denied} denied");
                    refused_for_a_road(searched("/usr", &facts), &what);
                    refused_for_a_road(searched_for("/usr", "local/**", &facts), &what);
                }
            }
        }
    }

    /// A pin, not a test that failed first: with the shared folder denied by a spelling in
    /// other letters, a search beside it passes as it did, and so does a Read of the folder
    /// above it.
    #[test]
    fn a_search_beside_a_denied_folder_spelled_in_other_letters_passes_as_it_did() {
        if let Some(why) = no_shared_folder() {
            eprintln!("{why}");
            return;
        }
        let id = |path: &str| fs::symlink_metadata(path).ok().map(|found| id_of(&found));
        let denied = "/system/volumes/data/usr/local";
        if id(denied) != id(SHARED) {
            eprintln!("skipped: {denied} is not {SHARED}; the volume regards a name's case");
            return;
        }
        let facts = denying(&[denied]);
        for root in [
            "/usr/share",
            "/usr/bin",
            "/usr/lib",
            "/System/Library",
            "/Library",
        ] {
            let what = format!("{root}, with {denied} denied");
            passes(searched(root, &facts), &what);
            passes(searched_for(root, "**", &facts), &what);
        }
        let what = format!("a Read of /usr, with {denied} denied");
        passes(read("/usr", &facts), &what);
    }

    // ---- Another road to a mount point (ruling S1-R86) ----

    /// A file system is mounted in a folder, and that folder is held by a file system
    /// mounted in a folder too. The way up goes through each of those places and ends
    /// below the root.
    #[test]
    fn the_mount_points_above_a_mount_point_are_found_up_to_the_root() {
        // Made up: a volume is mounted in a folder of a disk, which is mounted in
        // `/Volumes`, a folder of the data volume, which is mounted in a folder of the
        // volume at the root.
        let held_at = |folder: &Path| -> Result<Vec<PathBuf>, String> {
            let at = match folder.to_str().unwrap() {
                "/Volumes/disk/mnt" => "/Volumes/disk",
                "/Volumes" => DATA,
                "/System/Volumes" | "/srv" => "/",
                "/Volumes/gone" => return Err("made up: the system doesn't say".to_string()),
                other => panic!("asked where the file system of {other} is mounted"),
            };
            Ok(vec![PathBuf::from(at)])
        };
        let above = |mounts: &[&str]| {
            let mounts: Vec<PathBuf> = mounts.iter().map(PathBuf::from).collect();
            mount_points_above(&mounts, held_at)
        };
        let are = |mounts: &[&str]| Ok(mounts.iter().map(PathBuf::from).collect::<Vec<_>>());
        assert_eq!(
            above(&["/Volumes/disk/mnt/inner"]),
            are(&["/Volumes/disk/mnt/inner", "/Volumes/disk", DATA])
        );
        assert_eq!(above(&["/Volumes/disk"]), are(&["/Volumes/disk", DATA]));
        assert_eq!(above(&[DATA]), are(&[DATA]));
        // Each of several, with what is above it.
        assert_eq!(
            above(&["/srv/copy", "/Volumes/disk"]),
            are(&["/srv/copy", "/Volumes/disk", DATA])
        );
        // Where the system doesn't say what holds a folder, nothing is found.
        assert!(above(&["/Volumes/gone/x"]).is_err(), "/Volumes/gone/x");
        assert!(
            above(&["/Volumes/disk", "/Volumes/gone/x"]).is_err(),
            "/Volumes/gone/x after another"
        );
        // The root stands in no folder: nothing is above it, and it is left out.
        assert_eq!(above(&["/"]), are(&[]));
        assert_eq!(above(&[]), are(&[]));
    }

    /// The way up from a mount point ends at the root. One that doesn't end, or goes
    /// through more mount points than `NESTED`, is an error, and the caller refuses the
    /// search.
    #[test]
    fn a_way_up_through_mount_points_that_does_not_end_is_an_error() {
        let start = [PathBuf::from("/a/x")];
        // Made up: two file systems, each mounted in a folder of the other.
        let ring = |folder: &Path| -> Result<Vec<PathBuf>, String> {
            let at = if folder == Path::new("/a") {
                "/b/y"
            } else {
                "/a/x"
            };
            Ok(vec![PathBuf::from(at)])
        };
        assert!(mount_points_above(&start, ring).is_err(), "a ring");
        // One mounted in a folder of its own.
        let own = |_: &Path| -> Result<Vec<PathBuf>, String> { Ok(vec![PathBuf::from("/a/x")]) };
        assert!(mount_points_above(&start, own).is_err(), "its own folder");
        // A straight way up, each folder the mount point of the file system that holds it:
        // `NESTED` mount points are gone through, and one more is not.
        let deep = |depth: usize| {
            let at = PathBuf::from(format!("/{}", vec!["m"; depth].join("/")));
            mount_points_above(&[at], |folder| Ok(vec![folder.to_path_buf()]))
        };
        assert_eq!(deep(NESTED).map(|found| found.len()), Ok(NESTED));
        assert!(deep(NESTED + 1).is_err(), "one more than the most");
    }

    const NO_VOLUME: &str = "skipped: no volume is mounted in /Volumes that is found below \
                             /System/Volumes/Data/Volumes too";

    /// The mount point of a volume macOS has mounted in `/Volumes`, where that folder is
    /// found below the data volume too, by identity, and holds nothing by the made-up name.
    /// The names in `/Volumes` are listed to find one, and each is asked for the made-up
    /// name; no folder of a volume is read.
    fn a_volume_in_volumes() -> Option<String> {
        let id = |path: &str| fs::symlink_metadata(path).ok().map(|found| id_of(&found));
        let (around, _) = id("/Volumes")?;
        let mut names: Vec<String> = fs::read_dir("/Volumes")
            .ok()?
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .collect();
        names.sort();
        let mut volumes = names.into_iter().map(|name| format!("/Volumes/{name}"));
        volumes.find(|at| {
            let here = id(at);
            let nothing = fs::symlink_metadata(format!("{at}/{MADE_UP}"));
            // On another device than the folder it stands in: a mount point.
            here.is_some_and(|(device, _)| device != around)
                && id(&format!("{DATA}{at}")) == here
                && nothing.is_err_and(|e| e.kind() == ErrorKind::NotFound)
        })
    }

    /// With the mount points of a denied path's file system known, a search's root has a
    /// second road to one when the folder the mount point stands in has another road, and
    /// the root is on the chain of that road with the mount point's name below it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_root_on_another_road_to_a_mount_point_has_a_second_road() {
        let w = World::new();
        let Some(t) = on_the_data_volume(&w) else {
            eprintln!("{NOT_ON_DATA}");
            return;
        };
        let root =
            |path: &str| place(Path::new(path)).unwrap_or_else(|why| panic!("{path}: {why}"));
        // Say a file system is mounted over `run`. The temp folder is on the data volume, so
        // it is found below that volume's mount point too, and `run` in it.
        let mounts = [PathBuf::from(format!("{t}/run"))];
        let from = |path: &str| above_a_mount_point_by_another_road(&mounts, &root(path));
        let by_data = format!("{DATA}{t}");
        for path in [DATA, "/System/Volumes", "/System", by_data.as_str()] {
            assert_eq!(from(path), Ok(true), "{path}");
        }
        // The root is beside that road, or below the mount point by it: no second road.
        let below = format!("{by_data}/run/guard");
        let beside = format!("{by_data}/ws");
        for path in [
            "/usr",
            "/System/Library",
            "/System/Volumes/Preboot",
            "/System/Volumes/Data/usr",
            w.at("ws").as_str(),
            w.at("outside").as_str(),
            w.at("run/guard").as_str(),
            below.as_str(),
            beside.as_str(),
        ] {
            assert_eq!(from(path), Ok(false), "{path}");
        }
        // A mount point that isn't where the system says, and one the guard can't place,
        // tell it nothing: refused.
        let ws = root(&w.at("ws"));
        for unplaced in [
            format!("{t}/nowhere"),
            format!("{t}/run/gone/below"),
            format!("{t}/ws/loop/x"),
            "run".to_string(),
        ] {
            let mounts = [PathBuf::from(format!("{t}/run")), PathBuf::from(&unplaced)];
            let got = above_a_mount_point_by_another_road(&mounts, &ws);
            assert!(got.is_err(), "{unplaced} is a mount point");
        }
        // The data volume's own mount point stands in a folder of the volume at the root,
        // which has one road. The root stands in no folder. And with no mount point there
        // is no road.
        for path in ["/System", "/System/Volumes", "/usr"] {
            for mounts in [&[DATA][..], &["/"], &[]] {
                let mounts: Vec<PathBuf> = mounts.iter().map(PathBuf::from).collect();
                let got = above_a_mount_point_by_another_road(&mounts, &root(path));
                assert_eq!(got, Ok(false), "{path}, with {mounts:?} the mount points");
            }
        }
        // A volume macOS has mounted in `/Volumes`, a folder of the data volume.
        let Some(volume) = a_volume_in_volumes() else {
            eprintln!("{NO_VOLUME}");
            return;
        };
        let mounts = [PathBuf::from(&volume)];
        let from = |path: &str| above_a_mount_point_by_another_road(&mounts, &root(path));
        for path in [DATA, "/System/Volumes", "/System"] {
            assert_eq!(
                from(path),
                Ok(true),
                "{path}, with {volume} the mount point"
            );
        }
        for path in [
            "/usr",
            "/Library",
            "/System/Library",
            "/System/Volumes/Preboot",
        ] {
            assert_eq!(
                from(path),
                Ok(false),
                "{path}, with {volume} the mount point"
            );
        }
    }

    /// A refusal of a search whose root is above the place a denied path's file system is
    /// mounted, by another road than that place's own.
    #[track_caller]
    fn refused_above_a_mount(got: Decision, what: &str) {
        match got {
            Decision::Deny(refusal) if refusal.rule == "worker.read.denied" => {
                assert!(
                    refusal
                        .reason
                        .contains("is mounted below its path by another road"),
                    "{what}: the reason is another: {}",
                    refusal.reason
                );
            }
            other => panic!("{what}: want worker.read.denied, got {other:?}"),
        }
    }

    /// `/Volumes` is a folder of the data volume, so a volume mounted in it is found below
    /// the data volume's mount point too. A search from that mount point, or from above it,
    /// reaches a denied path on such a volume by a road that is on no chain of the path,
    /// nor of the place its volume is mounted.
    #[test]
    fn a_search_from_above_a_denied_folder_on_a_volume_in_volumes_is_refused() {
        let Some(volume) = a_volume_in_volumes() else {
            eprintln!("{NO_VOLUME}");
            return;
        };
        for down in [MADE_UP.to_string(), format!("{MADE_UP}/guard")] {
            let denied = format!("{volume}/{down}");
            let facts = denying(&[denied.as_str()]);
            for root in [DATA, "/System/Volumes", "/System"] {
                let what = format!("{root}, with {denied} denied");
                refused_above_a_mount(searched(root, &facts), &what);
                refused_above_a_mount(searched_for(root, "**", &facts), &what);
            }
        }
    }

    /// Pins, not tests that failed first: with a path on a volume in `/Volumes` denied, a
    /// search beside every road to that volume passes as it did, on the system volume and
    /// on the data volume, and so does a Read of a folder above the volume by its other
    /// road: a Read is no search.
    #[test]
    fn a_search_beside_the_roads_to_a_volume_in_volumes_passes_as_it_did() {
        let Some(volume) = a_volume_in_volumes() else {
            eprintln!("{NO_VOLUME}");
            return;
        };
        for down in [MADE_UP.to_string(), format!("{MADE_UP}/guard")] {
            let denied = format!("{volume}/{down}");
            let facts = denying(&[denied.as_str()]);
            for root in [
                "/usr",
                "/usr/share",
                "/Library",
                "/System/Library",
                "/System/Library/Frameworks",
                "/System/Applications",
                "/System/Volumes/Preboot",
                "/System/Volumes/Data/usr/share",
                "/System/Volumes/Data/Library",
            ] {
                let what = format!("{root}, with {denied} denied");
                passes(searched(root, &facts), &what);
                passes(searched_for(root, "**", &facts), &what);
            }
            for path in [DATA, "/System/Volumes", "/System"] {
                let what = format!("a Read of {path}, with {denied} denied");
                passes(read(path, &facts), &what);
            }
        }
    }

    /// Pins, not tests that failed first: a folder of `/System` beside the place the data
    /// volume is mounted is searched as it was, with something denied in the temp folder,
    /// on the system volume or on a volume in `/Volumes`.
    #[test]
    fn a_search_of_a_folder_of_system_beside_its_volumes_passes_as_it_did() {
        if !Path::new("/System/Library").is_dir() {
            eprintln!("skipped: this system has no /System/Library");
            return;
        }
        let w = World::new();
        let on_system = format!("/usr/bin/{MADE_UP}");
        let mut denials = vec![w.facts.clone(), denying(&[on_system.as_str()])];
        match a_volume_in_volumes() {
            Some(volume) => denials.push(denying(&[format!("{volume}/{MADE_UP}").as_str()])),
            None => eprintln!("{NO_VOLUME}"),
        }
        for facts in &denials {
            for root in [
                "/System/Library",
                "/system/library",
                "/System/Library/Frameworks",
                "/System/Applications",
                "/System/leadhand-test-no-such-folder",
            ] {
                let what = format!("{root}, with {:?} denied", facts.deny_read);
                passes(searched(root, facts), &what);
            }
        }
    }

    // ---- A mount point above a denied path's own (ruling S1-R87) ----

    /// A file system is mounted in a folder that another file system holds. That one shows
    /// whole below the place it is mounted, so a walk down from there, or from above it,
    /// comes to the first, whatever name the folder has on the way. A search's root is a
    /// place with a second road when a mount point on the way up is the root or lies below
    /// it, and not when every one lies beside it or above it.
    #[test]
    fn a_mount_point_on_the_way_up_below_a_searchs_root_is_a_second_road() {
        let w = World::new();
        let t = fs::canonicalize(w.dir.path()).unwrap();
        for folder in ["alias/vol", "alias/beside", "mnt/disk/else", "mnt/other"] {
            fs::create_dir_all(t.join(folder)).unwrap();
        }
        symlink("../mnt", t.join("ws/tomnt")).unwrap();
        // Made up: a denied path's file system is mounted at `alias/vol`. The folder `alias`
        // is held by a disk mounted at `mnt/disk`, which shows it under a name of its own:
        // no road to `alias/vol` can be spelled from the path of `alias`. The disk's mount
        // point stands in a folder of the file system at the root.
        let held_at = |folder: &Path| -> Result<Vec<PathBuf>, String> {
            if folder == t.join("alias") {
                Ok(vec![t.join("mnt/disk")])
            } else if folder == t.join("mnt") {
                Ok(vec![PathBuf::from("/")])
            } else {
                panic!("asked where the file system of {folder:?} is mounted")
            }
        };
        let mounts = [t.join("alias/vol")];
        let root = |rel: &str| place(&t.join(rel)).unwrap_or_else(|why| panic!("{rel}: {why}"));
        let below = |rel: &str| mounted_below_on_the_way_up(&mounts, held_at, &root(rel));
        // The disk's mount point is the root, or lies below it: refused, though the root is
        // on no chain of `alias/vol`.
        for rel in ["mnt/disk", "mnt", "ws/tomnt", "ws/tomnt/disk"] {
            assert_eq!(below(rel), Ok(true), "{rel}");
        }
        // The denied path's own mount point, and the folders above both.
        for rel in ["alias/vol", "alias"] {
            assert_eq!(below(rel), Ok(true), "{rel}");
        }
        let above = place(&t).unwrap();
        assert_eq!(
            mounted_below_on_the_way_up(&mounts, held_at, &above),
            Ok(true)
        );
        // The root is beside every mount point on the way up, or below one: passes.
        for rel in [
            "ws",
            "outside",
            "alias/beside",
            "mnt/other",
            "mnt/disk/else",
            "mnt/new",
        ] {
            assert_eq!(below(rel), Ok(false), "{rel}");
        }
        // A mount point on the way up that isn't where the system says, or that the guard
        // can't place, tells it nothing: refused.
        let ws = root("ws");
        for unplaced in [
            t.join("mnt/gone"),
            t.join("ws/loop/x"),
            PathBuf::from("mnt/disk"),
        ] {
            let held_at = |folder: &Path| -> Result<Vec<PathBuf>, String> {
                if folder == t.join("alias") {
                    Ok(vec![unplaced.clone()])
                } else {
                    Ok(vec![PathBuf::from("/")])
                }
            };
            let got = mounted_below_on_the_way_up(&mounts, held_at, &ws);
            assert!(got.is_err(), "{unplaced:?} is a mount point on the way up");
        }
        // So does a way up the system doesn't tell, and one that doesn't end.
        let unsaid = |_: &Path| -> Result<Vec<PathBuf>, String> {
            Err("made up: the system doesn't say".to_string())
        };
        let got = mounted_below_on_the_way_up(&mounts, unsaid, &ws);
        assert!(got.is_err(), "the system doesn't say");
        let ring = |folder: &Path| -> Result<Vec<PathBuf>, String> {
            if folder == t.join("alias") {
                Ok(vec![t.join("mnt/disk")])
            } else {
                Ok(vec![t.join("alias/vol")])
            }
        };
        let got = mounted_below_on_the_way_up(&mounts, ring, &ws);
        assert!(got.is_err(), "a ring");
    }

    /// The same with the system asked. The temp folder is on the data volume, so a file
    /// system mounted in it would have the data volume's mount point above its own: a
    /// search's root has a second road when it is that place or is above it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_root_at_or_above_the_mount_point_of_a_mount_points_folder_has_a_second_road() {
        let w = World::new();
        let Some(t) = on_the_data_volume(&w) else {
            eprintln!("{NOT_ON_DATA}");
            return;
        };
        let root =
            |path: &str| place(Path::new(path)).unwrap_or_else(|why| panic!("{path}: {why}"));
        // Say a file system is mounted over `run`.
        let run = format!("{t}/run");
        let mounts = [PathBuf::from(&run)];
        let from = |path: &str| at_or_above_a_mount_point_on_the_way_up(&mounts, &root(path));
        // The data volume holds the temp folder: its mount point, and the folders above it.
        for path in [DATA, "/System/Volumes", "/System"] {
            assert_eq!(from(path), Ok(true), "{path}");
        }
        // `run` itself and the folders above it.
        for path in [run.as_str(), t.as_str(), "/"] {
            assert_eq!(from(path), Ok(true), "{path}");
        }
        // The root is beside both mount points, or below one: no second road.
        for path in [
            "/usr",
            "/System/Library",
            "/System/Volumes/Preboot",
            "/System/Volumes/Data/usr",
            w.at("ws").as_str(),
            w.at("outside").as_str(),
            w.at("run/guard").as_str(),
        ] {
            assert_eq!(from(path), Ok(false), "{path}");
        }
        // A mount point that isn't where the system says, and one the guard can't place,
        // tell it nothing: refused.
        let ws = root(&w.at("ws"));
        for unplaced in [
            format!("{t}/nowhere"),
            format!("{t}/ws/loop/x"),
            "run".to_string(),
        ] {
            let mounts = [PathBuf::from(&run), PathBuf::from(&unplaced)];
            let got = at_or_above_a_mount_point_on_the_way_up(&mounts, &ws);
            assert!(got.is_err(), "{unplaced} is a mount point");
        }
        // The data volume's own mount point has the root's above it and no other, and the
        // root has none.
        for mounts in [&[DATA][..], &["/"], &[]] {
            let mounts: Vec<PathBuf> = mounts.iter().map(PathBuf::from).collect();
            let got = at_or_above_a_mount_point_on_the_way_up(&mounts, &root("/usr"));
            assert_eq!(got, Ok(false), "/usr, with {mounts:?} the mount points");
        }
    }

    /// A search is told which of the two the way up from a mount point has against it:
    /// another road to a mount point, which is asked first, or a mount point at the
    /// search's root or below it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_search_is_told_what_the_way_up_from_a_mount_point_has_against_it() {
        let w = World::new();
        let Some(t) = on_the_data_volume(&w) else {
            eprintln!("{NOT_ON_DATA}");
            return;
        };
        let told = |mounts: &[&str], path: &str| {
            let mounts: Vec<PathBuf> = mounts.iter().map(PathBuf::from).collect();
            let root = place(Path::new(path)).unwrap_or_else(|why| panic!("{path}: {why}"));
            road_by_the_way_up(&mounts, &root)
        };
        let reason = |mounts: &[&str], path: &str| match told(mounts, path) {
            Ok(Some(why)) => why,
            other => {
                panic!("{path}, with {mounts:?} the mount points: want a reason, got {other:?}")
            }
        };
        // Say a file system is mounted over `run`. The data volume's mount point and the
        // folders above it are above `run` by the temp folder's other road, and that is
        // said first.
        let run = format!("{t}/run");
        let run = [run.as_str()];
        for path in [DATA, "/System/Volumes", "/System"] {
            let why = reason(&run, path);
            assert!(
                why.contains("is mounted below its path by another road"),
                "{path}: {why}"
            );
        }
        // The data volume's mount point taken alone has no other road to it, and it is at
        // these roots or below them. (For a denied path's own mount point `readable` has
        // refused such a root before it asks this.)
        for path in [DATA, "/System/Volumes", "/System"] {
            let why = reason(&[DATA], path);
            assert!(
                why.contains("is mounted inside another file system"),
                "{path}: {why}"
            );
        }
        // Beside every mount point on the way up and every road to one: nothing.
        let ws = w.at("ws");
        for (mounts, path) in [
            (&run[..], "/usr"),
            (&run, "/System/Library"),
            (&run, ws.as_str()),
            (&[DATA], "/usr"),
            (&[], DATA),
        ] {
            let what = format!("{path}, with {mounts:?} the mount points");
            assert_eq!(told(mounts, path), Ok(None), "{what}");
        }
        // A mount point the guard can't place: an error, and the caller refuses.
        let nowhere = format!("{t}/nowhere");
        let got = told(&[nowhere.as_str()], DATA);
        assert!(got.is_err(), "nowhere is a mount point");
    }

    // ---- The supervisor (spec 1.5) ----

    /// What the supervisor is told for the Bash command `command`.
    fn runs(command: &str, facts: &Facts) -> Decision {
        decide(
            &call("Bash", json!({"command": command})),
            &Who::Supervisor,
            facts,
        )
    }

    fn words(argv: &[&str]) -> Decision {
        Decision::Approve {
            argv: argv.iter().map(|word| word.to_string()).collect(),
        }
    }

    #[test]
    fn the_supervisor_calls_the_cli_plainly_or_not_at_all() {
        let facts = facts();
        for sub in [
            "next", "record", "timer", "pause", "cancel", "unpark", "status", "report",
        ] {
            assert_eq!(
                runs(&format!("{CLI} {sub} /r/2026-11-10-run"), &facts),
                words(&[CLI, sub, "/r/2026-11-10-run"]),
                "{sub}"
            );
        }
        // The run skill's own commands, as it spells them.
        assert_eq!(
            runs(
                "/opt/lh/bin/leadhand record '/r/my run' started --dispatch c1-a1-implement-1 \
                 --worker a0000000000000001",
                &facts
            ),
            words(&[
                CLI,
                "record",
                "/r/my run",
                "started",
                "--dispatch",
                "c1-a1-implement-1",
                "--worker",
                "a0000000000000001",
            ])
        );
        assert_eq!(
            runs(
                "/opt/lh/bin/leadhand record /r result --dispatch d --worker w --reply-file \
                 '/w s/.leadhand/1/d/reply.txt'",
                &facts
            ),
            words(&[
                CLI,
                "record",
                "/r",
                "result",
                "--dispatch",
                "d",
                "--worker",
                "w",
                "--reply-file",
                "/w s/.leadhand/1/d/reply.txt",
            ])
        );
        let ruling = "Keep the old flag, because the plan says do not break existing callers \
                      (plan: Task 3).";
        assert_eq!(
            runs(
                &format!("{CLI} record /r ruling --card 3 --text '{ruling}'"),
                &facts
            ),
            words(&[
                CLI, "record", "/r", "ruling", "--card", "3", "--text", ruling
            ])
        );
        assert_eq!(
            runs(
                "/opt/lh/bin/leadhand record /r result --dispatch d --worker w --stopped --reply \
                 'Status: SPENT (time limit)'",
                &facts
            ),
            words(&[
                CLI,
                "record",
                "/r",
                "result",
                "--dispatch",
                "d",
                "--worker",
                "w",
                "--stopped",
                "--reply",
                "Status: SPENT (time limit)",
            ])
        );
        assert_eq!(
            runs("'/opt/lh/bin/leadhand' next /r", &facts),
            words(&[CLI, "next", "/r"])
        );
        // The timer, as the run skill starts it, and the other keys the guard knows.
        let timer = json!({
            "command": "/opt/lh/bin/leadhand timer /r --dispatch d",
            "run_in_background": true,
            "description": "Start the timer",
            "timeout": 600000,
        });
        assert_eq!(
            decide(&call("Bash", timer), &Who::Supervisor, &facts),
            words(&[CLI, "timer", "/r", "--dispatch", "d"])
        );
        for command in [
            // The commands the supervisor has no business with.
            "/opt/lh/bin/leadhand run /r/deck.md",
            "/opt/lh/bin/leadhand start /r/deck.md",
            "/opt/lh/bin/leadhand launch-line /r",
            "/opt/lh/bin/leadhand dispatch --run /r --dispatch-id d",
            "/opt/lh/bin/leadhand stop-dispatch --run /r --dispatch-id d",
            "/opt/lh/bin/leadhand guard",
            "/opt/lh/bin/leadhand",
            "/opt/lh/bin/leadhand --version",
            "/opt/lh/bin/leadhand check /r/deck.md",
            "/opt/lh/bin/leadhand doctor",
            "/opt/lh/bin/leadhand NEXT /r",
            "/opt/lh/bin/leadhand nex /r",
            "/opt/lh/bin/leadhand nextt /r",
            "/opt/lh/bin/leadhand --run /r next",
            "/opt/lh/bin/leadhand '' next /r",
            // A variable prefix.
            "X=1 /opt/lh/bin/leadhand next /r",
            "LEADHAND_RUN_DIR=/x /opt/lh/bin/leadhand next /r",
            // A separator, and `cd`.
            "cd x && /opt/lh/bin/leadhand next",
            "cd /r; /opt/lh/bin/leadhand next .",
            "/opt/lh/bin/leadhand next /r; /opt/lh/bin/leadhand status /r",
            "/opt/lh/bin/leadhand next /r && ls",
            "/opt/lh/bin/leadhand next /r || true",
            "/opt/lh/bin/leadhand next /r | cat",
            "/opt/lh/bin/leadhand next /r &",
            "/opt/lh/bin/leadhand next /r\n",
            "/opt/lh/bin/leadhand next /r\nls",
            "(/opt/lh/bin/leadhand next /r)",
            // A redirection.
            "/opt/lh/bin/leadhand next /r > /tmp/out",
            "/opt/lh/bin/leadhand status /r 2>&1",
            "/opt/lh/bin/leadhand next /r < /dev/null",
            "/opt/lh/bin/leadhand next /r &> /dev/null",
            // A substitution or a variable in an argument.
            "/opt/lh/bin/leadhand record /r started --dispatch d --worker $(id -u)",
            "/opt/lh/bin/leadhand next `pwd`",
            "/opt/lh/bin/leadhand next $RUN",
            "/opt/lh/bin/leadhand next \"$RUN\"",
            "/opt/lh/bin/leadhand next ${RUN}",
            "/opt/lh/bin/leadhand next <(ls)",
            // What a shell expands in a bare word.
            "/opt/lh/bin/leadhand next /r/*",
            "/opt/lh/bin/leadhand next *",
            "/opt/lh/bin/leadhand next /r/?",
            "/opt/lh/bin/leadhand next /r/[ab]",
            "/opt/lh/bin/leadhand next {a,b}",
            "/opt/lh/bin/leadhand next ~/run",
            "/opt/lh/bin/leadhand next =ls",
            "/opt/lh/bin/leadhand record /r ruling --text \"wait!\"",
            // A token already there, by the flag or by a start of it the CLI would take.
            "/opt/lh/bin/leadhand next /r --guard-token abc",
            "/opt/lh/bin/leadhand --guard-token=abc next /r",
            "/opt/lh/bin/leadhand next /r --guard-tok abc",
            "/opt/lh/bin/leadhand next /r --gu=abc",
            "/opt/lh/bin/leadhand next /r --g abc",
            "/opt/lh/bin/leadhand next /r '--guard-token' abc",
            "/opt/lh/bin/leadhand next /r --guard-'token' abc",
            "/opt/lh/bin/leadhand next /r --guard\\-token abc",
            "/opt/lh/bin/leadhand record /r ruling --text 'pass --guard-token on'",
            // The CLI by any other spelling, and any other command.
            "/opt/lh/bin/../bin/leadhand next /r",
            "/opt/lh/bin//leadhand next /r",
            "/opt/lh/bin/leadhand2 next /r",
            "/OPT/lh/bin/leadhand next /r",
            "leadhand next /r",
            "./leadhand next /r",
            "env /opt/lh/bin/leadhand next /r",
            "command /opt/lh/bin/leadhand next /r",
            "time /opt/lh/bin/leadhand next /r",
            "sh -c '/opt/lh/bin/leadhand next /r'",
            "ls",
            "git status",
            "git push",
            "cat /r/state.json",
            "sleep 5",
            "",
            " ",
            "# /opt/lh/bin/leadhand next /r",
            "/opt/lh/bin/leadhand next /r # again",
            "/opt/lh/bin/leadhand next 'never closed",
        ] {
            refused(runs(command, &facts), "supervisor.bash", command);
        }
        // No unknown key, and no known key that holds what the guard doesn't know.
        for input in [
            json!({"command": "/opt/lh/bin/leadhand next /r", "dangerouslyDisableSandbox": true}),
            json!({"command": "/opt/lh/bin/leadhand next /r", "dangerouslyDisableSandbox": false}),
            json!({"command": "/opt/lh/bin/leadhand next /r", "allowed_domains": []}),
            json!({"command": "/opt/lh/bin/leadhand next /r", "cwd": "/r"}),
            json!({"command": "printenv LEADHAND_RUN_ID", "env": {"X": "1"}}),
            json!({"command": "/opt/lh/bin/leadhand next /r", "timeout": "1"}),
            json!({"command": ["/opt/lh/bin/leadhand", "next", "/r"]}),
            json!({"description": "no command"}),
            json!({}),
        ] {
            let what = input.to_string();
            refused(
                decide(&call("Bash", input), &Who::Supervisor, &facts),
                "supervisor.bash",
                &what,
            );
        }
        // Facts with no CLI in them approve nothing.
        for cli in ["", "leadhand", "/"] {
            let mut blank = facts.clone();
            blank.cli = PathBuf::from(cli);
            let command = format!("{cli} next /r");
            refused(runs(&command, &blank), "supervisor.bash", &command);
        }
    }

    #[test]
    fn the_supervisor_reads_its_run_id_and_runs_the_probe() {
        let mut facts = facts();
        passes(runs("printenv LEADHAND_RUN_ID", &facts), "the run ID");
        passes(runs("printenv  LEADHAND_RUN_ID ", &facts), "the run ID");
        let described = json!({"command": "printenv LEADHAND_RUN_ID", "description": "d"});
        passes(
            decide(&call("Bash", described), &Who::Supervisor, &facts),
            "the run ID, described",
        );
        for command in [
            "printenv HOME",
            "printenv",
            "printenv LEADHAND_RUN_ID HOME",
            "printenv LEADHAND_RUN_DIR",
            "printenv LEADHAND_RUN_ID > /tmp/x",
            "printenv LEADHAND_RUN_ID; printenv",
            "printenv $X",
            "/usr/bin/printenv LEADHAND_RUN_ID",
            "PRINTENV LEADHAND_RUN_ID",
            "echo $LEADHAND_RUN_ID",
            "env",
        ] {
            refused(runs(command, &facts), "supervisor.bash", command);
        }
        // The probe's command is whatever the launch made it, and only that.
        let probe = "/r/guard/probe.sh --exact 'a b' > /r/guard/probe.out; echo $?";
        refused(runs(probe, &facts), "supervisor.bash", "no probe is due");
        facts.issued.probe = Some(probe.to_string());
        passes(runs(probe, &facts), "the probe");
        for command in [
            format!("{probe} "),
            format!(" {probe}"),
            format!("{probe}\n"),
            probe.replacen("a b", "a  b", 1),
            probe.replacen("probe.sh", "probe2.sh", 1),
            format!("{probe}; ls"),
            String::new(),
        ] {
            refused(runs(&command, &facts), "supervisor.bash", &command);
        }
        let outside = json!({"command": probe, "dangerouslyDisableSandbox": true});
        refused(
            decide(&call("Bash", outside), &Who::Supervisor, &facts),
            "supervisor.bash",
            "the probe, outside the sandbox",
        );
    }

    fn dispatches() -> Vec<IssuedDispatch> {
        vec![
            IssuedDispatch {
                agent_type: "leadhand:implementer".to_string(),
                model: Some("sonnet".to_string()),
                effort: Some("medium".to_string()),
                message: "Brief: /w/.leadhand/1/c1-a1-implement-1/brief.md\n\
                          Report: /w/.leadhand/1/c1-a1-implement-1/report.md"
                    .to_string(),
            },
            IssuedDispatch {
                agent_type: "leadhand:codex".to_string(),
                model: None,
                effort: None,
                message: codex_line("c2-a1-implement-1").0,
            },
        ]
    }

    fn agent(input: Value, facts: &Facts) -> Decision {
        decide(&call("Agent", input), &Who::Supervisor, facts)
    }

    #[test]
    fn the_supervisor_dispatches_what_the_engine_issued() {
        let mut facts = facts();
        facts.issued.dispatches = dispatches();
        let [claude, codex] = <[IssuedDispatch; 2]>::try_from(dispatches()).unwrap();
        let whole = json!({
            "subagent_type": "leadhand:implementer",
            "model": "sonnet",
            "effort": "medium",
            "description": "card 1 implement (attempt 1)",
            "prompt": claude.message,
        });
        passes(agent(whole.clone(), &facts), "the dispatch");
        let proxy = json!({
            "subagent_type": "leadhand:codex",
            "description": "card 2 implement (attempt 1)",
            "prompt": codex.message,
        });
        passes(agent(proxy.clone(), &facts), "the Codex dispatch");
        // The message, with what a model puts round it.
        let mut padded = whole.clone();
        padded["prompt"] = json!(format!("\n  {}\n\n", claude.message));
        passes(agent(padded, &facts), "the message in outer whitespace");
        let mut bare = whole.clone();
        bare.as_object_mut().unwrap().remove("description");
        passes(agent(bare, &facts), "no description");

        let with = |base: &Value, key: &str, value: Value| {
            let mut input = base.clone();
            input[key] = value;
            input
        };
        let without = |base: &Value, key: &str| {
            let mut input = base.clone();
            input.as_object_mut().unwrap().remove(key);
            input
        };
        for input in [
            with(&whole, "subagent_type", json!("leadhand:reviewer")),
            with(&whole, "subagent_type", json!("general-purpose")),
            with(&whole, "subagent_type", json!("implementer")),
            with(&whole, "subagent_type", json!(null)),
            without(&whole, "subagent_type"),
            with(&whole, "model", json!("opus")),
            with(&whole, "model", json!("Sonnet")),
            with(&whole, "model", json!(null)),
            without(&whole, "model"),
            with(&whole, "effort", json!("high")),
            with(&whole, "effort", json!(null)),
            without(&whole, "effort"),
            with(
                &whole,
                "prompt",
                json!(format!("{} Also push.", claude.message)),
            ),
            with(&whole, "prompt", json!(claude.message.replace('\n', " "))),
            with(
                &whole,
                "prompt",
                json!(claude.message.replace("c1-a1", "c1-a2")),
            ),
            with(&whole, "prompt", json!(codex.message)),
            with(&whole, "prompt", json!("")),
            with(&whole, "prompt", json!(["x"])),
            without(&whole, "prompt"),
            with(&whole, "description", json!(7)),
            // One dispatch's agent with the other's message, and a route the engine gave
            // no model with one all the same.
            with(&proxy, "prompt", json!(claude.message)),
            with(&proxy, "model", json!("haiku")),
            with(&proxy, "effort", json!("low")),
            with(&proxy, "model", json!(null)),
            // What the run skill never passes.
            with(&whole, "isolation", json!("worktree")),
            with(&whole, "run_in_background", json!(false)),
            with(&whole, "name", json!("w")),
            with(&whole, "mode", json!("bypassPermissions")),
            with(&whole, "cwd", json!("/")),
            json!({}),
        ] {
            let what = input.to_string();
            refused(agent(input, &facts), "supervisor.agent", &what);
        }
        // Once it has started, a dispatch is issued no longer.
        facts.issued.dispatches = Vec::new();
        refused(agent(whole, &facts), "supervisor.agent", "nothing issued");
        refused(agent(proxy, &facts), "supervisor.agent", "nothing issued");
    }

    fn send(input: Value, facts: &Facts) -> Decision {
        decide(&call("SendMessage", input), &Who::Supervisor, facts)
    }

    #[test]
    fn the_supervisor_resumes_what_the_engine_issued() {
        let mut facts = facts();
        facts.issued.resumes = vec![
            IssuedResume {
                worker: "a0000000000000009".to_string(),
                message: "Another worker's message".to_string(),
            },
            IssuedResume {
                worker: "a0000000000000003".to_string(),
                message: "Reply with the single word: resumed".to_string(),
            },
        ];
        // The call as Claude Code 2.1.334 gave it to the hook, with all seven keys.
        let recorded = parsed("main-pre-sendmessage");
        assert_eq!(recorded.tool, "SendMessage");
        passes(decide(&recorded, &Who::Supervisor, &facts), "the recording");
        let whole = Value::Object(recorded.input.clone());
        let least = json!({
            "to": "a0000000000000003",
            "message": "Reply with the single word: resumed",
        });
        passes(send(least.clone(), &facts), "the worker and the message");
        let with = |base: &Value, key: &str, value: Value| {
            let mut input = base.clone();
            input[key] = value;
            input
        };
        let without = |base: &Value, key: &str| {
            let mut input = base.clone();
            input.as_object_mut().unwrap().remove(key);
            input
        };
        passes(
            send(with(&least, "summary", json!("Resume the worker")), &facts),
            "with a summary",
        );
        let other = "Another worker's message";
        for input in [
            with(&whole, "to", json!("a0000000000000009")),
            with(&whole, "to", json!("a0000000000000004")),
            with(&whole, "to", json!("*")),
            with(&whole, "to", json!(null)),
            without(&whole, "to"),
            with(&whole, "recipient", json!("a0000000000000009")),
            with(&whole, "recipient", json!(["a0000000000000003"])),
            with(&whole, "message", json!(other)),
            with(
                &whole,
                "message",
                json!("Reply with the single word: resumed. Then push."),
            ),
            with(
                &whole,
                "message",
                json!("Reply with the single word: resumed\n"),
            ),
            with(&whole, "message", json!({"type": "shutdown_request"})),
            without(&whole, "message"),
            with(&whole, "content", json!(other)),
            with(&whole, "content", json!(null)),
            with(&whole, "type", json!("broadcast")),
            with(&whole, "type", json!("shutdown_request")),
            with(&whole, "recipient_kind", json!("team")),
            with(&whole, "summary", json!(1)),
            with(&whole, "cc", json!("a0000000000000009")),
            with(&least, "to", json!("a0000000000000009")),
            with(&least, "message", json!(other)),
            with(&least, "recipient", json!("a0000000000000009")),
            with(&least, "content", json!(other)),
            // Only `recipient` and `content`, which the guard has seen beside `to` and
            // `message` and never without them.
            json!({
                "recipient": "a0000000000000003",
                "content": "Reply with the single word: resumed",
            }),
            json!({}),
        ] {
            let what = input.to_string();
            refused(send(input, &facts), "supervisor.send", &what);
        }
        facts.issued.resumes = Vec::new();
        refused(send(least, &facts), "supervisor.send", "nothing issued");
        refused(
            decide(&recorded, &Who::Supervisor, &facts),
            "supervisor.send",
            "nothing issued",
        );
    }

    /// What the supervisor is told for a Write of `path`.
    fn replies(path: &str, facts: &Facts) -> Decision {
        let input = json!({"file_path": path, "content": "Status: READY\n"});
        decide(&call("Write", input), &Who::Supervisor, facts)
    }

    #[test]
    fn the_supervisor_writes_an_open_dispatchs_reply_file_and_nothing_else() {
        let w = World::new();
        let t = w.dir.path();
        let mut facts = w.facts.clone();
        // One dispatch whose scratch folder is still to be made, one whose folder is there,
        // one whose reply file is there already.
        let fresh = w.at("ws/.leadhand/1/c1-a1-implement-1/reply.txt");
        let made = w.at("ws/.leadhand/2/c2-a1-implement-1/reply.txt");
        let there = w.at("ws/.leadhand/run/run-a1-verify-1/reply.txt");
        fs::create_dir_all(t.join("ws/.leadhand/2/c2-a1-implement-1")).unwrap();
        fs::create_dir_all(t.join("ws/.leadhand/run/run-a1-verify-1")).unwrap();
        fs::write(&there, "an earlier reply").unwrap();
        let open = [&fresh, &made, &there];
        refused(replies(&fresh, &facts), "supervisor.write", "nothing open");
        facts.issued.reply_files = open.map(PathBuf::from).to_vec();
        for path in open {
            passes(replies(path, &facts), path);
        }
        for rel in [
            "ws/src/a.rs",
            "ws/.leadhand/1/c1-a1-implement-1/report.md",
            "ws/.leadhand/1/c1-a1-implement-1/reply.txt2",
            "ws/.leadhand/1/c1-a2-implement-1/reply.txt",
            "ws/.leadhand/1/c1-a1-implement-1",
            "ws/.leadhand/1/c1-a1-implement-1/",
            "ws/.leadhand/1/c1-a1-implement-1/reply.txt/",
            // The same file, not as the engine spells it.
            "ws/.leadhand/1/./c1-a1-implement-1/reply.txt",
            "ws/.leadhand//1/c1-a1-implement-1/reply.txt",
            "ws/.leadhand/1/c1-a1-implement-1/../c1-a1-implement-1/reply.txt",
            "wslink/.leadhand/1/c1-a1-implement-1/reply.txt",
            "ws/.leadhand/1/C1-A1-IMPLEMENT-1/reply.txt",
            "run/deck.md",
            "outside/x",
        ] {
            refused(replies(&w.at(rel), &facts), "supervisor.write", rel);
        }
        refused(replies("", &facts), "supervisor.write", "no path");
        for input in [
            json!({"content": "x"}),
            json!({"file_path": [fresh], "content": "x"}),
            json!({"file_path": fresh, "content": "x", "mode": 511}),
            json!({"file_path": fresh, "content": "x", "path": w.at("outside/x")}),
        ] {
            let what = input.to_string();
            refused(
                decide(&call("Write", input), &Who::Supervisor, &facts),
                "supervisor.write",
                &what,
            );
        }
        // A worker can write in the workspace, so it can put a link where a reply file
        // goes. The supervisor's Write must not follow one.
        let linked = |rel: &str, facts: &mut Facts| {
            let path = w.at(rel);
            facts.issued.reply_files = vec![PathBuf::from(&path)];
            path
        };
        fs::create_dir_all(t.join("ws/.leadhand/3/out")).unwrap();
        symlink(t.join("outside/x"), t.join("ws/.leadhand/3/out/reply.txt")).unwrap();
        fs::create_dir_all(t.join("ws/.leadhand/3/in")).unwrap();
        symlink("../../../src/a.rs", t.join("ws/.leadhand/3/in/reply.txt")).unwrap();
        fs::create_dir_all(t.join("ws/.leadhand/3/gone")).unwrap();
        symlink(
            t.join("outside/new"),
            t.join("ws/.leadhand/3/gone/reply.txt"),
        )
        .unwrap();
        symlink(t.join("outside"), t.join("ws/.leadhand/3/folder")).unwrap();
        fs::create_dir_all(t.join("ws/.leadhand/3/hard")).unwrap();
        fs::hard_link(t.join("outside/x"), t.join("ws/.leadhand/3/hard/reply.txt")).unwrap();
        fs::create_dir_all(t.join("ws/.leadhand/3/dir/reply.txt")).unwrap();
        symlink(t.join("ws/.leadhand/2"), t.join("ws/.leadhand/4")).unwrap();
        for rel in [
            "ws/.leadhand/3/out/reply.txt",
            "ws/.leadhand/3/in/reply.txt",
            "ws/.leadhand/3/gone/reply.txt",
            "ws/.leadhand/3/folder/reply.txt",
            "ws/.leadhand/3/folder/new/reply.txt",
            "ws/.leadhand/3/hard/reply.txt",
            "ws/.leadhand/3/dir/reply.txt",
            "ws/.leadhand/4/c2-a1-implement-1/reply.txt",
            "ws/link/reply.txt",
            "ws/hard",
            "ws/.git/reply.txt",
            // A reply file the facts put outside the workspace is no reply file.
            "outside/reply.txt",
            "run/guard/reply.txt",
            "ws",
        ] {
            let path = linked(rel, &mut facts);
            refused(replies(&path, &facts), "supervisor.write", rel);
        }
        // The workspace itself may be named through a link above it: that is the
        // operator's, not a worker's.
        let path = linked("wslink/.leadhand/1/c1-a1-implement-1/reply.txt", &mut facts);
        passes(replies(&path, &facts), "through the workspace's other name");
        facts.workspace = t.join("gone");
        refused(replies(&path, &facts), "supervisor.write", "no workspace");
    }

    #[test]
    fn the_supervisor_has_the_tools_the_run_skill_uses_and_no_other() {
        let w = World::new();
        let facts = &w.facts;
        let supervisor =
            |tool: &str, input: Value| decide(&call(tool, input), &Who::Supervisor, facts);
        // Any.
        for (tool, input) in [
            ("TaskStop", json!({"task_id": "a0000000000000001"})),
            ("TaskStop", json!({})),
            ("Read", json!({"file_path": w.at("ws/src/a.rs")})),
            ("Read", json!({"file_path": w.at("run/guard/stamp")})),
            ("Read", json!({"file_path": "relative", "more": 1})),
            ("Grep", json!({"pattern": "x"})),
            ("Grep", json!({"pattern": "x", "path": "/"})),
            ("Glob", json!({"pattern": "/**"})),
            (
                "ToolSearch",
                json!({"query": "select:TaskStop,SendMessage"}),
            ),
            ("ToolSearch", json!({})),
        ] {
            let what = format!("{tool} {input}");
            passes(supervisor(tool, input), &what);
        }
        passes(
            supervisor("Skill", json!({"skill": "leadhand:run"})),
            "the run skill",
        );
        for input in [
            json!({"skill": "leadhand:run", "args": "/r"}),
            json!({"skill": "superpowers:brainstorming"}),
            json!({"skill": "run"}),
            json!({"skill": "leadhand:run "}),
            json!({"skill": "Leadhand:Run"}),
            json!({"skill": ["leadhand:run"]}),
            json!({"skill": null}),
            json!({"name": "leadhand:run"}),
            json!({}),
        ] {
            let what = input.to_string();
            refused(supervisor("Skill", input), "supervisor.skill", &what);
        }
        for tool in [
            "Edit",
            "NotebookEdit",
            "WebFetch",
            "WebSearch",
            "TodoWrite",
            "AskUserQuestion",
            "ExitPlanMode",
            "EnterWorktree",
            "Monitor",
            "Task",
            "SubagentHandback",
            "mcp__files__write",
            "bash",
            "read",
            "Read ",
            "Taskstop",
            "",
        ] {
            let input = json!({"command": "printenv LEADHAND_RUN_ID", "skill": "leadhand:run"});
            refused(supervisor(tool, input), "supervisor.tool", tool);
        }
    }

    /// A recorded hook input (`tests/fixtures/guard/hook-input/<name>.json`), parsed.
    fn parsed(name: &str) -> HookInput {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/guard/hook-input")
            .join(format!("{name}.json"));
        let bytes = fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        crate::guard::parse(&bytes).unwrap_or_else(|r| panic!("{name} is refused: {r:?}"))
    }

    /// The recording `name`, as an agent of leadhand's would make the call, and who that is.
    fn recorded_as(name: &str, agent_type: &str) -> (HookInput, Who) {
        let mut input = parsed(name);
        input.agent_type = Some(agent_type.to_string());
        let who = crate::guard::who(&input).unwrap();
        (input, who)
    }

    /// From the hook's bytes to the answer, for each recorded call.
    #[test]
    fn a_recorded_call_is_decided() {
        let w = World::new();
        let mut facts = w.facts.clone();
        // The main session's Bash call is no call of the CLI, so it passes as the probe only.
        let (bash, who) = recorded_as("main-pre-bash", "leadhand:supervisor");
        assert_eq!(who, Who::Supervisor);
        let command = bash.input["command"].as_str().unwrap().to_string();
        refused(decide(&bash, &who, &facts), "supervisor.bash", "no probe");
        facts.issued.probe = Some(command.clone());
        passes(decide(&bash, &who, &facts), "the probe");
        // The answer for a PostToolUse input is the one for the call it reports.
        let (after, who) = recorded_as("main-post-bash", "leadhand:supervisor");
        assert!(after.response.is_some());
        passes(decide(&after, &who, &facts), "the probe, after");
        // Were the recorded script the CLI, its call would still not be one the supervisor
        // may make: its second word is no command of the eight.
        facts.issued.probe = None;
        facts.cli = PathBuf::from(command.split(' ').next().unwrap());
        refused(
            decide(&bash, &who, &facts),
            "supervisor.bash",
            "not one of the eight",
        );

        // The worker's Bash call names nothing it may not, until the script is the CLI.
        let (bash, who) = recorded_as("worker-pre-bash", "leadhand:reviewer");
        assert_eq!(who, Who::Worker(Agent::Reviewer));
        let (after, _) = recorded_as("worker-post-bash", "leadhand:reviewer");
        passes(decide(&bash, &who, &w.facts), "a worker's command");
        passes(decide(&after, &who, &w.facts), "a worker's command, after");
        let command = bash.input["command"].as_str().unwrap();
        facts.cli = PathBuf::from(command.split(' ').next().unwrap());
        refused(decide(&bash, &who, &facts), "worker.bash.cli", "the CLI");
        refused(
            decide(&after, &who, &facts),
            "worker.bash.cli",
            "the CLI, after",
        );

        // The recorded writes went outside any workspace of this test's.
        let (write, who) = recorded_as("worker-pre-write", "leadhand:implementer");
        refused(
            decide(&write, &who, &w.facts),
            "worker.write.path",
            "outside",
        );
        let (write, who) = recorded_as("worker-pre-write", "leadhand:scout");
        refused(
            decide(&write, &who, &w.facts),
            "worker.tool",
            "a scout's Write",
        );
        let (write, who) = recorded_as("main-pre-write", "leadhand:supervisor");
        refused(
            decide(&write, &who, &w.facts),
            "supervisor.write",
            "no reply file",
        );

        // The Agent call, when the engine issued it and when it didn't.
        let (agent, who) = recorded_as("main-pre-agent", "leadhand:supervisor");
        refused(
            decide(&agent, &who, &w.facts),
            "supervisor.agent",
            "not issued",
        );
        let mut facts = w.facts.clone();
        facts.issued.dispatches = vec![IssuedDispatch {
            agent_type: agent.input["subagent_type"].as_str().unwrap().to_string(),
            model: None,
            effort: None,
            message: agent.input["prompt"].as_str().unwrap().to_string(),
        }];
        passes(decide(&agent, &who, &facts), "issued");

        // What every worker calls to hand its reply back is on no agent file's list.
        let (handback, who) = recorded_as("worker-pre-handback", "leadhand:implementer");
        assert_eq!(handback.tool, "SubagentHandback");
        refused(
            decide(&handback, &who, &w.facts),
            "worker.tool",
            "the handback",
        );
    }

    /// A reason is shown to the caller and logged, so what it quotes of the call carries no
    /// control character into either.
    #[test]
    fn a_reason_escapes_what_it_quotes_of_the_call() {
        let facts = facts();
        let odd = "Bash\u{1b}[31m\n\u{202e}";
        let mut keyed = json!({"command": "ls"});
        keyed[odd] = json!(1);
        let mut written = json!({"file_path": "/x", "content": "x"});
        written[odd] = json!(1);
        let implementer = worker(Agent::Implementer);
        let answers = [
            decide(&call(odd, json!({})), &implementer, &facts),
            decide(&call(odd, json!({})), &Who::Supervisor, &facts),
            decide(&call("Bash", keyed.clone()), &implementer, &facts),
            decide(&call("Bash", keyed.clone()), &Who::Supervisor, &facts),
            decide(&call("Write", written.clone()), &implementer, &facts),
            decide(&call("Write", written), &Who::Supervisor, &facts),
            decide(&call("Agent", keyed.clone()), &Who::Supervisor, &facts),
            decide(&call("Skill", keyed), &Who::Supervisor, &facts),
        ];
        for answer in answers {
            let Decision::Deny(refusal) = answer else {
                panic!("{answer:?}");
            };
            let unsafe_char = |c: char| c.is_control() || c == '\u{202e}';
            assert!(
                !refusal.reason.contains(unsafe_char),
                "{:?}",
                refusal.reason
            );
        }
    }

    #[test]
    fn the_rules_have_the_names_the_docs_use() {
        use crate::guard::rule::*;
        assert_eq!(
            [
                SESSION_UNKNOWN,
                WORKER_TOOL,
                WORKER_BASH_KEY,
                WORKER_BASH_CLI,
                WORKER_BASH_PUBLISH,
                WORKER_BASH_SPLIT,
                WORKER_WRITE_PATH,
                WORKER_READ_DENIED,
                SUPERVISOR_TOOL,
                SUPERVISOR_BASH,
                SUPERVISOR_AGENT,
                SUPERVISOR_SEND,
                SUPERVISOR_WRITE,
                SUPERVISOR_SKILL,
            ],
            [
                "session.unknown",
                "worker.tool",
                "worker.bash.key",
                "worker.bash.cli",
                "worker.bash.publish",
                "worker.bash.split",
                "worker.write.path",
                "worker.read.denied",
                "supervisor.tool",
                "supervisor.bash",
                "supervisor.agent",
                "supervisor.send",
                "supervisor.write",
                "supervisor.skill",
            ]
        );
    }

    // ---- The rules adjusted to real workers (design F, D11) ----

    /// Every worker hands its reply back with `SubagentHandback`, which no agent file lists:
    /// with the keys the saved input shows, each holding what it holds there, and no other.
    #[test]
    fn every_worker_hands_back_with_the_keys_the_saved_input_shows() {
        let w = World::new();
        for agent in Agent::ALL {
            let (handback, who) = recorded_as("worker-pre-handback", agent.agent_type());
            assert_eq!(who, Who::Worker(agent));
            let keys: Vec<&str> = handback.input.keys().map(String::as_str).collect();
            assert_eq!(keys, ["message"]);
            passes(decide(&handback, &who, &w.facts), agent.agent_type());
            let mut said = handback.clone();
            said.input["message"] = json!("Report: /w s/.leadhand/1/c1-a1-implement-1/r.md");
            passes(decide(&said, &who, &w.facts), "another message");
            for (key, value) in [
                ("summary", json!("done")),
                ("command", json!("git push")),
                ("file_path", json!("/tmp/x")),
                ("Message", json!("done")),
                ("message ", json!("done")),
                ("", json!(null)),
            ] {
                let mut more = handback.clone();
                more.input.insert(key.to_string(), value);
                let what = format!("{agent:?} with {key:?}");
                refused(decide(&more, &who, &w.facts), "worker.tool", &what);
            }
            for message in [
                json!(null),
                json!(7),
                json!(["done"]),
                json!({"text": "done"}),
            ] {
                let mut odd = handback.clone();
                odd.input["message"] = message.clone();
                let what = format!("{agent:?} with the message {message}");
                refused(decide(&odd, &who, &w.facts), "worker.tool", &what);
            }
            let mut none = handback.clone();
            none.input.remove("message");
            refused(
                decide(&none, &who, &w.facts),
                "worker.tool",
                &format!("{agent:?} with no message"),
            );
        }
    }

    /// What a scout is told for a Grep and for a Glob from the working folder `cwd`, with
    /// `path` as their path or with none, which are the same.
    #[track_caller]
    fn searched_from(cwd: Option<&str>, path: Option<&str>, facts: &Facts) -> Decision {
        let who = worker(Agent::Scout);
        let mut grep = json!({"pattern": "x", "output_mode": "files_with_matches"});
        let mut glob = json!({"pattern": "**/*.rs"});
        if let Some(path) = path {
            grep["path"] = json!(path);
            glob["path"] = json!(path);
        }
        let (mut grep, mut glob) = (call("Grep", grep), call("Glob", glob));
        grep.cwd = cwd.map(str::to_string);
        glob.cwd = cwd.map(str::to_string);
        let got = decide(&grep, &who, facts);
        assert_eq!(decide(&glob, &who, facts), got, "{cwd:?} {path:?}");
        got
    }

    /// A Grep or a Glob with no `path` searches the session's working folder, and a relative
    /// one is read from it: the hook input's `cwd`, taken only when it is in the workspace.
    #[test]
    fn a_search_with_no_path_or_a_relative_one_starts_in_a_working_folder_in_the_workspace() {
        let w = World::new();
        // No path: the working folder, there and in the workspace, by any name.
        for rel in ["ws", "ws/src", "ws/inner", "wslink", "ws//src/."] {
            passes(searched_from(Some(&w.at(rel)), None, &w.facts), rel);
        }
        // A working folder out of the workspace, through a link out of it, not there, given
        // as no absolute path, or not given at all.
        let outside: Vec<Option<String>> = vec![
            Some(w.at("outside")),
            Some(w.at("run")),
            Some(w.at("run/guard")),
            Some(w.at("ws/link")),
            Some(w.at("ws/peek")),
            Some(w.at("ws/dangling")),
            Some(w.at("ws/nothing")),
            Some(w.at("ws/../outside")),
            Some("/dev/fd".to_string()),
            Some("ws".to_string()),
            Some(String::new()),
            None,
        ];
        for cwd in &outside {
            let got = searched_from(cwd.as_deref(), None, &w.facts);
            refused(got, "worker.read.denied", &format!("{cwd:?}"));
        }
        // A relative path, from a working folder in the workspace.
        let ws = w.at("ws");
        for path in ["src", ".", "inner", "src/new", "link"] {
            passes(searched_from(Some(&ws), Some(path), &w.facts), path);
        }
        // Where it leads is judged as an absolute path's would be: the same answer, reason
        // and all, as for the path spelled from the root.
        for path in ["peek", "peekrun/guard", "../run/guard", "src/../../outside"] {
            let got = searched_from(Some(&ws), Some(path), &w.facts);
            let absolute = searched_from(None, Some(&format!("{ws}/{path}")), &w.facts);
            assert_eq!(got, absolute, "{path}");
            refused(got, "worker.read.denied", path);
        }
        // A leading `~` is a home folder to the tool.
        for path in ["~", "~/x", "~root"] {
            refused(
                searched_from(Some(&ws), Some(path), &w.facts),
                "worker.read.denied",
                path,
            );
        }
        // From a working folder that isn't in the workspace, nothing relative is read.
        for cwd in &outside {
            let got = searched_from(cwd.as_deref(), Some("src"), &w.facts);
            refused(got, "worker.read.denied", &format!("src from {cwd:?}"));
        }
        // An absolute path is read as before, whatever the working folder.
        let other = w.at("outside");
        for cwd in [Some(other.as_str()), Some(ws.as_str()), None] {
            passes(
                searched_from(cwd, Some(&w.at("ws/src")), &w.facts),
                &format!("ws/src from {cwd:?}"),
            );
        }
        // A Read's path is absolute, as before.
        let mut relative = call("Read", json!({"file_path": "src/a.rs"}));
        relative.cwd = Some(ws.clone());
        refused(
            decide(&relative, &worker(Agent::Scout), &w.facts),
            "worker.read.denied",
            "a Read of src/a.rs",
        );
    }

    /// `/dev/null` and the standard streams hold nothing a worker may not see or write, and
    /// pass for every file tool by those names. The rest of `/dev` and `/proc` stays refused
    /// (rulings S1-R80 and S1-R81), and so does any other spelling of the four.
    #[test]
    fn the_devices_that_hold_nothing_pass_for_every_file_tool() {
        let w = World::new();
        let t = w.dir.path();
        symlink("/dev/null", t.join("ws/null")).unwrap();
        symlink("/dev/stdout", t.join("ws/out")).unwrap();
        for facts in &denied_or_not(&w) {
            for device in ["/dev/null", "/dev/stdin", "/dev/stdout", "/dev/stderr"] {
                passes(read(device, facts), device);
                passes(searched(device, facts), device);
                passes(written(device, facts), device);
            }
            for (path, folder) in [
                ("/dev/tty", "/dev"),
                ("/dev/disk0", "/dev"),
                ("/proc/self/mem", "/proc"),
                // Another spelling, and a descriptor's own name.
                ("/dev//null", "/dev"),
                ("//dev/null", "/dev"),
                ("/dev/./stdin", "/dev"),
                ("/DEV/null", "/dev"),
                ("/dev/Null", "/dev"),
                ("/dev/null/", "/dev"),
                ("/dev/fd/0", "/dev"),
                ("/dev/fd/1", "/dev"),
                ("/proc/self/fd/1", "/proc"),
            ] {
                refused_in(read(path, facts), folder, path);
                refused_in(searched(path, facts), folder, path);
                write_refused_in(written(path, facts), folder, path);
            }
            // A link to one of the four.
            for rel in ["ws/null", "ws/out"] {
                refused_in(read(&w.at(rel), facts), "/dev", rel);
                refused_in(searched(&w.at(rel), facts), "/dev", rel);
                write_refused_in(written(&w.at(rel), facts), "/dev", rel);
            }
        }
    }

    /// A pin, not a test that failed first: spec 1.4's rule against writing another role's
    /// output was never built, and design F drops it. A worker writes its own report file in
    /// the workspace, and nothing in the run directory, by the path rule alone.
    #[test]
    fn a_worker_writes_its_report_in_the_workspace_and_nothing_in_the_run() {
        let w = World::new();
        for rel in [
            "ws/.leadhand/1/c1-a1-implement-1/report.md",
            "ws/.leadhand/run/run-a1-verify-1/report.md",
        ] {
            passes(written(&w.at(rel), &w.facts), rel);
        }
        for rel in [
            "run/deck.md",
            "run/new.md",
            "run/guard/stamp",
            "run/workers/c1-a1-implement-1/report.md",
            "ws/peekrun/deck.md",
        ] {
            refused(written(&w.at(rel), &w.facts), "worker.write.path", rel);
        }
    }

    /// The publish rule reads `git` past its global options before the subcommand and a quoted
    /// or escaped command word, and refuses an alias given on the command line, in git's
    /// options or in its environment.
    #[test]
    fn git_is_read_as_the_publish_hook_reads_it() {
        let facts = facts();
        for command in [
            "git -C x push",
            "git -c alias.p=push p",
            "git --config-env=alias.p=VAR p",
            "GIT_CONFIG_PARAMETERS=\"'alias.p=push'\" git p",
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=alias.p GIT_CONFIG_VALUE_0=push git p",
            "g\"i\"t push",
            "\\git push",
            "git --namespace=n push",
            "git --attr-source=x push",
            // An alias in git's environment, in any case and by any road.
            "GIT_CONFIG_PARAMETERS=\"'ALIAS.p=push'\" git p",
            "GIT_CONFIG_PARAMETERS=\"'core.pager=cat' 'alias.p=push'\" git p",
            "GIT_CONFIG_PARAMETERS+=\" 'alias.p=push'\" git p",
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=Alias.P GIT_CONFIG_VALUE_0=push git p",
            "GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0=a.b GIT_CONFIG_VALUE_0=c \
             GIT_CONFIG_KEY_1=alias.p GIT_CONFIG_VALUE_1=push git p",
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=al''ias.p GIT_CONFIG_VALUE_0=push git p",
            "env GIT_CONFIG_PARAMETERS=\"'alias.p=push'\" git p",
            "export GIT_CONFIG_PARAMETERS=\"'alias.p=push'\"; git p",
            "export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=alias.p GIT_CONFIG_VALUE_0=push\ngit p",
            "cd /x && GIT_CONFIG_PARAMETERS=\"'alias.p=push'\" git p origin",
            "sh -c \"GIT_CONFIG_PARAMETERS=\\\"'alias.p=push'\\\" git p\"",
            "sh -c 'GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=alias.p GIT_CONFIG_VALUE_0=push git p # x'",
            "git commit -F - <<EOF\n$(GIT_CONFIG_PARAMETERS=\"'alias.p=push'\" git p)\nEOF",
            // A value only a shell can tell.
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=$KEY GIT_CONFIG_VALUE_0=push git p",
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=\"${KEY}\" GIT_CONFIG_VALUE_0=push git p",
            "GIT_CONFIG_PARAMETERS=\"$(cat params)\" git p",
            "GIT_CONFIG_PARAMETERS=`cat params` git p",
            "env GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=ali{,a}s.p GIT_CONFIG_VALUE_0=push git p",
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=al?as.p GIT_CONFIG_VALUE_0=push git p",
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=al[i]as.p GIT_CONFIG_VALUE_0=push git p",
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=~/k GIT_CONFIG_VALUE_0=push git p",
            // A name only a shell can tell.
            "env GIT_CONFIG_PARAMETERS{,}=\"'alias.p=push'\" git p",
            "env GIT_CONFIG_{KEY,X}_0=alias.p GIT_CONFIG_COUNT=1 GIT_CONFIG_VALUE_0=push git p",
            "env GIT_CONFIG_KEY_?=alias.p GIT_CONFIG_COUNT=1 GIT_CONFIG_VALUE_0=push git p",
            "env GIT_CONFIG_COUNT=1 GIT_CONFIG_{KEY_0,X-}=alias.p GIT_CONFIG_VALUE_0=push git p",
            "env GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0{,.}=alias.p GIT_CONFIG_VALUE_0=push git p",
            "sh -c 'cd . && env GIT_CONFIG_{KEY,X}_0=alias.p GIT_CONFIG_COUNT=1 \
             GIT_CONFIG_VALUE_0=push git p # x'",
            // By the other commands that set a variable for git.
            "export GIT_CONFIG_COUNT=1 GIT_CONFIG_{KEY_0,X-}=alias.p GIT_CONFIG_VALUE_0=push; git p",
            "declare -x GIT_CONFIG_{KEY_0,X-}=alias.p GIT_CONFIG_COUNT=1 GIT_CONFIG_VALUE_0=push; git p",
            "nice env GIT_CONFIG_{KEY_0,X-}=alias.p GIT_CONFIG_COUNT=1 GIT_CONFIG_VALUE_0=push git p",
            "/usr/bin/env GIT_CONFIG_KEY_0{,.}=alias.p GIT_CONFIG_COUNT=1 GIT_CONFIG_VALUE_0=push git p",
            "sh -c 'cd . && export GIT_CONFIG_{KEY,X}_0=alias.p GIT_CONFIG_COUNT=1 \
             GIT_CONFIG_VALUE_0=push; git p # x'",
            // A subscript in what `env` is given is a pattern a file may match.
            "env GIT_CONFIG_KEY_[0]=alias.p GIT_CONFIG_COUNT=1 GIT_CONFIG_VALUE_0=push git p",
            // Set a part at a time, as zsh appends to a value and sets a part of it.
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=ali GIT_CONFIG_KEY_0+=as.p GIT_CONFIG_VALUE_0=push git p",
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=Xlias.p GIT_CONFIG_KEY_0[1]=a GIT_CONFIG_VALUE_0=push \
             git p",
            "export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=Xlias.p GIT_CONFIG_VALUE_0=push; \
             export GIT_CONFIG_KEY_0[1]=a; git p",
            // Read roughly: a value a blank parts is kept whole.
            "sh -c \"cd . && GIT_CONFIG_PARAMETERS=\\\"'core.pager=cat' 'alias.p=push'\\\" git p # x\"",
            "sh -c 'cd . && GIT_CONFIG_PARAMETERS=\"a.b=c ALIAS.p=push\" git p # x'",
            // A setting of git's own `-c` that only a shell can tell.
            "git -c {alias.p=push,} p",
            "X=alias.p=push; git -c \"$X\" p",
            "git -c `cat setting` p",
            "git -c al?as.p=push p",
            "git --config-env=\"$X\" p",
            "git --config-env {alias.p=V,} p",
        ] {
            for agent in [Agent::Implementer, Agent::Codex] {
                refused(
                    bash(agent, command, &facts),
                    "worker.bash.publish",
                    &format!("{agent:?}: {command}"),
                );
            }
        }
        for command in [
            "git status",
            "git -C x diff",
            "git -c core.pager=cat log",
            "GIT_PAGER=cat git log",
            "GIT_CONFIG_PARAMETERS=\"'core.pager=cat'\" git log",
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.pager GIT_CONFIG_VALUE_0=cat git log",
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.pager GIT_CONFIG_VALUE_0=$PAGER git log",
            "git -c 'user.name=A B' commit -m x",
            "git -c core.sshCommand='ssh -i k' fetch",
            "env {A,B}=1 make",
        ] {
            passes(bash(Agent::Implementer, command, &facts), command);
        }
    }

    /// Design F (D11): a here-document is read. Its body, quoted or not, is checked as a
    /// quoted word is, since a shell may run it (`sh <<EOF`); an unquoted one's substitutions
    /// are commands of the call.
    #[test]
    fn a_here_document_is_read_and_its_body_checked() {
        let facts = facts();
        for command in [
            "cat <<'EOF' > notes.md\n# Notes\n\nIt's $(done), `x`.\nEOF",
            "git commit -F - <<'EOF'\nFix the parser\n\nIt reads `x` as data.\nEOF",
            "git commit -m \"$(cat <<'EOF'\nFix the parser\n\nIt reads $(x) as data.\nEOF\n)\"",
            "cat <<EOF\nThe head is $(git rev-parse HEAD).\nEOF",
            "cat <<EOF | wc -l\nx\nEOF",
        ] {
            passes(bash(Agent::Implementer, command, &facts), command);
        }
        for command in [
            "sh <<'EOF'\ngit push\nEOF",
            "bash <<EOF\ngh pr create\nEOF",
            "cat <<'EOF' | sh\ncd /x && git push origin\nEOF",
            "cat <<EOF\n$(gh pr create)\nEOF",
            "cat <<EOF\n`git push`\nEOF",
            "git commit -m \"$(cat <<EOF\nx $(git push)\nEOF\n)\"",
            // A line a backslash joins to the next, as a shell joins it.
            "sh <<'EOF'\ngit \\\npush\nEOF",
            "sh -c 'git \\\npush'",
            // A backslash that is itself quoted joins nothing: the next line is a command.
            "sh -c 'echo \\\\\ngit push # x'",
            "sh <<'EOF'\necho \\\\\ngit push # x\nEOF",
            // A mention, refused as one in a quoted word is.
            "git commit -F - <<'EOF'\nthen git push\nEOF",
        ] {
            refused(
                bash(Agent::Implementer, command, &facts),
                "worker.bash.publish",
                command,
            );
        }
        refused(
            bash(
                Agent::Implementer,
                "cat <<'EOF'\n/opt/lh/bin/leadhand next\nEOF",
                &facts,
            ),
            "worker.bash.cli",
            "the CLI in a body",
        );
        for command in ["cat <<EOF\nx", "cat <<'EOF'\nx\nEO", "cat <<EOF\n$(a\nEOF"] {
            refused(
                bash(Agent::Implementer, command, &facts),
                "worker.bash.split",
                command,
            );
        }
    }

    /// A name only a shell can tell is taken for one of git's only where a variable is set: in
    /// an assignment before a command word, and in what `env`, `export` and the like are
    /// given. Elsewhere a word with an `=` in it is program text, a URL or a pattern.
    #[test]
    fn a_word_with_an_equals_sign_sets_nothing_for_git_unless_it_is_a_setting() {
        let facts = facts();
        for command in [
            "jq --arg v x '.[] | select(.a==$v)' f.json",
            "jq --arg n x '.items[0].name = $n' f.json",
            "curl -s \"https://example.com/x?page=$N\"",
            "grep -E '^[a-z_]+=\\$' f",
            "sed -n 's/^\\(.*\\)=\\(.*\\)$/\\1/p' f",
            "awk '$1==\"x\" {print $2}' f",
            "awk 'BEGIN{FS=\"=\"} {print $1}' f",
            // An array element, which no shell exports, set before a command word.
            "printf '%s\\n' \"a[1]=$b\"",
        ] {
            passes(bash(Agent::Implementer, command, &facts), command);
        }
        // The refusal names the word, so a worker can tell what to change.
        let command = "env GIT_CONFIG_{KEY_0,X-}=alias.p GIT_CONFIG_COUNT=1 \
                       GIT_CONFIG_VALUE_0=push git p";
        match bash(Agent::Implementer, command, &facts) {
            Decision::Deny(refusal) if refusal.rule == "worker.bash.publish" => assert!(
                refusal.reason.contains("\"GIT_CONFIG_{KEY_0,X-}=alias.p\""),
                "{}",
                refusal.reason
            ),
            other => panic!("{command}: {other:?}"),
        }
        // What it names of the call is escaped, as every reason's quote is.
        let command = "env \"GIT_CONFIG_{KEY_0,X-}=alias.p\u{1b}[31m\u{202e}\" git p";
        let Decision::Deny(refusal) = bash(Agent::Implementer, command, &facts) else {
            panic!("{command:?}");
        };
        let unsafe_char = |c: char| c.is_control() || c == '\u{202e}';
        assert!(
            !refusal.reason.contains(unsafe_char),
            "{:?}",
            refusal.reason
        );
    }
}
