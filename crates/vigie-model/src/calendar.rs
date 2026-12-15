//! The calendar tool loop (spec §1.8): one MCP session to the follow-up's calendar server, its `get_events` and
//! `manage_event` offered to the model as Messages tools, at most [`MAX_TURNS`] model turns inside one deadline, and the
//! final text read as the order's [`Report`].

use std::time::Duration;

use serde_json::{Map, Value, json};
use vigie_channels::mcp::{McpFailure, McpOpener, McpSession};

use crate::client::{CALENDAR_TURN_MAX_TOKENS, MimicClient, check_stop, text_of};
use crate::report::{Report, parse_report};
use crate::target::Target;

/// The only tools of the server the model may call.
pub const ALLOWED_TOOLS: [&str; 2] = ["get_events", "manage_event"];
/// The most model turns one order takes.
pub const MAX_TURNS: usize = 12;
/// The whole loop's deadline.
pub const ORDER_TIMEOUT: Duration = Duration::from_secs(300);
/// The most of a tool's answer the model is shown, in characters.
pub const TOOL_RESULT_MAX: usize = 20_000;

const OUT_OF_TIME: &str = "the order ran out of time";
const OUT_OF_TURNS: &str = "the order ran out of turns";

/// One calendar order: `prompt` (the rendered `calendar-order`) run by `target` against the tools of MCP `server`.
#[derive(Debug)]
pub struct CalendarOrder<'a> {
    mimic: &'a MimicClient,
    mcp: &'a dyn McpOpener,
    target: &'a Target,
    server: &'a str,
    prompt: &'a str,
    timeout: Duration,
}

impl<'a> CalendarOrder<'a> {
    pub fn new(
        mimic: &'a MimicClient,
        mcp: &'a dyn McpOpener,
        target: &'a Target,
        server: &'a str,
        prompt: &'a str,
    ) -> CalendarOrder<'a> {
        CalendarOrder {
            mimic,
            mcp,
            target,
            server,
            prompt,
            timeout: ORDER_TIMEOUT,
        }
    }

    /// This order under another deadline than [`ORDER_TIMEOUT`].
    #[must_use]
    pub fn within(mut self, timeout: Duration) -> CalendarOrder<'a> {
        self.timeout = timeout;
        self
    }

    /// Run the order. Every failure is the report's: the server offers no tool, Mimic's error, out of turns or time.
    pub async fn run(&self) -> Report {
        let clock = self.mimic.clock();
        let deadline = clock.monotonic().saturating_add(self.timeout);
        let left = || deadline.saturating_sub(clock.monotonic());
        let session = match tokio::time::timeout(left(), self.open()).await {
            Ok(Ok(session)) => session,
            Ok(Err(failure)) => return Report::Failed(failure),
            Err(_) => return Report::Failed(OUT_OF_TIME.to_owned()),
        };
        let tools = match tokio::time::timeout(left(), self.offered(session.as_ref())).await {
            Ok(Ok(tools)) => tools,
            Ok(Err(failure)) => return Report::Failed(failure),
            Err(_) => return Report::Failed(OUT_OF_TIME.to_owned()),
        };
        let mut messages = vec![json!({"role": "user", "content": self.prompt})];
        for turn in 1..=MAX_TURNS {
            if left().is_zero() {
                return Report::Failed(OUT_OF_TIME.to_owned());
            }
            let mut request = self.target.request(CALENDAR_TURN_MAX_TOKENS, &messages);
            if let Some(fields) = request.as_object_mut() {
                fields.insert("tools".to_owned(), Value::Array(tools.clone()));
                fields.insert("tool_choice".to_owned(), json!({"type": "auto"}));
            }
            let answer = match self.mimic.message(&request, left()).await {
                Ok(answer) => answer,
                Err(_) if clock.monotonic() >= deadline => {
                    return Report::Failed(OUT_OF_TIME.to_owned());
                }
                Err(e) => return Report::Failed(e.message().to_owned()),
            };
            if let Err(e) = check_stop(&answer, CALENDAR_TURN_MAX_TOKENS) {
                return Report::Failed(e.message().to_owned());
            }
            match answer.get("stop_reason").and_then(Value::as_str) {
                Some("tool_use") => {}
                Some("end_turn") => return parse_report(&text_of(&answer)),
                other => {
                    return Report::Failed(format!(
                        "Mimic's model stopped without a report (stop_reason {})",
                        other.unwrap_or("none")
                    ));
                }
            }
            if turn == MAX_TURNS {
                break;
            }
            let calls: Vec<&Value> = answer
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
                .collect();
            let mut results = Vec::with_capacity(calls.len());
            for call in calls {
                match tokio::time::timeout(left(), self.execute(session.as_ref(), call)).await {
                    Ok(result) => results.push(result),
                    Err(_) => return Report::Failed(OUT_OF_TIME.to_owned()),
                }
            }
            messages.push(json!({
                "role": "assistant",
                "content": answer.get("content").cloned().unwrap_or_else(|| json!([])),
            }));
            messages.push(json!({"role": "user", "content": results}));
        }
        Report::Failed(OUT_OF_TURNS.to_owned())
    }

    async fn open(&self) -> Result<std::sync::Arc<dyn McpSession>, String> {
        self.mcp
            .open(self.server)
            .await
            .map_err(|e| e.message().to_owned())
    }

    /// The server's `get_events` and `manage_event` as Messages tools, `input_schema` the MCP `inputSchema`.
    async fn offered(&self, session: &dyn McpSession) -> Result<Vec<Value>, String> {
        let listed = session
            .tools()
            .await
            .map_err(|e: McpFailure| e.message().to_owned())?;
        ALLOWED_TOOLS
            .iter()
            .map(|name| {
                let tool = listed
                    .iter()
                    .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
                    .ok_or_else(|| format!("{} offers no {name}", self.server))?;
                let mut offered = Map::new();
                offered.insert("name".to_owned(), json!(name));
                if let Some(description) = tool.get("description").and_then(Value::as_str) {
                    offered.insert("description".to_owned(), json!(description));
                }
                offered.insert(
                    "input_schema".to_owned(),
                    tool.get("inputSchema")
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object"})),
                );
                Ok(Value::Object(offered))
            })
            .collect()
    }

    /// One `tool_use` block run, its `tool_result`: a tool outside [`ALLOWED_TOOLS`] is refused, a failure is the
    /// result's `is_error` text.
    async fn execute(&self, session: &dyn McpSession, call: &Value) -> Value {
        let id = call.get("id").cloned().unwrap_or(Value::Null);
        let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
        let outcome = if ALLOWED_TOOLS.contains(&name) {
            let args = call
                .get("input")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            session
                .call(name, &args)
                .await
                .map(|contents| contents_text(&contents))
                .map_err(|e| e.message().to_owned())
        } else {
            Err("tool not allowed".to_owned())
        };
        match outcome {
            Ok(text) => json!({"type": "tool_result", "tool_use_id": id, "content": clip(&text)}),
            Err(text) => json!({
                "type": "tool_result",
                "tool_use_id": id,
                "content": clip(&text),
                "is_error": true,
            }),
        }
    }
}

/// A tool's contents as text: a prose content as it is, any other as its JSON, one per line.
fn contents_text(contents: &[Value]) -> String {
    contents
        .iter()
        .map(|content| match content {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `text` cut to [`TOOL_RESULT_MAX`] characters.
fn clip(text: &str) -> String {
    text.chars().take(TOOL_RESULT_MAX).collect()
}
