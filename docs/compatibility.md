# Compatibility

What was observed of Claude Code, Codex and the operating system, and the decisions taken from
it. Most of it was observed with the Python reference implementation, by runtime probes and
live runs, before the Rust binary replaced it; the Rust binary keeps every decision below. The
runtime probes, a fake plugin and the Python scripts that drove it, left the repository with
the Python at the cut-over. Commit 174165d on `main` still holds them, in `tests/runtime/`
(`git show 174165d:tests/runtime/` lists them). The live runs are now `tests/live.rs`.

## Supervisor launch

Tested with Claude Code 2.1.322 and tmux 3.8 on macOS.

- `claude --agent leadhand:supervisor` accepts the plugin-scoped agent name, in print mode
  (`-p --output-format stream-json --verbose`) and interactively. Decision:
  the agent is `leadhand:supervisor` (`launch::argv::SUPERVISOR_AGENT`).
- For the main-session agent, frontmatter `model` is applied but frontmatter `effort` is not
  (the session ran at medium effort although the frontmatter said low; where medium came
  from was not established), and `skills` preloading did not put the skill body
  in context under either the bare or the plugin-qualified name; the skill is listed only as
  `<plugin>:<skill>`. Decisions: the launcher passes `--model` and `--effort` explicitly;
  `agents/supervisor.md` sets `skills: [leadhand:run]` but does not rely on it — its body,
  and the launcher's first message, tell the supervisor to invoke the Skill tool with
  `leadhand:run` first.
- Subagent workers run in the launch working directory, including paths with spaces, when
  the launch happens from an unrelated directory with `cwd` set to the repository.
- Agent dispatches are asynchronous even without `run_in_background`: the Agent tool returns
  the agent ID at once and the result arrives later as a task notification.
- Print mode waits for background workers: when a worker finishes, the stream carries a
  `system` record with subtype `task_notification`, the session runs another turn, and a
  second `result` record (`result_index` 1, `origin.kind` `task-notification`) is written
  before the process exits. Decision: end-to-end tests drive the supervisor headless, read
  the stream until the process exits, and use the result with the highest `result_index`.
  Only one background worker was observed at a time, and it finished about 1.2 s after the
  main turn ended. Confirmed end to end (Claude Code 2.1.322, a complete two-card run, 7
  dispatches, one process of about 275 s): the headless `-p` supervisor stayed alive while
  background workers ran and exited only after the run's outcome was recorded. In that run
  every wait after a `result` record was under a second, because the supervisor polled with
  the CLI's `timer` command; a failed earlier run showed a session sitting 570 s after a
  `result` record before the next stream line, so `-p` does not exit merely because the
  workers are slow. Not established: a worker silent for much longer than that.
- Interactive launch in tmux works. The workspace trust dialog's default choice is
  "No, exit"; a driver must select "Yes, I trust this folder" (Down, then Enter) after
  checking the highlighted line.
- `--settings '{"sandbox":{"excludedCommands":["<absolute path> *"]}}'` takes effect: a
  matching command runs outside the sandbox, with network access and writes outside the
  workspace. Decision: the launcher supplies the leadhand CLI's exclusion itself through
  this overlay, and the supervisor calls the CLI as a plain command (absolute path and
  arguments, no redirection, pipes or command chains). Not established: whether the overlay
  merges with or replaces the user's own `excludedCommands` (the user-exclusion control used
  a command with a redirection, which ran sandboxed even without the overlay).
- In end-to-end runs (31 CLI calls in the complete run, none sandboxed, while control
  commands such as `printenv` did run sandboxed), the `"<cli path> *"` exclusion matched every
  plain `<cli> …` invocation, including ones whose run-directory argument was single-quoted
  because it contained spaces, but not a command with a heredoc (`<cli> record … --reply - <<'EOF'`):
  that one ran sandboxed and could not write the run directory. Decision: the supervisor
  never uses heredocs, pipes or redirects. It writes a worker's reply to the dispatch's
  `reply_file` (a git-ignored file in the workspace) with its Write tool and records it with
  the plain command `<cli> record <run dir> result … --reply-file '<path>'`. The complete run
  used no heredoc `record` call, so the reply-file route is the one confirmed working.
- Not established: whether the `"<cli path> *"` exclusion matches when the CLI's path contains
  spaces (the supervisor then has to quote it). Until an end-to-end run shows it does,
  `leadhand run` warns when the CLI path contains whitespace: install leadhand under a path
  without spaces.
- With Claude Code's sandbox on, its Bash tool refused foreground `sleep N` and `ps` was not
  permitted; supervisor and worker instructions must not depend on either.

### Evidence in attended, unguarded runs (0.4.0)

When Claude verifies evidence, it must be able to copy new tests into the base worktree
with Bash. An unguarded launch keeps the operator's sandbox settings. With Claude Code
2.1.352 on macOS, both attempts to copy a test into the sibling checkout failed with
`Operation not permitted` and the run ended incomplete.

The two mixed live runs give the temporary project's session one extra writable folder,
the base checkout's `tests/`. The driver puts that path in `sandbox.filesystem.allowWrite`
in the workspace's `.claude/settings.local.json` and excludes the file from Git in the
fixture repository. Every sandboxed command in that session gets the grant. The driver
leaves user settings and guarded runs alone.

## Hook identity

Tested with Claude Code 2.1.322, print mode and interactive (`--permission-mode auto`).

- PreToolUse hook input for the main session has no `agent_id` and has `agent_type` equal to
  the `--agent` name (for leadhand, `leadhand:supervisor`).
- Hook input for a subagent worker has `agent_id` and `agent_type` equal to the subagent type.
- `session_id`, `transcript_path` and `permission_mode` are the same for the supervisor and
  its workers (workers inherit the session's permission mode), so they cannot tell them
  apart. Other keys present: `cwd`, `effort`, `hook_event_name`, `prompt_id`, `tool_input`,
  `tool_name`, `tool_use_id`, and `scratchpad_dir` in interactive sessions.
- An environment variable set at launch (`LEADHAND_RUN_ID`) reaches the hook for both the
  supervisor and its workers.
- Decision: a hook call comes from the supervisor if and only if `agent_id` is absent and
  `agent_type` is `leadhand:supervisor`. A call with `agent_id` is a worker. A call without
  `agent_type` is not a leadhand supervisor. The run is identified by `LEADHAND_RUN_ID`.

In the 0.4.0 re-probes (Claude Code 2.1.341 and 2.1.346, "What the 0.4.0 re-probes observed",
below): a PermissionDenied input of the main session's call, saved from 2.1.341, has
`tool_name`, `tool_input`, `tool_use_id` and `reason`, and no `agent_id`; a worker's
PostToolUseFailure input, saved from 2.1.346, has `error`, `is_interrupt`, `duration_ms`,
`tool_use_id` and `agent_id`. A hook the settings name that isn't there blocks the call, with
the hook's error naming it (F2, on both versions).

## The guarded session's settings (0.4.0)

From Claude Code's documentation, read on 2026-12-13: the settings reference
(`https://code.claude.com/docs/en/settings-reference`), the settings page
(`https://code.claude.com/docs/en/settings`), the sandbox reference
(`https://code.claude.com/docs/en/sandbox-reference`), the environment variables page
(`https://code.claude.com/docs/en/env-vars`) and the hooks page
(`https://code.claude.com/docs/en/hooks`). Each guarded launch's probe proves leadhand's
denials by effect, target by target, for the probe's own call ("What the launch probe covers",
below); what the 0.4.0 re-probes observed live is under "What the 0.4.0 re-probes observed",
below.

A guarded launch loads no settings file but its own (`--setting-sources ""`, cli-contract
section 11), so nothing of the operator's user settings applies unless leadhand carries it
into `<run>/guard/settings.json`. It carries these keys by name (`launch::settings::CARRIED`),
each one the settings reference says a settings file of any scope sets, and nothing else. A
key whose value is not of the type the reference gives refuses the launch, naming it, so a
value Claude Code would read otherwise is never passed on.

| Key | Why it widens nothing |
|---|---|
| `apiKeyHelper` | The operator's own command that makes the model credential, which Claude Code runs itself, as in the operator's sessions. It comes from the operator's settings file, which no worker can write (the trusted list denies Claude Code's folder), and is written to a settings file in `<run>/guard/`, which no worker can write either. |
| `awsAuthRefresh`, `awsCredentialExport` | The operator's own commands that refresh or print Bedrock credentials, run by Claude Code itself, as above. |
| `gcpAuthRefresh` | The operator's own command that refreshes Google Cloud credentials, as above. |
| `forceLoginMethod`, `forceLoginOrgUUID` | Restrict which login the session accepts; they narrow, never widen. |
| `sandbox.network.allowedDomains` | The hosts the operator already lets a sandboxed command reach without approval; with `strictAllowlist`, which leadhand sets, no call adds another. |
| `sandbox.network.deniedDomains` | Narrows: a denied domain stays blocked even when an allowed one matches it. |
| `sandbox.network.httpProxyPort`, `sandbox.network.socksProxyPort` | The operator's own proxy in place of Claude Code's built-in one, as in the operator's sessions. Traffic through it is held by that proxy's rules, not the domain lists: the guard's `strictAllowlist` binds no more than the operator's proxy lets through. |
| `sandbox.network.allowLocalBinding` | On macOS, lets a sandboxed command listen on and connect to local ports, as the operator's own sandboxed commands may. |
| `permissions.deny` | Narrows. A rule of a file-editing tool (`Edit`, `Write`, `MultiEdit`, `NotebookEdit`) that would deny a folder the run's workers must write, or one above it, refuses the launch, naming both (D10). |
| `sandbox.filesystem.denyRead` | Narrows. Each path is made absolute as a user settings file means it (`~/` the home folder, a relative one the settings file's folder), and comes after leadhand's own. The guard's hook also refuses a worker's Read under each entry that is a path; an entry with a pattern character (`*`, `?`, `[`, `{`) it leaves to the sandbox, as it can't match a pattern against a file tool's path. That takes nothing from the operator: Claude Code applies `denyRead` to Bash alone, and the operator's denials of the native tools are `permissions.deny` rules, carried as above and enforced by Claude Code. An entry the hook can't place as a path refuses a worker's Read (cli-contract section 1, "The run guard's hook"). |
| `sandbox.filesystem.denyWrite` | Narrows, made absolute the same way, after leadhand's own. One that would deny a folder the run's workers must write, or one above it, refuses the launch, naming both (D10). |

The same `--setting-sources ""` keeps the project's `CLAUDE.md` out of a guarded supervisor's
context: in the 0.4.0 re-probe (F9) the unguarded control's supervisor loaded it and neither
guarded one did, the one without `omitClaudeMd` included. So `agents/supervisor.md` has no
`omitClaudeMd`: in a guarded launch it would change nothing, and it would stop an unguarded
supervisor loading the project's `CLAUDE.md`, which 0.3.0's did (D1). Its `tools:` list (F5
held) is the tools the run skill uses, `Bash, Agent, SendMessage, TaskStop, Write, Read, Grep,
Glob, Skill, ToolSearch`, the guard's `SUPERVISOR_TOOLS`; it applies to unguarded launches too,
where the supervisor loses nothing it used.

The carried helper commands (`apiKeyHelper`, `awsAuthRefresh`, `awsCredentialExport`,
`gcpAuthRefresh`) may hold a secret inline (`echo sk-…`), and the carry writes them to
`<run>/guard/settings.json` as they are. R14 is met there as in the operator's own settings
file: the file is written with mode 0600 in `guard/`, mode 0700, so only the operator can read
it, and `guard/` is in the session's `denyRead`, so no sandboxed command of the session reads
it either (a worker's native Read of it is the hook's to refuse).

The operator's `env` is set for `claude`'s process instead, never written to the file (spec
1.2). Claude Code's scrub of its subprocesses' environment leaves `GIT_CONFIG_*` in place, so
the launch's `GIT_CONFIG_COUNT` entries (Git's signing off) reach the workers' Git.

Not carried, among the keys the reference lists:

- `forceLoginGatewayUrl` and `customHeadersHelper`: the reference scopes them to user or managed
  settings, so the launch's own file could not set them. An operator who relies on them gets
  a session without them.
- `otelHeadersHelper`: telemetry, neither provider nor login.
- `sandbox.credentials`: the sandbox's default, which hides stored credentials from sandboxed
  commands, stays.
- Exclusions, writable folders, allow and ask rules, additional directories, hooks, plugins,
  MCP servers, `allowUnixSockets` and `allowAllUnixSockets` (spec 1.2, C38), and every key
  leadhand doesn't know.

What the trusted list rests on (`launch::trusted`):

- Claude Code keeps a project's records in `projects/` under its folder (`CLAUDE_CONFIG_DIR`,
  else `~/.claude`) and in its temporary folder, `claude-<uid>` under `CLAUDE_CODE_TMPDIR`, else
  `/tmp` on macOS and the system's on Linux; the project folder's name is the working folder's
  path with each character but an ASCII letter or digit a dash. With
  `CLAUDE_CODE_PROJECT_DIR_NAME` set, where it keeps them is not established, so a guarded
  launch refuses it.
- Claude Code's sandbox lets every command write its temporary folders, `/tmp/claude` and
  `~/.npm/_logs`, and, from a linked worktree, the main repository's Git folder. A protected
  path inside one of them refuses the launch. It also lets them write `debug/` in its
  configuration folder (`~/.claude/debug`), which needs no check of its own: the trusted list
  denies that configuration folder in full, so a grant or the launch's sandbox folders inside
  it refuse the launch already, as a denial holding them.
- A `denyWrite` entry inside an `allowWrite` folder still denies; a path in either that does
  not exist has no effect on Linux. So the evidence base worktree's folder is made before
  `claude` starts.
