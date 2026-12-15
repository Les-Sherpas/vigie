//! Sending one confirmed reply on the channel its message came from. Only
//! `vigie todo reply-decide --decision yes` reaches this: the scout never sends, and the drafting model never holds
//! a send tool it may run. A channel Vigie can't send on answers [`SendResult::Copied`] with the reason, and the
//! panel puts the body on the clipboard instead.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use vigie_core::Error;
use vigie_core::json::{js_number_of, js_string, stringify};

use super::channels::mcp_error;
use super::chat::number_value;
use super::reply_fetch::{Conversation, GmailThread};
use vigie_channels::channels::gmail_mcp::{self, gmail_server};
use vigie_channels::channels::slack_mcp::{SLACK_SERVER, Slack, send as slack_send};
use vigie_channels::mcp::McpOpener;
use vigie_store::store::TodoSource;

/// What a send goes through; the MCP servers are `slack`, the Gmail accounts' (`google-workspace`, `google-perso`),
/// `whatsapp` and `imessage`.
#[derive(Clone)]
pub struct SendDeps {
    pub mcp: Arc<dyn McpOpener>,
}

impl std::fmt::Debug for SendDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SendDeps").finish_non_exhaustive()
    }
}

/// What a send is told of the reply's message.
#[derive(Debug, Clone, Copy)]
pub struct SendTarget<'a> {
    pub source: &'a TodoSource,
    /// The WhatsApp/iMessage chat, resolved; `None` elsewhere or when it couldn't be.
    pub chat: Option<&'a str>,
    /// What `read_conversation` found; `None` when the message couldn't be read.
    pub conversation: Option<&'a Conversation>,
    /// Why `read_conversation` could not read the message; `None` when it read it.
    pub read_error: Option<&'a str>,
}

/// TS's `{sent_id}` or `{copied}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendResult {
    Sent(String),
    Copied(String),
}

/// `value.replace(/[\r\n]+/gu, " ")`.
fn one_line(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut in_break = false;
    for c in value.chars() {
        if c == '\r' || c == '\n' {
            if !in_break {
                out.push(' ');
            }
            in_break = true;
        } else {
            out.push(c);
            in_break = false;
        }
    }
    out
}

/// The `send_gmail_message` arguments of a reply in the cited thread: plain text, no signature (the reply is the
/// drafted text alone), threaded on the cited message.
pub fn gmail_args(thread: &GmailThread, body: &str) -> Map<String, Value> {
    let replied = thread
        .subject
        .get(..3)
        .is_some_and(|head| head.eq_ignore_ascii_case("re:"));
    let subject = if replied {
        thread.subject.clone()
    } else {
        format!("Re: {}", thread.subject)
    };
    let references: Vec<&str> = [thread.references.as_deref(), Some(&thread.message_id)]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect();
    args([
        ("body", json!(body)),
        ("body_format", json!("plain")),
        ("in_reply_to", json!(thread.message_id)),
        ("include_signature", json!(false)),
        ("references", json!(references.join(" "))),
        ("subject", json!(one_line(&subject))),
        ("thread_id", json!(thread.thread_id)),
        ("to", json!(one_line(&thread.to))),
    ])
}

/// The id a WhatsApp/iMessage send answered with, whatever key the server used; empty when it named none. An answer
/// that is only prose, no object, is the server's refusal: those servers answer JSON.
fn tool_id(reply: &[Value]) -> Result<String, Error> {
    for item in reply {
        let Value::Object(o) = item else { continue };
        let failed = matches!(o.get("error"), Some(Value::String(_)))
            || o.get("isError") == Some(&Value::Bool(true));
        if failed {
            return Err(Error::internal(match o.get("error") {
                None | Some(Value::Null) => stringify(item),
                Some(error) => js_string(Some(error)),
            }));
        }
        for key in ["id", "message_id", "messageId", "guid"] {
            if let Some(found @ (Value::String(_) | Value::Number(_))) = o.get(key) {
                return Ok(js_string(Some(found)));
            }
        }
    }
    let only_prose = reply.iter().all(Value::is_string);
    match reply.first() {
        Some(Value::String(prose)) if only_prose => Err(Error::internal(prose.clone())),
        _ => Ok(String::new()),
    }
}

fn args<const N: usize>(pairs: [(&str, Value); N]) -> Map<String, Value> {
    pairs
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
}

/// Send `body` as the reply to `target`'s message on its own channel.
pub async fn send(
    target: &SendTarget<'_>,
    body: &str,
    deps: &SendDeps,
) -> Result<SendResult, Error> {
    let SendTarget {
        source,
        chat,
        conversation,
        read_error,
    } = *target;
    let why = read_error.map_or_else(String::new, |e| format!(" ({e})"));
    let channel = source.channel.as_str();
    match channel {
        "gmail-work" | "gmail-perso" => {
            let account = if channel == "gmail-work" {
                "work"
            } else {
                "perso"
            };
            let Some(thread) = conversation.and_then(|c| c.gmail.as_ref()) else {
                return Ok(SendResult::Copied(format!(
                    "{channel}: the cited message could not be read{why}, so no thread to reply in"
                )));
            };
            let session = deps
                .mcp
                .open(gmail_server(account))
                .await
                .map_err(|e| mcp_error(&e))?;
            let reply = session
                .call(gmail_mcp::SEND, &gmail_args(thread, body))
                .await
                .map_err(|e| mcp_error(&e))?;
            Ok(SendResult::Sent(gmail_mcp::sent_id(&reply)))
        }
        "slack" => {
            let Some(slack) = conversation.and_then(|c| c.slack.as_ref()) else {
                return Ok(SendResult::Copied(format!(
                    "slack: the cited thread could not be read{why}"
                )));
            };
            let session = deps
                .mcp
                .open(SLACK_SERVER)
                .await
                .map_err(|e| mcp_error(&e))?;
            let ts = slack_send(
                &Slack::unpaced(session),
                &slack.channel,
                &slack.thread,
                body,
            )
            .await?;
            Ok(SendResult::Sent(format!("{}:{ts}", slack.channel)))
        }
        "whatsapp" => {
            let Some(chat) = chat else {
                return Ok(SendResult::Copied(
                    "no chat for this whatsapp message".to_owned(),
                ));
            };
            let session = deps.mcp.open("whatsapp").await.map_err(|e| mcp_error(&e))?;
            let reply = session
                .call(
                    "whatsapp_send_text",
                    &args([
                        ("chat", json!(chat)),
                        ("reply_to", json!(source.msg_id)),
                        ("text", json!(body)),
                    ]),
                )
                .await
                .map_err(|e| mcp_error(&e))?;
            Ok(SendResult::Sent(tool_id(&reply)?))
        }
        "imessage" => {
            let Some(chat) = chat else {
                return Ok(SendResult::Copied(
                    "no chat for this imessage message".to_owned(),
                ));
            };
            let session = deps.mcp.open("imessage").await.map_err(|e| mcp_error(&e))?;
            let reply = session
                .call(
                    "imessage_send",
                    &args([
                        ("chat_id", number_value(js_number_of(chat))),
                        ("text", json!(body)),
                    ]),
                )
                .await
                .map_err(|e| mcp_error(&e))?;
            Ok(SendResult::Sent(tool_id(&reply)?))
        }
        other => Ok(SendResult::Copied(format!("{other} has no send path"))),
    }
}
