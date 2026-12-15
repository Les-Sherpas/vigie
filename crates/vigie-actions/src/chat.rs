//! The chat a `WhatsApp` or `iMessage` citation sits in: where a reply goes. The scout records it
//! (`--from …;chat=`); a row from before that, or one it left out, is found by looking for the message id in each chat
//! the scout's allowlist names, around the message's own time. Exactly one chat holding it is the answer; none or
//! several is reported, never guessed.
//!
//! This is the lookup half, which reads through the MCP servers; the channels, the answers and the writes are
//! `vigie_store::chat`'s.

use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Map, Number, Value, json};
use vigie_channels::channels::config::ScoutConfig;
use vigie_channels::channels::time::utc_iso;
use vigie_channels::mcp::{McpOpener, McpSession};
use vigie_channels::secrets::store::whole_seconds;
use vigie_core::Error;
use vigie_core::json::js_number_of;
use vigie_db::Db;
pub use vigie_store::chat::{ChatChannel, ChatLookup, ChatOutcome, set_chat, unresolved_citations};

use super::channels::mcp_error;

/// Seconds either side of `msg_ts`: the scout stores the channel's own timestamp, so this only absorbs rounding.
const WINDOW: f64 = 2.0;

/// What a chat lookup reads through: the scout's allowlists and the MCP servers (`whatsapp`, `imessage`) it opens,
/// each only when a row of that channel needs it.
#[derive(Debug, Clone)]
pub struct ChatDeps {
    pub allowlists: ScoutConfig,
    pub client: Arc<dyn McpOpener>,
}

/// A number as JS serializes it into a tool's arguments: whole numbers without a fraction, NaN and ±Infinity null.
pub(super) fn number_value(n: f64) -> Value {
    if !n.is_finite() {
        Value::Null
    } else if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        Value::from(whole_seconds(n))
    } else {
        Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}

/// The first content of a tool's answer as an object; JS's zod parse of `out[0]`.
pub(super) fn first_object<'a>(
    tool: &str,
    out: &'a [Value],
) -> Result<&'a Map<String, Value>, Error> {
    match out.first() {
        Some(Value::Object(first)) => Ok(first),
        _ => Err(Error::internal(format!(
            "{tool}: the answer is not an object"
        ))),
    }
}

/// A field that is absent, null or a string; any other type is a malformed answer.
pub(super) fn nullish_str<'a>(
    tool: &str,
    from: &'a Map<String, Value>,
    field: &str,
) -> Result<Option<&'a str>, Error> {
    match from.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(Error::internal(format!(
            "{tool}: {field}: expected a string"
        ))),
    }
}

/// A field that must be a string.
pub(super) fn required_str<'a>(
    tool: &str,
    from: &'a Map<String, Value>,
    field: &str,
) -> Result<&'a str, Error> {
    nullish_str(tool, from, field)?
        .ok_or_else(|| Error::internal(format!("{tool}: {field}: expected a string")))
}

/// A field that is absent, null or an array of objects (zod's `z.array(z.looseObject(…)).nullish()`).
pub(super) fn nullish_objects<'a>(
    tool: &str,
    from: &'a Map<String, Value>,
    field: &str,
) -> Result<Vec<&'a Map<String, Value>>, Error> {
    match from.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Object(object) => Ok(object),
                _ => Err(Error::internal(format!(
                    "{tool}: {field}: expected objects"
                ))),
            })
            .collect(),
        Some(_) => Err(Error::internal(format!(
            "{tool}: {field}: expected an array"
        ))),
    }
}

/// The objects of an iMessage answer that carry a `guid` (TS filters the rest out before parsing).
pub(super) fn imessage_rows(out: &[Value]) -> Vec<&Map<String, Value>> {
    out.iter()
        .filter_map(Value::as_object)
        .filter(|row| row.contains_key("guid"))
        .collect()
}