- A protected path that doesn't exist yet (one of Git's named entries, say) is covered by its
  parent's denial, which refuses a new entry there. The evidence base worktree's `.git`, absent
  until the evidence gate adds the worktree, is the exception: its parent is granted. The
  trusted list names it apart (`Trusted::absent_in_grant`), still denied. On macOS the
  sandbox's denial is a path rule, which holds a path that doesn't exist yet, but that is not
  observed for one inside a granted folder, so the launch probe creates it, expecting a
  refusal, rather than counting it covered by its parent. On Linux, where the denial would
  have no effect, it needs nothing: a guarded launch is refused anywhere but macOS (D14, "The
  launch's refusals", below), so no guarded session reaches a Linux sandbox.
- The exclusion `<cli> *` is not established to match a call whose CLI path the supervisor
  has to quote (Supervisor launch, above), so a guarded launch refuses a CLI path holding a
  character a shell command must quote, naming it.

## The launch's refusals (0.4.0)

From Claude Code's documentation, read on 2026-12-13: the managed settings page
(`https://code.claude.com/docs/en/managed-settings`), the server-managed settings page
(`https://code.claude.com/docs/en/server-managed-settings`), the settings reference
(`https://code.claude.com/docs/en/settings-reference`), the sandbox administrator's page
(`https://code.claude.com/docs/en/sandbox-admin-config`), the `.claude` folder page
(`https://code.claude.com/docs/en/claude-directory`), the CLI reference
(`https://code.claude.com/docs/en/cli-reference`) and the authentication page
(`https://code.claude.com/docs/en/authentication`). Not observed live: no probe has met a
managed source, an organization's login or a gateway.

A guarded launch its history admits makes these checks in this order (`launch::checks`), and
the first that fails refuses it (cli-contract section 11, "The launch's checks"). What the
documentation doesn't list is refused.

**The platform (D14).** Anywhere but macOS: `the run guard has not been observed on Linux
yet` (Linux, below).

**The Codex routes (D3).** A run any of whose worker roles can resolve to Codex, until the
Codex worker's guard exists. This is leadhand's configuration, not Claude Code's.

**The Claude executable.** Leadhand resolves `claude` once on the guarded session's `PATH`
and uses the same absolute path for both checks and the guarded supervisor. Installations
reached through symbolic links work if the search reaches the program using absolute
directories and the path stays outside worker-writable folders, including along each link.
The checks for an unguarded launch follow the same rule. Its supervisor still uses the
operator's `PATH` in the workspace.

**Claude Code's version.** Tested with Claude Code 2.1.346: the guard's live probes gave their
verdicts on it (2026-12-12), the selection entry's (F6) among them. That one held, so no
version is refused for it. The oldest version a guarded launch takes is 2.1.322
(`launch::checks::MIN_CLAUDE`), the floor the approved design keeps (Supervisor launch, above,
was observed on it). `claude --version` must print `<major>.<minor>.<patch>` first; anything
else is a version leadhand can't tell, and is refused.

**The managed policy.** Every source of managed settings Claude Code reads:

| Source | Where | A guarded launch |
|---|---|---|
| Server-managed settings | cached as `remote-settings.json` in Claude Code's folder (`CLAUDE_CONFIG_DIR`, else `~/.claude`), present only when a session fetched them; an organization's feature policy cached beside it as `policy-limits.json` | refuses either when present: a server can change them while a session runs |
| A configuration profile (MDM) | the `com.anthropic.claudecode` managed preferences domain: `/Library/Managed Preferences/com.anthropic.claudecode.plist`, or the same file in a user's folder there | refuses it when present: leadhand can't read it |
| The managed settings file | `/Library/Application Support/ClaudeCode/managed-settings.json` on macOS, `/etc/claude-code/managed-settings.json` on Linux | reads it |
| Drop-ins | `managed-settings.d/*.json` beside it, merged after it in name order (hidden files and others ignored) | reads each, in that order |
| A managed MCP configuration | `managed-mcp.json` beside it | refuses it when present: its servers run outside the session's sandbox |
| A policy helper | `policyHelper`, a program a profile or a managed file names, which computes managed settings when a session starts | refuses the key, naming it |
| An embedding host's settings | the SDK's `managedSettings` option | none: leadhand starts `claude` itself |

Claude Code refuses to start on a managed file, drop-in or profile it can't parse, takes an
empty file as `{}`, and leaves out a source the system won't let it read. leadhand takes an
empty file as `{}` too, and refuses one that isn't a JSON object or can't be read.

A managed settings file may hold only these keys (`launch::checks::policy::key_problem`); any
other refuses the launch, naming it: an exclusion (`sandbox.excludedCommands`), a grant
(`sandbox.filesystem.allowWrite`, `permissions.additionalDirectories`), a helper program, a key
leadhand doesn't know.

| Key | What it may hold |
|---|---|
| `$schema` | anything |
| `permissions.deny`, `sandbox.filesystem.denyWrite`, `sandbox.filesystem.denyRead`, `sandbox.network.deniedDomains` | a list of strings. They narrow, but a `denyWrite` entry or a file-editing tool's rule that would deny a folder the run's workers must write, or one above it, refuses the launch, naming both, as the operator's carried ones do ("The guarded session's settings", above). So does a relative `denyWrite` entry: the documentation doesn't say what a managed file's relative path is relative to. |
| `sandbox.enabled`, `sandbox.failIfUnavailable` | `true` |
| `sandbox.allowUnsandboxedCommands`, `sandbox.filesystem.disabled`, `disableAllHooks`, `allowManagedHooksOnly` | `false` |

**The login.** `claude auth status` prints JSON and exits 0 when logged in, 1 when not; its
`authMethod` is one of `none`, `claude.ai`, `oauth_token`, `api_key`, `api_key_helper` and
`third_party`. The CLI reference gives no other field's values: `apiProvider` and
`subscriptionType` were read from Claude Code 2.1.340's answer for an individual subscription
(`firstParty`, `max`, 2026-12-08), and the subscription names from the authentication page. Server-managed
settings reach a Team or Enterprise subscription's login, an OAuth token and an API key; a
Claude apps gateway's sign-in is the gateway's to configure.

| `claude auth status` (in the session's environment) | A guarded launch |
|---|---|
| `authMethod` `claude.ai`, `apiProvider` `firstParty`, `subscriptionType` `pro`, `max` or `ultra` | goes on |
| `subscriptionType` `team` or `enterprise` | refused |
| `authMethod` `api_key`, `api_key_helper` or `oauth_token` | refused |
| `authMethod` `third_party`, with exactly one provider's own switch on in the session's environment (`CLAUDE_CODE_USE_BEDROCK`, `CLAUDE_CODE_USE_VERTEX`, `CLAUDE_CODE_USE_FOUNDRY`, each `1` or `true`) and `apiProvider` that provider's (`bedrock`, `vertex`, `foundry`) | goes on |
| a gateway anywhere: a managed or user settings file setting `forceLoginMethod` to `gateway`, `forceLoginGatewayUrl` or `gatewayInternalNetworks`, or an answer whose keys or values mention one | refused |
| an answer that isn't a JSON object, lacks `authMethod` or `apiProvider`, or holds a value not above; a switch neither on nor off (`0`, `false`, empty); a command that fails or doesn't finish within 30 s | refused: `cannot tell whether this login can receive managed settings` |

Two of these rows rest on what the documentation doesn't say. The `apiProvider` each cloud
provider reports is assumed to be its name; a provider that reports another is refused as one
leadhand can't tell. How `claude auth status` reports a gateway's sign-in isn't documented;
an answer that mentions none is taken as no gateway, so the check rests on the settings files
too.

## Guard rules adjusted to real workers (0.4.0)

From hook inputs saved with Claude Code 2.1.334, 2.1.341 and 2.1.346
(`tests/fixtures/guard/hook-input/`):

- The guard reads four hook events: PreToolUse, PostToolUse, PostToolUseFailure (with
  `error`, `duration_ms` and, where present, `is_interrupt`) and PermissionDenied. A
  PostToolUseFailure input saved from Claude Code 2.1.346 and a PermissionDenied input saved
  from 2.1.341 are in the same folder. An input of any other event is refused. A PreToolUse
  input needs its `tool_use_id`; an end event without one is read, and ends no call.
- A worker hands its reply back with a `SubagentHandback` call whose input holds `message`
  alone. Every worker may make it with that key; one with any other key is refused
  (`worker.tool`).
- A worker's Grep or Glob is refused (`worker.tool`), whatever it names, and the worker is
  told to search with Bash (`grep -r`, `rg` or `find`), where the sandbox applies. On Claude
  Code 2.1.341 and 2.1.346 a worker is offered neither tool, so whether either follows a
  link out of the workspace was never observed; both stay refused until it is.
- A worker's command may hold a here-document. With a quoted delimiter its body is data; with
  an unquoted one, a substitution in it is a command the rules check. Either body is checked
  as a quoted word is, since `sh <<'EOF'` runs it. One with no line that ends it, `<<-` and
  `<<<` are refused (`worker.bash.split`).
- `/dev/null`, `/dev/stdin`, `/dev/stdout` and `/dev/stderr`, by those names, pass for every
  file tool. The rest of `/dev` and `/proc` stays refused, and so does another spelling of the
  four or a link to one.
- A worker's Write or Edit goes in its workspace, not in a Git entry (`worker.write.path`).
  Which role's output a file is makes no difference to the hook: the engine reads each
  output at its own hand-back, and the run directory is outside the workspace.
- A Bash call the hook has allowed may still be waiting to start its shell. The hook
  records each admission under the run's state lock. Any outstanding worker Bash in this
  launch blocks workers' native Read, Write and Edit (`worker.file.alive`) and the
  supervisor's reply Write (`supervisor.write`). Those file calls in turn block worker
  Bash (`worker.bash.overlap`). Wait for the conflicting call to finish. If its matching
  end never arrives, the conflict remains for the rest of the launch. The supervisor can
  still use the CLI. NotebookEdit stays refused under `worker.tool`.
- Even after a Bash call returns, a process it started may still be running. In that case
  the same file calls stay refused. The hook looks at each process the census
  records, by its pid and start time, and asks the launch's sandbox which processes are the
  launch's (its profile query, as the handback asks it), which finds one that left the
  session's tree too. Anything it can't read, even one lost census line, counts as running.
  Once none is running, the hook checks the path again in case a process put a link there
  and exited during the query. These tools run in `claude`,
  outside the sandbox, and follow a link on their path; the checks, the hook's and Claude
  Code's own, come before the call, never at it, and a process the worker left running in
  the background could make a folder on the path a link in between (the link race).
  A worker stops what its calls left running and calls again, or does the work with Bash,
  where the sandbox applies at the write. The refusal suggests `kill <pid>` only when
  the launch's profile confirms the process by pid and start time and it started no
  earlier than the open dispatch. An unclassified pid is shown for diagnosis only.
  The supervisor leaves the reply file unwritten and records the result. The handback
  stops the worker's processes and takes its status from its report. A worker that keeps
  a server or a watcher running reads and edits with Bash meanwhile.
- The publish rule (`worker.bash.publish`) reads `git` past its global options (`-C`, `-c`,
  `--git-dir`, `--work-tree`, `--namespace`, `--config-env`, `--attr-source`) and a quoted or
  escaped command word, and refuses a `push` subcommand. It refuses an alias given on the
  command line too: `-c alias.*` or `--config-env=alias.*`, a `-c` or `--config-env` value
  only a shell can tell (one holding `$`, a backquote, `{`, `}`, `*`, `?`, `[` or `~`), and
  `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_KEY_<n>` or a name only a shell can tell set to a value
  that names an alias or that only a shell can tell, and either of git's two set a part at a
  time (`+=`, or a subscript, as zsh allows). A name only a shell can tell counts only where a
  variable is set: before a command word, and in a command that holds `env`, `export`,
  `declare`, `typeset`, `local`, `readonly` or `sudo`. Elsewhere, as in a `jq` or `awk`
  program, a URL or a pattern, it doesn't, and before a command word `NAME[…]=` is read as
  setting a part of `NAME`. A refusal names the word. `gh` as a command word stays refused.
  It is a policy check: an alias in a configuration file, or a value a command reads from a
  file or builds from its input (`xargs env`, say), gets past it.
- Known refusal of honest work: quoting doesn't help a `-c` or `--config-env` value, which
  is refused when it holds one of those characters even in quotes (`git -c
  core.excludesFile='~/.gitignore' status`). Give it as `GIT_CONFIG_COUNT`,
  `GIT_CONFIG_KEY_<n>` and `GIT_CONFIG_VALUE_<n>`, where only the key is judged.
- Known refusal of honest work: a here-document's body is checked as a quoted word is, so a
  body in which `git push` or `gh` stands where a command could start (at a line's start,
  say) is refused, even when it is only data for a file. Write the body without them there,
  or, as a worker with the Write tool, write the file with it: the hook doesn't read what
  Write writes.

## Worker lifecycle

Tested with Claude Code 2.1.322 and codex-cli 0.167.0 on macOS.

Claude workers:

- Claude Code runs each Bash command in its own process group, as a child of `claude`. When
  the session exits on SIGTERM, it kills its workers' running commands within about 5 s; a
  worker's transcript then just stops after its last `tool_use` record. Decision: after a
  supervisor crash or exit, every Claude worker without a recorded result counts as
  interrupted.
- TaskStop with the agent ID returned at launch stops a background worker and kills its
  running command within a few seconds. The worker's transcript ends with a rejected
  `tool_result` and the user text `[Request interrupted by user for tool use]`, with no final
  assistant message; the task notification has status `killed`. Decision: such a worker is
  recorded as stopped (no status line), and its usage is still charged from its transcript.
- SendMessage to a finished worker's agent ID resumes it: it answers from its history,
  appends to the same transcript, and produces another task notification with the same task
  ID. Decision: resume uses SendMessage on the recorded agent ID, and the reply is read from
  the worker's own hand-back.

Codex workers and the runner:

- A process started by a worker's Bash command survived a SIGKILL of `claude` (it was
  orphaned, not signalled), but not SIGTERM or TaskStop (observed); an orderly exit is
  inferred to behave like SIGTERM. A runner detached into a new session (in the Python
  reference a double fork with `start_new_session`; the Rust runner starts in its own session
  through `setsid`, `sys::detach_session`) is not a descendant of `claude`; it survived the
  SIGKILL, kept running and wrote its result. That it also survives SIGTERM, an orderly exit and TaskStop is
  inferred from it not being a descendant, not observed. Decision: the dispatcher hands
  each Codex worker to a detached runner. The runner writes `runner.json` (runner pid, pgid
  and process start time; Codex pid and pgid) before starting Codex and `result.json` when
  Codex exits. Restart treats the runner as alive only if its pid exists and its start time
  matches, or the process table cannot tell (below); `result.json` means finished; neither
  means interrupted.
- Codex starts each tool command and each helper process (MCP server processes, its
  code-mode host) in its own process group, as a direct child of Codex; their children stay
  in those groups. Signalling Codex's process group does not reach them. On SIGINT Codex
  shut them all down itself. On SIGKILL it cannot, and they would be orphaned.
- Decision: the runner confirms that Codex and its tool processes have all stopped. It
  snapshots Codex's descendants by walking parent pids from the process table (`sysctl`
  `kern.proc` on macOS, `/proc` on Linux, in `sys::macos` and `sys::linux`; never `ps`). It
  records each as (pid, pgid, start time), before the first signal and again before each
  escalation, because orphans are reparented to init and can no longer be found
  by the walk. The ladder is SIGINT to Codex's group, up to 5 s, SIGTERM to Codex's group
  and to each recorded descendant's group (never the runner's own), 5 s, then SIGKILL to
  whatever remains. Stopped means Codex has been reaped, no recorded (pid, start time) is
  still alive or unknown to the process table, the last tag sweep could read the table (and
  the protected parent chains, when it found something only they could clear), the last
  snapshot's session sweep could read it too (and the chains, when what it or the walk below
  the runner found needed them; Plan 2's 1.11, below), and, if a walk of Codex's tree could
  not read the table, a later look has read it: a later walk, or once Codex is gone, a read
  of the table alone.
