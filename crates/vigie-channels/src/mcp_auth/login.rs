//! The logins `vigied` waits on: one started by `POST /v1/mcp-auth/login` (the authorization URL out, its PKCE session
//! kept) and finished by the redirect that brings its `state` back, whether the browser lands on
//! `/v1/mcp-auth/callback` or `vigie mcp-auth login --redirected` posts the pasted address. A redirect is honoured
//! once, within [`LOGIN_TTL`].
//!
//! A login against a client the entry names (`oauth.clientId`) that never comes back is a stuck login of a client that
//! does not list Vigie's redirect URI: the authorization server shows its own error page and no redirect reaches
//! `vigied`. [`Logins::notes`] keeps what a person should do about it, for `status` to name.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use vigie_core::config::Config;
use vigie_core::{ConfigDir, Env, Error, StateDir};

use super::config::{HttpServer, McpOAuth, http_servers};
use super::oauth::{Login, authorize_url, exchange_code};
use super::store::AuthStore;
use crate::exec::RealExec;
use crate::secrets::{COMMAND_TIMEOUT, command_value};

/// How long a started login waits for its redirect.
pub const LOGIN_TTL: Duration = Duration::from_mins(10);

/// What an authorization server's redirect carries back.
#[derive(Debug, Default, Clone)]
pub struct Redirect {
    /// The login's state
    pub state: Option<String>,
    /// The authorization code
    pub code: Option<String>,
    /// The authorization server's issuer (RFC 9207)
    pub iss: Option<String>,
    /// The authorization server's refusal
    pub error: Option<String>,
    /// Its words
    pub error_description: Option<String>,
}

/// `http://127.0.0.1:<port>/v1/mcp-auth/callback`, the port `listen` (`host:port`) names: the redirect URI every Vigie
/// login registers, so an SSH tunnel to the port makes the redirect load from another machine.
pub fn redirect_uri(listen: &str) -> Result<String, Error> {
    let port = listen
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse::<u16>().ok())
        .ok_or_else(|| Error::refused(format!("listen {listen:?} has no port")))?;
    Ok(format!("http://127.0.0.1:{port}/v1/mcp-auth/callback"))
}

/// Forget the login of the HTTP server `server` of `config/mcp.json`: its record removed from `mcp-auth.json` (whether
/// there was one). `NotFound` for a server the file does not hold.
pub fn logout(env: &Env, server: &str) -> Result<bool, Error> {
    let file = ConfigDir::resolve(env)?.mcp_json();
    let found = http_servers(&file)
        .into_iter()
        .find(|candidate| candidate.name == server)
        .ok_or_else(|| Error::NotFound(format!("mcp.json has no HTTP server named {server:?}")))?;
    let store = AuthStore::of(StateDir::resolve(env)?.path());
    store.update(|records| records.remove(&found.url).is_some())
}

/// A login waiting for its redirect.
struct Waiting {
    name: String,
    store: AuthStore,
    login: Login,
    at: Instant,
}

#[derive(Default)]
struct Inner {
    /// By the login's `state`.
    waiting: HashMap<String, Waiting>,
    /// By server name: why a login did not finish and what to do about it.
    notes: BTreeMap<String, String>,
}

/// The logins `vigied` waits on, shared by its routes.
#[derive(Clone, Default)]
pub struct Logins(Arc<Mutex<Inner>>);

impl std::fmt::Debug for Logins {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Logins { .. }")
    }
}

/// The entry's `oauth` with its `clientSecret` resolved (a `!cmd` runs, off the async workers): the secret itself never
/// lives in `mcp.json`.
async fn resolved(
    env: &Env,
    server: &str,
    oauth: Option<McpOAuth>,
) -> Result<Option<McpOAuth>, Error> {
    let Some(mut oauth) = oauth else {
        return Ok(None);
    };
    if let Some(secret) = oauth.client_secret.take() {
        let (env, what) = (
            env.clone(),
            format!("MCP server {server} oauth.clientSecret"),
        );
        let value = tokio::task::spawn_blocking(move || {
            command_value(&RealExec::new(env), &secret, &what, COMMAND_TIMEOUT)
        })
        .await
        .map_err(Error::internal)??;
        oauth.client_secret = Some(value);
    }
    Ok(Some(oauth))
}

/// What a person should do about a login with the entry's own client that has not finished.
fn stuck_login_note(client_id: &str, redirect: &str) -> String {
    format!(
        "a login with the client {client_id:?} of mcp.json (oauth.clientId) was started and has not finished: if the browser refused the redirect, that client does not list {redirect}; add it there (a server that registers clients itself also accepts mcp.json without oauth.clientId)"
    )
}

impl Logins {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The login `state` names, taken: a redirect is honoured once.
    fn take(&self, state: &str) -> Option<Waiting> {
        let mut inner = self.lock();
        inner.waiting.retain(|_, w| w.at.elapsed() < LOGIN_TTL);
        inner.waiting.remove(state)
    }

