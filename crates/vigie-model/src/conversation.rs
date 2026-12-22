//! Messages and Responses wire formats for the model's turn and the replay of calendar tool results.

use serde_json::{Map, Value, json};
use vigie_core::Error;

use crate::calendar::TOOL_RESULT_MAX;
use crate::client::{check_stop, text_of};
use crate::reply::model_failed;

#[derive(Debug)]
pub(crate) enum Turn {
    Text(String),
    Tools(ToolTurn),
}

#[derive(Debug)]
pub(crate) struct ToolCall {
    pub name: String,
    pub args: Map<String, Value>,
    id: Value,
}

#[derive(Debug)]
pub(crate) struct ToolTurn {
    pub calls: Vec<ToolCall>,
    replay: Replay,
}

#[derive(Debug)]
enum Replay {
    Messages(Vec<Value>),
    Responses(Vec<Value>),
}

impl ToolTurn {
    pub fn resume(self, history: &mut Vec<Value>, results: Vec<Result<String, String>>) {
        let outputs = self.calls.into_iter().zip(results);
        match self.replay {
            Replay::Messages(content) => {
                let results: Vec<_> = outputs.map(|(call, result)| match result {
                    Ok(text) => json!({
                        "type": "tool_result", "tool_use_id": call.id, "content": clip(text.chars()),
                    }),
                    Err(text) => json!({
                        "type": "tool_result", "tool_use_id": call.id, "content": clip(text.chars()), "is_error": true,
                    }),
                }).collect();
                history.push(json!({"role": "assistant", "content": content}));
                history.push(json!({"role": "user", "content": results}));
            }
            Replay::Responses(items) => {
                history.extend(items);
                history.extend(outputs.map(|(call, result)| {
                    let output = match result {
                        Ok(text) => clip(text.chars()),
                        Err(text) => clip("Tool error: ".chars().chain(text.chars())),
                    };
                    json!({"type": "function_call_output", "call_id": call.id, "output": output})
                }));
            }
        }
    }
}

fn clip(chars: impl Iterator<Item = char>) -> String {
    chars.take(TOOL_RESULT_MAX).collect()
}

pub(crate) fn mimic_turn(mut answer: Value, max_tokens: u64) -> Result<Turn, Error> {
    check_stop(&answer, max_tokens)?;
    match answer.get("stop_reason").and_then(Value::as_str) {
        Some("end_turn") => Ok(Turn::Text(text_of(&answer))),
        Some("tool_use") => {
            let content = take_array(&mut answer, "content").unwrap_or_default();
            let calls = content
                .iter()
                .filter(|item| field_str(item, "type") == Some("tool_use"))
                .map(|item| ToolCall {
                    name: field_str(item, "name").unwrap_or_default().to_owned(),
                    args: item
                        .get("input")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default(),
                    id: item.get("id").cloned().unwrap_or(Value::Null),
                })
                .collect();
            Ok(Turn::Tools(ToolTurn {
                calls,
                replay: Replay::Messages(content),
            }))
        }
        other => Err(model_failed(format!(
            "Mimic's model stopped without a report (stop_reason {})",
            other.unwrap_or("none")
        ))),
    }
}

pub(crate) fn responses_request(
    model: &str,
    max_tokens: u64,
    input: &[Value],
    tools: &[Value],
) -> Value {
    let mut body = Map::from_iter([
        ("model".to_owned(), json!(model)),
        ("input".to_owned(), json!(input)),
        ("max_output_tokens".to_owned(), json!(max_tokens)),
    ]);
    if !tools.is_empty() {
        body.insert(
            "tools".to_owned(),
            Value::Array(tools.iter().map(responses_tool).collect()),
        );
        body.insert("tool_choice".to_owned(), json!("auto"));
    }
    Value::Object(body)
}

fn responses_tool(tool: &Value) -> Value {
    let mut function = Map::from_iter([
        ("type".to_owned(), json!("function")),
        (
            "name".to_owned(),
            tool.get("name").cloned().unwrap_or(Value::Null),
        ),
        (
            "parameters".to_owned(),
            tool.get("input_schema").cloned().unwrap_or(Value::Null),
        ),
        ("strict".to_owned(), Value::Bool(false)),
    ]);
    if let Some(description) = tool.get("description") {
        function.insert("description".to_owned(), description.clone());
    }
    Value::Object(function)
}

pub(crate) fn responses_turn(mut answer: Value, max_tokens: u64) -> Result<Turn, Error> {
    let reason = answer
        .get("incomplete_details")
        .and_then(|details| field_str(details, "reason"));
    match field_str(&answer, "status") {
        Some("completed") => {}
        Some("incomplete") if reason == Some("max_output_tokens") => {
            return Err(model_failed(format!(
                "OMP's model ran out of tokens (max_output_tokens {max_tokens})"
            )));
        }
        Some("incomplete") if reason == Some("content_filter") => {
            return Err(model_failed(
                "OMP's model refused to answer (content_filter)".to_owned(),
            ));
        }
        Some("failed") => {
            let why = answer
                .get("error")
                .and_then(|error| field_str(error, "message"))
                .unwrap_or("no reason given");
            return Err(model_failed(format!("OMP's model failed: {why}")));
        }
        status => {
            return Err(model_failed(format!(
                "OMP's model did not complete its response (status {})",
                status.unwrap_or("none")
            )));
        }
    }
    let items = take_array(&mut answer, "output")
        .ok_or_else(|| model_failed("OMP answered no output".to_owned()))?;
    let mut text = String::new();
    let mut calls = Vec::new();
    for item in &items {
        match field_str(item, "type") {
            Some("function_call") => calls.push(responses_call(item)?),
            Some("message") => {
                for block in item
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    match field_str(block, "type") {
                        Some("refusal") => {
                            return Err(model_failed("OMP's model refused to answer".to_owned()));
                        }
                        Some("output_text") => {
                            text.push_str(field_str(block, "text").unwrap_or_default());
                        }
                        _ => {}
                    }
                }
            }
            Some("reasoning") => {}
            _ => {
                return Err(model_failed(
                    "OMP returned an unsupported output item".to_owned(),
                ));
            }
        }
    }
    if calls.is_empty() {
        Ok(Turn::Text(text))
    } else {
        // Replaying the wire items retains reasoning, message phase and the provider's function call signature.
        Ok(Turn::Tools(ToolTurn {
            calls,
            replay: Replay::Responses(items),
        }))
    }
}

fn responses_call(item: &Value) -> Result<ToolCall, Error> {
    let invalid = || model_failed("OMP returned a malformed function call".to_owned());
    let id = field_str(item, "call_id")
        .filter(|id| !id.is_empty())
        .ok_or_else(invalid)?;
    let name = field_str(item, "name")
        .filter(|name| !name.is_empty())
        .ok_or_else(invalid)?;
    let args = field_str(item, "arguments").ok_or_else(invalid)?;
    Ok(ToolCall {
        name: name.to_owned(),
        args: serde_json::from_str(args).map_err(|_| invalid())?,
        id: json!(id),
    })
}

fn field_str<'a>(item: &'a Value, field: &str) -> Option<&'a str> {
    item.get(field).and_then(Value::as_str)
}

fn take_array(answer: &mut Value, field: &str) -> Option<Vec<Value>> {
    match answer.as_object_mut()?.remove(field)? {
        Value::Array(items) => Some(items),
        _ => None,
    }
}
