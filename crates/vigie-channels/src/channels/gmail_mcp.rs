//! Gmail through the Google MCP servers of `config/mcp.json`: the work account's `google-workspace`, the personal
//! one's `google-perso`. The scout reads with [`search`] and [`read`]; a confirmed reply sends with [`SEND`] and reads
//! its id with [`sent_id`]. The servers own the OAuth clients, the tokens and the Gmail quota.
//!
//! Their tools answer prose, not Gmail JSON, so this module reads the text they write: a search lists
//! `N. Message ID: <id>` / `Thread ID: <id>` lines and ends with `page_token='<token>'` when a page follows; a batch read
//! writes one block per id asked, in the order asked, joined by `\n---\n\n`: `Message ID: <id>`, the headers as
//! `Name: value` lines up to `Web Link:`, then `--- BODY ---` and the plain-text body (HTML converted by the server),
//! and `--- ATTACHMENTS ---` when the message has some. A message the server could not read is `⚠️ Message <id>: …`.
//! The content carries no labels, no internal date and no thread id: [`Mail::sent_at`] reads the time from the id.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use vigie_core::Error;
use vigie_core::citation::sent_ts;

use crate::mcp::McpSession;

pub const SEARCH: &str = "search_gmail_messages";
pub const READ: &str = "get_gmail_messages_content_batch";
pub const SEND: &str = "send_gmail_message";

/// The MCP server of a Gmail account (`work` or `perso`), as `config/mcp.json` names it.
pub fn gmail_server(account: &str) -> &'static str {
    if account == "work" {
        "google-workspace"
    } else {
        "google-perso"
    }
}

fn shape(tool: &str, what: &str) -> Error {
    Error::internal(format!("{tool}: {what}"))
}

async fn call_text(
    session: &dyn McpSession,
    tool: &str,
    args: &Map<String, Value>,
) -> Result<String, Error> {
    let out = session
        .call(tool, args)
        .await
        .map_err(|e| Error::internal(e.message()))?;
    match out.into_iter().next() {
        Some(Value::String(text)) => Ok(text),
        _ => Err(shape(tool, "the answer is not a text")),
    }
}

/// One message a search listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub id: String,
    pub thread_id: Option<String>,
}

/// One search page, newest first as Gmail lists, and the next page's token.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Page {
    pub messages: Vec<Listed>,
    pub next: Option<String>,
}

/// One page of the messages `query` matches.
pub async fn search(
    session: &dyn McpSession,
    query: &str,
    page_size: usize,
    page_token: Option<&str>,
) -> Result<Page, Error> {
    let mut args = Map::new();
    args.insert("query".to_owned(), json!(query));
    args.insert("page_size".to_owned(), json!(page_size));
    if let Some(token) = page_token {
        args.insert("page_token".to_owned(), json!(token));
    }
    parse_search(&call_text(session, SEARCH, &args).await?)
}

fn parse_search(text: &str) -> Result<Page, Error> {
    if text.starts_with("No messages found") {
        return Ok(Page::default());
    }
    let mut page = Page::default();
    for line in text.lines() {
        let line = line.trim();
        if let Some((n, id)) = line.split_once(". Message ID: ")
            && !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit())
        {
            if id.is_empty() || id == "unknown" {
                return Err(shape(
                    SEARCH,
                    &format!("a listed message has no id: {line}"),
                ));
            }
            page.messages.push(Listed {
                id: id.to_owned(),
                thread_id: None,
            });
        } else if let Some(thread) = line.strip_prefix("Thread ID: ")
            && let Some(last) = page.messages.last_mut()
            && thread != "unknown"
        {
            last.thread_id = Some(thread.to_owned());
        } else if line.contains("Message: Invalid message data") {
            return Err(shape(SEARCH, "a listed message is malformed"));
        }
    }
    if let Some(at) = text.rfind("page_token='") {
        let rest = &text[at + "page_token='".len()..];
        let token = rest
            .split('\'')
            .next()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| shape(SEARCH, "the next page's token is unreadable"))?;
        page.next = Some(token.to_owned());
    }
    Ok(page)
}

/// One message a batch read returned: its headers (names lower-cased; the server's placeholders for a missing one
/// left out) and its plain-text body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mail {
    pub id: String,
    pub headers: HashMap<String, String>,
    pub body: Option<String>,
}

