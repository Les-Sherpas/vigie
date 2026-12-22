//! Route each model call to direct Mimic Messages or the exact OMP Responses gateway, within the caller's deadline.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use vigie_core::config::Config;
use vigie_core::http::{HttpClient, HttpFailure, JSON_CONTENT_TYPE};
use vigie_core::{Clock, ConfigDir, Env, Error, StateDir};

use crate::config::{self, MimicConfig};
use crate::conversation::{Turn, mimic_turn, responses_request, responses_turn};
use crate::error::MimicError;
use crate::omp::OmpClient;
use crate::reply::{json_reply, model_failed};
use crate::target::{Route, Target, messages_request};

pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// The scan judge's room for its answer and the thinking before it.
pub const JUDGE_MAX_TOKENS: u64 = 32_000;
/// Decision, refusal, done-note and reply drafts.
pub const DRAFT_MAX_TOKENS: u64 = 8_000;
/// A commitment's acknowledgement.
pub const ACK_MAX_TOKENS: u64 = 2_000;
/// One turn of the calendar tool loop.
pub const CALENDAR_TURN_MAX_TOKENS: u64 = 8_000;
pub const JUDGE_TIMEOUT: Duration = Duration::from_secs(300);
pub const DRAFT_TIMEOUT: Duration = Duration::from_secs(180);
pub const ACK_TIMEOUT: Duration = Duration::from_secs(180);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The waits before the second and the third attempt.
pub const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(8)];
/// The statuses worth another attempt.
const RETRYABLE: [u16; 5] = [429, 500, 502, 503, 529];

/// Runs a [`Target`] on its own backend. Mimic uses the configured URL and state key; OMP owns its provider credentials.
#[derive(Debug, Clone)]
pub struct ModelClient {
    http: HttpClient,
    url: String,
    state: StateDir,
    clock: Arc<dyn Clock>,
    omp: OmpClient,
}

impl ModelClient {
    /// The model client with direct Mimic at `url` and the OMP transport selected by the daemon's environment.
    pub fn new(
        env: &Env,
        url: &str,
        state: StateDir,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, Error> {
        Ok(Self {
            http: HttpClient::with_connect_timeout(env, CONNECT_TIMEOUT)?,
            url: url.trim().trim_end_matches('/').to_owned(),
            state,
            clock,
            omp: OmpClient::new(env)?,
        })
    }

    /// The daemon's client: `mimic.url` from config, the state dir's Mimic key, and OMP via `VIGIE_OMP_SOCKET` or stdio.
    pub fn from_env(env: &Env, clock: Arc<dyn Clock>) -> Result<Self, Error> {
        let config = Config::load(&ConfigDir::resolve(env)?, env)?;
        Self::new(env, &config.mimic.url, StateDir::resolve(env)?, clock)
    }

    /// The clock the deadlines run on.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    fn mimic_config(&self) -> Result<MimicConfig, MimicError> {
        config::load(&self.url, &self.state)
    }

    /// One Messages request, retried within `timeout`: the answer, an object. Every other outcome is a
    /// [`model_failed`] saying why: Mimic not set up, `Mimic unreachable at <url>: …`, Mimic's
    /// `"<status> <type>: <message>"`, or an answer that is not a message.
    async fn message(&self, body: &Value, timeout: Duration) -> Result<Value, Error> {
        let mimic = self.mimic_config().map_err(|e| model_failed(e.report()))?;
        let url = format!("{}/v1/messages", mimic.url);
        let authorization = format!("Bearer {}", mimic.key);
        let headers = [
            ("content-type", JSON_CONTENT_TYPE),
            ("anthropic-version", ANTHROPIC_VERSION),
            ("authorization", authorization.as_str()),
        ];
        let body = body.to_string();
        let deadline = self.clock.monotonic().saturating_add(timeout);
        let mut retried = 0;
        loop {
            let left = deadline.saturating_sub(self.clock.monotonic());
            let sent = self
                .http
                .send("POST", &url, &headers, Some(body.clone()), Some(left))
                .await;
            let (failure, retry_after) = match sent {
                Ok(reply) if reply.ok() => return answer(&mimic.url, &reply.body),
                Ok(reply) => {
                    let failure = MimicError::Status {
                        url: mimic.url.clone(),
                        status: reply.status,
                        text: http_error(reply.status, &reply.body),
                    };
                    if !RETRYABLE.contains(&reply.status) {
                        return Err(failure.into());
                    }
                    (failure, reply.retry_after)
                }
                Err(e @ HttpFailure::Refused(_)) => {
                    return Err(MimicError::Unreachable {
                        url: mimic.url,
                        why: e.to_string(),
                    }
                    .into());
                }
                Err(e) => (
                    MimicError::Unreachable {
                        url: mimic.url.clone(),
                        why: e.to_string(),
                    },
                    None,
                ),
            };
            let Some(scheduled) = RETRY_DELAYS.get(retried) else {
                return Err(failure.into());
            };
            retried += 1;
            let wait = retry_after
                .as_deref()
                .and_then(|text| text.trim().parse::<u64>().ok())
                .map_or(*scheduled, Duration::from_secs);
            if self.clock.monotonic().saturating_add(wait) >= deadline {
                return Err(failure.into());
            }
            self.clock.sleep(wait).await;
        }
    }

