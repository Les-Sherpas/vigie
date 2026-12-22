//! A model ref selects either the existing Mimic Messages route or an exact OMP Responses selector.

use serde_json::{Map, Value, json};
use vigie_core::Error;

use crate::config::PROVIDER;

/// The `:level` suffixes that Mimic's Messages API takes in `output_config.effort`.
const MIMIC_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// A nonempty `provider/model` ref. OMP resolves its full selector, including any effort suffix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target(Route);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Route {
    Mimic {
        model: String,
        effort: Option<String>,
    },
    Omp(String),
}

impl Target {
    /// Check the ref's syntax, not the current OMP catalog or credentials. Models with a literal colon in their
    /// ID are valid: OMP tries the literal ref before interpreting a final `:effort`.
    pub fn parse(setting: &str, model: &str) -> Result<Target, Error> {
        let invalid =
            || Error::refused(format!("{setting} is {model:?}: use a provider/model ref"));
        let (provider, id) = model.split_once('/').ok_or_else(invalid)?;
        if provider.is_empty()
            || provider.contains(':')
            || model.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(invalid());
        }
        if id.is_empty() {
            return Err(Error::refused(format!(
                "{setting} is {model:?}: it names no model after the provider"
            )));
        }
        if provider != PROVIDER {
            return Ok(Self(Route::Omp(model.to_owned())));
        }
        let (id, effort) = match id.split_once(':') {
            Some((_, level)) if !MIMIC_EFFORTS.contains(&level) => {
                return Err(Error::refused(format!(
                    "{setting} is {model:?}: its level {level:?} is not an effort the Messages API takes ({})",
                    MIMIC_EFFORTS.join(", ")
                )));
            }
            Some((id, level)) => (id, Some(level.to_owned())),
            None => (id, None),
        };
        if id.is_empty() {
            return Err(Error::refused(format!(
                "{setting} is {model:?}: it names no model after the provider"
            )));
        }
        Ok(Self(Route::Mimic {
            model: id.to_owned(),
            effort,
        }))
    }

    pub(crate) fn route(&self) -> &Route {
        &self.0
    }
}

pub(crate) fn messages_request(
    model: &str,
    effort: Option<&str>,
    max_tokens: u64,
    messages: &[Value],
    tools: &[Value],
) -> Value {
    let mut body = Map::from_iter([
        ("model".to_owned(), json!(model)),
        ("max_tokens".to_owned(), json!(max_tokens)),
        ("messages".to_owned(), json!(messages)),
    ]);
    if let Some(effort) = effort {
        body.insert("output_config".to_owned(), json!({"effort": effort}));
    }
    if !tools.is_empty() {
        body.insert("tools".to_owned(), json!(tools));
        body.insert("tool_choice".to_owned(), json!({"type": "auto"}));
    }
    Value::Object(body)
}

/// A setting's check when it is written. Availability is checked by the selected runtime when called.
pub fn check_model(setting: &str, model: &str) -> Result<(), Error> {
    Target::parse(setting, model).map(|_| ())
}
