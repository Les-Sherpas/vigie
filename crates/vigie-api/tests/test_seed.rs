//! `POST /v1/test/seed` (spec §10.3): 404 unless `vigied` runs with `VIGIE_TEST_SEED=1`, not in the document; with it,
//! the e2e harness's rows written straight into `vigie.db`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use support::reqwest;

use std::sync::Arc;

use serde_json::{Value, json};
use support::{Server, deps, serve};
use vigie_core::Env;

fn server(seed: bool) -> Server {
    let mut deps = deps();
    if seed {
        Arc::get_mut(&mut deps).unwrap().env = Env::empty()
            .with("VIGIE_UNDER_TEST", "1")
            .with("VIGIE_TEST_SEED", "1");
    }
    let base = serve(vigie_api::app(Arc::clone(&deps)));
    Server { base, deps }
}

#[tokio::test]
async fn without_the_env_var_the_route_is_404_as_a_path_that_is_not_served() {
    let server = server(false);
    let nothing = server
        .post("/v1/test/seed", &json!({"todos": [{"id": "B"}]}))
        .await;
    assert_eq!(nothing.status, 404);
    assert_eq!(nothing.error(), "no route POST /v1/test/seed");
    let other = server.post("/v1/nowhere", &json!({})).await;
    assert_eq!(other.error(), "no route POST /v1/nowhere");
    // not even a malformed body is a 400 before the 404
    let malformed =
        support::answer(server.request("POST", "/v1/test/seed").body("{not json")).await;
    assert_eq!(malformed.status, 404);
    assert_eq!(server.get("/v1/todos?limit=0").await.json()["total"], 0);
    // another value of the variable is not 1
    let mut deps = deps();
    Arc::get_mut(&mut deps).unwrap().env = Env::empty()
        .with("VIGIE_UNDER_TEST", "1")
        .with("VIGIE_TEST_SEED", "yes");
    let base = serve(vigie_api::app(deps));
    let off = Server {
        base,
        deps: support::deps(),
    };
    assert_eq!(off.post("/v1/test/seed", &json!({})).await.status, 404);
}

#[tokio::test]
async fn it_is_not_in_the_document_and_needs_the_token() {
    assert!(
        vigie_api::openapi::document()["paths"]
            .get("/v1/test/seed")
            .is_none()
    );
    let server = server(true);
    let response = reqwest::Client::new()
        .post(format!("{}/v1/test/seed", server.base))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
}

#[tokio::test]
async fn with_the_env_var_the_fixture_is_written_and_the_inbox_reads_it() {
    let server = server(true);
    let seed = json!({
        "todos": [
            {"id": "BAA", "title": "Slack thread", "text": "Marie asked", "source": "slack", "state": "new", "level": "HIGH",
             "created_ts": 1_799_999_000.0, "seen_ts": null, "channel": "slack", "cited_ts": 1_799_998_900.0},
            {"id": "BAB", "title": "Typed in the panel", "text": "text", "state": "done", "state_ts": 1_799_999_500.0},
            {"id": "BAC", "title": "In hand", "text": "t", "state": "in_progress"}
        ],
        "events": [
            {"todo_id": "BAA", "ts": 1_799_999_000.0, "state": "new", "level": "HIGH"},
            {"todo_id": "BAB", "ts": 1_799_999_500.0, "state": "done"}
        ],
        "sources": [
            {"todo_id": "BAA", "channel": "slack", "msg_id": "C1:1.1", "sender": "Marie", "msg_ts": 1_799_998_900.0}
        ],
        "links": [
            {"todo_id": "BAC", "workspace": "/work/api", "slug": "fix-it", "closed": false},
            {"todo_id": "BAB", "workspace": "/work/api", "slug": "done-it", "closed": true}
        ],
        "scans": [{"source": "slack", "scan_start_ts": 1.0, "scan_end_ts": 2.0}],
        "schedules": [{"name": "scout-scan:slack", "action": "scout.scan", "arg": "slack", "schedule": "*/10 * * * *", "next_run": 1_800_000_600.0}],
        "id_seq": 3000
    });
    let before = server.get("/v1/todos/generation").await.json()["generation"]
        .as_i64()
        .unwrap();
    let answer = server.post("/v1/test/seed", &seed).await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    assert_eq!(
        answer.json(),
        json!({"seeded": {"todos": 3, "events": 2, "sources": 1, "links": 2, "scans": 1, "schedules": 1, "id_seq": 1}})
    );

    let page = server.get("/v1/todos").await.json();
    assert_eq!(page["total"], 3);
    assert_eq!(page["summary"]["bands"]["needs"], 1);
    assert_eq!(page["summary"]["bands"]["hand"], 1);
    assert_eq!(page["summary"]["bands"]["closed"], 1);
    let ids: Vec<&str> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert!(
        ids.contains(&"BAA") && ids.contains(&"BAB") && ids.contains(&"BAC"),
        "{ids:?}"
    );
    let listed = server.get("/v1/todos/BAA").await.json();
    assert_eq!(listed["sources"][0]["sender"], "Marie");
    assert_eq!(listed["level"], "HIGH");
    let links = server.get("/v1/links").await.json();
    assert_eq!(links.as_array().unwrap().len(), 2);
    let open = server.get("/v1/links?open=1").await.json();
    assert_eq!(open.as_array().unwrap().len(), 1);
    assert_eq!(open[0]["slug"], "fix-it");
    let schedules = server.get("/v1/schedules").await.json();
    assert!(schedules.to_string().contains("scout-scan:slack"));
    // the counter continues from the seed's, and the write counts as a change for the stream
    let after = server.get("/v1/todos/generation").await.json()["generation"]
        .as_i64()
        .unwrap();
    assert!(after > before);
    let made = server
        .post("/v1/todos", &json!({"title": "A brand new finding", "text": "Typed after the seed, with words nothing seeded shares", "source": "panel", "recorded_by": "panel"}))
        .await;
    assert_eq!(made.status, 200, "{}", made.text());
    let new_id = made.json()["id"].as_str().unwrap().to_owned();
    assert_eq!(vigie_core::ids::decode(&new_id), Some(3001));
}

#[tokio::test]
async fn a_seed_that_does_not_fit_is_400_and_writes_nothing() {
    let server = server(true);
    let bad_state = server
        .post(
            "/v1/test/seed",
            &json!({"todos": [{"id": "BAA", "state": "nonsense"}]}),
        )
        .await;
    assert_eq!(bad_state.status, 400, "{}", bad_state.text());
    assert!(
        bad_state.error().contains("the seed does not fit"),
        "{}",
        bad_state.error()
    );
    let unknown = server
        .post(
            "/v1/test/seed",
            &json!({"todos": [{"id": "BAA", "colour": "red"}]}),
        )
        .await;
    assert_eq!(unknown.status, 400);
    assert!(unknown.error().contains("colour"), "{}", unknown.error());
    let orphan_link = server
        .post(
            "/v1/test/seed",
            &json!({"todos": [{"id": "BAB"}], "links": [{"todo_id": "ZZZ", "workspace": "w", "slug": "s"}]}),
        )
        .await;
    assert_eq!(orphan_link.status, 400);
    let twice = server
        .post(
            "/v1/test/seed",
            &json!({"todos": [{"id": "BAD"}, {"id": "BAD"}]}),
        )
        .await;
    assert_eq!(twice.status, 400);
    // one transaction: the todo before the failing row is not there
    let total: Value = server.get("/v1/todos?limit=0").await.json();
    assert_eq!(total["total"], 0);
}
