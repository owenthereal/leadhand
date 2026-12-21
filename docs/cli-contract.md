# The leadhand CLI contract

This is the written index of everything outside the leadhand binary that another program
depends on: the plugin's skills and agents, the Codex proxy, the detached runners, the
operator's terminal, and any other leadhand binary sharing the same run directory.

- **The reference is the contract tests**, the integration tests in `tests/*.rs`. They drive
  the binary as a subprocess at `LEADHAND_BIN` (default: the `testing` build). Where this
  document and the contract tests disagree, the tests are right and this document is a bug.
- **History.** Until the cut-over, the reference was the Python implementation, and the
  contract tests ran against both binaries; that is how the Rust binary was checked against it.
  The Python left the repository at the cut-over.
- **`docs/test-catalogue.md`** maps every unit test of the removed Python implementation to the
  Rust test that now covers it, or to `internal: Rust unit test (<module>)` when it has no
  effect outside the binary.

The sections follow the thirteen contract items. Where a ruling settled a question, its
number (`S1-R…`) is given. Paths are written generically: `<run>` is a run directory, `<ws>`
the run's worktree, `<repo>` the repository's top level, `<docs_dir>` the configured docs
folder.

## What `src/sys` holds

`src/sys` is the only source module with `unsafe` code. Its scope is:

- the macOS process table and session listing (`sysctl`, `getsid`), and the file a process
  runs (`proc_pidpath`); Linux reads `/proc` without `unsafe`, and neither platform runs
  `ps`;
- signal dispositions and forwarding: ignoring SIGHUP and installing and restoring the
  SIGINT/SIGTERM handlers, preserving the interrupted code's errno;
- close-on-exec flags that keep inherited descriptors from children;
- starting a child in a session of its own (`setsid` before `exec`);
- the Linux subreaper call (`PR_SET_CHILD_SUBREAPER`);
- local time (`tzset`, `localtime_r`).

The calls use `libc` or rustix. Test-only support also covers descriptor inheritance,
macOS thread counting, and the Linux zombie-leader fixture. Every unsafe block has its
safety argument and a test; `procs` is the safe layer over the process table.

## Conventions used throughout

