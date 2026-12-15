//! MCP fakes: [`FakeMcp`], the scripted opener the replies' and the scout's suites read through, and
//! [`FakeMcpServer`], an in-process Streamable HTTP MCP server that answers each tool from a function.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::missing_panics_doc,
    reason = "a test double: a failure fails the test that built it"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value, json};
use vigie_channels::channels::gmail_mcp::SEARCH;
use vigie_channels::mcp::{McpFuture, McpOpener, McpSession};
use vigie_core::http::{HostFuture, HostRequest, HttpFailure, InProcessHost, RawReply};

/// What a fake tool answers: its contents, or a failure's text.
pub type Answer = Result<Vec<Value>, String>;

/// Every call a [`FakeMcp`] saw: the server, the tool and its arguments.
pub type Calls = Arc<Mutex<Vec<(String, String, Value)>>>;

/// A fake MCP server set: answers by tool name (the tool's contents, or a failure) and records every call.
#[derive(Debug, Clone, Default)]
pub struct FakeMcp {
    answers: Arc<Mutex<BTreeMap<String, Answer>>>,
    /// Tools whose server gives no reply: `McpFailure::Unreachable` with the text.
    unreachable: Arc<Mutex<BTreeMap<String, String>>>,
    calls: Calls,
    by_chat: Arc<Mutex<BTreeMap<String, Vec<Value>>>>,
    searches: Arc<Mutex<BTreeMap<String, Value>>>,
    listings: Arc<Mutex<BTreeMap<String, Vec<Value>>>>,
}

fn locked<T>(held: &Mutex<T>) -> MutexGuard<'_, T> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}

impl FakeMcp {
    /// `tool` answers `contents`.
    pub fn answer(&self, tool: &str, contents: Vec<Value>) -> &Self {
        locked(&self.answers).insert(tool.to_owned(), Ok(contents));
        self
    }

    /// `tool` fails with `why`.
    pub fn fail(&self, tool: &str, why: &str) -> &Self {
        locked(&self.answers).insert(tool.to_owned(), Err(why.to_owned()));
        self
    }

    /// A call of `tool` gets no reply from its server (connect refused, timeout): `why`.
    pub fn unreachable(&self, tool: &str, why: &str) -> &Self {
        locked(&self.unreachable).insert(tool.to_owned(), why.to_owned());
        self
    }

    /// The chat of the whatsapp server holding a message: `whatsapp_messages_list` answers its items by `chat`
    /// argument.
    pub fn holding(&self, chat: &str, items: Vec<Value>) -> &Self {
        locked(&self.by_chat).insert(chat.to_owned(), items);
        self
    }

    /// `search_gmail_messages`'s answer to one query; any other query finds nothing.
    pub fn search(&self, query: &str, answer: Value) -> &Self {
        locked(&self.searches).insert(query.to_owned(), answer);
        self
    }

    /// What `server`'s `tools/list` offers: each tool as `{name, description, inputSchema}`.
    pub fn offering(&self, server: &str, tools: Vec<Value>) -> &Self {
        locked(&self.listings).insert(server.to_owned(), tools);
        self
    }

    /// Every call: the server, the tool and its arguments.
    pub fn calls(&self) -> Vec<(String, String, Value)> {
        locked(&self.calls).clone()
    }

    /// The arguments of every call of `tool`.
    pub fn args_of(&self, tool: &str) -> Vec<Value> {
        self.calls()
            .into_iter()
            .filter(|(_, t, _)| t == tool)
            .map(|(_, _, a)| a)
            .collect()
    }
}

#[derive(Debug)]
struct Session {
    server: String,
    fake: FakeMcp,
}

