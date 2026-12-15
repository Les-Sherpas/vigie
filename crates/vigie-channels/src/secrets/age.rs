//! The host's one age key pair, the recipient everything is sealed to (the secrets store) and the identity that opens
//! it. The identity lives in the sops key file, never beside the db. The format is `age-encryption`'s: binary
//! (unarmored) age v1 files to X25519 recipients.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::str::FromStr as _;

use vigie_core::config::Config;
use vigie_core::{ConfigDir, Env, Error};

pub use vigie_core::config::DEFAULT_RECIPIENT;

/// The recipient a value is sealed to: `age.recipient` of `vigie.json`, else [`DEFAULT_RECIPIENT`].
pub fn recipient(env: &Env) -> Result<String, Error> {
    Ok(Config::load(&ConfigDir::resolve(env)?, env)?.age.recipient)
}

/// Whether `text` is an age X25519 recipient (`age1` and 58 bech32 characters).
pub fn is_recipient(text: &str) -> bool {
    text.len() == 62
        && text.starts_with("age1")
        && text
            .bytes()
            .skip(4)
            .all(|b| b"023456789acdefghjklmnpqrstuvwxyz".contains(&b))
}

/// The identity file: `file`, else `age.identity` of `vigie.json`, else `$SOPS_AGE_KEY_FILE`, else sops' default
/// `~/.config/sops/age/keys.txt`.
pub fn identity_path(env: &Env, file: Option<&Path>) -> Result<PathBuf, Error> {
    if let Some(file) = file.filter(|f| !f.as_os_str().is_empty()) {
        return Ok(file.to_path_buf());
    }
    let configured = Config::load(&ConfigDir::resolve(env)?, env)?.age.identity;
    Ok(configured
        .filter(|path| !path.is_empty())
        .or_else(|| env.get("SOPS_AGE_KEY_FILE").map(str::to_owned))
        .map_or_else(
            || env.home().join(".config/sops/age/keys.txt"),
            PathBuf::from,
        ))
}

/// The `AGE-SECRET-KEY-` lines of the identity file; refused when it is missing or holds none.
pub fn identities(env: &Env, file: Option<&Path>) -> Result<Vec<String>, Error> {
    let path = identity_path(env, file)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::refused(format!(
                "no age identity: {} is missing",
                path.display()
            )));
        }
        Err(e) => return Err(Error::internal(format!("{}: {e}", path.display()))),
    };
    let keys: Vec<String> = text
        .split('\n')
        .map(str::trim)
        .filter(|line| line.starts_with("AGE-SECRET-KEY-"))
        .map(str::to_owned)
        .collect();
    if keys.is_empty() {
        return Err(Error::refused(format!(
            "no age identity in {}",
            path.display()
        )));
    }
    Ok(keys)
}

/// The recipient an identity line opens for; none when the line is no identity.
pub fn recipient_of(identity: &str) -> Option<String> {
    age::x25519::Identity::from_str(identity)
        .ok()
        .map(|id| id.to_public().to_string())
}

/// `plain` as one binary age file to `to`.
pub fn seal_to(to: &str, plain: &[u8]) -> Result<Vec<u8>, Error> {
    #[expect(
        deprecated,
        reason = "the host recipient is an existing X25519 key shared with sops and age-encryption; an age::pq recipient would not open its files"
    )]
    let recipient = age::x25519::Recipient::from_str(to)
        .map_err(|e| Error::refused(format!("{to} is no age recipient: {e}")))?;
    let recipient: &dyn age::Recipient = &recipient;
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(recipient)).map_err(Error::internal)?;
    let mut out = Vec::with_capacity(plain.len() + 256);
    let mut writer = encryptor.wrap_output(&mut out)?;
    writer.write_all(plain)?;
    writer.finish()?;
    Ok(out)
}

/// Why an age file did not open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CannotOpen(pub String);

