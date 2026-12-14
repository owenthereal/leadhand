//! The command line itself: the version, usage errors, and the commands the run skill calls.
//!
//! The Rust form of the Python contract suite's `contract_cli` (converted from Python's `test_cli`,
//! plus the binary's half of test_supervisor_files.test_run_skill_commands_match_cli).

#[macro_use]
mod common;

mod version {
    use crate::common::{Env, TempRoot, cli};

    #[test]
    fn test_prints_package_version() {
        let tmp = TempRoot::new("lh cli ");
        let r = cli(&os_args!["version"], &Env::new(&tmp), &tmp).ok();
        assert_eq!(r.stdout_text(), "leadhand 0.3.0\n", "{r}");
    }
}

mod usage {
    use crate::common::{Env, TempRoot, cli};

    #[test]
    fn test_unknown_command_exits_2() {
        let tmp = TempRoot::new("lh cli ");
        let r = cli(&os_args!["nonsense"], &Env::new(&tmp), &tmp);
        assert_eq!(r.code, 2, "{r}");
    }
}

mod launch_modes {
    use crate::common::{Env, TempRoot, cli};

    #[test]
    fn test_run_and_launch_line_accept_unguarded() {
        // D2: `--unguarded` is a flag of both, named in their help; a guarded launch is the
        // default, so `run`'s help says what the flag gives up.
        let tmp = TempRoot::new("lh cli ");
        let env = Env::new(&tmp);
        for command in ["run", "launch-line"] {
            let help = cli(&os_args![command, "--help"], &env, &tmp).ok();
            assert!(help.stdout_text().contains("--unguarded"), "{help}");
        }
        let help = cli(&os_args!["run", "--help"], &env, &tmp).ok();
        assert!(
            help.stdout_text().contains("without the run guard"),
            "{help}"
        );
        // Accepted, not a usage error: the run that isn't one is the usual error.
        let missing = tmp.join("no run here");
        for command in ["run", "launch-line"] {
            let r = cli(&os_args![command, missing, "--unguarded"], &env, &tmp);
            assert_eq!(r.code, 1, "{r}");
            assert!(
                r.stderr_text()
                    .starts_with("error: not a run directory or a run's deck.md: "),
                "{r}"
            );
        }
    }
}

mod acknowledge {
    use crate::common::{Env, TempRoot, cli};

    #[test]
    fn test_acknowledge_names_its_run_and_dispatch_and_takes_a_note() {
        // D27: the operator's command; its help names its flags, and the run and the dispatch
        // are always named.
        let tmp = TempRoot::new("lh cli ");
        let env = Env::new(&tmp);
        let help = cli(&os_args!["acknowledge", "--help"], &env, &tmp).ok();
        for flag in ["--dispatch", "--note"] {
            assert!(help.stdout_text().contains(flag), "{help}");
        }
        let missing = tmp.join("no run here");
        let r = cli(&os_args!["acknowledge", missing], &env, &tmp);
        assert_eq!(r.code, 2, "{r}");
        let r = cli(
            &os_args!["acknowledge", "--dispatch", "c1-a1-implement-1"],
            &env,
            &tmp,
        );
        assert_eq!(r.code, 2, "{r}");
        // Accepted, not a usage error: the run that isn't one is the usual error.
        let r = cli(
            &os_args![
                "acknowledge",
                missing,
                "--dispatch",
                "c1-a1-implement-1",
                "--note",
                "-"
            ],
            &env,
            &tmp,
        );
        assert_eq!(r.code, 1, "{r}");
        assert!(r.stderr_text().starts_with("error: "), "{r}");
    }
}

mod guard {
    use crate::common::{Env, TempRoot, cli, cli_stdin};

    #[test]
    fn test_the_guard_hook_is_hidden_and_refuses_a_call_outside_a_launch() {
        // Spec 1.3: a hidden command that only a guarded launch registers, with the run's
        // variables; without them a call is refused as a hook refuses one, exit 2 (R20).
        let tmp = TempRoot::new("lh cli ");
        let env = Env::new(&tmp);
        let help = cli(&os_args!["--help"], &env, &tmp).ok();
        let text = help.stdout_text();
        assert!(
            !text.lines().any(|l| l.trim_start().starts_with("guard")),
            "{help}"
        );
        let r = cli_stdin(&os_args!["guard"], &env, &tmp, "{}");
        assert_eq!(r.code, 2, "{r}");
        assert_eq!(r.stdout_text(), "", "{r}");
        assert!(
            r.stderr_text()
                .starts_with("refused (session.unknown): the session has no LEADHAND_RUN_DIR: "),
            "{r}"
        );
        // Every command takes the token the hook adds to a call it approves (spec 1.6).
        let r = cli(&os_args!["version", "--guard-token", "ab12"], &env, &tmp).ok();
        assert_eq!(r.stdout_text(), "leadhand 0.3.0\n", "{r}");
    }
}

mod plugin_commands {
    use std::collections::BTreeMap;

    use crate::common::plugin::{cli_calls, flags, has_token, skill, split};
    use crate::common::{Env, Out, TempRoot, cli};

    #[test]
    fn test_every_cli_command_in_the_run_skill_is_a_registered_command() {
        // Facts both argparse and clap expose: `<name> --help` exits 0 for a registered
        // command, an unknown command exits 2, and the help names every flag and value.
        let tmp = TempRoot::new("lh cli ");
        let env = Env::new(&tmp);
        let (_, body) = split(&skill());
        let calls = cli_calls(&body);
        assert!(!calls.is_empty());
        let unknown = cli(&os_args!["no-such-command", "--help"], &env, &tmp);
        assert_eq!(unknown.code, 2, "{unknown}");
        let mut helps: BTreeMap<&str, Out> = BTreeMap::new();
        for (name, _) in &calls {
            if !helps.contains_key(name.as_str()) {
                helps.insert(name, cli(&os_args![name, "--help"], &env, &tmp).ok());
            }
        }
        for (name, args) in &calls {
            let help = &helps[name.as_str()];
            let text = help.stdout_text();
            for flag in flags(args) {
                assert!(
                    has_token(&text, &flag),
                    "{flag} of `<cli> {name}{args}` is not in\n{help}"
                );
            }
            if name == "record" {
                let kind = args.split_whitespace().nth(1).unwrap();
                assert!(
                    has_token(&text, kind),
                    "record kind {kind} is not in\n{help}"
                );
            }
        }
    }
}
