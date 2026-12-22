//! An in-process OMP Responses gateway, keyed by its fictitious Unix socket path.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Value, json};
use vigie_core::http::{
    HostFuture, HostRequest, HttpFailure, InProcessHost, JSON_CONTENT_TYPE, RawReply, mount_host,
};

use crate::NEXT_HOST;

#[derive(Debug, Default)]
struct Books {
    replies: VecDeque<(u16, Value)>,
    requests: Vec<Value>,
}

/// A scripted, in-process OMP gateway. It never binds or connects to a socket.
#[derive(Debug, Clone)]
pub struct FakeOmp {
    /// A unique mount key to pass to `VIGIE_OMP_SOCKET`.
    pub socket: String,
    books: Arc<Mutex<Books>>,
}

impl FakeOmp {
    /// Mount a new gateway with no scripted replies yet.
    pub fn start() -> Self {
        let socket = format!(
            "/vigie-test-omp-{}.socket",
            NEXT_HOST.fetch_add(1, Ordering::Relaxed)
        );
        let books = Arc::new(Mutex::new(Books::default()));
        mount_host(&socket, Arc::new(Host(Arc::clone(&books))));
        Self { socket, books }
    }

    /// Queue a successful response body for the next unserved POST.
    pub fn push(&self, body: Value) {
        self.push_status(200, body);
    }

    /// Queue an HTTP status and JSON body for the next unserved POST.
    pub fn push_status(&self, status: u16, body: Value) {
        locked(&self.books).replies.push_back((status, body));
    }

    /// Return the decoded JSON bodies of all Responses requests received so far.
    pub fn requests(&self) -> Vec<Value> {
        locked(&self.books).requests.clone()
    }
}

fn locked(books: &Mutex<Books>) -> MutexGuard<'_, Books> {
    books.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Host(Arc<Mutex<Books>>);

impl InProcessHost for Host {
    fn handle(&self, request: HostRequest) -> HostFuture {
        Box::pin(std::future::ready(self.answer(&request)))
    }
}

impl Host {
    fn answer(&self, request: &HostRequest) -> Result<RawReply, HttpFailure> {
        if request.method != "POST" || request.url.path() != "/v1/responses" {
            return Err(HttpFailure::Transport(
                "fake OMP only handles POST /v1/responses".to_owned(),
            ));
        }
        let request = serde_json::from_slice(&request.body).map_err(|error| {
            HttpFailure::Transport(format!("fake OMP received invalid JSON: {error}"))
        })?;
        let (status, reply) = {
            let mut books = locked(&self.0);
            books.requests.push(request);
            books.replies.pop_front()
        }
        .ok_or_else(|| HttpFailure::Transport("fake OMP has no response scripted".to_owned()))?;
        Ok(RawReply {
            status,
            headers: vec![("content-type".to_owned(), JSON_CONTENT_TYPE.to_owned())],
            body: reply.to_string(),
        })
    }
}

/// A completed Responses turn containing one assistant text block.
pub fn text(text: &str) -> Value {
    json!({
        "status": "completed",
        "output": [{
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text}]
        }]
    })
}
