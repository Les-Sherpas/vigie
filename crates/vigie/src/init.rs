//! `vigie init` (spec §1.3, §1.4): the state dir and the config dir (0700), `vigie.json` with its defaults,
//! `vigie.db` at the current schema, the service token (only its hash kept, `service-token.sha256`), the CLI token
//! (`cli-token`) and the webhook key (`webhook-key`), every file 0600. It prints the service token and the webhook key
//! once, for the host, and refuses a state or config dir it already initialised: nothing is replaced. With
//! `--service` the unit that keeps `vigied` running is written too (`service`);
//! on an install that exists, that is all the command does.

use std::io::Write;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use vigie_core::config::Config;
use vigie_core::digest::{hex, random_bytes, sha256_hex};
use vigie_core::state::{private_dir, write_new_private};
use vigie_core::{ConfigDir, Env, Error, StateDir};
use vigie_db::Db;

use crate::service;

/// 32 random bytes, base64url without padding: the service token and the CLI token.
fn token() -> Result<String, Error> {
    Ok(URL_SAFE_NO_PAD.encode(random_bytes(32)?))
}

/// What `vigie init` was asked for besides the dirs and the tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// `--service`: write the launchd or systemd unit that keeps `vigied` running.
    pub service: bool,
}

/// Initialise the dirs `env` names, printing the two secrets the integrator needs on `out`; then what `options` adds.
pub fn run(env: &Env, out: &mut dyn Write, options: Options) -> Result<(), Error> {
    let state = StateDir::resolve(env)?;
    let config_dir = ConfigDir::resolve(env)?;
    let made = [
        state.service_token_hash_file(),
        state.cli_token_file(),
        state.webhook_key_file(),
        state.db_file(),
        config_dir.vigie_json(),
    ];
    let vigied = options.service.then(service::sibling_vigied).transpose()?;
    if let Some(found) = made.iter().find(|path| path.exists()) {
        if !options.service {
            return Err(Error::refused(format!(
                "vigie is already initialised: {} exists. Its tokens were shown once; to start over, stop vigied and \
                 remove the state dir and the config dir",
                found.display()
            )));
        }
        if let Some(vigied) = &vigied {
            service::run(env, out, &state, &config_dir, vigied)?;
        }
        return Ok(());
    }
    private_dir(state.path())?;
    private_dir(&state.logs_dir())?;
    private_dir(config_dir.path())?;
    write_new_private(
        &config_dir.vigie_json(),
        Config::default().to_text()?.as_bytes(),
    )?;
    Db::open(&state.db_file(), env)?;
    let service = token()?;
    let cli = token()?;
    let webhook = hex(&random_bytes(32)?);
    write_new_private(
        &state.service_token_hash_file(),
        sha256_hex(service.as_bytes()).as_bytes(),
    )?;
    write_new_private(&state.cli_token_file(), cli.as_bytes())?;
    write_new_private(&state.webhook_key_file(), webhook.as_bytes())?;
    writeln!(
        out,
        "state dir: {}\nconfig dir: {}\nservice token: {service}\nwebhook key: {webhook}\nShown once: give both to \
         the integrator (its state dir's vigie-token and vigie-webhook-key). Vigie keeps only the service token's hash.",
        state.path().display(),
        config_dir.path().display(),
    )?;
    if let Some(vigied) = &vigied {
        service::run(env, out, &state, &config_dir, vigied)?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    use vigie_core::Env;
    use vigie_core::config::Config;
    use vigie_core::digest::sha256_hex;

    use super::{Options, run};

    fn env(root: &Path) -> Env {
        Env::empty()
            .with("HOME", root.join("home").to_string_lossy())
            .with("VIGIE_UNDER_TEST", "1")
            .with("VIGIE_STATE_DIR", root.join("state").to_string_lossy())
            .with("VIGIE_CONFIG_DIR", root.join("config").to_string_lossy())
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn after<'a>(text: &'a str, label: &str) -> &'a str {
        text.lines()
            .find_map(|line| line.strip_prefix(label))
            .unwrap_or_else(|| panic!("no {label:?} in {text}"))
    }

    #[test]
    fn init_makes_private_files_keeps_only_the_hash_of_the_service_token_and_prints_both_secrets_once()
     {
        let root = tempfile::tempdir().unwrap();
        let env = env(root.path());
        let mut out = Vec::new();
        run(&env, &mut out, Options::default()).unwrap();
        let printed = String::from_utf8(out).unwrap();
        let service = after(&printed, "service token: ");
        let webhook = after(&printed, "webhook key: ");
        let state = root.path().join("state");
        let config = root.path().join("config");

        assert_eq!(
            std::fs::read_to_string(state.join("service-token.sha256")).unwrap(),
            sha256_hex(service.as_bytes())
        );
        assert_eq!(
            std::fs::read_to_string(state.join("webhook-key")).unwrap(),
            webhook
        );
        assert_eq!(webhook.len(), 64);
        let cli = std::fs::read_to_string(state.join("cli-token")).unwrap();
        assert_eq!(cli.len(), 43);
        assert_ne!(cli, service);
        assert!(!printed.contains(&cli), "the CLI token is never printed");
        assert_eq!(
            std::fs::read_to_string(config.join("vigie.json")).unwrap(),
            Config::default().to_text().unwrap()
        );

        for dir in [&state, &state.join("logs"), &config] {
            assert_eq!(mode(dir), 0o700, "{}", dir.display());
        }
        for file in [
            "service-token.sha256",
            "cli-token",
            "webhook-key",
            "vigie.db",
        ] {
            assert_eq!(mode(&state.join(file)), 0o600, "{file}");
        }
        assert_eq!(mode(&config.join("vigie.json")), 0o600);
    }

    #[test]
    fn init_on_an_initialised_install_replaces_nothing_and_names_the_file_it_found() {
        let root = tempfile::tempdir().unwrap();
        let env = env(root.path());
        run(&env, &mut Vec::new(), Options::default()).unwrap();
        let token = root.path().join("state/cli-token");
        let before = std::fs::read_to_string(&token).unwrap();
        let err = run(&env, &mut Vec::new(), Options::default()).unwrap_err();
        assert!(
            err.message().starts_with("vigie is already initialised: "),
            "{}",
            err.message()
        );
        assert!(
            err.message().contains("service-token.sha256 exists"),
            "{}",
            err.message()
        );
        assert_eq!(std::fs::read_to_string(&token).unwrap(), before);
    }

    #[test]
    fn init_with_service_writes_nothing_when_the_unit_has_no_vigied_to_run() {
        let root = tempfile::tempdir().unwrap();
        let env = env(root.path());
        let err = run(&env, &mut Vec::new(), Options { service: true }).unwrap_err();
        assert!(
            err.message().starts_with("vigied is not beside "),
            "{}",
            err.message()
        );
        assert!(!root.path().join("state").exists());
        assert!(!root.path().join("config").exists());
    }
}
