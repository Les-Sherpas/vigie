//! Every message the user can read since the cursor, through Slack's MCP search (the user's own index),
//! oldest first. Nothing is marked read. The tools are [`vigie_channels::channels::slack_mcp`]'s; a server that is not
//! in `mcp.json` or not logged in is the source skipped, as Gmail's is.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;
use vigie_core::Error;
use vigie_core::iso::iso;
use vigie_core::pyfloat::py_float_repr;
use vigie_db::Db;

use super::batch::{Batch, BatchInput, Mention, Message, batch, default_epoch};
use super::fetch::{FetchDeps, FetchOptions};
use super::tracker::{Source, cursors, find_scout, unseen};
use super::{lock, parse_float};
use vigie_channels::channels::budget::{is_slack_capped, slack_capped};
use vigie_channels::channels::config::clip;
use vigie_channels::channels::slack_mcp::{
    Found, PaceSpec, SEARCH_PAGE, SLACK_SERVER, SearchQuery, Slack, me, search, thread_replies,
    thread_root, user_name,
};
use vigie_channels::channels::time::cursor_of;

/// A mention in a message's text: `<@U123|name>` for a user, `<!subteam^S123|@handle>` for a usergroup. The search's
/// text carries the label Slack wrote; Slack names every usergroup `S…` and no user `S…`, so the prefix decides the kind.
static MENTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "a constant pattern the mention tests compile"
    )]
    Regex::new(r"<(?:@|!subteam\^)([A-Z0-9]+)(?:\|([^>]*))?>").expect("MENTION_RE compiles")
});

/// One thread read per thread per fetch answers the reply count of a message that is a reply (a parent's count is in its
/// own result); the bound keeps a batch from spending its whole Slack budget on a field that is only context for the
/// judge.
const SLACK_REPLY_MAX: usize = 20;

/// A message search found, unless it predates the cursor or a bot wrote it.
fn wanted(m: &Found, after: f64) -> bool {
    parse_float(&m.ts) >= after && !m.bot
}

fn message_of(m: &Found, me: &str) -> Message {
    let ts = parse_float(&m.ts);
    let id = m.id();
    // A parent's result says how many replies it has; a message that is no reply and says nothing has none; a reply
    // asks its thread (`annotate`).
    let replies = m
        .replies
        .or_else(|| (thread_root(m.permalink.as_deref(), &id) == m.ts).then_some(0));
    Message {
        id,
        scope: "all".to_owned(),
        epoch: ts,
        chat: m.channel.clone(),
        ts: iso(Some(ts)),
        from_me: m.user.as_deref() == Some(me),
        sender: m.sender.clone().or_else(|| m.user.clone()),
        kind: Some("text".to_owned()),
        text: clip(Some(&m.text)),
        permalink: m.permalink.clone(),
        mentions: None,
        mentions_me: None,
        replies,
    }
}

/// What the search pages gave: the messages, the newest epoch, and why the budget stopped it, if it did.
#[derive(Debug, Clone)]
pub struct Pages {
    pub messages: Vec<Message>,
    pub top: f64,
    pub capped: Option<String>,
    pub more_pages: bool,
}

/// One search's terms.
#[derive(Debug, Clone)]
pub struct PageQuery {
    pub after: f64,
    pub me: String,
    pub limit: Option<i64>,
}

