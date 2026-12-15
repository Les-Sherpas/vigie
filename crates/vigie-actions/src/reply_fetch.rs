//! The conversation a reply answers: the cited message and the ones before it, read through
//! the same clients the scout reads with. What the send needs from it (a Gmail thread and headers, a Slack thread
//! root) is kept on the result, so `reply_send` never reads twice.

use std::sync::Arc;
use vigie_core::json::js_number_of;

use serde_json::{Map, Value, json};
use vigie_core::Error;

use super::channels::mcp_error;
use super::chat::{imessage_rows, nullish_objects, nullish_str, number_value, required_str};
use vigie_channels::channels::config::clip;
use vigie_channels::channels::gmail_mcp::{self, gmail_server};
use vigie_channels::channels::slack_mcp::{SLACK_SERVER, Slack, read_thread, thread_root};
use vigie_channels::channels::time::utc_iso;
use vigie_channels::mcp::{McpOpener, McpSession};
use vigie_store::store::TodoSource;

/// Messages before the cited one the prompt gets.
const CONTEXT: usize = 10;

/// One message of a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub sender: String,
    pub text: String,
}

/// What a Gmail reply needs to land in the cited thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GmailThread {
    pub thread_id: String,
    pub to: String,
    pub subject: String,
    pub message_id: String,
    pub references: Option<String>,
}

/// Slack: the channel and the thread ts a reply posts into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackThread {
    pub channel: String,
    pub thread: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Conversation {
    /// Oldest first, the cited message last.
    pub lines: Vec<Line>,
    pub gmail: Option<GmailThread>,
    pub slack: Option<SlackThread>,
}

/// What a conversation read goes through; the MCP servers are `slack`, the Gmail accounts' (`google-workspace`,
/// `google-perso`), `whatsapp` and `imessage`.
#[derive(Clone)]
pub struct FetchDeps {
    pub mcp: Arc<dyn McpOpener>,
}

impl std::fmt::Debug for FetchDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FetchDeps").finish_non_exhaustive()
    }
}

/// Whether `query` lists the message `id`, and its thread when it does.
async fn listed(
    session: &dyn McpSession,
    query: &str,
    id: &str,
) -> Result<Option<gmail_mcp::Listed>, Error> {
    let page = gmail_mcp::search(session, query, 10, None).await?;
    Ok(page.messages.into_iter().find(|m| m.id == id))
}

/// The cited mail, and the thread a reply lands in: the content names no thread nor label, so the thread is what a
/// search by its `Message-ID` lists, and the message is the user's own when `in:sent` lists it too. A mail with no
/// `Message-ID` reads, with no thread to reply in.
async fn read_gmail(source: &TodoSource, deps: &FetchDeps) -> Result<Conversation, Error> {
    let account = if source.channel == "gmail-work" {
        "work"
    } else {
        "perso"
    };
    let session = deps
        .mcp
        .open(gmail_server(account))
        .await
        .map_err(|e| mcp_error(&e))?;
    let session = session.as_ref();
    let mail = gmail_mcp::read(session, std::slice::from_ref(&source.msg_id))
        .await?
        .pop()
        .ok_or_else(|| Error::internal(format!("{}: no message", gmail_mcp::READ)))?;
    let from = mail
        .header("from")
        .or(source.sender.as_deref())
        .unwrap_or("unknown sender");
    let text = mail.body.as_deref().unwrap_or_default();
    let subject = mail.header("subject").unwrap_or("");
    let shown = if subject.is_empty() {
        text.to_owned()
    } else {
        format!("Subject: {subject}\n\n{text}")
    };
    let message_id = mail.header("message-id");
    let mut gmail = None;
    if let Some(message_id) = message_id {
        let bare = message_id.trim_matches(['<', '>']);
        let query = format!("rfc822msgid:{bare}");
        if let Some(thread_id) = listed(session, &query, &source.msg_id)
            .await?
            .and_then(|m| m.thread_id)
        {
            let sent_by_me = listed(session, &format!("{query} in:sent"), &source.msg_id)
                .await?
                .is_some();
            gmail = Some(GmailThread {
                message_id: message_id.to_owned(),
                references: mail.header("references").map(str::to_owned),
                subject: subject.to_owned(),
                thread_id,
                // A message the user sent themselves (a commitment they made) is answered to whom they wrote, not to themselves.
                to: if sent_by_me {
                    mail.header("to").unwrap_or(from)
                } else {
                    mail.header("reply-to").unwrap_or(from)
                }
                .to_owned(),
            });
        }
    }
    Ok(Conversation {
        gmail,
        lines: vec![Line {
            sender: from.to_owned(),
            text: clip(Some(&shown)),
        }],
        slack: None,
    })
}