async fn holds(
    client: &dyn McpSession,
    channel: ChatChannel,
    chat: &str,
    msg_id: &str,
    ts: f64,
) -> Result<bool, Error> {
    match channel {
        ChatChannel::Whatsapp => {
            let mut args = Map::new();
            args.insert("after".to_owned(), number_value(ts - WINDOW));
            args.insert("before".to_owned(), number_value(ts + WINDOW));
            args.insert("chat".to_owned(), json!(chat));
            args.insert("limit".to_owned(), json!(200));
            let out = client
                .call("whatsapp_messages_list", &args)
                .await
                .map_err(|e| mcp_error(&e))?;
            let page = first_object("whatsapp_messages_list", &out)?;
            for item in nullish_objects("whatsapp_messages_list", page, "items")? {
                if required_str("whatsapp_messages_list", item, "id")? == msg_id {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        ChatChannel::Imessage => {
            let mut args = Map::new();
            args.insert("chat_id".to_owned(), number_value(js_number_of(chat)));
            args.insert("end".to_owned(), json!(utc_iso(ts + WINDOW)));
            args.insert("limit".to_owned(), json!(200));
            args.insert("start".to_owned(), json!(utc_iso(ts - WINDOW)));
            let out = client
                .call("imessage_history", &args)
                .await
                .map_err(|e| mcp_error(&e))?;
            for row in imessage_rows(&out) {
                if required_str("imessage_history", row, "guid")? == msg_id {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }
}

/// The one allowlisted chat of `channel` holding `msg_id` near `msg_ts`.
pub async fn lookup_chat(
    channel: ChatChannel,
    msg_id: &str,
    msg_ts: Option<f64>,
    deps: &ChatDeps,
) -> Result<ChatLookup, Error> {
    let Some(ts) = msg_ts else {
        return Ok(ChatLookup::Unresolved(
            "no date recorded, so no window to look in".to_owned(),
        ));
    };
    let allowlist = match channel {
        ChatChannel::Whatsapp => deps.allowlists.whatsapp.as_ref(),
        ChatChannel::Imessage => deps.allowlists.imessage.as_ref(),
    };
    let chats: Vec<&String> = allowlist
        .and_then(|list| list.chats.as_ref())
        .map_or_default(|chats| chats.keys().collect());
    let name = channel.as_str();
    if chats.is_empty() {
        return Ok(ChatLookup::Unresolved(format!(
            "no {name} chat allowlisted"
        )));
    }
    let client = deps.client.open(name).await.map_err(|e| mcp_error(&e))?;
    let mut found: Vec<&str> = Vec::new();
    for chat in &chats {
        if holds(client.as_ref(), channel, chat, msg_id, ts).await? {
            found.push(chat);
        }
    }
    Ok(match found.as_slice() {
        [only] => ChatLookup::Chat((*only).to_owned()),
        [] => ChatLookup::Unresolved(format!(
            "not found in the {} allowlisted {name} chat(s)",
            chats.len()
        )),
        _ => ChatLookup::Unresolved(format!(
            "found in {} chats: {}",
            found.len(),
            found.join(", ")
        )),
    })
}

/// `vigie todo resolve-chats`: every WhatsApp/iMessage citation with no chat, looked up; written only with `apply`.
/// One outcome per distinct message, in citation order. The db is locked around each read or write, never across a
/// lookup.
pub async fn resolve_chats(
    db: &Mutex<Db>,
    deps: &ChatDeps,
    apply: bool,
) -> Result<Vec<ChatOutcome>, Error> {
    let rows = {
        let db = db.lock().unwrap_or_else(PoisonError::into_inner);
        unresolved_citations(&db)?
    };
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for row in rows {
        let id = format!("{}:{}", row.channel, row.msg_id);
        let Some(kind) = ChatChannel::parse(&row.channel) else {
            continue;
        };
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        let lookup = lookup_chat(kind, &row.msg_id, row.msg_ts, deps).await?;
        if apply && let ChatLookup::Chat(chat) = &lookup {
            let db = db.lock().unwrap_or_else(PoisonError::into_inner);
            set_chat(&db, &row.channel, &row.msg_id, chat)?;
        }
        out.push(ChatOutcome {
            todo_id: row.todo_id,
            channel: row.channel,
            msg_id: row.msg_id,
            lookup,
        });
    }
    Ok(out)
}
