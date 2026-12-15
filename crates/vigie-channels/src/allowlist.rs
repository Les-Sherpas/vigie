//! What the settings' allowlist rows pick from: the chats (Slack: channels) channels.json lists, named, and the ones
//! their source holds besides. The names are private contacts: they answer only `GET /v1/allowlists/{source}`, never
//! a log line.

use std::pin::Pin;
use std::sync::Arc;

use serde::Serialize;
use serde_json::{Map, Value, json};
use vigie_core::json::js_trim;
use vigie_core::{Env, Error};

use crate::channels::config::{config, config_path};
use crate::channels::slack_mcp::{SLACK_SERVER, Slack, channels};
use crate::exec::RealExec;
use crate::mcp::{HttpMcpOpener, McpOpener as _, McpSession};

/// The three sources an allowlist row picks chats of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllowlistSource {
    Whatsapp,
    Imessage,
    Slack,
}

/// One chat or channel: its id and the name it shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Chat {
    pub id: String,
    pub label: String,
}

/// The row's chats: the listed ones (`selected`), the source's others (`available`), and why the source could not be
/// read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Allowlist {
    pub available: Vec<Chat>,
    pub error: Option<String>,
    pub selected: Vec<Chat>,
}

/// A source's chats as one read answers them: the chats, or why they could not be read.
pub type ChatsFuture = Pin<Box<dyn Future<Output = Result<Vec<Chat>, String>> + Send>>;

/// One source's own chats or channels (TS `ChatReader`); the default ([`read_chats`]) asks its MCP server.
pub type ChatReader = Arc<dyn Fn(AllowlistSource) -> ChatsFuture + Send + Sync>;

/// The most chats one source lists: past it, a chat is still added by typing its id.
const MAX_CHATS: usize = 1000;

/// A source as its path segment names it.
pub fn source_of(text: &str) -> Option<AllowlistSource> {
    match text {
        "whatsapp" => Some(AllowlistSource::Whatsapp),
        "imessage" => Some(AllowlistSource::Imessage),
        "slack" => Some(AllowlistSource::Slack),
        _ => None,
    }
}

/// A source's name: its channels.json key and its path segment.
pub const fn source_name(source: AllowlistSource) -> &'static str {
    match source {
        AllowlistSource::Whatsapp => "whatsapp",
        AllowlistSource::Imessage => "imessage",
        AllowlistSource::Slack => "slack",
    }
}

/// The first name that is not blank, trimmed, else the id.
fn named(id: &str, names: &[Option<&str>]) -> String {
    names
        .iter()
        .flatten()
        .map(|n| js_trim(n))
        .find(|n| !n.is_empty())
        .unwrap_or(id)
        .to_owned()
}

/// A string field, absent or null as none; any other type refused, naming the field.
fn opt_str<'v>(item: &'v Map<String, Value>, field: &str) -> Result<Option<&'v str>, String> {
    match item.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(format!("{field}: expected string")),
    }
}

/// `whatsapp_chats_list`, page after page, most recently active first.
pub async fn whatsapp_chats(client: &dyn McpSession) -> Result<Vec<Chat>, String> {
    let mut chats = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut args = Map::new();
        args.insert("limit".into(), json!(200));
        if let Some(c) = &cursor {
            args.insert("cursor".into(), json!(c));
        }
        let contents = client
            .call("whatsapp_chats_list", &args)
            .await
            .map_err(|e| e.message().to_owned())?;
        let page = contents
            .first()
            .and_then(Value::as_object)
            .ok_or("whatsapp_chats_list: expected an object")?;
        match page.get("items") {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => {
                for item in items {
                    let item = item.as_object().ok_or("items: expected object")?;
                    let id = opt_str(item, "id")?.ok_or("items: id: expected string")?;
                    chats.push(Chat {
                        id: id.to_owned(),
                        label: named(id, &[opt_str(item, "name")?]),
                    });
                }
            }
            Some(_) => return Err("items: expected array".into()),
        }
        cursor = page
            .get("next_cursor")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_owned);
        if cursor.is_none() || chats.len() >= MAX_CHATS {
            break;
        }
    }
    chats.truncate(MAX_CHATS);
    Ok(chats)
}

/// `imessage_list_chats`: one chat per content, or every chat in one; `{error}` is the server's refusal.
pub async fn imessage_chats(client: &dyn McpSession) -> Result<Vec<Chat>, String> {
    Ok(imessage_chats_dated(client)
        .await?
        .into_iter()
        .map(|(chat, _)| chat)
        .collect())
}

