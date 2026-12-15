//! MCP OAuth, owned by `vigied`: the HTTP servers of `config/mcp.json` ([`http_servers`]), the logins and refreshes of
//! rmcp's `auth` over `state/mcp-auth.json` ([`AuthStore`], [`authorize_url`], [`exchange_code`], [`refresh`]), and the
//! probe that tells whether a server needs a login at all ([`probe`]). `/v1/mcp-auth/*` and `vigie mcp-auth` are its
//! two surfaces; [`crate::mcp::Bearer`] puts a login's token into the `Authorization` of an MCP session.

mod config;
mod login;
mod oauth;
pub mod refresher;
pub mod status;
mod store;

pub use config::{HttpServer, McpOAuth, http_servers};
pub use login::{LOGIN_TTL, Logins, Redirect, logout, redirect_uri};
pub use oauth::{
    CLIENT_NAME, LOGIN_HINT, Login, OAuthError, Probe, REFRESH_AHEAD_MS, authorize_url,
    exchange_code, now_ms, probe, refresh,
};
pub use store::{AUTH_FILE, AuthRecord, AuthStore, Records};
