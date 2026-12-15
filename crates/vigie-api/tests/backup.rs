//! `POST /v1/backup` (spec §1.6): one sealed backup now, for the user's CLI alone, over a real state dir.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::sync::{Arc, Mutex};

use serde_json::json;
use support::{CLI, SERVICE, Server, tokens};
use vigie_api::{ApiDeps, app_with};
use vigie_core::FixedClock;
use vigie_testkit::channels::Keys;

/// A served API over the world's state dir db and environment: its state dir holds the backups.
fn world() -> (Keys, Server) {
    let keys = Keys::new();
    let deps = Arc::new(ApiDeps {
        db: Arc::new(Mutex::new(keys.state_db())),
        clock: Arc::new(FixedClock::new(1_800_000_000.5)),
        env: keys.env().clone(),
        tokens: tokens(),
    });
    let base = support::serve(app_with(
        Arc::clone(&deps),
        vigie_api::settings::Providers::default(),
    ));
    (keys, Server { base, deps })
}

#[tokio::test]
async fn the_user_takes_a_backup_and_the_answer_names_the_sealed_file() {
    let (keys, server) = world();
    let answer = server.post("/v1/backup", &json!({})).await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    let body = answer.json();
    let file = keys.state_dir().join("backups/vigie-2027-01-15.tar.age");
    assert_eq!(body["file"], file.to_string_lossy().as_ref());
    assert!(file.is_file());
    assert!(
        body["parts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "state/vigie.db")
    );

    // The CLI token is the user whatever the header says.
    let cli = server
        .with("POST", "/v1/backup", CLI, Some("main@/work/api"))
        .send()
        .await
        .unwrap();
    assert_eq!(cli.status(), 200);
}

#[tokio::test]
async fn any_caller_but_the_user_is_refused_and_writes_nothing() {
    let (keys, server) = world();
    for caller in ["main@/work/api", "session:ann@/work/api", "service"] {
        let refused = server
            .with("POST", "/v1/backup", SERVICE, Some(caller))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), 409, "{caller}");
    }
    let none = server
        .with("POST", "/v1/backup", SERVICE, None)
        .send()
        .await
        .unwrap();
    assert_eq!(none.status(), 400);
    assert!(!keys.state_dir().join("backups").exists());
}
