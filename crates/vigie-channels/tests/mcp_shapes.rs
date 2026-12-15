//! The MCP client against servers that answer wrongly: replies that are no JSON-RPC, tool results of the wrong
//! shape, paged `tools/list`, and the login a session needs.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::sync::Arc;

use serde_json::{Map, Value, json};
use support::{Scripted, env_in, json_body, status, write_mcp_json};
use vigie_channels::exec::FakeExec;
use vigie_channels::mcp::{
    Endpoint, HttpMcpOpener, Mcp, McpFailure, McpOpener as _, McpSession as _,
};
use vigie_channels::mcp_auth::{AuthRecord, AuthStore, now_ms};
use vigie_core::Env;
use vigie_core::http::{HostRequest, HttpClient, RawReply};

fn http() -> HttpClient {
    HttpClient::new(&Env::empty().with("VIGIE_UNDER_TEST", "1")).unwrap()
}

fn endpoint(url: &str) -> Endpoint {
    Endpoint {
        url: url.to_owned(),
        headers: Vec::new(),
        oauth: false,
    }
}

fn method_of(request: &HostRequest) -> String {
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    body["method"].as_str().unwrap_or_default().to_owned()
}

/// `initialize` and `initialized` are accepted; any other method is answered by `after`.
fn session_then(after: impl Fn(&HostRequest) -> RawReply + Send + Sync + 'static) -> String {
    let (url, _) = Scripted::mount("shape", move |request| match method_of(request).as_str() {
        "initialize" => json_body(&json!({"jsonrpc": "2.0", "id": 0, "result": {}})),
        "notifications/initialized" => status(202),
        _ => after(request),
    });
    url
}

fn call_result(result: &Value) -> RawReply {
    json_body(&json!({"jsonrpc": "2.0", "id": 1, "result": result}))
}

async fn failure_of_call(reply: RawReply) -> String {
    let url = session_then(move |_| reply.clone());
    let mcp = Mcp::open(endpoint(&url), http(), None).await.unwrap();
    match mcp.call("t", &Map::new()).await {
        Err(McpFailure::Mcp(text)) => text,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_tool_reply_that_is_not_a_json_rpc_result_names_the_tool_and_what_was_wrong() {
    assert_eq!(
        failure_of_call(status(202)).await,
        "t: not a JSON-RPC reply"
    );
    assert_eq!(
        failure_of_call(json_body(&json!([1]))).await,
        "t: not a JSON-RPC reply"
    );
    assert_eq!(
        failure_of_call(json_body(&json!({"jsonrpc": "2.0", "id": 1}))).await,
        "t: not a JSON-RPC reply"
    );
    assert_eq!(
        failure_of_call(call_result(&json!({"content": "x"}))).await,
        "t: result: content: expected an array"
    );
    assert_eq!(
        failure_of_call(call_result(&json!({"content": [{"type": "image"}]}))).await,
        "t: result: content: expected a text"
    );
    assert_eq!(
        failure_of_call(call_result(&json!({"content": [], "isError": "yes"}))).await,
        "t: result: isError: expected a boolean"
    );
}

#[tokio::test]
async fn a_refused_tool_with_no_text_fails_with_the_bare_tool_name() {
    assert_eq!(
        failure_of_call(call_result(&json!({"content": [], "isError": true}))).await,
        "t: "
    );
}

#[tokio::test]
async fn a_null_or_false_is_error_is_a_success_and_a_prose_text_stays_a_string() {
    let url = session_then(|_| {
        call_result(&json!({"content": [{"type": "text", "text": "done"}], "isError": null}))
    });
    let mcp = Mcp::open(endpoint(&url), http(), None).await.unwrap();
    assert_eq!(mcp.call("t", &Map::new()).await.unwrap(), [json!("done")]);
}

#[tokio::test]
async fn tools_follows_the_cursor_page_after_page_and_stops_at_an_empty_one() {
    let (url, host) = Scripted::mount("pages", |request| match method_of(request).as_str() {
        "initialize" => json_body(&json!({"jsonrpc": "2.0", "id": 0, "result": {}})),
        "notifications/initialized" => status(202),
        _ => {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            match body["params"]["cursor"].as_str() {
                None => call_result(&json!({"tools": [{"name": "a"}], "nextCursor": "p2"})),
                Some("p2") => call_result(&json!({"tools": [{"name": "b"}], "nextCursor": ""})),
                Some(other) => panic!("asked for {other}"),
            }
        }
    });
    let mcp = Mcp::open(endpoint(&url), http(), None).await.unwrap();
    assert_eq!(
        mcp.tools().await.unwrap(),
        [json!({"name": "a"}), json!({"name": "b"})]
    );
    let methods: Vec<_> = host.requests().iter().map(method_of).collect();
    assert_eq!(methods.iter().filter(|m| *m == "tools/list").count(), 2);
}

#[tokio::test]
async fn tools_gives_up_after_twenty_pages_of_a_server_that_never_ends() {
    let (url, host) = Scripted::mount("endless", |request| match method_of(request).as_str() {
        "initialize" => json_body(&json!({"jsonrpc": "2.0", "id": 0, "result": {}})),
        "notifications/initialized" => status(202),
        _ => call_result(&json!({"tools": [{"name": "t"}], "nextCursor": "more"})),
    });
    let mcp = Mcp::open(endpoint(&url), http(), None).await.unwrap();
    assert_eq!(mcp.tools().await.unwrap().len(), 20);
    assert_eq!(host.requests().len(), 22);
}

#[tokio::test]
async fn a_malformed_tools_list_is_an_mcp_failure_naming_tools_list() {
    for (reply, why) in [
        (status(202), "tools/list: not a JSON-RPC reply"),
        (
            json_body(&json!({"jsonrpc": "2.0", "id": 1})),
            "tools/list: not a JSON-RPC reply",
        ),
        (
            call_result(&json!({"tools": {}})),
            "tools/list: result: tools: expected an array",
        ),
        (
            json_body(&json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -1, "message": "no"}})),
            r#"tools/list: {"code":-1,"message":"no"}"#,
        ),
    ] {
        let url = session_then(move |_| reply.clone());
        let mcp = Mcp::open(endpoint(&url), http(), None).await.unwrap();
        assert_eq!(
            mcp.tools().await.unwrap_err(),
            McpFailure::Mcp(why.to_owned())
        );
    }
}