async fn read_slack(source: &TodoSource, deps: &FetchDeps) -> Result<Conversation, Error> {
    // `msg_id.indexOf(":")`, `slice(0, at)`, `slice(at + 1)`: with no colon, at is -1.
    let (channel, ts) = if let Some((channel, ts)) = source.msg_id.split_once(':') {
        (channel.to_owned(), ts.to_owned())
    } else {
        let mut head = source.msg_id.clone();
        head.pop();
        (head, source.msg_id.clone())
    };
    let thread = thread_root(source.permalink.as_deref(), &source.msg_id);
    let session = deps
        .mcp
        .open(SLACK_SERVER)
        .await
        .map_err(|e| mcp_error(&e))?;
    let read = read_thread(&Slack::unpaced(session), &channel, &thread).await?;
    let cited = js_number_of(&ts);
    let up_to: Vec<_> = read
        .iter()
        .filter(|message| js_number_of(&message.ts) <= cited)
        .collect();
    let mut lines = Vec::new();
    for message in up_to.iter().skip(up_to.len().saturating_sub(CONTEXT + 1)) {
        let named = match source.sender.as_deref() {
            Some(sender) if message.ts == ts && !sender.is_empty() => Some(sender),
            _ => None,
        };
        let sender = named
            .or(message.sender.as_deref())
            .or(message.user.as_deref())
            .unwrap_or("someone");
        lines.push(Line {
            sender: sender.to_owned(),
            text: clip(Some(&message.text)),
        });
    }
    Ok(Conversation {
        lines,
        gmail: None,
        slack: Some(SlackThread { channel, thread }),
    })
}

/// The lines of `items` (newest first, as the servers answer) up to and including the cited one, oldest first.
fn through_cited<T>(mut items: Vec<T>, cited: impl Fn(&T) -> bool) -> Vec<T> {
    items.reverse();
    if let Some(at) = items.iter().position(cited) {
        items.truncate(at + 1);
    }
    items
}

const WHATSAPP: &str = "whatsapp_messages_list";

