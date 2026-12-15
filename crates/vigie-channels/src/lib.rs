//! The channels: MCP client and OAuth logins, Slack, Gmail, `WhatsApp` and `iMessage` over MCP, channel config,
//! time parsing, secrets (spec §1.9, §2.2–§2.4).
//!
//! - [`secrets`]: the sealed secrets of the `secrets` table, `!cmd` values.
//! - [`mcp`]: the Streamable HTTP MCP client over `config/mcp.json`; [`mcp_auth`]: the OAuth logins of its servers.
//! - [`channels`]: `channels.json`, Slack and Gmail's prose tools, epoch renderings.
//! - [`allowlist`]: the chats the settings allowlists pick from.
//! - [`exec`]: the runner a `!cmd` header goes through.

pub mod allowlist;
pub mod channels;
pub mod exec;
pub mod mcp;
pub mod mcp_auth;
pub mod secrets;

use std::pin::Pin;

use vigie_core::Error;

/// An async call that fails with one of Vigie's errors.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, Error>> + Send + 'a>>;
