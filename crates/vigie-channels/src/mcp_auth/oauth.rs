//! MCP OAuth on rmcp's `auth`: discovery (protected-resource metadata, then RFC 8414 / OIDC), dynamic client
//! registration, the authorization code with PKCE S256 and the `resource` parameter, and refresh are rmcp's; this
//! module keeps rmcp's credentials as `mcp-auth.json` records ([`AuthStore`]) and decides when each step runs.
//!
//! - A login ([`authorize_url`], then [`exchange_code`] with what the redirect brought back) uses the entry's
//!   `oauth.clientId` when it names one, else a client this store registered with the same redirect, else registers
//!   one, named [`CLIENT_NAME`]. Vigie's logins are its own: its client registrations and refresh tokens are not
//!   the host's, so neither one's rotation breaks the other.
//! - [`refresh`] hands back the stored access token, renewed first when it expires within a minute or is the one a
//!   server refused, and picks up the one another process stored.
//!   It holds the store's lock across its read, the token request and the write: of two processes finding one token
//!   expired, the second reads the first's new token instead of refreshing again.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationMetadata, AuthorizationRequest,
    AuthorizationSession, CredentialStore, OAuthClientConfig, OAuthTokenResponse,
    StoredCredentials,
};
use serde_json::{Value, json};
use vigie_core::http::{HttpClient, JSON_CONTENT_TYPE};

use super::config::McpOAuth;
use super::store::{AuthRecord, AuthStore};

/// The MCP protocol revision [`probe`]'s `initialize` speaks.
const PROTOCOL: &str = "2025-06-18";

/// A token this close to its expiry is refreshed before it is sent.
pub const REFRESH_AHEAD_MS: i64 = 60_000;
/// The name a registered client goes by.
pub const CLIENT_NAME: &str = "Vigie";
/// Where a login is done, as a notice says it.
pub const LOGIN_HINT: &str = "run `vigie mcp-auth login <server>`";
/// The authorization server metadata field that lists how a client authenticates at the token endpoint, and the one
/// method a server that wants the secret in the request body lists.
const AUTH_METHODS: &str = "token_endpoint_auth_methods_supported";
const SECRET_POST: &str = "client_secret_post";
/// How long [`probe`] waits for a server.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a token could not be had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OAuthError {
    /// No token, or none a refresh can renew: a person must log in.
    NeedsLogin,
    /// Discovery, registration, a token request or the store failed.
    Failed(String),
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OAuthError::NeedsLogin => write!(f, "needs a login: {LOGIN_HINT}"),
            OAuthError::Failed(text) => f.write_str(text),
        }
    }
}

impl From<AuthError> for OAuthError {
    fn from(error: AuthError) -> OAuthError {
        match error {
            AuthError::AuthorizationRequired | AuthError::TokenRefreshRejected(_) => {
                OAuthError::NeedsLogin
            }
            other => {
                let mut text = other.to_string();
                let mut cause = std::error::Error::source(&other);
                while let Some(c) = cause {
                    let more = c.to_string();
                    if !text.contains(&more) {
                        text.push_str(": ");
                        text.push_str(&more);
                    }
                    cause = c.source();
                }
                OAuthError::Failed(text)
            }
        }
    }
}

impl From<vigie_core::Error> for OAuthError {
    fn from(error: vigie_core::Error) -> OAuthError {
        OAuthError::Failed(error.message().to_owned())
    }
}

/// Now, epoch milliseconds: what a record's `expires` is measured against.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or_default()
}

/// Whether `record`'s access token expires within [`REFRESH_AHEAD_MS`] of `now`.
fn expiring(record: &AuthRecord, now: i64) -> bool {
    record
        .expires
        .is_some_and(|expires| expires.saturating_sub(now) < REFRESH_AHEAD_MS)
}

