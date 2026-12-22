//! The calendar tool loop (spec §1.8): one MCP session to the follow-up's calendar server, its `get_events` and
//! `manage_event` offered to the selected model, at most [`MAX_TURNS`] model turns inside one deadline, and the
//! final text read as the order's [`Report`].

use std::time::Duration;

use serde_json::{Map, Value, json};
use vigie_channels::mcp::{McpFailure, McpOpener, McpSession};

use crate::client::ModelClient;
use crate::conversation::{ToolCall, Turn};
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
    model: &'a ModelClient,
    mcp: &'a dyn McpOpener,
    target: &'a Target,
    server: &'a str,
    prompt: &'a str,
    timeout: Duration,
}

impl<'a> CalendarOrder<'a> {
    pub fn new(
        model: &'a ModelClient,
        mcp: &'a dyn McpOpener,
        target: &'a Target,
        server: &'a str,
        prompt: &'a str,
    ) -> CalendarOrder<'a> {
        CalendarOrder {
            model,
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

    /// Run the order. Every failure is the report's: a missing tool, model error or exhaustion of turns or time.
    pub async fn run(&self) -> Report {
        let clock = self.model.clock();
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
        let mut history = vec![json!({"role": "user", "content": self.prompt})];
        for turn in 1..=MAX_TURNS {
            if left().is_zero() {
                return Report::Failed(OUT_OF_TIME.to_owned());
            }
            let answer = match self
                .model
                .calendar_turn(self.target, &history, &tools, left())
                .await
            {
                Ok(Turn::Text(text)) => return parse_report(&text),
                Ok(Turn::Tools(answer)) => answer,
                Err(_) if clock.monotonic() >= deadline => {
                    return Report::Failed(OUT_OF_TIME.to_owned());
                }
                Err(e) => return Report::Failed(e.message().to_owned()),
            };
            if turn == MAX_TURNS {
                break;
            }
            let mut results = Vec::with_capacity(answer.calls.len());
            for call in &answer.calls {
                match tokio::time::timeout(left(), Self::execute(session.as_ref(), call)).await {
                    Ok(result) => results.push(result),
                    Err(_) => return Report::Failed(OUT_OF_TIME.to_owned()),
                }
            }
            answer.resume(&mut history, results);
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

    /// Only these calendar functions can reach MCP, regardless of what the model answers.
    async fn execute(session: &dyn McpSession, call: &ToolCall) -> Result<String, String> {
        if !ALLOWED_TOOLS.contains(&call.name.as_str()) {
            return Err("tool not allowed".to_owned());
        }
        session
            .call(&call.name, &call.args)
            .await
            .map(|contents| contents_text(&contents))
            .map_err(|e| e.message().to_owned())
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