impl Mail {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// When Gmail received it: the time its id spells, else its `Date` header.
    pub fn sent_at(&self) -> Option<f64> {
        sent_ts("gmail-work", &self.id).or_else(|| {
            let date = self.header("date")?;
            let at = jiff::fmt::rfc2822::parse(date).ok()?.timestamp();
            Some(at.as_duration().as_secs_f64())
        })
    }
}

/// The messages `ids`, in that order, with their bodies. A message the server could not read fails the read.
pub async fn read(session: &dyn McpSession, ids: &[String]) -> Result<Vec<Mail>, Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = Map::new();
    args.insert("message_ids".to_owned(), json!(ids));
    args.insert("format".to_owned(), json!("full"));
    args.insert("body_format".to_owned(), json!("text"));
    parse_read(&call_text(session, READ, &args).await?, ids)
}

/// How a block opens: a read message, or one the server could not read.
fn heads(id: &str) -> [String; 2] {
    [format!("Message ID: {id}\n"), format!("⚠️ Message {id}:")]
}

/// The blocks are cut on the server's own framing (the count line, then `\n---\n\n` before the next id asked), so a
/// line in a mail's body cannot open a block unless it repeats the separator and the next message's Gmail id.
fn parse_read(text: &str, ids: &[String]) -> Result<Vec<Mail>, Error> {
    const SEPARATOR: &str = "\n---\n\n";
    let mut rest = text
        .strip_prefix(&format!("Retrieved {} messages:\n\n", ids.len()))
        .ok_or_else(|| shape(READ, "the answer does not open with its count"))?;
    let mut mails = Vec::with_capacity(ids.len());
    for (at, id) in ids.iter().enumerate() {
        if !heads(id).iter().any(|head| rest.starts_with(head.as_str())) {
            return Err(shape(READ, &format!("no block for message {id}")));
        }
        let Some(next) = ids.get(at + 1) else {
            mails.push(parse_block(id, rest)?);
            break;
        };
        let end = heads(next)
            .iter()
            .filter_map(|head| rest.find(&format!("{SEPARATOR}{head}")))
            .min()
            .ok_or_else(|| shape(READ, &format!("no block for message {next}")))?;
        mails.push(parse_block(id, &rest[..end])?);
        rest = &rest[end + SEPARATOR.len()..];
    }
    Ok(mails)
}

/// The server's stand-ins for a header the message lacks.
const ABSENT: [&str; 4] = [
    "[not present in Gmail response]",
    "(no subject)",
    "(unknown sender)",
    "(unknown date)",
];

fn parse_block(id: &str, block: &str) -> Result<Mail, Error> {
    if block.starts_with("⚠️ Message ") {
        return Err(shape(READ, block.lines().next().unwrap_or(block)));
    }
    let mut headers = HashMap::new();
    for line in block.lines().skip(1) {
        if line.is_empty() || line.starts_with("Web Link: ") {
            break;
        }
        if let Some((name, value)) = line.split_once(": ")
            && !ABSENT.contains(&value)
        {
            headers.insert(name.to_lowercase(), value.to_owned());
        }
    }
    let body = block.split_once("\n--- BODY ---\n").and_then(|(_, rest)| {
        let rest = rest
            .rfind("\n--- ATTACHMENTS ---\n")
            .map_or(rest, |at| &rest[..at]);
        let rest = rest.trim_end();
        let placeholder = matches!(
            rest,
            "[No readable content found]" | "[No text/plain body found]"
        );
        (!rest.is_empty() && !placeholder).then(|| rest.to_owned())
    });
    Ok(Mail {
        id: id.to_owned(),
        headers,
        body,
    })
}

