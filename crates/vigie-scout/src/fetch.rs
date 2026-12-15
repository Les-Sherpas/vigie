//! One source's next batch. An unreadable source answers `{source, skipped}` instead of failing
//! the scan; every other error is the source's own and escapes.
//!
//! The clients each source reads through are [`FetchDeps`]: the live ones ([`FetchDeps::live`]) open the MCP servers of
//! Slack, Gmail and the chats; a test hands in its fakes.

use std::sync::{Arc, Mutex};

use serde::Serialize;
use vigie_channels::channels::config::{FETCH_LIMIT, ScoutConfig};
use vigie_channels::channels::slack_mcp::SLACK_MAX_CALLS;
use vigie_channels::exec::Exec;
use vigie_channels::mcp::{HttpMcpOpener, McpOpener};
use vigie_core::{Clock, Env, Error};
use vigie_db::Db;
use vigie_store::stored::stored_int;

use super::batch::Batch;
use super::tracker::Source;
use super::{chats, gmail, lock, slack};
use crate::settings::{FETCH_LIMIT_SETTING, SLACK_MAX_CALLS_SETTING};

/// What the fetchers read through.
#[derive(Clone)]
pub struct FetchDeps {
    pub env: Env,
    /// The pause between Gmail pages and Slack calls.
    pub clock: Arc<dyn Clock>,
    /// The servers `slack`, the Gmail accounts' (`google-workspace`, `google-perso`), `whatsapp` and `imessage`.
    pub mcp: Arc<dyn McpOpener>,
}

impl std::fmt::Debug for FetchDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FetchDeps")
            .field("mcp", &self.mcp)
            .finish_non_exhaustive()
    }
}

impl FetchDeps {
    /// The live clients, each opened at its first use.
    pub fn live(env: &Env, exec: Arc<dyn Exec>, clock: Arc<dyn Clock>) -> FetchDeps {
        FetchDeps {
            env: env.clone(),
            clock,
            mcp: Arc::new(HttpMcpOpener {
                env: env.clone(),
                exec,
            }),
        }
    }
}

/// What one fetch is asked.
#[derive(Debug, Clone, Default)]
pub struct FetchOptions {
    pub now: f64,
    /// The oldest N unjudged; none: the workspace's `scout.fetch-limit`.
    pub limit: Option<i64>,
    /// The channel allowlists, when the caller already holds them (tests pass them rather than a file).
    pub allowlists: Option<ScoutConfig>,
}

/// One fetch's answer: the batch, or why the source cannot be read now.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Fetched {
    Batch(Batch),
    Skipped { skipped: String, source: Source },
}

/// One source's next batch; a `Skipped` failure is the source skipped, not failed.
pub async fn fetch_source(
    db: &Arc<Mutex<Db>>,
    source: Source,
    options: FetchOptions,
    deps: &FetchDeps,
) -> Result<Fetched, Error> {
    let limit = match options.limit {
        Some(limit) => limit,
        None => stored_int(&lock(db), FETCH_LIMIT_SETTING, FETCH_LIMIT)?,
    };
    let o = FetchOptions {
        limit: Some(limit),
        ..options
    };
    let got = match source {
        Source::GmailPerso => gmail::fetch_gmail(db, "perso", &o, deps).await,
        Source::GmailWork => gmail::fetch_gmail(db, "work", &o, deps).await,
        Source::Imessage => chats::fetch_imessage(db, &o, deps).await,
        Source::Whatsapp => chats::fetch_whatsapp(db, &o, deps).await,
        Source::Slack => {
            let max_calls = stored_int(&lock(db), SLACK_MAX_CALLS_SETTING, SLACK_MAX_CALLS)?;
            slack::fetch_slack(db, &o, max_calls, deps).await
        }
    };
    match got {
        Ok(batch) => Ok(Fetched::Batch(batch)),
        Err(Error::Skipped(skipped)) => Ok(Fetched::Skipped { skipped, source }),
        Err(e) => Err(e),
    }
}