impl McpSession for Session {
    fn tools(&self) -> McpFuture<'_, Vec<Value>> {
        let listed = locked(&self.fake.listings)
            .get(&self.server)
            .cloned()
            .unwrap_or_default();
        Box::pin(std::future::ready(Ok(listed)))
    }

    fn call<'a>(
        &'a self,
        tool: &'a str,
        args: &'a Map<String, Value>,
    ) -> McpFuture<'a, Vec<Value>> {
        locked(&self.fake.calls).push((
            self.server.clone(),
            tool.to_owned(),
            Value::Object(args.clone()),
        ));
        let by_chat = args
            .get("chat")
            .and_then(Value::as_str)
            .and_then(|chat| locked(&self.fake.by_chat).get(chat).cloned());
        let answer = if tool == "whatsapp_messages_list" && by_chat.is_some() {
            Ok(vec![json!({"items": by_chat})])
        } else if tool == SEARCH {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Ok(vec![
                locked(&self.fake.searches)
                    .get(query)
                    .cloned()
                    .unwrap_or_else(|| json!(format!("No messages found for query: '{query}'"))),
            ])
        } else {
            locked(&self.fake.answers)
                .get(tool)
                .cloned()
                .unwrap_or_else(|| Ok(Vec::new()))
        };
        let answer = match locked(&self.fake.unreachable).get(tool) {
            Some(why) => Err(vigie_channels::mcp::McpFailure::Unreachable(why.clone())),
            None => answer.map_err(vigie_channels::mcp::McpFailure::Mcp),
        };
        Box::pin(std::future::ready(answer))
    }
}

impl McpOpener for FakeMcp {
    fn open<'a>(&'a self, server: &'a str) -> McpFuture<'a, Arc<dyn McpSession>> {
        let session: Arc<dyn McpSession> = Arc::new(Session {
            server: server.to_owned(),
            fake: self.clone(),
        });
        Box::pin(std::future::ready(Ok(session)))
    }
}

/// What one `tools/call` of a [`FakeMcpServer`] answers.
#[derive(Debug, Clone)]
pub enum ToolAnswer {
    /// A tool result: these text contents.
    Texts(Vec<String>),
    /// The same result as a `text/event-stream` reply.
    Sse(Vec<String>),
    /// A tool result with `isError`: this text.
    Refused(String),
    /// A JSON-RPC error object.
    Rpc(Value),
    /// A bare HTTP status and body.
    Status(u16, String),
}

/// What a fake MCP server saw of one request: its body and the headers a client sets.
#[derive(Debug, Clone)]
pub struct McpSeen {
    pub body: Value,
    pub session: Option<String>,
    pub user_agent: Option<String>,
    /// The `X-Key` header, the one a test's config sets.
    pub key: Option<String>,
    pub authorization: Option<String>,
}

type Tools = Arc<dyn Fn(&str, &Value) -> ToolAnswer + Send + Sync>;

#[derive(Clone)]
struct McpState {
    tools: Tools,
    listing: Arc<Vec<Value>>,
    log: Arc<Mutex<Vec<McpSeen>>>,
    /// A JSON-RPC `error` `initialize` answers (with HTTP 200) instead of its result.
    refuse_initialize: Option<Value>,
}

fn json_reply(status: u16, body: &Value) -> RawReply {
    reply(status, "application/json", body.to_string(), &[])
}

