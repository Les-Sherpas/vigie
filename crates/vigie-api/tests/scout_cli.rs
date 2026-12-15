//! `vigie scout add|remove` through `POST /v1/verb`, the verbs behind Settings → Scout's source list: the main
//! session's or the user's.A session is
//! here a `Vigie-Caller` header.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use serde_json::{Value, json};
use support::{SERVICE, Server, answer, server};

const MAIN: &str = "main@/test/scout";
const ANN: &str = "session:ann@/test/scout";

/// `vigie scout <verb> --source <source>` as `caller`: exit code and stdout as JSON (null when empty), stderr.
async fn scout(s: &Server, caller: &str, verb: &str, source: &str) -> (i64, Value, String) {
    let reply = answer(
        s.with("POST", "/v1/verb", SERVICE, Some(caller))
            .json(&json!({ "argv": ["scout", verb, "--source", source] })),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let body = reply.json();
    let stdout = body["stdout"].as_str().unwrap();
    let out = if stdout.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(stdout).unwrap()
    };
    (
        body["code"].as_i64().unwrap(),
        out,
        body["stderr"].as_str().unwrap().to_owned(),
    )
}

#[tokio::test]
async fn add_lists_a_source_once_for_the_user_or_the_main_and_refuses_any_other_session() {
    let s = server();
    let (code, out, err) = scout(&s, ANN, "add", "whatsapp").await;
    assert_eq!(code, 1, "{err}");
    assert_eq!(
        out["error"],
        "only the main session or the user runs `vigie scout add` (you are ann)"
    );
    let (code, out, err) = scout(&s, "user", "add", "whatsapp").await;
    assert_eq!(
        (code, out),
        (
            0,
            json!({ "listed": ["slack", "gmail-work", "gmail-perso", "whatsapp"] })
        ),
        "{err}"
    );
    let (code, out, err) = scout(&s, MAIN, "add", "imessage").await;
    assert_eq!(
        (code, out),
        (
            0,
            json!({ "listed": ["slack", "gmail-work", "gmail-perso", "whatsapp", "imessage"] })
        ),
        "{err}"
    );
    let (code, out, err) = scout(&s, "user", "add", "slack").await;
    assert_eq!(code, 1, "{err}");
    assert_eq!(out["error"], "slack is already listed");
    let (code, _, err) = scout(&s, "user", "add", "telegram").await;
    assert_eq!(code, 2);
    assert!(err.contains("invalid value 'telegram'"), "{err}");
}

#[tokio::test]
async fn remove_takes_a_listed_source_off_for_the_user_or_the_main_and_refuses_any_other_session() {
    let s = server();
    let (code, out, err) = scout(&s, ANN, "remove", "slack").await;
    assert_eq!(code, 1, "{err}");
    assert_eq!(
        out["error"],
        "only the main session or the user runs `vigie scout remove` (you are ann)"
    );
    let (code, out, err) = scout(&s, "user", "remove", "whatsapp").await;
    assert_eq!(code, 1, "{err}");
    assert_eq!(out["error"], "whatsapp is not listed");
    let (code, out, err) = scout(&s, "user", "remove", "slack").await;
    assert_eq!(
        (code, out),
        (
            0,
            json!({ "listed": ["gmail-work", "gmail-perso"], "disabled": false })
        ),
        "{err}"
    );
    let (code, out, err) = scout(&s, MAIN, "remove", "gmail-work").await;
    assert_eq!(
        (code, out),
        (0, json!({ "listed": ["gmail-perso"], "disabled": false })),
        "{err}"
    );
    let (code, _, err) = scout(&s, "user", "remove", "telegram").await;
    assert_eq!(code, 2);
    assert!(err.contains("invalid value 'telegram'"), "{err}");
}

#[tokio::test]
async fn enable_and_disable_switch_a_listed_source_and_show_and_sources_read_it_back() {
    let s = server();
    let (code, out, err) = scout(&s, "user", "enable", "slack").await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(out["cron"], "scout-scan:slack", "{out}");
    assert_eq!(out["already"], false, "{out}");
    let (_, out, _) = scout(&s, "user", "enable", "slack").await;
    assert_eq!(out["already"], true, "{out}");
    let (code, out, err) = scout(&s, MAIN, "show", "slack").await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(out["source"], "slack", "{out}");
    let (code, out, err) = scout(&s, "user", "disable", "slack").await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(out["source"], "slack", "{out}");
    assert_eq!(out["was_on"], true, "{out}");
    let (_, out, _) = scout(&s, "user", "disable", "slack").await;
    assert_eq!(out["was_on"], false, "{out}");
    let reply = answer(
        s.with("POST", "/v1/verb", SERVICE, Some("user"))
            .json(&json!({ "argv": ["scout", "sources"] })),
    )
    .await;
    let body = reply.json();
    assert_eq!(body["code"], 0, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(body["stdout"].as_str().unwrap()).unwrap(),
        json!({ "listed": ["slack", "gmail-work", "gmail-perso"] })
    );
    let (code, out, _) = scout(&s, ANN, "enable", "slack").await;
    assert_eq!(code, 1);
    assert_eq!(
        out["error"],
        "only the main session or the user runs `vigie scout enable` (you are ann)"
    );
}