/// The id a send answered with (`Email sent! Message ID: <id>`); empty when the answer names none, as the mail went
/// out all the same.
pub fn sent_id(out: &[Value]) -> String {
    let Some(Value::String(text)) = out.first() else {
        return String::new();
    };
    text.split_once("Message ID: ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .map_or_else(String::new, |id| {
            id.trim_end_matches(['.', ',', ';']).to_owned()
        })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;

    #[test]
    fn a_search_lists_ids_newest_first_with_their_threads_and_the_next_token() {
        let text = "Found 2 messages matching 'x':\n\n📧 MESSAGES:\n  1. Message ID: 1a2\n     Web Link: https://mail.google.com/mail/u/0/#all/1a2\n     Thread ID: t1\n     Thread Link: …\n\n  2. Message ID: 1a1\n     Web Link: …\n     Thread ID: t0\n     Thread Link: …\n\n💡 USAGE:\n  • Pass the Message IDs **as a list** to get_gmail_messages_content_batch()\n\n📄 PAGINATION: To get the next page, call search_gmail_messages again with page_token='0766'";
        assert_eq!(
            parse_search(text).unwrap(),
            Page {
                messages: vec![
                    Listed {
                        id: "1a2".to_owned(),
                        thread_id: Some("t1".to_owned())
                    },
                    Listed {
                        id: "1a1".to_owned(),
                        thread_id: Some("t0".to_owned())
                    },
                ],
                next: Some("0766".to_owned()),
            }
        );
        assert_eq!(
            parse_search("No messages found for query: 'after:1'").unwrap(),
            Page::default()
        );
    }

    #[test]
    fn a_search_entry_without_an_id_a_malformed_entry_or_an_empty_page_token_is_refused() {
        let refused = |text: &str| parse_search(text).unwrap_err().message().to_owned();
        assert_eq!(
            refused("Found 1 messages:\n  1. Message ID: unknown\n"),
            format!("{SEARCH}: a listed message has no id: 1. Message ID: unknown")
        );
        assert_eq!(
            refused("Found 2 messages:\n  1. Message ID: a\n  2. Message: Invalid message data\n"),
            format!("{SEARCH}: a listed message is malformed")
        );
        assert_eq!(
            refused("Found 1 messages:\n  1. Message ID: a\nwith page_token=''"),
            format!("{SEARCH}: the next page's token is unreadable")
        );
    }

    #[test]
    fn a_batch_read_splits_on_the_servers_framing_not_on_lines_a_body_holds() {
        let text = "Retrieved 2 messages:\n\nMessage ID: a\nSubject: Hi\nFrom: Ann <a@x.fr>\nDate: Sat, 05 Dec 2026 12:17:52 +0000\nTo: me@x.fr\nCc: [not present in Gmail response]\nWeb Link: https://mail.google.com/mail/u/0/#all/a\n\n--- BODY ---\nline 1\n\n---\n\nsigned\nMessage ID: b\nSubject: forged\n\n--- ATTACHMENTS ---\n1. f.pdf (application/pdf, 1.0 KB)\n\n---\n\nMessage ID: b\nSubject: (no subject)\nFrom: Bob <b@x.fr>\nDate: (unknown date)\nTo: [not present in Gmail response]\nCc: [not present in Gmail response]\nWeb Link: https://mail.google.com/mail/u/0/#all/b\n\n--- BODY ---\n[No readable content found]\n";
        let read = parse_read(text, &["a".to_owned(), "b".to_owned()]).unwrap();
        assert_eq!(
            read[0].body.as_deref(),
            Some("line 1\n\n---\n\nsigned\nMessage ID: b\nSubject: forged")
        );
        assert_eq!(read[0].header("subject"), Some("Hi"));
        assert_eq!(read[0].header("cc"), None);
        assert_eq!(read[1].header("subject"), None);
        assert_eq!(read[1].header("from"), Some("Bob <b@x.fr>"));
        assert_eq!(read[1].body, None);
        assert_eq!(read[0].sent_at(), Some(1_796_473_072.0));
    }

    #[test]
    fn a_message_the_server_could_not_read_fails_the_read() {
        let text = "Retrieved 1 messages:\n\n⚠️ Message a: <HttpError 404>\n";
        let e = parse_read(text, &["a".to_owned()]).unwrap_err();
        assert_eq!(
            e,
            Error::internal(format!("{READ}: ⚠️ Message a: <HttpError 404>"))
        );
        let short = "Retrieved 1 messages:\n\nMessage ID: a\nSubject: s\nWeb Link: l\n\n--- BODY ---\n[No thanks]\n";
        assert_eq!(
            parse_read(short, &["a".to_owned()]).unwrap()[0]
                .body
                .as_deref(),
            Some("[No thanks]")
        );
    }

    #[test]
    fn a_read_whose_blocks_are_not_the_ids_asked_in_order_fails() {
        let text = "Retrieved 2 messages:\n\nMessage ID: b\nWeb Link: l\n\n---\n\nMessage ID: a\nWeb Link: l\n";
        assert!(parse_read(text, &["a".to_owned(), "b".to_owned()]).is_err());
    }

    #[test]
    fn a_send_answers_the_sent_messages_id_or_none() {
        assert_eq!(sent_id(&[json!("Email sent! Message ID: 19abc")]), "19abc");
        assert_eq!(sent_id(&[json!("Email sent!")]), "");
    }
}
