//! The state dir and the config dir (spec §1.4), the test guard and lock files.
//!
//! Every function takes the `Env` it resolves against. Directories are 0700 and every file in them 0600: the state dir
//! holds the database, the token hashes and the keys, the config dir the daemon's settings and the MCP headers.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

use crate::json::quote;
use crate::{Env, Error};

/// Set in a test's `Env` and inherited by what a test spawns: this process is a test run.
pub const TEST_MARK: &str = "VIGIE_UNDER_TEST";

/// Where the state dir lives under `$HOME` unless `$VIGIE_STATE_DIR` says otherwise.
pub const STATE_TAIL: &str = ".local/state/vigie";

/// Where the config dir lives under `$HOME` unless `$VIGIE_CONFIG_DIR` says otherwise.
pub const CONFIG_TAIL: &str = ".config/vigie";

/// The mode of the state dir, the config dir and the logs dir.
pub const DIR_MODE: u32 = 0o700;

/// The mode of every file Vigie writes in them.
pub const FILE_MODE: u32 = 0o600;

/// `path` made absolute and normalized lexically (`.` and `..` folded), as Node's `path.resolve`.
fn lexical(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `path`, unless a test process (`$VIGIE_UNDER_TEST` set) is about to open the live state dir
/// (`$HOME/.local/state/vigie`) or the live config dir (`$HOME/.config/vigie`), or anything under them: the running
/// `vigied`'s db, keys and settings live there, and a test that writes them corrupts the live inbox. Both sides are
/// compared lexically.
pub fn refuse_live(path: &Path, env: &Env) -> Result<PathBuf, Error> {
    if env.get(TEST_MARK).is_none() {
        return Ok(path.to_path_buf());
    }
    let lexed = lexical(path);
    for (live, what, variable) in [
        (live_state_dir(env), "state", "VIGIE_STATE_DIR"),
        (env.home().join(CONFIG_TAIL), "config", "VIGIE_CONFIG_DIR"),
    ] {
        if lexed.starts_with(lexical(&live)) {
            return Err(Error::refused(format!(
                "a test must not open the live {what} dir ({}): set {variable} to a temp dir",
                path.display()
            )));
        }
    }
    Ok(path.to_path_buf())
}

/// A path variable, refused unless absolute: a relative one lands wherever the process runs. Unset and empty are both
/// `None`.
pub fn env_path(name: &str, env: &Env) -> Result<Option<PathBuf>, Error> {
    match env.get(name) {
        Some(value) if !Path::new(value).is_absolute() => Err(Error::refused(format!(
            "${name} is {}, not an absolute path: set it to one, or unset it",
            quote(value)
        ))),
        value => Ok(value.map(PathBuf::from)),
    }
}

/// The live state dir: `$HOME/.local/state/vigie`.
pub fn live_state_dir(env: &Env) -> PathBuf {
    env.home().join(STATE_TAIL)
}

/// The state dir: the db, the token hashes, the keys, the logs (§1.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateDir(PathBuf);

impl StateDir {
    /// As `env` says: `$VIGIE_STATE_DIR` (absolute, else refused), else the live dir; `refuse_live` either way.
    pub fn resolve(env: &Env) -> Result<StateDir, Error> {
        let dir = env_path("VIGIE_STATE_DIR", env)?.unwrap_or_else(|| live_state_dir(env));
        refuse_live(&dir, env).map(StateDir)
    }

    /// `path` as the state dir, unchecked: for tests and callers that already resolved it.
    pub fn at(path: impl Into<PathBuf>) -> StateDir {
        StateDir(path.into())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The database (§1.5).
    pub fn db_file(&self) -> PathBuf {
        self.0.join("vigie.db")
    }

    /// SHA-256 of the service token, 64 lowercase hex digits: the integrator's credential, kept only as its hash.
    pub fn service_token_hash_file(&self) -> PathBuf {
        self.0.join("service-token.sha256")
    }

    /// The local CLI's token, in plain text for the owner of the state dir.
    pub fn cli_token_file(&self) -> PathBuf {
        self.0.join("cli-token")
    }

    /// The HMAC key of webhooks and events, 32 random bytes in hex.
    pub fn webhook_key_file(&self) -> PathBuf {
        self.0.join("webhook-key")
    }

    /// Mimic's key, in the `<state>/mimic-key` format.
    pub fn mimic_key_file(&self) -> PathBuf {
        self.0.join("mimic-key")
    }

    /// The daemon's logs.
    pub fn logs_dir(&self) -> PathBuf {
        self.0.join("logs")
    }
}

/// The config dir: `vigie.json`, `channels.json`, `mcp.json` (§1.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigDir(PathBuf);

impl ConfigDir {
    /// As `env` says: `$VIGIE_CONFIG_DIR` (absolute, else refused), else `$HOME/.config/vigie`; `refuse_live` either
    /// way.
    pub fn resolve(env: &Env) -> Result<ConfigDir, Error> {
        let dir =
            env_path("VIGIE_CONFIG_DIR", env)?.unwrap_or_else(|| env.home().join(CONFIG_TAIL));
        refuse_live(&dir, env).map(ConfigDir)
    }

    /// `path` as the config dir, unchecked.
    pub fn at(path: impl Into<PathBuf>) -> ConfigDir {
        ConfigDir(path.into())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The daemon's settings (§2.1).
    pub fn vigie_json(&self) -> PathBuf {
        self.0.join("vigie.json")
    }

    /// The channel allowlists and ntfy settings (§2.4).
    pub fn channels_json(&self) -> PathBuf {
        self.0.join("channels.json")
    }

    /// The MCP servers (§2.3).
    pub fn mcp_json(&self) -> PathBuf {
        self.0.join("mcp.json")
    }
}

/// `dir` and its missing parents created, then `dir` itself set to 0700 (an existing one too).
pub fn private_dir(dir: &Path) -> Result<(), Error> {
    std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, &e))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(DIR_MODE))
        .map_err(|e| Error::io(dir, &e))
}

