//! MCP logins (spec §2.3, §3.2): where each HTTP server of `config/mcp.json` stands (`GET /v1/mcp-auth/servers`), a
//! login started for one (`POST /v1/mcp-auth/login`: `vigied` builds the authorization URL, the browser or the CLI opens
//! it), the redirect it comes back to (`GET /v1/mcp-auth/callback`, open to any caller: the login's `state` is the
//! proof; `vigie mcp-auth login --redirected` posts the pasted address's query to it when the browser could not reach
//! `vigied`), and a logout (`POST /v1/mcp-auth/logout`). The tokens go to `state/mcp-auth.json`, which every MCP
//! session of `vigied` reads for its `Authorization`.

use std::sync::Arc;

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouterExt};
use utoipa_axum::routes;
use vigie_channels::exec::{Exec, RealExec};
use vigie_channels::mcp_auth::status::{ServerStatus, status_of, statuses};
use vigie_channels::mcp_auth::{Logins, Redirect, logout as forget};
use vigie_core::Error;
use vigie_core::errors::{json_response, problem};

use crate::{Problem, Shared};

/// The server a login or a logout names.
#[derive(Debug, Deserialize, ToSchema)]
pub struct LoginBody {
    /// The server's name in `config/mcp.json`
    pub server: String,
}

/// The authorization URL a login starts at.
#[derive(Debug, Serialize, ToSchema)]
pub struct LoginStarted {
    /// Where to send the browser
    pub url: String,
}

/// One HTTP server of `config/mcp.json` and where it stands.
#[derive(Debug, Serialize, ToSchema)]
pub struct McpServerStatus {
    pub server: String,
    /// `ok`, `login needed` or `unreachable`
    pub status: String,
    /// Why, when a person can act on it: a login that did not finish, a refused token, the server's failure
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl From<ServerStatus> for McpServerStatus {
    fn from(s: ServerStatus) -> McpServerStatus {
        McpServerStatus {
            server: s.server,
            status: s.status.to_owned(),
            detail: s.detail,
        }
    }
}

/// What an authorization server's redirect carries back.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct CallbackQuery {
    /// The login's state
    #[param(nullable = false)]
    state: Option<String>,
    /// The authorization code
    #[param(nullable = false)]
    code: Option<String>,
    /// The authorization server's issuer (RFC 9207)
    #[param(nullable = false)]
    iss: Option<String>,
    /// The authorization server's refusal
    #[param(nullable = false)]
    error: Option<String>,
    /// Its words
    #[param(nullable = false)]
    error_description: Option<String>,
}

impl From<CallbackQuery> for Redirect {
    fn from(q: CallbackQuery) -> Redirect {
        Redirect {
            state: q.state,
            code: q.code,
            iss: q.iss,
            error: q.error,
            error_description: q.error_description,
        }
    }
}

pub fn routes() -> OpenApiRouter<Shared> {
    let logins = Extension(Logins::default());
    OpenApiRouter::new()
        .routes(routes!(mcp_servers).layer(logins.clone()))
        .routes(routes!(mcp_login).layer(logins.clone()))
        .routes(routes!(mcp_callback).layer(logins.clone()))
        .routes(routes!(mcp_logout).layer(logins))
}

fn exec_of(deps: &Shared) -> Arc<dyn Exec> {
    Arc::new(RealExec::new(deps.env.clone()))
}

/// The body `{"server": …}`, or the 400 in the error body every route answers a failure with.
fn login_body(bytes: &Bytes) -> Result<LoginBody, Box<Response>> {
    serde_json::from_slice(bytes).map_err(|e| {
        Box::new(problem(
            StatusCode::BAD_REQUEST,
            &format!("the body is not {{\"server\": <name>}}: {e}"),
        ))
    })
}

