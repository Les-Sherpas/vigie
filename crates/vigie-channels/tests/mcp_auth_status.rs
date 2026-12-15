//! Where each HTTP server of `config/mcp.json` stands (`mcp_auth::status`) and which logins the refresher renews
//! (`mcp_auth::refresher`), the servers answered in-process.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::json;
use support::{Scripted, env_in, status, write_mcp_json};
use vigie_channels::exec::{Exec, FakeExec, Ran};
use vigie_channels::mcp_auth::refresher::refresh_logins;
use vigie_channels::mcp_auth::status::{LOGIN_NEEDED, OK, UNREACHABLE, status_of, statuses};
use vigie_channels::mcp_auth::{AuthRecord, AuthStore, OAuthError, now_ms};
use vigie_core::Error;

fn no_exec() -> Arc<dyn Exec> {
    Arc::new(FakeExec::new())
}

fn login(url: &str, record: AuthRecord, dir: &std::path::Path) {
    AuthStore::of(&dir.join("state"))
        .update(|records| records.insert(url.to_owned(), record))
        .unwrap();
}

fn fresh(access: &str) -> AuthRecord {
    AuthRecord {
        access: access.to_owned(),
        expires: Some(now_ms() + 3_600_000),
        ..AuthRecord::default()
    }
}

#[tokio::test]
async fn a_server_with_its_own_authorization_is_asked_with_it_and_reports_what_it_answers() {
    let dir = tempfile::tempdir().unwrap();
    let (open, open_host) = Scripted::mount("st-open", |_| status(200));
    let (refused, _) = Scripted::mount("st-refused", |_| status(401));
    let (broken, _) = Scripted::mount("st-broken", |_| status(503));
    write_mcp_json(
        dir.path(),
        &json!({"mcpServers": {
            "open": {"url": open, "headers": {"authorization": "Bearer own"}},
            "refused": {"url": refused, "headers": {"Authorization": "Bearer own"}},
            "broken": {"url": broken, "headers": {"Authorization": "Bearer own"}},
        }}),
    );
    let got = statuses(&env_in(dir.path()), &no_exec(), &BTreeMap::new())
        .await
        .unwrap();
    let shown: Vec<_> = got
        .iter()
        .map(|s| (s.server.as_str(), s.status, s.detail.as_deref()))
        .collect();
    assert_eq!(
        shown,
        [
            ("open", OK, None),
            ("refused", LOGIN_NEEDED, None),
            ("broken", UNREACHABLE, Some("HTTP 503")),
        ]
    );
    let sent = open_host.requests();
    assert_eq!(sent[0].header("authorization"), Some("Bearer own"));
    assert_eq!(sent[0].method, "POST");
    let body: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(body["method"], "initialize");
}

#[tokio::test]
async fn a_server_without_a_login_is_asked_bare_and_a_401_carries_the_note_of_the_login_that_failed()
 {
    let dir = tempfile::tempdir().unwrap();
    let (url, host) = Scripted::mount("st-bare", |_| status(401));
    write_mcp_json(dir.path(), &json!({"mcpServers": {"gmail": {"url": url}}}));
    let notes = BTreeMap::from([("gmail".to_owned(), "the redirect did not come".to_owned())]);
    let got = status_of(&env_in(dir.path()), &no_exec(), &notes, "gmail")
        .await
        .unwrap();
    assert_eq!(
        (got.status, got.detail.as_deref()),
        (LOGIN_NEEDED, Some("the redirect did not come"))
    );
    assert_eq!(host.requests()[0].header("authorization"), None);
}

#[tokio::test]
async fn a_stored_login_is_sent_as_a_bearer_and_a_refusal_of_it_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let (good, good_host) = Scripted::mount("st-good", |_| status(200));
    let (stale, _) = Scripted::mount("st-stale", |_| status(401));
    login(&good, fresh("tok-good"), dir.path());
    login(&stale, fresh("tok-stale"), dir.path());
    write_mcp_json(
        dir.path(),
        &json!({"mcpServers": {"good": {"url": good}, "stale": {"url": stale}}}),
    );
    let notes = BTreeMap::from([(
        "stale".to_owned(),
        "ignored: a detail is already there".to_owned(),
    )]);
    let got = statuses(&env_in(dir.path()), &no_exec(), &notes)
        .await
        .unwrap();
    assert_eq!(
        (got[0].status, got[0].detail.as_deref()),
        (OK, None),
        "{got:?}"
    );
    assert_eq!(
        (got[1].status, got[1].detail.as_deref()),
        (LOGIN_NEEDED, Some("the server refused the stored token"))
    );
    assert_eq!(
        good_host.requests()[0].header("authorization"),
        Some("Bearer tok-good")
    );
}

