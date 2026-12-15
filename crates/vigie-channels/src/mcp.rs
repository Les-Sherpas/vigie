//! One MCP HTTP server from `config/mcp.json`: the config reader ([`mcp_server`]) and a session client ([`Mcp`]:
//! `initialize`, then `tools/call`), which the scout's channels and the todo senders go through. A `!cmd` header is
//! resolved when the server is read, by [`crate::secrets::command_value`]. An OAuth server's `Authorization` is the
//! bearer of Vigie's own login ([`Bearer`], `state/mcp-auth.json`), refreshed when it expires within a minute and after
//! a 401.
//!
//! TS's `McpError` is [`McpFailure::Mcp`] (config, header command, HTTP status, JSON-RPC `error`, a tool's `isError`:
//! the call never reached a tool, or the tool refused); a request that got no reply is [`McpFailure::Unreachable`]
//! (TS's `fetch` `TypeError`). A reply that is not JSON, or not the JSON-RPC/tool-result shape, is `Mcp` too (TS let
//! its `SyntaxError`/`ZodError` through), with a text of its own. TS's stateless `post`/`mcpEndpoint` exports have no
//! caller outside this module and are folded into [`Mcp`].

use std::fmt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Map, Value, json};
use vigie_core::http::{HttpClient, JSON_CONTENT_TYPE, sse_json};
use vigie_core::json::slice_utf16;
use vigie_core::{ConfigDir, Env, StateDir};

use crate::exec::Exec;
use crate::mcp_auth::{AuthStore, OAuthError, refresh};
use crate::secrets::{COMMAND_TIMEOUT, command_value};

/// How long one JSON-RPC POST may take.
const POST_TIMEOUT: Duration = Duration::from_secs(60);

/// The most pages of `tools/list` one listing follows.
const TOOLS_PAGES: usize = 20;

/// How much of a tool's `isError` text a refusal quotes, in UTF-16 code units (`slice(0, 300)`).
const ERROR_TEXT: usize = 300;

/// `mcp.json` in the config dir (`$VIGIE_CONFIG_DIR/mcp.json`).
pub fn mcp_config_path(env: &Env) -> Result<PathBuf, McpFailure> {
    ConfigDir::resolve(env)
        .map(|dir| dir.mcp_json())
        .map_err(|e| McpFailure::Mcp(e.message().to_owned()))
}

/// Why an MCP call gave no tool answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpFailure {
    /// TS's `McpError`: config, header command, HTTP status, JSON-RPC `error`, a tool's `isError`.
    Mcp(String),
    /// No reply: the server could not be reached (connect, DNS, timeout).
    Unreachable(String),
}

impl McpFailure {
    pub fn message(&self) -> &str {
        match self {
            McpFailure::Mcp(text) | McpFailure::Unreachable(text) => text,
        }
    }
}

impl fmt::Display for McpFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for McpFailure {}

/// One server's url and headers, `!cmd` values resolved, in the config's order. `oauth`: the entry has an `oauth`
/// object, so its `Authorization` comes from Vigie's own login unless the entry sends one. Its `Debug` names the
/// headers, never their values.
#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub oauth: bool,
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("url", &self.url)
            .field("headers", &HeaderNames(&self.headers))
            .field("oauth", &self.oauth)
            .finish()
    }
}

/// Headers in a `Debug`: each name, its value redacted.
struct HeaderNames<'a>(&'a [(String, String)]);

impl fmt::Debug for HeaderNames<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.0.iter().map(|(name, _)| (name, "<redacted>")))
            .finish()
    }
}

/// Whether `headers` carries an `Authorization`, whatever its case.
pub fn has_authorization(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
}

fn is_empty(record: Option<&Map<String, Value>>) -> bool {
    record.is_none_or(Map::is_empty)
}

