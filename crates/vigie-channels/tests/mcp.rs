//! The MCP client (`vigie_channels::mcp`). Its TS original had no test of its own: these are new, per the plan (layer 07,
//! Task 4): the config reader over a temp `mcp.json`, and [`Mcp`] over a loopback MCP server. The OAuth bearer a login
//! gives a session is Vigie's own (`mcp_auth.rs`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::Path;
use std::sync::Arc;

use serde_json::{Map, Value, json};
use vigie_channels::exec::{FakeExec, Ran};
use vigie_channels::mcp::{
    Endpoint, HttpMcpOpener, Mcp, McpFailure, McpOpener as _, mcp_config_path, mcp_server,
};
use vigie_core::Env;
use vigie_core::http::HttpClient;
use vigie_testkit::fake_mcp::{FakeMcpServer, ToolAnswer};

fn config(dir: &Path, cfg: &Value) -> std::path::PathBuf {
    let path = dir.join("mcp.json");
    std::fs::write(&path, cfg.to_string()).unwrap();
    path
}

#[test]
fn the_config_lives_in_vigies_config_dir_never_elsewhere() {
    assert_eq!(
        mcp_config_path(
            &Env::empty()
                .with("HOME", "/h")
                .with("VIGIE_CONFIG_DIR", "/c")
        )
        .unwrap(),
        Path::new("/c/mcp.json")
    );
    // Without the variable, the config dir under the home.
    assert_eq!(
        mcp_config_path(&Env::empty().with("HOME", "/h")).unwrap(),
        Path::new("/h/.config/vigie/mcp.json")
    );
}

#[test]
fn reads_mcp_servers_then_servers_when_it_is_empty_resolving_a_bang_header() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new().on("echo tok", Ran::ok("tok\n"));
    let path = config(
        dir.path(),
        &json!({"mcpServers": {"x": {"url": "http://127.0.0.1:1/mcp", "headers": {"X-Key": "!echo tok", "Plain": "p"}}},
                "servers": {"x": {"url": "http://elsewhere"}}}),
    );
    assert_eq!(
        mcp_server("x", &path, &exec).unwrap(),
        Endpoint {
            url: "http://127.0.0.1:1/mcp".to_owned(),
            headers: vec![
                ("X-Key".to_owned(), "tok".to_owned()),
                ("Plain".to_owned(), "p".to_owned())
            ],
            oauth: false,
        }
    );
    assert_eq!(exec.calls()[0].argv, ["/bin/sh", "-c", "echo tok"]);

    let path = config(
        dir.path(),
        &json!({"mcpServers": {}, "servers": {"x": {"url": "http://127.0.0.2:2/mcp", "oauth": {}}}}),
    );
    assert_eq!(
        mcp_server("x", &path, &exec).unwrap(),
        Endpoint {
            url: "http://127.0.0.2:2/mcp".to_owned(),
            headers: vec![],
            oauth: true,
        }
    );
}

#[test]
fn refuses_a_server_it_does_not_name_with_a_url_and_a_failing_header_command() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new().otherwise(Ran::code(1).with_err("boom\n"));
    let path = config(
        dir.path(),
        &json!({"mcpServers": {"y": {"url": "http://127.0.0.1:1"}, "nourl": {"headers": {}}}}),
    );
    for name in ["x", "nourl"] {
        assert_eq!(
            mcp_server(name, &path, &exec).unwrap_err(),
            McpFailure::Mcp(format!(
                "no '{name}' server with a url in {}",
                path.display()
            ))
        );
    }
    let path = config(
        dir.path(),
        &json!({"mcpServers": {"x": {"url": "http://127.0.0.1:1", "headers": {"X-Key": "!false"}}}}),
    );
    assert_eq!(
        mcp_server("x", &path, &exec).unwrap_err(),
        McpFailure::Mcp("header X-Key command failed: exit 1".to_owned())
    );
}

#[test]
fn headers_that_are_not_strings_are_refused_naming_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let exec = FakeExec::new();
    let path = config(
        dir.path(),
        &json!({"mcpServers": {"x": {"url": "http://127.0.0.1:1", "headers": {"X-Key": 1}},
                               "y": {"url": "http://127.0.0.1:1", "headers": ["X-Key"]}}}),
    );
    let shown = path.display();
    assert_eq!(
        mcp_server("x", &path, &exec).unwrap_err(),
        McpFailure::Mcp(format!("{shown}: x: header X-Key: expected a string"))
    );
    assert_eq!(
        mcp_server("y", &path, &exec).unwrap_err(),
        McpFailure::Mcp(format!("{shown}: y: headers: expected an object"))
    );
}

