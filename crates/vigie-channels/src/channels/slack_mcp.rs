//! Slack through Slack's own MCP server (`slack` in `config/mcp.json`, `https://mcp.slack.com/mcp`), logged in with
//! Vigie's MCP OAuth (`vigie mcp-auth login slack`). The scout reads with [`search`], [`thread_replies`] and
//! [`user_name`]; a confirmed reply reads its thread with [`read_thread`] and sends with [`send`]; the settings'
//! allowlist lists [`channels`]. Every call goes through a [`Slack`]: the scout's is paced (one call every
//! [`SLACK_INTERVAL`] seconds, at most its budget per scan, counted in `state/slack-pace.json` across processes), a
//! reply's and the allowlist's are not.
//!
//! The tools answer one JSON object whose fields hold Markdown written for a model, so this module reads that text:
//! - a search's `results` is `### Result i of n` blocks of `Name: value` lines (`Channel: #name (ID: C…)` or
//!   `Channel: DM (ID: D…)` with `Participants:`, `From: name <email> (ID: U…)`, `[BOT]` at its end for an app's
//!   message, `Message_ts:`, `Reply count:` on a thread's parent, `Permalink: [link](url)`), then `Text:` and the
//!   message as `> ` lines; its `pagination_info` names the next page's cursor in backquotes;
//! - a thread's `messages` is the parent then each reply, each `From: name <email> (U…)`, `Message TS:` and `> ` lines,
//!   with `=== THREAD REPLIES (n total) ===` when it has replies;
//! - a profile's `result` is `Name: value` lines (`User ID:`, `Username:`);
//! - the channel list's `result` is `### #name` blocks with `- **ID:** …` and `- **Archived:** Yes|No` lines, and
//!   `Use cursor: "…"` when a page follows;
//! - a send answers `message_context.message_ts`.
//!
//! What the Web API gave and these tools do not: usergroups (a `<!subteam^S…|@handle>` mention keeps the handle its
//! text carries, but whether the user is in the group is unknown, so it never counts as theirs), and `Retry-After` (a
//! rate limited call skips Slack until the next scan instead of waiting).

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Number, Value, json};
use vigie_core::{Clock, Env, Error, StateDir};

use super::budget::slack_capped;
use super::time::utc_day;
use crate::mcp::{McpFailure, McpSession};
use crate::mcp_auth::LOGIN_HINT;
use crate::secrets::store::whole_seconds;
use vigie_core::state::open_lock_file;

/// The server's name in `config/mcp.json`.
pub const SLACK_SERVER: &str = "slack";
pub const SEARCH: &str = "slack_search_public_and_private";
pub const READ_THREAD: &str = "slack_read_thread";
pub const READ_PROFILE: &str = "slack_read_user_profile";
pub const LIST_CHANNELS: &str = "slack_list_user_channels";
pub const SEND: &str = "slack_send_message";

/// One scan's call budget when its fetch names none (the `scout.slack-max-calls` setting raises it).
pub const SLACK_MAX_CALLS: i64 = 60;

/// The matches one search page holds, the most the tool gives.
pub const SEARCH_PAGE: usize = 20;

/// Every paced call, across scout processes, waits this long after the previous one: 20 a minute, which the search
/// (its own limits) and the Tier 2 tools allow, and the Tier 3/4 reads more than allow.
const SLACK_INTERVAL: f64 = 3.0;

/// The most pages one thread read or one channel listing follows.
const MAX_PAGES: usize = 10;

/// The most channels the allowlist lists: past it, a channel is still added by typing its name.
const MAX_CHANNELS: usize = 1000;

fn shape(tool: &str, what: &str) -> Error {
    Error::internal(format!("{tool}: {what}"))
}

/// Why a call gave no answer, as the scout and the replies tell it apart: no reply at all is `Unavailable`, a login
/// that is missing or refused and a rate limit are `Skipped` (the scan comes back to Slack next time), anything else
/// the tool's own failure.
fn failure(tool: &str, e: &McpFailure) -> Error {
    match e {
        McpFailure::Unreachable(text) => Error::Unavailable(format!("{tool}: {text}")),
        McpFailure::Mcp(text) if text.contains(LOGIN_HINT) => {
            Error::Skipped(format!("slack: {text}"))
        }
        McpFailure::Mcp(text)
            if text.contains("HTTP Error 429") || text.contains("ratelimited") =>
        {
            Error::Skipped(format!(
                "slack: rate limited, the rest waits for the next scan ({text})"
            ))
        }
        // The HTTP client already names the tool in a refusal (`tool: text`).
        McpFailure::Mcp(text) if text.starts_with(&format!("{tool}: ")) => Error::internal(text),
        McpFailure::Mcp(text) => Error::internal(format!("{tool}: {text}")),
    }
}

/// `state/slack-pace.json`: this scan's name, its call count and when its last call was let through.
#[derive(Clone, Debug, PartialEq)]
struct Pace {
    scan: String,
    calls: i64,
    last: Option<f64>,
}