#[tokio::test]
async fn a_config_header_replaces_a_protocol_header_whatever_its_case_and_an_empty_session_id_is_not_kept()
 {
    let (url, host) = Scripted::mount("hdr", |request| match method_of(request).as_str() {
        "initialize" => RawReply {
            status: 200,
            headers: vec![("mcp-session-id".to_owned(), String::new())],
            body: json!({"jsonrpc": "2.0", "id": 0, "result": {}}).to_string(),
        },
        _ => status(202),
    });
    let endpoint = Endpoint {
        url,
        headers: vec![("user-agent".to_owned(), "custom/9".to_owned())],
        oauth: false,
    };
    Mcp::open(endpoint, http(), None).await.unwrap();
    let sent = host.requests();
    assert_eq!(sent.len(), 2);
    for request in &sent {
        assert_eq!(request.header("user-agent"), Some("custom/9"));
        assert_eq!(request.header("mcp-session-id"), None);
    }
}

#[tokio::test]
async fn an_unlisted_status_and_a_body_that_is_not_json_fail_the_session() {
    let (url, _) = Scripted::mount("teapot", |_| status(418));
    assert_eq!(
        Mcp::open(endpoint(&url), http(), None).await.unwrap_err(),
        McpFailure::Mcp("HTTP Error 418: I'm a teapot".to_owned())
    );
    let (url, _) = Scripted::mount("plain", |_| RawReply {
        status: 200,
        headers: Vec::new(),
        body: "<html>".to_owned(),
    });
    assert!(matches!(
        Mcp::open(endpoint(&url), http(), None).await.unwrap_err(),
        McpFailure::Mcp(_)
    ));
}

