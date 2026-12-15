//! New messages since their cursors in the allowlisted `WhatsApp` chats, and in the allowlisted iMessage chats or,
//! none listed, every iMessage chat, through their MCP servers. The allowlists are the private-contact configuration;
//! nothing is marked read.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use vigie_core::json::js_number_of;

use serde_json::{Map, Value};
use vigie_core::Error;
use vigie_core::iso::{iso, parse_ts};
use vigie_db::Db;

use super::batch::{Batch, BatchInput, Message, batch, default_epoch};
use super::fetch::{FetchDeps, FetchOptions};
use super::tracker::{Cursors, Source, cursors};
use super::{js_number, lock};
use vigie_channels::allowlist::imessage_chats_dated;
use vigie_channels::channels::config::{clip, config, config_path};
use vigie_channels::channels::time::{cursor_of, utc_iso};
use vigie_channels::mcp::{McpFailure, McpSession};

fn shape(source: &str, what: &str) -> Error {
    Error::internal(format!("{source}: {what}"))
}

/// A server not configured, not logged in or down is the source skipped, as `gmail::fetch_gmail` skips its own.
fn unopened(source: Source, e: &McpFailure) -> Error {
    Error::Skipped(format!("{source}: {}", e.message()))
}

fn mcp_error(e: &McpFailure) -> Error {
    Error::internal(e.message())
}

/// The chats one source's allowlist lists (chat id → label); `None` when it lists none.
fn listed(
    source: Source,
    o: &FetchOptions,
    deps: &FetchDeps,
) -> Result<Option<BTreeMap<String, String>>, Error> {
    let file = match &o.allowlists {
        Some(held) => held.clone(),
        None => config(&deps.env)?,
    };
    let chats = match source {
        Source::Whatsapp => file.whatsapp,
        _ => file.imessage,
    }
    .and_then(|c| c.chats)
    .unwrap_or_default();
    Ok((!chats.is_empty()).then_some(chats))
}

/// Every iMessage chat whose last message came after its cursor (one the server gives no date is read too).
async fn active_imessage_chats(
    client: &dyn McpSession,
    state: &Cursors,
) -> Result<BTreeMap<String, String>, Error> {
    let mut chats = BTreeMap::new();
    for (chat, last) in imessage_chats_dated(client)
        .await
        .map_err(Error::internal)?
    {
        let quiet = match last {
            Some(last) => parse_ts(&last)? <= default_epoch(state, &chat.id),
            None => false,
        };
        if !quiet {
            chats.insert(chat.id, chat.label);
        }
    }
    Ok(chats)
}

fn text_field(o: &Map<String, Value>, name: &str, source: &str) -> Result<Option<String>, Error> {
    match o.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(shape(source, &format!("{name} is not a string"))),
    }
}

fn whatsapp_message(item: &Value) -> Result<Message, Error> {
    let m = item
        .as_object()
        .ok_or_else(|| shape("whatsapp", "item is not an object"))?;
    let id = m
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| shape("whatsapp", "id is not a string"))?;
    let ts = match m.get("ts") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => js_number_of(s),
        _ => return Err(shape("whatsapp", "ts is not a number or a string")),
    };
    let from_me = m
        .get("from_me")
        .and_then(Value::as_bool)
        .ok_or_else(|| shape("whatsapp", "from_me is not a boolean"))?;
    let sender = match m.get("sender") {
        None | Some(Value::Null) => None,
        Some(Value::Object(s)) => text_field(s, "name", "whatsapp")?,
        Some(_) => return Err(shape("whatsapp", "sender is not an object")),
    };
    let text = match text_field(m, "text", "whatsapp")? {
        Some(text) => Some(text),
        None => text_field(m, "transcript", "whatsapp")?,
    };
    Ok(Message {
        id: id.to_owned(),
        scope: String::new(),
        epoch: ts,
        chat: None,
        ts: iso(Some(ts)),
        from_me,
        sender,
        kind: text_field(m, "kind", "whatsapp")?,
        text: clip(text.as_deref()),
        permalink: None,
        mentions: None,
        mentions_me: None,
        replies: None,
    })
}