/// The file's state for `scan`: a fresh one when the file names another scan, is missing or is not the shape.
fn pace_of(file: &Path, scan: &str) -> Pace {
    let held = std::fs::read_to_string(file)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(|held| held.get("scan").and_then(Value::as_str) == Some(scan));
    Pace {
        scan: scan.to_owned(),
        calls: held
            .as_ref()
            .and_then(|h| h.get("calls"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
        last: held
            .as_ref()
            .and_then(|h| h.get("last"))
            .and_then(Value::as_f64),
    }
}

fn pace_text(pace: &Pace) -> String {
    let mut out = Map::new();
    out.insert("calls".to_owned(), Value::from(pace.calls));
    if let Some(last) = pace.last.and_then(Number::from_f64) {
        out.insert("last".to_owned(), Value::Number(last));
    }
    out.insert("scan".to_owned(), Value::from(pace.scan.as_str()));
    vigie_core::json::stringify(&Value::Object(out))
}

/// What a paced [`Slack`] counts against: the pace file, the scan's name, its budget and the clock it waits on.
#[derive(Clone, Debug)]
pub struct PaceSpec {
    pub file: PathBuf,
    /// This scan's name; `hour <epoch hours>` when absent.
    pub scan: Option<String>,
    /// This scan's call budget.
    pub max_calls: i64,
    pub clock: Arc<dyn Clock>,
}

impl PaceSpec {
    /// The state dir's `slack-pace.json`, shared by every scout process.
    pub fn file_of(env: &Env) -> Result<PathBuf, Error> {
        Ok(StateDir::resolve(env)?.path().join("slack-pace.json"))
    }
}

#[derive(Debug)]
struct Pacer {
    file: PathBuf,
    scan: String,
    max_calls: i64,
    clock: Arc<dyn Clock>,
}

impl Pacer {
    /// Reserve this call's slot under the pace file's flock (refusing past the budget), then wait its turn outside it.
    async fn spend(&self) -> Result<(), Error> {
        let (file, scan, max, clock) = (
            self.file.clone(),
            self.scan.clone(),
            self.max_calls,
            Arc::clone(&self.clock),
        );
        let wait = tokio::task::spawn_blocking(move || -> Result<f64, Error> {
            let mut lock = file.clone().into_os_string();
            lock.push(".lock");
            let held = open_lock_file(Path::new(&lock))?;
            held.lock()?;
            let mut pace = pace_of(&file, &scan);
            if pace.calls >= max {
                return Err(slack_capped(format!(
                    "slack: {max} calls this scan, the rest waits for the next scan"
                )));
            }
            let now = clock.now();
            let wait = (pace.last.unwrap_or(0.0) + SLACK_INTERVAL - now).max(0.0);
            pace.last = Some(now + wait);
            pace.calls += 1;
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&file, pace_text(&pace))?;
            drop(held);
            Ok(wait)
        })
        .await
        .map_err(Error::internal)??;
        if wait > 0.0 {
            self.clock.sleep(Duration::from_secs_f64(wait)).await;
        }
        Ok(())
    }
}

/// An open session to the Slack server, paced or not.
#[derive(Debug)]
pub struct Slack {
    session: Arc<dyn McpSession>,
    pacer: Option<Pacer>,
}

impl Slack {
    /// Every call made at once: a reply's read and send, the allowlist's listing.
    pub fn unpaced(session: Arc<dyn McpSession>) -> Slack {
        Slack {
            session,
            pacer: None,
        }
    }

    /// Every call paid for from the scan's budget and spaced [`SLACK_INTERVAL`] apart: the scout's.
    pub fn paced(session: Arc<dyn McpSession>, spec: PaceSpec) -> Slack {
        let scan = spec
            .scan
            .unwrap_or_else(|| format!("hour {}", whole_seconds(spec.clock.now() / 3600.0)));
        Slack {
            session,
            pacer: Some(Pacer {
                file: spec.file,
                scan,
                max_calls: spec.max_calls,
                clock: spec.clock,
            }),
        }
    }

    /// One tool call: its answer object. A prose answer is the tool's refusal.
    pub async fn call(
        &self,
        tool: &str,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, Error> {
        if let Some(pacer) = &self.pacer {
            pacer.spend().await?;
        }
        let contents = self
            .session
            .call(tool, args)
            .await
            .map_err(|e| failure(tool, &e))?;
        match contents.into_iter().next() {
            Some(Value::Object(answer)) => Ok(answer),
            Some(Value::String(prose)) => Err(failure(tool, &McpFailure::Mcp(prose))),
            Some(_) | None => Err(shape(tool, "the answer is not an object")),
        }
    }
}

fn text_of<'a>(tool: &str, answer: &'a Map<String, Value>, field: &str) -> Result<&'a str, Error> {
    match answer.get(field) {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(text)) => Ok(text),
        Some(_) => Err(shape(tool, &format!("{field} is not a string"))),
    }
}

#[expect(
    clippy::expect_used,
    reason = "constant patterns the parser tests compile"
)]
static ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\((?:ID: )?([A-Z0-9]+)\)").expect("ID compiles"));

#[expect(
    clippy::expect_used,
    reason = "constant patterns the parser tests compile"
)]
static BACKQUOTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"cursor:? `([^`]+)`").expect("BACKQUOTED compiles"));