fn reply(status: u16, content_type: &str, body: String, extra: &[(&str, &str)]) -> RawReply {
    let mut headers = vec![("content-type".to_owned(), content_type.to_owned())];
    headers.extend(
        extra
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    RawReply {
        status,
        headers,
        body,
    }
}

fn status_only(status: u16) -> RawReply {
    reply(status, "text/plain", String::new(), &[])
}

fn tool_result(result: &Value) -> RawReply {
    json_reply(200, &json!({"jsonrpc": "2.0", "id": 1, "result": result}))
}

fn texts(texts: &[String]) -> Vec<Value> {
    texts
        .iter()
        .map(|text| json!({"type": "text", "text": text}))
        .collect()
}

fn serve_mcp(state: &McpState, request: &HostRequest) -> RawReply {
    let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
        return status_only(400);
    };
    let header_of = |name: &str| request.header(name).map(str::to_owned);
    locked(&state.log).push(McpSeen {
        body: body.clone(),
        session: header_of("mcp-session-id"),
        user_agent: header_of("user-agent"),
        key: header_of("x-key"),
        authorization: header_of("authorization"),
    });
    match body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "initialize" if state.refuse_initialize.is_some() => json_reply(
            200,
            &json!({"jsonrpc": "2.0", "id": 0, "error": state.refuse_initialize.clone()}),
        ),
        "initialize" => reply(
            200,
            "application/json",
            json!({"jsonrpc": "2.0", "id": 0, "result": {"protocolVersion": "2025-06-18"}})
                .to_string(),
            &[("mcp-session-id", "sess-1")],
        ),
        "notifications/initialized" => status_only(202),
        "tools/list" => tool_result(&json!({"tools": *state.listing})),
        "tools/call" => {
            let name = body
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let args = body
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or(Value::Null);
            match (state.tools)(name, &args) {
                ToolAnswer::Texts(list) => tool_result(&json!({"content": texts(&list)})),
                ToolAnswer::Sse(list) => {
                    let reply_body =
                        json!({"jsonrpc": "2.0", "id": 1, "result": {"content": texts(&list)}});
                    reply(
                        200,
                        "text/event-stream",
                        format!("event: message\ndata: {reply_body}\n\n"),
                        &[],
                    )
                }
                ToolAnswer::Refused(text) => {
                    tool_result(&json!({"isError": true, "content": texts(&[text])}))
                }
                ToolAnswer::Rpc(error) => {
                    json_reply(200, &json!({"jsonrpc": "2.0", "id": 1, "error": error}))
                }
                ToolAnswer::Status(status, text) => reply(status, "text/plain", text, &[]),
            }
        }
        _ => status_only(400),
    }
}

struct McpHost(McpState);

impl InProcessHost for McpHost {
    fn handle(&self, request: HostRequest) -> HostFuture {
        let answer = if request.method == "POST" && request.url.path() == "/mcp" {
            Ok(serve_mcp(&self.0, &request))
        } else {
            Err(HttpFailure::Transport(format!(
                "the fake MCP server serves POST /mcp only, not {} {}",
                request.method,
                request.url.path()
            )))
        };
        Box::pin(std::future::ready(answer))
    }
}

/// An in-process Streamable HTTP MCP server at `/mcp`: `initialize` answers a session id, every `tools/call` answers
/// what its function says, every request is recorded.
#[derive(Debug)]
pub struct FakeMcpServer {
    /// The server's `/mcp` URL.
    pub url: String,
    log: Arc<Mutex<Vec<McpSeen>>>,
}

impl FakeMcpServer {
    pub fn start(
        tools: impl Fn(&str, &Value) -> ToolAnswer + Send + Sync + 'static,
    ) -> FakeMcpServer {
        FakeMcpServer::start_listing(Vec::new(), tools)
    }

    /// [`FakeMcpServer::start`], its `tools/list` offering `listing`.
    pub fn start_listing(
        listing: Vec<Value>,
        tools: impl Fn(&str, &Value) -> ToolAnswer + Send + Sync + 'static,
    ) -> FakeMcpServer {
        FakeMcpServer::serve(Arc::new(tools), listing, None)
    }

    /// A server whose `initialize` answers this JSON-RPC `error` in an HTTP 200.
    pub fn refusing_initialize(error: Value) -> FakeMcpServer {
        FakeMcpServer::serve(
            Arc::new(|_: &str, _: &Value| ToolAnswer::Status(500, String::new())),
            Vec::new(),
            Some(error),
        )
    }

    fn serve(tools: Tools, listing: Vec<Value>, refuse_initialize: Option<Value>) -> FakeMcpServer {
        let log = Arc::new(Mutex::new(Vec::new()));
        let state = McpState {
            tools,
            listing: Arc::new(listing),
            log: Arc::clone(&log),
            refuse_initialize,
        };
        let url = format!(
            "{}/mcp",
            crate::mount_unique("mcp", Arc::new(McpHost(state)))
        );
        FakeMcpServer { url, log }
    }

    /// Every request, in order.
    pub fn seen(&self) -> Vec<McpSeen> {
        locked(&self.log).clone()
    }
}