    pub(crate) async fn calendar_turn(
        &self,
        target: &Target,
        history: &[Value],
        tools: &[Value],
        timeout: Duration,
    ) -> Result<Turn, Error> {
        let max_tokens = CALENDAR_TURN_MAX_TOKENS;
        match target.route() {
            Route::Mimic { model, effort } => {
                let request =
                    messages_request(model, effort.as_deref(), max_tokens, history, tools);
                mimic_turn(self.message(&request, timeout).await?, max_tokens)
            }
            Route::Omp(model) => {
                self.responses(model, history, tools, max_tokens, timeout)
                    .await
            }
        }
    }

    async fn responses(
        &self,
        model: &str,
        input: &[Value],
        tools: &[Value],
        max_tokens: u64,
        timeout: Duration,
    ) -> Result<Turn, Error> {
        let request = responses_request(model, max_tokens, input, tools);
        responses_turn(self.omp.responses(&request, timeout).await?, max_tokens)
    }

    /// The text of one call of `target` on `prompt`: the `text` blocks of the answer, joined.
    pub async fn text(
        &self,
        target: &Target,
        prompt: &str,
        max_tokens: u64,
        timeout: Duration,
    ) -> Result<String, Error> {
        let input = [json!({"role": "user", "content": prompt})];
        let text = match target.route() {
            Route::Mimic { model, effort } => {
                let request = messages_request(model, effort.as_deref(), max_tokens, &input, &[]);
                let answer = self.message(&request, timeout).await?;
                check_stop(&answer, max_tokens)?;
                text_of(&answer)
            }
            Route::Omp(model) => match self
                .responses(model, &input, &[], max_tokens, timeout)
                .await?
            {
                Turn::Text(text) => text,
                Turn::Tools(_) => {
                    return Err(model_failed(
                        "OMP's model called a tool when none was offered".to_owned(),
                    ));
                }
            },
        };
        if text.trim().is_empty() {
            return Err(model_failed("the model answered no text".to_owned()));
        }
        Ok(text)
    }

    /// [`ModelClient::text`], read as the JSON the prompt asks for ([`json_reply`]).
    pub async fn json(
        &self,
        target: &Target,
        prompt: &str,
        max_tokens: u64,
        timeout: Duration,
    ) -> Result<Value, Error> {
        json_reply(&self.text(target, prompt, max_tokens, timeout).await?)
    }
}

/// A 2xx body as a message: a JSON object.
fn answer(url: &str, body: &str) -> Result<Value, Error> {
    let answer: Value = serde_json::from_str(body).map_err(|e| {
        model_failed(format!(
            "Mimic at {url} answered a body that is not JSON: {e}"
        ))
    })?;
    if answer.is_object() {
        Ok(answer)
    } else {
        Err(model_failed(format!("Mimic at {url} answered no message")))
    }
}

/// The concatenation of the `text` blocks of `content[]`.
pub fn text_of(answer: &Value) -> String {
    answer
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect()
}

/// A failure naming the `stop_reason` when the model ran out of tokens or refused.
pub fn check_stop(answer: &Value, max_tokens: u64) -> Result<(), Error> {
    match answer.get("stop_reason").and_then(Value::as_str) {
        Some("max_tokens") => Err(model_failed(format!(
            "Mimic's model ran out of tokens (max_tokens {max_tokens})"
        ))),
        Some("refusal") => Err(model_failed(
            "Mimic's model refused to answer (stop_reason refusal)".to_owned(),
        )),
        _ => Ok(()),
    }
}

/// `"<status> <type>: <message>"` from Mimic's error body (Anthropic's envelope), else from the body's start.
pub fn http_error(status: u16, body: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let error = parsed.as_ref().map(|v| v.get("error").unwrap_or(v));
    let text = |key: &str| {
        error
            .and_then(|e| e.get(key))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let kind = text("type").unwrap_or_else(|| {
        match status {
            529 => "overloaded_error",
            429 => "rate_limit_error",
            s if s >= 500 => "api_error",
            _ => "error",
        }
        .to_owned()
    });
    let message = text("message").unwrap_or_else(|| {
        let trimmed = body.trim();
        if trimmed.is_empty() {
            "(no body)".to_owned()
        } else {
            trimmed.chars().take(300).collect()
        }
    });
    format!("{status} {kind}: {message}")
}
