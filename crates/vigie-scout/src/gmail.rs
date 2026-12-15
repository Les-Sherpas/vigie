//! New mail since the cursor (Promotions and Social skipped), oldest first, through the account's Google MCP server
//! (`channels::gmail_mcp`). Nothing is marked read; the scout only reads.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vigie_core::Error;
use vigie_core::citation::sent_ts;
use vigie_core::iso::iso;
use vigie_db::Db;

use super::batch::{Batch, BatchInput, Message, batch, default_epoch};
use super::fetch::{FetchDeps, FetchOptions};
use super::lock;
use super::tracker::{Source, cursors, unseen};
use vigie_channels::channels::config::clip;
use vigie_channels::channels::gmail_mcp::{self, Mail, gmail_server};
use vigie_channels::channels::time::cursor_of;
use vigie_channels::mcp::McpSession;

/// One search page.
pub const PAGE_SIZE: usize = 50;
/// The most ids one batch read asks for: the server reads Gmail 25 at a time.
pub const READ_SIZE: usize = 25;
/// A breath between search pages and between batch reads, so a long fetch cannot spend the account's minute in one
/// burst.
pub const PAGE_PAUSE: Duration = Duration::from_millis(1000);

/// Every id `query` matches, newest first, one page per call, a pause between pages.
async fn list_ids(
    session: &dyn McpSession,
    query: &str,
    deps: &FetchDeps,
) -> Result<Vec<String>, Error> {
    let mut ids = Vec::new();
    let mut page: Option<String> = None;
    loop {
        if page.is_some() {
            deps.clock.sleep(PAGE_PAUSE).await;
        }
        let got = gmail_mcp::search(session, query, PAGE_SIZE, page.as_deref()).await?;
        ids.extend(got.messages.into_iter().map(|m| m.id));
        match got.next {
            None => return Ok(ids),
            Some(next) => page = Some(next),
        }
    }
}

fn message_of(mail: Mail, sent: &HashSet<String>) -> Result<Message, Error> {
    let ts = mail
        .sent_at()
        .ok_or_else(|| Error::internal(format!("gmail: no time for message {}", mail.id)))?;
    Ok(Message {
        scope: "all".to_owned(),
        epoch: ts,
        chat: mail.header("subject").map(str::to_owned),
        ts: iso(Some(ts)),
        from_me: sent.contains(&mail.id),
        sender: mail.header("from").map(str::to_owned),
        kind: Some("mail".to_owned()),
        text: clip(mail.body.as_deref()),
        permalink: Some(format!("https://mail.google.com/mail/u/0/#all/{}", mail.id)),
        mentions: None,
        mentions_me: None,
        replies: None,
        id: mail.id,
    })
}

/// New mail since the cursor, oldest first; `limit` keeps the oldest N unjudged, the rest comes next fetch.
pub async fn fetch_gmail(
    db: &Arc<Mutex<Db>>,
    account: &'static str,
    o: &FetchOptions,
    deps: &FetchDeps,
) -> Result<Batch, Error> {
    let source = if account == "perso" {
        Source::GmailPerso
    } else {
        Source::GmailWork
    };
    let limit = o.limit;
    let state = cursors(&lock(db), source, o.now)?;
    let after = default_epoch(&state, "all");
    // A server not configured, not logged in or down is the source skipped, as a missing credential was.
    let session = deps
        .mcp
        .open(gmail_server(account))
        .await
        .map_err(|e| Error::Skipped(format!("{source}: {}", e.message())))?;
    let session = session.as_ref();
    let since = format!("after:{}", after.trunc());
    let listed = list_ids(
        session,
        &format!("{since} -category:promotions -category:social"),
        deps,
    )
    .await?;
    let todo = unseen(&lock(db), source, &listed)?;
    // Gmail lists newest first: read the oldest `limit` (+1 to know there is more), the rest comes next fetch.
    let mut wanted: Vec<String> = todo.into_iter().rev().collect();
    if let Some(l) = limit
        .filter(|l| *l > 0)
        .and_then(|l| usize::try_from(l).ok())
    {
        wanted.truncate(l + 1);
    }
    let mut messages = Vec::new();
    let mut top = after;
    if !wanted.is_empty() {
        // The content carries no labels: what the user sent is what `in:sent` lists over the window read.
        let until = wanted
            .last()
            .and_then(|id| sent_ts(source.name(), id))
            .map_or_else(String::new, |ts| format!(" before:{}", ts.trunc() + 1.0));
        let sent: HashSet<String> = list_ids(session, &format!("{since}{until} in:sent"), deps)
            .await?
            .into_iter()
            .collect();
        for (at, chunk) in wanted.chunks(READ_SIZE).enumerate() {
            if at > 0 {
                deps.clock.sleep(PAGE_PAUSE).await;
            }
            for mail in gmail_mcp::read(session, chunk).await? {
                let message = message_of(mail, &sent)?;
                top = top.max(message.epoch);
                messages.push(message);
            }
        }
    }
    batch(
        &lock(db),
        BatchInput {
            source,
            messages,
            cursors: BTreeMap::from([("all".to_owned(), cursor_of(top))]),
            first: state.first,
            limit,
        },
    )
}
