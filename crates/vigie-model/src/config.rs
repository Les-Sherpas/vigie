//! Mimic's two settings: its address (`mimic.url` in `vigie.json`, `VIGIE_MIMIC_URL`) and its key (`state/mimic-key`,
//! mode 0600).

use vigie_core::{Error, StateDir};

use crate::error::MimicError;

/// The name of Mimic's one provider in model refs (`mimic/auto`).
pub const PROVIDER: &str = "mimic";
/// The two settings' names, as a refusal says which one is missing.
pub const URL_ROW: &str = "mimic.url";
pub const KEY_ROW: &str = "mimic.key";

/// Mimic as configured: where it answers and the key it takes.
#[derive(Clone, PartialEq, Eq)]
pub struct MimicConfig {
    pub url: String,
    pub key: String,
}

impl std::fmt::Debug for MimicConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MimicConfig")
            .field("url", &self.url)
            .field("key", &"…")
            .finish()
    }
}

/// The key, trimmed; none when the file is absent or empty; an error when it cannot be read or does not hold a key
/// ([`checked_key`]): a hand-edited file is refused here, not sent as a `Bearer` header.
pub fn key(state: &StateDir) -> Result<Option<String>, Error> {
    let file = state.mimic_key_file();
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(Error::internal(format!(
                "the Mimic key cannot be read ({}): {e}",
                file.display()
            )));
        }
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    checked_key(&text).map(|k| Some(k.to_owned())).map_err(|e| {
        Error::refused(format!(
            "{} does not hold a Mimic key ({}): set the key again",
            file.display(),
            e.message()
        ))
    })
}

/// `key` trimmed, when it can be a key: 1 to 512 printable characters, no space.
pub fn checked_key(key: &str) -> Result<&str, Error> {
    let key = key.trim();
    if key.is_empty() || key.len() > 512 || key.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(Error::refused(
            "that is not a Mimic key: it is one word of at most 512 characters, as Mimic gave it",
        ));
    }
    Ok(key)
}

/// The address (its trailing `/` dropped) with the key, or what is missing.
pub fn load(url: &str, state: &StateDir) -> Result<MimicConfig, MimicError> {
    let url = url.trim().trim_end_matches('/');
    if url.is_empty() {
        return Err(MimicError::NotConfigured { missing: URL_ROW });
    }
    let key = key(state).map_err(|e| MimicError::Config(e.message().to_owned()))?;
    let Some(key) = key else {
        return Err(MimicError::NotConfigured { missing: KEY_ROW });
    };
    Ok(MimicConfig {
        url: url.to_owned(),
        key,
    })
}
