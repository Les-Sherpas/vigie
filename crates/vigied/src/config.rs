//! What `vigied` runs with: the state and config dirs, `vigie.json` with the environment's overrides (spec §2.1), and
//! the address it may serve: loopback only, unless `listen_public` (the server case, a tailnet address).

use std::net::SocketAddr;

use vigie_core::config::{Config, LegacyNote};
use vigie_core::{ConfigDir, Env, Error, StateDir};

/// The daemon's settings, resolved.
#[derive(Debug, Clone)]
pub struct Settings {
    pub state: StateDir,
    pub config_dir: ConfigDir,
    pub config: Config,
    /// What `vigie.json` still holds in an earlier release's shape, logged at boot.
    pub legacy_note: Option<LegacyNote>,
    pub listen: SocketAddr,
}

/// The dirs `env` names, `vigie.json` in the config dir (its defaults when missing) with the environment's
/// overrides, and the address checked.
pub fn load(env: &Env) -> Result<Settings, Error> {
    let state = StateDir::resolve(env)?;
    let config_dir = ConfigDir::resolve(env)?;
    let (config, legacy_note) = Config::load_noting(&config_dir, env)?;
    let listen = listen_addr(&config)?;
    Ok(Settings {
        state,
        config_dir,
        config,
        legacy_note,
        listen,
    })
}

/// `listen` as an address and port, refused when it is not a loopback address and `listen_public` is off.
pub fn listen_addr(config: &Config) -> Result<SocketAddr, Error> {
    let addr: SocketAddr = config.listen.parse().map_err(|_| {
        Error::refused(format!(
            "listen {:?} is not an address and port (e.g. 127.0.0.1:8790)",
            config.listen
        ))
    })?;
    if !addr.ip().is_loopback() && !config.listen_public {
        return Err(Error::refused(format!(
            "listen {addr} is not a loopback address: set \"listen_public\": true in vigie.json to serve it (the \
             server case, a tailnet address)"
        )));
    }
    Ok(addr)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::{listen_addr, load};
    use vigie_core::config::Config;
    use vigie_core::{Env, Error};

    fn listening(listen: &str, public: bool) -> Config {
        Config {
            listen: listen.to_owned(),
            listen_public: public,
            ..Config::default()
        }
    }

    #[test]
    fn a_loopback_address_is_served_and_any_other_only_with_listen_public() {
        assert_eq!(
            listen_addr(&listening("127.0.0.1:8790", false)).unwrap(),
            "127.0.0.1:8790".parse().unwrap()
        );
        assert!(listen_addr(&listening("[::1]:8790", false)).is_ok());
        for public in ["100.64.0.7:8790", "0.0.0.0:8790", "[::]:8790"] {
            match listen_addr(&listening(public, false)) {
                Err(Error::Refused { message, .. }) => {
                    assert!(message.contains("is not a loopback address"), "{message}");
                }
                other => panic!("{public}: {other:?}"),
            }
            assert!(listen_addr(&listening(public, true)).is_ok(), "{public}");
        }
        let err = listen_addr(&listening("localhost:8790", false)).unwrap_err();
        assert_eq!(
            err.message(),
            "listen \"localhost:8790\" is not an address and port (e.g. 127.0.0.1:8790)"
        );
    }

    #[test]
    fn load_reads_the_dirs_the_file_and_the_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("vigie.json"),
            r#"{"listen": "100.64.0.7:8790", "listen_public": true}"#,
        )
        .unwrap();
        let env = Env::empty()
            .with("HOME", dir.path().to_str().unwrap())
            .with("VIGIE_UNDER_TEST", "1")
            .with("VIGIE_STATE_DIR", state.to_str().unwrap())
            .with("VIGIE_CONFIG_DIR", config.to_str().unwrap())
            .with("VIGIE_WEBHOOK_URL", "http://o:7380");
        let settings = load(&env).unwrap();
        assert_eq!(settings.state.path(), state);
        assert_eq!(settings.config_dir.path(), config);
        assert_eq!(settings.listen, "100.64.0.7:8790".parse().unwrap());
        assert_eq!(
            settings.config.delivery.webhook.url.as_deref(),
            Some("http://o:7380")
        );
        let local = load(&env.with("VIGIE_LISTEN", "127.0.0.1:0")).unwrap();
        assert_eq!(local.listen.port(), 0);
    }
}