#[expect(
    clippy::expect_used,
    reason = "constant patterns the parser tests compile"
)]
static QUOTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"Use cursor: "([^"]+)""#).expect("QUOTED compiles"));

#[expect(
    clippy::expect_used,
    reason = "constant patterns the parser tests compile"
)]
static LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[[^\]]*\]\(([^)\s]+)\)").expect("LINK compiles"));

#[expect(
    clippy::expect_used,
    reason = "constant patterns the parser tests compile"
)]
static REPLIES_TOTAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"=== THREAD REPLIES \((\d+) total\) ===").expect("REPLIES_TOTAL compiles")
});

/// The last `(ID: X)` or `(X)` of a line: the id it names.
fn last_id(line: &str) -> Option<String> {
    ID.captures_iter(line)
        .last()
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
}

/// What a line names before its `<email>` or `(id)`, trimmed; none when blank.
fn name_before_id(line: &str) -> Option<String> {
    let cut = line
        .find(" <")
        .or_else(|| line.find(" (ID:"))
        .or_else(|| line.find(" ("))
        .or_else(|| line.find('('))
        .unwrap_or(line.len());
    let name = line.get(..cut).unwrap_or(line).trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// A message's `> ` lines as its text, a last `Reactions: …` line (the server's, not the author's) left out.
fn quoted_text(lines: &[&str]) -> String {
    let mut text: Vec<&str> = lines
        .iter()
        .map(|line| {
            line.strip_prefix("> ")
                .or_else(|| line.strip_prefix('>'))
                .unwrap_or(line)
        })
        .collect();
    if text
        .last()
        .is_some_and(|last| last.starts_with("Reactions: "))
    {
        text.pop();
    }
    text.join("\n")
}

/// The next page's cursor in a `pagination_info`, if it names one.
fn next_cursor(text: &str) -> Option<String> {
    BACKQUOTED
        .captures(text)
        .or_else(|| QUOTED.captures(text))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
        .filter(|cursor| !cursor.is_empty())
}

/// One message a search found.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Found {
    /// The message's Slack ts, as written (`1796389568.132809`).
    pub ts: String,
    pub channel_id: String,
    /// The channel's name without `#`; a DM's or group DM's participants, comma-separated.
    pub channel: Option<String>,
    /// The author's user id.
    pub user: Option<String>,
    /// The author's name as the server shows it.
    pub sender: Option<String>,
    /// An app wrote it.
    pub bot: bool,
    pub permalink: Option<String>,
    pub text: String,
    /// `Reply count:`, given on a thread's parent.
    pub replies: Option<i64>,
}

impl Found {
    /// The message's id as the scout's tracker knows it: `<channel>:<ts>`.
    pub fn id(&self) -> String {
        format!("{}:{}", self.channel_id, self.ts)
    }
}

/// One search page, in the order asked, and the next page's cursor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchPage {
    pub found: Vec<Found>,
    pub next: Option<String>,
}

/// One search: every message at or after `after` (epoch seconds), oldest first unless `newest_first`.
#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    pub after: f64,
    pub newest_first: bool,
    pub cursor: Option<String>,
}

/// One page of every message the user can read from `after` on, bots included (the caller drops them past its
/// cursor), with no surrounding context. The tool takes a filter or keywords: `after:<day>` (day-granular, exclusive)
/// starts the day before, and its `after` argument holds the exact second.
pub async fn search(slack: &Slack, query: &SearchQuery) -> Result<SearchPage, Error> {
    let mut args = Map::new();
    args.insert(
        "filters".into(),
        json!(format!("after:{}", utc_day(query.after - 86_400.0))),
    );
    args.insert("keywords".into(), json!([]));
    args.insert("natural_language_query".into(), json!(""));
    args.insert(
        "after".into(),
        json!(whole_seconds(query.after).to_string()),
    );
    args.insert("sort".into(), json!("timestamp"));
    args.insert(
        "sort_dir".into(),
        json!(if query.newest_first { "desc" } else { "asc" }),
    );
    args.insert("content_types".into(), json!("messages"));
    args.insert("include_bots".into(), json!(true));
    args.insert("include_context".into(), json!(false));
    args.insert("response_format".into(), json!("detailed"));
    args.insert("limit".into(), json!(SEARCH_PAGE));
    if let Some(cursor) = &query.cursor {
        args.insert("cursor".into(), json!(cursor));
    }
    let answer = slack.call(SEARCH, &args).await?;
    parse_search(
        text_of(SEARCH, &answer, "results")?,
        text_of(SEARCH, &answer, "pagination_info")?,
    )
}

fn parse_search(results: &str, pagination: &str) -> Result<SearchPage, Error> {
    let mut found = Vec::new();
    let mut block: Vec<&str> = Vec::new();
    let mut open = false;
    for line in results.lines() {
        if line.starts_with("### Result ") {
            if open {
                found.push(parse_found(&block)?);
            }
            block.clear();
            open = true;
        } else if open {
            block.push(line);
        }
    }
    if open {
        found.push(parse_found(&block)?);
    }
    Ok(SearchPage {
        found,
        next: next_cursor(pagination),
    })
}