/// One chat's undelivered messages: `whatsapp_messages_list` pages until it has none left.
async fn whatsapp_chat(
    client: &dyn McpSession,
    jid: &str,
    after: f64,
) -> Result<(Vec<Message>, f64), Error> {
    let mut top = after;
    let mut messages = Vec::new();
    let mut page: Option<String> = None;
    loop {
        let mut args = Map::new();
        args.insert("after".to_owned(), js_number(after));
        args.insert("asc".to_owned(), Value::Bool(true));
        args.insert("chat".to_owned(), Value::from(jid));
        args.insert("limit".to_owned(), Value::from(200));
        if let Some(page) = &page {
            args.insert("cursor".to_owned(), Value::from(page.as_str()));
        }
        let out = client
            .call("whatsapp_messages_list", &args)
            .await
            .map_err(|e| mcp_error(&e))?;
        let data = match out.first() {
            Some(Value::Object(data)) => data.clone(),
            _ => return Err(shape("whatsapp", "the page is not an object")),
        };
        match data.get("items") {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => {
                for item in items {
                    let message = whatsapp_message(item)?;
                    top = top.max(message.epoch);
                    messages.push(message);
                }
            }
            Some(_) => return Err(shape("whatsapp", "items is not an array")),
        }
        page = match data.get("next_cursor") {
            Some(Value::String(c)) if !c.is_empty() => Some(c.clone()),
            _ => None,
        };
        if page.is_none() {
            return Ok((messages, top));
        }
    }
}

/// New messages in the allowlisted `WhatsApp` chats since their cursors; nothing is marked read.
pub async fn fetch_whatsapp(
    db: &Arc<Mutex<Db>>,
    o: &FetchOptions,
    deps: &FetchDeps,
) -> Result<Batch, Error> {
    let chats = listed(Source::Whatsapp, o, deps)?.ok_or_else(|| {
        Error::Skipped(format!(
            "no {} chats allowlisted in {}",
            Source::Whatsapp,
            config_path(&deps.env).map_or_else(
                |e| e.message().to_owned(),
                |path| path.display().to_string()
            )
        ))
    })?;
    let state = cursors(&lock(db), Source::Whatsapp, o.now)?;
    let client = deps
        .mcp
        .open("whatsapp")
        .await
        .map_err(|e| unopened(Source::Whatsapp, &e))?;
    let mut messages = Vec::new();
    let mut curs = BTreeMap::new();
    for (jid, label) in &chats {
        let after = default_epoch(&state, jid).trunc();
        let (read, top) = whatsapp_chat(client.as_ref(), jid, after).await?;
        for mut message in read {
            message.chat = Some(label.clone());
            message.scope.clone_from(jid);
            messages.push(message);
        }
        curs.insert(jid.clone(), cursor_of(top));
    }
    batch(
        &lock(db),
        BatchInput {
            source: Source::Whatsapp,
            messages,
            cursors: curs,
            first: state.first,
            limit: o.limit,
        },
    )
}

fn imessage_message(m: &Map<String, Value>, chat_id: &str, label: &str) -> Result<Message, Error> {
    let guid = m
        .get("guid")
        .and_then(Value::as_str)
        .ok_or_else(|| shape("imessage", "guid is not a string"))?;
    let created = m
        .get("created_at")
        .and_then(Value::as_str)
        .ok_or_else(|| shape("imessage", "created_at is not a string"))?;
    let from_me = match m.get("is_from_me") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(shape("imessage", "is_from_me is not a boolean")),
    };
    Ok(Message {
        id: guid.to_owned(),
        scope: chat_id.to_owned(),
        epoch: parse_ts(created)?,
        chat: Some(label.to_owned()),
        ts: Some(created.to_owned()),
        from_me,
        sender: Some(if from_me { "me" } else { label }.to_owned()),
        kind: Some("text".to_owned()),
        text: clip(text_field(m, "text", "imessage")?.as_deref()),
        permalink: None,
        mentions: None,
        mentions_me: None,
        replies: None,
    })
}

