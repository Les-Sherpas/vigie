//! What one fetch returns, already in `ack`'s shape, and the cursor arithmetic the sources
//! share.

use std::collections::BTreeMap;

use serde::Serialize;
use vigie_core::Error;
use vigie_db::Db;

use super::parse_float;
use super::tracker::{Cursors, SOURCE_SCOPE, Source, unseen};
use vigie_channels::channels::time::cursor_of;

/// One id a message's text holds: a user, or a usergroup the user may belong to (`is_me`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mention {
    pub kind: &'static str,
    pub id: String,
    pub is_me: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// One message a fetch read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Message {
    pub id: String,
    pub scope: String,
    pub epoch: f64,
    pub chat: Option<String>,
    pub ts: Option<String>,
    pub from_me: bool,
    pub sender: Option<String>,
    pub kind: Option<String>,
    pub text: String,
    pub permalink: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mentions: Option<Vec<Mention>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mentions_me: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replies: Option<i64>,
}

/// One fetch's batch: judge `messages`, then ack its `ids` and `cursors`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Batch {
    pub source: Source,
    pub first: bool,
    pub more: bool,
    pub cursors: BTreeMap<String, String>,
    pub ids: Vec<String>,
    pub messages: Vec<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capped: Option<String>,
}

/// What a fetcher read, before [`batch`] keeps the unjudged ones.
#[derive(Debug, Clone, PartialEq)]
pub struct BatchInput {
    pub source: Source,
    pub messages: Vec<Message>,
    pub cursors: BTreeMap<String, String>,
    pub first: bool,
    pub limit: Option<i64>,
}

/// Each chat's cursor when a page was cut short: the newest message returned for it.
fn page_cursors(messages: &[Message]) -> BTreeMap<String, String> {
    let mut top: BTreeMap<String, f64> = BTreeMap::new();
    for m in messages {
        let held = top.entry(m.scope.clone()).or_insert(0.0);
        *held = held.max(m.epoch);
    }
    top.into_iter()
        .map(|(scope, epoch)| (scope, cursor_of(epoch)))
        .collect()
}

/// The fetch result, already in `ack`'s shape. `limit` keeps the oldest `limit` unjudged messages; each chat's cursor
/// then stops at the newest message returned for it (the fetch is inclusive there, and `unseen` drops the repeat), so
/// the rest comes next time. `more` says so.
pub fn batch(db: &Db, input: BatchInput) -> Result<Batch, Error> {
    let ids: Vec<String> = input.messages.iter().map(|m| m.id.clone()).collect();
    let fresh: std::collections::HashSet<String> =
        unseen(db, input.source, &ids)?.into_iter().collect();
    let mut kept: Vec<Message> = input
        .messages
        .into_iter()
        .filter(|m| fresh.contains(&m.id))
        .collect();
    kept.sort_by(|a, b| a.epoch.total_cmp(&b.epoch));
    let limit = input.limit.filter(|l| *l > 0);
    let cut = limit.and_then(|l| usize::try_from(l).ok());
    let more = cut.is_some_and(|l| kept.len() > l);
    if more && let Some(l) = cut {
        kept.truncate(l);
    }
    Ok(Batch {
        cursors: if more {
            page_cursors(&kept)
        } else {
            input.cursors
        },
        first: input.first,
        ids: kept.iter().map(|m| m.id.clone()).collect(),
        messages: kept,
        more,
        source: input.source,
        capped: None,
    })
}

/// The cursor a scope had, else the source-wide one (a `todo reset` of a source never scanned writes only that), else
/// the `scout.backfill-days` default.
pub fn default_epoch(state: &Cursors, scope: &str) -> f64 {
    state
        .cursors
        .get(scope)
        .or_else(|| state.cursors.get(SOURCE_SCOPE))
        .map_or(state.default, |held| parse_float(held))
}