/// The store's lock, taken off the async workers: a holder may be another process's token request.
async fn locked(store: &AuthStore) -> Result<std::fs::File, OAuthError> {
    let store = store.clone();
    tokio::task::spawn_blocking(move || store.lock())
        .await
        .map_err(|e| OAuthError::Failed(e.to_string()))?
        .map_err(OAuthError::from)
}

fn store_error(error: &vigie_core::Error) -> AuthError {
    AuthError::CredentialStoreError(error.message().to_owned())
}

/// rmcp's credentials for one server, kept as its `mcp-auth.json` record. `base` gives what rmcp's credentials do not
/// hold (the endpoints, the client secret, the resource, the redirect). rmcp writes only inside [`refresh`] and
/// [`exchange_code`], which hold the store's lock.
struct RecordCredentials {
    store: AuthStore,
    url: String,
    base: AuthRecord,
}

#[async_trait::async_trait]
impl CredentialStore for RecordCredentials {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let record = self.store.get(&self.url).map_err(|e| store_error(&e))?;
        record.as_ref().map(stored_of).transpose()
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let record = record_of(&credentials, &self.base)?;
        let mut records = self.store.read().map_err(|e| store_error(&e))?;
        records.insert(self.url.clone(), record);
        self.store.write(&records).map_err(|e| store_error(&e))
    }

    async fn clear(&self) -> Result<(), AuthError> {
        let mut records = self.store.read().map_err(|e| store_error(&e))?;
        if records.remove(&self.url).is_some() {
            self.store.write(&records).map_err(|e| store_error(&e))?;
        }
        Ok(())
    }
}

/// A record as rmcp's credentials: the time left before `expires` as `expires_in`, received now.
fn stored_of(record: &AuthRecord) -> Result<StoredCredentials, AuthError> {
    let now = now_ms();
    let mut token = serde_json::Map::new();
    token.insert("access_token".into(), json!(record.access));
    token.insert("token_type".into(), json!("bearer"));
    if let Some(refresh) = &record.refresh {
        token.insert("refresh_token".into(), json!(refresh));
    }
    if let Some(expires) = record.expires {
        token.insert(
            "expires_in".into(),
            json!(expires.saturating_sub(now).max(0) / 1000),
        );
    }
    if let Some(scope) = &record.scope {
        token.insert("scope".into(), json!(scope));
    }
    let token: OAuthTokenResponse = serde_json::from_value(Value::Object(token))
        .map_err(|e| AuthError::CredentialStoreError(e.to_string()))?;
    let scopes = record
        .scope
        .as_deref()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    Ok(StoredCredentials::new(
        record.client_id.clone().unwrap_or_default(),
        Some(token),
        scopes,
        u64::try_from(now / 1000).ok(),
    ))
}

/// rmcp's credentials as a record over `base`: a refresh token the answer leaves out is kept, and a lifetime too long
/// for the clock's range reads as never expiring.
fn record_of(credentials: &StoredCredentials, base: &AuthRecord) -> Result<AuthRecord, AuthError> {
    let token = credentials
        .token_response
        .as_ref()
        .ok_or_else(|| AuthError::CredentialStoreError("no token to store".to_owned()))?;
    let token =
        serde_json::to_value(token).map_err(|e| AuthError::CredentialStoreError(e.to_string()))?;
    let text = |key: &str| token.get(key).and_then(Value::as_str).map(str::to_owned);
    let received = credentials
        .token_received_at
        .and_then(|at| i64::try_from(at).ok())
        .unwrap_or_else(|| now_ms() / 1000);
    let scope = if credentials.granted_scopes.is_empty() {
        text("scope").or_else(|| base.scope.clone())
    } else {
        Some(credentials.granted_scopes.join(" "))
    };
    Ok(AuthRecord {
        access: text("access_token").unwrap_or_default(),
        refresh: text("refresh_token").or_else(|| base.refresh.clone()),
        expires: token
            .get("expires_in")
            .and_then(Value::as_i64)
            .map(|seconds| received.saturating_add(seconds).saturating_mul(1000)),
        client_id: Some(credentials.client_id.clone()),
        scope,
        ..base.clone()
    })
}

