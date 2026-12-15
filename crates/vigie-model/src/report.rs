//! A calendar order's report: what the run answered, read as the order's outcome.

use serde_json::Value;
use vigie_core::json::js_trim;

use crate::json_reply;

/// What an order's run reports.
#[derive(Debug, Clone, PartialEq)]
pub enum Report {
    /// The order was carried out: the event's id, its link, and for a lookup the event as read.
    Done {
        event_id: Option<String>,
        link: Option<String>,
        event: Option<Value>,
    },
    Failed(String),
}

/// The run's report: `{"status": "done"|"error", "event_id"?, "link"?, "event"?, "detail"}`. Anything else fails the
/// order with what came back, so the user sees why and can send it again.
pub fn parse_report(text: &str) -> Report {
    let unread = |why: String| Report::Failed(format!("the run answered no report: {why}"));
    let reply = match json_reply(text) {
        Ok(reply) => reply,
        Err(e) => return unread(e.message().to_owned()),
    };
    let field = |name: &str| {
        reply
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|s| !s.is_empty())
    };
    match reply.get("status").and_then(Value::as_str) {
        Some("done") => Report::Done {
            event_id: field("event_id"),
            link: field("link"),
            event: reply.get("event").filter(|e| e.is_object()).cloned(),
        },
        Some("error") => Report::Failed(
            field("detail").unwrap_or_else(|| "the run reported an error".to_owned()),
        ),
        _ => unread(format!(
            "no status in {}",
            js_trim(text).chars().take(120).collect::<String>()
        )),
    }
}