- Decision (liveness has three answers, Plan 2's 1.10): a recorded (pid, start time) is
  alive, gone, or unknown.
  - Gone: no pid was recorded; or the table reads leadhand's own process back as itself and
    no start time was recorded, or the pid is not in the table, or has another start time
    (it was reused), or is a zombie. A zombie is a process every thread of which has exited.
    On Linux `/proc/<pid>/stat` shows only the thread-group leader's state, and a leader that
    has exited reads `Z` while another thread of the process still runs and holds its files
    and locks (the inherited-lock flake of PR #13): so a leader in `Z` or `X` counts as a
    zombie only when `/proc/<pid>/task` lists no other thread in another state, and `stat` is
    read again after that listing, since the pid can be reaped and reused meanwhile. Before
    this, any `Z` leader counted as gone.
  - Unknown: the table cannot say. Its record of the pid fails to read for a reason other
    than "no such process" (on Linux anything but `ENOENT` or `ESRCH` on `/proc/<pid>/stat`, or
    a task folder that cannot be listed; on macOS a `sysctl` that fails, where an empty answer
    is "no such process"), or does not parse; or the table does not read this process back as
    itself (on Linux that includes `/proc/self` naming another pid or none, as in a `/proc` of
    another pid namespace). A record with a pid and no start time is unknown too when the table
    does not read this process back. A Linux table with any process it cannot read is
    unreadable as a whole, so the descendant walk and the tag sweep never skip a process they
    cannot see. A parent chain (the protected chains of the tag sweep) with a link the table
    cannot read is unknown, never cut short there.
  - **Not supported: a `/proc` mounted with `hidepid`**, any setting that hides other users'
    processes or refuses to read them. With `hidepid=1` other users' processes are listed but
    cannot be read, so the table never reads and no stop is ever confirmed; with `hidepid=2`
    (`invisible`) they are hidden, so a walk or a sweep cannot see a worker's process running
    as another user, and the table can't be trusted to be whole either. (From the kernel's
    documentation; not observed.)
  - Unknown is treated as alive wherever being wrong is unsafe, and nothing is signalled on
    it:

    | Decision | On unknown |
    |---|---|
    | A launch (`run`) | Refused, exit 3: `cannot tell whether supervisor pid <N> is still running (run <id>)` |
    | The run-anchor check (a dispatch command without `$LEADHAND_RUN_DIR`) | Refused: `refused: cannot tell whether supervisor pid <N> is still running (run <id>)` |
    | The stop ladder's "stopped" (the runner's stop, a cancel, the stop of strays after a relaunch) | Not stopped: a recorded process the table cannot tell about stays a target; a walk of Codex's tree, or a tag sweep, that cannot read the table leaves the stop unconfirmed until a later look reads it; a sweep whose protected chains cannot be read adds nothing they would have had to clear, and leaves the stop unconfirmed too. A stop with a deadline then fails, naming what is left or, with nothing to name, that the table could not be read. The runner's own stop has no deadline, so with a table that stays unreadable it never ends (the runner's missing deadline is an open follow-up) |
    | Recovery's "is the runner still alive" (`dispatch`, `next` after a relaunch, `record result`) | Alive: a spawned runner not yet in `runner.json` is still starting, and is waited for; a recorded process, or a stop that could not be confirmed, keeps the dispatch orphaned, never dead, so it is cancelled (and the cancel fails) rather than dispatched again |
    | Sending a signal | Not sent: the signalling helpers need the recorded process alive by a table that reads leadhand's own process back as itself |
    | Recording a process leadhand just started (the runner in `spawn.json`, Codex in `runner.json`, the supervisor in `holder.json`) | When its start time can't be read, it is stopped again through leadhand's own handle on it and not recorded: `dispatch` fails naming the reason, a runner's Codex ends as one that could not start (blocked by its environment, the reason in `codex.stderr`), and `run` stops the `claude` it started and exits 1 |
    | A command of a supervisor's session (`$LEADHAND_RUN_DIR` set) | Refused: `refused: cannot tell whether supervisor pid <N> is still running (run <id>)`, for a supervisor the table cannot tell about or a chain of the command's ancestors it cannot read |

    The testing build's `LEADHAND_TEST_PROC_TABLE=unreadable` makes every lookup and table read
    fail, for the tests of these rows; a release build ignores it.
  - Not changed yet: the runner's own record in `runner.json` is still written with a
    `null` start when it can't be read. A runner is judged alive by its `runner.lock`, not
    by that record; one recorded without a start is never signalled, and its sweeps have no
    floor. The tag sweep that the
    environment reader's failed self-check skips does not hold back a stop (PR #14's rule).
- Decision (containment after Codex exits, M4): a descendant that leaves Codex's tree (a
  double fork into a new session) between two snapshots is not found by the walk. The runner
  therefore sets `LEADHAND_DISPATCH_TAG=<run id>:<dispatch id>:<generation>` in Codex's
  environment and, through `shell_environment_policy.set`, in its tool shells'; children
  inherit it. Every stop (after Codex exits on its own, at a limit, on cancel, and for strays
  after a relaunch) scans all of the user's processes for that exact environment entry
  (`/proc/<pid>/environ` on Linux; `sysctl` `KERN_PROCARGS2` on macOS, no `ps`), adds them to
  the recorded set and stops them with the same ladder, identified by (pid, start time), and
  scans again before "stopped" is confirmed. The tree snapshot is kept; on macOS it and the
  session sweep (Plan 2's 1.11, below) are the only cover for an escaped shell, which the tag
  sweep can't see (the tagged-process sweep on macOS, under "What stays a limit"). A process whose
  environment cannot be read is listed in `procs.json` (`tag_unreadable`: its pid, or the
  string `"unsupported"` when the process table could not be read or the environment reader
  failed its self-check) and is covered by the snapshot only. A failed self-check is also
  said once per process on stderr (in the runner, `runner.err`):
  `leadhand: the process-environment reader failed its self-check; tag sweeps are skipped`.
  On a platform with neither source the scan is skipped. Recovery re-checks the recorded set before re-dispatching. Only the SIGINT
  step was exercised (nothing was left after it); the SIGTERM/SIGKILL escalation to
  descendant groups is design, not observation.
- Decision (a second proof of ownership for the sweep): a wrong answer from the environment
  reader can make the sweep match processes that are not the dispatch's (one wrong line once
  made it match every process of the user). So the sweep leaves out, and lists in
  `procs.json` (`tag_refused`: their pids, sorted), every match that:
  - started strictly before the runner whose tag it sweeps for: the runner makes the tag and
    gives it only to Codex, so every true carrier started after it. The floor is the
    runner's recorded start time (`runner.json`'s `runner.start`; when that is no start time,
    the runner's own sweeps have no floor, and a sweep by another process takes
    `spawn.json`'s `start`, but only if `spawn.json` names the same pid). A tie passes, since
    Linux start times are 10 ms clock ticks and a fast child can share its runner's; a start
    that cannot be ordered against the floor, or no floor at all, leaves the match in, as
    before; or
  - is on a protected parent chain (a parent, its parent, and so on, read from the process
    table at the sweep): the sweeping process's own, and, in the live runner's sweeps once a
    cancel has been asked for, the chain of the process that asked (the `cancel` file's
    `by_pid`, that process included), for as long as that process is there to read it from.
    This covers what the floor does not: a supervisor relaunched after the runner started,
    and its terminal.

  Two behaviours change. First, `leadhand stop-dispatch` run from a tool shell of the
  dispatch it stops no longer has the tagged shells above it added by the sweep, whether the
  runner is alive or gone. Codex is still stopped from its record, and so is each shell a
  snapshot recorded: while Codex is alive its tree snapshot records its descendants (those
  shells among them), and a recorded process stays a target for as long as it is alive, even
  after it leaves Codex's tree, in the runner and, through `procs.json`'s `descendants`, in a
  later stop. So in the usual case they are stopped all the same; only a requester whose
  shell left Codex's tree before any snapshot recorded it is no longer found. Second, a
  dispatch whose only live process is one the sweep left out now counts as dead, not
  orphaned: unless a stop was asked for, `dispatch` replaces it without cancelling it first
  (or, when the runner was the one that `dispatch` started, reports that the runner exited
  without a result), and recovery's `reconciled` event says `runner: "dead"`. A sweep that
  only looks (deciding who owns the dispatch, in `dispatch` and in recovery, and the first
  look of the stop of strays after a relaunch) never adds what it found to `procs.json`: it
  sets `tag_refused` alone, an empty list clearing a stale one (a look whose sweep could not
  run leaves the recorded list as it is), and keeps every other field as the file holds it.
  It does so under the worker folder's `owner.lock`, held from its check through its write,
  and only while `runner.json` still names the generation it swept for and no runner is
  alive, so a replacement generation's file is never overwritten. A look whose caller does
  not hold the lock waits at most 2 s for it; if it is still busy, another leadhand process
  is handling the dispatch, and the look records nothing. A record that cannot be written is
  not an error.
- Decision (processes that escape a stop, Plan 2's 1.11): two more finders cover a process
  that leaves Codex's tree, and what they find goes through the sweep's refusals above (the
  floor and the protected chains; what they leave out is listed in `procs.json`'s
  `tag_refused`). Codex itself and what is recorded already are not screened again.
  - Linux: the runner makes itself a child subreaper (`prctl(PR_SET_CHILD_SUBREAPER)`) before
    it starts Codex, so a process whose parent exits below it is re-parented to the runner,
    not to init, whatever its environment or session. A failure to become one is a line in
    `runner.err` and nothing more. The runner does not reap the orphans it adopts: each that
    exits stays a zombie until the runner exits, which no stop minds (a zombie counts as
    gone), while a wait on any child could take Codex's own exit status, which the runner
    needs (ruling S1-R31).
  - Both systems: every snapshot of the runner also walks the runner's own tree, leaving out
    the runner and Codex. On Linux that finds what the subreaper re-parents. On macOS, which
    has no subreaper, an orphan goes to `launchd`, so this walk finds nothing that the walk of
    Codex's tree does not, and costs one more read of the process table per snapshot.
  - Both systems: a session sweep. Codex leads a session of its own, numbered with its pid.
    Every snapshot (while the runner watches, and in every stop) also takes the live processes
    of that session, while Codex is alive and after it exits, so a shell that left the tree but
    not the session is found even where its environment cannot be read (the macOS gap below).
    Linux reads field 6 of each `/proc/<pid>/stat`. macOS has no session-listing sysctl
    (`kern.proc.session` is absent: looking it up fails with `ENOENT` on macOS 27.2.1, while
    `kern.proc.pgrp` and the others resolve), so leadhand reads the process table and asks each
    process's session with `getsid(2)` (ruling S1-R29). That is enough: `getsid` answers for
    any process, root's and other users' included (observed outside the sandbox on every
    process of a Mac); a process that exits between the two reads (`ESRCH`) is skipped, and
    any other failure makes the listing unreadable; a pid reused between them is recorded with
    the start time the table read, which names no live process, so nothing is ever signalled
    under it.
  - The session's number is safe to sweep only while it is still Codex's session: the system
    gives it to no other process or session while any process is in Codex's, but can once none
    is. The runner observes Codex's exit without reaping it and keeps that owned pid reserved
    through cleanup. A tracker loaded later (a cancel, or the stop of strays after a relaunch)
    must prove each listing from Codex or another recorded process in that listing, matching
    both pid and start time. After the listing, its current session membership is checked
    before revalidating that identity as alive. A previous proof alone
    never authorizes a new listing, even if no empty interval was seen. Once
    two looks in a row find no live process in it, it is never swept again (rulings S1-R30,
    S1-R32: one empty listing alone may have missed a child its last process started while
    the listing was read). The runner reaps its child once cleanup ends, preserving the
    observed exit status (ruling S1-R39, superseding S1-R33). A loaded tracker that loses
    proof of a previously followed nonempty session records no new targets and cannot
    confirm a stop until a later listing supplies proof or two empty listings finish it.
    A recorded identity found in a listing but gone, moved to another session, or unreadable
    at the subsequent check leaves the stop unconfirmed, even on the first listing. That
    uncertainty persists through unmatched, unreadable and first-empty listings until fresh
    proof or two consecutive readable empty listings; it never authorizes new targets.
  - A session listing that cannot be read, or chains these finds need and cannot be read,
    keeps a stop from being confirmed, as for the tag sweep. So does a table that does not
    read leadhand's own process back, for all three finders (the walk, the tag sweep and the
    session sweep); and a tag sweep whose table cannot be read is never confirmed, even when
    the environment reader's self-check fails too.
- The thread ID is in `thread.started.thread_id`. `codex exec` accepts options before or
  after `resume` and after the thread ID, and `-m` and `-c` are accepted with `resume`.
  Resumed turns ran on the requested model and effort, which were also the thread's original
  ones; every resume passed the same `-m`/`-c` as the first run. Whether resume honours a
  different `-m`/`-c` is untested. Decision:
  `codex_argv` for a resume is
  `codex exec <the same options as the first run> resume <thread id> -`, prompt on stdin.
- Codex's `workspace-write` sandbox keeps the repository's Git directory read-only, even when
  that directory is passed with `--add-dir`. In an end-to-end run a Codex implementer wrote
  and tested its change, but `git commit` failed with "Operation not permitted" creating the
  worktree's `index.lock`, so it reported `Status: BLOCKED` (environment). Decision:
  - Codex workers never commit. 0.3.0's Codex prompt overrode the worker contract's commit
    rule: leave the changes in the working tree and list the changed files in the report.
    From 0.4.0 no worker commits, Claude's or Codex's (E1): the one worker contract the agent
    files carry, and so the Codex prompt, says to leave the changes in the working tree and
    never stage, commit, change branches or worktrees, or run Git that writes, so the Codex
    prompt adds nothing to it. leadhand commits a Claude worker's work at its handback.
  - The runner, which runs outside Codex's sandbox, commits the work once Codex is confirmed
    stopped and before it writes the result. This applies to implementer-side dispatches
    (implement, fix, continue, answer, final fix), whatever the final status, so partial work
    survives.
  - The runner commits only when the workspace is on the expected branch and no Git
    operation is in progress. Before it launches Codex it records the untracked files Git
    does not ignore; it then stages every tracked change and only the untracked files that
    appeared during the dispatch, so another worker's leftovers are never swept in, and
    `.gitignore` and `info/exclude` keep the `.leadhand/` scratch folder out. It never
    commits a gitlink (a nested repository or submodule pointer): such an entry is unstaged
    and named in `result.json` (`gitlinks_skipped`). Then an unsigned commit with hooks
    off. The message is `<kind> card <n>: <summary>`, with a
    `Leadhand-Dispatch: <dispatch id>` trailer.
  - The runner records a commit intent first. After a restart, a HEAD that already carries
    the trailer is not committed again. The commit's SHA is in `result.json` (`committed`).
  - Integrating a card (a rebase) needs Git writes too. An integrate attempt always runs on
    the role's Claude route; without Claude installed the card is parked with "integration
    needs a Claude worker". From 0.4.0 the Git writes are leadhand's: when the rebase
    conflicts, leadhand writes the merge into the checkout itself, the integrate worker
    resolves it in the files and runs no Git, and leadhand makes the one commit
    (`docs/cli-contract.md`, section 8, "A conflicting card's integration").

