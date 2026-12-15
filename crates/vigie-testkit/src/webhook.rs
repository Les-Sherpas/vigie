//! The webhook recorder: an in-process receiver serving `POST /`. It checks
//! each request's signature and time as a receiver should (401 when either fails), dedupes by id
//! (`{"duplicate": true}`), answers what a test scripted (200 by default) and records every request.

#![allow(
    clippy::unwrap_used,
    clippy::missing_panics_doc,
    reason = "a test double: a failure fails the test that built it"
)]

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Value, json};
use vigie_core::Clock;
use vigie_core::digest::{hex, random_bytes};
use vigie_core::http::{HostFuture, HostRequest, InProcessHost, RawReply};
use vigie_hooks::sign::{DELIVERY_ATTEMPT, EVENT_ID, Key, SIGNATURE, TIMESTAMP, verify};

/// The path the recorder serves: the webhook url is `<base>/`.
pub const EVENTS_PATH: &str = "/";

/// One request the recorder saw.
#[derive(Debug, Clone)]
pub struct Received {
    pub id: Option<String>,
    pub timestamp: Option<String>,
    pub signature: Option<String>,
    /// The `Vigie-Delivery-Attempt` header.
    pub attempt: Option<String>,
    /// The raw body.
    pub body: String,
    /// Why the signature check refused it, none when it passed.
    pub refused: Option<String>,
    /// The status answered.
    pub status: u16,
    /// Its id was taken before: answered `{"duplicate": true}`.
    pub duplicate: bool,
}

impl Received {
    /// The body as JSON (`Null` when it is not).
    pub fn event(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

#[derive(Debug, Default)]
struct Books {
    script: VecDeque<(u16, String)>,
    received: Vec<Received>,
    taken: HashSet<String>,
}

#[derive(Clone)]
struct Shared {
    key: Key,
    clock: Arc<dyn Clock>,
    books: Arc<Mutex<Books>>,
}

/// A fake webhook receiver.
#[derive(Clone)]
pub struct Recorder {
    /// `http://webhook-<n>.fake`.
    pub base: String,
    /// The webhook key, 64 hex digits, as `state/webhook-key` holds it.
    pub key: String,
    shared: Shared,
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

fn lock(books: &Mutex<Books>) -> MutexGuard<'_, Books> {
    books.lock().unwrap_or_else(PoisonError::into_inner)
}

impl InProcessHost for Shared {
    fn handle(&self, request: HostRequest) -> HostFuture {
        let shared = self.clone();
        Box::pin(async move { Ok(shared.take(&request)) })
    }
}

impl Shared {
    fn take(&self, request: &HostRequest) -> RawReply {
        let header = |name: &str| {
            request
                .header(&name.to_ascii_lowercase())
                .map(str::to_owned)
        };
        let (id, timestamp) = (header(EVENT_ID), header(TIMESTAMP));
        let (signature, attempt) = (header(SIGNATURE), header(DELIVERY_ATTEMPT));
        let checked = verify(
            &self.key,
            id.as_deref(),
            timestamp.as_deref(),
            signature.as_deref(),
            &request.body,
            self.clock.now(),
        );
        let mut books = lock(&self.books);
        let mut duplicate = false;
        let (status, answer) = if let Err(why) = &checked {
            (401, json!({"error": why.to_string()}).to_string())
        } else if id.as_ref().is_some_and(|id| books.taken.contains(id)) {
            duplicate = true;
            (200, json!({"duplicate": true}).to_string())
        } else {
            let (status, answer) = books
                .script
                .pop_front()
                .unwrap_or_else(|| (200, json!({"ok": true}).to_string()));
            if (200..300).contains(&status)
                && let Some(id) = &id
            {
                books.taken.insert(id.clone());
            }
            (status, answer)
        };
        books.received.push(Received {
            id,
            timestamp,
            signature,
            attempt,
            body: String::from_utf8_lossy(&request.body).into_owned(),
            refused: checked.err().map(|why| why.to_string()),
            status,
            duplicate,
        });
        RawReply {
            status,
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            body: answer,
        }
    }
}

impl Recorder {
    /// A recorder with a fresh key, checking times against `clock`.
    pub fn start(clock: Arc<dyn Clock>) -> Recorder {
        Recorder::with_key(&hex(&random_bytes(32).unwrap()), clock)
    }

    /// A recorder checking signatures with `key` (64 hex digits).
    pub fn with_key(key: &str, clock: Arc<dyn Clock>) -> Recorder {
        let shared = Shared {
            key: Key::from_hex(key).unwrap(),
            clock,
            books: Arc::new(Mutex::new(Books::default())),
        };
        let base = crate::mount_unique("webhook", Arc::new(shared.clone()));
        Recorder {
            base,
            key: key.to_owned(),
            shared,
        }
    }

    /// The webhook url: what `VIGIE_WEBHOOK_URL` names.
    pub fn url(&self) -> String {
        format!("{}/", self.base)
    }

    /// Write the key as `vigie init` does, into `state/webhook-key`.
    pub fn write_key(&self, state: &Path) {
        std::fs::create_dir_all(state).unwrap();
        std::fs::write(state.join("webhook-key"), format!("{}\n", self.key)).unwrap();
    }

    /// The next signed, new request is answered `status` with `body` (in order; then 200).
    pub fn answer(&self, status: u16, body: &str) {
        lock(&self.shared.books)
            .script
            .push_back((status, body.to_owned()));
    }

    /// Every request, in order.
    pub fn received(&self) -> Vec<Received> {
        lock(&self.shared.books).received.clone()
    }

    /// The events taken (signed, answered 2xx, not duplicates), their bodies parsed.
    pub fn taken(&self) -> Vec<Value> {
        let books = lock(&self.shared.books);
        books
            .received
            .iter()
            .filter(|r| r.refused.is_none() && !r.duplicate && (200..300).contains(&r.status))
            .map(Received::event)
            .collect()
    }

    /// The types of the events taken, in order.
    pub fn kinds(&self) -> Vec<String> {
        self.taken()
            .iter()
            .map(|e| e["type"].as_str().unwrap_or_default().to_owned())
            .collect()
    }
}
