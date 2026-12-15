//! The MCP token refresher, one of `vigied`'s background tasks: each tick renews every stored login that expires within
//! a minute (rmcp refresh, under the store's lock), so a token is good when a scan needs it.

use std::sync::Arc;
use std::time::Duration;

use vigie_core::{Clock, ConfigDir, Env, Error, StateDir};

use super::config::http_servers;
use super::oauth::{OAuthError, refresh};
use super::store::AuthStore;

/// How often the refresher looks.
pub const TICK: Duration = Duration::from_secs(30);

/// Every HTTP server of `config/mcp.json` that holds a login, asked for its token: one about to expire is renewed, any
/// other is read as stored. The servers and what each gave, in the file's order.
pub async fn refresh_logins(env: &Env) -> Result<Vec<(String, Result<(), OAuthError>)>, Error> {
    let file = ConfigDir::resolve(env)?.mcp_json();
    let store = AuthStore::of(StateDir::resolve(env)?.path());
    let held = store.read()?;
    let mut out = Vec::new();
    for server in http_servers(&file) {
        if held.contains_key(&server.url) {
            let renewed = refresh(&store, &server.url, None).await.map(drop);
            out.push((server.name, renewed));
        }
    }
    Ok(out)
}

/// [`refresh_logins`] every [`TICK`], for ever: a login that cannot be renewed is a line in the log (never a token),
/// and the next tick tries again.
pub async fn run(env: Env, clock: Arc<dyn Clock>) {
    loop {
        match refresh_logins(&env).await {
            Ok(done) => {
                for (server, outcome) in done {
                    match outcome {
                        Ok(()) => {}
                        Err(OAuthError::NeedsLogin) => {
                            tracing::debug!("mcp-auth: {server} needs a login");
                        }
                        Err(e) => tracing::warn!("mcp-auth: {server} not refreshed: {e}"),
                    }
                }
            }
            Err(e) => tracing::warn!("mcp-auth: the logins were not read: {e}"),
        }
        clock.sleep(TICK).await;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use serde_json::json;
    use vigie_core::{Clock, Env};

    use super::{TICK, refresh_logins, run};
    use crate::mcp_auth::{AuthRecord, AuthStore, OAuthError, now_ms};

    /// A clock whose first sleeps return at once and which counts them.
    #[derive(Debug, Default)]
    struct CountingClock {
        sleeps: AtomicUsize,
        asked: std::sync::Mutex<Vec<Duration>>,
    }

    impl Clock for CountingClock {
        fn now(&self) -> f64 {
            0.0
        }

        fn monotonic(&self) -> Duration {
            Duration::ZERO
        }

        fn sleep(&self, d: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
            self.asked.lock().unwrap().push(d);
            self.sleeps.fetch_add(1, Ordering::SeqCst);
            Box::pin(tokio::task::yield_now())
        }
    }

    fn env_in(dir: &std::path::Path) -> Env {
        Env::empty()
            .with("HOME", dir.to_string_lossy())
            .with("VIGIE_STATE_DIR", dir.join("state").to_string_lossy())
            .with("VIGIE_CONFIG_DIR", dir.join("config").to_string_lossy())
    }

    fn world(dir: &std::path::Path) {
        std::fs::create_dir_all(dir.join("config")).unwrap();
        std::fs::write(
            dir.join("config").join("mcp.json"),
            json!({"mcpServers": {
                "kept": {"url": "https://kept.example/mcp"},
                "lapsed": {"url": "https://lapsed.example/mcp"},
                "never": {"url": "https://never.example/mcp"},
            }})
            .to_string(),
        )
        .unwrap();
        AuthStore::of(&dir.join("state"))
            .update(|records| {
                records.insert(
                    "https://kept.example/mcp".to_owned(),
                    AuthRecord {
                        access: "a".to_owned(),
                        expires: Some(now_ms() + 3_600_000),
                        ..AuthRecord::default()
                    },
                );
                records.insert(
                    "https://lapsed.example/mcp".to_owned(),
                    AuthRecord {
                        access: "b".to_owned(),
                        expires: Some(now_ms() + 1_000),
                        ..AuthRecord::default()
                    },
                );
            })
            .unwrap();
    }

    #[tokio::test]
    async fn only_servers_that_hold_a_login_are_asked_in_the_configs_order() {
        let dir = tempfile::tempdir().unwrap();
        world(dir.path());
        assert_eq!(
            refresh_logins(&env_in(dir.path())).await.unwrap(),
            [
                ("kept".to_owned(), Ok(())),
                ("lapsed".to_owned(), Err(OAuthError::NeedsLogin)),
            ]
        );
    }

    #[tokio::test]
    async fn the_loop_sleeps_a_tick_after_each_pass_and_survives_a_pass_that_fails() {
        let dir = tempfile::tempdir().unwrap();
        world(dir.path());
        std::fs::write(dir.path().join("state").join("mcp-auth.json"), "{").unwrap();
        let clock = Arc::new(CountingClock::default());
        let task = tokio::spawn(run(env_in(dir.path()), clock.clone()));
        while clock.sleeps.load(Ordering::SeqCst) < 3 {
            tokio::task::yield_now().await;
        }
        task.abort();
        assert!(clock.asked.lock().unwrap().iter().all(|d| *d == TICK));
    }

    #[tokio::test]
    async fn the_loop_renews_nothing_it_cannot_and_keeps_going_over_logins_that_need_a_person() {
        let dir = tempfile::tempdir().unwrap();
        world(dir.path());
        let clock = Arc::new(CountingClock::default());
        let task = tokio::spawn(run(env_in(dir.path()), clock.clone()));
        while clock.sleeps.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
        task.abort();
        let held = AuthStore::of(&dir.path().join("state")).read().unwrap();
        assert_eq!(
            held.get("https://lapsed.example/mcp")
                .map(|r| r.access.as_str()),
            Some("b")
        );
    }
}