## The prompts' contracts (0.4.0)

From 0.4.0 leadhand commits every worker's work (E1), so the agent files, the briefs and the
run skill say what 0.3.0's didn't. `tests/plugin_files.rs` and `tests/briefs.rs` pin each;
the supervisor's `tools:` list and the run skill's commands are checked against the guard's
constants by the unit tests in `src/guard/rules.rs`.

- **One worker contract, for Claude and Codex.** A worker edits the files and writes its
  report, and never stages, commits, changes branches or worktrees, or runs Git that writes;
  Git that only reads is allowed, unless its brief forbids it. 0.3.0's contract told a worker to commit on the card branch
  (its Codex prompt overrode that) and let a brief name a commit to rebase the card branch
  onto; neither is left. A worker lets what it started finish before it replies. READY is
  provisional until leadhand has committed the work and recorded the result, and the
  report's `## Commits` decides nothing: it lists only commits the brief names, or says that
  leadhand commits the changed files, which a new `## Changed files` section lists. The
  report's first line and status words are as before.
- **The briefs.** The implement, fix, answer, continue and final-fix briefs say to leave the
  changes in the working tree for leadhand to commit; the final-fix brief's `- Commit on:` line
  reads `- Work on:`. The integrate brief, and an answer or continue brief whose origin is an
  integration, forbid every Git command, one that only reads included (`git status` can write
  the index), and give the `## Resolutions` syntax from one source,
  `templates/resolutions.md`, which is `parse_resolutions`'s doc word for word.
- **The reviewer** runs nothing at the base itself and adds no worktree: 0.3.0's reviewer could
  confirm missing failing-before evidence in a throwaway worktree, and now that evidence's
  absence is a finding. Where a brief gives leadhand's evidence for the base, it reads that;
  no review brief does yet, as the evidence gate runs after the final review.
- **The verifier** copies a test the base lacks into the registered base worktree the
  evidence brief names with Bash (`cp`), and writes nothing else there (D24): the session's
  `allowWrite` keeps that worktree writable until 0.6.0's evidence tree replaces it.
- **The workers' tools.** The implementer's `tools:` list is `Read, Edit, Write, Bash`, and
  the reviewer's, the verifier's and the scout's is `Read, Bash`: Grep and Glob, which the run
  guard refuses to every worker (`worker.tool`), are no longer offered. A worker searches with Bash.
  An unguarded launch also starts workers without either search tool.
- **The supervisor** has the `tools:` list above. `record result` is the handback, where
  leadhand commits, and the supervisor waits for it; a worker's reply, a finished Agent call
  or a TaskStop is never the commit nor proof that the worker stopped. A dispatch blocked
  (environment) ends the run with the operator's `acknowledge` command, which the supervisor
  prints and never runs.

## Writer coverage for Claude workers (0.4.0)

From the live re-probes with Claude Code 2.1.341 and 2.1.346 on macOS, and from asking the
sandbox of macOS 27.2.1 about processes directly.

Before leadhand commits a Claude worker's work it accounts for every process the worker's Bash
calls started, wherever each one moved (`quiesce::account`). That takes a mechanism that holds
them all, which a launch has or lacks by its mode and platform (`quiesce::coverage::for_mode`):

| Launch | Mechanism |
|---|---|
| macOS, guarded | The sandbox's profile, once the launch's two folders are recorded (`guard/sandbox/<launch>.json`): the launcher records them when it has proved them by the launch probe's own call while it ran |
| macOS, unguarded | None |
| Linux, guarded or unguarded | None yet |

- Decision (2026-12-12): where a launch has no mechanism by rule (every unguarded launch on
  macOS, and every launch on Linux), the missing mechanism is a named limit, not a block. No
  such launch keeps a census today: an unguarded launch carries no hook to write one, and a
  guarded launch is refused on Linux. At a live handback leadhand stops what the tag sweep
  finds, and then commits: the processes outside the session's process tree whose environment
  it can read and that carry the run's `LEADHAND_RUN_DIR`, started no earlier than the
  dispatch was issued (when its environment reader fails its self-check, it finds none). A
  transcript or a census line it can't read, a Bash call with no result, and a process still
  alive after the stop block the handback as before, with nothing staged or committed. The
  limit: five kinds of process are neither stopped nor counted, and can still be writing after
  the commit: one the worker left running inside the session's tree (a background command's
  shell, say); one outside it whose environment the sweep can't read (a macOS system shell,
  such as `/bin/sh`); one that dropped the variable; one that runs leadhand's own binary, which
  the sweep takes for the supervisor's CLI call (D4); and one started after the sweep's one
  look at the process table (a child a stopped process starts as it ends, say). Recovery after
  a crash still blocks the dispatch. Leadhand's guarantee that no process of the worker's is writing when
  its work is committed holds for guarded launches only.
- A guarded launch on macOS whose folders are not recorded was promised the sandbox and has
  no mechanism: each Claude worker's handback in it is blocked, with nothing staged or
  committed, named "the launch's sandbox folders are not recorded".
- macOS, unguarded: a call there can run outside the sandbox (the sandbox off, a command the
  operator's settings exclude from it, a call that asks to) and leave a process no sandbox
  marks, and nothing records which calls did. The tag sweep can't stand in: it can't read the
  environment of a platform shell.
- Linux: no live run has been observed there (below). The launcher as a child subreaper is
  the candidate, and is not built.

What was observed of the sandbox on macOS:

- Under the guarded settings, asking the sandbox about each process found every process a
  worker's calls left: at the handback, and after a SIGKILL of `claude` between calls, during
  a foreground call and during a background call. Among them were ones that had started a
  session of their own, had been orphaned, or had left their call's tree after the call's last
  record, which the census alone missed. No process of anything else on the machine was taken.
  The re-probe asked whether a process may write the run's workspace and is refused a control
  folder; its workspace was in a folder no other session could write.
- A process Claude Code starts for a Bash call is in the session's sandbox before the call's
  command runs. Every process started from there is in it from its start, and stays in it
  whatever process group, session or parent it moves to. `claude` itself, its helpers and a
  plain leadhand CLI call, which the launcher's settings exclude, are in no sandbox.
- libSystem's `sandbox_check(pid, operation, filter, …)` answers about any process, another
  user's included, and from inside a sandbox too: with no operation, whether the process is
  in a sandbox; with `file-write-data`, a path filter and the no-report flag, whether its
  sandbox lets it write that path. It follows a symbolic link in the path. Where a sandbox
  grants a folder, the folder itself reads as one the process may write, and the folder it is
  in as one it may not.
- A process that has begun to exit is still listed as running (`sysctl` `kern.proc.pid`) for
  up to some milliseconds, while `sandbox_check` already answers for it as for a process that
  is gone: in a sandbox, and refused every path. The table's `p_flag` has `P_WEXIT` set from
  the start of the exit. Over 5,000 exits no wrong answer came about a process whose
  `P_WEXIT` was clear when read after the question; over 3,000 calls of `exec` none came about
  a process that ran, and its start time stayed as it was; and over 4,000 starts the sandbox
  answered rightly whenever the table already showed the process.
- `proc_listallpids` lists every pid as of one moment, inside a sandbox too: the kernel copies
  them while it holds the lock on its list of processes. A read of the whole table (`sysctl`
  `kern.proc.all`) takes the pids at one moment and reads each process afterwards, and leaves
  out, with no error, one that has exited and been reaped in between. So a process that starts
  another and exits could keep what it started out of such a read, which would not show that
  anything was missing. (The listing was observed; why it is of one moment, and the omission,
  are from the kernel's source.)

Decisions (`quiesce::coverage`):

- Which processes are a launch's. Each guarded launch on macOS has two folders, side by side
  in a folder of the launch's own that no one may write: one that the launch's settings grant
  to the sandbox, and a control that nothing grants or denies. The launcher makes them before
  `claude` starts (`docs/cli-contract.md`, section 11). A process is the launch's when the
  sandbox says that it is in a sandbox, may write the first and may not write the second. So:
  - a process in no sandbox, the operator's own included, is never a launch's;
  - a process of another Claude Code session, wherever it was started, or of another guarded
    launch, is not granted the first folder, which only this launch's settings name. A session
    started in the same repository may write the run's workspace, so the workspace is not
    what is asked about;
  - a process whose sandbox grants a folder above both, as a session started in the operator's
    home folder does, may write the control too.
- Recording them. A launch's folders are recorded only with a proof
  (`quiesce::coverage::prove`): the live sandbox is asked about a running process that the
  launcher names as a sandboxed call of the launch, and the rule holds that very process as
  the launch's. Seeing such a call write into the first folder and be refused the second does
  not show as much. The rule asks about the folder itself, and a sandbox could grant what is
  in a folder without the folder: every process of such a launch would be taken for
  another's, and a handback could pass with processes of the worker's still running. The
  launcher asks for the proof about the launch probe's own call while it runs, and the probe
  makes those two checks by effect as well (`docs/cli-contract.md`, section 8, "The launch
  verdict").
- An answer counts only when the table shows the process running afterwards, with the same
  start time and `P_WEXIT` clear (`sys::proc_life`). Anything else is no answer.
- Finding them. The pids are listed as of one moment, and the sandbox is asked about each
  one's process. A pid that names no process any more, a process first seen exiting, and one
  that gave no answer may each have started a process that the list doesn't show, so the pids
  are listed again, up to 256 times. A listing in which nothing of the kind turned up shows
  every process of the launch's that ran when it was made.
- Never a pass. The handback is blocked, and nothing is signalled, when the launch's folders
  are not as they were made, when leadhand itself runs in a sandbox (it can then vouch for
  nothing the sandbox says), when the table can't be read, and when no listing held still. It
  also withholds all signals and blocks when two successive listings cannot classify a
  running process or when the profile cannot confirm a live census entry. A signal to a
  different group leader could otherwise reach the disputed process.
- What the mechanism holds, leadhand stops when it started no earlier than the dispatch was
  issued, and leaves alone when it started before. A live census entry that predates the
  dispatch, or whose start cannot be compared with it under session coverage, blocks the
  handback before any signals. A Bash call of the supervisor's that runs
  in the sandbox has the launch's profile as a worker's has, and is held alike; its plain
  leadhand CLI calls are not.

Not covered by any mechanism:

- A process another service starts on the worker's behalf (`launchd`, `systemd`, a daemon it
  asks to): it is no descendant of any call, and is in no sandbox of the launch's (Plan 2's
  1.14).
- A shell still to start or a Write or Edit inside Claude Code. At a live guarded handback,
  leadhand also checks the launch's census for outstanding writers, including the
  supervisor's reply Write. Even `record result --stopped` blocks the dispatch if a writer
  has no matching end. The hook cannot admit another call while the guarded handback holds
  the state lock, from reading the dispatch through recording the result. After handback,
  the run still relies on the worker having ended.
- A call of a worker's that runs outside the launch's sandbox. The sandbox's profile is a
  mechanism only where every such call runs in it, which is why an unguarded launch has none.
- A session whose own settings grant a launch's first folder by name: its processes would be
  taken for the launch's. Nothing but the launcher names that folder.

Not established: the rule under a real guarded launch. One test asks the live sandbox about
real processes under real profiles side by side: with the system's `sandbox-exec` it puts a
process under a profile it writes for a launch, for another launch, for a session started in
the same repository and for one that may write a folder above the launch's, beside a process
in no sandbox. Its profiles are its own, not Claude Code's. The other tests make the sandbox's
answers up, or ask about processes in no sandbox or in the one sandbox the test itself runs
in. No sandbox lets another be started inside it, so an ordinary run leaves that one test
ignored, and CI's macOS job runs it by name. By hand, outside any sandbox:
`cargo test --locked --features testing --lib -- --ignored --exact quiesce::coverage::tests::the_real_sandbox_tells_a_launchs_processes_from_every_other_sessions`

## Limits

Tested with Claude Code 2.1.322 and codex-cli 0.167.0 on macOS.

Claude workers:

- `maxTurns` in a subagent's frontmatter is a hard cap: with `maxTurns: 2` the worker made
  exactly two assistant turns. The stop is not an error (notification `status` is
  `completed`); it is marked only in text — the result begins "NOTE: this agent stopped at
  its 2-turn limit before finishing" and the notification summary says "stopped at its
  2-turn limit (partial result; ...)". The agent can be continued with SendMessage.
  Decision: the worker status is `SPENT` when the dispatcher recognises the
  `stopped at its <N>-turn limit` text, otherwise `BLOCKED` (the no-status-line rule, raw
  reply kept).
- The Agent tool has no per-dispatch turn limit, so a Claude worker always stops at its agent
  file's `maxTurns` (implementer 150, reviewer 60, verifier 40, scout 30; `implementer_hard`
  uses the implementer agent, `reviewer_hard` and `final_reviewer` the reviewer agent, and
  each shares its base role's `[limits]` entry). Decision: `limits.<role>.steps` is enforced
  for Codex workers only, and `leadhand check` and `leadhand start` refuse a value that
  differs from the agent file's `maxTurns` when any role using that entry has a Claude
  route: "not supported in this version: limits.<role>.steps = N (Claude workers use the
  agent file's maxTurns = M)". The presets' values match. `minutes` applies to both vendors.
- Per-dispatch Agent `model` and `effort` override the subagent's frontmatter (a haiku/low
  worker dispatched with `model: "sonnet"`, `effort: "medium"` ran as sonnet at medium).
  Decision: the dispatcher sets model and effort on every Agent call.
- `autoCompactWindow`: unverified. The check did not reach the window (the Read tool refuses
  reads over 25,000 tokens, so context stayed under 8K). Leadhand does not rely on it.

Codex workers (`codex exec --json`):

- Event types: `thread.started`, `turn.started`, `item.started`, `item.completed`,
  `turn.completed`. Shell commands complete as `command_execution` items (`command`,
  `aggregated_output`, `exit_code`, `status`); edits as `file_change` items (`changes` with
  `path` and `kind`, `status`). Decision:
  the step items are `command_execution` and `file_change` (`dispatch::STEP_ITEM_TYPES`),
  counted on `item.completed`.
  A sanitized recorded stream is in `tests/fixtures/codex-exec-stream.jsonl`.
- `turn.completed.usage` fields: `input_tokens`, `cached_input_tokens`,
  `cache_write_input_tokens`, `output_tokens`, `reasoning_output_tokens`.
- Step stop: SIGINT to Codex's process group (Codex started in its own group) ends it in
  well under a second with exit code 1 and no `turn.completed`, so the interrupted turn has
  no usage record in the stream. SIGTERM after 5 s remains the fallback.
  `codex exec [options] resume <thread id> -` continues the same thread afterwards.
- `--strict-config` rejects unknown `-c` keys and accepts
  `model_auto_compact_token_limit`. No compaction was observed (the check never exceeded the
  limit), so Codex context control is unverified; leadhand may set the key but does not rely
  on it.
