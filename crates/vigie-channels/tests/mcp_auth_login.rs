//! Logging out of an MCP server and the redirects no waiting login owns (`mcp_auth::login`).

#![allow(clippy::unwrap_used, clippy::panic)]

mod support;

use serde_json::json;
use support::{env_in, write_mcp_json};
use vigie_channels::mcp_auth::{AuthRecord, AuthStore, Logins, Redirect, logout};
use vigie_core::Error;

fn record(access: &str) -> AuthRecord {
    AuthRecord {
        access: access.to_owned(),
        ..AuthRecord::default()
    }
}

#[test]
fn logout_removes_only_that_servers_record_and_says_whether_there_was_one() {
    let dir = tempfile::tempdir().unwrap();
    write_mcp_json(
        dir.path(),
        &json!({"mcpServers": {
            "a": {"url": "https://a.example/mcp"},
            "b": {"url": "https://b.example/mcp"},
        }}),
    );
    let store = AuthStore::of(&dir.path().join("state"));
    store
        .update(|records| {
            records.insert("https://a.example/mcp".to_owned(), record("ta"));
            records.insert("https://b.example/mcp".to_owned(), record("tb"));
        })
        .unwrap();
    let env = env_in(dir.path());
    assert!(logout(&env, "a").unwrap());
    assert!(!logout(&env, "a").unwrap());
    let left = store.read().unwrap();
    assert_eq!(left.keys().collect::<Vec<_>>(), ["https://b.example/mcp"]);
}

#[test]
fn logout_of_a_server_the_config_does_not_hold_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    write_mcp_json(
        dir.path(),
        &json!({"mcpServers": {"local": {"command": "npx"}}}),
    );
    let Err(Error::NotFound(text)) = logout(&env_in(dir.path()), "local") else {
        panic!("a stdio server has no login");
    };
    assert_eq!(text, "mcp.json has no HTTP server named \"local\"");
}

#[tokio::test]
async fn a_redirect_without_state_or_for_no_waiting_login_is_refused_with_what_to_do() {
    let logins = Logins::default();
    assert_eq!(
        logins.finish(Redirect::default()).await.unwrap_err(),
        "the redirect carries no state"
    );
    let stray = Redirect {
        state: Some("never-started".to_owned()),
        code: Some("c".to_owned()),
        ..Redirect::default()
    };
    assert_eq!(
        logins.finish(stray).await.unwrap_err(),
        "no login waits for this redirect: start it again with `vigie mcp-auth login <server>`"
    );
    assert!(logins.notes().is_empty());
}

#[tokio::test]
async fn starting_a_login_to_an_unknown_server_is_not_found_and_leaves_no_note() {
    let dir = tempfile::tempdir().unwrap();
    write_mcp_json(
        dir.path(),
        &json!({"mcpServers": {"a": {"url": "https://a.example/mcp"}}}),
    );
    let logins = Logins::default();
    let Err(Error::NotFound(text)) = logins.start(&env_in(dir.path()), "zzz").await else {
        panic!("started a login to a server mcp.json lacks");
    };
    assert_eq!(text, "mcp.json has no HTTP server named \"zzz\"");
    assert!(logins.notes().is_empty());
}

#[tokio::test]
async fn a_login_started_with_a_listen_address_that_has_no_port_is_refused_before_any_request() {
    let dir = tempfile::tempdir().unwrap();
    write_mcp_json(
        dir.path(),
        &json!({"mcpServers": {"a": {"url": "https://a.invalid/mcp"}}}),
    );
    let env = env_in(dir.path()).with("VIGIE_LISTEN", "localhost");
    let logins = Logins::default();
    let Err(refused) = logins.start(&env, "a").await else {
        panic!("started a login whose redirect cannot be built");
    };
    assert_eq!(refused.message(), "listen \"localhost\" has no port");
    assert!(logins.notes().is_empty());
}
