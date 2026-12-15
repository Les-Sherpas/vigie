//! The channel fakes: [`AutoClock`], the in-process [`Fake`] server, the sealed secret
//! store ([`Keys`]), and the MCP and Slack stand-ins the scout's and the replies' suites read through: [`FakeChats`],
//! [`Canned`].

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::missing_panics_doc,
    reason = "a test double: a failure fails the test that built it"
)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Map, Value};
use vigie_channels::mcp::{McpFailure, McpFuture, McpOpener, McpSession};
use vigie_core::http::{HostFuture, HostRequest, InProcessHost, RawReply};
use vigie_core::{Clock, Env};
use vigie_db::Db;

/// Where the fake clocks start (epoch seconds).
pub const T0: f64 = 1_800_000_000.0;

#[derive(Debug)]
struct ClockState {
    now: f64,
    sleeps: Vec<Duration>,
}

/// A clock the test drives: a sleep advances it instead of waiting, and is recorded.
#[derive(Clone, Debug)]
pub struct AutoClock {
    state: Arc<Mutex<ClockState>>,
}

impl AutoClock {
    pub fn new(now: f64) -> AutoClock {
        AutoClock {
            state: Arc::new(Mutex::new(ClockState {
                now,
                sleeps: Vec::new(),
            })),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ClockState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Every sleep so far, in milliseconds.
    pub fn sleeps_ms(&self) -> Vec<u128> {
        self.state()
            .sleeps
            .iter()
            .map(Duration::as_millis)
            .collect()
    }

    /// Every sleep so far, in seconds.
    pub fn sleeps_s(&self) -> Vec<f64> {
        self.state()
            .sleeps
            .iter()
            .map(Duration::as_secs_f64)
            .collect()
    }
}

impl Clock for AutoClock {
    fn now(&self) -> f64 {
        self.state().now
    }

    fn monotonic(&self) -> Duration {
        Duration::from_secs_f64((self.state().now - T0).max(0.0))
    }

    fn sleep(&self, d: Duration) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        let mut state = self.state();
        state.sleeps.push(d);
        state.now += d.as_secs_f64();
        Box::pin(std::future::ready(()))
    }
}

/// One request the fake server saw.
#[derive(Clone, Debug)]
pub struct Seen {
    /// Path and query.
    pub target: String,
    /// Header names lower-cased.
    pub headers: Vec<(String, String)>,
}

impl Seen {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// One scripted answer.
#[derive(Clone, Debug)]
pub struct Answer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Answer {
    pub fn json(status: u16, body: &str) -> Answer {
        Answer {
            status,
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            body: body.to_owned(),
        }
    }

    pub fn ok(body: &str) -> Answer {
        Answer::json(200, body)
    }

    /// A refusal with a `Retry-After` header.
    pub fn retry_after(status: u16, after: &str) -> Answer {
        let mut answer = Answer::json(status, "{}");
        answer
            .headers
            .push(("retry-after".to_owned(), after.to_owned()));
        answer
    }
}

/// An in-process server: answers the script in order, then `rest` for every later request.
#[derive(Debug)]
pub struct Fake {
    pub url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

struct FakeHost {
    seen: Arc<Mutex<Vec<Seen>>>,
    queue: Mutex<std::collections::VecDeque<Answer>>,
    rest: Answer,
}

impl InProcessHost for FakeHost {
    fn handle(&self, request: HostRequest) -> HostFuture {
        let target = match request.url.query() {
            Some(query) => format!("{}?{query}", request.url.path()),
            None => request.url.path().to_owned(),
        };
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Seen {
                target,
                headers: request.headers,
            });
        let answer = self
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_else(|| self.rest.clone());
        Box::pin(async move {
            Ok(RawReply {
                status: answer.status,
                headers: answer.headers,
                body: answer.body,
            })
        })
    }
}

impl Fake {
    pub fn start(script: Vec<Answer>, rest: Answer) -> Fake {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let host = FakeHost {
            seen: Arc::clone(&seen),
            queue: Mutex::new(script.into()),
            rest,
        };
        let url = format!("{}/", crate::mount_unique("fake", Arc::new(host)));
        Fake { url, seen }
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// A world with a throwaway age key and its state and config dirs, to seal secrets into: `vigie.json` names the key's
/// recipient and identity file, `$VIGIE_STATE_DIR` and `$VIGIE_CONFIG_DIR` are temp dirs, and the environment is a
/// test's (`VIGIE_UNDER_TEST`).
#[derive(Debug)]
pub struct Keys {
    dir: tempfile::TempDir,
    pub env: Env,
    other: PathBuf,
    other_recipient: String,
    recipient: String,
}

/// An identity file of one fresh X25519 key at `path`: its recipient.
fn identity_file(path: &Path) -> String {
    #[expect(
        deprecated,
        reason = "the code under test opens X25519 identities only, so test keys are X25519"
    )]
    let identity = age::x25519::Identity::generate();
    std::fs::write(
        path,
        format!(
            "# test key\n{}\n",
            age::secrecy::ExposeSecret::expose_secret(&identity.to_string())
        ),
    )
    .unwrap();
    identity.to_public().to_string()
}

impl Keys {
    pub fn new() -> Keys {
        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join("keys.txt");
        let recipient = identity_file(&keys);
        let other = dir.path().join("other.txt");
        let other_recipient = identity_file(&other);
        let (state, config) = (dir.path().join("state"), dir.path().join("config"));
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("vigie.json"),
            serde_json::json!({"age": {"recipient": recipient, "identity": keys}}).to_string(),
        )
        .unwrap();
        let env = Env::empty()
            .with("HOME", dir.path().join("home").to_string_lossy())
            .with("VIGIE_UNDER_TEST", "1")
            .with("VIGIE_STATE_DIR", state.to_string_lossy())
            .with("VIGIE_CONFIG_DIR", config.to_string_lossy());
        Keys {
            dir,
            env,
            other,
            other_recipient,
            recipient,
        }
    }

