//! Where each HTTP server of `config/mcp.json` stands: `ok`, `login needed` or `unreachable`, found by asking it (one
//! `initialize`, with what the server takes: its own headers, or the bearer of its login).

use std::collections::BTreeMap;
use std::sync::Arc;

use vigie_core::http::HttpClient;
use vigie_core::{ConfigDir, Env, Error, StateDir};

use super::config::{HttpServer, http_servers};
use super::oauth::{OAuthError, Probe, probe, refresh};
use super::store::AuthStore;
use crate::exec::Exec;
use crate::mcp::{has_authorization, mcp_server};

/// The server answers with what it takes.
pub const OK: &str = "ok";
/// A person must log in: no login, one that cannot be renewed, or a token the server refused.
pub const LOGIN_NEEDED: &str = "login needed";
/// The server (or the header command that opens it) does not answer.
pub const UNREACHABLE: &str = "unreachable";

/// One server and where it stands, with why when a person can act on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerStatus {
    pub server: String,
    pub status: &'static str,
    pub detail: Option<String>,
}

impl ServerStatus {
    fn of(server: &str, status: &'static str, detail: Option<String>) -> ServerStatus {
        ServerStatus {
            server: server.to_owned(),
            status,
            detail,
        }
    }
}

fn probed(server: &str, answer: Probe) -> ServerStatus {
    match answer {
        Probe::Open => ServerStatus::of(server, OK, None),
        Probe::NeedsLogin => ServerStatus::of(server, LOGIN_NEEDED, None),
        Probe::Failed(why) => ServerStatus::of(server, UNREACHABLE, Some(why)),
    }
}

/// One server's status. `notes` (`Logins::notes`) say why a login did not finish: they ride on `login needed`.
async fn one(
    env: &Env,
    exec: Arc<dyn Exec>,
    server: HttpServer,
    notes: &BTreeMap<String, String>,
) -> ServerStatus {
    let HttpServer { name, url, .. } = server;
    let file = match ConfigDir::resolve(env) {
        Ok(dir) => dir.mcp_json(),
        Err(e) => return ServerStatus::of(&name, UNREACHABLE, Some(e.message().to_owned())),
    };
    let resolving = {
        let (name, exec) = (name.clone(), Arc::clone(&exec));
        tokio::task::spawn_blocking(move || mcp_server(&name, &file, exec.as_ref()))
    };
    let endpoint = match resolving.await {
        Ok(Ok(endpoint)) => endpoint,
        Ok(Err(e)) => return ServerStatus::of(&name, UNREACHABLE, Some(e.message().to_owned())),
        Err(e) => return ServerStatus::of(&name, UNREACHABLE, Some(e.to_string())),
    };
    let http = match HttpClient::new(env) {
        Ok(http) => http,
        Err(e) => return ServerStatus::of(&name, UNREACHABLE, Some(e.message().to_owned())),
    };
    let mut headers = endpoint.headers;
    let mut status = if has_authorization(&headers) {
        probed(&name, probe(&http, &url, &headers).await)
    } else {
        let store = match StateDir::resolve(env) {
            Ok(state) => AuthStore::of(state.path()),
            Err(e) => return ServerStatus::of(&name, UNREACHABLE, Some(e.message().to_owned())),
        };
        match store.get(&url) {
            Err(e) => ServerStatus::of(&name, UNREACHABLE, Some(e.message().to_owned())),
            Ok(None) => probed(&name, probe(&http, &url, &headers).await),
            Ok(Some(_)) => match refresh(&store, &url, None).await {
                Ok(access) => {
                    headers.push(("Authorization".to_owned(), format!("Bearer {access}")));
                    let answer = probe(&http, &url, &headers).await;
                    let refused = answer == Probe::NeedsLogin;
                    let mut status = probed(&name, answer);
                    if refused {
                        status.detail = Some("the server refused the stored token".to_owned());
                    }
                    status
                }
                Err(OAuthError::NeedsLogin) => ServerStatus::of(&name, LOGIN_NEEDED, None),
                Err(OAuthError::Failed(why)) => ServerStatus::of(&name, UNREACHABLE, Some(why)),
            },
        }
    };
    if status.status == LOGIN_NEEDED && status.detail.is_none() {
        status.detail = notes.get(&name).cloned();
    }
    status
}

/// Every HTTP server of `config/mcp.json`, in the file's order, each asked at once.
pub async fn statuses(
    env: &Env,
    exec: &Arc<dyn Exec>,
    notes: &BTreeMap<String, String>,
) -> Result<Vec<ServerStatus>, Error> {
    let file = ConfigDir::resolve(env)?.mcp_json();
    let mut asked = tokio::task::JoinSet::new();
    let servers = http_servers(&file);
    let count = servers.len();
    for (at, server) in servers.into_iter().enumerate() {
        let (env, exec, notes) = (env.clone(), Arc::clone(exec), notes.clone());
        asked.spawn(async move { (at, one(&env, exec, server, &notes).await) });
    }
    let mut out: Vec<Option<ServerStatus>> = vec![None; count];
    while let Some(answer) = asked.join_next().await {
        let (at, status) = answer.map_err(Error::internal)?;
        if let Some(slot) = out.get_mut(at) {
            *slot = Some(status);
        }
    }
    Ok(out.into_iter().flatten().collect())
}

/// One server's status: `NotFound` when `config/mcp.json` has no HTTP server of that name.
pub async fn status_of(
    env: &Env,
    exec: &Arc<dyn Exec>,
    notes: &BTreeMap<String, String>,
    name: &str,
) -> Result<ServerStatus, Error> {
    let file = ConfigDir::resolve(env)?.mcp_json();
    let server = http_servers(&file)
        .into_iter()
        .find(|server| server.name == name)
        .ok_or_else(|| Error::NotFound(format!("mcp.json has no HTTP server named {name:?}")))?;
    Ok(one(env, Arc::clone(exec), server, notes).await)
}
