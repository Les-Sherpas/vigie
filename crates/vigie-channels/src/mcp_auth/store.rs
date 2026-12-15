//! `state/mcp-auth.json`: the MCP OAuth tokens and client registrations, one record per server URL, in these fields
//! (`access`, `refresh`, `expires` in epoch milliseconds, `tokenUrl`, `clientId`, `clientSecret`, `resource`,
//! `authorizationUrl`, `scope`) and the redirect URI a registered client was given. Owner-only, replaced atomically;
//! every reader reads it before each use, and a writer holds `mcp-auth.json.lock` (`flock`) across its read, its
//! token request and its write, so two refreshes never spend one refresh token twice.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use vigie_core::Error;
use vigie_core::state::open_lock_file;

/// The file's name in the state dir.
pub const AUTH_FILE: &str = "mcp-auth.json";

/// One server's tokens and the client that holds them.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthRecord {
    pub access: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh: Option<String>,
    /// When `access` expires, epoch milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// The redirect URI the client was registered with; without one, a refresh names the server URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
    /// `client_secret_post` when the server takes the client secret in the token request's body (Slack's does); none:
    /// the client authenticates the way rmcp picks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
}

impl std::fmt::Debug for AuthRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthRecord")
            .field("expires", &self.expires)
            .field("token_url", &self.token_url)
            .field("client_id", &self.client_id)
            .field("resource", &self.resource)
            .field("authorization_url", &self.authorization_url)
            .field("scope", &self.scope)
            .field("redirect_uri", &self.redirect_uri)
            .field("auth_method", &self.auth_method)
            .finish_non_exhaustive()
    }
}

/// Every record, by server URL.
pub type Records = BTreeMap<String, AuthRecord>;

/// `state/mcp-auth.json`.
#[derive(Debug, Clone)]
pub struct AuthStore {
    path: PathBuf,
}

impl AuthStore {
    /// The store of the state dir `state_dir`.
    pub fn of(state_dir: &Path) -> AuthStore {
        AuthStore {
            path: state_dir.join(AUTH_FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Every record; none when the file is absent.
    pub fn read(&self) -> Result<Records, Error> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Records::new()),
            Err(e) => return Err(Error::internal(format!("{}: {e}", self.path.display()))),
        };
        serde_json::from_str(&text).map_err(|e| {
            Error::internal(format!("{} is not a record map: {e}", self.path.display()))
        })
    }

    /// The record of the server at `url`.
    pub fn get(&self, url: &str) -> Result<Option<AuthRecord>, Error> {
        Ok(self.read()?.remove(url))
    }

    /// The writers' lock, held until the file drops; blocks while another holder has it.
    pub fn lock(&self) -> Result<File, Error> {
        let mut name = self.path.clone().into_os_string();
        name.push(".lock");
        let file = open_lock_file(Path::new(&name))?;
        file.lock()?;
        Ok(file)
    }

    /// `f` over the records, written back when it changed them, under the lock.
    pub fn update<T>(&self, f: impl FnOnce(&mut Records) -> T) -> Result<T, Error> {
        let _lock = self.lock()?;
        let mut records = self.read()?;
        let before = records.clone();
        let out = f(&mut records);
        if records != before {
            self.write(&records)?;
        }
        Ok(out)
    }

    /// The records as the file, owner-only, through a synced temp file renamed into place. The caller holds the lock.
    pub(super) fn write(&self, records: &Records) -> Result<(), Error> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let fail = |e: std::io::Error| Error::internal(format!("{}: {e}", self.path.display()));
        let dir = self
            .path
            .parent()
            .ok_or_else(|| Error::internal(format!("{} has no parent", self.path.display())))?;
        std::fs::create_dir_all(dir).map_err(fail)?;
        let temp = dir.join(format!(
            ".{AUTH_FILE}.{}.{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let text = serde_json::to_string_pretty(records).map_err(Error::internal)?;
        let written = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file.write_all(text.as_bytes())?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            std::fs::rename(&temp, &self.path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        written.map_err(fail)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::{AuthRecord, AuthStore};

    #[test]
    fn debug_shows_no_token_and_no_client_secret() {
        let record = AuthRecord {
            access: "access-secret".into(),
            refresh: Some("refresh-secret".into()),
            client_secret: Some("client-secret".into()),
            client_id: Some("c".into()),
            ..AuthRecord::default()
        };
        let shown = format!("{record:?}");
        assert!(shown.contains("client_id"), "{shown}");
        for secret in ["access-secret", "refresh-secret", "client-secret"] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }

    #[test]
    fn records_round_trip_owner_only_in_the_field_names_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::of(dir.path());
        assert!(store.read().unwrap().is_empty());
        let record = AuthRecord {
            access: "a".into(),
            refresh: Some("r".into()),
            expires: Some(1_700_000_000_000),
            token_url: Some("https://as/token".into()),
            client_id: Some("c".into()),
            ..AuthRecord::default()
        };
        store
            .update(|r| r.insert("https://s/mcp".into(), record.clone()))
            .unwrap();
        assert_eq!(store.get("https://s/mcp").unwrap(), Some(record));
        let text = std::fs::read_to_string(store.path()).unwrap();
        assert!(text.contains("\"tokenUrl\"") && text.contains("\"clientId\""));
        assert!(!text.contains("clientSecret"));
        let mode = std::fs::metadata(store.path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_file_that_is_no_record_map_is_refused_naming_it_and_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::of(dir.path());
        std::fs::write(store.path(), "[1]").unwrap();
        let shown = store.read().unwrap_err().message().to_owned();
        assert!(
            shown.starts_with(&format!("{} is not a record map: ", store.path().display())),
            "{shown}"
        );
        assert!(store.update(std::collections::BTreeMap::clear).is_err());
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), "[1]");
    }

    #[test]
    fn a_store_path_that_cannot_be_read_as_a_file_fails_with_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::of(dir.path());
        std::fs::create_dir(store.path()).unwrap();
        let shown = store.read().unwrap_err().message().to_owned();
        assert!(
            shown.starts_with(&store.path().display().to_string()),
            "{shown}"
        );
    }

    #[test]
    fn an_update_that_changes_nothing_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::of(dir.path());
        store.update(|records| records.len()).unwrap();
        assert!(!store.path().exists());
    }
}
