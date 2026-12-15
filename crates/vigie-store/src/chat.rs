//! The chat a `WhatsApp` or `iMessage` citation sits in: where a reply goes. The scout records it
//! (`--from …;chat=`); a row from before that, or one it left out, is found by looking for the message id in each chat
//! the scout's allowlist names, around the message's own time. Exactly one chat holding it is the answer; none or
//! several is reported, never guessed.
//!
//! This is the store's half: the channels and the answers of a lookup, the citations still to resolve and the write of
//! a found chat. The lookup itself reads through the MCP servers (`vigie-channels`), which `vigie-store` does not
//! depend on.

use serde_json::{Map, Value, json};
use vigie_core::Error;
use vigie_db::Db;

use crate::generation;

/// A channel whose messages sit in chats the scout allowlists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatChannel {
    Whatsapp,
    Imessage,
}

impl ChatChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            ChatChannel::Whatsapp => "whatsapp",
            ChatChannel::Imessage => "imessage",
        }
    }

    /// TS `isChatChannel`.
    pub fn parse(channel: &str) -> Option<ChatChannel> {
        match channel {
            "whatsapp" => Some(ChatChannel::Whatsapp),
            "imessage" => Some(ChatChannel::Imessage),
            _ => None,
        }
    }
}

/// One lookup's answer: the chat, or why there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatLookup {
    Chat(String),
    Unresolved(String),
}

/// One distinct message of `resolve-chats`, in citation order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatOutcome {
    pub todo_id: String,
    pub channel: String,
    pub msg_id: String,
    pub lookup: ChatLookup,
}

impl ChatOutcome {
    /// TS's `{channel, msg_id, todo_id, ...lookup}`: `chat` or `unresolved` last.
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("channel".to_owned(), json!(self.channel));
        out.insert("msg_id".to_owned(), json!(self.msg_id));
        out.insert("todo_id".to_owned(), json!(self.todo_id));
        match &self.lookup {
            ChatLookup::Chat(chat) => out.insert("chat".to_owned(), json!(chat)),
            ChatLookup::Unresolved(why) => out.insert("unresolved".to_owned(), json!(why)),
        };
        Value::Object(out)
    }
}

/// A `WhatsApp` or `iMessage` citation with no chat yet.
#[derive(Debug, Clone, PartialEq)]
pub struct Unresolved {
    pub todo_id: String,
    pub channel: String,
    pub msg_id: String,
    pub msg_ts: Option<f64>,
}

/// Every `WhatsApp`/`iMessage` citation with no chat, in citation order: what `resolve-chats` looks up.
pub fn unresolved_citations(db: &Db) -> Result<Vec<Unresolved>, Error> {
    let mut stmt = db.conn().prepare(
        "SELECT todo_id, channel, msg_id, msg_ts FROM todo_sources
         WHERE channel IN ('whatsapp', 'imessage') AND chat IS NULL ORDER BY rowid",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(Unresolved {
                todo_id: r.get(0)?,
                channel: r.get(1)?,
                msg_id: r.get(2)?,
                msg_ts: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Write a found chat on every citation of that message (a message cited by two todos has one chat).
pub fn set_chat(db: &Db, channel: &str, msg_id: &str, chat: &str) -> Result<(), Error> {
    db.tx(|conn| -> Result<(), Error> {
        let set = conn.execute(
            "UPDATE todo_sources SET chat=? WHERE channel=? AND msg_id=? AND chat IS NULL",
            (chat, channel, msg_id),
        )?;
        if set > 0 {
            generation::bump(conn)?;
        }
        Ok(())
    })
}
