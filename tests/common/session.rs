//! A supervisor session the launcher recorded, with the test process standing in for its
//! `claude` (spec 1.6, "The session must be the recorded one").
//!
//! A command that carries a run directory (`LEADHAND_RUN_DIR`) acts only for the session the
//! launcher recorded for that run: holder.json must name a supervisor that is alive, with its
//! recorded start time, and is one of the command's ancestors. So a test that runs the binary
//! as a command of a supervisor's session first records the test process itself as that
//! supervisor, in a holder.json written as the launcher writes one; every binary the test
//! starts is then its child. `FakeSupervisor::as_session` does this and returns the `Session`:
//! the environment such a command carries, and a way to run one.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use super::json::{self, Json};
use super::rundir::RunPaths;
use super::{Env, Out, cli, start_time};

/// A recorded session: the environment its commands carry, and the folder they run from.
pub struct Session {
    env: Env,
    cwd: PathBuf,
}

impl Session {
    /// Records the test process as the launcher and the supervisor of the run at `paths`
    /// (run ID `run_id`), with a new launch nonce, in a holder.json in the launcher's form;
    /// its commands carry `env` with `LEADHAND_RUN_DIR` and `LEADHAND_RUN_ID` set, and run
    /// from `cwd`.
    #[track_caller]
    pub(super) fn recorded(paths: &RunPaths, run_id: &str, env: &Env, cwd: &Path) -> Session {
        let me = i32::try_from(std::process::id()).expect("a pid");
        let start = start_time(me).expect("the test process's own start time");
        let holder = Json::object([
            ("run_id", Json::from(run_id)),
            ("launcher_pid", Json::from(me)),
            ("launcher_start", Json::from(start.as_str())),
            ("supervisor_pid", Json::from(me)),
            ("supervisor_start", Json::from(start.as_str())),
            ("started_at", Json::from("2026-11-10T00:00:00.000Z")),
            ("launch", Json::from(launch_nonce())),
        ]);
        fs::write(&paths.holder, json::dumps_indent(&holder, 2) + "\n")
            .unwrap_or_else(|e| panic!("writing {}: {e}", paths.holder.display()));
        let mut env = env.clone();
        env.set("LEADHAND_RUN_DIR", &paths.root)
            .set("LEADHAND_RUN_ID", run_id);
        Session {
            env,
            cwd: cwd.to_path_buf(),
        }
    }

    /// The environment a command of this session carries.
    pub fn env(&self) -> &Env {
        &self.env
    }

    /// The binary with `args`, as a command of this session: in its environment, from its
    /// folder, with no stdin and the 120 s timeout.
    #[track_caller]
    pub fn cli(&self, args: &[&OsStr]) -> Out {
        cli(args, &self.env, &self.cwd)
    }
}

/// A launch nonce as the launcher makes one: 32 lowercase hex digits from /dev/urandom.
#[track_caller]
fn launch_nonce() -> String {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .expect("reading /dev/urandom");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