/// A new file at `path` holding `contents`, 0600; an existing file is refused (`AlreadyExists`), never replaced.
pub fn write_new_private(path: &Path, contents: &[u8]) -> Result<(), Error> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .open(path)
        .map_err(|e| match e.kind() {
            ErrorKind::AlreadyExists => {
                Error::refused(format!("{} already exists", path.display()))
            }
            _ => Error::io(path, &e),
        })?;
    file.write_all(contents).map_err(|e| Error::io(path, &e))?;
    file.sync_all().map_err(|e| Error::io(path, &e))
}

/// The lock file at `path`, opened for append (created 0600, its directory too), for [`File::lock`] or
/// [`File::try_lock`]: `flock(2)`, one holder at a time, released by the kernel when its process dies (an `O_EXCL` lock
/// file would outlive a killed holder). The lock lives on the open file description: it is released when the `File`
/// drops, or by [`File::unlock`].
pub fn open_lock_file(path: &Path) -> Result<File, Error> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, &e))?;
    }
    OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(FILE_MODE)
        .open(path)
        .map_err(|e| Error::io(path, &e))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::{
        ConfigDir, StateDir, TEST_MARK, env_path, open_lock_file, private_dir, refuse_live,
        write_new_private,
    };
    use crate::{Env, Error};
    use std::fs::TryLockError;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_lock_file_has_one_holder_at_a_time_per_open_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/x.lock");
        let first = open_lock_file(&path).unwrap();
        first.try_lock().unwrap();
        let second = open_lock_file(&path).unwrap();
        assert!(matches!(second.try_lock(), Err(TryLockError::WouldBlock)));
        drop(first);
        second.lock().unwrap();
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn a_lock_file_that_cannot_be_made_names_the_path_that_failed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        let err = open_lock_file(&file.join("x/lock")).unwrap_err();
        let shown = format!("{}: ", file.join("x").display());
        assert!(err.message().starts_with(&shown), "{err:?}");
    }

    #[test]
    fn a_private_dir_is_0700_and_a_new_private_file_0600_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("a/state");
        private_dir(&state).unwrap();
        assert_eq!(mode(&state), 0o700);
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
        private_dir(&state).unwrap();
        assert_eq!(mode(&state), 0o700);
        let key = state.join("webhook-key");
        write_new_private(&key, b"k1").unwrap();
        assert_eq!(mode(&key), 0o600);
        let err = write_new_private(&key, b"k2").unwrap_err();
        assert!(matches!(err, Error::Refused { .. }), "{err:?}");
        assert_eq!(std::fs::read(&key).unwrap(), b"k1");
    }

    fn test_env(home: &Path) -> Env {
        Env::empty()
            .with("HOME", home.to_string_lossy())
            .with(TEST_MARK, "1")
    }

    #[test]
    fn refuses_the_live_state_dir_and_anything_under_it_and_nothing_beside_it() {
        let env = test_env(Path::new("/h"));
        let live = PathBuf::from("/h/.local/state/vigie");
        assert!(matches!(
            refuse_live(&live, &env),
            Err(Error::Refused { .. })
        ));
        let err = refuse_live(&live.join("vigie.db"), &env).unwrap_err();
        assert!(
            err.message()
                .contains("a test must not open the live state dir"),
            "{err}"
        );
        assert!(refuse_live(&live.join("x/../../vigie"), &env).is_err());
        let config = refuse_live(Path::new("/h/.config/vigie/vigie.json"), &env).unwrap_err();
        assert_eq!(
            config.message(),
            "a test must not open the live config dir (/h/.config/vigie/vigie.json): set VIGIE_CONFIG_DIR to a temp dir"
        );
        assert!(ConfigDir::resolve(&env).is_err());
        let beside = PathBuf::from("/h/.local/state/vigie-other/vigie.db");
        assert_eq!(refuse_live(&beside, &env), Ok(beside));
        assert_eq!(
            refuse_live(&live, &env.clone().without(TEST_MARK)),
            Ok(live)
        );
    }

    #[test]
    fn refuses_a_relative_vigie_state_dir() {
        let env = test_env(Path::new("/h")).with("VIGIE_STATE_DIR", "undefined");
        let refusal = Err(Error::refused(
            "$VIGIE_STATE_DIR is \"undefined\", not an absolute path: set it to one, or unset it",
        ));
        assert_eq!(StateDir::resolve(&env), refusal);
        assert_eq!(env_path("UNSET", &env), Ok(None));
    }

    #[test]
    fn the_dirs_resolve_from_the_env_else_under_home() {
        let env = Env::empty().with("HOME", "/h");
        assert_eq!(
            StateDir::resolve(&env).unwrap(),
            StateDir::at("/h/.local/state/vigie")
        );
        assert_eq!(
            ConfigDir::resolve(&env).unwrap(),
            ConfigDir::at("/h/.config/vigie")
        );
        let env = test_env(Path::new("/h"))
            .with("VIGIE_STATE_DIR", "/t/state")
            .with("VIGIE_CONFIG_DIR", "/t/config");
        let state = StateDir::resolve(&env).unwrap();
        assert_eq!(state.db_file(), PathBuf::from("/t/state/vigie.db"));
        assert_eq!(
            state.service_token_hash_file(),
            PathBuf::from("/t/state/service-token.sha256")
        );
        assert_eq!(state.cli_token_file(), PathBuf::from("/t/state/cli-token"));
        assert_eq!(
            state.webhook_key_file(),
            PathBuf::from("/t/state/webhook-key")
        );
        assert_eq!(state.mimic_key_file(), PathBuf::from("/t/state/mimic-key"));
        assert_eq!(state.logs_dir(), PathBuf::from("/t/state/logs"));
        let config = ConfigDir::resolve(&env).unwrap();
        assert_eq!(config.vigie_json(), PathBuf::from("/t/config/vigie.json"));
        assert_eq!(
            config.channels_json(),
            PathBuf::from("/t/config/channels.json")
        );
        assert_eq!(config.mcp_json(), PathBuf::from("/t/config/mcp.json"));
    }
}