#[tokio::test]
async fn a_debug_names_the_headers_never_their_values() {
    let server = FakeMcpServer::start(tools);
    let endpoint = Endpoint {
        url: server.url.clone(),
        headers: vec![("Authorization".to_owned(), "Bearer sk-hidden".to_owned())],
        oauth: false,
    };
    let shown = format!("{endpoint:?}");
    assert!(shown.contains("Authorization"), "{shown}");
    assert!(!shown.contains("sk-hidden"), "{shown}");
    let mcp = Mcp::open(endpoint, http(), None).await.unwrap();
    let shown = format!("{mcp:?}");
    assert!(shown.contains("Authorization"), "{shown}");
    assert!(!shown.contains("sk-hidden"), "{shown}");
    assert!(!shown.contains("sess-1"), "{shown}");
}

#[tokio::test]
async fn an_initialize_answered_with_a_json_rpc_error_is_an_mcp_failure() {
    let server = FakeMcpServer::refusing_initialize(
        json!({"code": -32602, "message": "unsupported protocol version"}),
    );
    let endpoint = Endpoint {
        url: server.url.clone(),
        headers: vec![],
        oauth: false,
    };
    assert_eq!(
        Mcp::open(endpoint, http(), None).await.unwrap_err(),
        McpFailure::Mcp(
            r#"initialize: {"code":-32602,"message":"unsupported protocol version"}"#.to_owned()
        )
    );
    // It stops there: no `notifications/initialized`.
    assert_eq!(server.seen().len(), 1);
}

fn http() -> HttpClient {
    HttpClient::new(&Env::empty().with("VIGIE_UNDER_TEST", "1")).unwrap()
}

/// The tools the server of these cases answers.
fn tools(name: &str, _args: &Value) -> ToolAnswer {
    match name {
        "ok" => ToolAnswer::Sse(vec![
            "{\"a\":1}".to_owned(),
            "[2]".to_owned(),
            "Email sent! Message ID: 19".to_owned(),
        ]),
        "refused" => ToolAnswer::Refused("x".repeat(400)),
        "wide" => ToolAnswer::Refused("🙂".repeat(200)),
        "broken" => ToolAnswer::Texts(vec!["{\"a\": ".to_owned()]),
        "rpc" => ToolAnswer::Rpc(json!({"code": -32602, "message": "nope"})),
        _ => ToolAnswer::Status(502, "upstream down".to_owned()),
    }
}