    /// Why each server's last login did not finish, by server name.
    pub fn notes(&self) -> BTreeMap<String, String> {
        self.lock().notes.clone()
    }

    /// Start a login to the HTTP server `server` of `config/mcp.json`: its authorization server discovered, a client
    /// chosen (the entry's `oauth.clientId`, else one this store registered for this redirect, else a new one), and
    /// the authorization URL to open in a browser. `NotFound` for a server the file does not hold, `Unavailable` when
    /// the server or its authorization server fails.
    pub async fn start(&self, env: &Env, server: &str) -> Result<String, Error> {
        let file = ConfigDir::resolve(env)?.mcp_json();
        let HttpServer {
            name, url, oauth, ..
        } = http_servers(&file)
            .into_iter()
            .find(|candidate| candidate.name == server)
            .ok_or_else(|| {
                Error::NotFound(format!("mcp.json has no HTTP server named {server:?}"))
            })?;
        let config = Config::load(&ConfigDir::resolve(env)?, env)?;
        let redirect = redirect_uri(&config.listen)?;
        let store = AuthStore::of(StateDir::resolve(env)?.path());
        let oauth = resolved(env, &name, oauth).await?;
        let client_id = oauth.as_ref().and_then(|oauth| oauth.client_id.clone());
        let login = authorize_url(&store, &url, oauth.as_ref(), &redirect)
            .await
            .map_err(|e| Error::Unavailable(format!("MCP server {name}: {e}")))?;
        let answer = login.url.clone();
        let state = login.state.clone();
        let mut inner = self.lock();
        inner.waiting.retain(|_, w| w.at.elapsed() < LOGIN_TTL);
        inner.waiting.insert(
            state,
            Waiting {
                name: name.clone(),
                store,
                login,
                at: Instant::now(),
            },
        );
        match client_id {
            Some(id) => {
                inner
                    .notes
                    .insert(name.clone(), stuck_login_note(&id, &redirect));
            }
            None => {
                inner.notes.remove(&name);
            }
        }
        Ok(answer)
    }

    /// A redirect's answer: the login it finishes stored (the server's name), or why not.
    pub async fn finish(&self, redirect: Redirect) -> Result<String, String> {
        let state = redirect.state.ok_or("the redirect carries no state")?;
        let waiting = self.take(&state).ok_or(
            "no login waits for this redirect: start it again with `vigie mcp-auth login <server>`",
        )?;
        if let Some(error) = redirect.error {
            let said = redirect.error_description.unwrap_or(error);
            self.lock().notes.insert(
                waiting.name.clone(),
                format!("the authorization server refused the login: {said}"),
            );
            return Err(format!("{}: {said}", waiting.name));
        }
        let code = redirect
            .code
            .ok_or_else(|| format!("{}: the redirect carries no code", waiting.name))?;
        match exchange_code(
            &waiting.store,
            &waiting.login,
            &code,
            &state,
            redirect.iss.as_deref(),
        )
        .await
        {
            Ok(_) => {
                tracing::info!("mcp-auth: logged in to {}", waiting.name);
                self.lock().notes.remove(&waiting.name);
                Ok(waiting.name)
            }
            Err(e) => {
                self.lock().notes.insert(
                    waiting.name.clone(),
                    format!("the code was not exchanged: {e}"),
                );
                Err(format!("{}: {e}", waiting.name))
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use vigie_core::Env;

    use super::{McpOAuth, redirect_uri, resolved, stuck_login_note};

    #[test]
    fn the_redirect_is_the_loopback_callback_of_the_listen_port() {
        assert_eq!(
            redirect_uri("127.0.0.1:8790").unwrap(),
            "http://127.0.0.1:8790/v1/mcp-auth/callback"
        );
        assert_eq!(
            redirect_uri("100.64.0.7:9000").unwrap(),
            "http://127.0.0.1:9000/v1/mcp-auth/callback"
        );
        assert!(redirect_uri("localhost").is_err());
    }

    #[test]
    fn a_stuck_login_note_names_the_client_the_redirect_to_list_and_the_way_out() {
        assert_eq!(
            stuck_login_note("1234.5678", "http://127.0.0.1:8790/v1/mcp-auth/callback"),
            "a login with the client \"1234.5678\" of mcp.json (oauth.clientId) was started and has not finished: if the browser refused the redirect, that client does not list http://127.0.0.1:8790/v1/mcp-auth/callback; add it there (a server that registers clients itself also accepts mcp.json without oauth.clientId)"
        );
    }

    #[tokio::test]
    async fn a_literal_client_secret_and_the_scopes_of_an_entry_reach_the_login_as_written() {
        let oauth = McpOAuth {
            client_id: Some("1234.5678".to_owned()),
            client_secret: Some("shh".to_owned()),
            scopes: vec!["search:read.public".to_owned()],
        };
        assert_eq!(
            resolved(&Env::empty(), "slack", Some(oauth.clone()))
                .await
                .unwrap(),
            Some(oauth)
        );
        assert_eq!(resolved(&Env::empty(), "slack", None).await.unwrap(), None);
    }
}