    pub fn env(&self) -> &Env {
        &self.env
    }

    /// The same world opened with another key: what it seals does not open here, and what is sealed here does not open
    /// there.
    pub fn other_env(&self) -> Env {
        let config = self.root().join("config-other");
        {
            std::fs::create_dir_all(&config).unwrap();
            std::fs::write(
                config.join("vigie.json"),
                serde_json::json!({"age": {"recipient": self.other_recipient, "identity": self.other}})
                    .to_string(),
            )
            .unwrap();
        }
        self.env
            .clone()
            .with("VIGIE_CONFIG_DIR", config.to_string_lossy())
    }

    /// The temp dir everything lives in.
    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    pub fn state_dir(&self) -> PathBuf {
        self.root().join("state")
    }

    pub fn config_dir(&self) -> PathBuf {
        self.root().join("config")
    }

    /// The recipient the world's secrets are sealed to.
    pub fn recipient(&self) -> &str {
        &self.recipient
    }

    /// The state dir's own db, as `vigied` and a CLI verb open it.
    pub fn state_db(&self) -> Db {
        Db::open(&self.state_dir().join("vigie.db"), self.env()).unwrap()
    }
}

impl Default for Keys {
    fn default() -> Keys {
        Keys::new()
    }
}

/// What a fake chat server answers to one call: the tool and its arguments.
pub type ChatReply = dyn Fn(&str, &Map<String, Value>) -> Vec<Value> + Send + Sync;

/// An MCP session over canned answers, each call's tool and arguments recorded.
pub struct FakeChats {
    reply: Box<ChatReply>,
    calls: Mutex<Vec<(String, Map<String, Value>)>>,
    /// The servers opened on it, in order.
    servers: Mutex<Vec<String>>,
}

impl std::fmt::Debug for FakeChats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeChats").finish_non_exhaustive()
    }
}

impl FakeChats {
    pub fn new(
        reply: impl Fn(&str, &Map<String, Value>) -> Vec<Value> + Send + Sync + 'static,
    ) -> Arc<FakeChats> {
        Arc::new(FakeChats {
            reply: Box::new(reply),
            calls: Mutex::new(Vec::new()),
            servers: Mutex::new(Vec::new()),
        })
    }

    /// Every call so far: the tool and its arguments.
    pub fn calls(&self) -> Vec<(String, Map<String, Value>)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The servers opened on it, in order.
    pub fn servers(&self) -> Vec<String> {
        self.servers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl McpSession for FakeChats {
    fn call<'a>(
        &'a self,
        tool: &'a str,
        args: &'a Map<String, Value>,
    ) -> McpFuture<'a, Vec<Value>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((tool.to_owned(), args.clone()));
            Ok((self.reply)(tool, args))
        })
    }
}

/// Opens the one fake session for any server; none: every server is unreachable.
#[derive(Debug)]
pub struct Opener(pub Option<Arc<FakeChats>>);

impl McpOpener for Opener {
    fn open<'a>(&'a self, server: &'a str) -> McpFuture<'a, Arc<dyn McpSession>> {
        Box::pin(async move {
            match &self.0 {
                Some(session) => {
                    session
                        .servers
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(server.to_owned());
                    let session: Arc<FakeChats> = Arc::clone(session);
                    let session: Arc<dyn McpSession> = session;
                    Ok(session)
                }
                None => Err(McpFailure::Unreachable(format!("no fake {server}"))),
            }
        })
    }
}

/// Every call a [`Canned`] session saw: the server, the tool and its arguments.
pub type Log = Arc<Mutex<Vec<(String, String, Value)>>>;

/// One MCP session answering a canned content list to every call, recording (server, tool, args).
#[derive(Debug)]
pub struct Canned {
    pub server: String,
    pub answer: Result<Vec<Value>, McpFailure>,
    pub log: Log,
}

impl McpSession for Canned {
    fn call<'a>(
        &'a self,
        tool: &'a str,
        args: &'a Map<String, Value>,
    ) -> McpFuture<'a, Vec<Value>> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((
                self.server.clone(),
                tool.to_owned(),
                Value::Object(args.clone()),
            ));
        Box::pin(std::future::ready(self.answer.clone()))
    }
}

/// Opens a [`Canned`] session on any server, or refuses every one.
#[derive(Debug)]
pub struct CannedOpener {
    pub answer: Result<Vec<Value>, McpFailure>,
    pub log: Log,
    pub refuse: bool,
}

impl McpOpener for CannedOpener {
    fn open<'a>(&'a self, server: &'a str) -> McpFuture<'a, Arc<dyn McpSession>> {
        let opened: Result<Arc<dyn McpSession>, McpFailure> = if self.refuse {
            Err(McpFailure::Mcp(format!("no '{server}' server with a url")))
        } else {
            Ok(Arc::new(Canned {
                server: server.to_owned(),
                answer: self.answer.clone(),
                log: Arc::clone(&self.log),
            }))
        };
        Box::pin(std::future::ready(opened))
    }
}