/// New messages in the allowlisted iMessage chats, or every chat when none is listed, since their cursors; nothing is
/// marked read.
pub async fn fetch_imessage(
    db: &Arc<Mutex<Db>>,
    o: &FetchOptions,
    deps: &FetchDeps,
) -> Result<Batch, Error> {
    let listed = listed(Source::Imessage, o, deps)?;
    let state = cursors(&lock(db), Source::Imessage, o.now)?;
    let client = deps
        .mcp
        .open("imessage")
        .await
        .map_err(|e| unopened(Source::Imessage, &e))?;
    let chats = match listed {
        Some(chats) => chats,
        None => active_imessage_chats(client.as_ref(), &state).await?,
    };
    let mut messages = Vec::new();
    let mut curs = BTreeMap::new();
    for (chat_id, label) in &chats {
        let after = default_epoch(&state, chat_id);
        let (read, top) = imessage_chat(client.as_ref(), chat_id, label, after).await?;
        messages.extend(read);
        curs.insert(chat_id.clone(), cursor_of(top));
    }
    batch(
        &lock(db),
        BatchInput {
            source: Source::Imessage,
            messages,
            cursors: curs,
            first: state.first,
            limit: o.limit,
        },
    )
}

/// The most rows one `imessage_history` call answers.
const IMESSAGE_PAGE: usize = 1000;

/// One chat's messages since `after`, and the newest one's time (`after` when none). `imessage_history` answers the
/// newest `limit` first: while a call comes back full, the next asks for the ones up to the oldest it gave, a row on the
/// boundary read once.
async fn imessage_chat(
    client: &dyn McpSession,
    chat_id: &str,
    label: &str,
    after: f64,
) -> Result<(Vec<Message>, f64), Error> {
    let mut read = ChatRead {
        messages: Vec::new(),
        seen: HashSet::new(),
        top: after,
    };
    let mut end: Option<f64> = None;
    loop {
        let mut args = Map::new();
        args.insert("chat_id".to_owned(), js_number(js_number_of(chat_id)));
        args.insert("limit".to_owned(), Value::from(IMESSAGE_PAGE));
        args.insert("start".to_owned(), Value::from(utc_iso(after)));
        if let Some(end) = end {
            args.insert("end".to_owned(), Value::from(utc_iso(end)));
        }
        let rows = client
            .call("imessage_history", &args)
            .await
            .map_err(|e| mcp_error(&e))?;
        let (oldest, fresh) = read.take(&rows, chat_id, label)?;
        match oldest {
            Some(oldest) if rows.len() >= IMESSAGE_PAGE && fresh > 0 => end = Some(oldest),
            _ => return Ok((read.messages, read.top)),
        }
    }
}

/// One chat's messages read so far, each once, and the newest one's time.
struct ChatRead {
    messages: Vec<Message>,
    seen: HashSet<String>,
    top: f64,
}

impl ChatRead {
    /// Takes the messages of one `imessage_history` page. Answers the oldest one's time (`None` on a page with none)
    /// and how many were not read before.
    fn take(
        &mut self,
        rows: &[Value],
        chat_id: &str,
        label: &str,
    ) -> Result<(Option<f64>, usize), Error> {
        let mut oldest: Option<f64> = None;
        let mut fresh = 0;
        for raw in rows {
            if let Value::Object(m) = raw
                && m.contains_key("guid")
            {
                let message = imessage_message(m, chat_id, label)?;
                self.top = self.top.max(message.epoch);
                oldest = Some(oldest.map_or(message.epoch, |o: f64| o.min(message.epoch)));
                if self.seen.insert(message.id.clone()) {
                    fresh += 1;
                    self.messages.push(message);
                }
            }
        }
        Ok((oldest, fresh))
    }
}