/// Every page of one search from `query.after`, oldest first; a spent budget keeps what was already read.
pub async fn pages(slack: &Slack, query: &PageQuery) -> Result<Pages, Error> {
    let mut messages = Vec::new();
    let mut top = query.after;
    let mut cursor: Option<String> = None;
    loop {
        let page = match search(
            slack,
            &SearchQuery {
                after: query.after,
                newest_first: false,
                cursor: cursor.clone(),
            },
        )
        .await
        {
            Ok(page) => page,
            Err(e) if is_slack_capped(&e) => {
                if messages.is_empty() && top <= query.after {
                    return Err(slack_capped(e.message().to_owned()));
                }
                return Ok(Pages {
                    capped: Some(e.message().to_owned()),
                    messages,
                    more_pages: false,
                    top,
                });
            }
            Err(e) => return Err(e),
        };
        // A bot's message is read and dropped, and the cursor still moves past it: left behind it, a page of bots past
        // the cursor would be read again by every scan, and the probe would call it news on every firing.
        for m in &page.found {
            let ts = parse_float(&m.ts);
            if ts.is_nan() || ts < query.after {
                continue;
            }
            top = top.max(ts);
            if !m.bot {
                messages.push(message_of(m, &query.me));
            }
        }
        let full = query
            .limit
            .filter(|l| *l > 0)
            .and_then(|l| usize::try_from(l).ok())
            .is_some_and(|l| messages.len() > l);
        if page.next.is_none() || page.found.is_empty() || full {
            return Ok(Pages {
                capped: None,
                messages,
                more_pages: page.next.is_some(),
                top,
            });
        }
        cursor = page.next;
    }
}

/// Ids → names for one fetch: a profile read per user a mention does not name, a thread read per reply. Every lookup
/// degrades to "no name" (or no count) instead of raising: a spent budget or a refused call costs the label, never the
/// message.
struct SlackNames<'c> {
    users: HashMap<String, Option<String>>,
    threads: HashMap<String, Option<i64>>,
    calls: usize,
    spent: bool,
    slack: &'c Slack,
}

impl SlackNames<'_> {
    /// An error ends the lookups when it says Slack is out of reach this scan; any other costs the one label.
    fn keep<T>(&mut self, answer: Result<T, Error>) -> Option<T> {
        match answer {
            Ok(found) => Some(found),
            Err(e) => {
                if matches!(e, Error::Skipped(_) | Error::Unavailable(_)) {
                    self.spent = true;
                }
                None
            }
        }
    }

    async fn user(&mut self, id: &str) -> Option<String> {
        if let Some(known) = self.users.get(id) {
            return known.clone();
        }
        if self.spent {
            return None;
        }
        let answer = user_name(self.slack, id).await;
        let name = self.keep(answer).flatten();
        self.users.insert(id.to_owned(), name.clone());
        name
    }

    async fn replies(&mut self, channel: &str, root: &str) -> Option<i64> {
        if let Some(known) = self.threads.get(root) {
            return *known;
        }
        if self.spent || self.calls >= SLACK_REPLY_MAX {
            return None;
        }
        self.calls += 1;
        let answer = thread_replies(self.slack, channel, root).await;
        let count = self.keep(answer);
        self.threads.insert(root.to_owned(), count);
        count
    }
}

/// The text's distinct mentions, in text order. A user's name is the label the text carries, else a profile lookup; a
/// usergroup's `is_me` is never known (no tool lists its members), so it never says the user is in it.
async fn mentions_of(text: &str, names: &mut SlackNames<'_>, me: &str) -> Vec<Mention> {
    let mut out: Vec<Mention> = Vec::new();
    for found in MENTION_RE.captures_iter(text) {
        let (Some(whole), Some(id)) = (found.get(0), found.get(1)) else {
            continue;
        };
        let id = id.as_str();
        if out.iter().any(|m| m.id == id) {
            continue;
        }
        let label = found
            .get(2)
            .map(|l| l.as_str().trim_start_matches('@'))
            .filter(|l| !l.is_empty())
            .map(str::to_owned);
        if whole.as_str().starts_with("<!subteam^") || id.starts_with('S') {
            out.push(Mention {
                kind: "group",
                id: id.to_owned(),
                is_me: false,
                name: label,
            });
        } else {
            let name = match label {
                Some(label) => Some(label),
                None => names.user(id).await,
            };
            out.push(Mention {
                kind: "user",
                id: id.to_owned(),
                is_me: id == me,
                name,
            });
        }
    }
    out
}