#[tokio::test]
async fn a_dead_server_is_unreachable_not_an_mcp_failure() {
    let dead = format!("{}/mcp", vigie_testkit::dead_url());
    let Err(McpFailure::Unreachable(why)) = Mcp::open(endpoint(&dead), http(), None).await else {
        panic!("a dead server answered");
    };
    assert!(why.contains("Connection refused"), "{why}");
}

fn opener(dir: &std::path::Path) -> HttpMcpOpener {
    HttpMcpOpener {
        env: env_in(dir),
        exec: Arc::new(FakeExec::new()),
    }
}

#[tokio::test]
async fn an_oauth_server_without_a_login_is_refused_naming_the_server_and_the_login_command() {
    let dir = tempfile::tempdir().unwrap();
    let (url, host) = Scripted::mount("noauth", |_| status(200));
    write_mcp_json(
        dir.path(),
        &json!({"mcpServers": {"gmail": {"url": url, "oauth": {}}}}),
    );
    let Err(refused) = opener(dir.path()).open("gmail").await else {
        panic!("opened without a login");
    };
    assert_eq!(
        refused,
        McpFailure::Mcp(
            "MCP server gmail needs a login: run `vigie mcp-auth login <server>`".to_owned()
        )
    );
    assert!(host.requests().is_empty());
}

#[tokio::test]
async fn a_stored_login_gives_every_request_its_bearer_even_without_an_oauth_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (url, host) = Scripted::mount("bearer", |request| match method_of(request).as_str() {
        "initialize" => json_body(&json!({"jsonrpc": "2.0", "id": 0, "result": {}})),
        "notifications/initialized" => status(202),
        _ => call_result(&json!({"content": [{"type": "text", "text": "{\"n\":1}"}]})),
    });
    write_mcp_json(dir.path(), &json!({"mcpServers": {"s": {"url": url}}}));
    AuthStore::of(&dir.path().join("state"))
        .update(|records| {
            records.insert(
                url.clone(),
                AuthRecord {
                    access: "tok".to_owned(),
                    expires: Some(now_ms() + 3_600_000),
                    ..AuthRecord::default()
                },
            )
        })
        .unwrap();
    let session = opener(dir.path()).open("s").await.unwrap();
    assert_eq!(
        session.call("t", &Map::new()).await.unwrap(),
        [json!({"n": 1})]
    );
    let sent = host.requests();
    assert_eq!(sent.len(), 3);
    assert!(
        sent.iter()
            .all(|r| r.header("authorization") == Some("Bearer tok"))
    );
}

#[tokio::test]
async fn a_server_that_takes_its_own_authorization_never_reads_the_login_store() {
    let dir = tempfile::tempdir().unwrap();
    let (url, host) = Scripted::mount("own", |request| match method_of(request).as_str() {
        "initialize" => json_body(&json!({"jsonrpc": "2.0", "id": 0, "result": {}})),
        _ => status(202),
    });
    write_mcp_json(
        dir.path(),
        &json!({"mcpServers": {"s": {"url": url, "oauth": {}, "headers": {"Authorization": "Bearer mine"}}}}),
    );
    opener(dir.path()).open("s").await.unwrap();
    assert!(
        host.requests()
            .iter()
            .all(|r| r.header("authorization") == Some("Bearer mine"))
    );
}

fn store_login(dir: &std::path::Path, url: &str, access: &str) {
    let access = access.to_owned();
    AuthStore::of(&dir.join("state"))
        .update(|records| {
            records.insert(
                url.to_owned(),
                AuthRecord {
                    access,
                    expires: Some(now_ms() + 3_600_000),
                    ..AuthRecord::default()
                },
            )
        })
        .unwrap();
}

#[tokio::test]
async fn a_401_is_retried_once_with_the_token_another_process_stored_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().to_owned();
    let url_cell = Arc::new(std::sync::OnceLock::<String>::new());
    let cell = Arc::clone(&url_cell);
    let (url, host) = Scripted::mount("rotate", move |request| {
        match request.header("authorization") {
            Some("Bearer old") => {
                store_login(&state, cell.get().unwrap(), "new");
                status(401)
            }
            Some("Bearer new") => json_body(&json!({"jsonrpc": "2.0", "id": 0, "result": {}})),
            other => panic!("{other:?}"),
        }
    });
    url_cell.set(url.clone()).unwrap();
    write_mcp_json(dir.path(), &json!({"mcpServers": {"s": {"url": url}}}));
    store_login(dir.path(), &url, "old");
    opener(dir.path()).open("s").await.unwrap();
    let sent: Vec<_> = host
        .requests()
        .iter()
        .map(|r| r.header("authorization").unwrap().to_owned())
        .collect();
    assert_eq!(sent, ["Bearer old", "Bearer new", "Bearer new"]);
}

