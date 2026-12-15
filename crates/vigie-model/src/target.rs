//! A model ref resolved for the wire: `mimic/claude-sonnet-5-5:low` is the id Mimic takes and the effort its level names.

use serde_json::{Value, json};
use vigie_core::Error;

use crate::config::PROVIDER;

/// The `:level` suffixes that map to `output_config.effort`.
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// A model ref resolved for the wire: the id Mimic takes, the effort its `:level` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub model: String,
    pub effort: Option<String>,
}

impl Target {
    /// `mimic/claude-sonnet-5-5:low` → `claude-sonnet-5-5`, `low`; `mimic/auto` → `auto`, no effort. Another provider, an
    /// empty id or a level outside [`EFFORTS`] is refused, naming `setting`.
    pub fn parse(setting: &str, model: &str) -> Result<Target, Error> {
        let (base, level) = match model.split_once(':') {
            Some((base, level)) => (base, Some(level)),
            None => (model, None),
        };
        let Some(id) = base
            .strip_prefix(PROVIDER)
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            return Err(Error::refused(format!(
                "{setting} is {model:?}: Vigie calls its model through Mimic over HTTP, so only {PROVIDER}/ models are callable"
            )));
        };
        if id.is_empty() {
            return Err(Error::refused(format!(
                "{setting} is {model:?}: it names no model after the provider"
            )));
        }
        let effort = match level {
            None => None,
            Some(level) if EFFORTS.contains(&level) => Some(level.to_owned()),
            Some(level) => {
                return Err(Error::refused(format!(
                    "{setting} is {model:?}: its level {level:?} is not an effort the Messages API takes ({})",
                    EFFORTS.join(", ")
                )));
            }
        };
        Ok(Target {
            model: id.to_owned(),
            effort,
        })
    }

    /// One Messages request's body: the model, `max_tokens`, `messages`, and the effort as `output_config.effort` (none
    /// named, none sent).
    pub fn request(&self, max_tokens: u64, messages: &[Value]) -> Value {
        let mut body = json!({
            "model": self.model,
            "max_tokens": max_tokens,
            "messages": messages,
        });
        if let (Some(effort), Some(fields)) = (&self.effort, body.as_object_mut()) {
            fields.insert("output_config".to_owned(), json!({"effort": effort}));
        }
        body
    }
}

/// A setting's check when it is written: refuse what [`Target::parse`] could not call.
pub fn check_model(setting: &str, model: &str) -> Result<(), Error> {
    Target::parse(setting, model).map(|_| ())
}