/// `mentions`, `mentions_me` and, for a reply, `replies`: all resolved after the pages are read, so a spent lookup
/// budget costs a field, never a message.
async fn annotate(slack: &Slack, messages: Vec<Message>, me: &str) -> Vec<Message> {
    let mut names = SlackNames {
        users: HashMap::new(),
        threads: HashMap::new(),
        calls: 0,
        spent: false,
        slack,
    };
    let mut out = Vec::with_capacity(messages.len());
    for mut message in messages {
        let mentions = mentions_of(&message.text, &mut names, me).await;
        message.mentions_me = Some(mentions.iter().any(|m| m.is_me));
        message.mentions = Some(mentions);
        if message.replies.is_none() {
            let channel = message.id.split(':').next().unwrap_or("").to_owned();
            let root = thread_root(message.permalink.as_deref(), &message.id);
            if !channel.is_empty() {
                message.replies = names.replies(&channel, &root).await;
            }
        }
        out.push(message);
    }
    out
}

/// The paced session to the `slack` server of `mcp.json`: a server that is not configured, not logged in
/// (`vigie mcp-auth login slack`) or down is the source skipped, as Gmail's is.
async fn open(deps: &FetchDeps, scan: Option<String>, max_calls: i64) -> Result<Slack, Error> {
    let session = deps
        .mcp
        .open(SLACK_SERVER)
        .await
        .map_err(|e| Error::Skipped(format!("slack: {}", e.message())))?;
    Ok(Slack::paced(
        session,
        PaceSpec {
            file: PaceSpec::file_of(&deps.env)?,
            scan,
            max_calls,
            clock: Arc::clone(&deps.clock),
        },
    ))
}

/// Every message past the cursor. The search's `after` argument is exact to the second, so the cursor's own message is
/// read again (`>=`) and `unseen` absorbs it.
pub async fn fetch_slack(
    db: &Arc<Mutex<Db>>,
    o: &FetchOptions,
    max_calls: i64,
    deps: &FetchDeps,
) -> Result<Batch, Error> {
    let limit = o.limit;
    let (state, started) = {
        let db = lock(db);
        (
            cursors(&db, Source::Slack, o.now)?,
            find_scout(&db, "slack")?.and_then(|s| s.scan_start_ts),
        )
    };
    let after = default_epoch(&state, "all");
    let slack = open(deps, started.map(py_float_repr), max_calls).await?;
    let me = me(&slack).await?;
    let read = pages(
        &slack,
        &PageQuery {
            after,
            limit,
            me: me.clone(),
        },
    )
    .await?;
    let messages = annotate(&slack, read.messages, &me).await;
    let mut out = batch(
        &lock(db),
        BatchInput {
            source: Source::Slack,
            messages,
            cursors: BTreeMap::from([("all".to_owned(), cursor_of(read.top))]),
            first: state.first,
            limit,
        },
    )?;
    out.more = out.more || read.more_pages;
    out.capped = read.capped;
    Ok(out)
}

/// Whether Slack holds a message past the cursor that the scout has not judged: one search page, newest first. A fetch
/// pages forward from the cursor, so on a busy day a probe on a few calls spends them all on judged pages and never
/// reaches the end. A full page still newer than the cursor without one (bots, say) does not reach it either: that is
/// news too, for the scan to read.
pub async fn slack_news(
    db: &Arc<Mutex<Db>>,
    now: f64,
    scan: String,
    max_calls: i64,
    deps: &FetchDeps,
) -> Result<bool, Error> {
    let state = cursors(&lock(db), Source::Slack, now)?;
    let after = default_epoch(&state, "all");
    let slack = open(deps, Some(scan), max_calls).await?;
    let page = search(
        &slack,
        &SearchQuery {
            after,
            newest_first: true,
            cursor: None,
        },
    )
    .await?;
    let ids: Vec<String> = page
        .found
        .iter()
        .filter(|m| wanted(m, after))
        .map(Found::id)
        .collect();
    if !unseen(&lock(db), Source::Slack, &ids)?.is_empty() {
        return Ok(true);
    }
    Ok(page.found.len() >= SEARCH_PAGE && page.found.iter().all(|m| parse_float(&m.ts) > after))
}
