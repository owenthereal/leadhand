//! The stamps the hook writes for the CLI calls it approves (spec 1.6, C30): one file in
//! `guard/stamps/` for each, named by the SHA-256 of the call's token and holding what the call
//! was approved as. The token itself is written nowhere: it goes only into the rewritten command
//! the hook returns. Taking a stamp is the CLI's caller check, a later task's.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::Result;
use crate::state::RunPaths;

/// The random bytes of a token, which is written as their 64 hex digits.
const TOKEN_BYTES: usize = 32;

/// What one approval binds (spec 1.6, "What a stamp is").
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stamp {
    /// The tool call's ID: the hook's record of which call it approved.
    pub tool_use_id: String,
    /// The run's ID.
    pub run_id: String,
    /// The launch's nonce (`holder.json`'s `launch`), so that no stamp outlives a relaunch.
    pub launch: String,
    /// The session's ID.
    pub session_id: String,
    /// The argument vector, as the hook parsed the command.
    pub argv: Vec<String>,
    /// When the hook approved the call, in seconds since the epoch.
    pub at: f64,
}

/// Writes `s` as a new stamp, `guard/stamps/<SHA-256 of the token>.json`, atomically and
/// readable by the owner alone, and returns the token: 64 hex digits from `/dev/urandom`.
pub fn write(paths: &RunPaths, s: &Stamp) -> Result<String> {
    let token = crate::store::random_hex(TOKEN_BYTES)?;
    let mut data = crate::wire::to_pretty(s)?.into_bytes();
    data.push(b'\n');
    crate::store::write_file_atomic_mode(&path_of(paths, &token), &data, 0o600)?;
    Ok(token)
}

/// The file of the stamp whose token is `token`.
pub fn path_of(paths: &RunPaths, token: &str) -> PathBuf {
    let digest: String = Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    paths.guard_stamps.join(format!("{digest}.json"))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// A run folder with `guard/stamps/`, as a guarded launch leaves it.
    fn run_dir() -> (tempfile::TempDir, RunPaths) {
        let tmp = tempfile::Builder::new()
            .prefix("lh stamp ")
            .tempdir()
            .unwrap();
        let paths = crate::state::run_paths(tmp.path());
        fs::create_dir_all(&paths.guard_stamps).unwrap();
        (tmp, paths)
    }

    fn stamp() -> Stamp {
        Stamp {
            tool_use_id: "toolu_01AAAAAAAAAAAAAAAAAAAAAA".into(),
            run_id: "abc123abc123".into(),
            launch: "0123456789abcdef0123456789abcdef".into(),
            session_id: "11111111-1111-4111-8111-111111111111".into(),
            argv: vec!["/opt/lead hand/leadhand".into(), "next".into(), "/r".into()],
            at: 1_796_275_995.5,
        }
    }

    fn names(dir: &std::path::Path) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        out.sort();
        out
    }

    #[test]
    fn a_stamp_is_named_by_its_tokens_digest_holds_the_call_and_never_the_token() {
        let (_tmp, paths) = run_dir();
        let token = write(&paths, &stamp()).unwrap();
        assert_eq!(token.len(), 64, "{token:?}");
        assert!(
            token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        let file = path_of(&paths, &token);
        let name = file.file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(names(&paths.guard_stamps), vec![name.clone()]);
        let digest = name.strip_suffix(".json").unwrap();
        assert_eq!(digest.len(), 64);
        assert_ne!(digest, token);
        let bytes = fs::read(&file).unwrap();
        let read: Stamp = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(read, stamp());
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains(&token), "{text}");
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn each_stamp_gets_a_token_of_its_own() {
        let (_tmp, paths) = run_dir();
        let first = write(&paths, &stamp()).unwrap();
        let second = write(&paths, &stamp()).unwrap();
        assert_ne!(first, second);
        assert_eq!(names(&paths.guard_stamps).len(), 2);
    }

    #[test]
    fn a_stamp_folder_that_cant_be_written_is_an_error_and_leaves_no_stamp() {
        let (_tmp, paths) = run_dir();
        fs::set_permissions(&paths.guard_stamps, fs::Permissions::from_mode(0o500)).unwrap();
        let written = write(&paths, &stamp());
        fs::set_permissions(&paths.guard_stamps, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(written.is_err(), "{written:?}");
        assert_eq!(names(&paths.guard_stamps), Vec::<String>::new());
        fs::remove_dir(&paths.guard_stamps).unwrap();
        assert!(write(&paths, &stamp()).is_err());
    }
}