fn parse_found(lines: &[&str]) -> Result<Found, Error> {
    let mut found = Found::default();
    let mut label: Option<String> = None;
    let mut participants: Option<String> = None;
    let mut text: Vec<&str> = Vec::new();
    let mut in_text = false;
    for line in lines {
        if in_text {
            if line.starts_with('>') {
                text.push(line);
                continue;
            }
            in_text = false;
        }
        if let Some(value) = line.strip_prefix("Channel: ") {
            found.channel_id = last_id(value).unwrap_or_default();
            label = name_before_id(value);
        } else if let Some(value) = line.strip_prefix("Participants: ") {
            let names: Vec<String> = value.split(", ").filter_map(name_before_id).collect();
            participants = (!names.is_empty()).then(|| names.join(", "));
        } else if let Some(value) = line.strip_prefix("From: ") {
            found.bot = value.trim_end().ends_with("[BOT]");
            found.user = last_id(value);
            found.sender = name_before_id(value);
        } else if let Some(value) = line.strip_prefix("Message_ts: ") {
            value.trim().clone_into(&mut found.ts);
        } else if let Some(value) = line.strip_prefix("Reply count: ") {
            found.replies = value.trim().parse().ok();
        } else if let Some(value) = line.strip_prefix("Permalink: ") {
            found.permalink = LINK
                .captures(value)
                .and_then(|c| c.get(1))
                .map_or_else(|| value.trim().to_owned(), |m| m.as_str().to_owned())
                .into();
        } else if let Some(value) = line.strip_prefix("Text:") {
            in_text = true;
            if !value.trim().is_empty() {
                text.push(value.trim());
            }
        } else if line.starts_with("Context before:")
            || line.starts_with("Context after:")
            || line.trim() == "---"
        {
            break;
        }
    }
    if found.ts.is_empty() || found.channel_id.is_empty() {
        return Err(shape(SEARCH, "a result names no Message_ts or channel ID"));
    }
    found.channel = match label.as_deref() {
        Some("DM" | "Group DM") => participants.or(label),
        Some(name) => Some(name.strip_prefix('#').unwrap_or(name).to_owned()),
        None => None,
    };
    found.text = quoted_text(&text);
    Ok(found)
}

/// One message of a thread.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ThreadMessage {
    pub ts: String,
    pub user: Option<String>,
    pub sender: Option<String>,
    pub text: String,
}

fn thread_args(channel: &str, ts: &str, limit: usize, cursor: Option<&str>) -> Map<String, Value> {
    let mut args = Map::new();
    args.insert("channel_id".into(), json!(channel));
    args.insert("message_ts".into(), json!(ts));
    args.insert("limit".into(), json!(limit));
    args.insert("response_format".into(), json!("detailed"));
    if let Some(cursor) = cursor {
        args.insert("cursor".into(), json!(cursor));
    }
    args
}

/// The thread whose parent is `ts` in `channel`: the parent first, then every reply, oldest first. A message with no
/// thread is its own parent, alone.
pub async fn read_thread(
    slack: &Slack,
    channel: &str,
    ts: &str,
) -> Result<Vec<ThreadMessage>, Error> {
    let mut messages: Vec<ThreadMessage> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let answer = slack
            .call(
                READ_THREAD,
                &thread_args(channel, ts, 100, cursor.as_deref()),
            )
            .await?;
        for message in parse_thread(text_of(READ_THREAD, &answer, "messages")?)? {
            if !messages.iter().any(|m| m.ts == message.ts) {
                messages.push(message);
            }
        }
        cursor = next_cursor(text_of(READ_THREAD, &answer, "pagination_info")?);
        if cursor.is_none() {
            break;
        }
    }
    Ok(messages)
}

/// How many replies the thread whose parent is `ts` holds: one read of its first message.
pub async fn thread_replies(slack: &Slack, channel: &str, ts: &str) -> Result<i64, Error> {
    let answer = slack
        .call(READ_THREAD, &thread_args(channel, ts, 1, None))
        .await?;
    let text = text_of(READ_THREAD, &answer, "messages")?;
    Ok(REPLIES_TOTAL
        .captures(text)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0))
}

fn parse_thread(text: &str) -> Result<Vec<ThreadMessage>, Error> {
    fn close(
        open: Option<(ThreadMessage, Vec<&str>)>,
        out: &mut Vec<ThreadMessage>,
    ) -> Result<(), Error> {
        if let Some((mut message, quoted)) = open {
            if message.ts.is_empty() {
                return Err(shape(READ_THREAD, "a message names no Message TS"));
            }
            message.text = quoted_text(&quoted);
            out.push(message);
        }
        Ok(())
    }
    let mut out = Vec::new();
    let mut open: Option<(ThreadMessage, Vec<&str>)> = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("From: ") {
            close(open.take(), &mut out)?;
            open = Some((
                ThreadMessage {
                    user: last_id(value),
                    sender: name_before_id(value),
                    ..ThreadMessage::default()
                },
                Vec::new(),
            ));
        } else if let Some((message, quoted)) = open.as_mut() {
            if let Some(value) = line.strip_prefix("Message TS: ") {
                value.trim().clone_into(&mut message.ts);
            } else if line.starts_with('>') {
                quoted.push(line);
            }
        }
    }
    close(open, &mut out)?;
    Ok(out)
}

/// One `Name: value` line of a profile.
fn profile_field<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