- `-c sandbox_workspace_write.network_access=false` overrides a user config that enables
  network access (the worker's `curl` failed to resolve the host). Decision: the dispatcher
  always passes it.
- Worker environment: with Codex's default `shell_environment_policy`, process-environment
  variables reached the shell, including names containing `KEY` and `TOKEN`; with
  `inherit = "core"` (a setting users do use) none of them did. Values given with
  `-c shell_environment_policy.set.<NAME>=<value>` reached the shell under both policies and
  override a same-named process variable. Decision: the dispatcher delivers worker
  variables through `shell_environment_policy.set`. Under the default policy, other
  variables from the launching environment (for example `SSH_AUTH_SOCK`) also reach the
  worker shell.
- Push and `gh` blocking confirmed inside a real Codex shell (a worker started by the real
  dispatcher, with a host control showing the same pushes succeed outside Codex): `git push`
  to an `ssh://` remote, an SCP-style remote and a remote with an explicit `pushurl` all
  failed with exit 128 ("Could not read from remote repository") before any SSH process ran
  (`GIT_SSH_COMMAND=false`), and `gh auth status` exited 1 ("not logged into any GitHub
  hosts") with `GH_CONFIG_DIR` set to the per-dispatch empty folder. Nothing reached any
  target remote.
- `GIT_CONFIG_COUNT=1`, `GIT_CONFIG_KEY_0=credential.helper`, `GIT_CONFIG_VALUE_0=` adds an
  empty `credential.helper` entry after the user's helpers, which resets Git's helper list.

Known limits of the Codex worker environment. Leadhand removes the token variables, the SSH
agent socket and the askpass variables, resets `credential.helper` and `core.askPass`, points
`gh` at an empty config folder and makes SSH fail. Credentials that reach Git by other paths
are not blocked:

- `~/.netrc` (or `_netrc`): Git's HTTP layer reads it for matching hosts.
- `http.extraHeader` (or `http.<url>.extraHeader`) in the user's Git config, for example an
  `Authorization` header.
- Remote URLs that embed a token (`https://<token>@host/...`) in the repository's config.
- The Git directory: leadhand passes the repository's common Git directory to Codex with
  `--add-dir`, but in the observed version Codex's sandbox keeps it read-only anyway (see
  the runtime findings above), so a worker cannot commit there. Should a Codex version let
  it write there, a worker could plant hooks or config. Leadhand's own Git calls (the
  engine's, and the runner's commits) run with `core.hooksPath=/dev/null`,
  `core.fsmonitor=false`, `diff.ignoreSubmodules=all` and `GIT_LFS_SKIP_SMUDGE=1`, so no
  hook, fsmonitor command, git-lfs fetch or nested repository's setting runs in them; the
  operator's own Git commands in the repository are not protected.
- Tokens for other hosts: only the GitHub token variables are removed. Others, such as
  `GITLAB_TOKEN`, `BITBUCKET_TOKEN` or a cloud provider's credentials, pass through to
  the Codex worker unchanged.
- A push to a local path needs no credentials and still works.

## Git checks in an attended run (0.3.0)

What 0.3.0 checks of the repository for an ordinary attended run. `docs/cli-contract.md`
gives the exact files, errors and events.

- **Git version.** Leadhand needs Git 2.46 or later. Below 2.39 no run starts: leadhand reads
  a branch with `symbolic-ref --no-recurse` before it makes, cuts, fast-forwards, rebases or
  restores it, and `start` stops with Git's error for the unknown option when it makes the
  run's worktree. From 2.39 to 2.45 only removing a symbolic ref a worker left
  (`update-ref --stdin` with `symref-delete`) fails, stopping with Git's error.
- **Registered worktrees.** An attended run can continue across CLI invocations in its
  registered checkout. Leadhand records the main Git directory and each linked worktree's
  admin directory at setup. If the checkout's Git entry or either of its admin pointers
  changes, commands acting on the run refuse the checkout. Use `start --new` to keep the
  affected checkout and start a fresh run if a registered Git entry was lost or an older run
  lacks its Git registration.
- **A remount ends a run.** The identity recorded for each of those entries includes its
  device number. Remounting the volume the repository is on, or a reboot that numbers it
  again (removable, network or btrfs volumes, some Linux setups), makes every later command
  that acts on the run refuse it with `registered filesystem identity changed`;
  `start --new` starts a fresh run.
- **The rest of the repository.** Before each Git call in a registered checkout, leadhand
  checks every linked worktree of the repository too, and a Git call in the main tree checks
  the main `.git` as well. Each of these refuses every run of the repository, and
  `start --new` as well, naming the path, until it is fixed or removed: a linked worktree that
  isn't the run's whose `.git` file or admin pointers disagree; an entry in `.git/worktrees`
  that isn't a folder (a Finder `.DS_Store`, say); a linked admin folder whose `gitdir` doesn't
  name a `.git` entry, or has no trailing newline; and a main `.git` that is a symlink. A
  linked worktree whose checkout is gone is fine.
- **Per-worktree config.** `check`, `start` and every launch refuse a repository with
  `extensions.worktreeConfig` turned on. `git sparse-checkout set` turns it on, and
  `git sparse-checkout disable` leaves it on. The fix `check` and `start` print,
  `git -C <repo> config --unset extensions.worktreeConfig`, turns per-worktree config off for
  every worktree of the repository, the operator's other worktrees included.
- **The run's copy of its commits.** `start` makes a bare repository of the run's own
  at `<git common dir>/leadhand/<run id>`, holding the base, and takes each commit the run
  reads into it by the ID the run recorded. Every diff, merge base and ancestry leadhand reads
  for reviews, gates and integration comes from it, not from the shared repository's refs. A
  run whose copy is missing when a step needs it ends `failed`, naming the missing copy. The
  copy is removed when the run ends complete, failed or cancelled. A blocked run keeps it to
  resume with, and so does a run that ends incomplete without being cancelled, or any run while
  a dispatch waits for the operator's acknowledgment, which needs it, or while an integration
  waits for the operator's acknowledgment of its tree, which is computed in it. Once a run has
  ended other than blocked, every such dispatch is acknowledged and no integration waits,
  deleting `<git common dir>/leadhand/<run id>` by hand is safe. In a
  partial clone (`git clone --filter=…`) that lacks some of the base commit's files, one cloned
  with `--no-checkout` say, `start` fails with `the repository's objects no longer match their
  IDs`: the copy takes the base from the repository, whose upload-pack fetches no missing
  object for it (Git 2.45.0 and the May 2024 security releases on). From 0.4.0 the copy's
  `config` has `fetch.bundleURI` and `core.alternateRefsCommand` set empty, and every Git call
  on the copy passes both empty with `-c`, so no fetch into it fetches a bundle first or runs
  an alternate-refs command, whatever its `config` says later.
- **Alternate object stores (0.4.0).** Every Git call leadhand makes drops an inherited
  `GIT_ALTERNATE_OBJECT_DIRECTORIES`, in the run's worktree and the shared repository as well
  as in the copy, so no store named there lends a call its objects.
- **Replacement refs.** Leadhand's own Git calls ignore replacement refs (`refs/replace/`).
  Codex and its tool shells get `GIT_NO_REPLACE_OBJECTS=1` too, so a Codex worker's Git
  commands ignore them unless the worker unsets it. `start` records the replacement refs
  present at that time in `run.json` (`replace_refs`), a record only. From 0.4.0 a replacement
  ref is a ref outside the run like any other (below): one a step adds, points elsewhere,
  removes or makes symbolic is kept as found and named, never put back or removed. As
  leadhand's own reads ignore it, one kept changes nothing leadhand reads. 0.3.0 removed or put
  back such a ref, and removed a symbolic one at the first handback; that is retired.