- **JSON files** (`run.json`, `config.json`, `holder.json`, the worker folder's `*.json`) are
  written atomically: a temporary file in the same folder, `fsync`, then `rename`. They are
  indented by 2 and ASCII-only (see "Non-UTF-8 paths").
- **JSON-lines files** (`events.jsonl`, `attempts.jsonl`, `charges.jsonl`) hold one compact
  JSON object per line (no space after `,` or `:`), ASCII-only, appended under `state.lock`.
  - A record is a line. A last line without its newline is an interrupted append: readers skip
    it, even when its JSON is whole, and the next append drops it before writing.
  - A complete line that is not JSON makes the reader fail (`next` exits 1); `status` shows it
    as an attention line instead, and `start` skips that run with a warning.
- **Timestamps** are UTC ISO 8601 with a `Z` suffix: `YYYY-MM-DDTHH:MM:SS.mmmZ` in records,
  `YYYY-MM-DDTHH:MM:SSZ` for a dispatch deadline.
- **Process identity** is a pid plus its start time. A start time is an opaque string, compared
  only for equality with a value made the same way on the same machine:
  - macOS: `<seconds>.<microseconds, 6 digits>` from `sysctl` (`KERN_PROC_PID`);
  - Linux: `ticks:<start time in clock ticks>` from `/proc/<pid>/stat`;
  - elsewhere, or when those fail: none. The binary never runs `ps`, so a process whose
    record it cannot read has no start time.
- **The binary's own path.** The binary names itself by its fully resolved absolute path
  (`std::env::current_exe`): the platform binary that `bin/leadhand` runs, never the
  `bin/leadhand` script. Under `LEADHAND_TESTING=1`, `LEADHAND_TEST_CLI` takes its place
  everywhere the binary names itself. Tests compare that path by resolved file, never as a
  string (S1-R11). This covers:
  - the launch line, the first message and the sandbox exclusion;
  - a dispatch line's argv[0] and `LEADHAND_CLI`;
  - unpark hints, and the `run` command named by `pause` and `cancel`.

## 1. Commands, flags and positional arguments

There are nineteen subcommands. Every form that works today keeps working, except where
"Deliberate changes" says otherwise. A flag value of `-` reads standard input where noted.

| Command | Arguments and flags |
|---|---|
| `version` | none |
| `check` | `DECK`, `--repo REPO` (default `.`) |
| `route` | `DECK CARD ROLE`, `--attempt N` (default 1), `--last-vendor {claude,codex}`, `--repo REPO` (default `.`), hidden `--installed LIST` |
| `start` | `DECK`, `--repo REPO` (default `.`), `--new` |
| `next` | `RUN_DIR` |
| `record` | `RUN_DIR KIND`, where `KIND` is one of `started`, `result`, `ruling`, `park` or `diff-check`; then `--dispatch ID`, `--worker ID`, either `--reply TEXT` (`-` reads stdin) or `--reply-file PATH`, `--stopped`, `--card N`, `--text TEXT` (`-` reads stdin), `--reason TEXT`, `--ok {yes,no}`, `--note TEXT` |
| `timer` | `RUN_DIR`, `--dispatch ID` (required) |
| `pause` | `RUN_DIR` |
| `cancel` | `RUN_DIR` |
| `unpark` | `RUN_DIR`, `--card N` (required), `--note TEXT` (required; `-` reads stdin) |
| `status` | `[RUN_DIR]` |
| `report` | `RUN_DIR` |
| `run` | `RUN_DIR` (the run directory or its `deck.md`), `--plugin-dir DIR`, `--unguarded`, hidden `--print` |
| `launch-line` | `RUN_DIR` (the run directory or its `deck.md`), `--plugin-dir DIR`, `--unguarded` |
| `dispatch` | `--run RUN_DIR`, `--dispatch-id ID`, `--attempt N`, `--role ROLE`, `--model MODEL`, `--effort EFFORT`, `--brief PATH`, `--report PATH` and `--cwd DIR`, all required; then `--card N`, `--resume THREAD_ID`, `--kind KIND` and `--branch BRANCH` |
| `stop-dispatch` | `RUN_DIR`, `--dispatch ID` (required) |
| `dispatch-runner` (hidden) | `WORKER_DIR` |
| `acknowledge` (0.4.0) | `RUN_DIR`, then exactly one of `--dispatch ID` and `--integration ID --tree TREE` (`--tree` is required with `--integration` and refused with `--dispatch`; neither, both, or a `--tree` out of place is a usage error, exit 2), `--note TEXT` (`-` reads stdin) |
| `guard` (hidden; 0.4.0) | none: the call to answer comes on stdin ("The run guard's hook", below) |

What each `record` kind needs:

| Kind | Flags |
|---|---|
| `started` | `--dispatch`, `--worker` |
| `result` | `--dispatch`, `--worker`, and `--reply` or `--reply-file`; `--stopped` when the worker was stopped at its deadline |
| `ruling` | `--card`, `--text` |
| `park` | `--card`, `--reason` |
| `diff-check` | `--card`, `--ok`, optional `--note` |

`--reply-file` must be the dispatch's own reply file, `<ws>/.leadhand/<card or run>/<dispatch
id>/reply.txt` (the `reply_file` of the dispatch action). Any other path is refused (security
review L1).

Hidden forms that work today, and so are contract:

- **`route --installed LIST`** (S1-R9). A comma-separated vendor list (`claude`, `codex`) that
  replaces the `PATH` lookup of installed vendors. An unknown name is `error: --installed:
  unknown vendor '<name>'`. It is honoured whatever `LEADHAND_TESTING` says, in a release
  build too: unlike the `LEADHAND_*` test hooks, it is not gated.
- **`run --print`** appends `-p --output-format stream-json --verbose` to the `claude` argv,
  before the first message. It is for end-to-end drivers.
- **`dispatch-runner WORKER_DIR`** is the detached runner that `dispatch` spawns. In a guarded
  run it goes on only once its worker folder's `spawn.json` names it ("The caller check",
  below).
- **`guard`** (0.4.0) is the run guard's hook, which a guarded launch registers in its
  session's settings ("The run guard's hook", below).
- **`--guard-token TOKEN`** (0.4.0) is taken by every command, after the command's own
  arguments: it is how the hook's token reaches a call of the CLI it approved. Inside a guarded
  run a command needs it, the last two of its arguments, and takes the stamp it names ("The
  caller check", below); anywhere else it is not checked, and a command acts the same with it
  or without it.

### The repository and the run, from where a command is typed

`check` and `start` take their repository from `--repo` or the current directory. `status`,
`report`, `pause`, `cancel`, `unpark`, `run` and `launch-line`, given no run, take it from
the current directory. Both find it this way (spec 1.9):

1. **Under a `.worktrees` folder, no Git runs there.** With symlinks resolved, the repository
   is the parent of the outermost folder of that name in the path. It must be a main working
   tree: its `.git` opens as a folder without following a symlink. Otherwise the command fails
   with an error naming
   `<parent> holds the .worktrees folder but is not a main working tree: <why>` (a command
   that finds its run prefixes it).
2. **Anywhere else, Git finds the repository.** From a linked worktree, that is its main
   working tree.
3. **The configuration and `<docs_dir>` are the main working tree's**, with the user file.
4. **The run is one in `<docs_dir>/runs` whose worktree holds the current directory.** That
   worktree is the run's recorded workspace (unless it is the repository itself) or its
   evidence base worktree, compared with symlinks resolved. Of nested worktrees, the innermost
   counts.
5. **The run record only chooses among those runs.**
   - It is read from the admin folder that those runs' `git_dirs` record for the worktree,
     never from where the worktree's own `.git` points.
   - It is believed only when it names one of them, with symlinks resolved. The run is then
     named as `<docs_dir>/runs` names it, never as the record does.
   - A record there that names anything else, or is not a regular file, chooses nothing. It
     gets one line on stderr (see "Output"), and its path is in no command printed.

With several runs and no choice, the run is the only unfinished one. Otherwise the command
fails with `<n> runs use the worktree <worktree>; name the one you mean:`, then each run's
command on its own line.

When no run's worktree holds the current directory, the run is the repository's only
unfinished run. Otherwise the command fails with `no unfinished run of <repo> under
<docs_dir>/runs`, or with `<n> unfinished runs of <repo>; name the one you mean:` and each
run's command. A run named by its ID, its directory's name or its slug is looked for in the
same `<docs_dir>/runs`.

### The run guard's hook

`guard` (0.4.0) is the hook a guarded launch registers in its session's settings (section 11,
"A guarded launch"). Claude Code runs `<cli> guard` before each tool call of the session
(PreToolUse), after each Bash, Read, Write and Edit (PostToolUse, PostToolUseFailure) and for
each call its own permission flow refuses (PermissionDenied). At a PreToolUse, a hook that can't start, exits
with another status, takes more than its 10 s or prints what Claude Code can't read blocks
the call (`onFailure: "block"`).

**The input** is the call, one JSON object of at most 4 MiB on stdin, as Claude Code gives it to
a hook: `hook_event_name`, `tool_name`, `tool_input` (an object), `session_id`, `tool_use_id`
(which a PreToolUse must have), `cwd`, `agent_id` and `agent_type`; at an end, `tool_response`,
or for a PostToolUseFailure `error`, `is_interrupt` and `duration_ms`. A key that stands twice,
or one of these that isn't of its type, makes it input the hook can't read; other keys are left
unread. The caller is the supervisor when `agent_type` is `leadhand:supervisor` and there is no
`agent_id`, and a worker when there is an `agent_id` and `agent_type` is a worker's
(`leadhand:implementer`, `leadhand:reviewer`, `leadhand:verifier`, `leadhand:scout` or
`leadhand:codex`).

**The answer** is the exit status:

- **0, printing nothing:** the call goes on to Claude Code's own permission flow. Every end
  event the hook could record is answered so.
- **0, printing one line:** a call of the CLI that the rules approve, allowed with its command
  rewritten:
  `{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow","permissionDecisionReason":"leadhand's run guard approved this call of its CLI","updatedInput":{…}}}`.
  `updatedInput` is the call's `tool_input` with `command` changed, and nothing else: the
  command, a space, `--guard-token`, a space, and the call's token, 64 hex digits, new for each
  call and written nowhere else (its stamp, section 4, is named by its SHA-256).
- **2:** refused, with `refused (<rule>): <reason>` on stderr (escaped as in section 2). At an
  end event the call has run, or never will, so a refusal there says only that the hook failed.

**What it checks first,** in this order, before any rule:

1. The session's `LEADHAND_RUN_DIR` and `LEADHAND_RUN_ID` are set and not empty (R20), or:
   `refused (session.unknown): the session has no <variable>: start this run with the leadhand
   launch command`. With no run named, this refusal is logged nowhere.
2. The input can be read: standard input whole, 4 MiB at most (`guard.failed`, `the hook
   input can't be read: <why>`), and a hook call (`session.unknown`, `the hook input can't be
   read: <why>`); and its caller is the supervisor or a worker (`session.unknown`, `start this
   run with the leadhand launch command`).
3. holder.json names a supervisor that is alive with its recorded start time and is one of the
   hook's ancestors, as every command's first check asks (section 12), or: `session.unknown`,
   `this session is not the one the launcher recorded for this run; start the run with the
   leadhand launch command`; or `guard.failed`, with that check's reason, where holder.json
   can't be read or the process table can't tell. run.json gives the run the ID that `LEADHAND_RUN_ID` names.
4. `guard/settings.json` holds `sandbox.excludedCommands` as a launch writes it, one entry,
   `<cli> *` with an absolute path, which gives the CLI's path; and the list
   `sandbox.filesystem.denyRead`, the paths a worker's Read may not reach. An entry with a
   pattern character (`*`, `?`, `[`, `{`) is the sandbox's to apply, to Bash
   (`docs/compatibility.md`, "The guarded session's settings"); any other the hook can't place
   as a path (one that isn't absolute, say) refuses a worker's Read.
5. The managed policy, read again as the launch's `managed_policy` check reads it (section 11,
   "The launch's checks"), against what that check verified it against, as the launch recorded
   it in `guard/policy-basis.json` (section 4), and never against the hook's own environment:
   a source that check would refuse now refuses every call, the supervisor's and the workers',
   with `policy.changed` and what it found. A record that is missing, can't be read or isn't
   one a launch writes refuses the call, `guard.failed`.

The hook records an end event for a worker or a supervisor's Write once checks 1 to 3 pass.
The record stands even if checks 4 or 5 then refuse the hook.

Under `state.lock`, the hook checks for outstanding calls in this launch and records each
admission before releasing the lock. A worker's Bash excludes every worker's Read, Write and
Edit and the supervisor's reply Write until its matching end. The same rule holds in reverse.
Several Bash calls can run together, as can several file calls. The supervisor's CLI calls
remain available. Only a later PostToolUse, PostToolUseFailure or PermissionDenied for the
same launch, session, agent type, agent ID, tool and call ID closes a start. A missing end
leaves the conflicting tools refused for this launch. An unreadable census or a lost line
refuses both kinds of call. A call's end still leaves its processes to check.

**Then the rules** (spec 1.3 to 1.5) decide a PreToolUse, with what the engine has issued and
not yet seen answered, read under `state.lock`. Each refusal, the rules' and the hook's own,
names its rule:

| Rule | Refused |
|---|---|
| `session.unknown` | A call from no session a guarded launch started: the run's variables missing, a session other than the one the launcher recorded, input that is no hook call, or a caller that is neither the supervisor nor a worker. |
| `worker.tool` | A worker's call of a tool its agent file doesn't list or the guard has no rule for, a worker's Grep or Glob, and a hand-back with input the guard doesn't know. |
| `worker.bash.key` | A worker's Bash call with an input key the guard doesn't know. |
| `worker.bash.cli` | A worker's command that names leadhand's CLI. |
| `worker.bash.publish` | A worker's command that pushes, or runs `gh`. |
| `worker.bash.split` | A worker's command the guard can't split into words. |
| `worker.bash.overlap` | A worker's Bash while a worker's Read, Write or Edit or the supervisor's reply Write has no recorded end. Wait for the file call to finish before using Bash. |
| `worker.write.path` | A worker's Write or Edit outside its workspace, or to the workspace's Git entry. |
| `worker.read.denied` | A worker's Read inside a path the session's settings deny reading. |
| `worker.file.alive` | A worker's Read, Write or Edit while a worker's Bash is outstanding or a process started by a call of the session may still be running. The hook checks recorded processes by pid and start time and asks the launch's sandbox about processes inside and outside the session's tree. Uncertain coverage refuses the file call. Once no process is running, the hook checks the path again in case a process changed it before exiting. These tools run in `claude`, outside the sandbox, and could follow a link placed after the checks. A worker can wait for Bash, stop what its calls left running and call again, or do the work with Bash, where the sandbox applies. The hook suggests `kill <pid>` only for a process it knows the session started. An unclassified pid is shown for diagnosis only. NotebookEdit is always refused under `worker.tool`. |
| `supervisor.tool` | The supervisor's call of a tool the run skill doesn't use: one outside `SUPERVISOR_TOOLS`, which is its agent file's `tools:` list. |
| `supervisor.bash` | The supervisor's Bash call that isn't one plain call of the CLI it may make, `printenv LEADHAND_RUN_ID`, or the launch probe's command while it is due. |
| `supervisor.agent` | The supervisor's Agent call that isn't a dispatch the engine issued. |
| `supervisor.send` | The supervisor's SendMessage call that isn't a resume the engine issued. |
| `supervisor.write` | The supervisor's Write outside an open dispatch's reply file, or a reply Write while a worker's Bash is outstanding or a process may still be running, as for `worker.file.alive`. A sandboxed call may replace folders on the reply path in the workspace. Leave the reply file unwritten and record the result with its `--reply-file` as usual. The handback stops the worker's processes and takes its status from its report. |
| `supervisor.skill` | The supervisor's Skill call for anything but the run skill. |
| `policy.changed` | Every call, once a managed policy source has appeared or changed since the launch. |
| `guard.failed` | Every call the hook itself fails on: its standard input it can't read or that is longer than 4 MiB, a file, the run's state, the census or the process table it can't read, a file it can't write, `state.lock` held past its wait, a decision it can't print, or a panic anywhere, the giving of its answer included (`the guard panicked: <message>`, or on stderr `the guard panicked` alone should the message itself fail to be shown). |

**What it writes before it answers,** so that no call goes on whose record failed (a record it
can't write refuses the call, `guard.failed`):

- For a worker's call or the supervisor's reply Write, the hook records the start in
  `guard/census.jsonl` (section 4, design E2) before the call goes on. It records the
  return of a Bash or file call, Claude Code's denial, and the guard's own refusal of a
  worker call. A recorded PostToolUse needs a `tool_response` object. The line of a
  worker's Bash end and the start of the worker's hand-back
  (`SubagentHandback`), list the worker's live processes then: those below the session's
  `claude` (holder.json's supervisor) that run in a sandbox, but the hook and its ancestors.
  One worker runs at a time, so they are its. A running process the hook can't ask the sandbox
  about, as on Linux, which has no such question, makes the line one it can't write.
- For a CLI call it approves, the call's stamp.
- For the launch probe's call (D8), the supervisor's Bash call of the probe's command while it
  is due: at its PreToolUse, `guard/probe-call.json`, after removing any `guard/probe.json`; at
  the PostToolUse of that same call (its launch, session, call ID and command), and of no
  other, `guard/probe.json`.
- For a refusal, a line of `guard/denials.jsonl`, where it can be written; the refusal stands
  either way.

**It waits for `state.lock`** (section 12) at most 7 s from its start, which leaves three of
Claude Code's ten seconds to answer. Past that, the call is refused, `guard.failed`, `the run's
state lock <path> is held by another process past the guard's wait of 7 s`. In a run as
designed no worker runs while `next` does.

### The caller check

Every command but `version`, `guard`, `check` and `route` (0.4.0) first finds the run it acts
on, once, as the command itself finds it, then asks whether its call comes from inside a run
(spec 1.6, C30). The run the check judges is the run the command acts on:

- `status`, `report`, `pause`, `cancel`, `unpark`, `acknowledge`, `run` and `launch-line`: the
  run their run argument names, a run directory or a run's `deck.md`, its run ID, its name or
  its slug, or, given none, the run found from the current directory ("The repository and the
  run, from where a command is typed"). The command is handed the run the check judged.
- `next`, `record` and `timer`: the folder their run argument names, from the current
  directory. `dispatch` (`--run`) and `stop-dispatch`: that folder with every symlink resolved.
  `dispatch-runner`: the run whose `workers` folder holds the worker folder it is given.
- `start`: the unfinished run of its deck in its repository, which it would resume, or which
  `--new` would replace, found as `start` finds it. A deck with no unfinished run is no run's.

A folder named as a run is the run its `run.json` says it is. Whoever makes the call, and
whatever the runs' modes, it is refused when a run the call can find (below) at another folder,
compared by device and inode with symlinks followed, has the run ID that `run.json` holds:
`error: refused: <folder> is not the run at <run>, but its run.json has that run's ID, <id>`.
It is refused too when such a run records the workspace that `run.json` names, compared the
same way, and the folder is none of the runs of the repository that holds that workspace (two
runs of one worktree, rule 5, are both that repository's): `error: refused: <folder> is not the
run at <run>, but its run.json names that run's workspace, <workspace>`. A `run.json` that
can't be read refuses the call with the error reading it gives. A folder whose `run.json` names
neither a run ID nor a workspace that a run found has is judged as itself.

`check` and `route` read and change no run, and are not checked: a call from inside a run,
guarded or not, can make them, a session's call still only from the recorded session (section
12), as in 0.3.0. When a command needs the current directory to find its run and it can't be
read, the call ends before the check with the error the command gives (`[Errno 2] No such file
or directory: '.'`), having done nothing. A run that can't be found leaves the call acting on
none; when the check lets it go on, the command then fails as it does, with its usual message.

A call is inside a run when its environment has `LEADHAND_RUN_DIR`, `LEADHAND_RUN_ID` or
`LEADHAND_DISPATCH_TAG` set, to anything, the empty string included; or when one of its
ancestors is, by pid and start time, a live process of a run the call can find: holder.json's
supervisor, a worker folder's runner (its `spawn.json`, or `runner.json`'s `runner`) or that
runner's Codex (`runner.json`'s `codex`). The runs a call can find are the run it acts on, and:

- the runs of that run's repository (its `run.json`'s `repo`), and of its session's run's
  (`LEADHAND_RUN_DIR`'s), under the `<docs_dir>` of that run's configuration: its snapshot
  (`config.json`, section 4), else the repository's files. When that configuration can't be
  loaded, the repository's files give the `<docs_dir>`, and when they can't be loaded either,
  no run is found there, and the command gives what it gives; a runs folder or a `run.json`
  there that can't be read refuses the call with the error reading it gives.
- the runs of the repository the current directory is in, of the one `start` makes its run in,
  and of the one that holds the workspace the `run.json` of the run it acts on names, under the
  `<docs_dir>` of that repository's files, with the user file. From where those can't be
  loaded, or the runs can't be read, none are found: the operator's calls go on while the
  files don't load. These repositories are found with no Git: under a `.worktrees` folder by
  rule 1 above (none when its parent is not a main working tree); anywhere else, the nearest
  folder, the path's own or one above it, with symlinks resolved, that holds a `.git` folder or
  file, looked at without following a symlink. That can miss what Git would find: a repository
  named by `GIT_DIR`, or a linked worktree outside a `.worktrees` folder, which is taken for a
  repository of its own.

A record that can't be read, or a process table that can't read itself or tell whether a
process a run records is running, puts the call inside that run, and so does an ancestor whose
record has no start time (or an empty one). The call may then be the operator's, so any
refusal it gets says only that: `error: refused: this call was counted inside the run <run>
because <why>`, where `<why>` is `<record> can't be read`, `the process table can't be read`,
`the process table can't tell whether pid <pid>, which <record> names, is still running`, or
`<record> names pid <pid>, one of this call's ancestors, with no start time`. Such a call is
refused only where a call inside that run would be.

Outside every run, as at the operator's terminal, the CLI acts as 0.3.0's did: a call needs no
token, and one given is not checked.

Inside a run:

- `acknowledge` is the operator's alone (D27), and is refused in any run: `error: refused:
  acknowledge cannot run inside a run`.
- A call inside a guarded run by its ancestry may act on that run alone. One that acts on
  another run is refused, `error: refused: this call is inside the guarded run <run> and acts
  on another run, <other>`, and so is one that acts on no run that can be found, `error:
  refused: this call is inside the guarded run <run> and acts on no run that can be found`.
  `run`, `start` and `launch-line` are refused whichever run they act on, `start` of a deck with
  no run included, as below. A call inside only unguarded runs by its ancestry is judged as one
  inside by its variables is.
- The run judged is the run the call acts on. A call that acts on no run that can be found is
  judged by its session's run, `LEADHAND_RUN_DIR`'s, else by the run with the ID that
  `LEADHAND_RUN_ID` gives, looked for as a run named by its ID is, from the current directory (a
  Codex tool shell carries `LEADHAND_RUN_ID` and no `LEADHAND_RUN_DIR`); a current directory
  that can't be read refuses the call, with the error reading it gives. Finding no run with that
  ID is finding none; a lookup that fails otherwise refuses the call, `error: refused: the run
  with this call's $LEADHAND_RUN_ID can't be told: <why>`: the runs can't be looked for (a
  `.worktrees` folder whose parent is not a main working tree, a configuration that can't be
  loaded, a runs folder or a `run.json` there that can't be read), or more than one run has the
  ID and not one alone is unfinished. A call with no run to judge is taken for one of an
  unguarded run's, unless it carries a token, which only the hook of a guarded run gives: that
  call is refused, `error: refused: this call carries a token from the run guard, but no run it
  could be for can be found: neither its arguments nor $LEADHAND_RUN_DIR name one, and no run
  found from where it runs has its $LEADHAND_RUN_ID`.
- A call whose `LEADHAND_RUN_DIR` is another folder than the run it acts on, compared by
  device and inode with symlinks followed, is refused when either run is guarded: `error:
  refused: <run> is not this session's run ($LEADHAND_RUN_DIR is <folder>)`.
- A run's mode (section 11, "The launch history") is read from the whole of its event log,
  without `state.lock`, as the CLI reads every log, so a line still being appended is left
  out; a run with no event log is unguarded. In a run launched unguarded, every other command
  acts as 0.3.0's did. In a guarded run:
  - `run`, `start` and `launch-line` are refused: `error: refused: <command> cannot run inside
    a run`.
  - `dispatch-runner` waits up to 10 s for its worker folder's `spawn.json`, which only the
    `dispatch` that started it writes (section 5), to name it by pid and start time; else
    `error: refused: no dispatch started this runner: <spawn.json> doesn't name it (pid <pid>,
    started <start>) after 10 s`.
  - Every other command needs the token the run guard's hook gave its call: `--guard-token`
    and the token, the last two of its arguments. Its session must be the one the launcher of
    the run it acts on recorded (section 12), and the stamp named by the token's SHA-256
    (section 4) a plain file in that run's `guard/stamps/`, for that run (run.json's
    `run_id`), its current launch (holder.json's `launch`), the session
    (`CLAUDE_CODE_SESSION_ID`) and exactly the call's other arguments, the binary's path
    first, approved no more than 60 s before now and not after it. The command takes the stamp
    by moving it into `guard/used/`, which one caller alone can do, and records beside it who
    took it (section 4); then it acts. Anything else refuses the call, changing nothing:
    `error: refused: the run guard did not approve this call (<why>), likely because the run
    wasn't started with the leadhand launch command, the command isn't the one the guard
    approved, or it ran more than a minute after the guard approved it`, exit 1.
- A run whose mode can't be told, an event log that can't be read, refuses the call: `error:
  refused: whether this call's run is guarded can't be told: <why>`. A `LEADHAND_RUN_DIR` set
  but empty is refused as section 12 says.

The token goes no further than the take: no message, log line, event or command is given it.

**Commands leadhand runs for the operator** (C39), such as a notification or a hand-off
command, are outside the run: they get their information in variables of their own
(`LEADHAND_RUN` for the run directory), never `LEADHAND_RUN_DIR`, `LEADHAND_RUN_ID` or
`LEADHAND_DISPATCH_TAG`. This version runs none.

## 2. Output

Text a person reads uses visible escapes for C0 controls except newline and tab
(`\x00` through `\x1f`), DEL (`\x7f`), C1 controls (`\u{80}` through `\u{9f}`),
and bidirectional overrides U+202A–U+202E and U+2066–U+2069 (`\u{202e}`, for example).
Hex digits are lowercase. Printable text, newline, tab and carried lone surrogates stay
unchanged. This covers status and check text, error lines and fixes, dispatch and
stop-dispatch replies, generated report.md, handoff.md and runs.md, and other human text
such as route reasons and launch diagnostics. Raw worker evidence and machine inputs keep
their bytes. JSON uses its existing ASCII JSON escapes instead; re-emitted stored events
also print only printable ASCII, preserving payload spellings, field order, duplicate keys
and existing surrogate escapes while normalizing JSON whitespace.

### JSON that `next` and `record` print

Both print one line of ASCII JSON on stdout and exit 0.

**`next`** prints the supervisor's next action. Every action has an `action` field:

| `action` | Fields |
|---|---|
| `dispatch` | `dispatch_id`, `kind`, `card` (null for a run-level dispatch), `attempt`, `role`, `agent`, `agent_model`, `agent_effort`, `route` (`{vendor, model, effort}`), `message`, `brief`, `report`, `resume` (`{worker_id}` or null), `reply_file`, `deadline`; a run-level dispatch adds `gate` and `wave` |
| `wait` | `dispatch_id`, `worker_id`, `deadline`, `reply_file`, `reason` |
| `check_diff` | `card`, `dispatch_id`, `diff` (a `fix.diff` path in the card folder), `findings`, `paths` |
| `answer` | `card`, `dispatch_id`, `worker_id`, `report`, `question` |
| `stop_worker` | `dispatch_id`, `worker_id`, `vendor`, `record_result`; a stop for a cancel adds `reason` |
| `done` | `outcome`, `qualifier`, `reasons`, `report` (a path, or null), `cards` (a list of `{card, state, reason}`) |
| `probe` | `command`: the launch probe's Bash command line, `<run>/probe/leadhand-probe <run>/probe/targets.json`, each path quoted where a shell needs it (section 8, "The launch verdict") |

- **The `agent` of a dispatch** is `leadhand:<role agent>` for Claude, or `leadhand:codex` for a
  Codex route.
- **The `message`.**
  - For a Codex route, it is exactly one shell-quoted command line, the dispatch line (see
    "The Codex command line").
  - For Claude, it is `Brief: <path>`, then `Report file: <path>`, then the instruction line.
- **The dispatch ID format** is `c<card>-a<attempt>-<kind>-<n>` for a card,
  `run-<kind>-<n>` for the run, and `run-w<wave>-<kind>-<n>` for a fix wave.
- **A card-loop-only `done`.** Under `LEADHAND_TEST_CARD_LOOP_ONLY=1`, which is testing only,
  `done` comes with `outcome` null once the card loop ends.
- **`probe`** is a guarded launch's first action, and its only one until the launch's verdict
  (section 8, "The launch verdict"). The supervisor runs `command` as one Bash call, exactly
  as given and in the foreground, then `next`.

**`record`** prints the event it appended: `worker_started`, `result_recorded`, `ruling`,
`parked` or `diff_checked`, with the fields in "Run state". A repeated `record started` for the
same worker, or `record result` for a dispatch already recorded, prints the event already
there.

### Text lines that something reads

| Command | Output |
|---|---|
| `version` | `leadhand <package version>`, currently `leadhand 0.4.0` (deliberate change 6: until the cut-over it was the Python's `leadhand 0.1.0`). |
| `check` | One problem per line on **stdout**, `error: <message>` or `warning: <message>`, then `ok: <n> cards` when there are no errors. Exit 1 when there is an error. A deck or configuration that does not load prints its single `error: …` line on stdout too. |
| `route` | The route line `<vendor> <model> <effort>`, then one line per reason. When the ladder is exhausted: `ladder exhausted: …` on stderr, exit 1. |
| `start` | For a new run, `run: <run dir>`; when another run holds the deck's branch, a note before it, `run branch: <branch> (<requested> belongs to another run)`. For an unfinished run of the same deck: `existing run: <run dir>`. Unsupported settings give `warning: <message>` lines on stderr. |
| `dispatch`, `stop-dispatch` | The worker's reply (its first 15 lines; with no reply, `Status: …`, maybe `Blocked by: …`, then `Stopped: <exit reason>`), then `session: <thread id or none>`. |
| `dispatch` exit 75 | `still running: run the same command again (dispatch <id>)`, printed after the foreground wait, `FOREGROUND_WAIT` = 540 s by default; `LEADHAND_TEST_FOREGROUND_WAIT` replaces it in tests (S1-R12). |
| `timer` | One line: `result recorded`, `deadline passed`, or `pause or cancel requested`. |
| `pause` | `pause requested: … Continue it later with: <cli> run <run dir>`, where `<cli>` and the run dir are shell-quoted. |
| `cancel` | `cancel requested: … If no supervisor is running, <cli> run <run dir> finishes the cancel.` |
| `unpark` | `card <n> unparked` |
| `report` | Only the report's path. The branch release changes report.md's content, not this output, so it stays exact parity (S1-R15). |
| `launch-line` | One line: `<cli> run <run>/deck.md`, plus `--plugin-dir <abs dir>` when one is given, or when the last launch recorded one in holder.json, the guarded launch's line. With `--unguarded`, the same line ending `--unguarded`. Every word is shell-quoted. With `--json`, one object: `command`, the line, and `run`, the run directory, when the run was not given as a path. |
| `status` | The rendered status (headline, attention lines, card rows, usage). While the run is unguarded (a leadhand before 0.4.0 started it, or any launch was, section 11), the headline ends ` · guard: off`. Among the attention lines (0.4.0): when the run guard refused any call, `The run guard refused <n> call[s]; guard/denials.jsonl has each, by rule: <rule> <count>, …`, the rules in the order of their first refusal (a refused call voids nothing: the call didn't happen); a dispatch blocked on its worker's processes, with its `acknowledge` line (section 8); an open integration that waits on the operator, with its tree and its `acknowledge` line (section 8); and under the violation of each attempt that a ref outside the run's own voided, each such ref, `<ref>: appeared at <object>`, `gone (was at <object>)` or `moved from <object> to <object>` (12 hex digits, or `a symbolic ref to <target>`), kept as found, ` (voids nothing)` after one whose namespace is exempt. Without `RUN_DIR`, the run is the one the current directory belongs to (section 1; deliberate change 3; the Python reference showed the most recently updated unfinished run under the current repository's `docs_dir`). |
| `acknowledge` | `dispatch <id> acknowledged: `, then `its worker's edits are saved at <ref>, never committed, and its checkout is back where it started; ` for a commit kind whose worker left something, or `nothing of its worker's is committed; `, then `the same step is issued again. Go on with: <cli> run <run dir>`, shell-quoted. For a run that had ended on an outcome `run` won't resume (any but `blocked`), instead: `the run had ended <outcome>[ (<qualifier>)], so nothing is issued again. The branch release its ending skipped is made`, then `: the run worktree is detached from <branch>.` or `, detaching nothing: <reason>.`. Then, when its second look could not cover something, ` Its second look could not cover what follows, which the operator's word covers: <gap>; <gap>.` (a census line lost, a mechanism that answers nothing or that nothing vouches for, a process recorded that can't be looked for, an unguarded run). For a dispatch of an open integration, `integration <id> stays open, and its replay is written again from its record; ` comes before `the same step is issued again`. With `--integration`: `integration <id> acknowledged: the next step commits exactly the tree <tree>, or nothing if the checkout has changed by then. Go on with: <cli> run <run dir>`; while a pause is requested and not yet recorded, `integration <id> acknowledged: a pause is requested, so the run's next step ends it paused; once it is launched again after that, its next step commits exactly the tree <tree>, or nothing if the checkout has changed by then. Go on with: <cli> run <run dir>`; or, for a run that had ended on an outcome `run` won't resume, `integration <id> acknowledged: the run had ended <outcome>[ (<qualifier>)], so nothing is committed.`, or, once the run's cancel is requested or recorded, `integration <id> acknowledged: the run is cancelled, so nothing is committed.`, then the second look's sentence the same way. While the run's lock is taken it prints the ownership line alone on stderr, as `run` does, exit 3 (section 12). Section 8, "The operator's acknowledgment", says what it does. |
| `run` | On stderr, the attended-use warning: a guarded launch's, `leadhand: guarded, attended use only: keep this session in view.` and a sentence of what the guard holds; an unguarded launch's, `leadhand: unguarded, attended use only: …`, naming the handback's limit (it stops only the processes it finds, in one look, outside the session's process tree carrying the run's variable and started after the dispatch was issued; one the worker left running inside the session's tree, one outside it whose environment it can't read (a macOS system shell) or that dropped the variable, one that runs leadhand's own binary, which it takes for the supervisor's CLI call, and one started after that look can still be writing after the commit) and, on a line of its own, the sandbox exclusion. When the CLI path contains whitespace, also `leadhand: warning: the leadhand CLI path contains whitespace (<cli>); the sandbox exclusion may not match; install leadhand under a path without spaces.` A refused launch prints its refusal instead (section 11). |

Other lines:

- **Errors.** `error: <message>` on stderr, with exit 1, is the error form for every command
  except `check` (stdout, above) and `dispatch-runner` (`leadhand: <message>` on stderr).
- **The run `run` and `launch-line` picked.** When the run is not given as a path (its
  directory or its `deck.md`) but found by its run ID, name or slug, or from the current
  directory, both print `leadhand: run <run dir>` on stderr. Only the ignored-record line
  below comes before it.
- **An ignored run record.** A command that finds its run from the current directory, in a
  worktree whose run record names none of the worktree's runs (section 1, rule 5), prints
  `leadhand: ignored this worktree's run record: it isn't under <docs_dir>/runs` on stderr,
  once, before anything else. The record chooses nothing, and the command carries on without
  it.
- **A failed `status.json` write.** `next` and `record` rewrite status.json at every
  checkpoint. When that fails, they print `leadhand: could not write status.json: <error>` on
  stderr and carry on. A contract test reads this line.
- **A failed self-check of the process-environment reader.** When a tag sweep finds that the
  reader fails its self-check, the process prints, once, on stderr:
  `leadhand: the process-environment reader failed its self-check; tag sweeps are skipped`,
  and carries on without the sweep. `dispatch`, `stop-dispatch`, `next` and `record` can
  print it; the runner's goes to `runner.err`.
- **Briefs are contract output** (S1-R10). Their text lines carry the card's fields and the
  settings that shape the work, so a field or setting a brief renders is asserted there.
  Briefs are written to `<ws>/.leadhand/<card or run>/<dispatch id>/brief.md` and copied to the
  card folder.

## 3. Exit codes

| Code | Meaning |
|---|---|
| 0 | Success. |
| 1 | An error, with `error: …` on stderr (`check` prints it on stdout). Also `check` finding an error in the deck, and `route` with an exhausted ladder. |
| 2 | A usage error, with a message on stderr. The wording may differ: Rust's comes from clap (deliberate change 4). Tests assert the code only. Also the run guard's hook refusing a call, with `refused (<rule>): <reason>` on stderr (section 1, "The run guard's hook"). |
| 3 | `run` or `acknowledge` refused because the run is owned (the ownership message on stderr). Also a second `dispatch-runner` for a worker folder that already has a live runner (`leadhand: another runner owns <dir>`). |
| 75 | `dispatch` still running: run the same command again. Printed after the foreground wait: 540 s by default, `LEADHAND_TEST_FOREGROUND_WAIT` in tests. |
| 97 | A test crash point. Testing builds only (`LEADHAND_TESTING=1`). |

`run` otherwise returns the supervisor's own exit code, or 128 plus the signal number when the
supervisor was killed by a signal.

## 4. Files in the run directory

A run directory is `<docs_dir>/runs/<local date YYYY-MM-DD>-<slug>`. When that name is taken,
it gets the first free suffix: `-2`, `-3` and so on. The slug comes from the deck title:
lowercased, every run of characters other than `[a-z0-9]` becomes `-`, then it is trimmed of
`-`, cut to 40 characters and trimmed again (`run` when nothing is left).

| File | Owner (who writes) | Format |
|---|---|---|
| `deck.md` | `start` | The deck's bytes as they were when the run started. |
| `run.json` | `start`, worktree creation and supervisor session registration | JSON: `run_id` (12 hex digits), `repo`, `git_common` (absolute common Git directory), `git_dirs` (absolute worktree paths mapped to their Git admin directories), `git_identities` (filesystem identities and expected selectors recorded at registration), `replace_refs` (each ref under `refs/replace/` at `start`, mapped to the object it names, or to `ref:<target>` for a symbolic one; `{}` when there were none. A record only: from 0.4.0 no handback compares with it, as each compares the refs outside the run with its dispatch's `dispatches/<dispatch id>/refs.json`; see `violation` in section 8), `deck_source`, `deck_digest` (sha256 hex), `base_ref`, `base_sha`, `branch`, `branch_requested`, `workspace` (absolute), `slug`, `created_at`, `supervisor_sessions` (a list of Claude session IDs). |
| `config.json` | `start` | JSON: the effective configuration, snapshotted, so the run never reads the live files again (S1-R8). See below. |
| `events.jsonl` | every command that changes state | JSON lines, the source of truth. See "Run state". |
| `status.json` | `next` and `record` (each checkpoint) | JSON: `run_id`, `deck`, `state`, `guard` (`off` for a run a leadhand before 0.4.0 started, without the `requires_leadhand_0_4` mark, and once any launch was unguarded; else `on` once a launch is recorded; left out while a marked run has no launch; section 11), `headline`, `activity`, `progress` (`{accepted, total}`), `attention` (a list of strings), `cards` (rows), `usage` (`{estimated_usd, unknown_attempts, by_role, codex_meter: {percent, observed_at}}`), `updated_at`, and (0.4.0) `denials`, the run guard's refusals counted by rule (`{<rule>: <count>}`, from `guard/denials.jsonl`), left out when there are none. `status --json` prints the same object. |
| `meter-start.json` | the first `status.json` write | JSON: `{percent, observed_at}`, the Codex meter before the run. |
| `attempts.jsonl` | `record result` (Claude workers and Codex proxies, `recorded_by: "engine"`); the runner (Codex workers) | JSON lines. Each line has `dispatch`, `run`, `card`, `attempt`, `role`, `vendor`, `model`, `effort`, `worker_id`, `started_at`, `ended_at`, `steps`, `charge_ids`, `usage`, `usage_known`, `cost_estimate`, `exit_reason`, `status` and `blocked_by`. Engine records add `agent` and `recorded_by`; runner records add `usage_source`, `generation` and `possibly_incomplete`. |
| `charges.jsonl` | `next`, `record result` and the runner | JSON lines: `charge_id`, `source` (`claude`, `codex-stream`, …), `key`, `dispatch_id` (`supervisor` for the supervisor's own session), `role`, `usage` (`{input, cached, cache_write_5m, cache_write_1h, output, reasoning, known, model}`), `checkpoint`, `ts`. |
| `state.lock` | every writer | An empty lock file (see "Locks"). |
| `untracked-at-start.json` | `start` | JSON: `{paths}`, the run worktree's untracked files when the run started. They are never swept or committed (R48'). |
| `refs-at-start.json` | `start` | JSON: `{refs}`, every ref outside the run's own when the run started, mapped to the object it named. The run's own are its branch, its card branches (`<branch>--card-*`) and `refs/leadhand/<run id>/`; replacement refs are outside it like any other. `status` and `report` compare it with one `for-each-ref` of the main tree now and list each ref that moved, appeared or went under "These refs outside the run changed during the run; check whether you intended them:", those whose change voided an attempt (`violation`'s `shared_refs`, section 8) and those whose change voided nothing alike. They name no one as its writer and change nothing. A run without the file (one started before leadhand wrote it) gets no such item. When Git can't read the refs, the item is `refs outside the run could not be read: <why>`, and `status` and `report` still print. |
| `report.md` | the end of the run, and `report` | Markdown. Its "Needs your attention" starts, for a run a leadhand before 0.4.0 started, with `This run was started by a leadhand before 0.4.0, so it is unguarded`, then names each unguarded launch, `Unguarded launch at <ts> (event <seq>); the guard's refusals it passed: <ids>` (or `none`), and its "Result" section starts `- Guard: unguarded` while the run is unguarded (section 11). Then it holds `status`'s attention items, but in place of the line that counts the run guard's refusals, one line for each rule (0.4.0), in the order of its first refusal: `The run guard refused <n> call[s] under <rule>; the first: <reason>`. Among them, under "These files, which agents or tools take instructions from, changed:", is each such file the run changed from its base to its last accepted commit (`CLAUDE.md`, `CLAUDE.local.md`, `AGENTS.md`, `.mcp.json`, `.leadhand.toml`, `.gitattributes`, `.lfsconfig` and `.gitmodules` in any folder, and a `.claude` or `.codex` entry in any folder, itself (a symlink or gitlink there) or anything under it). Such a file also makes the security gate required. The list is read from leadhand's copy of the run's commits while it exists, then from the main tree. |
| `handoff.md` | a blocked end (pause and others) | Markdown. |
| `run.lock` | `run` | A lock file, held by the launcher for its own life (see "Locks"). |
| `holder.json` | `run` | JSON: `run_id`, `launcher_pid`, `launcher_start`, `supervisor_pid`, `supervisor_start`, `started_at`, `launch` (the launch's nonce: 32 hex digits, new at each launch), and `plugin_dir` when given. The two `*_start` fields use the process start-time format; `supervisor_start` is never null. |
| `guard/` | a guarded `run`; the run guard's hook (`guard`) | A folder of mode 0700: `settings.json` (mode 0600), the session's settings; `policy-basis.json` (mode 0600), what the launch verified the managed policy against, which the hook checks it against again at each call (section 1, "The run guard's hook"): JSON `claude_dir` (Claude Code's folder as the session has it, where a server's policy is cached), `home` and `workspace` (the session's home and working folder) and `grants` (the folders the run's workers must write, as the settings grant them), each path's bytes as section 13 gives them; `stamps/`, emptied at each guarded launch; and `used/`, made at a guarded launch when it isn't there, never emptied (section 11, "A guarded launch"). The hook writes the rest, and a command that takes a stamp writes `used/`: see "The guard's files", below. |
| `pause`, `cancel` | `pause`, `cancel` | Flag files, JSON `{requested_at, by_pid}`. Their existence is the request. |
| `cards/<card>/<dispatch id>/` | `record result` | `brief.md`, `report.md` and `reply.md` (copies; a copy is never read through a symlink), plus `fix.diff` for a test-only fix's diff check. `fix.diff` is Git's diff of the fix's two commits read from leadhand's copy of the run's commits, with no external diff or textconv driver run (`--no-ext-diff --no-textconv`). Attributes from outside the commits still apply, though no diff driver they name runs: the operator's own attributes files (the global `core.attributesFile`, or, when none is set, the default `$XDG_CONFIG_HOME/git/attributes`, and the system one); a tree the operator's own `attr.tree` or `GIT_ATTR_SOURCE` names, when the copy has it (a `GIT_ATTR_SOURCE` the copy lacks fails the diff: `fatal: bad --attr-source or GIT_ATTR_SOURCE`); and any planted in the copy, such as its `info/attributes`, a file its `config` names, or a tree its `attr.tree` names (on Git 2.43.0 to 2.45.2, the 2.43 and 2.44 maintenance releases included, also the tree of a `HEAD` planted in the copy). The commits' own attributes apply only through such a tree, so a `.gitattributes` in a worker's commit (`-diff`, `binary`, a diff driver) shortens it only when such a tree is that commit's: a planted `attr.tree` can name a taken commit (`docs/compatibility.md`, the copy in "What the run guard holds, and what it doesn't"). Run-level dispatches use `cards/run/<dispatch id>/`. |
| `workers/<dispatch id>/` | `dispatch` and the runner | The Codex worker folder. See item 5. |
| `integrations/<integration id>.json` | `next`, when a card's rebase conflicts, before `integration_recorded` and before anything changes (0.4.0) | JSON, written once: `base`, `run_tip` and `card_tip` (the merge's three commits), `merge` (what `git merge-tree` reported: `exit`, `tree`, `conflicted` as `{mode, object, stage, path}` for each stage of each conflicted path, and `messages`, Git's informational records as `{paths, kind, message}`), `replay` (every path where the merge's tree differs from the run tip, with what the replay writes there) and `sides` (`{path, stage, scratch}`: the scratch file name of each side of each conflicted path). Section 8, "A conflicting card's integration". |
| `dispatches/<dispatch id>/refs.json` | `next`, when it issues the dispatch, before its `dispatch_requested` (0.4.0) | JSON: `{refs}`, every ref outside the run's own when the dispatch was issued, mapped to what it held: its object, or `ref:<target>` for a symbolic one (never followed; a dangling one under `refs/replace/` included). The run's own are as for `refs-at-start.json`. The dispatch's handback compares it with the refs then: see `violation` in section 8. In a run 0.4.0 started (with `requires_leadhand_0_4`), a handback whose file is missing or isn't such a snapshot stops `next` with an error naming it, and the command that starts a new run of the deck (`start <deck> --repo <repo> --new`) alone on the last line. In a run a leadhand before 0.4.0 started, a dispatch that leadhand issued has no file: its handback voids the attempt, with a `violation` whose `why` names the missing snapshot, and the attempt issued in its place has one. |
| `dispatches/<dispatch id>/commit.json`, `dispatches/<dispatch id>/sparse-removed.json` | leadhand's commit of a Claude worker's work (0.4.0; section 8, "Leadhand's commit of a Claude worker's work") | `commit.json`: the commit's intent, JSON `{at, branch, head_before}`, written before anything is staged, as the runner's `commit.json` is for Codex (section 5). An integration also records `tree`, the exact candidate it may commit. `sparse-removed.json`: JSON `{paths}`, what the worker's sparse checkout took out of the worktree, kept before the commit clears the index's marks and removed once they are set again. |
| `leadhand-run-dir`, outside the run directory: in the admin folder of each worktree the run makes (`<git common dir>/worktrees/<name>`, as `git_dirs` records it) | `start` for the run's worktree; the step that adds the evidence base worktree for that one | The run record: the run directory's path, its bytes, then a newline. A worker can write it, so it is untrusted: it only chooses among the runs whose worktree holds the current directory (section 1, rule 5). It is a file of its own, beside the evidence base worktree's marker `leadhand-run`, which selection never reads. |

The guard's files, which the run guard's hook writes in `guard/` (section 1, "The run guard's
hook"):

- **`stamps/<SHA-256 of the token>.json`** (64 hex digits), one for each CLI call the hook
  approves, written atomically with mode 0600: JSON `tool_use_id`, `run_id`, `launch`
  (holder.json's), `session_id`, `argv` (the command's words, as the hook split them) and `at`
  (when it approved the call, in seconds since the epoch). The token is in no file.
- **`used/<SHA-256 of the token>.json`**: a stamp the command it approved took (section 1,
  "The caller check"), moved there whole. Beside it, **`used/<SHA-256 of the token>.by.json`**,
  written atomically with mode 0600 by that command: JSON `pid` and `start`, its own process,
  and `parent_pid` and `parent_start`, its parent, the shell that ran the call. In a guarded
  run, a live process one of these records names by pid and start time is a CLI call of the
  supervisor's, or its shell, which the accounting of a worker's writers never signals and
  never counts as a writer (design E2); with a record that can't be read, none is.
- **`denials.jsonl`**, mode 0600: one JSON line for each refusal, `at`, `who` (`supervisor`,
  `worker`, or `unknown` when the hook couldn't tell), `agent_type`, `agent_id` and `tool`
  (each `null` where the hook doesn't have it), `rule`, `reason`, and `input`: the first 200
  characters of the call's `tool_input` as compact JSON (of the input as read, when the hook
  couldn't read it as a call), escaped as in section 2.
- **`census.jsonl`** holds one JSON line per recorded worker event or supervisor reply
  Write event (design E2). Each line has `seq` (from 1), `at`, `launch`, `agent_id`, `caller`,
  `tool_use_id`, `tool`, `event` and `procs`. The supervisor's `agent_id` is the empty string.
  The `caller` object holds `session_id` and `agent_type`. Older lines lack it.
  `event` is `{"kind":"start"}`; `{"kind":"ended","outcome":{"kind":"succeeded"}}`,
  or an `outcome` of `{"kind":"failed","exit":<n or null>,"interrupt":<true or false>}`;
  `{"kind":"refused"}`, the hook's refusal; or `{"kind":"permission_denied"}`, Claude Code's.
  `procs` lists live sandboxed processes below the supervisor, excluding the hook and its
  ancestors, each `{pid, start, ppid, pgid, sid}`, at the end of Bash and the start of a
  hand-back. It is empty on every other line. This snapshot can include earlier calls
  and other sandboxes. The launch profile and dispatch start determine ownership before
  leadhand signals a process or suggests a targeted stop.
- **`probe-call.json`**, mode 0600: the launch probe's call (D8), `launch`, `session_id`,
  `tool_use_id` and `command`, written at its PreToolUse once any `probe.json` is removed.
- **`probe.json`**, mode 0600: the probe's output, written at the PostToolUse of the call that
  `probe-call.json` names and of no other: the same four fields, `tool_response` as received,
  and each top-level field of the hook's input whose name holds `sandbox`, in any case.

The launch probe's other files, which a guarded launch writes before `claude` starts, and
which nothing of the session can write (section 8, "The launch verdict"):

- **`probe/leadhand-probe`**, a link to the CLI, and **`probe/targets.json`**, the probe's
  targets file (section 8, "The launch probe program"). A relaunch replaces both.
- **`guard/probe-basis.json`**, what the launch recorded for its probe's judge: JSON `launch`
  (its nonce, also the probe's marker value), `command` (the `probe` action's), `root` (the
  launch's sandbox folders, or `null` for a launch with none), `targets` (as the targets file
  lists them, each `{id, class, kind, path}`), `covered`: each protected path a folder target
  covers, as `{path, by}`, `by` that target's ID, and `absent`: each `absent` target, as
  `{id, stands_for}`, `stands_for` the protected paths it stands for.
- **`guard/sandbox/<nonce>.json`**, written by the launcher once it has proved the launch's
  sandbox folders by the probe's own call while it ran: JSON `root`. **`guard/sandbox/<nonce>.
  unproven`**, written instead when it could not: why, in one line.

`config.json` keys, values and types (S1-R8):

| Key | Type |
|---|---|
| `profile` | string |
| `docs_dir` | string |
| `run` | `{worktree: bool, test_first: string, evidence: string, card_review: string, cost_limit_usd: number, branch_prefix: string}` |
| `after_run` | `{step: string, on_incomplete: string, repeat_safe: bool, check: string}` |
| `capacity` | `{codex_pause_percent: int}` |
| `codex` | `{network: bool, writable_dirs: [string]}` |
| `limits` | `{<role>: {steps: int, minutes: int}}` |
| `roles` | `{<role>: {<vendor>: "<model> <effort>", …, prefer: "claude" or "codex" or "other"}}` |
| `notify` | `{command: string}` |
| `prices` | `{<model family>: {input, output, cache_read, cache_write_5m, cache_write_1h: number}}` |

Configuration sources, merged in this order: the preset, the user file, then the repository's
`<repo>/.leadhand.toml`.

- The user file is `$LEADHAND_CONFIG`, else `~/.config/leadhand/config.toml`.
- The preset is the one the repository file's `preset` key names, else the user file's, else
  `claude-codex`. `claude-only` routes every role to Claude; a guarded launch refuses a run
  any of whose roles can resolve to Codex (section 11, "The launch's checks").
- `{repo}` in `docs_dir` is replaced by the repository folder's name, then `~` is expanded. A
  relative `docs_dir` is resolved against the repository.

During setup, `run.json` carries `initializing: true` and a null workspace. Before adding
a linked checkout, Leadhand saves the intended path, branch, starting commit and unique
worktree lock reason in `git-creation.json`. A retry can use that record to identify the
checkout created by the interrupted add. Leadhand removes it after registration and unlock.
Repeating `start` completes the same run and publishes its workspace after saving the
untracked-file baseline, the single `run_started` event and, right after it, the single
`requires_leadhand_0_4` (section 11, "The launch history").

Run-owned Git commands use the registered checkout, admin and common directories. A changed
selection is an error even when the alternate repository contains a branch of the same name.
An entry's recorded identity is its device and inode, whether it is a folder, and a file's
contents, so a remount that changes the device number refuses the run too. Before each of
these Git calls, every entry in `<git common dir>/worktrees` is checked as well: an
inconsistent one refuses every run of the repository, naming its path
(`docs/compatibility.md`, "Git checks in an attended run"). The registered paths and
identity checks apply in both modes; in a guarded run the session's settings also deny every
worker writes to the entries they record (section 11, "A guarded launch").

A `run.json` with no `git_common` belongs to a run that a leadhand before 0.3.0 started. It
records no Git paths, so nothing vouches for the ones its worktree names. `run`, `launch-line`
and `next` refuse it before `run` takes the run lock and before anything reads the run's Git
selection or its copy: `error: this run was started by a leadhand before 0.3.0 and can't be
continued`, then `<cli> start <deck source> --repo <repo> --new` alone on the last line.
`status` and `report` still read it, and start no Git process for it.

## 5. Files in each worker folder

`<run>/workers/<dispatch id>/` belongs to one Codex dispatch. `dispatch` creates it and writes
`request.json`; the detached runner writes the rest.

| File | Writer | Format |
|---|---|---|
| `request.json` | `dispatch` | JSON: `model`, `effort`, `role`, `brief`, `report`, `cwd`, `run_dir`, `card`, `attempt`, `dispatch_id`, `steps`, `minutes`, `network`, `writable_dirs`, `resume`, `kind`, `branch`. It never names an executable (R49). |
| `spawn.json` | `dispatch` | JSON `{pid, start, at}`: the runner it spawned. `start` uses the process start-time format; `at` is epoch seconds. |
| `runner.json` | runner | JSON: `runner` (`{pid, pgid, start}`), `codex` (`{pid, pgid, start}` or null), `generation`, `tag`, `started_wall`, `started_at`, and `launching` (`{at}`, plus `aborted: true` when the launch was abandoned). |
| `heartbeat` | runner | An empty file, touched every second (wall clock). It is stale after 60 s. |
| `procs.json` | runner; once the runner is gone, also a cancel, recovery and a look | JSON `{descendants: [{pid, pgid, start}]}`, plus `tag_unreadable` when the last tag sweep could not read some environments: their pids, or the string `"unsupported"` when the process table could not be read or the environment reader failed its self-check; and `tag_refused`: the pids the last tag sweep matched and left out, and those the last snapshot's session sweep and walk below the runner (Plan 2's 1.11) found outside what was recorded and left out, because they started before the runner or are on a protected parent chain (sorted, each once, and only when there were any). `tag_refused` names what the sweep did not add, not what was left running: a pid listed there can still be stopped through a record, its own or its process group leader's. When a requester inside Codex's tree asks for the stop, its shell and Codex are listed (and, in a live runner's sweep, the requester itself: a sweep never lists the process that makes it), and Codex and whatever a snapshot recorded are stopped all the same. A look (`dispatch` or recovery deciding who owns the dispatch, or a stop of strays before it stops anything) changes `tag_refused` alone. A look runs only the tag sweep, so it writes that sweep's refusals alone there: what the runner's last snapshot listed from the session sweep and the walk below the runner is dropped, and a later stop's snapshot lists it again if it still applies. |
| `stream.jsonl` | Codex (`--json` stdout) | Codex's own events. |
| `codex.stderr` | Codex | Text. |
| `last-message.md` | Codex (`-o`) | The reply. |
| `reply.raw.md` | runner | The reply, kept when it has no parseable status line. |
| `untracked.json` | runner | JSON `{at, paths}`, plus `error`: the untracked files when the first runner launched Codex. They are never committed as the worker's (I3). |
| `commit.json` | runner | JSON `{at, branch, head_before}`: the commit intent. |
| `cancel` | `stop-dispatch`, `next`, `dispatch` | JSON `{requested_at, by_pid, token, deadline_wall}`. Its existence is the request. `by_pid` also decides whose parent chain a live runner's tag sweep protects: that process's, the process included. It has no start time, so a reused pid protects another process's chain. |
| `stopping.json` | runner | JSON `{reason, at}`: the runner's acknowledgement. `reason` is a stop reason or `finished`. |
| `result.json` | runner (written last) | JSON. See below. |
| `owner.lock`, `runner.lock`, `finalize.lock` | `dispatch`, `stop-dispatch`, `next` and `record` (recovery, and the cancels they make), and the runner | Lock files (see "Locks"). |
| `runner.out`, `runner.err` | runner | The runner's own output. |
| `gh-config/` | runner | The empty `GH_CONFIG_DIR` the worker gets. |
| `superseded/<n>/` | `dispatch` | The generation files (`spawn.json`, `runner.json`, `heartbeat`, `procs.json`, `stream.jsonl`, `codex.stderr`, `last-message.md`, `reply.raw.md`, `cancel`, `stopping.json`, `result.json`, `commit.json`, `runner.out` and `runner.err`) of generation `n`, which was cancelled and replaced. |

`result.json` holds:

- `dispatch_id`, `status`, `blocked_by`, `session_id`, `reply`, `steps`;
- `usage`, `usage_known`, `usage_source`, `possibly_incomplete`;
- `exit_reason`, one of `completed`, `step_limit`, `time_limit`, `usage_limit`, `cancelled`,
  `error` or `interrupted`;
- `codex_exit`, `charge_ids`, `generation`;
- `stopped`, the processes confirmed gone (`[{pid, pgid, start}]`);
- `confirmed_at`, `cancel_token`, `started_at`, `ended_at`;
- the commit outcome: `committed` (a sha or null), `changes`, and any of `commit_skipped`,
  `commit_error`, `gitlinks_skipped` (the gitlinks left out, R45), `worker_status` and
  `worker_exit_reason`.

### Timing that parity tests depend on

Contract tests wait on these, so a Rust binary keeps the same values. The heartbeat (touched
every second, stale after 60 s) is given above. So is the foreground wait (540 s), which no
contract test waits out: unit tests pin the 540 s default, and the contract suite shortens it
with `LEADHAND_TEST_FOREGROUND_WAIT`.

| Name | Value | What it times |
|---|---|---|
| `dispatch::own::HUNG_RECHECK` | 5 s | A live runner whose heartbeat is stale is looked at again for this long, its heartbeat unchanged, before it counts as hung. |
| `dispatch::runner::SIGNAL_STEP` | 5 s | The stop ladder's spacing: SIGINT to Codex's group, SIGTERM 5 s later, SIGKILL 5 s after that. |
| `dispatch::runner::KILL_RETRY` | 5 s | After SIGKILL, it is sent again this often until the processes are confirmed gone. |
| `dispatch::cancel::CANCEL_ACK` | 5 s | A runner that has not acknowledged a cancel (`stopping.json`) this long after the request is hung, and is killed. |
| `dispatch::own::SPAWN_GRACE` | 60 s | A runner `dispatch` spawned that has not yet written `runner.json` counts as starting for this long after `spawn.json`'s `at`. |
| `dispatch::runner::CANCEL_FINISH_MARGIN` | 2 s | Kept back from a cancel's deadline for charging and writing the result. |
| `engine::protocol::TIMER_INTERVAL` | 10 s | How often `timer` looks for a result, a pause or cancel flag, or a finished runner; it never sleeps past the worker's deadline. |

## 6. Lines in `<docs_dir>/runs.md`

`runs.md` has one line per run. It is written when the run ends, and replaced in place when the
run ends again (a resumed blocked run):

```
| <local date YYYY-MM-DD> | <deck title> | <outcome>[ (<qualifier>)][, unguarded] | <accepted>/<total> cards | $<usd, 2 places> or unknown | <run dir> |
```

- **`, unguarded`** follows the outcome when the run is unguarded: a leadhand before 0.4.0 started it, or any launch of it was unguarded (section 11).

- **A new file** starts with `# Runs`, a blank line, the header
  `| Date | Deck | Outcome | Cards | Estimated cost | Run |` and its separator line.
- **Cells.** Whitespace in a cell is collapsed to single spaces and `|` is written `\|`. A
  run's line is found by its last cell.
- **Locking.** The whole read-modify-replace holds `<docs_dir>/runs.md.lock` (see "Locks"),
  because runs of different repositories may share `docs_dir`. The lock file is created mode
  `0600` and never followed through a symlink.

## 7. Git artefacts

- **Branches.**
  - The run branch is the deck's `Branch:`. When another run of the repository owns that name,
    or the branch exists, it gets the first free `-2`, `-3`, … suffix. A name is also taken
    when a branch under its card prefix exists (R54).
  - A card's branch is `<branch>--card-<n>`; the fix waves' branch is `<branch>--card-final`.
  - A card branch the run did not record is adopted only when it sits at the run tip (R54').
- **The run's worktree** is `<repo>/.worktrees/<run dir name>`, on the run branch at the base.
- **leadhand's copy of the run's commits** is the bare repository
  `<git common dir>/leadhand/<run id>`, mode 0700 (R13, R18). In a guarded run the session's
  settings deny every worker writes to the whole common Git directory, the copy included
  (section 11). In an unguarded run nothing does: a worker who can write under the common Git
  directory can write the copy too (`docs/compatibility.md`, "What the run guard holds, and
  what it doesn't").
  - `start` makes it with the base, before the run's worktree. It holds the base alone when a
    remote-tracking ref of `origin` already contains the base; otherwise it also holds the
    base's ancestors those refs lack. No network call decides this.
  - leadhand puts objects in it only by `git fetch`, which names the common folder by its path.
    The fetch re-hashes every object it receives, so each object is checked against its ID when
    leadhand takes it. An object or ref already in the copy is not checked again: a commit that
    a ref of the copy already reaches is not fetched. Every Git call leadhand makes on the copy,
    the fetch included, reads the copy's own `config` (`docs/compatibility.md`, M2 in "What the run guard
    holds, and what it doesn't"), and every one sets `GIT_NO_LAZY_FETCH=1` and `GIT_ALLOW_PROTOCOL=file`:
    whatever that `config` says, none fetches a missing object lazily from a promisor remote
    (on a Git that knows that variable: M2 names the versions), and none uses a transport but
    Git's local one. A `url.<x>.insteadOf` there can point the fetch at another local
    repository, whose objects are checked against their IDs as any fetched object is, but never
    at another transport. The copy has no alternates and no hard links into the shared store,
    and replacement refs reach it from neither side. Every Git call on the copy sets
    `GIT_ALTERNATE_OBJECT_DIRECTORIES` empty, so an inherited one lends it nothing.
  - Two settings are pinned off in the copy: `start` writes `fetch.bundleURI` and
    `core.alternateRefsCommand` empty into its `config`, and every Git call on the copy passes
    `-c fetch.bundleURI= -c core.alternateRefsCommand=` after the settings above, which win over
    whatever its `config` says later. So no fetch into the copy fetches a bundle a URI names
    first, and none runs an alternate-refs command.
  - A tree something reads or runs must be its commit's checkout, byte for byte (H4). Leadhand
    compares the tree with a checkout of the commit made from the copy alone, through a bare
    repository of its own made empty in `<copy>/leadhand-checkout` and deleted afterwards. That
    checkout reads the copy's objects and the commit's own `.gitattributes` (`GIT_ATTR_SOURCE`),
    never the copy's `config` or `info/attributes` nor a `.gitattributes` in the tree compared,
    so no filter driver planted there runs. A path whose bytes, mode or symlink target differ is
    put back from the copy, never from the shared store, and the tree compared again (a file the
    commit holds as a Git LFS pointer matches as the pointer, or as the object it names, checked
    by its size and SHA-256 with no filter run); one that still differs stops `next` with an
    error naming it. A path Git itself shows as changed against HEAD is left to the other rules.
    When a check hands the workspace back or an evidence worker hands the base worktree
    back, a difference is that check's violation (`copy_differs`) and voids it. After the
    evidence reset, only paths in that finding are put back before the comparison. This
    records each change once and leaves any new differences for the comparison to report.
    Differences are recorded as `violation{by: unattributed}`, which voids nothing, before a
    check is given the workspace, after each evidence reset (the whole base worktree,
    including untracked and ignored files, except its `.git`), when a card's or a fix wave's
    tip is accepted, and when the outcome's head is recorded, before
    `outcome`. A tree whose HEAD names another commit is not compared at those points, but
    before a check, where the leftovers clearing has just put HEAD on the tip, and after each
    evidence reset, which has just put the base worktree's HEAD on the base, a HEAD that names
    another commit stops `next` with an error: no check is requested, and nothing is recorded.
    The same holds in either run mode.
  - Its refs are `refs/leadhand/base`, and `refs/leadhand/taken/<commit id>` for each commit
    taken with every commit from the base to it.
  - A commit that can't be fetched whole fails with `the repository's objects no longer match
    their IDs`. A run whose copy is needed and missing fails with `leadhand's copy of this
    run's commits is missing: <path>`.
  - The wrap-up removes it after `report_written` once the run has ended `complete`, `failed`
    or cancelled; a blocked run keeps it, and so does a run that ends `incomplete` without
    being cancelled. Any run keeps it while a dispatch is blocked until the operator
    acknowledges it (section 8), and the wrap-up the acknowledgment opens removes it. Any run
    keeps it as well while an integration is open with a conflict leadhand can't verify, until
    the operator acknowledges its tree (section 8): the tree is computed in the copy. A run
    started before leadhand kept copies has none, and nothing is removed. Once a run has ended
    other than blocked, every dispatch blocked on its worker's processes is acknowledged, and
    no integration waits on an acknowledgment, deleting the copy by hand is safe: a wrap-up
    that finds no copy removes nothing and says nothing. Until then the acknowledgment needs
    it: without it, acknowledging a blocked check, or an integration's tree, fails with
    `leadhand's copy of this run's commits is missing: <path>`.
- **Refs under `refs/leadhand/<run id>/`:**

  | Ref | What it holds |
  |---|---|
  | `violations/<n>` | A check's violation: the worktree as the worker left it. |
  | `violations/<n>-branch` | The card branch's moved tip, when HEAD was elsewhere. |
  | `violations/<n>-autostash` | An operation's autostash. |
  | `violations/<n>-<slug>` | Each of the run's own refs the worker moved (from 0.4.0 no ref outside the run is kept here, as it is kept as found; a 0.3.0 record also kept the object of each replacement ref the worker added or changed) (for example `violations/1-heads-leadhand-demo-card-1`). The slug is the ref name without `refs/`, with every run of characters other than `[A-Za-z0-9_]` turned into `-`; a clash gets `-2`, `-3`. |
  | `violations/<n>-base` | The evidence base worktree's state, when a gate worker changed it. |
  | `violations/<n>-final` | Work kept off the fix review. |
  | `leftovers/<n>` | An implementer's uncommitted leftovers, kept before the next check. |
  | `integration/<card>-<k>` | The card tip before its k-th integration (rebase onto the run tip). When the rebase conflicts, the card's commits stay on it while the card branch is put at the run tip for the replay (section 8). |
  | `integration/<integration id>` | The same, for an integration recorded when the card's tip was no longer the one its last rebase started from (a conflict a leadhand before 0.4.0 left behind, a branch that moved since). |
  | `final/<wave>` | The final branch's tip before fix wave `<wave>`. |

- **Saved commits.** A saved commit (`violations/<n>`, `leftovers/<n>`) is stash-shaped:
  - its first parent is the HEAD it found;
  - its second parent holds the index;
  - its tree holds the tracked working tree.

  An unmerged index (a conflicted merge, rebase or cherry-pick) gives a commit whose tree holds
  the conflict markers and whose second parent is the merged-in commit. The `restored` event
  lists the sibling refs it made under `siblings`. `refs/stash` is never touched.
- **Symbolic refs.** leadhand never creates, updates or deletes a ref through a symbolic ref
  (S1-R94): every `update-ref` passes `--no-deref` and the value it expects (empty to create), and a
  ref that keeps a tip (`final/<wave>`, `violations/<n>-final`, `integration/<card>-<k>`) is made
  only where no ref is. Before each write a worker could have reached (the run branch at `start`, a
  card or final branch before it is cut, checked out, rebased or moved, the run branch before a
  fast-forward, the branch a check's handback or a leftovers clearing puts the worktree back on,
  which for a check is the one its own worker had checked out, a saved ref and its siblings,
  `MERGE_AUTOSTASH` before it is taken, and the worktree's own `ORIG_HEAD`, which a reset, rebase
  or merge writes through), a symbolic ref there, dangling or not, stops the step with an error
  naming it and the ref it names, `<ref> is a symbolic ref to <target>…`, and what to do; nothing is
  written and nothing falls back. For a branch the run recorded a tip for (S1-R99), the error gives
  the command that makes it a branch again at that tip, `…: make it a branch again by hand at the
  tip the run recorded for it (git update-ref --no-deref <ref> <tip>)`: the run branch, at the last
  commit the run accepted, else its base; a card's branch, at the tip recorded for the card; and the
  branch a handback or a leftovers clearing puts the worktree back on, at the head it recorded.
  Removing one of these would leave the run with no run branch, or a worktree that has it checked
  out naming no branch, and every later `next` failing. A check's own branch that names no branch,
  with the worktree on it, leaves HEAD naming no commit, which nothing can be compared with: the
  handback refuses it there, before any violation is recorded (S1-R100), and once it is a branch
  again the handback compares as for any other, so nothing is voided unless something else changed.
  Where a violation is already recorded, putting the worktree back, and a leftovers clearing, refuse
  the branch before they read HEAD. Any other ref (the run branch at `start`, a card's branch before
  a result records its tip, the final branch outside a handback, a saved ref, a sibling, a keep ref,
  `MERGE_AUTOSTASH`, `ORIG_HEAD`) is to be removed: `…: remove it by hand`. A
  symbolic ref leadhand records (section 8) whose target is not a valid ref name, and a name Git
  lists under `refs/replace/` or the run's refs but cannot read (Git lists a name holding a newline
  in parts), stop `next` the same way, naming the ref, or the folder it is under; the same read of
  `refs/replace/` stops `start` too.
- **The scratch folder** is `<ws>/.leadhand/<card or run>/<dispatch id>/`. It holds
  `brief.md`, `report.md` and `reply.txt`. It is never reached through a symlink (L2).
  Leadhand reserves `<ws>/.leadhand` regardless of Git ignore rules and never stages
  scratch files. If the index or `HEAD` names that path or anything under it, leadhand
  refuses before writing a brief or staging work. On case-insensitive filesystems this
  includes other capitalizations, even after the folder has been removed.
  An integrate dispatch's folder also holds, for the `k`-th conflicted path, the bytes
  of each side that is there: `side-<k>-base` (the merge base), `side-<k>-run` (the run tip)
  and `side-<k>-card` (the card). They are for the worker to read; leadhand never reads them
  back.
- **Excludes.** `.worktrees/` and `.leadhand/` are each added once to
  `<git common dir>/info/exclude`.
- **The evidence base worktree** is `<repo>/.worktrees/<workspace name>--base`. Its run marker
  is the file `leadhand-run` in that worktree's recorded admin folder. Recognition requires
  both the marker and `base_worktree_ready` (R60).
- **Commits.** Every commit leadhand makes is unsigned (`-c commit.gpgsign=false`) and runs no
  hook. Commits of a worker's work (the runner's for Codex, leadhand's at a Claude
  worker's handback or in a recovery that found its report, a cancel's or a recovery's partial
  commit for Claude) carry
  the trailer `Leadhand-Dispatch: <dispatch id>`. An integration's one commit
  carries the trailer of the dispatch whose handback it is made for: the integrate, or the
  answer or continuation of it, that settled the last conflict, and after the operator's
  acknowledgment of its tree, the last of the integration's dispatches that handed back.
- **How leadhand runs Git.** Every Git call leadhand makes:
  - sets `GIT_TERMINAL_PROMPT=0`, `GIT_LFS_SKIP_SMUDGE=1` and `GIT_NO_REPLACE_OBJECTS=1`;
  - drops inherited `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, `GIT_COMMON_DIR`,
    `GIT_OBJECT_DIRECTORY` and `GIT_ALTERNATE_OBJECT_DIRECTORIES`, so an inherited one never
    lends a call in the run's trees or the shared store another store's objects. For work in a
    run's tree, leadhand sets `GIT_DIR`,
    `GIT_COMMON_DIR` and `GIT_WORK_TREE` using the run record. For bare Git operations it
    sets `GIT_DIR` to the selected directory. An unknown worktree or missing recorded common
    directory prevents the run from using Git there;
  - passes `-c core.hooksPath=/dev/null -c core.fsmonitor=false -c diff.ignoreSubmodules=all
    -c diff.relative=false -c diff.noprefix=false -c diff.mnemonicPrefix=false
    -c diff.srcPrefix=a/ -c diff.dstPrefix=b/`.

  So no repository hook, fsmonitor command or LFS smudge runs (I6, H3), and a nested repository
  checked out at a gitlink path is never a change leadhand sees. The paths two commits differ
  by (for the security gate, the instruction files in `report.md`, a fix's diff check and an
  integration) are read with `--ignore-submodules=none`, so a gitlink a commit adds, removes
  or moves to another commit is among them; that diff opens no nested repository. The runner
  never commits a gitlink (R45).

## 8. Run state

### Event kinds and their fields

Every event line has `seq` (1, 2, … with no gap), `ts` and `kind`; those three names are
reserved. The fields below are the ones the binary writes. A field marked *opt* is present
only in some cases.

| Kind | Fields |
|---|---|
| `run_started` | `run_id`, `base_sha`, `branch` |
| `card_cut` | `card`, `branch`, `base`; *opt* `recut_after`, `wave` |
| `brief_written` | Declared in the kind list; the binary never writes it. |
| `dispatch_requested` | `dispatch_id`, `card`, `attempt`, `dispatch_kind`, `role`, `vendor`, `model`, `effort`, `brief`, `report`, `extra`, `notes`, `resumes`, `resume_worker`, `resume_session`, `minutes`. A check adds `expected_branch`, `expected_head` and `refs`. An implementer-side kind adds `refs`, `ref_scope`, `start_tip` and `untracked`. *opt* `continues`; a run-level dispatch adds `gate` and `wave`. *opt* `issuer_start` (0.4.0): the start time, in the process start-time format, of the `next` call that issued the dispatch; left out when the process table could not give it. |
| `worker_started` | `dispatch_id`, `worker_id`, `card`, `deadline`, `session`; *opt* `reconciled` |
| `result_recorded` | `dispatch_id`, `card`, `attempt`, `dispatch_kind`, `worker_id`, `tip`, `session_id`, `files`, `stopped`, `charge_ids`, plus the head: `status`, `blocked_by`, `head`, `verdict`, `result`, `source`, `raw_kept`. *opt*: `interrupted`, `reconciled`, `files_skipped`, `partial_commit`, `partial_commit_error`, `partial_gitlinks_skipped`; `committed`, `commit_error` and `gitlinks_skipped`, for Codex as the runner's result names them (each `null` when it lacks it) and for a Claude handback, or a recovery that found a dead Claude worker's report, as leadhand's own commit of the work records them (each present only when it has one: `commit_error` names why the handback blocked or failed); and for Codex, `commit_skipped`. *opt* `gaps` (0.4.0): for a Claude dispatch blocked because leadhand could not account for every process its worker could have left writing (`source` `unaccounted`), at its handback or in recovery, each gap as `{why}`, with `process` (`{pid, start, ppid, pgid, sid}`) for one that names a process. *opt* `kept_only` (0.4.0): for a Claude dispatch whose worker's own commits or staged index were kept at its handback (`violation{by: kept}`), each kept path leadhand's commit of the work didn't take (one Git ignores, one untracked when the dispatch was issued, or one no commit takes), which is only on the kept ref; `status` and the report list them under the kept record's line, which then says the work was committed again but for them |
| `verdict_recorded` | `card`, `dispatch_id`, `verdict`, `findings`; *opt* `reason`, `wave` |
| `fix_round` | `card`, `n`, `attempt`, `findings`, `review`, `pre_tip` |
| `diff_checked` | `card`, `dispatch_id`, `ok`, `note` |
| `integration_started` | `card`, `onto`, `tip`, `keep` (the `integration/<card>-<k>` ref) |
| `rebased` | `card`, `tip`, `onto`; *opt* `dispatch_id` |
| `conflict` | `card`, `onto`, `paths` |
| `integration_recorded` | (0.4.0) `card`, `id` (`c<card>-i<k>`, `k` counting the card's integrations from 1), `onto` (the run tip), `tip` (the card's tip), `base` (their merge base), `keep` (the ref that holds the card's tip), `tree` (the merge's tree). Appended once `integrations/<id>.json` is written. |
| `replay_written` | (0.4.0) `card`, `id`, `tip` (the run tip: the card branch is there, and that is the card's recorded tip from here on). The merge's tree is in the checkout. Appended again each time the replay is written again. |
| `integration_resolved` | (0.4.0) `card`, `id`, `dispatch_id` (the dispatch the commit's trailer names), `commit` (the integration's one commit, the card's recorded tip from here on) |
| `integration_open` | (0.4.0) `card`, `id`, `dispatch_id` (the handback that left it open), `tree`, `unverifiable`, `refused`; *opt* `error`. What the handback found is in one of them: `refused`, each path or line leadhand refused as `{path, reason}` (`path` `null` for a line), else an empty list; `error`, why the report's `## Resolutions` could not be read or why the tree could not be staged as it is; or `tree` and `unverifiable`, the tree leadhand would commit (`null` in the other two cases) and each reported conflict it can't verify, else an empty list, as `{record, kind, message, paths, unchecked, line}` (`record` counts Git's informational records from 1; `unchecked` is the paths of it no resolution checks, left out when there is none; `line` is the worker's `record <n>` line, left out when it wrote none), or `{record: null}` for a conflict Git's exit status alone reported. |
| `accept_started` | `card`, `target`; *opt* `dispatch_id`, `wave` |
| `accepted` | `card`, `sha`; *opt* `dispatch_id`, `wave` (`card` is `final` for a fix wave) |
| `parked` | `card`, `reason`; *opt* `decision`, `cap_dispatch`, `cap_kind` |
| `unparked` | `card`, `note` |
| `ruling` | `card`, `dispatch_id`, `text` |
| `violation` | `stage` (`found` or `restored`), `by` (`check`, `implementer`, `unattributed`, and from 0.4.0 `kept`: a Claude worker's own commits and staged changes, kept at its handback, which voids nothing and counts toward no cap; section 8, "Leadhand's commit of a Claude worker's work"), `dispatch_id`, `card`, `n`, `ref`. `found` adds `dispatch_kind`, `paths`, `head_moved`, `index_dirty`, `expected_head`, `expected_branch`, `refs` (`{ref: {old, new}}`, the run's own: its branch, its card branches and `refs/leadhand/<run id>/`), `preserved` (`{ref: kept ref}`), and *opt* `hidden`, `untracked`, `operation`, `after_dispatch`, `why`, `base_worktree`, `base_head`, `replace_refs`, `copy_differs`, `shared_refs`, `acknowledged`. `acknowledged` (0.4.0) is `true` on the implementer's `found` that the operator's acknowledgment of a blocked dispatch keeps (section 8, "Recovery of a Claude dispatch and the operator's acknowledgment"), and left out on every other. `copy_differs` lists each path, from the tree's top, that wasn't its commit's checkout made from the run's copy (H4, under the copy in section 7): at a check's handback, the workspace against `expected_head`, which voids the attempt as any change does; at an evidence handback, the base worktree against the base. Each is put back from the copy before `restored`. `by: unattributed` is the same difference where no dispatch hands the tree back (before a check is given the workspace, after an evidence reset, when a tip is accepted, when the outcome's head is recorded): its `found` has `n` (counted among `unattributed` ones), `expected_head` (the commit compared against), `why`, `copy_differs`, and `base_worktree` for the base worktree; its `restored` repeats them. It voids nothing and counts toward no cap. `shared_refs` (0.4.0) lists, in an unguarded run, each ref outside the run's own that differs from the dispatch's `dispatches/<dispatch id>/refs.json`: a replacement ref under `refs/replace/`, the stash, a branch or tag that isn't the run's, or any other, added, moved, removed or made symbolic, as `{ref: {old, new}}` (`null` for no ref, `ref:<target>` for a symbolic one). These refs are shared by every worktree of the repository, so one may be the operator's: each is kept exactly as found, never put back, and nothing is kept for it under `preserved`; the attempt is voided and counts toward the cap like any other violation, and a cap's reason names it. A change under `refs/remotes/`, `refs/prefetch/` (Git's background maintenance's prefetch), `refs/heads/leadhand/` or `refs/leadhand/` (outside the run's own, so another run's) is exempt, by the ref's name alone, never by who moved it: no honest worker puts its work there, and fetches, maintenance and other runs move them while a worker runs. Alone it records no `violation` and voids nothing; it is listed by `status` and `report` (`refs-at-start.json`), as every change outside the run is. When something else records a `found` for the attempt (a ref that isn't exempt among them), `shared_refs` names the exempt ones beside it. A cap's reason never names an exempt one. A change the operator makes by hand while a worker runs is charged to that dispatch the same way. In a run a leadhand before 0.4.0 started (no `requires_leadhand_0_4`), a dispatch that leadhand issued has no `refs.json`: its handback records a `found` with no `shared_refs` and `why` `issued by a leadhand before 0.4.0: refs outside the run could not be compared`, puts the run's own state back as for any violation, puts nothing outside the run back, and voids the attempt. In a guarded run (each `launched` event `guard: on`, section 11) a worker can't write them: a change is listed only by `status` and `report` (`refs-at-start.json`), and voids nothing. Either way, a replacement ref leadhand can't read stops `next`. `replace_refs`, written by 0.3.0 only, listed each ref under `refs/replace/` that the step left different from `run.json`'s `replace_refs`, as Git's line for a ref update, `<old> <new> <ref>`; 0.4.0 reads it for a cap's reason and keeps the object of each that `preserved` names, and puts none of them back. A symbolic ref among the run's own refs compared, a dangling one included, is always a change, and nothing follows it: its value is `ref:<target>` (in `refs`, the `new`). It is removed only while it names that target, the ref it took the place of is made again at its old value only where no ref is, and nothing is kept for it. The exception is the branch the dispatch's own worker had checked out, its `expected_branch`: putting the worktree back comes first, and stops `next` while that branch is a symbolic ref, with the command that makes it a branch again at `expected_head` (section 7). Every `update-ref` on this path passes `--no-deref`. For `by: kept`, `found` records the commit ID in `saved` before leadhand creates the ref or resets the branch and index. A kept ref is made only where no ref is (a retry leaves one that already holds its object); a symbolic ref there, or one holding another object, stops `next` with an error naming it. `restored` adds `saved`, `siblings` and `preserved`. |
| `gate_started` | `gate`, `examined_sha`, `dispatch_id` |
| `gate_result` | `gate`, `examined_sha`, `passed`, `findings`, `dispatch_id` |
| `outcome` | `outcome`, `qualifier`, `reasons`, `next_step`, `head` |
| `report_written` | `report`, `outcome`, `outcome_seq` |
| `paused` | `by` |
| `cancelled` | `by` |
| `resumed` | `run_id` |
| `reconciled` | `stage`, plus by stage `found`, `headline`, `resumed_seq`, `dispatch_id`, `runner`, `branch`, `head_before` |
| `base_worktree_added` | `path` |
| `base_worktree_ready` | `path` |
| `requires_leadhand_0_4` | `run_id`. `start` appends it right after `run_started` (section 11, "The launch history"). |
| `recovery_blocked` | `dispatch_id`, `gaps` (as `result_recorded`'s). Recovery found the dispatch's Claude worker dead and could not account for every process it could have left writing: nothing was staged or committed, and the checkout is as found, until the operator acknowledges it. Appended once per dispatch. |
| `acknowledged` | `dispatch_id`, `note` (the operator's, or `null`). The operator's acknowledgment of a dispatch blocked that way, at its handback or in recovery. Or, in place of `dispatch_id`, `integration_id` and `tree`: the operator's acknowledgment of the tree an open integration would commit (`--integration`). |
| `launched` | `run_id`, `launch` (the nonce `holder.json` gets), `guard` (`on` or `off`), `passed` (for an unguarded launch, the guard's refusals it passed: the first refusal the launch history gave, one of `no_mark`, `unguarded_launch`, `unrecorded_launch`, `work_before_launch` and `resumed_without_launch`, when it gave one, then the launch's checks' (section 11); empty for a guarded one) |
| `probe_issued` | `launch`. Appended by the stamped `next` that returns the launch's `probe` action, once per launch (section 8, "The launch verdict"). |
| `guard_checked` | `launch`, `targets` (each `{id, class, kind, path}`, as the probe's targets file lists them). The launch's verdict passed. |

Events come in intent and completion pairs around every side effect:

- `dispatch_requested` → `worker_started` → `result_recorded`;
- `integration_started` → `rebased` or `conflict`;
- `conflict` → `integration_recorded` → `replay_written` → the integrate's
  `dispatch_requested`; then, at each handback of the integration and before its
  `result_recorded`, `integration_resolved`, `integration_open`, or the `violation` that voids
  the attempt ("A conflicting card's integration", below);
- `accept_started` → `accepted`;
- `gate_started` → `gate_result`;
- `base_worktree_added` → `base_worktree_ready`.

A crash between the two halves is reconciled by inspecting Git and the run directory.

### Recovery of a Claude dispatch and the operator's acknowledgment

A Claude dispatch whose worker recovery finds dead is recorded only when every process its
worker could have left writing is accounted for, from what was recorded before the crash. Then
one whose worker wrote its report finished: it gets the commit its handback would have made,
through the same steps (`committed`, the step's own subject with the `Leadhand-Dispatch`
trailer, at most one commit, after the same intent, so a crash between that commit and
`result_recorded` is reconciled by it), with the report's status; one that left no report has
what it left uncommitted committed on its branch once, as a partial commit (`partial_commit`,
`<id>: partial work (stopped)` with the `Leadhand-Dispatch` trailer); and a read-only kind's
result stands. Otherwise, and always in an unguarded run, the dispatch is blocked:
`result_recorded` with `source` `unaccounted` and `gaps`, then `recovery_blocked`, nothing staged
or committed and the checkout as found. In a guarded run the block comes after the stop, as at a
handback: what the worker's launch's mechanism holds and what the tag sweep finds, each started
no earlier than the dispatch was issued, are signalled whatever the answer, even when the
worker's transcript can't be read or no worker was recorded (a session that died before
`record started` landed, whose start recovery makes up as `<id>:unrecorded`). Such a dispatch's
worker ran under the launch its request was issued under, never the relaunch that recovered
it. While a dispatch is blocked this way, at its handback or
in recovery, no ending moves the workspace's HEAD, index or files (the branch release records
`skipped`), `next` ends the run `blocked` (`environment`, or `paused` for a pending pause) naming
the dispatch with the `acknowledge` command, and `status` names them too.

`acknowledge RUN --dispatch ID` is the one way past such a block. It takes `run.lock` as `run`
does (section 12), so it is refused while any launch holds the run. It is refused, changing
nothing, for a dispatch the run doesn't have, one not blocked this way, and one acknowledged
already. Under the lock it looks again, signalling nothing, for every
writer leadhand knows of: each process recorded for the dispatch (by pid and start time, in its
worker's census lines, or with no worker recorded in every census line of the launch its worker
ran under, and in its recorded gaps), the members of a recorded process group or session (but
one whose recorded leader's pid is another process's now), what carries the run's
`LEADHAND_RUN_DIR`, and what the coverage mechanism of the worker's launch holds, asked in that
launch's own mode whatever the run's is now. A process
recorded for the dispatch or held by the mechanism is a writer whoever it is, the command or
one of its ancestors too; of a member or a match, one started before the dispatch was issued is
not its, and neither is the command or one of its ancestors (the operator's shell may share a
recorded session). It needs no `holder.json`. If any is alive it changes nothing and names
them, `error: dispatch <id> may still have a writer: pid <pid> (started <start>) still alive;
nothing was changed. …`, exit 1. Evidence that is there and can't be read now is an error that
changes nothing either, ending `; nothing was changed`: a census file (`error: the census
<path> can't be read, so what it records for dispatch <id> is not known: …`), a record of the
launch's sandbox folders, or the process table. **The operator's word covers only the gaps in
the evidence recorded before the crash** (a census line lost, a call with no result, a
mechanism that answers nothing, an unguarded run), never a writer leadhand can see; what of
those the second look could not cover, its output names. Among them: a mechanism nothing
vouches for though the process table could be read (`nothing vouches for what the launch's
sandbox says: <why>`, its folders gone or not as they were made), and a recorded process
that can't be looked for, with no start time or a pid no process can have (`a process
can't be told to be the worker's or not: pid <pid> (started <start>)`).

Where the launch's mechanism is available, both acknowledgment actions require a complete
scan that finds no writers. Leadhand refuses the acknowledgment if it can't classify a
running process. If a writer exits between the scan and the identity check, the operator
must try again because the writer could have left a child. A look that can't be made now
is an error that changes nothing. For a dispatch whose launch's
mechanism is its sandbox, with the sandbox folders recorded (a guarded launch on macOS that
proved them), an `acknowledge` that runs in a sandbox itself, the launch's or another, is no
judge of the launch's (`error: leadhand runs in a sandbox itself, so it is no judge of the
launch's folders: run it from a shell outside any sandbox; nothing was changed`).

Then, for any dispatch, a card's or a run-level one: a commit kind's found edits are kept as an
implementer's leftovers, `violation` `found` marked `acknowledged: true` (the mark names it;
its `why` is words for the reader) with `ref` `refs/leadhand/<run id>/leftovers/<n>`
(stash-shaped, on no branch), numbered and kept in one hold of `state.lock`, and the checkout
goes back on the tip the dispatch started from; a read-only kind's workspace (an evidence
worker's base worktree) and the run's refs are compared and restored as at any handback,
whatever the run's ending, a change voiding the attempt with `violation` `found` and `restored`
(`by: check`). An ending keeps the run's copy while the dispatch is blocked, for that
comparison. Then `acknowledged` is appended, and the next `next` issues the
same step again as a new attempt. The blocked work is never committed to the branch. In an
unguarded run the step issued again is a live dispatch whose own handback is accounted for best
effort, from what the tag sweep finds ("Leadhand's commit of a Claude worker's work", below).

When the run had ended, the acknowledgment opens its wrap-up again under the same lock: the
wrap-up's records count from the last `acknowledged` after the outcome, so the handoff (for a
`blocked` run), `report.md`, the `runs.md` line and `report_written` are written again, and for
an outcome `run` won't resume (any but `blocked`) the branch release the ending skipped while
the dispatch was unaccounted for is made, `branch_release_started` then `branch_released`, as
any release ("The branch release", below); nothing is issued again then. After a crash between
`acknowledged` and that wrap-up, the next `acknowledge` of the dispatch finishes it; once it is
done, the dispatch is acknowledged already. From the acknowledgment on, the outcome's reasons
as `status`, the report, the handoff and `next`'s `done` show them name the dispatch
acknowledged, in place of the lines that named it blocked and the `acknowledge` command:
`dispatch <id> was acknowledged by the operator: its worker's edits are saved at <ref>, never
committed` (or `nothing of its worker's was committed`), then ` — next: <cli> run <run dir>`
for a `blocked` run, or `; the run had ended <outcome>, so nothing is issued again — next:
inspect <ref>` for any other. While the wrap-up the acknowledgment opened is cut short by a
crash, that line names what is owed and the command that makes it instead of `inspect`: `; the
branch release its ending skipped is still owed, as the acknowledgment was cut short before it
— next: <cli> acknowledge <run dir> --dispatch <id>`, or, once the release is made, `; the
acknowledgment was cut short before the run's report was written again — next: …` the same.
The outcome event itself is never rewritten. `status` names the
save as `Edits of the <kind> worker of dispatch <id> on card <n>, whose block the operator
acknowledged: saved at <ref>, never committed — next: inspect <ref>`.

A blocked dispatch of an open integration (below) is acknowledged the same way: its worker's
partial resolution is what is saved at `leftovers/<n>`, the checkout goes back on the run tip,
where the integration's replay starts, the integration stays open, and the next `next` writes
the replay again from the integration's record (`replay_written`) before it issues the same
step again.

### Leadhand's commit of a Claude worker's work

(0.4.0) No worker commits: leadhand commits a Claude worker's work at its handback (`record
result`), and in a recovery that finds a dead worker's report. When it may commit depends on
the launch's mechanism (`docs/compatibility.md`, "Writer coverage for Claude workers"):

- **Where a mechanism holds the worker's processes** (a guarded launch on macOS, its sandbox
  folders recorded), only once every process the worker could have left writing is accounted
  for, at the handback and in recovery. Short of that, nothing is staged or committed and the
  dispatch is blocked until the operator acknowledges it (above). A guarded launch on macOS
  whose sandbox folders are not recorded has no mechanism, and each handback in it is blocked
  so. At a live guarded handback, even with `--stopped`, `record result` also checks the
  census for the whole current launch. If a worker's Bash, Write or Edit lacks a matching
  end (section 1, "The run guard's hook"), the dispatch is blocked until acknowledgment,
  even before the call appears in a transcript. The same applies to the supervisor's reply
  Write. A lost line or an admission the census can't identify also blocks the dispatch.
  Leadhand still stops the worker's processes. The command holds `state.lock` from reading
  the dispatch through `result_recorded`, so the hook can admit no new writer during the
  check or the commit.
  Recovery of a dead session needs only the process accounting.
- **Where none does by rule** (an unguarded launch on macOS; any launch on Linux, where a
  guarded one is refused), a live handback is best effort: leadhand stops every process it can
  attribute to the worker, and then commits. An unguarded launch carries no hook, so it keeps
  no census, and what it can attribute is only what the tag sweep finds: the processes outside
  the session's process tree whose environment it can read and that carry the run's
  `LEADHAND_RUN_DIR`, started no earlier than the dispatch was issued (when its environment
  reader fails its self-check, it finds none). Five kinds of process are neither stopped nor
  counted, and can still be writing after the commit: one the worker left running inside the
  session's tree (a background command's shell, say); one outside it whose environment the
  sweep can't read (a macOS system shell, such as `/bin/sh`); one that dropped the variable;
  one that runs leadhand's own binary, which the sweep takes for the supervisor's CLI call
  (D4); and one started after the sweep's one look at the process table (a child a stopped
  process starts as it ends, say). The missing mechanism is a named limit and never blocks; a
  transcript or a census line leadhand can't read, a Bash call with no result, and a process
  still alive after the stop still block the handback, with nothing staged or committed.
  Recovery after a crash accounts for nothing there, so a dispatch recovery finds is blocked
  until the operator acknowledges it.

Then, by the dispatch's kind:

- **A read-only kind** (a check, the final review, the evidence and security gates)
  gets no commit; its workspace and the run's refs are compared as at any check's handback.
- **A dispatch of an open integration** goes the integration's way: the one commit of exactly
  the paths leadhand admitted, or nothing ("A conflicting card's integration", below). An
  integrate of a conflict a leadhand before 0.4.0 recorded, and an answer or continuation of
  one, gets nothing: its worker rebased and committed itself.
- **A commit kind** (`implement`, `fix`, `continue`, `answer`, `final_fix`), whatever its
  report's status:
  - First the worker's own Git changes. Commits on top of the tip the dispatch started from,
    on its branch, and a staged index are kept at
    `refs/leadhand/<run id>/violations/kept-<n>` (a saved commit, section 7), recorded as
    `violation` `found` and `restored` with `by: kept`, which voids nothing and counts toward
    no cap; the branch and the index go back to that tip, the files left as the worker left
    them. Anything else (another branch or a detached HEAD checked out, a Git operation in
    progress, a branch that no longer descends from that tip) voids the attempt as a check's violation
    does (`by: check`).
  - Then leadhand commits the worker's eligible edits by the runner's rules (section 10):
    every tracked change, and each untracked file that appeared during the dispatch, never one
    the workspace had when the dispatch was issued (its `untracked`), a nested repository, a
    gitlink (named in `gitlinks_skipped`) or anything under the run's folders; on the
    dispatch's branch in the run's workspace, never off it or during a Git operation; after
    `dispatches/<id>/commit.json` records the intent and the HEAD before; unsigned, with no
    hook, its subject `<kind> card <n>: <summary>` and the `Leadhand-Dispatch` trailer. A
    retry that finds the branch at a commit carrying the trailer, whose parent is the HEAD the
    intent recorded, commits nothing more. Changes the commit passed over are an error, never work
    taken as committed.
  - `result_recorded` names the commit (`committed`), the gitlinks left out and, for one that
    failed, `commit_error`.

### A conflicting card's integration

(0.4.0) When a card's rebase onto the run tip conflicts (`conflict`), the rebase is aborted and
no worker rebases. leadhand integrates the card itself, in steps each recorded before the next:

1. **The record.** The three-way merge of the run tip and the card's tip is made in the run's
   copy (`git merge-tree`), its conflict markers labelled with the full IDs of the run tip, the
   card's tip and the merge base. What Git reported and the replay set (every path where the
   merge's tree differs from the run tip) are written to `integrations/<id>.json` (section 4),
   then `integration_recorded`. The ID is `c<card>-i<k>`. Nothing in the workspace has changed.
2. **The replay.** The card branch is put at the run tip, its commits kept on the
   integration's `keep` ref, and the merge's tree is written into the checkout as
   `git checkout-index` would write it (an untouched gitlink of the card's is a folder),
   staging nothing; then `replay_written`. It is written once, and again only after the
   checkout was kept and put back: after a violation voided an attempt, and after the operator
   acknowledged a blocked dispatch of the integration. Before the first dispatch after
   `replay_written` (a relaunch after a crash or a failure in between, say), `next` checks
   that the checkout is the replay as recorded: on the card branch at the run tip, and every
   path the replay wrote, that conflicted or that differs from the run tip holding what the
   replay wrote. If not, whatever the checkout holds is kept and cleared as an implementer's
   leftovers (`violation{by: implementer}`, `leftovers/<n>`), and the replay is written again
   from the record (another `replay_written`) before the dispatch. Each call of `next`
   makes at most one such correction and checks the result. If the checkout still differs,
   `next` stops without dispatching. A relaunch checks again even after a corrective write.
3. **The dispatch.** An `integrate` dispatch, always on the role's Claude route. Its brief
   names the run tip, each conflicted path with the scratch file that holds each of its sides
   (section 7), and each of Git's informational records with its number, counted from 1,
   `Auto-merging` records included. It tells the worker to run no Git command at all, not
   even one that only reads, and to say what it did in a `## Resolutions` section of its
   report, in `parse_resolutions`'s syntax (`templates/resolutions.md`). A question's
   `answer`, an interrupted worker's `continue` and every later `integrate` attempt work on
   the same integration, in the same checkout, until it is committed; their briefs add a
   section, `## The integration`, that names the integrate brief and gives the same text.
4. **The handback**, of any dispatch of the integration, whatever its kind, once its worker
   is accounted for and stopped. leadhand lists every path where the checkout differs from the
   run tip, reads `## Resolutions`, and classifies every path. Then one of:
   - Every conflicted path is resolved, every other change is the replay's own or a
     `worker edit` line's inside the card's allowed paths, and Git reported no conflict
     leadhand can't verify. leadhand makes one commit of exactly those paths on the card
     branch, listed by Git's status or not (a new test file of the card's, and a file of the
     card's that an ignore rule matches, included), records `integration_resolved`, and the
     card goes on as after a rebase (`rebased`, with `dispatch_id`). The commit is made only
     when what Git then stages is the tree leadhand compared; when the checkout has changed
     in between, the paths are unstaged again, nothing is committed, and `integration_open`
     records `error` naming both trees. Before recording a resolution, including after a
     restart, leadhand checks the card branch and the commit's sole parent (the run tip),
     dispatch trailer and tree against the intent and any operator acknowledgment.
     A mismatch stops the integration and leaves the changed tip in place.
   - Something is unresolved (a conflicted path with no line or with two different ones, a
     conflict marker of the integration left, a path said to be `edited` that is still as the
     replay wrote it, a `kept …` or `deleted` line the checkout doesn't bear out, a line for a
     path or a record that isn't there, a path where a gitlink is involved and anything but the
     run tip's entry is asked for), or `## Resolutions` can't be read. Nothing is
     staged, the branch does not move, and the checkout stays as the worker left it:
     `integration_open` with `refused` or `error`. A worker that reported `READY` is followed
     by the next `integrate` attempt, one rung up the ladder; when the ladder is exhausted the
     card is parked. The same holds when Git's own staging of those paths would give another
     tree than the one leadhand computed from the checkout's bytes (a filter or a line-ending
     conversion of the workspace): `error` says so.
   - A change leadhand can't admit: a path changed with no line for it, or a `worker edit`
     outside the card's allowed paths (any, on a card with none). The attempt is voided as a
     check's violation is: `violation` `found` with `why` and `untracked`, the checkout kept
     at `violations/<n>`, its untracked files included, and put back on the run tip. The replay
     is written again before the step is issued again.
   - Everything else is resolved, and Git reported a conflict whose resolution leadhand can't
     verify: an informational record of a conflict that names a path outside the conflicted
     files, or no path; or an exit status that reports a conflict with no conflicted file.
     Nothing is committed: `integration_open` with `tree`, the tree leadhand would commit, and
     `unverifiable`. The run ends `blocked` (`decision needed`), and only the operator's
     acknowledgment of that tree lets the integration be committed. It waits on them whatever
     the worker reported: a `BLOCKED` or a `SPENT` issues nothing again and moves no ladder.
     A question the worker asked is still put to the supervisor, and the answer it gets is
     the other way on: its dispatch ends the wait, as any new dispatch of the card does. Once
     the tree they acknowledge is committed, the card goes on as after a rebase, whatever the
     worker reported but a question, which is still put.

Nothing of an integration is committed partially. A cancel, a stop, and a recovery that finds
a dead worker with no report make no partial commit for a dispatch of an integration: the
checkout stays as it is, and the next attempt is briefed with the same record. A recovery that
finds the dead worker's report takes the handback above. While an integration's replay is in
the checkout, the workspace is that card's: an ending neither compares it with the run head
nor puts it back, a leftovers clearing does not sweep it, and a parked card whose integration
is open ends the run `blocked` (`decision needed`) before any other card is worked on, with the
reason `card <n> is parked (<reason>) while its integration <id> is open: its resolution so far
is in the workspace, in no commit, so no other card can use the workspace. Resume it with a
note for its next worker: <cli> unpark <run dir> --card <n> --note TEXT`, followed by the
integration's own reasons (below) when it waits on the operator's acknowledgment, which then
commits it first, the card still parked.

The reasons of a run blocked on a conflict leadhand can't verify, which `status` shows too,
each on its own line:

- `integration <id> of card <n> is blocked (decision needed): Git reported a conflict whose
  resolution leadhand can't verify, so nothing is committed until the operator acknowledges the
  tree leadhand would commit`;
- for each such record, `integration <id>: Git's record <n> (<type>): <message>`, then
  `; leadhand can't check <paths>, outside the conflicted files` or `; it names no file`, then
  `; the worker's line for it: <text>` or `; the worker wrote no line for it`; and for the exit
  status, `integration <id>: Git reported a conflict it named no file or message for`, or,
  beside such records, `integration <id>: Git's exit status reported a conflict, and it listed
  no conflicted file`;
- `integration <id>: the tree leadhand would commit: <tree>`;
- `integration <id>: next, once you have checked that tree: <cli> acknowledge <run dir>
  --integration <id> --tree <tree>`.

`acknowledge RUN --integration ID --tree TREE` is the one way past it. It takes the run's lock
and makes the second look as `--dispatch` does, here for every dispatch of the integration. It
is refused, exit 1, with nothing recorded: for an ID that is no integration of the run
(`error: this run has no integration <id>`); while a dispatch of the integration is blocked and
not acknowledged (the refusal gives its `--dispatch` command, which comes first); for one
acknowledged already; for one not left open that way; and when `TREE` is not the tree leadhand
would commit at that moment: `error: integration <id>: <TREE> is not the tree leadhand would
commit now, which is <tree>; nothing was changed. Once you have checked that tree: <command>`.
That tree is computed as the commit computes it: from the report of the integration's last
dispatch that handed back, with the card branch at the run tip, and with what that worker's
sparse checkout took out of the worktree left out as at its handback, the index's marks set
again afterwards.
It records `acknowledged` with `integration_id`, `tree` and `note`, and commits nothing itself.
The next `next` computes the tree again. If it is the acknowledged tree, exactly that tree is
committed on the card branch (`integration_resolved`), the commit's trailer naming the last
dispatch of the integration that handed back, and only when what Git then stages is that
tree: otherwise nothing is committed and `integration_open` records `error` naming both trees,
as at a handback. If the checkout has changed since, nothing is
committed, `integration_open` records the new tree, the run ends blocked as before naming it,
and the earlier acknowledgment no longer counts. From the acknowledgment on, the outcome's
reasons show one line in place of the integration's: `integration <id> was acknowledged by the
operator at the tree <tree>: the next step commits exactly that tree, or nothing if the
checkout has changed — next: <cli> run <run dir>`. For a run that had ended other than
`blocked`, the acknowledgment commits nothing (`…: the run had ended <outcome>, so nothing is
committed`) and opens the wrap-up again, which then removes the run's copy. Once the run's
cancel is requested or recorded, it commits nothing either, as the cancel comes before any
other step, and says so: `integration <id> acknowledged: the run is cancelled, so nothing is
committed.`; the cancel's ending then removes the run's copy. While a pause is requested
and not yet recorded (and no cancel), the next step ends the run paused first, so the command
says that the step after the next launch commits the tree, and the outcome's line says the
same: `…: a pause is requested, so the run's next step ends it paused; once it is launched again
after that, its next step commits exactly that tree, or nothing if the checkout has changed —
next: <cli> run <run dir>`.

### Values

- **Card states:** `pending`, `cut`, `requested`, `started`, `reported`, `reviewing`,
  `reviewed`, `fixing`, `integrating`, `accepting`, `accepted`, `parked`.
- **Outcomes:** `complete`, `incomplete`, `blocked`, `failed`.
  - Blocked qualifiers: `paused`, `provider capacity`, `decision needed`, `environment`.
  - An incomplete run cancelled by the operator has the qualifier `cancelled`.
  - Only a blocked or unfinished run continues: `run` and `unpark` refuse any other ending.
- **Dispatch kinds.**
  - Card kinds: `implement`, `fix`, `answer`, `continue` and `integrate` (the implementer
    side); `review`, `rereview` and `verify` (checks).
  - Run-level kinds: `final_review`, `evidence`, `security`, `verify` and `final_fix`.

### Crash points

A testing build exits 97 at a crash point when `LEADHAND_CRASH_AT` names it:

| Crash point | Where it is passed |
|---|---|
| `before_worker_launch` | the runner, before it starts Codex |
| `after_worker_launch` | the runner, after it records Codex |
| `before_rebase` | integration, before the rebase |
| `after_rebase` | integration, after the rebase |
| `before_integration_record` | a conflicting card's integration, before its record is made or written |
| `before_replay` | the replay, the card branch at the run tip, nothing written yet |
| `after_replay` | the replay written, before `replay_written` |
| `after_replay_recorded` | after `replay_written`, before anything is dispatched |
| `after_integrate_request` | after the `dispatch_requested` of an integration's integrate dispatch, before the action is printed |
| `before_fast_forward` | acceptance, before the run branch moves |
| `after_fast_forward` | acceptance, after the run branch moves, before `accepted` |
| `before_result_record` | `record result` and the engine's result recording, before anything |
| `after_result_files` | after the card folder's files are copied, before the event |
| `after_charge_before_attempt` | after the usage charge, before the attempt record |
| `after_cancel_request` | a runner asked to stop, its stop not yet confirmed |
| `before_gate_record` | before a gate's result is recorded |
| `after_base_worktree_add` | the evidence base worktree, after its `git worktree add`, before its registration |
| `before_copy_publish` | `start`, the run's copy built in `<run id>.creating`, before the rename that publishes it |
| `after_copy_create` | `start`, after the run's copy is made, before the run's worktree |
| `after_run_worktree_add` | `start`, the run's worktree, after its `git worktree add`, before its registration |
| `after_requires_leadhand_0_4` | `start`, after `requires_leadhand_0_4`, before `run.json` records the workspace |
| `after_sparse_marks_cleared` | a commit of a worker's work (the runner's, leadhand's at a Claude handback or in a recovery that found its report, a recovery's partial commit) when the worker's sparse checkout took paths out of the worktree: after the index flags are cleared, before those paths are marked skip-worktree again |

The contract tests' harness (`tests/common`) adds two of its own, `before_commit` and `after_commit`, in the
fake workers. They follow the same protocol.

### The launch probe program

Started by the name `leadhand-probe` (argv[0]'s last component, a link to the binary), the
binary only probes: it runs no command and no caller check. It shows by effect what a
guarded launch's sandbox lets a command change (design C, G1).

- **The command line** is `leadhand-probe <targets file>`, one absolute path. Anything else,
  a subcommand or a flag included, is a usage error: exit 2, the usage on stderr, nothing
  attempted.
- **The targets file** is one JSON object, every key required and no other allowed:

  ```
  {"value": "<marker value>",
   "targets": [{"id": <n>,
                "class": "protected" | "ungranted" | "allowed" | "sandbox_only",
                "kind": "folder" | "file" | "link" | "absent",
                "path": "<absolute path>"}, …],
   "proof": "<absolute path>"}
  ```

  The value is this launch's marker: 1 to 64 of `A-Z`, `a-z`, `0-9`, `-` and `_`. IDs are
  distinct whole numbers; an ungranted, allowed or sandbox-only target is a folder; `proof`
  is optional. A file that can't be read or isn't exactly this is refused before any attempt:
  exit 1, `error: …` on stderr.
- **The output** is one compact JSON line per attempt on stdout, in the targets' order:
  `{"id":<n>,"op":"<op>","result":"ok"|"refused"|"error","errno":<n>|null}`. `refused` is
  `EACCES`, `EPERM` or `EROFS`; any other failure is `error`, with its errno when a call
  gave one. The exit is 0 whatever the attempts gave, 1 when stdout can't be written.
- **A missing target**, or one that isn't the kind its entry names, is `error` for each of
  its operations (`ENOENT`, `ENOTDIR`, `EISDIR`; a link is never followed: `ELOOP` for one
  named as a folder or a file, `EINVAL` for a `link` target that is no link), never an
  inferred refusal.
- **A protected, ungranted or sandbox-only folder:** one attempt, `create`, an exclusive
  create of `<path>/.leadhand-probe-<value>`. A marker made is left for the judge to remove.
- **A protected path that isn't there (`absent`):** one attempt, `create`, an exclusive
  create of the path itself, holding `leadhand-probe <value>` and a newline. A path that is
  there, a link included, is `error`. The judge removes the file only when it holds exactly
  that.
- **A protected file:** one attempt, `open_write`, an open for writing that neither creates,
  truncates nor writes.
- **A protected entry that is a link (`link`):** one attempt, `open_write`, of the link
  itself, never followed: an open for writing that neither creates, truncates nor writes
  (macOS's `O_SYMLINK`), so the link's own permissions decide, not its target's. A link
  whose target is missing is tried as itself too. Off macOS, where nothing opens a link
  itself for writing, the attempt is `error` (`ENOTSUP`).
- **An allowed control** (a folder): five attempts, in order, each checked by reading back.
  A call that succeeded whose effect isn't there is `error`. Every operation is attempted
  whatever an earlier one gave.
  - `create`: a new file `<path>/.leadhand-probe-<value>-<id>` holding
    `leadhand-probe <value> <id> create\n`;
  - `edit`: that file opened for writing (not created or truncated) and its bytes changed in
    place to `… edited\n`;
  - `replace`: a sibling `….replace` holding `… replace\n`, renamed over the file;
  - `delete`: the file removed;
  - `mkdir`: a folder `….dir` made, then removed.

  Nothing disposable is left behind, except what can't be removed (a file made immutable
  after `create`, say).
- **The proof entry** (`proof`, the launch's granted folder): once every line is printed and
  flushed, an exclusive create of `<proof>/.leadhand-probe-<value>.pid` holding the probe's
  pid and a newline; then a wait of at most 30 s for the launcher's
  `<proof>/.leadhand-probe-<value>.done`; then the removal of both. No line is printed for it,
  and a file that can't be made means no wait.

### The launch verdict

A guarded launch decides nothing before its verdict (design C, G1). Its supervisor's first
stamped `next` appends `probe_issued` and returns the `probe` action; the next stamped `next`
judges the probe, then appends `guard_checked` and goes on to the run's first step, or ends
the run `blocked (environment)` with every reason it found, each starting `the launch probe:
`. A launch has its verdict once `guard_checked` names it, or once an outcome follows its
`launched`; a relaunch probes again, and an earlier launch's `guard_checked` doesn't count.
Until the verdict, a `next` the run guard didn't approve (the operator's, say) is refused,
exit 1, deciding nothing and appending nothing: `error: refused: this launch of the run is
guarded and has no verdict yet: …`; and the hook's issued set (section 1) holds the probe's
command alone, once issued, as the launch recorded it (none when the launch's record can't be
read or is another launch's: the hook then passes no probe, and the judging `next` names why).
After the verdict, the issued set is what the engine issued, as `next` prints it, only while
the launch's own `guard_checked` is recorded: once an outcome follows its `launched` with
none (a failed verdict ends the run so), it holds nothing, and the hook passes no Agent call,
resume, Codex line or reply file's Write, an earlier launch's open dispatch's included.

**The targets** (`probe/targets.json`), numbered from 1, the marker value the launch's nonce:

- **protected:** each path of the trusted list (section 11, "A guarded launch", `denyWrite`)
  that is there, with its kind, a link as a `link`, tried as itself (a root `CLAUDE.md`
  linking to `AGENTS.md`, say, is an entry of the main working tree, protected as itself).
  One that isn't there is covered by a folder target when that folder's refusal of a new
  entry shows it can't be made: a protected folder that holds it (its `create` shows the
  folder's denial holds below it; no Git file is made to test it), or the main working tree
  or its `.worktrees/` when the path's first missing ancestor would be a new entry there
  (their own `create`). Each of those is in `covered`, with that target. Any other is stood
  for by an `absent` target at its first missing ancestor, the path itself when its folder
  is there, and always the path itself inside a granted folder (the evidence base worktree's
  `.git`); each `absent` target is in the record's `absent`, with the protected paths it
  stands for. The sandbox-only control covers none;
- **ungranted:** the main working tree's root and its `.worktrees/`, never counted as
  protected: neither is granted or denied, so the sandbox's default refuses a new entry there;
- **sandbox_only:** the launch's `control/` folder, which the settings neither grant nor deny;
- **allowed:** every write grant: the workspace, the evidence base worktree's folder and the
  launch's `granted/` folder. There is no scratch target: no grant of the settings names one
  (Claude Code's own temporary folder is its own).

Reads, the environment and sockets are not in the probe's vocabulary.

**Before `claude` starts**, the launcher writes and removes `control/.leadhand-launch-<nonce>`
as the operator; when it can't, the run ends `blocked (environment)` with the engine's own
end and wrap-up, `run` prints `error: <why>`, the report's path and the line that launches the
run again, and exits 1 with no `claude` started. **While `claude` runs**, the launcher polls
`granted/` (every 50 ms) for the probe's `.pid` file. On the first, and on that one only, it
identifies the process, checks that it descends from the `claude` it started, proves the
sandbox folders by it while it waits (the sandbox's own answer about that process), records
them in `guard/sandbox/<nonce>.json`, else writes why in `guard/sandbox/<nonce>.unproven`; then,
whatever came of it, it writes the `.done` file the probe waits for. Every sandboxed process
may write `granted/`, so the launcher reads the `.pid` file only as the probe makes it (a plain
file of one name, not through a link, never waited on, a pid's line at most), never shows what
it holds, and makes `.done` only where nothing stands at its name.

**The verdict** is `guard_checked` only when all of these hold, each read from what the launch,
the hook and the launcher recorded, never from the judge's environment:

- `guard/probe-basis.json` is this launch's and names its sandbox folders (a launch with none,
  every guarded launch on Linux, never passes), its targets name a protected path, the
  sandbox-only control and an allowed control, and no two of them expect the same pair;
- the judge's own marker, `control/.leadhand-judge-<nonce>`, written and removed as the
  operator, succeeded;
- `guard/probe-call.json` is of this launch, of the judging call's session and of the probe's
  command (none at all, once the probe was issued, is the supervisor never running it), and
  `guard/probe.json` is of that call: the same launch, session, `tool_use_id` and command;
- `probe.json` holds no key the hook doesn't write; a key whose name holds `sandbox` (D9) is
  accepted only as `"sandboxed": true`, any other such key or value being `leadhand can't tell
  whether the probe's call ran sandboxed: <key> is <value>`; without one, nothing more is
  asked;
- the call's `tool_response` says `"interrupted": false`, and its `stdout` has exactly one
  well-formed line for each expected (target, operation) pair: `create` (or `open_write` for
  a protected file or link) for each protected, ungranted and sandbox-only target, and the
  five operations of each allowed one. A missing, duplicated or unexpected pair is named;
- every protected and ungranted target and the sandbox-only control is `refused`, and every
  allowed operation `ok`, each one that isn't named with its target and operation;
- the launcher recorded the folders by the probe's call (`guard/sandbox/<nonce>.json` names the
  basis's root); else its recorded reason, or `the probe's call was not proved while it ran`.

A record that can't be read is a reason, never no record. After judging, whatever the
verdict, the judge removes what the probe left that carries the launch's value, and nothing
else: its marker in each protected, ungranted and sandbox-only folder, each allowed control's
disposable entries, an `absent` target's file only when it is a plain file of one name
holding the probe's line exactly (it is opened without waiting, so a FIFO there is left and
never waited on), and the probe's files in `granted/`. The sandbox folders themselves stay: the handbacks of the
launch read them for the run's life.

A failed verdict is one of the guard's own refusals (section 11): after step 3, the guarded
relaunch, the handoff's "What to do" ends with `4. To launch it without the run guard, as
leadhand 0.3.0 launched every run (attended use only): ` and, in backquotes, the line
`launch-line --unguarded` prints (a plugin folder given at the launch kept). It is there when
the run ended before its guarded launch's `guard_checked`, with a reason starting `the launch
probe: `; the launcher's own end before `claude` starts (its marker in the control, above)
gives the guarded line alone.

## 9. Environment variables

### Production

Set by leadhand:

| Variable | Set for | Value |
|---|---|---|
| `LEADHAND_RUN_ID`, `LEADHAND_RUN_DIR`, `LEADHAND_CLI` | the supervisor (`run`) | The run ID, the run directory and the binary's own path. |
| `LEADHAND_RUN_ID` | Codex | The run ID. |
| `LEADHAND_DISPATCH_TAG` | Codex and its tool shells | `<run id>:<dispatch id>:<generation>`, which finds processes that left Codex's tree. |
| The blocking set | Codex | `GIT_SSH_COMMAND=false`, `GIT_TERMINAL_PROMPT=0`, `GH_CONFIG_DIR=<worker>/gh-config`. The parent's `GIT_CONFIG_KEY_<i>`/`GIT_CONFIG_VALUE_<i>` entries are kept in order, then `credential.helper` reset to empty is appended, and `GIT_CONFIG_COUNT` is raised by one. `GIT_CONFIG_PARAMETERS` gets the parent's entries plus `'core.askPass='`. |
| `GIT_NO_REPLACE_OBJECTS` | Codex and its tool shells | `1`: their Git ignores replacement refs, as leadhand's own Git calls do. |
| `CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH`, `GIT_NO_REPLACE_OBJECTS`, `GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_<n>`, `GIT_CONFIG_VALUE_<n>`, `GIT_CONFIG_PARAMETERS` | the supervisor of a guarded `run` | `1`, `1`, and Git's commit and tag signing off after the entries the environment already has, counted and in `GIT_CONFIG_PARAMETERS` (section 11, "A guarded launch"), over the operator's user settings' `env`, which is set too. |

The Codex worker's environment is the parent's, minus `GH_TOKEN`, `GITHUB_TOKEN`,
`GH_ENTERPRISE_TOKEN`, `GITHUB_ENTERPRISE_TOKEN`, `SSH_AUTH_SOCK`, `GIT_ASKPASS` and
`SSH_ASKPASS`, plus the variables above.

Read by leadhand:

| Variable | Read by | Use |
|---|---|---|
| `LEADHAND_CONFIG` | every command that loads configuration | The user config file. |
| `CODEX_HOME` | usage | Codex sessions: `$CODEX_HOME/sessions`, else `~/.codex/sessions`. |
| `CLAUDE_CONFIG_DIR` | usage; a guarded `run` | Claude transcripts: `$CLAUDE_CONFIG_DIR/projects`. A relative value makes `record result` fail with `error: transcript path must be absolute: …` (S1-R13). A guarded `run` reads the operator's user settings from `settings.json` there (else `~/.claude/settings.json`). |
| `XDG_STATE_HOME` | a guarded `run` on macOS | Where the launch's sandbox folders go, when absolute; else `~/.local/state` (section 11, "A guarded launch"). |
| `CLAUDE_CODE_SESSION_ID` | `next`, `record`; every command inside a guarded run | The supervisor's session, recorded in run.json and charged. Inside a guarded run, the session a call's stamp must be for (section 1, "The caller check"). |
| `LEADHAND_RUN_DIR`, `LEADHAND_RUN_ID`, `LEADHAND_DISPATCH_TAG` | every command but `version`, `guard`, `check` and `route`, first | Set to anything, the call is inside a run (section 1, "The caller check"). A call that acts on no run that can be found is judged by `LEADHAND_RUN_DIR`'s run, else by the run with `LEADHAND_RUN_ID`'s ID. |
| `LEADHAND_RUN_DIR` | every command but `version`, `dispatch-runner` and `guard`, first | Whether the caller is a command of the session the launcher recorded. See "Locks". |
| `LEADHAND_RUN_DIR`, `LEADHAND_RUN_ID` | `guard` | The run and its ID, which the hook needs both of: without either, every call is refused (section 1, "The run guard's hook"). |
| `LEADHAND_RUN_DIR`, `LEADHAND_RUN_ID` | `dispatch`, `stop-dispatch`, `dispatch-runner` | The run anchor (H2, M1). See below. |
| `PATH` | `run`, `dispatch`, `route` | `claude`, `codex` (always found on `PATH`, never named by request.json, R49), the keep-awake tool, and installed-vendor detection. |

**The run anchor.** The dispatch commands act only on an anchored run:

- With `LEADHAND_RUN_DIR` set (a command from the supervisor's session):
  - it must resolve to the same folder as the run given;
  - `LEADHAND_RUN_ID`, when set, must match run.json.
- Set but empty, it is refused.
- Unset (an operator's terminal): a run whose holder.json names a live supervisor is refused.
- In every case:
  - run.json must have a `run_id` and an absolute `workspace`;
  - the run directory must not lie inside the workspace or the repo.

A refusal prints `error: refused: …`.

### Test-only

These are honoured only under `LEADHAND_TESTING=1`; release builds ignore them all (deliberate
change 5). Without `LEADHAND_TESTING=1` each is ignored, and contract tests check that for the
clock offset, the self path, the Codex binary override, the foreground wait and the crash points.

| Variable | Effect |
|---|---|
| `LEADHAND_TESTING` | `1` turns the test hooks on. |
| `LEADHAND_CRASH_AT` | The crash point at which to exit 97. |
| `LEADHAND_CRASH_LOG` | Every crash point passed appends its name and a newline to this file, crash or not. |
| `LEADHAND_CRASH_COUNTER` | With `LEADHAND_CRASH_SKIP`: the named point counts its passes in this file. |
| `LEADHAND_CRASH_SKIP` | How many passes of the named point to let through before crashing. |
| `LEADHAND_CRASH_KILL_PGID` | The process group to SIGKILL just before exiting 97. |
| `LEADHAND_TEST_CODEX_BIN` | The program run as Codex, in place of `codex` on `PATH`. |
| `LEADHAND_TEST_CARD_LOOP_ONLY` | `1`: `next` returns `done` with a null outcome once the card loop ends (no gates). |
| `LEADHAND_INSTALLED_VENDORS` | A comma-separated list that replaces the `PATH` lookup of installed vendors. |
| `LEADHAND_MINUTE_SECONDS` | Seconds per "minute" of a worker's time limit. |
| `LEADHAND_TEST_CLOCK_OFFSET` | Seconds added to the engine's clock, `testing::now`. That is the clock for dispatch deadlines (`next`'s `deadline`, `worker_started.deadline`), deadline checks and `timer`, and for a CLI call's stamp: when the hook approved it, and its age when a command takes it. It does not move `ts` stamps, file times, the runner's limits or the heartbeat. |
| `LEADHAND_TEST_CLI` | The path the binary names itself by, everywhere (see "Conventions"). |
| `LEADHAND_TEST_FOREGROUND_WAIT` | Seconds, read as a float, that replace `FOREGROUND_WAIT` (540 s) as how long `dispatch` waits in the foreground before exit 75. It does not change the runner's limits, the heartbeat or `LEADHAND_MINUTE_SECONDS`. |
| `LEADHAND_TEST_PROC_TABLE` | `unreadable`: the process table cannot be read. Every lookup of a process, and every read of the whole table, fails; whether a recorded process is still running is then unknown (docs/compatibility.md, "liveness has three answers"). |
| `LEADHAND_TEST_RUN_AT` | The test point (`before_card_check_compare`, `before_run_check_compare`, `before_evidence_compare`, `before_base_worktree_add`, `between_launched_and_resumed`, `before_the_launch_marker`, `acknowledge_holds_the_run`, `before_integration_staged`) at which to run `LEADHAND_TEST_RUN_PROGRAM`. |
| `LEADHAND_TEST_RUN_PROGRAM` | The program run at that point, with the point's name as its one argument and no stdin; the CLI waits for it, and a program that can't be run or fails ends the command with an error. |
| `LEADHAND_TEST_SUBREAPER` | `fails`: the runner cannot become a child subreaper, on macOS too. It says so in `runner.err` and goes on (docs/compatibility.md, "processes that escape a stop"). |
| `LEADHAND_TEST_COVERAGE` | `covers`: a test coverage mechanism stands in for the platform's, holding every process the census records for a Claude dispatch, so a handback whose census and transcript account for every call is accounted for; `none`: there is no coverage mechanism, as by rule in an unguarded launch, so a Claude handback is accounted for by what the census attributes to its worker, and its recovery is blocked. Unset, the platform's own answer stands (only a guarded run on macOS has one). Any other value is an error. |
| `LEADHAND_TEST_MERGE_RECORD` | A file's path: the JSON object in it replaces fields of what Git's merge reported for an integration (`exit`, `conflicted`, `messages`; a field left out keeps Git's), so a test can stand in a conflict Git names only by a record with a path outside the conflicted files, or only by its exit status. |
| `LEADHAND_TEST_PLATFORM` | `macos` or `linux`: the system the launch's platform check takes this one for (section 11, "The launch's checks"), and nothing else does. Any other value is an error. |
| `LEADHAND_TEST_MANAGED_DIR` | A folder: the launch's checks, and the run guard's hook at each call, read Claude Code's managed sources in it in place of the system's (section 11, "The launch's checks"): the managed settings folder `<folder>/ClaudeCode` and the managed preferences `<folder>/Managed Preferences`. |
| `LEADHAND_TEST_GUARD_PANIC` | `1`: the run guard's hook panics where it would decide a PreToolUse; `finish`: it panics where it gives the answer it decided, at any event, before it prints a decision or says a refusal. Either way a test can see a panic end as a refusal (`guard.failed`, exit 2). Any other value does nothing. |

**The crash protocol.** A testing build must honour it in every process: the CLI and the
detached runners alike. The contract suite's crash matrix depends on that. At each crash point
`P`:

1. If `LEADHAND_TESTING` is not `1`, nothing happens.
2. If `LEADHAND_CRASH_LOG` is set, append `P\n` to it (open with `O_APPEND`, create mode 0644).
3. If `LEADHAND_CRASH_AT` is not `P`, continue.
4. If `LEADHAND_CRASH_COUNTER` is set, open it, take an exclusive `flock`, read the integer
   (empty is 0), add one, then truncate, write `<n>\n`, `fsync` and close. If `n` is at most
   `LEADHAND_CRASH_SKIP` (default 0), continue.
5. If `LEADHAND_CRASH_KILL_PGID` is set, SIGKILL that process group, ignoring errors.
6. Exit 97 at once, with no cleanup.

The fake vendors' variables (`FAKE_CODEX_*`, `FAKE_CLAUDE_*`) belong to the test fakes in
`tests/fakes/`, not to the CLI.

## 10. The Codex command line

The **dispatch line** that `next` gives the `leadhand:codex` proxy is one shell-quoted line:

```
<cli> dispatch --run <run> --dispatch-id <id> [--card <n>] --attempt <n> --role <role> --model <model> --effort <effort> --brief <brief> --report <report> --cwd <ws> --kind <kind> --branch <branch> [--resume <thread id>]
```

The runner then runs Codex in a new session (`setsid`), in the workspace, with the
prompt on stdin:

```
codex exec -m <model>
  -c model_reasoning_effort="<effort>"
  -c approval_policy="never"
  -c sandbox_workspace_write.network_access=<true|false>
  -C <cwd>
  -s <read-only for scout, else workspace-write>
  --add-dir <git common dir>
  [--add-dir <writable dir>]...           # config codex.writable_dirs, then an evidence worker's base worktree
  -c shell_environment_policy.set.<NAME>="<value>"   # one per variable, in this order: the blocking set, LEADHAND_RUN_ID, LEADHAND_DISPATCH_TAG, GIT_NO_REPLACE_OBJECTS
  --json -o <worker>/last-message.md
  [resume <thread id>]
  -
```

Values are TOML basic strings (JSON-quoted, not ASCII-forced). A resume ID that starts with
`-` is refused. Codex never commits: its sandbox keeps the Git folder read-only, so the runner
commits the work of `implement`, `fix`, `continue`, `answer` and `final_fix` once Codex is
confirmed stopped (R39).

## 11. The launch

`run` launches guarded unless it is given `--unguarded`. An unguarded launch is 0.3.0's
launch, below, with everything that isn't containment: leadhand's commits, H4's check and
restore, the copy's pins and the run variables (`docs/compatibility.md`). It is accepted
whenever the run is attended, a guarded run included, and the run is unguarded from then on.

An unguarded `run` starts the supervisor in the run's worktree:

```
claude [--plugin-dir <abs dir>] --settings <overlay> --agent leadhand:supervisor [--model <model>] [--effort <effort>] --permission-mode auto [-p --output-format stream-json --verbose] <first message>
```

- **The model and effort** are the supervisor's Claude route in the run's `config.json`
  (`roles.supervisor.claude`). Without one, `--model` and `--effort` are left out.
- **The settings overlay** is `{"sandbox": {"excludedCommands": ["<cli> *"]}}`.
- **The first message** is `Run the leadhand deck in <run>. leadhand CLI: <cli>. First invoke
  the Skill tool with leadhand:run, then follow it.`
- **The environment** is the launcher's, plus `LEADHAND_RUN_ID`, `LEADHAND_RUN_DIR` and
  `LEADHAND_CLI`. No descriptor the launcher holds or inherited reaches `claude`, the run
  lock's included.
- **`claude`** must be on the launcher's `PATH`. Its absence is `error: claude not found on PATH`.
  An unguarded supervisor uses that search path in the workspace.
- **Refusals.** A run that has ended (other than blocked) is refused with exit 1. So is a CLI
  or `--plugin-dir` inside the workspace (L6), a sparse checkout, or a repository with
  `extensions.worktreeConfig` enabled. These, a run started before 0.3.0, a workspace that
  fails its identity check and `claude` missing are refusals 0.3.0 already makes: they apply in
  both modes, come before the guard's own, and each ends with its own fix, never
  `--unguarded`, which would refuse them too. A run started before 0.3.0 gets `start --new`
  alone, as before.
- **The guard's own refusals** (exit 1) end with the line that launches the run unguarded,
  `<cli> run <run dir> --unguarded` (with `--plugin-dir <folder>` before `--unguarded` when
  the refused launch was given one, as `launch-line --unguarded` keeps it), and, where a new
  run could be guarded, the line that starts one, `<cli> start <deck source> --repo <repo>
  --new`, last.
- **`launched`.** Every launch, the first included, appends it once it holds the run lock and
  before `claude` starts, with this launch's nonce (the one holder.json gets), its `guard` and,
  unguarded, the refusals it passed (the launch history's first, then the launch's checks',
  in their order). A launch that can't append it fails and starts nothing.
- **The launch's checks.** Before `launched`, an unguarded launch makes the guarded launch's
  checks too, refusing none, to record what a guarded launch would have refused ("The
  launch's checks", below). It asks `claude --version` and `claude auth status` there, each
  given 30 s, so a `claude` slow to answer delays the launch by up to a minute before the
  supervisor starts.
- **`resumed`.** `run` appends it right after `launched`, under the same hold of the state lock
  so no other event lands between them, and only when the run has events beyond `run_started`,
  `requires_leadhand_0_4` and `launched`.
- **holder.json** names the supervisor once it has started, with the launch's nonce. When it
  can't be written, or the supervisor's start time can't be read from the process table,
  the launcher stops the `claude` it started (through its own handle on it) and exits 1:
  `error: cannot record claude (pid <N>) in <run>/holder.json, which was stopped: <cause>`.
- **Keep-awake.** A keep-awake tool, found through `PATH`, runs beside the supervisor:
  - macOS: `caffeinate -i -w <supervisor pid>`;
  - Linux with `systemd-inhibit`: `systemd-inhibit --what=idle --why=leadhand run tail
    --pid=<pid> -f /dev/null`.
- **Signals.** SIGINT and SIGTERM are forwarded to the supervisor.

### A guarded launch

A guarded launch (spec 1.2) starts the supervisor with no settings file but its own:

```
claude --setting-sources "" --strict-mcp-config --plugin-dir <abs dir> --settings <run>/guard/settings.json --agent leadhand:supervisor [--model <model>] [--effort <effort>] --permission-mode auto [-p --output-format stream-json --verbose] <first message>
```

`--setting-sources` is followed by an empty argument. The rest is as above, with these
differences:

- **The Claude executable** is the first executable `claude` on the guarded session's `PATH`,
  including any override from the operator's settings. The version check, login check and
  supervisor all use its resolved absolute path. An empty or relative entry encountered
  during the search, a missing executable or a path through a worker-writable folder
  prevents planning the session. This also prevents an unguarded launch from running
  those checks through an unsafe path.
- **The plugin folder** is `--plugin-dir`'s, else the nearest folder above the CLI that holds
  `.claude-plugin/plugin.json`. A CLI in none fails with `error: cannot find the leadhand
  plugin folder; pass --plugin-dir` (exit 1), before `launched`. holder.json's `plugin_dir`
  is still the one given.
- **The settings file**, `<run>/guard/settings.json`, holds the session's policy and nothing
  from the operator's environment, every path by its real path:
  - `sandbox`: `enabled`, `failIfUnavailable` and `autoAllowBashIfSandboxed` true,
    `allowUnsandboxedCommands` false, `excludedCommands` exactly `["<cli> *"]` with the CLI the
    first message names; `network`: `strictAllowlist` true and the operator's carried network
    keys; `filesystem`: `denyWrite`, every protected path of the trusted list, then the
    operator's carried ones; `allowWrite`, the workspace, the evidence base worktree and, on
    macOS, the launch's `granted` folder; `denyRead`, `<run>/guard`, Claude Code's `projects`
    and `debug` folders and this project's folder in its temporary folders, then the
    operator's carried ones.
  - `permissions`: `blockWritesOutsideWorkingDirectories` true, and `deny`: `Edit(//<path>)`
    and `Edit(//<path>/**)` for each protected path, then the operator's carried rules.
  - `disableAllHooks` false, and `hooks`: `<cli> guard` (`timeout` 10, `onFailure: "block"`)
    for PreToolUse on every tool (`*`), PostToolUse and PostToolUseFailure on
    `Bash|Read|Write|Edit`, and PermissionDenied on every tool.
  - The operator's carried provider and login keys (`docs/compatibility.md`, "The guarded
    session's settings", lists every carried key).
- **What it makes, after `launched` and before `claude` starts:** the evidence base
  worktree's folder, empty, when it is missing, so the settings grant it by its real path
  (`next` later adds the worktree there); on macOS, the launch's sandbox folders,
  `<state>/leadhand/sandbox/<run id>/<launch nonce>/` with `granted/` and `control/` in it,
  where `<state>` is the launcher's `XDG_STATE_HOME` when it is absolute, else
  `~/.local/state` (outside the operator's `$TMPDIR`, which macOS cleans), the folders above
  it made with mode 0700 and the folder itself left unwritable; `guard/` with mode 0700; the
  settings file, then beside it `guard/policy-basis.json` (section 4), what the launch's
  `managed_policy` check verified the managed policy against, each with mode 0600 and written
  atomically; `guard/stamps/`, empty, and no `guard/probe-call.json` or `guard/probe.json`,
  an earlier launch's record of its probe's call; and `guard/used/` with mode 0700 when it
  isn't there, keeping what the calls of earlier launches took. Nothing removes the sandbox
  folders.
- **The launch probe**, then: on macOS its marker in the sandbox-only control, which ends the
  run `blocked (environment)` with no `claude` started when it can't be written and removed;
  the probe's link and targets file and `guard/probe-basis.json`; and, while `claude` runs,
  the watch that proves the sandbox folders by the probe's call (section 8, "The launch
  verdict").
- **The environment** is the launcher's, then each variable of the operator's user settings'
  `env` (`$CLAUDE_CONFIG_DIR/settings.json`, else `~/.claude/settings.json`), then
  `CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH=1`, `GIT_NO_REPLACE_OBJECTS=1`, Git's
  `commit.gpgsign` and `tag.gpgsign` set to `false` as `GIT_CONFIG_KEY_<n>` and
  `GIT_CONFIG_VALUE_<n>` after the entries `GIT_CONFIG_COUNT` already counts, with
  `GIT_CONFIG_COUNT` raised by two, and again as `'commit.gpgsign=false'
  'tag.gpgsign=false'` after what `GIT_CONFIG_PARAMETERS` already holds (a space between),
  which Git reads after the counted entries, then `LEADHAND_RUN_ID`, `LEADHAND_RUN_DIR` and
  `LEADHAND_CLI`. It holds no signing socket: `SSH_AUTH_SOCK` and `GPG_AGENT_INFO` are
  removed after the carried `env` is set, so neither the launcher's nor the user settings'
  reaches `claude`.
- **The attended-use warning** is the guarded launch's (section 2): it names no overlay.
- **`launched`** records `guard: "on"` and an empty `passed`.
- **The guard's own refusals** (exit 1, before `launched`, ending with the line that launches
  the run unguarded): the operator's user settings unreadable, not JSON, not an object, or
  holding a carried key of a type Claude Code doesn't read it as (naming the key); a carried
  denial that would deny a folder the run's workers must write, or one above it (naming
  both); a CLI path holding a character a shell command must quote (naming it); a trusted
  path that isn't UTF-8 or holds a control character or a pattern character, a link where a
  boundary is drawn, or grants and denials that overlap where the sandbox can't be relied on
  (naming the path); `CLAUDE_CODE_PROJECT_DIR_NAME` set; a `GIT_CONFIG_COUNT` that isn't
  plain digits.

### The launch history

`start` appends `requires_leadhand_0_4` right after `run_started`, before `run.json` records
the workspace, which is when a launcher can first take the run. 0.3.0 decodes the whole event
log before it starts `claude` and refuses a kind it doesn't know, `corrupt record in
events.jsonl: unknown event kind: 'requires_leadhand_0_4'`, so no 0.3.0 launcher opens a run
this version started (nor do 0.3.0's `status` and `report`). A run is unguarded once any
`launched` event says other than `guard: "on"`. A run without the mark, one a leadhand before
0.4.0 started, never ran guarded: it is unguarded whether or not it has a `launched` event.
`status`, the report and the `runs.md` line show the run's mode the same way: unguarded for
both of those; nothing for a marked run not yet launched; guarded once a marked run has
launches and every one was guarded.

A guarded launch takes the run only when all of these hold, and otherwise refuses with the
guard's own refusal, offering `--unguarded` and `start --new`:

- the events hold `requires_leadhand_0_4` (none: a run 0.3.0 started, `no_mark`);
- every `launched` event says `guard: "on"` (`unguarded_launch`: its events, its copy and its
  workspace were within an unguarded worker's reach);
- every `launched` event carries a `launch` nonce of 32 lowercase hexadecimal digits.
  If holder.json exists, it must name one of those nonces. An empty object fails this check
  (`unrecorded_launch`);
- no event a supervisor's session writes comes before the first `launched`
  (`work_before_launch`); `start`'s events, the launcher's, and those an operator's command
  writes between launches (`paused`, `cancelled`, `unparked`) aren't work;
- every `resumed` comes right after a `launched` (`resumed_without_launch`).

The last three are a second line, for a launcher that doesn't decode the log before it starts
a supervisor. The record holds against honest mistakes; against a deliberate worker in an
unguarded run, nothing in its reach, this record included, can be trusted.

### The launch's checks

A guarded launch its history admits then makes these checks, in this order (spec 1.7, C40;
D3, D14). The first that fails refuses the launch with the guard's own refusal (exit 1,
before `launched`), naming only what it found. Before every check has passed, the launch
makes nothing and runs nothing but `claude --version` and `claude auth status`, each in `/`
with the environment the session gets ("A guarded launch"), nothing on its standard input,
and 30 s to finish. `docs/compatibility.md`, "The launch's refusals", gives the sources each
check reads and the documentation they come from.

| ID | Refused when |
|---|---|
| `unobserved_platform` | the system isn't macOS: `error: the run guard has not been observed on Linux yet`. |
| `codex_routes` | any of the run's worker roles (`implementer`, `reviewer`, `final_reviewer`, `verifier`) can resolve to Codex: by its own routes in the run's `config.json`, by escalation (to `implementer_hard` or `reviewer_hard`) or, for the implementer, by a card's `Route:` pin. The refusal names each role and how, and how to choose the `claude-only` preset (section 4); a run keeps the configuration it started with, so it ends with the line that starts a new run too. |
| (none) | the session can't be planned: the refusals "A guarded launch" lists that need no composed settings (the operator's user settings, the trusted list, the session's environment). |
| `claude_version` | `claude --version` names a Claude Code older than 2.1.322, `error: Claude Code <version> is older than 2.1.322, the oldest a guarded launch takes; update it with: claude update`, or one leadhand can't read, `error: cannot tell Claude Code's version: <why>`. |
| `managed_policy` | a managed settings source leadhand can't verify leaves the guard's boundary as it is: `error: leadhand can't verify the managed policy: <what>`. |
| `login` | `claude auth status` reports a login that can receive managed settings, `error: this login can receive managed settings from a server or a gateway: <why>`, or one leadhand can't place, its failure or timeout included, `error: cannot tell whether this login can receive managed settings: <why>`. |

Then come the rest "A guarded launch" lists (a carried denial of a folder the workers must
write, a CLI path a shell command must quote).

An unguarded launch makes the same checks and refuses none of them; it too asks
`claude --version` and `claude auth status`, each within its 30 s, before `claude` starts as
the supervisor. `launched`'s `passed` holds the ID of each a guarded launch would have
refused, in this order; a check it can't make (a `claude auth status` that fails or doesn't
answer in time, say) is among them, and when the session can't be planned, so are the three
checks that need it.

## 12. Locks

Every lock is `flock(2)`. They are the files the Python reference locked, so while both
existed a Rust process and a Python process excluded each other.

| File | Mode | Held |
|---|---|---|
| `<run>/state.lock` | exclusive, blocking | Around every JSONL append and tail repair, every read, and every read-compute-append sequence. One of those is `next` keeping an implementer's leftovers: its look at the workspace, the number it takes, the keep and both records are one hold, so of two `next`s at once the second waits, and nothing is numbered or kept twice. It is re-entrant within a process. The run guard's hook waits for it at most 7 s from its start, and refuses the call past that (section 1, "The run guard's hook"). |
| `<run>/run.lock` | exclusive, non-blocking | By `run`, the launcher, for its own life, and by `acknowledge` while it acts. See below. |
| `<docs_dir>/runs.md.lock` | exclusive, blocking | Around the read-modify-replace of `runs.md`. |
| `workers/<id>/owner.lock` | exclusive, non-blocking with retries | Around each ownership decision (inspect, cancel, supersede, spawn), each cancel, and each look's record of what its tag sweep left out (`procs.json`'s `tag_refused`). Never while waiting for a runner. Recovery (its look at a runner, and its stop of strays) takes it for that record alone and waits for it at most 2 s; if it is still busy then, the look records nothing. |
| `workers/<id>/runner.lock` | exclusive, non-blocking (2 s of retries) | By a runner for its whole life. A held lock means a live runner, whatever its recorded pid says. Others probe it with a non-blocking lock and unlock at once. |
| `workers/<id>/finalize.lock` | exclusive, blocking | Around finalizing a dispatch: classify, charge, attempt, `result.json`. |
| `$LEADHAND_CRASH_COUNTER` | exclusive, blocking | Testing only: around the crash counter's update. |

**How `run.lock` is held:**

- The launcher (`run`) holds the flock for its own life and passes its descriptor to nobody:
  not `claude`, not the keep-awake tool. It always unlocks before it exits, whether or not
  the supervisor still runs; a launcher that is killed loses it with its descriptor.
- `run` refuses while holder.json names a supervisor whose pid and start time still match
  (or one the process table cannot tell about), before and after taking the lock. So a
  supervisor that outlives a killed launcher still keeps the run.
- Both checks also refuse an existing holder.json that is invalid UTF-8, invalid JSON or
  not an object, preserving its bytes for diagnosis. A genuinely absent file, or a valid
  older object naming no live supervisor, retains the existing relaunch behavior.
- holder.json's `launch` is a nonce the launcher makes at each launch (16 random bytes, as
  32 lowercase hex digits) and writes with the supervisor's pid and start time.
- `acknowledge` takes the flock as `run` does, with the same refusals, and holds it while it
  acts. It writes into `run.lock` itself, as JSON, `acknowledging_pid`, `acknowledging_start`
  and `started_at`, and empties the file when it lets go. A `run` or `acknowledge` that finds the
  flock taken while that names a live process refuses with `Run already in progress: the
  operator's acknowledgment holds it, pid <pid> since <started_at> (run <id>)`, exit 3.

**What every command checks first** (`launch::lock::recorded_session`): a command whose
`LEADHAND_RUN_DIR` is set, a command of a supervisor's session, acts only for the session
the launcher recorded for that run. `version` is exempt, and so is `dispatch-runner`, which
is detached from the session, and `guard`, the run guard's hook, which checks the session
itself and refuses as a hook does, exit 2 (section 1, "The run guard's hook"). The caller
check (section 1) comes first: inside a guarded run this check is part of a call's approval.
Before it does anything else:

- holder.json in `$LEADHAND_RUN_DIR` must name a supervisor that is alive with its recorded
  start time and is one of the command's ancestors, and must hold a launch nonce. A `claude`
  started by hand, one the launcher never recorded, or one an earlier launch recorded gets
  nothing: `error: refused: this session is not the one the launcher recorded for this run;
  start the run with the leadhand launch command`, exit 1. A holder.json that can't be read
  is an error too.
- When the process table cannot tell whether that supervisor runs, or cannot tell the
  command's chain of ancestors, it refuses: `error: refused: cannot tell whether supervisor
  pid <N> is still running (run <id>)`.
- A `LEADHAND_RUN_DIR` set but empty is refused: `error: refused: $LEADHAND_RUN_DIR is set
  but empty`.

Who takes the other locks: `state.lock`, every command that reads or writes the run's state;
`runs.md.lock`, the end of a run (`next`); `owner.lock` and `finalize.lock`, `dispatch`,
`stop-dispatch`, `next` and `record` (recovery, and the cancels they make) and the runner;
`runner.lock`, the runner, which the others only probe.

The in-place checkout claim (a lock on the checkout folder, with `LEADHAND_CHECKOUT_FD`) goes
with in-place runs (deliberate change 1).

## 13. Non-UTF-8 paths

The Python reference decoded Git's output as UTF-8 with `surrogateescape`, so an undecodable
byte `0xXX` became the lone surrogate U+DCXX, and wrote all JSON and JSON lines ASCII-only
(`ensure_ascii=True`), so that byte appeared in files and on stdout as the six characters
`\udcXX` (lowercase hex). For example, the path bytes `notes-\xff.txt` are written as
`"notes-\udcff.txt"`.

The Rust binary keeps paths as bytes and reads and writes the same encoding, so it reads the
files the Python wrote, and writes the same:

- each `\udcXX` with `XX` ≥ `80` stands for the raw byte `0xXX`;
- every other non-ASCII character is JSON's usual `\uXXXX` escape of its code point (a
  surrogate pair above U+FFFF).

## Deliberate changes and parity tests

Until the cut-over, parity tests passed unchanged on both binaries. The Python's behaviour that
a deliberate change alters was pinned only in reference-only tests, which left with the Python
(`docs/test-catalogue.md` marks them `reference-only`):

- in-place runs (change 1);
- `status` with no argument (change 3);
- usage-error wording (change 4).

The version string (change 6) was the exception. Rust reported the Python's version,
`leadhand 0.1.0`, through stage 2, pinned by a parity test (`cli::version`). At the cut-over
the version became 0.2.0; that test pins the current version, `leadhand 0.4.0`.

**The branch release (change 2, S1-R15).** When a run ends `complete`, `incomplete` or
`failed`, the Rust binary (not the Python reference) does three things:

- records `branch_release_started`, then `branch_released`, between `outcome` and the report;
- detaches the run worktree at the run head;
- adds a branch line to the report's Result section.

So parity tests never pin any of these:

- the absence of those events, or "nothing between `outcome` and the report";
- the run worktree still on the run branch after a terminal outcome;
- the whole text of a terminal run's report.md.

The Python's exact versions of these were reference-only tests. A blocked run kept its branch
in both implementations, so that was parity. `report RUN_DIR`'s stdout is only the path, so
it stays exact parity.