async fn profile(slack: &Slack, user: Option<&str>) -> Result<String, Error> {
    let mut args = Map::new();
    if let Some(user) = user {
        args.insert("user_id".into(), json!(user));
    }
    let answer = slack.call(READ_PROFILE, &args).await?;
    Ok(text_of(READ_PROFILE, &answer, "result")?.to_owned())
}

/// The logged-in user's id: the profile the tool reads when asked for none.
pub async fn me(slack: &Slack) -> Result<String, Error> {
    let text = profile(slack, None).await?;
    profile_field(&text, "User ID")
        .map(str::to_owned)
        .ok_or_else(|| shape(READ_PROFILE, "the profile names no User ID"))
}

/// A user's handle (`Username:`), else the name they show.
pub async fn user_name(slack: &Slack, user: &str) -> Result<Option<String>, Error> {
    let text = profile(slack, Some(user)).await?;
    Ok(["Username", "Display Name", "Real Name"]
        .iter()
        .find_map(|name| profile_field(&text, name))
        .map(str::to_owned))
}

/// A channel the user is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Channel {
    pub id: String,
    /// `#name`.
    pub name: String,
}

/// The public and private channels the user is in, archived ones left out, page after page up to 1000.
pub async fn channels(slack: &Slack) -> Result<Vec<Channel>, Error> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut args = Map::new();
        args.insert("types".into(), json!("public_channel,private_channel"));
        args.insert("limit".into(), json!(200));
        if let Some(cursor) = &cursor {
            args.insert("cursor".into(), json!(cursor));
        }
        let answer = slack.call(LIST_CHANNELS, &args).await?;
        let text = text_of(LIST_CHANNELS, &answer, "result")?;
        out.extend(parse_channels(text)?);
        cursor = next_cursor(text);
        if cursor.is_none() || out.len() >= MAX_CHANNELS {
            break;
        }
    }
    out.truncate(MAX_CHANNELS);
    Ok(out)
}

fn parse_channels(text: &str) -> Result<Vec<Channel>, Error> {
    let mut out = Vec::new();
    let mut open: Option<(String, Option<String>, bool)> = None;
    let mut close = |open: Option<(String, Option<String>, bool)>| -> Result<(), Error> {
        if let Some((name, id, archived)) = open {
            let id = id.ok_or_else(|| shape(LIST_CHANNELS, &format!("{name} names no ID")))?;
            if !archived {
                out.push(Channel { id, name });
            }
        }
        Ok(())
    };
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("### ") {
            close(open.take())?;
            open = Some((name.trim().to_owned(), None, false));
        } else if let Some((_, id, archived)) = open.as_mut() {
            if let Some(value) = line.strip_prefix("- **ID:** ") {
                *id = Some(value.trim().to_owned());
            } else if let Some(value) = line.strip_prefix("- **Archived:** ") {
                *archived = value.trim() == "Yes";
            }
        }
    }
    close(open)?;
    Ok(out)
}

/// Post `text` in `channel`, in the thread whose parent is `thread`: the posted message's ts.
pub async fn send(slack: &Slack, channel: &str, thread: &str, text: &str) -> Result<String, Error> {
    let mut args = Map::new();
    args.insert("channel_id".into(), json!(channel));
    args.insert("message".into(), json!(text));
    args.insert("thread_ts".into(), json!(thread));
    let answer = slack.call(SEND, &args).await?;
    answer
        .get("message_context")
        .and_then(|c| c.get("message_ts"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| shape(SEND, "the answer names no message_context.message_ts"))
}

/// A reply's permalink carries its thread's parent ts as `?thread_ts=…`.
#[expect(
    clippy::expect_used,
    reason = "a constant pattern the thread_root tests compile"
)]
static THREAD_TS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[?&]thread_ts=([0-9.]+)").expect("THREAD_TS compiles"));

