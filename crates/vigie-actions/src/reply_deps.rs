//! The live clients behind `vigie todo reply-draft` and `reply-decide` and the follow-ups: the MCP servers of
//! `config/mcp.json` (Slack's and Gmail's included), each opened once per run and only when a channel needs it. Tests
//! build their own deps instead.
//!
//! Each MCP server is opened once per run (TS's `once` keeps the promise): a Gmail account's or Slack's server serves the
//! draft's read and the send alike.

use std::collections::HashMap;
use std::sync::Arc;

use vigie_channels::channels::config::config;
use vigie_channels::exec::Exec;
use vigie_channels::mcp::{HttpMcpOpener, McpFuture, McpOpener, McpSession};
use vigie_core::{Env, Error};
use vigie_model::MimicClient;

use super::chat::ChatDeps;
use super::replies::{DecideDeps, DraftDeps};
use super::reply_fetch::FetchDeps;
use super::reply_send::SendDeps;

/// What `reply-draft` and `reply-decide` run on.
#[derive(Debug, Clone)]
pub struct LiveDeps {
    pub draft: DraftDeps,
    pub decide: DecideDeps,
}

/// An MCP opener that opens each server once: the session is kept for the rest of the run.
#[derive(Debug)]
struct OnceMcp {
    inner: HttpMcpOpener,
    held: tokio::sync::Mutex<HashMap<String, Arc<dyn McpSession>>>,
}

impl McpOpener for OnceMcp {
    fn open<'a>(&'a self, server: &'a str) -> McpFuture<'a, Arc<dyn McpSession>> {
        Box::pin(async move {
            let mut held = self.held.lock().await;
            if let Some(session) = held.get(server) {
                return Ok(Arc::clone(session));
            }
            let session = self.inner.open(server).await?;
            held.insert(server.to_owned(), Arc::clone(&session));
            Ok(session)
        })
    }
}

/// The MCP servers of `config/mcp.json`, each opened once for the rest of the run.
fn live_mcp(env: &Env, exec: Arc<dyn Exec>) -> Arc<dyn McpOpener> {
    Arc::new(OnceMcp {
        inner: HttpMcpOpener {
            env: env.clone(),
            exec,
        },
        held: tokio::sync::Mutex::default(),
    })
}

/// The live clients: MCP through the config's servers, the drafting model through Mimic.
/// Nothing is opened until a channel needs it.
pub fn live_deps(env: &Env, exec: Arc<dyn Exec>, mimic: MimicClient) -> Result<LiveDeps, Error> {
    let mcp = live_mcp(env, exec);
    let fetch = FetchDeps {
        mcp: Arc::clone(&mcp),
    };
    let chats = ChatDeps {
        allowlists: config(env)?,
        client: Arc::clone(&mcp),
    };
    Ok(LiveDeps {
        draft: DraftDeps {
            mimic,
            fetch: fetch.clone(),
            chats: chats.clone(),
        },
        decide: DecideDeps {
            fetch,
            send: SendDeps {
                mcp: Arc::clone(&mcp),
            },
            chats,
        },
    })
}
