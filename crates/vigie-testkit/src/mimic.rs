//! The fake Mimic: an in-process host (no socket) that answers `POST /v1/messages` from a script, records every
//! request, and plays `tool_use` turns; `GET /v1/models` answers the status a test sets.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::missing_panics_doc,
    reason = "a test double: a failure fails the test that built it"
)]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use vigie_core::http::{HostFuture, HostRequest, HttpFailure, InProcessHost, RawReply};

use crate::mount_unique;

/// One `tool_use` block of a scripted turn.
#[derive(Debug, Clone)]
pub struct ToolUse {
    pub id: String,
    pub name: String,
    pub input: Value,
}

impl ToolUse {
    pub fn new(id: &str, name: &str, input: Value) -> ToolUse {
        ToolUse {
            id: id.to_owned(),
            name: name.to_owned(),
            input,
        }
    }
}

/// What the fake answers to one request.
#[derive(Debug, Clone)]
pub enum Turn {
    /// A finished answer: this text, `stop_reason` `end_turn`.
    Text(String),
    /// The model calls tools: these blocks after a short text, `stop_reason` `tool_use`.
    Tools(Vec<ToolUse>),
    /// An answer that stops for `reason` (`max_tokens`, `refusal`, …) with this text.
    Stop { reason: String, text: String },
    /// A bare HTTP status with this body, and a `retry-after` header when given.
    Status {
        status: u16,
        body: String,
        retry_after: Option<String>,
    },
    /// A reply whose body breaks off: the client gets no answer.
    Reset,
    /// The turn after this pause.
    After(Duration, Box<Turn>),
}

impl Turn {
    /// An Anthropic error envelope: `{"error": {"type": …, "message": …}}`.
    pub fn error(status: u16, kind: &str, message: &str) -> Turn {
        Turn::Status {
            status,
            body: json!({"type": "error", "error": {"type": kind, "message": message}}).to_string(),
            retry_after: None,
        }
    }

    /// This turn with a `retry-after` header (a [`Turn::Status`] only).
    #[must_use]
    pub fn retry_after(self, seconds: &str) -> Turn {
        match self {
            Turn::Status { status, body, .. } => Turn::Status {
                status,
                body,
                retry_after: Some(seconds.to_owned()),
            },
            other => other,
        }
    }
}

/// What the fake saw of one `POST /v1/messages`.
#[derive(Debug, Clone)]
pub struct Seen {
    pub authorization: Option<String>,
    pub anthropic_version: Option<String>,
    pub content_type: Option<String>,
    pub body: Value,
}

/// What decides a request's answer before the script does: the request's body in, a turn or none out.
type Responder =
    Arc<dyn Fn(Value) -> Pin<Box<dyn Future<Output = Option<Turn>> + Send>> + Send + Sync>;

#[derive(Default)]
struct Books {
    responder: Option<Responder>,
    script: VecDeque<Turn>,
    seen: Vec<Seen>,
    models_status: Option<u16>,
    models_seen: Vec<Option<String>>,
}

impl std::fmt::Debug for Books {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Books")
            .field("responding", &self.responder.is_some())
            .field("script", &self.script)
            .field("seen", &self.seen.len())
            .finish_non_exhaustive()
    }
}

/// An in-process Mimic.
#[derive(Debug, Clone)]
pub struct FakeMimic {
    /// The address to give as `mimic.url`.
    pub url: String,
    books: Arc<Mutex<Books>>,
}

fn locked(books: &Mutex<Books>) -> MutexGuard<'_, Books> {
    books.lock().unwrap_or_else(PoisonError::into_inner)
}

fn reply(status: u16, body: String, retry_after: Option<String>) -> RawReply {
    let mut headers = vec![("content-type".to_owned(), "application/json".to_owned())];
    if let Some(seconds) = retry_after {
        headers.push(("retry-after".to_owned(), seconds));
    }
    RawReply {
        status,
        headers,
        body,
    }
}

fn message(content: &Value, stop_reason: &str) -> RawReply {
    reply(
        200,
        json!({
            "id": "msg_fake",
            "type": "message",
            "role": "assistant",
            "model": "fake",
            "content": content,
            "stop_reason": stop_reason,
            "usage": {"input_tokens": 1, "output_tokens": 1},
        })
        .to_string(),
        None,
    )
}