/// One server out of the config at `path`: `mcpServers` wins unless it is empty, then `servers`. A server without a
/// string `url` is no server; headers that are not an object of strings are refused naming the server. A `!cmd` header runs through `exec`.
pub fn mcp_server(name: &str, path: &Path, exec: &dyn Exec) -> Result<Endpoint, McpFailure> {
    let shown = path.display();
    let text =
        std::fs::read_to_string(path).map_err(|e| McpFailure::Mcp(format!("{shown}: {e}")))?;
    let cfg: Value =
        serde_json::from_str(&text).map_err(|e| McpFailure::Mcp(format!("{shown}: {e}")))?;
    let record = |key: &str| -> Result<Option<&Map<String, Value>>, McpFailure> {
        match cfg.get(key) {
            None => Ok(None),
            Some(Value::Object(map)) => Ok(Some(map)),
            Some(_) => Err(McpFailure::Mcp(format!(
                "{shown}: {key}: expected an object"
            ))),
        }
    };
    let main = record("mcpServers")?;
    let servers = if is_empty(main) {
        record("servers")?
    } else {
        main
    };
    let missing = || McpFailure::Mcp(format!("no '{name}' server with a url in {shown}"));
    let Some(Value::Object(server)) = servers.and_then(|s| s.get(name)) else {
        return Err(missing());
    };
    let Some(Value::String(url)) = server.get("url") else {
        return Err(missing());
    };
    let raw_headers: Vec<(&String, &str)> = match server.get("headers") {
        None => Vec::new(),
        Some(Value::Object(map)) => {
            let mut out = Vec::with_capacity(map.len());
            for (header, value) in map {
                let Value::String(value) = value else {
                    return Err(McpFailure::Mcp(format!(
                        "{shown}: {name}: header {header}: expected a string"
                    )));
                };
                out.push((header, value.as_str()));
            }
            out
        }
        Some(_) => {
            return Err(McpFailure::Mcp(format!(
                "{shown}: {name}: headers: expected an object"
            )));
        }
    };
    let mut headers = Vec::with_capacity(raw_headers.len());
    for (header, value) in raw_headers {
        // The reader refuses with `Skipped` (a failing command); an MCP header failing is a transport error.
        let resolved = command_value(exec, value, &format!("header {header}"), COMMAND_TIMEOUT)
            .map_err(|e| McpFailure::Mcp(e.message().to_owned()))?;
        headers.push((header.clone(), resolved));
    }
    Ok(Endpoint {
        url: url.clone(),
        headers,
        oauth: matches!(server.get("oauth"), Some(Value::Object(_))),
    })
}

/// An MCP call's answer.
pub type McpFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, McpFailure>> + Send + 'a>>;

/// An open MCP session: the tool's text contents, each parsed as JSON; a prose text (the Google servers' answers) is
/// that text, as a JSON string.
pub trait McpSession: Send + Sync + fmt::Debug {
    fn call<'a>(&'a self, tool: &'a str, args: &'a Map<String, Value>)
    -> McpFuture<'a, Vec<Value>>;

    /// The server's `tools/list`: each tool as the server describes it (`name`, `description`, `inputSchema`). A
    /// session that cannot list its tools says so.
    fn tools(&self) -> McpFuture<'_, Vec<Value>> {
        Box::pin(std::future::ready(Err(McpFailure::Mcp(
            "this MCP session cannot list its tools".to_owned(),
        ))))
    }
}

/// Opens a session to a server named in the config.
pub trait McpOpener: Send + Sync + fmt::Debug {
    fn open<'a>(&'a self, server: &'a str) -> McpFuture<'a, Arc<dyn McpSession>>;
}

/// The bearer of a server's OAuth login: the access token as `mcp-auth.json` holds it, renewed when it expires within
/// a minute and after a 401. It never shows in a `Debug`.
pub struct Bearer {
    store: AuthStore,
    url: String,
    access: Mutex<String>,
}

impl fmt::Debug for Bearer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bearer")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

fn login_failure(e: &OAuthError) -> McpFailure {
    McpFailure::Mcp(e.to_string())
}

impl Bearer {
    /// The login of the server at `url`, its token read (and renewed when about to expire).
    pub async fn open(store: AuthStore, url: &str) -> Result<Bearer, McpFailure> {
        let access = refresh(&store, url, None)
            .await
            .map_err(|e| login_failure(&e))?;
        Ok(Bearer {
            store,
            url: url.to_owned(),
            access: Mutex::new(access),
        })
    }

    fn header(&self) -> String {
        format!(
            "Bearer {}",
            self.access.lock().unwrap_or_else(PoisonError::into_inner)
        )
    }

    /// A token the server refused, renewed (or the one another process stored since).
    async fn renew(&self) -> Result<(), McpFailure> {
        let stale = self
            .access
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let fresh = refresh(&self.store, &self.url, Some(&stale))
            .await
            .map_err(|e| login_failure(&e))?;
        *self.access.lock().unwrap_or_else(PoisonError::into_inner) = fresh;
        Ok(())
    }
}

/// One MCP HTTP server with a session: initialized once, its session id kept, then `tools/call`. Its `Debug` names the
/// headers, never their values.
#[derive(Clone)]
pub struct Mcp {
    url: String,
    /// The protocol headers, then the config's (a config header of the same name replaces one), then the session id.
    headers: Vec<(String, String)>,
    http: HttpClient,
    bearer: Option<Arc<Bearer>>,
}

impl fmt::Debug for Mcp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mcp")
            .field("url", &self.url)
            .field("headers", &HeaderNames(&self.headers))
            .field("http", &self.http)
            .field("bearer", &self.bearer)
            .finish()
    }
}

/// One JSON-RPC POST's reply: its headers and its body, parsed from JSON or the last SSE `data:` line (`None` when
/// blank).
struct Posted {
    headers: Vec<(String, String)>,
    body: Option<Value>,
}

fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    match headers
        .iter_mut()
        .find(|(held, _)| held.eq_ignore_ascii_case(name))
    {
        Some(slot) => *slot = (name.to_owned(), value.to_owned()),
        None => headers.push((name.to_owned(), value.to_owned())),
    }
}

impl Mcp {
    /// Connect: `initialize`, keep the session id the server hands out, then `notifications/initialized`. With a
    /// `bearer`, every request carries it as its `Authorization`.
    pub async fn open(
        endpoint: Endpoint,
        http: HttpClient,
        bearer: Option<Arc<Bearer>>,
    ) -> Result<Mcp, McpFailure> {
        // The server's edge answers 403 to generic client User-Agents.
        let mut headers = vec![
            (
                "Accept".to_owned(),
                "application/json, text/event-stream".to_owned(),
            ),
            ("Content-Type".to_owned(), JSON_CONTENT_TYPE.to_owned()),
            ("User-Agent".to_owned(), "vigie/1".to_owned()),
        ];
        for (name, value) in &endpoint.headers {
            set_header(&mut headers, name, value);
        }
        let mut mcp = Mcp {
            url: endpoint.url,
            headers,
            http,
            bearer,
        };
        let reply = mcp
            .post(&json!({
                "id": 0,
                "jsonrpc": "2.0",
                "method": "initialize",
                "params": {
                    "capabilities": {},
                    "clientInfo": {"name": "vigie", "version": "1"},
                    "protocolVersion": "2025-06-18",
                },
            }))
            .await?;
        if let Some(error) = reply.body.as_ref().and_then(|body| body.get("error")) {
            return Err(McpFailure::Mcp(format!("initialize: {error}")));
        }
        let session = reply
            .headers
            .iter()
            .find(|(name, value)| name.eq_ignore_ascii_case("mcp-session-id") && !value.is_empty())
            .map(|(_, value)| value.clone());
        if let Some(session) = session {
            set_header(&mut mcp.headers, "mcp-session-id", &session);
        }
        mcp.post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await?;
        Ok(mcp)
    }

    /// One POST, repeated once with a renewed token when the server refuses the bearer with a 401.
    async fn post(&self, body: &Value) -> Result<Posted, McpFailure> {
        let mut renewed = false;
        loop {
            let authorization = self.bearer.as_ref().map(|bearer| bearer.header());
            let mut headers: Vec<(&str, &str)> = self
                .headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect();
            if let Some(authorization) = &authorization {
                headers.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
                headers.push(("Authorization", authorization));
            }
            let res = self
                .http
                .raw(
                    "POST",
                    &self.url,
                    &headers,
                    Some(body.to_string()),
                    Some(POST_TIMEOUT),
                )
                .await
                .map_err(|e| McpFailure::Unreachable(e.to_string()))?;
            if res.status == 401
                && !renewed
                && let Some(bearer) = &self.bearer
            {
                renewed = true;
                bearer.renew().await?;
                continue;
            }
            return Self::posted(res.status, res.headers, &res.body);
        }
    }

    fn posted(
        status: u16,
        headers: Vec<(String, String)>,
        body: &str,
    ) -> Result<Posted, McpFailure> {
        if !(200..300).contains(&status) {
            let reason = reqwest::StatusCode::from_u16(status)
                .ok()
                .and_then(|status| status.canonical_reason())
                .unwrap_or("");
            return Err(McpFailure::Mcp(format!("HTTP Error {status}: {reason}")));
        }
        let body = if body.trim().is_empty() {
            None
        } else {
            Some(sse_json(body).map_err(|e| McpFailure::Mcp(e.to_string()))?)
        };
        Ok(Posted { headers, body })
    }