#[tokio::test]
async fn a_401_for_a_token_that_cannot_be_renewed_asks_for_a_login() {
    let dir = tempfile::tempdir().unwrap();
    let (url, host) = Scripted::mount("revoked", |_| status(401));
    write_mcp_json(dir.path(), &json!({"mcpServers": {"s": {"url": url}}}));
    store_login(dir.path(), &url, "old");
    let Err(failure) = opener(dir.path()).open("s").await else {
        panic!("a refused token opened a session");
    };
    assert_eq!(
        failure,
        McpFailure::Mcp("needs a login: run `vigie mcp-auth login <server>`".to_owned())
    );
    assert_eq!(host.requests().len(), 1);
}

#[test]
fn a_config_that_is_missing_not_json_or_of_the_wrong_shape_is_refused_naming_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp.json");
    let exec = FakeExec::new();
    let shown = path.display();
    let refused = |path: &std::path::Path| match vigie_channels::mcp::mcp_server("x", path, &exec) {
        Err(McpFailure::Mcp(text)) => text,
        other => panic!("{other:?}"),
    };
    assert!(refused(&path).starts_with(&format!("{shown}: ")));
    std::fs::write(&path, "{ nope").unwrap();
    assert!(refused(&path).starts_with(&format!("{shown}: ")));
    std::fs::write(&path, r#"{"mcpServers": []}"#).unwrap();
    assert_eq!(
        refused(&path),
        format!("{shown}: mcpServers: expected an object")
    );
}

#[test]
fn a_failure_reads_as_its_message_whether_the_server_answered_or_not() {
    assert_eq!(McpFailure::Mcp("refused".to_owned()).to_string(), "refused");
    assert_eq!(
        McpFailure::Unreachable("connection refused".to_owned()).to_string(),
        "connection refused"
    );
}

#[derive(Debug)]
struct CallsOnly;

impl vigie_channels::mcp::McpSession for CallsOnly {
    fn call<'a>(
        &'a self,
        _: &'a str,
        _: &'a Map<String, Value>,
    ) -> vigie_channels::mcp::McpFuture<'a, Vec<Value>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }
}

#[tokio::test]
async fn a_session_that_only_calls_says_it_cannot_list_its_tools() {
    assert_eq!(
        CallsOnly.tools().await.unwrap_err(),
        McpFailure::Mcp("this MCP session cannot list its tools".to_owned())
    );
}

#[tokio::test]
async fn an_opened_session_lists_the_tools_its_server_offers() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _) = Scripted::mount("listing", |request| match method_of(request).as_str() {
        "initialize" => json_body(&json!({"jsonrpc": "2.0", "id": 0, "result": {}})),
        "notifications/initialized" => status(202),
        _ => call_result(&json!({"tools": [{"name": "a"}]})),
    });
    write_mcp_json(dir.path(), &json!({"mcpServers": {"s": {"url": url}}}));
    let session = opener(dir.path()).open("s").await.unwrap();
    assert_eq!(session.tools().await.unwrap(), [json!({"name": "a"})]);
}

#[tokio::test]
async fn a_login_store_that_cannot_be_read_stops_the_open_naming_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let (url, host) = Scripted::mount("corrupt", |_| status(200));
    write_mcp_json(dir.path(), &json!({"mcpServers": {"s": {"url": url}}}));
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("mcp-auth.json"), "[1]").unwrap();
    let Err(McpFailure::Mcp(text)) = opener(dir.path()).open("s").await else {
        panic!("opened over a corrupt login store");
    };
    assert!(text.contains("mcp-auth.json is not a record map"), "{text}");
    assert!(host.requests().is_empty());
}