/// The stored token of the server at `url`: as stored while it is good for another minute and is not `stale` (the
/// one a 401 refused), else refreshed. Under the store's lock, so a token another process refreshed meanwhile is read,
/// not refreshed again.
pub async fn refresh(
    store: &AuthStore,
    url: &str,
    stale: Option<&str>,
) -> Result<String, OAuthError> {
    let _lock = locked(store).await?;
    let record = store.get(url)?.ok_or(OAuthError::NeedsLogin)?;
    if !expiring(&record, now_ms()) && stale.is_none_or(|stale| stale != record.access) {
        return Ok(record.access);
    }
    if record.refresh.is_none() {
        return Err(OAuthError::NeedsLogin);
    }
    let manager = refresher(store, url, &record).await?;
    manager.refresh_token().await?;
    store
        .get(url)?
        .map(|record| record.access)
        .ok_or(OAuthError::NeedsLogin)
}

/// rmcp's manager for refreshing `record`: its endpoints as stored (discovered again when it has none), its client,
/// and the record as its credentials.
async fn refresher(
    store: &AuthStore,
    url: &str,
    record: &AuthRecord,
) -> Result<AuthorizationManager, OAuthError> {
    let client_id = record
        .client_id
        .clone()
        .filter(|id| !id.is_empty())
        .ok_or(OAuthError::NeedsLogin)?;
    // The resource indicator rmcp sends is its base URL's.
    let mut manager = AuthorizationManager::new(record.resource.as_deref().unwrap_or(url)).await?;
    let mut base = record.clone();
    let metadata = if let Some(metadata) = stored_metadata(record) {
        metadata
    } else {
        let metadata = AuthorizationManager::new(url)
            .await?
            .resolve_metadata()
            .await?
            .metadata;
        base.token_url = Some(metadata.token_endpoint.clone());
        base.authorization_url = Some(metadata.authorization_endpoint.clone());
        metadata
    };
    manager.set_metadata(metadata);
    let redirect = record
        .redirect_uri
        .clone()
        .unwrap_or_else(|| url.to_owned());
    let mut config = OAuthClientConfig::new(client_id, redirect);
    if let Some(secret) = &record.client_secret {
        config = config.with_client_secret(secret.clone());
    }
    manager.configure_client(config)?;
    manager.set_credential_store(RecordCredentials {
        store: store.clone(),
        url: url.to_owned(),
        base,
    });
    Ok(manager)
}

/// A login started: the page to send the browser to, and what finishes it when the redirect comes back.
pub struct Login {
    session: AuthorizationSession,
    /// The server's URL, its record's key.
    pub server: String,
    /// The authorization URL.
    pub url: String,
    /// The `state` the redirect brings back.
    pub state: String,
}

impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login")
            .field("server", &self.server)
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

/// What a record holds of its authorization server, as rmcp's metadata, so a refresh needs no discovery: the token and
/// authorization endpoints, and `client_secret_post` as the one method when the login used it (rmcp then sends the
/// secret in the body, not as Basic). None: the record names no token endpoint.
fn stored_metadata(record: &AuthRecord) -> Option<AuthorizationMetadata> {
    let token_url = record.token_url.as_ref()?;
    let mut metadata = AuthorizationMetadata::default();
    if record.auth_method.as_deref() == Some(SECRET_POST) {
        metadata
            .additional_fields
            .insert(AUTH_METHODS.to_owned(), json!([SECRET_POST]));
    }
    metadata.token_endpoint.clone_from(token_url);
    metadata.authorization_endpoint = record
        .authorization_url
        .clone()
        .unwrap_or_else(|| token_url.clone());
    Some(metadata)
}