/// [`imessage_chats`], each with its `last_message_at` when the server gives one.
pub async fn imessage_chats_dated(
    client: &dyn McpSession,
) -> Result<Vec<(Chat, Option<String>)>, String> {
    let mut args = Map::new();
    args.insert("limit".into(), json!(MAX_CHATS));
    let contents = client
        .call("imessage_list_chats", &args)
        .await
        .map_err(|e| e.message().to_owned())?;
    let mut chats = Vec::new();
    for item in contents.iter().flat_map(|v| match v {
        Value::Array(items) => items.iter().collect::<Vec<_>>(),
        other => vec![other],
    }) {
        let item = item.as_object().ok_or("expected object")?;
        if let Some(Value::String(error)) = item.get("error") {
            return Err(format!("imessage_list_chats: {error}"));
        }
        let id = match item.get("id") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => return Err("id: expected number or string".into()),
        };
        let label = named(
            &id,
            &[
                opt_str(item, "display_name")?,
                opt_str(item, "name")?,
                opt_str(item, "identifier")?,
            ],
        );
        let last = opt_str(item, "last_message_at")?.map(str::to_owned);
        chats.push((Chat { id, label }, last));
    }
    Ok(chats)
}

/// The channels the logged-in Slack user is in, archived ones left out, as `#name`.
pub async fn slack_chats(slack: &Slack) -> Result<Vec<Chat>, String> {
    Ok(channels(slack)
        .await
        .map_err(|e| e.message().to_owned())?
        .into_iter()
        .map(|c| Chat {
            label: format!("#{}", named(&c.id, &[Some(c.name.trim_start_matches('#'))])),
            id: c.id,
        })
        .collect())
}

/// The source's own chats or channels, read where the scout reads them.
pub async fn read_chats(env: Env, source: AllowlistSource) -> Result<Vec<Chat>, String> {
    let opener = HttpMcpOpener {
        env: env.clone(),
        exec: Arc::new(RealExec::new(env.clone())),
    };
    match source {
        AllowlistSource::Whatsapp => {
            let client = opener
                .open("whatsapp")
                .await
                .map_err(|e| e.message().to_owned())?;
            whatsapp_chats(client.as_ref()).await
        }
        AllowlistSource::Imessage => {
            let client = opener
                .open("imessage")
                .await
                .map_err(|e| e.message().to_owned())?;
            imessage_chats(client.as_ref()).await
        }
        AllowlistSource::Slack => {
            let session = opener
                .open(SLACK_SERVER)
                .await
                .map_err(|e| e.message().to_owned())?;
            slack_chats(&Slack::unpaced(session)).await
        }
    }
}

/// Whether a Slack allowlist entry (a channel's id or its name, `#` or not) is this channel.
fn same_channel(entry: &str, channel: &Chat) -> bool {
    entry == channel.id || format!("#{}", entry.strip_prefix('#').unwrap_or(entry)) == channel.label
}

/// A source's listed chats, id → stored label, in channels.json's own order (the parsed config keeps them sorted).
fn listed_chats(env: &Env, source: AllowlistSource) -> Vec<(String, Option<String>)> {
    let Ok(text) = config_path(env)
        .and_then(|path| std::fs::read_to_string(&path).map_err(|e| Error::io(&path, &e)))
    else {
        return Vec::new();
    };
    let Ok(file) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    file.get(source_name(source))
        .and_then(|s| s.get("chats"))
        .and_then(Value::as_object)
        .map_or_else(Vec::new, |chats| {
            chats
                .iter()
                .map(|(id, label)| (id.clone(), label.as_str().map(str::to_owned)))
                .collect()
        })
}

/// The row's chats: the listed ones first, in channels.json's order, each by its stored label (Slack: its channel's
/// name), else its id; then the source's others. A source that cannot be read leaves `available` empty and says why.
pub fn allowlist(
    env: &Env,
    source: AllowlistSource,
    read: Result<Vec<Chat>, String>,
) -> Result<Allowlist, Error> {
    let file = config(env)
        .map_err(|e| Error::refused(format!("channels.json can't be read ({})", e.message())))?;
    let (listed, error) = match read {
        Ok(listed) => (listed, None),
        Err(why) => (Vec::new(), Some(why)),
    };
    if source == AllowlistSource::Slack {
        let entries = file.slack.and_then(|s| s.channels).unwrap_or_default();
        let selected = entries
            .iter()
            .map(|entry| Chat {
                id: entry.clone(),
                label: listed
                    .iter()
                    .find(|c| same_channel(entry, c))
                    .map_or_else(|| entry.clone(), |c| c.label.clone()),
            })
            .collect();
        let available = listed
            .into_iter()
            .filter(|c| !entries.iter().any(|entry| same_channel(entry, c)))
            .collect();
        return Ok(Allowlist {
            available,
            error,
            selected,
        });
    }
    let chats = listed_chats(env, source);
    let selected = chats
        .iter()
        .map(|(id, label)| {
            let read_name = listed
                .iter()
                .find(|c| &c.id == id)
                .map(|c| c.label.as_str());
            Chat {
                id: id.clone(),
                label: named(id, &[label.as_deref(), read_name]),
            }
        })
        .collect();
    let available = listed
        .into_iter()
        .filter(|c| !chats.iter().any(|(id, _)| *id == c.id))
        .collect();
    Ok(Allowlist {
        available,
        error,
        selected,
    })
}
