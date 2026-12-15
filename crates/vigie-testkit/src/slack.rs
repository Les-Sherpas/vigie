//! A Slack MCP server stand-in: [`FakeSlack`] is the session of the `slack` server and [`Opened`] its opener, answering
//! each tool from a closure, and [`Hit`], [`search_answer`] and [`thread_answer`] write the Markdown the real tools answer
//! (the shapes `vigie_channels::channels::slack_mcp` reads), so a suite goes through the real parser.

#![allow(
    clippy::unwrap_used,
    clippy::missing_panics_doc,
    reason = "a test double: a failure fails the test that built it"
)]

use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Map, Value, json};
use vigie_channels::channels::slack_mcp::{READ_PROFILE, SLACK_SERVER};
use vigie_channels::mcp::{McpFailure, McpFuture, McpOpener, McpSession};

/// What the fake answers one tool call: the answer object, or why the call failed.
pub type SlackReply = dyn Fn(&str, &Map<String, Value>) -> Result<Value, McpFailure> + Send + Sync;

/// The `slack` server's session: `reply` per call, `me` as the logged-in user (the profile read with no `user_id`), each
/// call's tool and arguments recorded. [`Opened`] is its opener.
pub struct FakeSlack {
    me: &'static str,
    reply: Box<SlackReply>,
    calls: Mutex<Vec<(String, Map<String, Value>)>>,
}

impl std::fmt::Debug for FakeSlack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeSlack")
            .field("me", &self.me)
            .finish_non_exhaustive()
    }
}

impl FakeSlack {
    pub fn new(
        me: &'static str,
        reply: impl Fn(&str, &Map<String, Value>) -> Result<Value, McpFailure> + Send + Sync + 'static,
    ) -> Arc<FakeSlack> {
        Arc::new(FakeSlack {
            me,
            reply: Box::new(reply),
            calls: Mutex::new(Vec::new()),
        })
    }

    /// Every call so far, in order: the tool and its arguments.
    pub fn calls(&self) -> Vec<(String, Map<String, Value>)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The arguments of every call of `tool`.
    pub fn args_of(&self, tool: &str) -> Vec<Map<String, Value>> {
        self.calls()
            .into_iter()
            .filter(|(t, _)| t == tool)
            .map(|(_, a)| a)
            .collect()
    }
}

impl McpSession for FakeSlack {
    fn call<'a>(
        &'a self,
        tool: &'a str,
        args: &'a Map<String, Value>,
    ) -> McpFuture<'a, Vec<Value>> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((tool.to_owned(), args.clone()));
        let answer = if tool == READ_PROFILE && !args.contains_key("user_id") {
            Ok(json!({"result": format!("User ID: {}\nUsername: me\n", self.me)}))
        } else {
            (self.reply)(tool, args)
        };
        Box::pin(std::future::ready(answer.map(|value| vec![value])))
    }
}

/// The opener of a [`FakeSlack`]: every open of `slack` is a session on that one fake; any other server is refused.
#[derive(Debug, Clone)]
pub struct Opened(pub Arc<FakeSlack>);

impl McpOpener for Opened {
    fn open<'a>(&'a self, server: &'a str) -> McpFuture<'a, Arc<dyn McpSession>> {
        let answer = if server == SLACK_SERVER {
            let session: Arc<dyn McpSession> = self.0.clone();
            Ok(session)
        } else {
            Err(McpFailure::Mcp(format!(
                "mcp.json has no server named {server:?}"
            )))
        };
        Box::pin(std::future::ready(answer))
    }
}

/// One message a search finds.
#[derive(Debug, Clone)]
pub struct Hit {
    pub channel_id: String,
    /// The channel's name without `#`.
    pub channel: String,
    pub ts: String,
    pub user: String,
    pub sender: String,
    pub bot: bool,
    pub permalink: Option<String>,
    pub text: String,
    pub replies: Option<i64>,
}