async fn play(turn: Turn) -> Result<RawReply, HttpFailure> {
    Ok(match turn {
        Turn::Text(text) => message(&json!([{"type": "text", "text": text}]), "end_turn"),
        Turn::Stop { reason, text } => message(&json!([{"type": "text", "text": text}]), &reason),
        Turn::Tools(calls) => {
            let mut content = vec![json!({"type": "text", "text": "Let me look."})];
            content.extend(calls.into_iter().map(|call| {
                json!({"type": "tool_use", "id": call.id, "name": call.name, "input": call.input})
            }));
            message(&Value::Array(content), "tool_use")
        }
        Turn::Status {
            status,
            body,
            retry_after,
        } => reply(status, body, retry_after),
        Turn::Reset => {
            return Err(HttpFailure::Transport(
                "error decoding response body: connection reset".to_owned(),
            ));
        }
        Turn::After(pause, turn) => {
            tokio::time::sleep(pause).await;
            return Box::pin(play(*turn)).await;
        }
    })
}

async fn messages(books: Arc<Mutex<Books>>, request: HostRequest) -> Result<RawReply, HttpFailure> {
    let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
    let responder = {
        let mut held = locked(&books);
        held.seen.push(Seen {
            authorization: request.header("authorization").map(str::to_owned),
            anthropic_version: request.header("anthropic-version").map(str::to_owned),
            content_type: request.header("content-type").map(str::to_owned),
            body: body.clone(),
        });
        held.responder.clone()
    };
    let decided = match responder {
        Some(responder) => responder(body).await,
        None => None,
    };
    let turn = match decided {
        Some(turn) => Some(turn),
        None => locked(&books).script.pop_front(),
    };
    match turn {
        Some(turn) => play(turn).await,
        None => {
            play(Turn::error(
                418,
                "script_exhausted",
                "the fake Mimic has no scripted turn left",
            ))
            .await
        }
    }
}

async fn models(books: Arc<Mutex<Books>>, request: HostRequest) -> Result<RawReply, HttpFailure> {
    let status = {
        let mut held = locked(&books);
        held.models_seen
            .push(request.header("authorization").map(str::to_owned));
        held.models_status.unwrap_or(200)
    };
    play(Turn::Status {
        status,
        body: json!({"data": []}).to_string(),
        retry_after: None,
    })
    .await
}

struct Host(Arc<Mutex<Books>>);

impl InProcessHost for Host {
    fn handle(&self, request: HostRequest) -> HostFuture {
        let books = Arc::clone(&self.0);
        Box::pin(async move {
            match (request.method.as_str(), request.url.path()) {
                ("POST", "/v1/messages") => messages(books, request).await,
                ("GET", "/v1/models") => models(books, request).await,
                _ => {
                    play(Turn::Status {
                        status: 404,
                        body: String::new(),
                        retry_after: None,
                    })
                    .await
                }
            }
        })
    }
}

impl FakeMimic {
    pub fn start() -> FakeMimic {
        let books = Arc::new(Mutex::new(Books::default()));
        let url = mount_unique("mimic", Arc::new(Host(Arc::clone(&books))));
        FakeMimic { url, books }
    }

    /// From now on every request is first put to `answer`, which sees its body: a turn it returns is played, none
    /// leaves the request to the script. A scripted fake cannot see what a request asks; this one can.
    pub fn respond(
        &self,
        answer: impl Fn(&Value) -> Option<Turn> + Send + Sync + 'static,
    ) -> &Self {
        self.respond_async(move |body| {
            let turn = answer(&body);
            async move { turn }
        })
    }

    /// [`FakeMimic::respond`], where deciding is itself asynchronous (a test that starts other work while the model
    /// call is in flight).
    pub fn respond_async<Fut>(&self, answer: impl Fn(Value) -> Fut + Send + Sync + 'static) -> &Self
    where
        Fut: Future<Output = Option<Turn>> + Send + 'static,
    {
        locked(&self.books).responder = Some(Arc::new(move |body| Box::pin(answer(body))));
        self
    }

    /// The prompt of every request, in order: the first message's text.
    pub fn prompts(&self) -> Vec<String> {
        locked(&self.books)
            .seen
            .iter()
            .map(|seen| {
                seen.body["messages"][0]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    }

    /// The next request is answered `turn` (turns are played in the order pushed).
    pub fn push(&self, turn: Turn) -> &Self {
        locked(&self.books).script.push_back(turn);
        self
    }

    /// `GET /v1/models` answers `status`.
    pub fn models_status(&self, status: u16) -> &Self {
        locked(&self.books).models_status = Some(status);
        self
    }

    /// Every `POST /v1/messages`, in order.
    pub fn requests(&self) -> Vec<Seen> {
        locked(&self.books).seen.clone()
    }

    /// The `Authorization` of every `GET /v1/models`.
    pub fn probes(&self) -> Vec<Option<String>> {
        locked(&self.books).models_seen.clone()
    }

    /// Turns pushed and not yet asked for.
    pub fn pending(&self) -> usize {
        locked(&self.books).script.len()
    }
}