/// The ts of the thread a message is in: its parent for a reply, the message itself otherwise. `id` is
/// `<channel>:<ts>`, as the scout records it.
pub fn thread_root(permalink: Option<&str>, id: &str) -> String {
    if let Some(found) = THREAD_TS
        .captures(permalink.unwrap_or(""))
        .and_then(|c| c.get(1))
    {
        return found.as_str().to_owned();
    }
    id.split_once(':').map_or(id, |(_, ts)| ts).to_owned()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::mcp::McpFuture;

    /// One scripted answer: the tool it answers, and its contents or failure.
    type ScriptedAnswer = (String, Result<Vec<Value>, McpFailure>);

    /// A session answering each tool from a list, in order, and recording every call.
    #[derive(Debug, Default)]
    struct Scripted {
        answers: Mutex<Vec<ScriptedAnswer>>,
        calls: Mutex<Vec<(String, Map<String, Value>)>>,
    }

    impl Scripted {
        fn then(self, tool: &str, answer: Result<Vec<Value>, McpFailure>) -> Self {
            self.answers.lock().unwrap().push((tool.to_owned(), answer));
            self
        }

        fn args(&self, tool: &str) -> Vec<Map<String, Value>> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(t, _)| t == tool)
                .map(|(_, a)| a.clone())
                .collect()
        }
    }

    impl McpSession for Scripted {
        fn call<'a>(
            &'a self,
            tool: &'a str,
            args: &'a Map<String, Value>,
        ) -> McpFuture<'a, Vec<Value>> {
            self.calls
                .lock()
                .unwrap()
                .push((tool.to_owned(), args.clone()));
            let mut answers = self.answers.lock().unwrap();
            let at = answers.iter().position(|(t, _)| t == tool);
            let answer = at.map_or_else(|| Ok(Vec::new()), |at| answers.remove(at).1);
            Box::pin(std::future::ready(answer))
        }
    }

    /// A clock frozen at one instant whose sleeps return at once, each recorded.
    #[derive(Debug, Default)]
    struct Instant {
        slept: Mutex<Vec<Duration>>,
    }

    impl Clock for Instant {
        fn now(&self) -> f64 {
            1_000.0
        }

        fn monotonic(&self) -> Duration {
            Duration::ZERO
        }

        fn sleep(
            &self,
            d: Duration,
        ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
            self.slept.lock().unwrap().push(d);
            Box::pin(std::future::ready(()))
        }
    }

    fn unpaced(session: Scripted) -> (Arc<Scripted>, Slack) {
        let session = Arc::new(session);
        let held: Arc<dyn McpSession> = session.clone();
        (session, Slack::unpaced(held))
    }

    const RESULTS: &str = "# Search Results for: \n\n## Messages (3 results)\n### Result 1 of 3\nChannel: DM (ID: D0DM00001)\nParticipants: guillaume (ID: U0PEER0001), Alex Martin (ID: U0USER0001)\nFrom: guillaume <guillaume@x.com> (ID: U0PEER0001)  [BOT]\nTime: 2026-12-04 14:06:08 CET\nMessage_ts: 1796389568.132809\nPermalink: [link](https://x.slack.com/archives/D0DM00001/p1796389568132809)\nText: \n> Hey <@U0USER0001|Alex>, here is how\n>\n> ### Result 9 of 9\n> ---\n> Reactions: in the body\n> end\nContext after: \n- From: Alex Martin <alex@x.com> (ID: U0USER0001) \n  Message_ts: 1796389603.824719\n  > not this one\n\n---\n\n### Result 2 of 3\nChannel: #veille-team (ID: C0CHAN0001)\nFrom: anna <anna@x.com> (ID: U0PEER0002) \nTime: 2026-12-07 08:06:56 CET\nMessage_ts: 1796627216.264519\nReply count: 4\nPermalink: [link](https://x.slack.com/archives/C0CHAN0001/p1796627216264519?thread_ts=1796627216.264519&cid=C0CHAN0001)\nText: \n> Veille\n> Reactions: eyes (1)\n\n---\n\n### Result 3 of 3\nChannel: #ops (ID: C0CHAN0003)\nFrom:  (ID: U00)  [BOT]\nMessage_ts: 1795996147.033999\nPermalink: [link](https://x.slack.com/archives/C0CHAN0003/p1795996147033999)\nText: \n> :rotating_light: alert\n";

    #[tokio::test]
    async fn a_search_page_reads_each_result_its_channel_author_thread_and_quoted_text() {
        let (session, slack) = unpaced(Scripted::default().then(
            SEARCH,
            Ok(vec![json!({"results": RESULTS, "pagination_info": "For the next page of results use cursor `Q1VS`\n"})]),
        ));
        let page = search(
            &slack,
            &SearchQuery {
                after: 1_796_389_000.5,
                newest_first: false,
                cursor: Some("c0".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(page.next.as_deref(), Some("Q1VS"));
        assert_eq!(page.found.len(), 3);
        assert_eq!(
            page.found[0],
            Found {
                ts: "1796389568.132809".into(),
                channel_id: "D0DM00001".into(),
                channel: Some("guillaume, Alex Martin".into()),
                user: Some("U0PEER0001".into()),
                sender: Some("guillaume".into()),
                bot: true,
                permalink: Some("https://x.slack.com/archives/D0DM00001/p1796389568132809".into()),
                text: "Hey <@U0USER0001|Alex>, here is how\n\n### Result 9 of 9\n---\nReactions: in the body\nend".into(),
                replies: None,
            }
        );
        assert_eq!(page.found[0].id(), "D0DM00001:1796389568.132809");
        assert_eq!(page.found[1].channel.as_deref(), Some("veille-team"));
        assert_eq!(page.found[1].replies, Some(4));
        assert_eq!(page.found[1].text, "Veille");
        assert!(!page.found[1].bot);
        assert_eq!(page.found[2].sender, None);
        let args = &session.args(SEARCH)[0];
        assert_eq!(args["filters"], json!("after:2026-12-03"));
        assert_eq!(args["after"], json!("1796389000"));
        assert_eq!(args["sort_dir"], json!("asc"));
        assert_eq!(args["cursor"], json!("c0"));
        assert_eq!(args["include_bots"], json!(true));
        assert_eq!(args["limit"], json!(SEARCH_PAGE));
    }

    #[test]
    fn a_last_page_has_no_cursor_and_an_empty_search_finds_nothing() {
        assert_eq!(
            parse_search("# Search Results for: \n\nNo results found.", "").unwrap(),
            SearchPage::default()
        );
    }

    #[test]
    fn a_result_without_its_ts_is_refused_naming_the_tool() {
        let err =
            parse_search("### Result 1 of 1\nChannel: #a (ID: C1)\nText: \n> x\n", "").unwrap_err();
        assert_eq!(
            err.message(),
            format!("{SEARCH}: a result names no Message_ts or channel ID")
        );
    }

    const THREAD: &str = "=== THREAD PARENT MESSAGE ===\nFrom: Alex Martin <alex@x.com> (U0USER0001)\nTime: 2026-12-03 16:34:34 CET\nMessage TS: 1796312074.122439\n> <@U0BOT00001|Foreman> répond\n> Reactions: white_check_mark (1)\n\n=== THREAD REPLIES (2 total) ===\n\n--- Reply 1 of 2 ---\nFrom: Foreman <botuser-T1-B0@slack-bots.com> (U0BOT00001)\nTime: 2026-12-03 16:40:41 CET\nMessage TS: 1796312441.890639\n> Hello\n> world\n\n--- Reply 2 of 2 ---\nFrom: Alex Martin <alex@x.com> (U0USER0001)\nMessage TS: 1796312500.000100\n> ok\n";

    #[tokio::test]
    async fn a_thread_reads_its_parent_then_its_replies_across_pages() {
        let (session, slack) = unpaced(
            Scripted::default()
                .then(READ_THREAD, Ok(vec![json!({"messages": THREAD, "pagination_info": "To view the next page, use cursor: `bmV4`"})]))
                .then(READ_THREAD, Ok(vec![json!({"messages": "--- Reply 3 of 3 ---\nFrom: Ann <a@x.com> (U1)\nMessage TS: 1796312600.000100\n> late\n", "pagination_info": "There are no more messages in this thread."})])),
        );
        let thread = read_thread(&slack, "C0CHAN0002", "1796312074.122439")
            .await
            .unwrap();
        assert_eq!(
            thread
                .iter()
                .map(|m| (
                    m.ts.as_str(),
                    m.sender.as_deref(),
                    m.user.as_deref(),
                    m.text.as_str()
                ))
                .collect::<Vec<_>>(),
            [
                (
                    "1796312074.122439",
                    Some("Alex Martin"),
                    Some("U0USER0001"),
                    "<@U0BOT00001|Foreman> répond"
                ),
                (
                    "1796312441.890639",
                    Some("Foreman"),
                    Some("U0BOT00001"),
                    "Hello\nworld"
                ),
                (
                    "1796312500.000100",
                    Some("Alex Martin"),
                    Some("U0USER0001"),
                    "ok"
                ),
                ("1796312600.000100", Some("Ann"), Some("U1"), "late"),
            ]
        );
        let args = session.args(READ_THREAD);
        assert_eq!(args[0]["channel_id"], json!("C0CHAN0002"));
        assert_eq!(args[1]["cursor"], json!("bmV4"));
    }

    #[tokio::test]
    async fn a_threads_reply_count_is_its_total_and_none_reads_as_zero() {
        let (_, slack) = unpaced(
            Scripted::default()
                .then(READ_THREAD, Ok(vec![json!({"messages": THREAD})]))
                .then(READ_THREAD, Ok(vec![json!({"messages": "=== THREAD PARENT MESSAGE ===\nFrom: A (U1)\nMessage TS: 1.2\n> x\n\nNo thread messsages"})])),
        );
        assert_eq!(thread_replies(&slack, "C1", "1.2").await.unwrap(), 2);
        assert_eq!(thread_replies(&slack, "C1", "1.2").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn the_logged_in_user_and_a_users_handle_come_from_the_profile() {
        let (session, slack) = unpaced(
            Scripted::default()
                .then(READ_PROFILE, Ok(vec![json!({"result": "User ID: U0USER0001\nUsername: alex\n"})]))
                .then(READ_PROFILE, Ok(vec![json!({"result": "User ID: U059\nUsername: \nDisplay Name: guil\nReal Name: Guillaume\n"})]))
                .then(READ_PROFILE, Ok(vec![json!({"result": "Bot: Yes\n"})])),
        );
        assert_eq!(me(&slack).await.unwrap(), "U0USER0001");
        assert_eq!(
            user_name(&slack, "U059").await.unwrap().as_deref(),
            Some("guil")
        );
        assert_eq!(
            me(&slack).await.unwrap_err().message(),
            format!("{READ_PROFILE}: the profile names no User ID")
        );
        let args = session.args(READ_PROFILE);
        assert!(args[0].get("user_id").is_none());
        assert_eq!(args[1]["user_id"], json!("U059"));
    }

    #[tokio::test]
    async fn the_channel_list_leaves_archived_ones_out_and_follows_its_cursor() {
        let first = "## My Channels (showing 2, more results available)\n\n### #general\n- **ID:** C15\n- **Type:** Public Channel\n- **Topic:** a\nmulti-line topic\n- **Archived:** No\n\n### #old\n- **ID:** C09\n- **Archived:** Yes\n\n---\nPagination: More results available. Use cursor: \"dHJ1\"\n";
        let (session, slack) = unpaced(
            Scripted::default()
                .then(LIST_CHANNELS, Ok(vec![json!({"result": first})]))
                .then(LIST_CHANNELS, Ok(vec![json!({"result": "## My Channels\n\n### #private\n- **ID:** G1\n- **Archived:** No\n"})])),
        );
        assert_eq!(
            channels(&slack).await.unwrap(),
            [
                Channel {
                    id: "C15".into(),
                    name: "#general".into()
                },
                Channel {
                    id: "G1".into(),
                    name: "#private".into()
                },
            ]
        );
        assert_eq!(session.args(LIST_CHANNELS)[1]["cursor"], json!("dHJ1"));
        assert_eq!(
            parse_channels("### #x\n- **Archived:** No\n")
                .unwrap_err()
                .message(),
            format!("{LIST_CHANNELS}: #x names no ID")
        );
    }

    #[tokio::test]
    async fn a_send_posts_in_the_thread_and_answers_the_posted_ts() {
        let (session, slack) = unpaced(
            Scripted::default()
                .then(SEND, Ok(vec![json!({"message_link": "https://x", "message_context": {"message_ts": "1796305625.587699", "channel_id": "C05"}})]))
                .then(SEND, Ok(vec![json!({"message_link": "https://x"})])),
        );
        assert_eq!(
            send(&slack, "C05", "1796279352.001549", "Done")
                .await
                .unwrap(),
            "1796305625.587699"
        );
        assert_eq!(
            session.args(SEND)[0],
            json!({"channel_id": "C05", "message": "Done", "thread_ts": "1796279352.001549"})
                .as_object()
                .unwrap()
                .clone()
        );
        assert_eq!(
            send(&slack, "C05", "1", "x").await.unwrap_err().message(),
            format!("{SEND}: the answer names no message_context.message_ts")
        );
    }

    #[tokio::test]
    async fn a_missing_login_and_a_rate_limit_skip_slack_while_other_failures_are_errors() {
        let (_, slack) = unpaced(
            Scripted::default()
                .then(
                    SEARCH,
                    Err(McpFailure::Mcp(format!(
                        "MCP server slack needs a login: {LOGIN_HINT}"
                    ))),
                )
                .then(
                    SEARCH,
                    Err(McpFailure::Mcp("HTTP Error 429: Too Many Requests".into())),
                )
                .then(
                    SEARCH,
                    Err(McpFailure::Unreachable("connection refused".into())),
                )
                .then(SEARCH, Err(McpFailure::Mcp("channel_not_found".into())))
                .then(SEARCH, Ok(vec![json!("You are not allowed")]))
                .then(SEARCH, Ok(vec![])),
        );
        let query = SearchQuery::default();
        let login = search(&slack, &query).await.unwrap_err();
        assert!(
            matches!(&login, Error::Skipped(text) if text.contains(LOGIN_HINT)),
            "{login:?}"
        );
        let limited = search(&slack, &query).await.unwrap_err();
        assert!(
            matches!(&limited, Error::Skipped(text) if text.starts_with("slack: rate limited")),
            "{limited:?}"
        );
        assert!(matches!(
            search(&slack, &query).await.unwrap_err(),
            Error::Unavailable(_)
        ));
        assert_eq!(
            search(&slack, &query).await.unwrap_err().message(),
            format!("{SEARCH}: channel_not_found")
        );
        assert_eq!(
            search(&slack, &query).await.unwrap_err().message(),
            format!("{SEARCH}: You are not allowed")
        );
        assert_eq!(
            search(&slack, &query).await.unwrap_err().message(),
            format!("{SEARCH}: the answer is not an object")
        );
    }

    #[tokio::test]
    async fn a_paced_scan_spends_its_budget_across_sessions_then_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("slack-pace.json");
        let instant = Arc::new(Instant::default());
        let clock: Arc<dyn Clock> = instant.clone();
        let open = |scan: &str| {
            let held: Arc<dyn McpSession> = Arc::new(Scripted::default());
            Slack::paced(
                held,
                PaceSpec {
                    file: file.clone(),
                    scan: Some(scan.into()),
                    max_calls: 2,
                    clock: Arc::clone(&clock),
                },
            )
        };
        let one = open("s1");
        let two = open("s1");
        assert_eq!(
            one.call(SEND, &Map::new()).await.unwrap_err().message(),
            format!("{SEND}: the answer is not an object")
        );
        two.call(SEND, &Map::new()).await.unwrap_err();
        let capped = one.call(SEND, &Map::new()).await.unwrap_err();
        assert!(
            crate::channels::budget::is_slack_capped(&capped),
            "{capped:?}"
        );
        let held: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(held["calls"], json!(2));
        assert_eq!(held["last"].as_f64(), Some(1003.0));
        assert_eq!(*instant.slept.lock().unwrap(), [Duration::from_secs(3)]);
        open("s2").call(SEND, &Map::new()).await.unwrap_err();
        let fresh: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(
            (fresh["scan"].clone(), fresh["calls"].clone()),
            (json!("s2"), json!(1))
        );
    }

    #[test]
    fn thread_root_is_the_permalinks_thread_ts_else_the_ids_ts() {
        assert_eq!(
            thread_root(
                Some("https://x/p1?thread_ts=1700000001.000100&cid=C1"),
                "C1:1700000005.000200"
            ),
            "1700000001.000100"
        );
        assert_eq!(
            thread_root(None, "C1:1700000005.000200"),
            "1700000005.000200"
        );
        assert_eq!(thread_root(None, "1700000005.000200"), "1700000005.000200");
    }
}