impl Hit {
    /// A message of `U1` ("Marie") in channel `<channel_id>` (named `general`).
    pub fn new(channel_id: &str, ts: &str, text: &str) -> Hit {
        Hit {
            channel_id: channel_id.to_owned(),
            channel: "general".to_owned(),
            ts: ts.to_owned(),
            user: "U1".to_owned(),
            sender: "Marie".to_owned(),
            bot: false,
            permalink: Some(format!("https://x.slack.com/archives/{channel_id}/p{ts}")),
            text: text.to_owned(),
            replies: None,
        }
    }

    #[must_use]
    pub fn named(mut self, channel: &str) -> Hit {
        channel.clone_into(&mut self.channel);
        self
    }

    #[must_use]
    pub fn from(mut self, user: &str, sender: &str) -> Hit {
        user.clone_into(&mut self.user);
        sender.clone_into(&mut self.sender);
        self
    }

    #[must_use]
    pub fn bot(mut self) -> Hit {
        self.bot = true;
        self
    }

    #[must_use]
    pub fn replies(mut self, count: i64) -> Hit {
        self.replies = Some(count);
        self
    }

    /// The permalink of a reply in the thread whose parent is `parent`.
    #[must_use]
    pub fn in_thread(mut self, parent: &str) -> Hit {
        self.permalink = Some(format!(
            "https://x.slack.com/archives/{}/p{}?thread_ts={parent}&cid={}",
            self.channel_id, self.ts, self.channel_id
        ));
        self
    }

    fn markdown(&self, number: usize, of: usize) -> String {
        let mut out = format!("### Result {number} of {of}\n");
        let _ = writeln!(out, "Channel: #{} (ID: {})", self.channel, self.channel_id);
        let _ = writeln!(
            out,
            "From: {} <{}@x.com> (ID: {}) {}",
            self.sender,
            self.sender.to_lowercase(),
            self.user,
            if self.bot { " [BOT]" } else { "" }
        );
        let _ = writeln!(out, "Time: 2026-12-04 14:06:08 CET");
        let _ = writeln!(out, "Message_ts: {}", self.ts);
        if let Some(count) = self.replies {
            let _ = writeln!(out, "Reply count: {count}");
        }
        if let Some(link) = &self.permalink {
            let _ = writeln!(out, "Permalink: [link]({link})");
        }
        out.push_str("Text: \n");
        for line in self.text.lines() {
            let _ = writeln!(out, "> {line}");
        }
        out.push_str("\n---\n\n");
        out
    }
}

/// A search's answer: these hits in this order, and the next page's cursor.
pub fn search_answer(hits: &[Hit], next: Option<&str>) -> Value {
    let mut results = format!(
        "# Search Results for: \n\n## Messages ({} results)\n",
        hits.len()
    );
    for (at, hit) in hits.iter().enumerate() {
        results.push_str(&hit.markdown(at + 1, hits.len()));
    }
    let pagination = next.map_or_else(
        || "No more results.\n".to_owned(),
        |cursor| format!("For the next page of results use cursor `{cursor}`\n"),
    );
    json!({"results": results, "pagination_info": pagination})
}

/// A thread's answer: the parent, then the replies, each `(ts, user, sender, text)`.
pub fn thread_answer(messages: &[(&str, &str, &str, &str)]) -> Value {
    let mut text = String::new();
    for (at, (ts, user, sender, body)) in messages.iter().enumerate() {
        if at == 0 {
            text.push_str("=== THREAD PARENT MESSAGE ===\n");
        } else if at == 1 {
            let _ = write!(
                text,
                "\n=== THREAD REPLIES ({} total) ===\n",
                messages.len() - 1
            );
        }
        if at > 0 {
            let _ = write!(text, "\n--- Reply {at} of {} ---\n", messages.len() - 1);
        }
        let _ = writeln!(
            text,
            "From: {sender} <{}@x.com> ({user})",
            sender.to_lowercase()
        );
        let _ = writeln!(text, "Message TS: {ts}");
        for line in body.lines() {
            let _ = writeln!(text, "> {line}");
        }
    }
    if messages.len() < 2 {
        text.push_str("\nNo thread messsages\n");
    }
    json!({"messages": text, "pagination_info": "There are no more messages in this thread.\n"})
}