    /// `tools/list`, every page: the tools as the server describes them.
    pub async fn tools(&self) -> Result<Vec<Value>, McpFailure> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..TOOLS_PAGES {
            let params = cursor
                .as_ref()
                .map_or_else(|| json!({}), |cursor| json!({"cursor": cursor}));
            let reply = self
                .post(&json!({"id": 1, "jsonrpc": "2.0", "method": "tools/list", "params": params}))
                .await?;
            let shape = |what: &str| McpFailure::Mcp(format!("tools/list: {what}"));
            let Some(Value::Object(parsed)) = reply.body else {
                return Err(shape("not a JSON-RPC reply"));
            };
            if let Some(error) = parsed.get("error") {
                return Err(McpFailure::Mcp(format!("tools/list: {error}")));
            }
            let Some(Value::Object(result)) = parsed.get("result") else {
                return Err(shape("not a JSON-RPC reply"));
            };
            let Some(Value::Array(page)) = result.get("tools") else {
                return Err(shape("result: tools: expected an array"));
            };
            tools.extend(page.iter().cloned());
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|next| !next.is_empty())
                .map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }

    /// The tool's text contents, each parsed as JSON; a prose text (one that does not open as an object or an array)
    /// that is not JSON is kept as a string, and a broken object or array fails the call.
    pub async fn call(
        &self,
        tool: &str,
        args: &Map<String, Value>,
    ) -> Result<Vec<Value>, McpFailure> {
        let reply = self
            .post(&json!({
                "id": 1,
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {"arguments": args, "name": tool},
            }))
            .await?;
        let shape = |what: &str| McpFailure::Mcp(format!("{tool}: {what}"));
        let Some(Value::Object(parsed)) = reply.body else {
            return Err(shape("not a JSON-RPC reply"));
        };
        if let Some(error) = parsed.get("error") {
            return Err(McpFailure::Mcp(format!("{tool}: {error}")));
        }
        let Some(Value::Object(result)) = parsed.get("result") else {
            return Err(shape("not a JSON-RPC reply"));
        };
        let Some(Value::Array(content)) = result.get("content") else {
            return Err(shape("result: content: expected an array"));
        };
        let mut texts = Vec::with_capacity(content.len());
        for item in content {
            let Some(Value::String(text)) = item.get("text") else {
                return Err(shape("result: content: expected a text"));
            };
            texts.push(text.as_str());
        }
        match result.get("isError") {
            None | Some(Value::Null | Value::Bool(false)) => {}
            Some(Value::Bool(true)) => {
                let first = texts.first().copied().unwrap_or("");
                return Err(McpFailure::Mcp(format!(
                    "{tool}: {}",
                    slice_utf16(first, ERROR_TEXT)
                )));
            }
            Some(_) => return Err(shape("result: isError: expected a boolean")),
        }
        texts
            .into_iter()
            .map(|text| match serde_json::from_str(text) {
                Ok(value) => Ok(value),
                Err(e) if text.trim_start().starts_with(['{', '[']) => {
                    Err(McpFailure::Mcp(e.to_string()))
                }
                Err(_) => Ok(Value::from(text)),
            })
            .collect()
    }
}

impl McpSession for Mcp {
    fn tools(&self) -> McpFuture<'_, Vec<Value>> {
        Box::pin(Mcp::tools(self))
    }

    fn call<'a>(
        &'a self,
        tool: &'a str,
        args: &'a Map<String, Value>,
    ) -> McpFuture<'a, Vec<Value>> {
        Box::pin(Mcp::call(self, tool, args))
    }
}

/// Opens a server named in `config/mcp.json`, reading the config (and running its `!cmd` headers) at each open, so no
/// credential lives in Vigie's config. A server with an `oauth` entry, or one the login store holds a record for, and
/// that sends no `Authorization` of its own, goes with the bearer of its login.
#[derive(Debug, Clone)]
pub struct HttpMcpOpener {
    pub env: Env,
    pub exec: Arc<dyn Exec>,
}

impl McpOpener for HttpMcpOpener {
    fn open<'a>(&'a self, server: &'a str) -> McpFuture<'a, Arc<dyn McpSession>> {
        Box::pin(async move {
            let path = mcp_config_path(&self.env)?;
            let exec = Arc::clone(&self.exec);
            let name = server.to_owned();
            // A `!cmd` header runs a command for up to `COMMAND_TIMEOUT`: off the async workers.
            let endpoint =
                tokio::task::spawn_blocking(move || mcp_server(&name, &path, exec.as_ref()))
                    .await
                    .map_err(|e| McpFailure::Mcp(e.to_string()))??;
            let http =
                HttpClient::new(&self.env).map_err(|e| McpFailure::Mcp(e.message().to_owned()))?;
            let bearer = self.bearer(server, &endpoint).await?;
            let session: Arc<dyn McpSession> = Arc::new(Mcp::open(endpoint, http, bearer).await?);
            Ok(session)
        })
    }
}

impl HttpMcpOpener {
    /// The login of `endpoint`, when it takes one: `server` named in the refusal of a login that is missing.
    async fn bearer(
        &self,
        server: &str,
        endpoint: &Endpoint,
    ) -> Result<Option<Arc<Bearer>>, McpFailure> {
        if has_authorization(&endpoint.headers) {
            return Ok(None);
        }
        let state =
            StateDir::resolve(&self.env).map_err(|e| McpFailure::Mcp(e.message().to_owned()))?;
        let store = AuthStore::of(state.path());
        let held = store
            .get(&endpoint.url)
            .map_err(|e| McpFailure::Mcp(e.message().to_owned()))?
            .is_some();
        if !endpoint.oauth && !held {
            return Ok(None);
        }
        Bearer::open(store, &endpoint.url)
            .await
            .map(|bearer| Some(Arc::new(bearer)))
            .map_err(|e| McpFailure::Mcp(format!("MCP server {server} {}", e.message())))
    }
}