async fn read_whatsapp(
    source: &TodoSource,
    chat: &str,
    deps: &FetchDeps,
) -> Result<Conversation, Error> {
    let Some(ts) = source.msg_ts else {
        return Ok(Conversation::default());
    };
    let mut args = Map::new();
    args.insert("before".to_owned(), number_value(ts + 2.0));
    args.insert("chat".to_owned(), json!(chat));
    args.insert("limit".to_owned(), json!(CONTEXT + 1));
    let session = deps.mcp.open("whatsapp").await.map_err(|e| mcp_error(&e))?;
    let out = session
        .call(WHATSAPP, &args)
        .await
        .map_err(|e| mcp_error(&e))?;
    let Some(Value::Object(page)) = out.first() else {
        return Err(Error::internal(format!(
            "{WHATSAPP}: the answer is not an object"
        )));
    };
    let mut items = Vec::new();
    for item in nullish_objects(WHATSAPP, page, "items")? {
        let id = required_str(WHATSAPP, item, "id")?;
        let Some(Value::Bool(from_me)) = item.get("from_me") else {
            return Err(Error::internal(format!(
                "{WHATSAPP}: from_me: expected a boolean"
            )));
        };
        let name = match item.get("sender") {
            None | Some(Value::Null) => None,
            Some(Value::Object(sender)) => match sender.get("name") {
                None => None,
                Some(Value::String(name)) => Some(name.as_str()),
                Some(_) => {
                    return Err(Error::internal(format!(
                        "{WHATSAPP}: name: expected a string"
                    )));
                }
            },
            Some(_) => {
                return Err(Error::internal(format!(
                    "{WHATSAPP}: sender: expected an object"
                )));
            }
        };
        let text =
            nullish_str(WHATSAPP, item, "text")?.or(nullish_str(WHATSAPP, item, "transcript")?);
        items.push((id, *from_me, name, text));
    }
    let lines = through_cited(items, |(id, ..)| *id == source.msg_id)
        .into_iter()
        .map(|(_, from_me, name, text)| Line {
            sender: if from_me {
                "The user".to_owned()
            } else {
                name.or(source.sender.as_deref())
                    .unwrap_or("them")
                    .to_owned()
            },
            text: clip(text),
        })
        .collect();
    Ok(Conversation {
        lines,
        ..Conversation::default()
    })
}

const IMESSAGE: &str = "imessage_history";

async fn read_imessage(
    source: &TodoSource,
    chat: &str,
    deps: &FetchDeps,
) -> Result<Conversation, Error> {
    let Some(ts) = source.msg_ts else {
        return Ok(Conversation::default());
    };
    let mut args = Map::new();
    args.insert("chat_id".to_owned(), number_value(js_number_of(chat)));
    args.insert("end".to_owned(), json!(utc_iso(ts + 2.0)));
    args.insert("limit".to_owned(), json!(CONTEXT + 1));
    let session = deps.mcp.open("imessage").await.map_err(|e| mcp_error(&e))?;
    let out = session
        .call(IMESSAGE, &args)
        .await
        .map_err(|e| mcp_error(&e))?;
    let mut rows = Vec::new();
    for row in imessage_rows(&out) {
        let guid = required_str(IMESSAGE, row, "guid")?;
        let from_me = match row.get("is_from_me") {
            None => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => {
                return Err(Error::internal(format!(
                    "{IMESSAGE}: is_from_me: expected a boolean"
                )));
            }
        };
        rows.push((guid, from_me, nullish_str(IMESSAGE, row, "text")?));
    }
    // Newest first, as imessage_history answers.
    let lines = through_cited(rows, |(guid, ..)| *guid == source.msg_id)
        .into_iter()
        .map(|(_, from_me, text)| Line {
            sender: if from_me {
                "The user".to_owned()
            } else {
                source.sender.as_deref().unwrap_or("them").to_owned()
            },
            text: clip(text),
        })
        .collect();
    Ok(Conversation {
        lines,
        ..Conversation::default()
    })
}

/// The conversation of `source`, `chat` being the WhatsApp/iMessage chat it was resolved to (`None` elsewhere).
/// Fails on a read failure; the caller drafts from the todo text instead and says so.
pub async fn read_conversation(
    source: &TodoSource,
    chat: Option<&str>,
    deps: &FetchDeps,
) -> Result<Conversation, Error> {
    match source.channel.as_str() {
        "gmail-work" | "gmail-perso" => read_gmail(source, deps).await,
        "slack" => read_slack(source, deps).await,
        "whatsapp" => match chat {
            None => Err(Error::internal(
                "no chat recorded for this WhatsApp message",
            )),
            Some(chat) => read_whatsapp(source, chat, deps).await,
        },
        "imessage" => match chat {
            None => Err(Error::internal(
                "no chat recorded for this iMessage message",
            )),
            Some(chat) => read_imessage(source, chat, deps).await,
        },
        other => Err(Error::internal(format!("channel {other} has no reader"))),
    }
}