#[tokio::test]
async fn a_login_that_expired_without_a_refresh_token_needs_a_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let (url, host) = Scripted::mount("st-expired", |_| status(200));
    login(
        &url,
        AuthRecord {
            access: "old".to_owned(),
            expires: Some(now_ms() - 1),
            ..AuthRecord::default()
        },
        dir.path(),
    );
    write_mcp_json(dir.path(), &json!({"mcpServers": {"s": {"url": url}}}));
    let got = status_of(&env_in(dir.path()), &no_exec(), &BTreeMap::new(), "s")
        .await
        .unwrap();
    assert_eq!((got.status, got.detail), (LOGIN_NEEDED, None));
    assert!(host.requests().is_empty(), "no request with a dead token");
}

#[tokio::test]
async fn a_server_nobody_answers_and_a_failing_header_command_are_unreachable_with_why() {
    let dir = tempfile::tempdir().unwrap();
    let dead = format!("{}/mcp", vigie_testkit::dead_url());
    write_mcp_json(
        dir.path(),
        &json!({"mcpServers": {
            "dead": {"url": dead},
            "cmd": {"url": "http://cmd.fake/mcp", "headers": {"X-Key": "!fail-me"}},
        }}),
    );
    let exec: Arc<dyn Exec> = Arc::new(FakeExec::new().otherwise(Ran::code(3)));
    let got = statuses(&env_in(dir.path()), &exec, &BTreeMap::new())
        .await
        .unwrap();
    assert_eq!(got[0].status, UNREACHABLE);
    assert!(
        got[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("Connection refused"),
        "{got:?}"
    );
    assert_eq!(
        (got[1].status, got[1].detail.as_deref()),
        (UNREACHABLE, Some("header X-Key command failed: exit 3"))
    );
}

#[tokio::test]
async fn only_http_servers_are_listed_and_an_unknown_name_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _) = Scripted::mount("st-only", |_| status(200));
    write_mcp_json(
        dir.path(),
        &json!({"mcpServers": {
            "stdio": {"command": "npx", "args": []},
            "off": {"url": url, "enabled": false},
            "on": {"url": url},
        }}),
    );
    let env = env_in(dir.path());
    let got = statuses(&env, &no_exec(), &BTreeMap::new()).await.unwrap();
    assert_eq!(
        got.iter().map(|s| s.server.as_str()).collect::<Vec<_>>(),
        ["on"]
    );
    let Err(Error::NotFound(text)) = status_of(&env, &no_exec(), &BTreeMap::new(), "stdio").await
    else {
        panic!("a stdio server has no HTTP status");
    };
    assert_eq!(text, "mcp.json has no HTTP server named \"stdio\"");
}

#[tokio::test]
async fn the_refresher_reads_every_stored_login_of_a_configured_server_and_skips_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    write_mcp_json(
        dir.path(),
        &json!({"mcpServers": {
            "kept": {"url": "https://kept.example/mcp"},
            "lapsed": {"url": "https://lapsed.example/mcp"},
            "never": {"url": "https://never.example/mcp"},
        }}),
    );
    login("https://kept.example/mcp", fresh("a"), dir.path());
    login(
        "https://lapsed.example/mcp",
        AuthRecord {
            access: "b".to_owned(),
            expires: Some(now_ms() + 1_000),
            ..AuthRecord::default()
        },
        dir.path(),
    );
    login("https://gone.example/mcp", fresh("c"), dir.path());
    let got = refresh_logins(&env_in(dir.path())).await.unwrap();
    assert_eq!(
        got,
        [
            ("kept".to_owned(), Ok(())),
            ("lapsed".to_owned(), Err(OAuthError::NeedsLogin)),
        ]
    );
}

#[tokio::test]
async fn the_refresher_with_no_logins_renews_nothing() {
    let dir = tempfile::tempdir().unwrap();
    write_mcp_json(
        dir.path(),
        &json!({"mcpServers": {"s": {"url": "https://s.example/mcp"}}}),
    );
    assert_eq!(refresh_logins(&env_in(dir.path())).await.unwrap(), vec![]);
}

#[tokio::test]
async fn a_login_store_that_cannot_be_read_makes_the_server_unreachable_with_the_files_name() {
    let dir = tempfile::tempdir().unwrap();
    let (url, host) = Scripted::mount("st-corrupt", |_| status(200));
    write_mcp_json(dir.path(), &json!({"mcpServers": {"s": {"url": url}}}));
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("mcp-auth.json"), "[1]").unwrap();
    let got = status_of(&env_in(dir.path()), &no_exec(), &BTreeMap::new(), "s")
        .await
        .unwrap();
    assert_eq!(got.status, UNREACHABLE);
    assert!(
        got.detail
            .as_deref()
            .unwrap()
            .contains("mcp-auth.json is not a record map"),
        "{got:?}"
    );
    assert!(host.requests().is_empty());
}