/// Each HTTP server of `config/mcp.json`, in the file's order, and where it stands: `ok` (it answers with what it takes:
/// its own headers, or the bearer of its login), `login needed` (no login, one that cannot be renewed, or a token the
/// server refused) or `unreachable`.
#[utoipa::path(
    get,
    path = "/mcp-auth/servers",
    tag = "mcp-auth",
    responses(
        (status = 200, description = "Each HTTP server, in mcp.json's order", body = Vec<McpServerStatus>),
        (status = 401, description = "Missing or wrong bearer token", body = Problem),
    )
)]
async fn mcp_servers(State(deps): State<Shared>, Extension(logins): Extension<Logins>) -> Response {
    match statuses(&deps.env, &exec_of(&deps), &logins.notes()).await {
        Ok(found) => {
            let found: Vec<McpServerStatus> = found.into_iter().map(Into::into).collect();
            match serde_json::to_value(&found) {
                Ok(value) => json_response(StatusCode::OK, &value),
                Err(e) => problem(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
            }
        }
        Err(e) => axum::response::IntoResponse::into_response(e),
    }
}

/// Start an MCP OAuth login to a server of `config/mcp.json`: its authorization server discovered, a client registered
/// as `Vigie` when neither the entry's `oauth.clientId` nor a stored registration serves, and the authorization URL
/// (PKCE S256, `resource`) to open in a browser. Its redirect comes back to `/v1/mcp-auth/callback` within 10 minutes.
#[utoipa::path(
    post,
    path = "/mcp-auth/login",
    tag = "mcp-auth",
    request_body(content = LoginBody),
    responses(
        (status = 200, description = "The authorization URL to open", body = LoginStarted),
        (status = 400, description = "The body does not fit", body = Problem),
        (status = 401, description = "Missing or wrong bearer token", body = Problem),
        (status = 404, description = "mcp.json has no HTTP server of that name", body = Problem),
        (status = 503, description = "The server or its authorization server failed: discovery, registration", body = Problem),
    )
)]
async fn mcp_login(
    State(deps): State<Shared>,
    Extension(logins): Extension<Logins>,
    body: Bytes,
) -> Response {
    let body = match login_body(&body) {
        Ok(body) => body,
        Err(refusal) => return *refusal,
    };
    match logins.start(&deps.env, &body.server).await {
        Ok(url) => json_response(StatusCode::OK, &json!({ "url": url })),
        Err(e) => axum::response::IntoResponse::into_response(e),
    }
}

/// Where an MCP OAuth login's browser comes back: the waiting login its state names finished, its code exchanged and
/// the tokens stored in `state/mcp-auth.json`. Open to any caller: the state is the proof. `vigie mcp-auth login
/// --redirected` posts the address a browser could not load here to the same route.
#[utoipa::path(
    get,
    path = "/mcp-auth/callback",
    tag = "mcp-auth",
    params(CallbackQuery),
    responses(
        (status = 200, description = "A page saying the login is done", body = String, content_type = "text/html"),
        (status = 400, description = "A page saying why the login failed: no login waits for this state, a refusal, a failed exchange", body = String, content_type = "text/html"),
    ),
    security(())
)]
async fn mcp_callback(
    Extension(logins): Extension<Logins>,
    Query(redirect): Query<CallbackQuery>,
) -> Response {
    match logins.finish(redirect.into()).await {
        Ok(name) => page(
            StatusCode::OK,
            &format!("Logged in to {name}. Vigie uses it from now on. You can close this tab."),
        ),
        Err(why) => page(StatusCode::BAD_REQUEST, &format!("The login failed: {why}")),
    }
}

/// Forget a server's MCP OAuth login: its record removed from `mcp-auth.json`. Answers where the server stands now.
#[utoipa::path(
    post,
    path = "/mcp-auth/logout",
    tag = "mcp-auth",
    request_body(content = LoginBody),
    responses(
        (status = 200, description = "The server and where it stands now", body = Vec<McpServerStatus>),
        (status = 400, description = "The body does not fit", body = Problem),
        (status = 401, description = "Missing or wrong bearer token", body = Problem),
        (status = 404, description = "mcp.json has no HTTP server of that name", body = Problem),
    )
)]
async fn mcp_logout(
    State(deps): State<Shared>,
    Extension(logins): Extension<Logins>,
    body: Bytes,
) -> Response {
    let body = match login_body(&body) {
        Ok(body) => body,
        Err(refusal) => return *refusal,
    };
    let after = async {
        forget(&deps.env, &body.server)?;
        status_of(&deps.env, &exec_of(&deps), &logins.notes(), &body.server).await
    };
    let status: Result<ServerStatus, Error> = after.await;
    match status {
        Ok(status) => match serde_json::to_value([McpServerStatus::from(status)]) {
            Ok(value) => json_response(StatusCode::OK, &value),
            Err(e) => problem(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        },
        Err(e) => axum::response::IntoResponse::into_response(e),
    }
}

/// A one-sentence HTML page.
fn page(status: StatusCode, text: &str) -> Response {
    let escaped = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    let html = format!(
        "<!doctype html>\n<html lang=\"en\"><meta charset=\"utf-8\"><title>MCP login</title>\
         <body style=\"font-family: system-ui; margin: 3rem\"><p>{escaped}</p></body></html>\n"
    );
    let mut response = Response::new(Body::from(html));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response
}