/// Whether the authorization server takes the client secret only in the token request's body (Slack's does), which is
/// when rmcp sends it there.
fn secret_in_body(metadata: &AuthorizationMetadata) -> bool {
    metadata
        .additional_fields
        .get(AUTH_METHODS)
        .and_then(Value::as_array)
        .is_some_and(|methods| {
            let lists = |name: &str| methods.iter().any(|m| m.as_str() == Some(name));
            lists(SECRET_POST) && !lists("client_secret_basic")
        })
}

/// The request asking for the entry's `oauth.scopes`, or, without any, for rmcp's initial choice (the server's list).
fn scoped(request: AuthorizationRequest, oauth: Option<&McpOAuth>) -> AuthorizationRequest {
    match oauth.map(|oauth| oauth.scopes.as_slice()) {
        Some(scopes) if !scopes.is_empty() => request.with_scopes(scopes.iter().cloned()),
        _ => request.with_initial_scope_selection(),
    }
}

/// Start a login to the server at `server_url`, the browser coming back to `redirect_uri`: the authorization server
/// discovered, the client chosen (the entry's `oauth.clientId` with its secret; else one stored for this redirect; else
/// one registered now), and the authorization URL with its PKCE challenge, `state`, `resource` and the entry's
/// `oauth.scopes` (the server's own list without any).
pub async fn authorize_url(
    store: &AuthStore,
    server_url: &str,
    oauth: Option<&McpOAuth>,
    redirect_uri: &str,
) -> Result<Login, OAuthError> {
    let client_id = oauth.and_then(|oauth| oauth.client_id.as_deref());
    let mut manager = AuthorizationManager::new(server_url).await?;
    let metadata = manager.resolve_metadata().await?.metadata;
    manager.set_metadata(metadata.clone());
    let stored = store
        .get(server_url)?
        .filter(|record| record.redirect_uri.as_deref() == Some(redirect_uri))
        .and_then(|record| Some((record.client_id?, record.client_secret)));
    let (client_id, secret) = match (client_id, stored) {
        (Some(id), _) => (
            id.to_owned(),
            oauth.and_then(|oauth| oauth.client_secret.clone()),
        ),
        (None, Some(stored)) => stored,
        (None, None) => {
            let scopes = manager.select_initial_scopes(&[]).await;
            let scopes: Vec<&str> = scopes.iter().map(String::as_str).collect();
            let config = manager
                .register_client(CLIENT_NAME, redirect_uri, &scopes)
                .await?;
            (config.client_id, config.client_secret)
        }
    };
    let mut request = scoped(
        AuthorizationRequest::new(redirect_uri)
            .with_client_name(CLIENT_NAME)
            .with_preregistered_client(client_id),
        oauth,
    );
    let post = secret_in_body(&metadata);
    if let Some(secret) = &secret {
        request = request.with_client_secret(secret.clone());
    }
    let mut session = AuthorizationSession::new(manager, request)
        .await
        .map_err(|(_, e)| OAuthError::from(e))?;
    let url = session.auth_url.clone();
    let parsed = url::Url::parse(&url).map_err(|e| OAuthError::Failed(format!("{url}: {e}")))?;
    // A browser opens it: a web page only, whatever the discovered metadata names.
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(OAuthError::Failed(format!(
            "the authorization endpoint is no web address: {url}"
        )));
    }
    let param = |name: &str| {
        parsed
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    let state = param("state")
        .ok_or_else(|| OAuthError::Failed("the authorization URL carries no state".to_owned()))?;
    session
        .auth_manager
        .set_credential_store(RecordCredentials {
            store: store.clone(),
            url: server_url.to_owned(),
            base: AuthRecord {
                token_url: Some(metadata.token_endpoint),
                authorization_url: Some(metadata.authorization_endpoint),
                auth_method: (post && secret.is_some()).then(|| SECRET_POST.to_owned()),
                client_secret: secret,
                resource: param("resource"),
                redirect_uri: Some(redirect_uri.to_owned()),
                ..AuthRecord::default()
            },
        });
    Ok(Login {
        session,
        server: server_url.to_owned(),
        url,
        state,
    })
}

