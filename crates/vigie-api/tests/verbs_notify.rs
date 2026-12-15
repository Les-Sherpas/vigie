//! `vigie notify` and `vigie notify-sync` through `POST /v1/verb`, with the ntfy server answered in-process.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use support::{SERVICE, Server, answer, server_in};
use vigie_core::Env;
use vigie_core::http::{HostFuture, HostRequest, InProcessHost, RawReply};

struct Ntfy {
    status: u16,
    seen: Mutex<Vec<HostRequest>>,
}

impl InProcessHost for Ntfy {
    fn handle(&self, request: HostRequest) -> HostFuture {
        self.seen.lock().unwrap().push(request);
        Box::pin(std::future::ready(Ok(RawReply {
            status: self.status,
            headers: Vec::new(),
            body: "{}".to_owned(),
        })))
    }
}

fn world(ntfy_url: Option<&str>, extra: &[(&str, &str)]) -> (tempfile::TempDir, Server) {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    if let Some(url) = ntfy_url {
        std::fs::write(
            config.join("channels.json"),
            json!({"ntfy": {"url": url, "topic": "vigie"}}).to_string(),
        )
        .unwrap();
    }
    let mut env = Env::empty()
        .with("HOME", dir.path().to_string_lossy())
        .with("VIGIE_UNDER_TEST", "1")
        .with(
            "VIGIE_STATE_DIR",
            dir.path().join("state").to_string_lossy(),
        )
        .with("VIGIE_CONFIG_DIR", config.to_string_lossy());
    for (name, value) in extra {
        env = env.with(name, *value);
    }
    let server = server_in(env);
    (dir, server)
}

async fn verb(s: &Server, argv: &[&str]) -> Value {
    answer(
        s.with("POST", "/v1/verb", SERVICE, Some("user"))
            .json(&json!({ "argv": argv })),
    )
    .await
    .json()
}

fn stdout(ran: &Value) -> Value {
    serde_json::from_str(ran["stdout"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn a_push_with_no_ntfy_configured_is_refused_as_off() {
    let (_dir, s) = world(None, &[]);
    let ran = verb(&s, &["notify", "--title", "t", "--message", "m"]).await;
    assert_eq!(ran["code"], 1);
    assert_eq!(stdout(&ran)["error"], "off");
}

#[tokio::test]
async fn a_push_reaches_the_configured_ntfy_with_its_title_and_message() {
    let host = Arc::new(Ntfy {
        status: 200,
        seen: Mutex::default(),
    });
    let base = vigie_testkit::mount_unique("ntfy", host.clone());
    let (_dir, s) = world(Some(&base), &[]);
    let ran = verb(
        &s,
        &["notify", "--title", "Scout", "--message", "2 findings"],
    )
    .await;
    assert_eq!(ran["code"], 0, "{ran}");
    assert_eq!(stdout(&ran), json!({"notify": "sent"}));
    let seen = host.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "POST");
    let pushed: Value = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!(pushed["topic"], "vigie");
    assert_eq!(pushed["title"], "Scout");
    assert_eq!(pushed["message"], "2 findings");
}

#[tokio::test]
async fn a_push_ntfy_turns_away_is_a_refusal_not_a_success() {
    let host = Arc::new(Ntfy {
        status: 403,
        seen: Mutex::default(),
    });
    let base = vigie_testkit::mount_unique("ntfy-no", host);
    let (_dir, s) = world(Some(&base), &[]);
    let ran = verb(&s, &["notify", "--title", "t", "--message", "m"]).await;
    assert_eq!(ran["code"], 1);
    assert!(
        stdout(&ran)["error"].as_str().unwrap().contains("403"),
        "{ran}"
    );
}

#[tokio::test]
async fn notify_sync_with_an_external_collector_that_is_not_installed_says_so() {
    let missing = "/nonexistent/vigie-notify-collector";
    let (_dir, s) = world(None, &[("VIGIE_NOTIFY_SYNC", missing)]);
    let ran = verb(&s, &["notify-sync"]).await;
    assert_eq!(ran["code"], 0, "{ran}");
    assert_eq!(
        stdout(&ran),
        json!({"skipped": format!("{missing} not installed")})
    );
}