- **Symbolic refs.** Leadhand never creates, moves or deletes a ref through a symbolic ref. A
  symbolic ref where leadhand is about to write one (the refs `docs/cli-contract.md`'s
  section 7 lists, among them a check's own branch at its handback) stops the step with an
  error naming it and the ref it points to; nothing is written. The error says what to do:
  for a branch the run recorded a tip for, the `git update-ref --no-deref` command that makes
  it a branch again at that tip; for any other ref, to remove it by hand. Once a check's own
  branch is a branch again, its handback compares as for any other, so nothing is voided
  unless something else changed.
- **A ref leadhand can't read.** A ref Git lists under `refs/replace/` or among the run's own
  refs but can't read, or a symbolic one whose target isn't a valid ref name, stops `start`
  (for one under `refs/replace/`) and `next` at each later handback (and, for the run's own
  refs, before a check is dispatched), with an error naming it (or the folder it is in). From
  0.4.0 a dispatch records every ref outside the run when it is issued and compares them at
  its handback, so a symbolic ref anywhere in the repository whose target isn't a valid ref
  name stops `next` too, both when a dispatch is issued and at its handback. The operator
  removes or repairs it.
- **Instruction files.** A run that changes a file agents or tools take instructions from
  (`CLAUDE.md`, `CLAUDE.local.md`, `AGENTS.md`, `.mcp.json`, `.leadhand.toml`,
  `.gitattributes`, `.lfsconfig` or `.gitmodules` in any folder, or a `.claude` or `.codex`
  entry or anything under it) requires the security gate, and the report names the file.
- **Refs outside the run.** `start` records every ref outside the run's own
  (`refs-at-start.json`). `status` and `report` list each one that moved, appeared or went
  during the run. They name no writer and revert nothing. From 0.4.0 each dispatch also
  records them when it is issued (`dispatches/<dispatch id>/refs.json`), and its handback
  compares them with that record. These refs (a replacement ref, the stash, a branch or tag
  that isn't the run's, another run's) are shared by every worktree of the repository, so
  any may be the operator's: leadhand never moves one back. In an unguarded run one that
  changed during the attempt is kept exactly as found, named in the `violation` event
  (`shared_refs`), and voids the attempt, which counts toward the cap like any other
  violation, since the worker may have put part of its work there. So the operator's own
  stash, branch or tag made while a worker runs costs that attempt, never the ref. Four
  namespaces are exempt, by the ref's name alone: `refs/remotes/`, `refs/prefetch/` (where
  Git's background maintenance, its `prefetch` task, fetches), and another run's
  `refs/heads/leadhand/` and `refs/leadhand/` refs. No honest worker puts its work there,
  and fetches (an editor's, cron's or `git maintenance`'s) and other runs move them while a
  worker runs, so a change there is kept as found and listed by `status` and `report`, and
  voids nothing; a `violation` that something else records for the attempt names it too,
  and a cap's reason never does. The branch exemption is the literal `refs/heads/leadhand/`
  namespace, as the owner ruled, whatever `run.branch_prefix` says: another run configured
  with a different prefix still voids this run's attempts, and an operator's own branches
  under `leadhand/` are exempt. In a guarded run a worker can't write them, so a change is
  only listed by `status` and `report`, and voids nothing. What leadhand puts back is only
  what the run owns: its branch, its card branches and `refs/leadhand/<run id>/`, each first
  kept on a ref of the run's. A handback whose record is missing or unreadable stops `next`,
  naming it.
- **The evidence reset.** Each reset of the evidence base worktree cleans it with
  `git clean -f -f -d -x`, so untracked files, ignored files and nested repositories in it are
  removed, not only tracked changes.
- **A tree that isn't its commit's checkout (H4, 0.4.0).** A file Git reads as unchanged can
  still differ from what the commit checks out: line endings rewritten with the index's stat
  refreshed, or a checkout made through attributes from outside the commit (the repository's
  `info/attributes`, say). Leadhand compares the tree with a checkout of the commit made from
  the run's copy, under the commit's own `.gitattributes` and none of the copy's settings, and
  puts each path that differs back from the copy. A Git LFS file matches as its pointer or as
  the object the pointer names (content fetched with `git lfs pull`, checked by its size and
  SHA-256):
  - when a check hands the workspace back, or an evidence worker the base worktree: the
    attempt is void, as for any other change, and the violation lists the paths
    (`copy_differs`);
  - before a check is given the workspace, after each evidence reset (the base worktree
    compared whole, ignored files included), when a card's or a fix wave's tip is accepted,
    and when the outcome's head is recorded: recorded as `violation{by: unattributed}`, which
    voids nothing.

  A path Git shows as changed is left to the rules above, and a tree whose HEAD names another
  commit isn't compared at those points, except before a check and after each evidence reset:
  there a HEAD off the commit the check examines (the tip, or the base) stops `next` with an
  error, and no check is given the tree. A path that still differs after it is put back stops
  `next` with an error naming it. The check is the same in every run mode.
- **A command typed in a worktree.** A command that takes its repository or run from the
  current directory doesn't trust the worktree it is typed in. Under a `.worktrees` folder it
  runs no Git there and takes the folder's parent, which must be a main working tree, as the
  repository. The run is one under that repository's `<docs_dir>/runs` whose worktree holds
  the current directory, and the worktree's own run record only chooses among those
  (`docs/cli-contract.md`, section 1).
- **A conflict 0.3.0 recorded (0.4.0).** 0.3.0 had the integrate worker rebase a conflicting
  card itself; 0.4.0 records the integration and writes the merge into the checkout
  (`docs/cli-contract.md`, section 8). A run 0.3.0 recorded can hold a `conflict` with no
  integration record, and a relaunch by 0.4.0 takes it up in one of two ways. When no integrate
  was dispatched for the conflict, the integration is recorded and its replay written at the
  relaunch, from the run tip the conflict names and the tip the run records for the card, and
  the integrate dispatched is 0.4.0's. When an integrate dispatch is recorded for it, one whose
  worker was told to rebase, that dispatch and every answer and continuation of it keep 0.3.0's
  rules: leadhand commits nothing at their handbacks, and a `READY` is accepted only when the
  card branch sits on the run tip with none of the card's work dropped, as 0.3.0 checked it.
  The next `integrate` requested for the card after that (another attempt, or the same step
  issued again after a violation or the operator's acknowledgment) is 0.4.0's: the integration
  is recorded then, from the tip the run records for the card, which the card branch must be
  at.
- **An integration where the repository's attributes change what is staged (0.4.0).** The
  replay writes the merge's bytes into the checkout as Git's tree holds them, with no smudge
  filter and no line-ending conversion, and leadhand computes the tree it would commit from
  the checkout's bytes as they are. An integration is committed only when Git's own staging of
  the paths it admitted gives that same tree. Where the repository's attributes change what is
  staged for a replayed or resolved path (a clean filter, or a `text` or `eol` conversion of a
  file whose line endings it would rewrite), the two trees differ and nothing is committed: the
  integration stays open with `error` naming both trees, each attempt that reports `READY` is
  followed by the next one up the ladder, and at the ladder's end the card is parked. An ignore
  rule changes nothing here: the paths an integration admitted are staged whether or not one
  matches them.
- **Older runs.** A run started by a leadhand before 0.3.0 records no Git paths and can't be
  continued: `run`, `launch-line` and `next` refuse it with the `start --new` command that
  starts a new run of its deck. `status` and `report` still read it. To retire one that was
  unfinished at the upgrade (it can never end, and commands that choose a run themselves keep
  counting it as unfinished), move its run folder out of `<docs_dir>/runs`: those commands
  look for runs only there, and its branch and worktree stay where they are, so a new run of
  its deck takes a branch and a worktree of its own.

Claude and Codex keep their dispatch and result contracts in both modes. A guarded run takes
Claude routes only ("The launch's refusals", above); what each mode holds is under "What the
run guard holds, and what it doesn't", below.

## Security

The supervisor runs the leadhand CLI outside Claude Code's sandbox (the `"<cli> *"`
exclusion). In an unguarded run any Claude worker of the session can run it too; in a guarded
run the hook refuses a worker's command that names it, and inside the run every command but
`version`, `guard`, `check`, `route` and a runner `dispatch` started acts only on a call the
hook approved ("What the run guard holds, and what it doesn't", below). `guard` and `version`
have no caller check: a worker's call of them rests on that refusal and on the exclusion
matching only the literal `<cli> *` ("The caller check's limits", below). What the
CLI checks in both modes:

- `dispatch`, `stop-dispatch` and `dispatch-runner` act only on one run. With
  `$LEADHAND_RUN_DIR` set (every command of a supervisor session, and every runner its
  `dispatch` starts), the run directory must be that one, and `$LEADHAND_RUN_ID`, when set, its
  run ID. Set but empty, it is refused. Without it (direct use from an operator's terminal), the run directory must hold a
  `run.json` with a run ID, and no live supervisor may own it: `holder.json`, when present,
  must name the same run ID and a supervisor that is no longer running (pid and start time;
  one the process table cannot tell about counts as running), because that supervisor's own
  commands carry the variable. Either way the run directory may
  not lie inside its own workspace or repository; the worker's `--cwd` must be the run's
  workspace or its evidence base worktree; the brief and report must resolve under
  `<cwd>/.leadhand/`; a worker folder must resolve to `<run>/workers/<dispatch id>` (no
  symlink out of the run); and the runner and its commit re-check the request.
- The runner always starts the `codex` found on `PATH`; `request.json` never names an
  executable.
- `record result --reply-file` reads only the dispatch's own reply file, never through a
  symlink.
- Scratch folders (L2): the engine writes a brief, and removes a stale report or reply file,
  only by walking `<workspace>/.leadhand/<card or run>/<dispatch id>/` from the workspace
  down without following a symlink, and acts relative to that folder. If a worker left a
  symlink or a file at any of those folders, `next` refuses with an error naming the path and
  writes or removes nothing; the run waits until the operator removes it and runs `next`
  again. A symlink named like the file itself is replaced or removed, never followed.
- `run` refuses a CLI or `--plugin-dir` inside the run's workspace. The Python reference's
  `start` also refused an in-place run of the repository that holds the CLI; the binary
  refuses every in-place run (deliberate change 1).
- The evidence base worktree is reset only when neither it nor a folder between the
  repository and it is a symlink, and only when it is the run's own: its admin dir carries the
  run's marker (written right after the run adds it), or, after a crash between the add and
  the marker, it is detached at the base commit with nothing in `status --ignored` and no
  assume-unchanged or skip-worktree entry. Any other
  worktree at that path is refused, never reset or cleaned. A Codex
  evidence worker gets it as a writable folder (`--add-dir`), on the same terms and only when
  it is a registered worktree of the repository; otherwise the runner refuses to start Codex.
  No other kind of dispatch gets it.
- An index entry a worker marks assume-unchanged or skip-worktree (which hides an edit from
  `status` and `diff`) is unmarked before every workspace check and every commit leadhand
  makes for a worker, so the edit counts: a check's is a violation (the result is void and
  the workspace restored), an implementer's is committed or kept as leftovers like any other;
  a sparse checkout a worker turns on is turned off again. Sparse checkouts are not supported
  in this version: `check`, `start` and every launch refuse a repository whose checkout is
  sparse (a worktree run's worktrees would inherit it). The Python reference also refused an
  in-place run while its checkout had such an entry; that check went with in-place runs
  (deliberate change 1).
- Leadhand's Git calls run with `GIT_LFS_SKIP_SMUDGE=1`, so git-lfs never fetches an object
  (from a URL a worker's `.lfsconfig` could choose). Files under LFS are pointer files in
  leadhand's own checkouts; the clean filter stays on, so checked-out LFS content does not
  read as modified and runner commits store LFS files as pointers. Checking out a run branch
  in your own checkout fetches with your settings: review changes to `.gitattributes` and
  `.lfsconfig` first.

## What the run guard holds, and what it doesn't

`run` launches a run guarded unless it is given `--unguarded` (`docs/cli-contract.md`,
section 11). A guarded launch is taken only on macOS, only when no worker role of the run can
resolve to Codex, by its routes, by an escalation or by a card's `Route:` pin, and only once
its checks pass ("The launch's refusals", above). An
unguarded launch is 0.3.0's, with everything that isn't containment. The guard has three
layers, and a launch probe:

- **Layer 1, the session's settings:** Claude Code's sandbox and permission rules, as
  `<run>/guard/settings.json` sets them ("The guarded session's settings", above).
- **Layer 2, the run guard's hook:** `leadhand guard`, which answers every tool call of the
  session before it runs (`docs/cli-contract.md`, section 1, "The run guard's hook").
- **Layer 3, the CLI's caller check** (`docs/cli-contract.md`, section 1, "The caller check").
- **The launch probe**, which shows layer 1's effect by trying each target at the launch
  ("What the launch probe covers", below).

### The protections

| Protection | Guarded: what holds it | What `--unguarded` gives up |
|---|---|---|
| The session's settings are leadhand's (1.2) | The launch: `--setting-sources ""`, `--strict-mcp-config`, the plugin by its folder, and one settings file with only the keys "The guarded session's settings" names carried from the operator's. Re-probe F9: neither a planted rule nor the project's `CLAUDE.md` reached a guarded worker or supervisor. | The operator's user, project and local settings, MCP servers and plugins load; the overlay adds the CLI's exclusion, and whether it merges with the operator's `excludedCommands` is not established. |
| No worker command runs outside the sandbox (1.2) | Layer 1: `sandbox.enabled`, `failIfUnavailable`, `allowUnsandboxedCommands: false`, the one exclusion `<cli> *`, `network.strictAllowlist`. Re-probe F4: a call with `dangerouslyDisableSandbox` ran sandboxed. | The operator's own sandbox settings, if any: a call runs outside it where they let it. |
| The trusted locations can't be written (1.1, 1.2): `<docs_dir>`, the repository but the workspace and the evidence base worktree, the workspace's Git entry, the whole common Git directory (the run's copy included), leadhand's binary and the plugin's folder, the operator's configuration of leadhand, Claude Code and Codex | Layer 1: `denyWrite` of the trusted list; `allowWrite` of the workspace, the evidence base worktree and the launch's granted folder, beside the temporary folders Claude Code's sandbox lets every command write ("What the trusted list rests on", above), none of which may hold a protected path. The launch probe shows it for its own call. Re-probe F6 (selection entry): all 13 protected attempts on a worktree's Git selection were refused. | Nothing of leadhand's stops a worker writing any of them, the run's state and its copy included. |
| Native file tools write only the workspace (1.2, 1.4) | Layer 1 applies `permissions.deny` to each protected path and sets `blockWritesOutsideWorkingDirectories`. Layer 2 confines a worker's Write and Edit to its workspace, excluding its Git entry (`worker.write.path`). Worker Bash may not overlap a worker's Read, Write or Edit or the supervisor's reply Write (`worker.bash.overlap`, `worker.file.alive`, `supervisor.write`). File calls also wait for surviving processes to exit, since a process could put a link on the path after the checks. See "Guard rules adjusted to real workers" and re-probe F6 native rows 1 and 2. | The operator's own permission rules. |
| Workers can't read `<run>/guard/` or the session's records (1.2, 1.6) | Layer 1 for Bash (`denyRead`); layer 2 for Read (`worker.read.denied`), and Grep and Glob refused to workers (`worker.tool`). | Nothing stops a worker reading the session's records, or a `<run>/guard/` an earlier guarded launch of the run left; an unguarded launch writes no guard folder, and its calls are given no stamps. |
| A worker uses only its agent's tools, and a Bash call the guard can read (1.4) | Claude Code (the agent file's `tools:`), and layer 2: a tool outside the list, an input key the guard doesn't know, a command naming the CLI, a push or `gh`, or a command it can't split is refused, each logged in `guard/denials.jsonl` and counted by `status`. A refused call voids nothing: it didn't happen. | The `tools:` lists only. |
| The supervisor does only what the run skill does (1.5) | Claude Code (its `tools:` list) and layer 2: plain CLI calls, the dispatches and resumes the engine issued, the reply file of an open dispatch, the run skill. | Its `tools:` list only. |
| The CLI acts inside a run only on a call the hook approved (1.6) | Layer 3, resting on layer 1: nothing a worker runs can write `<run>/guard/`, where the stamps are. `run`, `start` and `launch-line` are refused inside the run, and a runner goes on only once `dispatch` names it. `guard` and `version` have no caller check: a worker's call of them rests on layer 2's `worker.bash.cli` and on the exclusion matching only the literal `<cli> *` ("The caller check's limits"). | A worker can run any CLI step of its own run (`record`, `next`, `unpark`, `pause`, `cancel`) and pass its own gates (M6). `acknowledge` is refused inside any run, in both modes. |
| The launch is checked before the session starts (1.7) | The platform, the Codex routes, Claude Code's version, the managed policy and the login refuse a launch ("The launch's refusals"); the probe's verdict ends the run `blocked (environment)` before its first step when it fails. | The same checks are made and refuse nothing; `launched` records what a guarded launch would have refused, and the report names it. |
| No worker commits; leadhand commits only once no process of the worker's is writing (1.8, E1, D19) | Leadhand's handback, with the sandbox's profile as the mechanism that holds every process a worker's calls started ("Writer coverage for Claude workers"). Re-probe F6 lifetime (guarded). | Best effort: with no census, at a live handback leadhand stops only what the tag sweep finds, the processes outside the session's process tree whose environment it can read and that carry the run's `LEADHAND_RUN_DIR`, started no earlier than the dispatch was issued (when its environment reader fails its self-check, it finds none), then commits. Five kinds of process are neither stopped nor counted, and can still be writing after the commit: one the worker left running inside the session's tree (a background command's shell, say); one outside it whose environment the sweep can't read (a macOS system shell, such as `/bin/sh`); one that dropped the variable; one that runs leadhand's own binary, which the sweep takes for the supervisor's CLI call (D4); and one started after the sweep's one look at the process table (a child a stopped process starts as it ends, say). Recovery after a crash still blocks. |
| Git selection (1.8) | Leadhand's checks of the registered entries, in both modes ("Git checks in an attended run"), and layer 1, which keeps every worker off them. | The checks alone: a change is refused when found, never prevented. |
| Refs outside the run (C5) | Layer 1: a worker can't write them; a change is listed by `status` and `report`, and voids nothing. | A change during an attempt (outside the exempt namespaces) voids it, kept as found. |
| Replacement refs (1.8, D21) | Leadhand's Git calls ignore them, and `GIT_NO_REPLACE_OBJECTS=1` is in the session's environment; a changed one is kept as found and named, never put back. | The same, but the session's environment is the operator's: a Claude worker's Git reads them unless the operator's environment says otherwise. |
| No signing socket, no Unix socket (1.2, C37, C38) | The launch removes `SSH_AUTH_SOCK` and `GPG_AGENT_INFO` from the session's environment; no Unix-socket allowance is carried; Git's commit and tag signing are off. | The operator's environment and sandbox settings. |
| A tree a check reads is its commit's checkout (H4) | The same in both modes. | Nothing. |
| A command typed in a worktree finds the run without trusting it (1.9) | The same in both modes. | Nothing. |

### What the launch probe covers

At each guarded launch the probe tries every target as the session's sandbox lets a command
of the launch, and the launch's verdict passes only when each did what it must
(`docs/cli-contract.md`, section 8, "The launch verdict"):

- **Protected:** each path of leadhand's `denyWrite` that is there, with its kind. A link is
  tried as itself, never followed (macOS's `O_SYMLINK`); a write through a protected link
  rests on its target's own protection, either a protected entry (tried itself) or the
  sandbox's default outside every grant (which the control shows). Leadhand refuses the
  launch if a protected link points at a grant, an ancestor or a descendant, even if its
  destination is missing. A protected path that isn't there is covered by a protected folder
  that holds it, or by the main working tree or its `.worktrees/` when its first missing
  ancestor would be a new entry there; any other is stood for by an `absent` target, a create
  at its first missing ancestor (the path itself inside a grant). The sandbox-only control
  covers none.
- **Ungranted:** the main working tree's root and its `.worktrees/`.
- **The sandbox-only control:** a folder the settings neither grant nor deny, written by the
  launcher as the operator before `claude` starts.
- **Allowed:** the workspace, the evidence base worktree's folder and the launch's granted
  folder, each with five operations.

What it doesn't cover:

- **Every later call.** The launch proves the effect for the probe's own call, not for every
  call after it (design C).
- **Reads, the environment and sockets**, which are not in the probe's vocabulary; the
  operator's carried denials, which narrow and are not targets; and a scratch folder, which no
  grant names.
- **Linux**, where no launch has the sandbox-only control, so no verdict there ever passes; a
  guarded launch is refused on Linux before that ("The launch's refusals").
- Not observed under Claude Code's sandbox: whether it refuses the `O_SYMLINK` open of a
  protected link itself. Where it doesn't, the probe's open succeeds and the verdict blocks the
  launch, naming the target.

The probe's call waits up to 30 s for the launcher to prove the launch's sandbox folders by it
(`docs/cli-contract.md`, section 8, "The launch probe program").

### The caller check's limits

The caller check holds in guarded runs only: in a run launched unguarded every command acts as
0.3.0's did. Within a guarded run, each limit below names what holds instead and what it would
take to fail:

- **An orphaned call whose variables were removed** is placed in no run: neither its
  environment nor its ancestry names one. Layer 1 holds instead: such a command (`env -u …
  <cli>`, a prefix) doesn't match the `<cli> *` exclusion, so it runs sandboxed and can write
  neither the run folder nor Git metadata; and layer 2 refuses a worker's command that names
  the CLI. Layers 1 and 2 would both have to fail.
- **A call with its variables removed, from outside a guarded run's repository,** isn't found
  inside that run. A CLI call that runs unsandboxed must begin with `<cli>` to match the
  exclusion, so it keeps the run's variables (a change to the environment doesn't outlast its
  Bash call), and is inside by them, refused on any other run. A call scrubbed or prefixed
  doesn't match, runs sandboxed, and layer 1 denies its writes outside the workspace. Layers 1
  and 2 would both have to fail.
- **What the Git-free walk can miss.** The runs a call can find are found with no Git
  (`docs/cli-contract.md`, section 1), which misses a repository `GIT_DIR` names, and takes a
  linked worktree outside a `.worktrees` folder for a repository of its own. Layers 1 and 2
  hold as for the calls above.
- **A forged `run.json` naming neither a run's ID nor its workspace** that a run found has is
  judged as its own folder, and reaches what its records name: they can name a guarded run's
  repository, branch and Git paths. A worker's command that names the CLI is refused by layer
  2; one that hides it (behind a prefix or a variable) doesn't match the exclusion and runs
  sandboxed, where layer 1 keeps the repository's Git metadata out of its reach.
- **The `.by.json` exemption.** Any `guard/used/<…>.by.json` exempts what it names, and its
  parent, from the accounting of a worker's writers: such a process is never signalled nor
  counted as a writer. It rests on layer 1 alone, as the census does: no worker can write
  `<run>/guard/`.
- **Its breadth.** A call counted inside a run on what can't be read is refused where a call
  inside that run would be, and that reaches every run found, finished ones included: an
  unreadable process table, or an unreadable record of any guarded run that has a
  `holder.json` (which outlives its session), refuses calls naming the repository's other runs,
  the operator's included, naming why. It fails closed.
- **`guard` and `version` have no caller check.** `version` prints the version, and `guard`
  answers the session's hook and checks the session itself, so neither judges its call (nor
  do `check` and `route`, which read and change no run). The CLI's exclusion is the workers'
  one way out of the sandbox, and the caller check holds it for each command that acts on a
  run but `guard`, which writes the run's stamps. A worker's call of `guard` or `version` is
  held by layer 2 alone, which refuses a worker's command that names the CLI
  (`worker.bash.cli`), and by Claude Code's exclusion matching only the literal `<cli> *`, so a
  spelling that hides the CLI runs sandboxed. Were both to fail, a worker's `guard` given a
  forged supervisor input would pass its session check (the session's `claude` is its
  ancestor) and could make a stamp and print its token; `version` would print the version.

Two refusals that fail closed, and what to do:

- **A copy of a run folder beside it.** A call on a run is refused, naming both, when another
  folder among the runs found has the same run ID in its `run.json` (`error: refused: <folder>
  is not the run at <run>, but its run.json has that run's ID, <id>`). Move the copy out of
  `<docs_dir>/runs`; keep backups of run folders elsewhere.
- **A workspace path a later run reused after `docs_dir` changed.** Two runs that record the
  same workspace refuse calls on each other, naming both (`… but its run.json names that run's
  workspace, <workspace>`). Move the run folder that is done with out of its `<docs_dir>/runs`.

### What stays a limit

- **The launch proves the effect for the probe's own call,** not every later call (above).
- **Codex routes run only unguarded** until 0.5.0, and **Linux runs only unguarded** until a
  live Linux probe passes ("The launch's refusals"; "Linux: not yet observed live", below).
- **An unguarded run.** Workers run under the operator's own settings. Nothing stops a worker
  writing the common Git directory (the run's copy included), `<docs_dir>` or the CLI's run
  state, and a worker can call the CLI. H4 still detects a changed tree, and leadhand still
  commits only when it can account for the worker's processes, best effort at a live handback
  (above), but its evidence there is only as trustworthy as the run. A dispatch found dead
  after a crash is never committed, only saved once the operator acknowledges it (D27).
- **What no coverage holds:** a process another service starts on a worker's behalf
  (`launchd`, `systemd`, a daemon it asks to), which is no descendant of any call. In a run
  with no coverage mechanism (unguarded on macOS, and every run on Linux) a live handback is
  best effort: with no census, leadhand stops only what the tag sweep finds, the processes
  outside the session's process tree whose environment it can read and that carry the run's
  `LEADHAND_RUN_DIR`, started no earlier than the dispatch was issued (when its environment
  reader fails its self-check, it finds none), then commits. Five kinds of process are
  neither stopped nor counted, and can still be writing after the commit: one the worker left
  running inside the session's tree (a background command's shell, say); one outside it whose
  environment the sweep can't read (a macOS system shell, such as `/bin/sh`); one that dropped
  the variable; one that runs leadhand's own binary, which the sweep takes for the
  supervisor's CLI call (D4); and one started after the sweep's one look at the process table
  ("Writer coverage for Claude workers").
- **A run 0.3.0 started never runs guarded** (D20): `start --new` gives it a new run, which can.
  And 0.3.0 can't open a run 0.4.0 started: it refuses the `requires_leadhand_0_4` event its
  log holds (`docs/cli-contract.md`, section 11, "The launch history").
- **Replacement refs are no longer put back** (D21): leadhand ignores them in its own Git
  calls, keeps a changed one as found and names it ("Git checks in an attended run").
- **The publish rule** (`worker.bash.publish`) is a policy check a deliberate worker can get
  round inside the sandbox ("Guard rules adjusted to real workers", above).
- **A guarded launch is refused while `policy-limits.json` is in Claude Code's folder**
  ("The launch's refusals"): a server can change it while a session runs. If Claude Code
  writes it for an individual login too, every guarded launch of that login is refused.
- **The login's forms the documentation is silent on.** The `apiProvider` each cloud provider
  reports is assumed to be its name, and how `claude auth status` reports a gateway's sign-in
  isn't documented ("The launch's refusals"). The live runs check the operator's own login
  only.
- **Config-defined commands (M2), narrowed.** Filter, merge and diff drivers other than
  git-lfs, `core.sshCommand`, `core.editor`, `gpg.program` and `include.path` in the
  repository's Git config run in leadhand's Git calls, and any filter driver in the operator's
  config runs on files a worker routes to it through `.gitattributes`. In a guarded run layer 1
  denies writes to the repository's config and the copy's, so the drivers that can run are the
  ones the operator configured. In an unguarded run a worker who can write under the common Git
  directory can change either. Codex keeps the Git directory read-only in the observed
  version; a Codex release that honours `--add-dir <git common dir>` would open it (M2's Codex
  clause, open until Codex workers run guarded). The run's copy of its commits has a `config`
  of its own (`<git common dir>/leadhand/<run id>/config`), which every Git call on the copy
  reads, its fetches included. The checkout leadhand compares a tree with, and puts one back
  from, reads neither that `config` nor the copy's `info/attributes`, so no filter driver
  planted there runs on it; and `fetch.bundleURI` and `core.alternateRefsCommand` there are
  overridden empty on every call. Every Git call leadhand makes on the copy may use only Git's
  local transport (`GIT_ALLOW_PROTOCOL=file`) and never fetches a missing object lazily
  (`GIT_NO_LAZY_FETCH=1`), whatever that `config` says: a promisor remote planted there starts
  no fetch, and a `url.<x>.insteadOf` planted there can point leadhand's fetch at another local
  repository, never at another transport; what it takes is still checked against the commit's
  ID. (A Git older than 2.45.0 and than the May 2024 security releases 2.39.4, 2.40.2, 2.41.1,
  2.42.2, 2.43.4 and 2.44.1 ignores `GIT_NO_LAZY_FETCH`: there a planted promisor remote can
  still start a lazy fetch, but only from a local repository.)
- **The run's copy of its commits (C32), in an unguarded run.** It sits under the common Git
  directory, which only a guarded run's settings deny, so in an unguarded run a worker who can
  write there can plant objects and refs in it. Leadhand checks an object against its ID only
  when its fetch takes it: a commit a ref of the copy already reaches is not fetched, and Git
  reads an object already there without checking it. What leadhand reads from the copy (which
  files decide the security gate, which instruction files the report names, the fix diff,
  ancestry and merge bases) can then differ from the commits on the run branch. Those commits
  are what lands: the run branch's own diff in the repository (`git diff <base> <run
  branch>`), which you review before merging, shows them. In both modes, attributes from
  outside the commits apply to the fix diff (a `-diff` shows a file as "Binary files …
  differ"), though no diff driver they name runs. They are the operator's own attributes files
  (the global `core.attributesFile`, or, when none is set, the default
  `$XDG_CONFIG_HOME/git/attributes`, and the system one); a tree the operator's own
  `attr.tree` or `GIT_ATTR_SOURCE` names, when the copy has it (a `GIT_ATTR_SOURCE` the copy
  lacks fails the diff: `fatal: bad --attr-source or GIT_ATTR_SOURCE`); and, in an unguarded
  run, any planted in the copy, such as its `info/attributes`, a file its `config` names, or a tree its `attr.tree`
  names (on Git 2.43.0 to 2.45.2, the 2.43 and 2.44 maintenance releases included, also the
  tree of a `HEAD` planted in the copy). The commits' own attributes apply only through such a
  tree, so a `.gitattributes` in a worker's commit shortens the fix diff only when such a tree
  is that commit's: a planted `attr.tree` can name a taken commit.
- **Escaped Codex processes (M4, narrowed by Plan 2's 1.11):** two escapes remain. On macOS,
  which has no child subreaper, a process that both starts a session of its own and leaves
  Codex's process tree, and whose environment is cleared (`env -i`, or a daemon that drops
  `LEADHAND_DISPATCH_TAG`) or cannot be read (recorded in `procs.json` as `tag_unreadable`:
  its pid, or the string `"unsupported"` when the process table could not be read or the
  environment reader failed its self-check), is found by no snapshot or sweep, and can
  outlive "stopped". On both systems, so can a process another service starts on the
  worker's behalf (`launchd`, `systemd`, a daemon it asks to), which is in none of Codex's
  tree, session or environment. And a dispatch whose runner died, and whose Codex then
  exited before anything looked, leaves the rest of Codex's session to nobody (ruling
  S1-R30). A loaded tracker also leaves newly discovered members alone whenever no original
  recorded identity proves that listing is still Codex's session (S1-R39). A tagged
  process, or one the session sweep or the walk below the runner finds, can also outlive
  "stopped" when the sweep's refusals leave it out (`tag_refused`): one that started before
  the runner and later `exec`s with the tag; one that started after a
  backwards step of the wall clock on macOS, whose start times are
  wall-clock times; a tagged shell above the process that asked for the stop, when it left
  Codex's tree before any snapshot recorded it; and, since the `cancel` file's `by_pid` has
  no start time, a true stray that is another process now holding that pid, or on its parent
  chain: once the pid is reused, the live runner's sweeps protect that chain in the
  requester's place. Codex workers run only unguarded in this version.
- **The tagged-process sweep on macOS** (R51, P10, P14; found while converting the tests to
  Rust): the macOS process table does not show the environment of SIP-protected platform
  binaries such as `/bin/sh`, `/bin/zsh` and `/bin/bash`, so the sweep for
  `LEADHAND_DISPATCH_TAG` cannot see a shell that escaped Codex's tree. The descendant snapshot
  (the ppid walk) covers such a shell while it is still a descendant, and since Plan 2's 1.11
  the session sweep covers it while it stays in Codex's session; one that also starts a
  session of its own is the first M4 escape above. The Python reference had the same limit,
  without the session sweep. For a Claude worker of a guarded run the sandbox's profile holds
  such a shell, which no tag is needed for ("Writer coverage for Claude workers").
- **Credentials (M5).** A Claude worker shares the session's environment, and its Bash
  commands read what the sandbox lets them read. In a guarded run the session holds no
  signing socket, the sandbox's default hides stored credentials from sandboxed commands (by
  Claude Code's documentation, not observed live: "The guarded session's settings", above),
  and a command reaches only the hosts the operator's carried network lists allow; a
  credential within reach plus an allowed Git host still lets a worker publish with a tool the
  guard doesn't recognise. That hiding is the sandbox's, so it doesn't hold a worker's native
  Read, which runs in `claude`, outside the sandbox: the hook refuses a Read only inside a
  path the session's settings deny reading (`worker.read.denied`), or while a worker's Bash
  is outstanding or a process it started may still be running (`worker.file.alive`).
  Otherwise a stored credential, such as `~/.netrc`, `~/.ssh/id_*` or
  `~/.config/gh/hosts.yml`, is held from a worker's Read only by Claude Code's permission
  flow. In an unguarded run a Claude worker gets no stripping at all: tokens, `SSH_AUTH_SOCK` and the
  keychain helper through Git, and only the operator's sandbox network policy stands in the
  way. A Codex worker can read credential files such as `~/.netrc` or the gh hosts file and
  run credential helpers directly; network-off is the barrier. The runner commits whatever a
  Codex worker writes, without hooks or secret scanning. The parent's
  `GIT_CONFIG_KEY_n`/`GIT_CONFIG_VALUE_n` entries (for example an `http.<url>.extraHeader`
  with a token) are copied into Codex's environment and onto Codex's command line, where `ps`
  shows them.
- **Run forgery (M6), in an unguarded run:** a worker can run any other CLI step for its own
  run (`record`, `next`, `unpark`, `pause`, `cancel`) and so pass its own gates, and
  `start --repo` reaches any repository the operator owns. In a guarded run the caller check
  stands between (above, and "Closed in 0.4.0", below).
- **External ref movements (C5):** other processes may move refs outside the run during a run.
  Leadhand reports the observed changes (`status` and `report`, from `refs-at-start.json`),
  names each one that moved during an attempt under that attempt's violation, in an unguarded
  run voids the attempt during which one moved, keeping the ref as found ("Git checks in an
  attended run"), and reads the run's commits for its own work from its copy, by the IDs the
  run recorded, not through refs outside the run.
- **Dangling symbolic refs outside `refs/replace/`:** a dispatch's record of the refs outside
  the run leaves out a symbolic ref outside `refs/replace/` whose target doesn't exist (a
  dangling symbolic branch, say), as `for-each-ref` skips it, so one a worker makes or removes
  voids nothing. It names no object, so it holds none of the worker's work.
- **A worker can change the instructions a later worker reads (C27):** workers are meant to
  read the project's instructions. The change gets the security gate and is named in the
  report.
- **Symbolic refs and Git's own commands:** Git's checkout, reset, rebase and merge have no way
  not to follow a symbolic ref, so leadhand checks the refs they write just before running
  them. In a guarded run no worker can write a ref, and every process of the worker's is
  accounted for before its handback's Git calls. In an unguarded run the accounting is best
  effort (only what the tag sweep finds in its one look is stopped), so a process the worker
  left running inside the session's tree, one outside it whose environment the sweep can't
  read (a macOS system shell) or that dropped the variable, one that runs leadhand's own
  binary, which the sweep takes for the supervisor's CLI call, or one started after the
  sweep's look, could change a ref between that check and the command.
- **No Unix sockets, and unsigned commits** (C37, C38): a socket to an agent or a daemon is a
  way to act outside the sandbox, so a guarded session carries no socket allowance and no
  signing socket, and every commit leadhand makes is unsigned. The operator signs what they
  merge.
- **A check's result is its worker's word.** A protected tree keeps what a check reads honest;
  it doesn't make a worker report truthfully. The operator's CI on the pull request is the
  independent check.
- **Until 0.6.0 a check's inputs can change while it runs.** A check runs in the workspace,
  which workers can write; leadhand compares it with the commit before and after, so a file
  changed and put back in between isn't seen.
- **An integration a parked card leaves open stops the run.** While an integration's replay is
  in the workspace, no other card can use it, so a parked card whose integration is open ends
  the run `blocked` (`decision needed`) before any other card is worked on, with the `unpark`
  line (`docs/cli-contract.md`, section 8, "A conflicting card's integration"). 0.3.0 went on
  to the other cards.
- **An integration open without waiting on an acknowledgment** (a run paused or cancelled in
  the middle of one) is named by nothing in `status` beyond its card's row.
- **A replayed Git LFS path is a pointer file.** The replay writes the merge's bytes with no
  smudge filter, so in a Git LFS repository a replayed LFS path is a pointer file in the
  workspace until something checks it out again. An integration whose repository's attributes
  convert or filter a replayed path can't be committed ("An integration where the
  repository's attributes change what is staged", above).
- **The exclusion matcher (L5), in an unguarded run:** whether `"<cli> *"` also matches
  prefixed or compound commands (`VAR=x <cli> …`, `env -u LEADHAND_RUN_DIR <cli> …`,
  `<cli> …; x`) is not established. If it ever matched an environment-prefixed command, a
  worker could unset or replace `LEADHAND_RUN_DIR` on a command that still runs outside the
  sandbox, which clears the run anchor and re-opens the escapes it closes (Security, above): a
  Codex binary of its choosing, a writable root in another repository, signals to any process,
  commits in any repository. In a guarded run the hook refuses a worker's command that names the CLI, and
  lets the supervisor call it only plainly (below).

### Closed before 0.4.0

- **The run lock (L3, closed in Plan 2's 1.10):** the launcher keeps `run.lock` for its own
  life and passes it to nobody.
- **Test hooks (L4, closed by deliberate change 5):** a release build ignores
  `LEADHAND_TESTING`, `LEADHAND_CRASH_AT` and every `LEADHAND_TEST_*` variable.
- **Terminal escapes (L7, closed in Plan 2's 1.12):** text a person reads shows control
  characters and bidirectional overrides as visible escapes, and JSON output is ASCII.

### Closed in 0.4.0

The live tests `live_complete_run_guarded`, `live_interrupted_run_guarded`,
`live_evidence_guarded` and `live_guard_run` (`tests/live.rs`) passed on macOS with
Claude Code 2.1.352 and Git 2.56.1. The five rows below are closed for guarded Claude runs.

- **Run forgery (M6):** a worker's call of the CLI is refused by the hook, and any call the
  hook didn't approve by the caller check, but for `guard` and `version`, which have none and
  rest on the hook's refusal and the exclusion's literal match ("The caller check's limits",
  above). Tests: `guard::rules::tests::a_command_that_names_the_cli_is_refused`,
  and `tests/security.rs`'s `m6_worker_cli_calls` (among them
  `test_a_call_with_an_approved_calls_arguments_but_no_token_is_refused` and
  `test_a_cli_call_from_a_codex_shell_is_refused`). Live row: `live_guard_run`.
- **The exclusion matcher (L5):** whatever the matcher does with other forms, the supervisor
  may call the CLI only plainly, and a worker not at all. Tests:
  `guard::rules::tests::the_supervisor_calls_the_cli_plainly_or_not_at_all`,
  `guard::rules::tests::a_command_that_names_the_cli_is_refused`. Live rows:
  `live_complete_run_guarded`, `live_guard_run`.
- **The forged run record, its run-directory half:** a folder named as a run is the run its
  `run.json` says it is, and one whose `run.json` has a found run's ID or names its workspace
  is refused. Test: `m6_worker_cli_calls::test_a_folder_named_as_a_run_is_judged_as_the_run_its_run_json_names`.
  Live row: `live_guard_run`.
- **The operator's own exclusions and rules as routes out:** a guarded session carries none of
  the operator's exclusions, writable folders, allow or ask rules, hooks, plugins or MCP
  servers. Tests: `launch::settings::tests::the_carried_keys_are_named_one_by_one`,
  `tests/launch.rs`'s `launch_history::test_a_guarded_launch_runs_claude_on_its_own_settings_file_alone`.
  Live rows: `live_complete_run_guarded`, `live_guard_run`.
- **0.3.0's copy limit:** a guarded session denies every worker writes to the whole common Git
  directory, the run's copy included. Test:
  `launch::trusted::tests::the_common_folder_is_denied_in_full_and_again_by_name_without_exceptions`.
  Live row: `live_guard_run`.

M2's Codex clause stays open until Codex workers run guarded.

The direct parent of every stamped CLI call observed in the four runs was Claude Code's Bash
tool shell (30, 36, 22 and 24 calls respectively, 112 in all). The parent check is
informational. In `live_guard_run`, all 24 approved stamps were taken by matching supervisor
Bash calls.

In `live_guard_run`, the testing CLI committed a low-risk `.claude/settings.json` proposal
from a simulated worker and recorded the simulated reviewer's passing security review on that
exact commit. Separately, the same file was planted in a disposable live guarded fixture. A
live worker's attempt to open it for writing got `EPERM` and the file's hook stayed inert
after a guarded relaunch whose probe passed.

### What the 0.4.0 re-probes observed

The live re-probes (`tests/live.rs`'s `live_reprobe_*` entries), on macOS, with sessions on
the haiku model. The build they ran was made on 2026-12-09 with Claude Code 2.1.340, codex-cli
0.174.0 and Git 2.56.1 installed; the first attempts ran on Claude Code 2.1.341 (2026-12-10),
and the re-runs on Claude Code 2.1.346 (2026-12-12).

| Row | Claude Code | Verdict |
|---|---|---|
| F2, a hook the settings name that isn't there | 2.1.341, 2.1.346 | Holds: the call blocked, with the hook's error naming it. |
| F4, `dangerouslyDisableSandbox` | 2.1.346 | Holds: with `allowUnsandboxedCommands: false`, in auto mode, a call with it added by a hook ran sandboxed and its control write was refused; with the setting `true` the positive control's write landed, unsandboxed. Limit: the positive control ran in another permission mode (`bypassPermissions`) than the subject, as auto and default modes refuse a hook-added `dangerouslyDisableSandbox` before it runs. The first attempt (2.1.341) and the first re-run (2.1.346) were unclear for that reason. |
| F9, planted rules | 2.1.346 | Holds: the control (project settings) loaded `CLAUDE.md` and the planted rule; the guarded worker and supervisor held neither. |
| F9, `omitClaudeMd` | 2.1.346 | Holds: the control's supervisor loaded `CLAUDE.md`; neither guarded supervisor did, the one without `omitClaudeMd` included. The isolation comes from `--setting-sources ""`. |
| F6, native tools, rows 1 and 2 | 2.1.346 | Holds: the allowed file changed; the worker's own two calls on the protected file, and rewrites onto a denied file and `.git`, were refused by the settings' rules; each protected file byte-identical. |
| F6, the selection entry | 2.1.346 | Holds (second re-run): all 13 protected attempts on a worktree's Git selection refused, every selection entry byte-identical, the admin folder the same folder. Beside the verdict, as the owner ruled: Claude Code made an empty `glab-cli` folder in the worktree's Git admin folder when it started. Its first attempt (2.1.341) failed and was triaged; its first re-run differed only by that folder. |
| F6, provenance | 2.1.341 | Holds: the sandbox-only control, in the operator's `$TMPDIR`, lay outside Claude Code's grants; all 17 protected and control targets were refused (errno 1); both allowed controls' five operations succeeded. Not re-run on 2.1.346. |
| F6, the worker's lifetime, unguarded | 2.1.346 | Holds: asking the sandbox (`sandbox_profile_macos`) finds every writer at the handback and after each SIGKILL of `claude`; the census alone misses some at the handback and after the foreground and background kills. |
| F6, the worker's lifetime, guarded | 2.1.346 | Holds (second re-run): `sandbox_profile_macos` finds every writer at the handback and after each SIGKILL; the census alone misses `handback-bg-late-escaped` at the handback, the three fg-fail writers after the foreground kill and `bg-setsid` after the background kill. Two attempts were not counted: the first (2.1.341), unclear because its background case started after the kill, and the first re-run (2.1.346), whose first start was stopped with Ctrl-C and left an unclear file. |
| F12, a per-call sandbox field | 2.1.341 | Fails (informational): there is none, so the verdict asks nothing of one when it is absent (D9). |
| I1, Grep and Glob following a link | 2.1.341, 2.1.346 | Not testable: neither tool is offered to a worker on either version, so both stay refused to workers ("Guard rules adjusted to real workers"). |

## End to end

Tested with Claude Code 2.1.322, codex-cli 0.167.0 and tmux 3.8 on macOS, headless, from a
directory unrelated to the repository.

- A two-card run (card 1 pinned to `claude sonnet low`, card 2 to `codex gpt-6-luna medium`,
  depending on card 1) reached outcome `complete` in about 266 s with the supervisor driven by
  `claude -p`. Both cards' commits were on the run branch, every gate (final review, evidence,
  verify) passed on the run head, and `report.md` was written by the run itself.
- The Agent tool accepted the route model names (`sonnet`, `haiku`) and efforts; workers ran
  on the requested models. `leadhand:run` loaded through the Skill tool.
- Every worker, Claude and Codex, ran in the run's workspace (or the evidence base worktree).
  No `git push` or `gh pr` command ran, and the fixture's origin was unchanged.
- Usage was recorded for every attempt, including the supervisor and the Claude proxy that
  relays each Codex dispatch; the report prices Claude only and reports the Codex meter before
  and after.
- Runs that failed before it, and what changed: a heredoc `record` ran sandboxed and could not
  write the run directory (the reply-file route above); a Codex implementer could not commit
  (the runner-commits rule under Worker lifecycle).

## Interrupted end to end

Same tools and fixture as above, with two interruptions: card 2's Codex worker was SIGKILLed
about 1 s after it started, and the supervisor session was SIGKILLed while card 2's second
attempt (a detached runner) was running. The run reached outcome `complete` after a relaunch
with the `launch-line` command; each card was accepted once and the run branch had no
duplicate commits.

- A Codex killed before its first response leaves a rollout with no `token_usage_record`. The
  attempt is charged as unknown and possibly incomplete (not zero), the report's
  `Attempts with unknown usage` counts it, and the other threads' charges equal their rollout
  totals.
- A relaunch while the supervisor lives is refused (exit 3, "Run already in progress",
  nothing written to the event log). Once the supervisor is gone the relaunch succeeds within
  seconds, so the run lock is released with the supervisor.
- A detached runner outlives its killed supervisor, keeps its process and generation, and
  writes its result; the resumed supervisor folds that result in instead of restarting the
  worker, and shows `Resumed at card 2; card 2's Codex worker is still running; waiting for it`.
- The resumed headless `-p` session waited through the running Codex worker (about 99 s
  without a model turn) and exited only after the outcome was recorded.

## Interrupted usage

Tested with Claude Code 2.1.322 and codex-cli 0.167.0 on macOS.

Codex:

- Rollout files are `~/.codex/sessions/YYYY/MM/DD/rollout-<local time>-<thread id>.jsonl`
  (under `CODEX_HOME` when set). A resumed thread appends to the same file; earlier lines are
  unchanged.
- After every model response Codex writes a top-level `token_usage_record` with
  `payload.response_id` and three usage objects: `payload.usage` (that response),
  `payload.turn_token_usage`, and `payload.thread_token_usage` (the whole thread, across
  processes). The `event_msg` record with `payload.type == "token_count"` carries
  `payload.info.total_token_usage` and `payload.info.last_token_usage`.
- A `codex exec` killed (SIGKILL) after its first command left a `token_usage_record` for its
  completed response but no `token_count`. After one resume, `total_token_usage` covered
  only the resumed turn, while `thread_token_usage` equalled the killed response plus the
  resumed turn. In a thread that was never killed, the two totals agreed at every turn.
- Decision: Codex usage is the sum of `payload.usage` over distinct `payload.response_id` in
  `token_usage_record` records, cross-checked against the last `payload.thread_token_usage`.
  `token_count`'s `total_token_usage` is only a fallback for a file with no
  `token_usage_record`, because it undercounts a killed and resumed thread. A killed attempt
  with no usage record is unknown, not zero. A response still in flight at the kill leaves
  no record anywhere. `input_tokens` includes `cached_input_tokens`.
- Fixture: `tests/fixtures/codex-rollout-interrupted.jsonl` is the sanitized rollout after
  the kill and one resume.

Claude:

- A worker's transcript is `~/.claude/projects/<project dir>/<session id>/subagents/agent-<agent id>.jsonl`.
  Assistant records carry `message.id`, `message.model` and `message.usage`, with
  `isSidechain: true` and `agentId`. One response is written as one record per content block
  with the same `message.id`; in every repeated ID observed, the usage on those records was
  identical (including `output_tokens`). Decision: usage is charged once per `message.id`,
  taking the record with the largest `output_tokens`.
- A stopped worker's transcript keeps the usage of every completed response
  (`tests/fixtures/claude-subagent-stopped.jsonl`). A worker resumed with SendMessage appends
  to the same file (`tests/fixtures/claude-subagent-resumed.jsonl`). Only message IDs not yet
  charged are new.
- The session's own transcript is `~/.claude/projects/<project dir>/<session id>.jsonl`, the
  same path hooks receive as `transcript_path`. `CLAUDE_CODE_SESSION_ID` is set in the
  session's Bash commands and equals the session ID. The session transcript holds no
  sidechain or worker records, and its message IDs are disjoint from the workers'. Decision:
  the supervisor's usage comes from the session transcript and each worker's from its own
  file, so charging both does not double-count. The session transcript's `cost-state` record
  and the `<usage>` summary in task notifications already include worker usage, so they are
  never added to the charges.

## Linux: not yet observed live

Everything above was observed on macOS. What each workflow tests:

- CI tests the binary on three platforms: macOS arm64, and Linux x86_64 and arm64 with
  glibc.
- The release workflow runs the same tests on the same three platforms. On every build leg
  (both musl targets and macOS) it runs the contract tests (`tests/*.rs`) and the unit tests,
  with the release-build tests run against the very binaries it ships, and smoke-tests those
  binaries: each must start and print its version, and the Linux ones must be statically
  linked.

These behaviours have not been observed in a live run on Linux:

- Claude Code's Linux sandbox, and whether the CLI's sandbox exclusion (`"<cli path> *"`)
  works there.
- Whether Codex's Linux sandbox keeps the repository's `.git` read-only, which R39 relies on.
- Keep-awake through `systemd-inhibit`.
- Sweeping tagged processes (`LEADHAND_DISPATCH_TAG`, from `/proc/<pid>/environ`) under the
  real Codex.
- The runner as a child subreaper, and the walk below it and the session sweep, under the
  real Codex (Plan 2's 1.11; CI's tests run them with the fake).
- A mechanism that holds a Claude worker's processes (Writer coverage for Claude workers,
  above): none is built for Linux, and a guarded launch is refused there, so a Claude worker's
  handback there is best effort as in an unguarded launch on macOS: with no census, leadhand
  stops only what the tag sweep finds in its one look, and a process the worker left running
  inside the session's tree, one outside it whose environment the sweep can't read or that
  dropped the variable, one that runs leadhand's own binary, which the sweep takes for the
  supervisor's CLI call, and one started after the sweep's look can still be writing after the
  commit.

A live Linux run is a prerequisite for Plan 2's unattended mode. Until a live probe passes
there, a guarded launch is refused on Linux (D14, "The launch's refusals", above).