/// Finish `login` with the redirect's `code`, `state` and `iss` (when it has one): the code exchanged with its PKCE
/// verifier, the tokens stored as the server's record, replacing any it had.
pub async fn exchange_code(
    store: &AuthStore,
    login: &Login,
    code: &str,
    state: &str,
    issuer: Option<&str>,
) -> Result<AuthRecord, OAuthError> {
    let _lock = locked(store).await?;
    login
        .session
        .handle_callback_with_issuer(code, state, issuer)
        .await?;
    store
        .get(&login.server)?
        .ok_or_else(|| OAuthError::Failed("the tokens were not stored".to_owned()))
}

/// What an unauthorized `initialize` gets from a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// It answers.
    Open,
    /// 401: it needs a login (or its credentials were refused).
    NeedsLogin,
    /// Anything else: why.
    Failed(String),
}

/// Ask the server at `url` whether it needs a login: one `initialize` with `headers` (a server's own, or the bearer of
/// its login), none for a server asked without credentials.
pub async fn probe(http: &HttpClient, url: &str, headers: &[(String, String)]) -> Probe {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL,
            "capabilities": {},
            "clientInfo": {"name": "vigie", "version": env!("CARGO_PKG_VERSION")},
        },
    });
    let mut sent = vec![
        ("Accept", "application/json, text/event-stream"),
        ("Content-Type", JSON_CONTENT_TYPE),
        ("User-Agent", "vigie/1"),
    ];
    sent.extend(headers.iter().map(|(n, v)| (n.as_str(), v.as_str())));
    match http
        .raw(
            "POST",
            url,
            &sent,
            Some(body.to_string()),
            Some(PROBE_TIMEOUT),
        )
        .await
    {
        Ok(answer) if answer.status == 401 => Probe::NeedsLogin,
        Ok(answer) if (200..300).contains(&answer.status) => Probe::Open,
        Ok(answer) => Probe::Failed(format!("HTTP {}", answer.status)),
        Err(e) => Probe::Failed(e.to_string()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use rmcp::transport::auth::{OAuthTokenResponse, StoredCredentials};
    use serde_json::json;

    use rmcp::transport::auth::{AuthError, CredentialStore as _};

    use super::{
        AuthRecord, AuthStore, AuthorizationMetadata, AuthorizationRequest, McpOAuth, OAuthError,
        RecordCredentials, expiring, now_ms, record_of, refresh, scoped, secret_in_body,
        stored_metadata, stored_of,
    };

    fn credentials(expires_in: i64) -> StoredCredentials {
        let token: OAuthTokenResponse = serde_json::from_value(json!({
            "access_token": "a", "token_type": "bearer", "expires_in": expires_in,
        }))
        .unwrap();
        StoredCredentials::new("c".into(), Some(token), Vec::new(), Some(1_800_000_000))
    }

    #[test]
    fn a_lifetime_beyond_the_clocks_range_reads_as_never_expiring() {
        let record = record_of(&credentials(i64::MAX / 10), &AuthRecord::default()).unwrap();
        assert_eq!(record.expires, Some(i64::MAX));
        assert!(!expiring(&record, super::now_ms()));
    }

    #[test]
    fn an_expiry_far_in_the_past_is_expiring_whatever_the_clock() {
        let record = AuthRecord {
            expires: Some(i64::MIN),
            ..AuthRecord::default()
        };
        assert!(expiring(&record, super::now_ms()));
    }

    #[test]
    fn a_record_survives_rmcps_credentials_and_keeps_what_they_lack() {
        let record = AuthRecord {
            access: "a".into(),
            refresh: Some("r".into()),
            expires: Some(super::now_ms() + 3_600_000),
            token_url: Some("https://as/token".into()),
            client_id: Some("c".into()),
            client_secret: Some("s".into()),
            resource: Some("https://s/mcp".into()),
            authorization_url: Some("https://as/authorize".into()),
            scope: Some("read write".into()),
            redirect_uri: None,
            auth_method: Some("client_secret_post".into()),
        };
        let back = record_of(&stored_of(&record).unwrap(), &record).unwrap();
        // Whole seconds both ways.
        assert!((back.expires.unwrap() - record.expires.unwrap()).abs() < 2_000);
        assert_eq!(
            AuthRecord {
                expires: record.expires,
                ..back
            },
            record
        );
    }

    fn credentials_store(dir: &std::path::Path, base: AuthRecord) -> RecordCredentials {
        RecordCredentials {
            store: AuthStore::of(dir),
            url: "https://s/mcp".to_owned(),
            base,
        }
    }

    #[test]
    fn a_refused_authorization_or_refresh_needs_a_login_and_any_other_failure_keeps_its_words() {
        assert_eq!(
            OAuthError::from(AuthError::AuthorizationRequired),
            OAuthError::NeedsLogin
        );
        assert_eq!(
            OAuthError::from(AuthError::TokenRefreshRejected("revoked".to_owned())),
            OAuthError::NeedsLogin
        );
        let OAuthError::Failed(text) =
            OAuthError::from(AuthError::CredentialStoreError("disk full".to_owned()))
        else {
            panic!("a store failure needs no login");
        };
        assert!(text.contains("disk full"), "{text}");
        assert_eq!(
            OAuthError::from(vigie_core::Error::internal("state dir unreadable")),
            OAuthError::Failed("state dir unreadable".to_owned())
        );
        assert_eq!(
            OAuthError::NeedsLogin.to_string(),
            "needs a login: run `vigie mcp-auth login <server>`"
        );
    }

    #[tokio::test]
    async fn rmcps_credential_store_saves_over_its_base_loads_them_back_and_clears_once() {
        let dir = tempfile::tempdir().unwrap();
        let base = AuthRecord {
            token_url: Some("https://as/token".into()),
            client_secret: Some("s".into()),
            resource: Some("https://s/mcp".into()),
            redirect_uri: Some("http://127.0.0.1:1/cb".into()),
            ..AuthRecord::default()
        };
        let store = credentials_store(dir.path(), base);
        assert!(store.load().await.unwrap().is_none());
        store.save(credentials(3600)).await.unwrap();
        let held = AuthStore::of(dir.path())
            .get("https://s/mcp")
            .unwrap()
            .unwrap();
        assert_eq!(held.access, "a");
        assert_eq!(held.client_id.as_deref(), Some("c"));
        assert_eq!(held.token_url.as_deref(), Some("https://as/token"));
        assert_eq!(held.client_secret.as_deref(), Some("s"));
        assert_eq!(held.redirect_uri.as_deref(), Some("http://127.0.0.1:1/cb"));
        let loaded = store.load().await.unwrap().unwrap();
        assert_eq!(loaded.client_id, "c");
        store.clear().await.unwrap();
        assert!(store.load().await.unwrap().is_none());
        store.clear().await.unwrap();
    }

    #[tokio::test]
    async fn a_credential_store_over_a_broken_file_fails_with_the_files_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mcp-auth.json"), "[").unwrap();
        let store = credentials_store(dir.path(), AuthRecord::default());
        for failure in [
            store.load().await.err(),
            store.save(credentials(60)).await.err(),
            store.clear().await.err(),
        ] {
            let Some(AuthError::CredentialStoreError(text)) = failure else {
                panic!("a broken store was read");
            };
            assert!(text.contains("mcp-auth.json is not a record map"), "{text}");
        }
    }

    fn store_with(dir: &std::path::Path, record: AuthRecord) -> AuthStore {
        let store = AuthStore::of(dir);
        store
            .update(|records| records.insert("https://s/mcp".to_owned(), record))
            .unwrap();
        store
    }

    #[tokio::test]
    async fn refresh_serves_a_good_token_as_stored_unless_it_is_the_one_a_server_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_with(
            dir.path(),
            AuthRecord {
                access: "good".into(),
                expires: Some(now_ms() + 3_600_000),
                ..AuthRecord::default()
            },
        );
        assert_eq!(
            refresh(&store, "https://s/mcp", None).await.unwrap(),
            "good"
        );
        assert_eq!(
            refresh(&store, "https://s/mcp", Some("an older one"))
                .await
                .unwrap(),
            "good"
        );
        // The refused token cannot be renewed without a refresh token.
        assert_eq!(
            refresh(&store, "https://s/mcp", Some("good")).await,
            Err(OAuthError::NeedsLogin)
        );
        assert_eq!(
            refresh(&store, "https://other/mcp", None).await,
            Err(OAuthError::NeedsLogin)
        );
    }

    #[tokio::test]
    async fn an_expiring_token_whose_client_was_never_recorded_needs_a_login_before_any_request() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_with(
            dir.path(),
            AuthRecord {
                access: "old".into(),
                refresh: Some("r".into()),
                expires: Some(now_ms() + 59_000),
                client_id: Some(String::new()),
                ..AuthRecord::default()
            },
        );
        assert_eq!(
            refresh(&store, "https://s/mcp", None).await,
            Err(OAuthError::NeedsLogin)
        );
    }

    #[test]
    fn a_record_logged_in_with_the_secret_in_the_body_refreshes_the_same_way() {
        let record = AuthRecord {
            token_url: Some("https://slack.com/api/oauth.v2.user.access".into()),
            auth_method: Some("client_secret_post".into()),
            ..AuthRecord::default()
        };
        let metadata = stored_metadata(&record).unwrap();
        assert!(secret_in_body(&metadata));
        assert_eq!(
            metadata.token_endpoint,
            "https://slack.com/api/oauth.v2.user.access"
        );
        assert_eq!(metadata.authorization_endpoint, metadata.token_endpoint);
        let plain = stored_metadata(&AuthRecord {
            auth_method: None,
            ..record
        })
        .unwrap();
        assert!(!secret_in_body(&plain));
        assert!(stored_metadata(&AuthRecord::default()).is_none());
    }

    #[test]
    fn the_secret_goes_in_the_body_only_when_the_server_lists_post_without_basic() {
        let listing = |methods: serde_json::Value| {
            let mut metadata = AuthorizationMetadata::default();
            metadata
                .additional_fields
                .insert("token_endpoint_auth_methods_supported".into(), methods);
            secret_in_body(&metadata)
        };
        assert!(listing(json!(["client_secret_post"])));
        assert!(!listing(json!([
            "client_secret_post",
            "client_secret_basic"
        ])));
        assert!(!listing(json!(["none"])));
        assert!(!secret_in_body(&AuthorizationMetadata::default()));
    }

    #[test]
    fn a_login_asks_for_the_entrys_scopes_else_the_servers_own() {
        let entry = McpOAuth {
            client_id: Some("1234.5678".into()),
            client_secret: Some("shh".into()),
            scopes: vec!["search:read.public".into(), "chat:write".into()],
        };
        let asked = scoped(AuthorizationRequest::new("http://r"), Some(&entry));
        assert_eq!(asked.scopes, ["search:read.public", "chat:write"]);
        assert!(!asked.use_initial_scopes);
        let open = scoped(
            AuthorizationRequest::new("http://r"),
            Some(&McpOAuth::default()),
        );
        assert!(open.scopes.is_empty() && open.use_initial_scopes);
        assert!(scoped(AuthorizationRequest::new("http://r"), None).use_initial_scopes);
    }

    #[test]
    fn a_token_is_expiring_within_the_last_minute_of_its_life_and_not_before() {
        let at = |left: i64| AuthRecord {
            expires: Some(1_000_000 + left),
            ..AuthRecord::default()
        };
        assert!(expiring(&at(59_999), 1_000_000));
        assert!(!expiring(&at(60_000), 1_000_000));
        assert!(!expiring(&AuthRecord::default(), 1_000_000));
    }
}