/// `sealed` opened with any of `identities`.
pub fn open_with(identities: &[String], sealed: &[u8]) -> Result<Vec<u8>, CannotOpen> {
    let parsed: Vec<age::x25519::Identity> = identities
        .iter()
        .filter_map(|line| age::x25519::Identity::from_str(line).ok())
        .collect();
    let decryptor = age::Decryptor::new_buffered(sealed).map_err(|e| CannotOpen(e.to_string()))?;
    let mut reader = decryptor
        .decrypt(parsed.iter().map(|id| -> &dyn age::Identity { id }))
        .map_err(|e| CannotOpen(e.to_string()))?;
    let mut plain = Vec::new();
    reader
        .read_to_end(&mut plain)
        .map_err(|e| CannotOpen(e.to_string()))?;
    Ok(plain)
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    use tempfile::TempDir;
    use vigie_core::Env;

    use super::{identities, is_recipient, open_with, recipient, recipient_of, seal_to};

    /// A throwaway key pair: its identity file in a temp dir, and an environment sealing to it and opening with it.
    pub(crate) struct Keys {
        pub dir: TempDir,
        pub recipient: String,
        pub env: Env,
    }

    impl Keys {
        pub(crate) fn new() -> Keys {
            let dir = tempfile::tempdir().unwrap();
            #[expect(
                deprecated,
                reason = "the code under test opens X25519 identities only, so test keys are X25519"
            )]
            let identity = age::x25519::Identity::generate();
            let recipient = identity.to_public().to_string();
            let file = dir.path().join("keys.txt");
            std::fs::write(
                &file,
                format!(
                    "# test key\n{}\n",
                    age::secrecy::ExposeSecret::expose_secret(&identity.to_string())
                ),
            )
            .unwrap();
            let config = dir.path().join("config");
            std::fs::create_dir_all(&config).unwrap();
            std::fs::write(
                config.join("vigie.json"),
                serde_json::json!({"age": {"recipient": recipient, "identity": file}}).to_string(),
            )
            .unwrap();
            let env = Env::empty()
                .with("HOME", dir.path().join("home").to_string_lossy())
                .with("VIGIE_UNDER_TEST", "1")
                .with("VIGIE_CONFIG_DIR", config.to_string_lossy());
            Keys {
                dir,
                recipient,
                env,
            }
        }
    }

    #[test]
    fn a_key_pair_seals_and_opens_and_names_its_recipient() {
        let keys = Keys::new();
        assert_eq!(recipient(&keys.env).unwrap(), keys.recipient);
        assert!(is_recipient(&keys.recipient));
        assert!(!is_recipient("age1short"));
        let ids = identities(&keys.env, None).unwrap();
        assert_eq!(ids.len(), 1);
        assert_eq!(
            recipient_of(&ids[0]).as_deref(),
            Some(keys.recipient.as_str())
        );
        let sealed = seal_to(&keys.recipient, b"plain").unwrap();
        assert!(sealed.starts_with(b"age-encryption.org/v1\n"));
        assert_eq!(open_with(&ids, &sealed).unwrap(), b"plain");
        let other = Keys::new();
        assert!(open_with(&identities(&other.env, None).unwrap(), &sealed).is_err());
    }

    #[test]
    fn the_identity_is_the_configured_one_else_sops_own_variable_else_its_default_file() {
        let keys = Keys::new();
        let configured = keys.dir.path().join("keys.txt");
        assert_eq!(super::identity_path(&keys.env, None).unwrap(), configured);
        let bare = Env::empty().with("HOME", "/h");
        assert_eq!(
            super::identity_path(&bare, None).unwrap(),
            std::path::PathBuf::from("/h/.config/sops/age/keys.txt")
        );
        let sops = bare.clone().with("SOPS_AGE_KEY_FILE", "/k/keys.txt");
        assert_eq!(
            super::identity_path(&sops, None).unwrap(),
            std::path::PathBuf::from("/k/keys.txt")
        );
        assert_eq!(recipient(&bare).unwrap(), super::DEFAULT_RECIPIENT);
    }

    #[test]
    fn a_missing_or_empty_identity_file_is_refused() {
        let keys = Keys::new();
        let absent = keys.dir.path().join("absent.txt");
        let e = identities(&keys.env, Some(&absent)).unwrap_err();
        assert!(e.message().contains("is missing"), "{e:?}");
        let empty = keys.dir.path().join("empty.txt");
        std::fs::write(&empty, "# no identity here\n").unwrap();
        let e = identities(&keys.env, Some(&empty)).unwrap_err();
        assert!(e.message().starts_with("no age identity in"), "{e:?}");
    }
}