#[tokio::test]
async fn opens_with_initialize_then_initialized_keeps_the_session_and_parses_each_text_content_or_keeps_its_prose()
 {
    let server = FakeMcpServer::start(tools);
    let endpoint = Endpoint {
        url: server.url.clone(),
        headers: vec![("X-Key".to_owned(), "tok".to_owned())],
        oauth: false,
    };
    let mcp = Mcp::open(endpoint, http(), None).await.unwrap();
    let mut args = Map::new();
    args.insert("q".to_owned(), json!(1));
    assert_eq!(
        mcp.call("ok", &args).await.unwrap(),
        [
            json!({"a": 1}),
            json!([2]),
            json!("Email sent! Message ID: 19")
        ]
    );

    let seen = server.seen();
    let methods: Vec<&str> = seen
        .iter()
        .map(|s| s.body["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        ["initialize", "notifications/initialized", "tools/call"]
    );
    assert_eq!(
        seen[0].body,
        json!({"id": 0, "jsonrpc": "2.0", "method": "initialize", "params": {
            "capabilities": {}, "clientInfo": {"name": "vigie", "version": "1"}, "protocolVersion": "2025-06-18"}})
    );
    let sessions: Vec<Option<&str>> = seen.iter().map(|s| s.session.as_deref()).collect();
    assert_eq!(sessions, [None, Some("sess-1"), Some("sess-1")]);
    assert!(
        seen.iter()
            .all(|s| s.user_agent.as_deref() == Some("vigie/1"))
    );
    assert!(seen.iter().all(|s| s.key.as_deref() == Some("tok")));
    assert_eq!(
        seen[2].body,
        json!({"id": 1, "jsonrpc": "2.0", "method": "tools/call", "params": {"arguments": {"q": 1}, "name": "ok"}})
    );
}

#[tokio::test]
async fn a_tool_error_a_json_rpc_error_and_a_bad_status_are_mcp_failures_and_no_reply_unreachable()
{
    let server = FakeMcpServer::start(tools);
    let endpoint = Endpoint {
        url: server.url.clone(),
        headers: vec![],
        oauth: false,
    };
    let mcp = Mcp::open(endpoint, http(), None).await.unwrap();
    let none = Map::new();
    assert_eq!(
        mcp.call("refused", &none).await.unwrap_err(),
        McpFailure::Mcp(format!("refused: {}", "x".repeat(300)))
    );
    // 300 UTF-16 code units: 150 characters of two each.
    assert_eq!(
        mcp.call("wide", &none).await.unwrap_err(),
        McpFailure::Mcp(format!("wide: {}", "🙂".repeat(150)))
    );
    assert_eq!(
        mcp.call("rpc", &none).await.unwrap_err(),
        McpFailure::Mcp(r#"rpc: {"code":-32602,"message":"nope"}"#.to_owned())
    );
    assert_eq!(
        mcp.call("gateway", &none).await.unwrap_err(),
        McpFailure::Mcp("HTTP Error 502: Bad Gateway".to_owned())
    );
    // A cut-off object is a failure, never a string.
    assert!(matches!(
        mcp.call("broken", &none).await.unwrap_err(),
        McpFailure::Mcp(_)
    ));

    let gone = Endpoint {
        url: format!("{}/mcp", vigie_testkit::dead_url()),
        headers: vec![],
        oauth: false,
    };
    assert!(matches!(
        Mcp::open(gone, http(), None).await.unwrap_err(),
        McpFailure::Unreachable(_)
    ));
}

/// The opener every live caller uses: the server named in `config/mcp.json`, its `!cmd` header run, then a session.
#[tokio::test]
async fn the_http_opener_opens_the_server_the_config_names_and_refuses_one_it_does_not() {
    let server = FakeMcpServer::start(tools);
    let home = tempfile::tempdir().unwrap();
    let env = Env::empty()
        .with("HOME", home.path().to_string_lossy())
        .with("VIGIE_UNDER_TEST", "1")
        .with(
            "VIGIE_STATE_DIR",
            home.path().join("state").to_string_lossy(),
        )
        .with(
            "VIGIE_CONFIG_DIR",
            home.path().join("config").to_string_lossy(),
        );
    let path = mcp_config_path(&env).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        json!({"mcpServers": {"fake": {"url": server.url, "headers": {"X-Key": "!echo tok"}}}})
            .to_string(),
    )
    .unwrap();
    let opener = HttpMcpOpener {
        env,
        exec: Arc::new(FakeExec::new().on("echo tok", Ran::ok("tok\n"))),
    };

    let session = opener.open("fake").await.unwrap();
    assert_eq!(
        session.call("ok", &Map::new()).await.unwrap(),
        [
            json!({"a": 1}),
            json!([2]),
            json!("Email sent! Message ID: 19")
        ]
    );
    assert!(
        server
            .seen()
            .iter()
            .all(|s| s.key.as_deref() == Some("tok") && s.authorization.is_none())
    );

    let Err(refused) = opener.open("other").await else {
        panic!("opened a server the config does not name");
    };
    assert_eq!(
        refused,
        McpFailure::Mcp(format!(
            "no 'other' server with a url in {}",
            path.display()
        ))
    );
}

#[tokio::test]
async fn tools_lists_the_servers_tools_as_it_describes_them() {
    let offered = vec![
        json!({"name": "get_events", "inputSchema": {"type": "object"}}),
        json!({"name": "manage_event", "description": "d", "inputSchema": {"type": "object"}}),
    ];
    let server = FakeMcpServer::start_listing(offered.clone(), tools);
    let endpoint = Endpoint {
        url: server.url.clone(),
        headers: Vec::new(),
        oauth: false,
    };
    let mcp = Mcp::open(endpoint, http(), None).await.unwrap();
    assert_eq!(mcp.tools().await.unwrap(), offered);
    let seen = server.seen();
    assert_eq!(
        seen.last().unwrap().body,
        json!({"id": 1, "jsonrpc": "2.0", "method": "tools/list", "params": {}})
    );
}
