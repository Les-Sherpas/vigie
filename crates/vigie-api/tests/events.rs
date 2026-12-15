//! `POST /v1/events` (spec §3.4): the bearer token and the signature headers, 401 on a bad signature or a time more
//! than 300 s off; a repeated id answers `{ok: true, duplicate: true}` with no second effect; a `ping` is recorded and
//! answered like any event. Also `GET /v1/health`'s outbox field, and `/v1/outbox`.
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
use support::{NOW, SERVICE, Server, deps, serve};
use tempfile::TempDir;
use vigie_core::{Env, FixedClock};
use vigie_hooks::sign::{Key, seconds, signature};
use vigie_testkit::webhook::Recorder;

struct World {
    server: Server,
    recorder: Recorder,
    key: Key,
    _dir: TempDir,
}

/// The API over a state dir holding the webhook key, its receiver the recorder.
fn world() -> World {
    let recorder = Recorder::start(Arc::new(FixedClock::new(NOW)));
    let dir = tempfile::tempdir().unwrap();
    recorder.write_key(&dir.path().join("state"));
    let env = Env::empty()
        .with("HOME", dir.path().to_str().unwrap())
        .with("VIGIE_UNDER_TEST", "1")
        .with(
            "VIGIE_STATE_DIR",
            dir.path().join("state").to_str().unwrap(),
        )
        .with(
            "VIGIE_CONFIG_DIR",
            dir.path().join("config").to_str().unwrap(),
        )
        .with("VIGIE_WEBHOOK_URL", &recorder.base);
    let mut deps = deps();
    Arc::get_mut(&mut deps).unwrap().env = env;
    let base = serve(vigie_api::app(Arc::clone(&deps)));
    World {
        key: Key::from_hex(&recorder.key).unwrap(),
        server: Server { base, deps },
        recorder,
        _dir: dir,
    }
}

fn body(id: &str, kind: &str, data: &Value) -> String {
    json!({"id": id, "type": kind, "ts": NOW, "data": data}).to_string()
}

impl World {
    /// Post `body` as event `id`, signed with `key` at `at`.
    async fn post_signed(&self, id: &str, body: &str, key: &Key, at: i64) -> (u16, Value) {
        let timestamp = at.to_string();
        let response = reqwest::Client::new()
            .post(format!("{}/v1/events", self.server.base))
            .header("authorization", format!("Bearer {SERVICE}"))
            .header("content-type", "application/json")
            .header("Vigie-Event-Id", id)
            .header("Vigie-Timestamp", &timestamp)
            .header(
                "Vigie-Signature",
                signature(key, &timestamp, id, body.as_bytes()),
            )
            .body(body.to_owned())
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        (status, response.json().unwrap())
    }

    async fn post(&self, id: &str, kind: &str, data: &Value) -> (u16, Value) {
        self.post_signed(id, &body(id, kind, data), &self.key, seconds(NOW))
            .await
    }

    fn paused(&self) -> Vec<String> {
        vigie_scout::pauses::list(&self.server.deps.db())
            .unwrap()
            .into_iter()
            .map(|p| p.reason)
            .collect()
    }
}

#[tokio::test]
async fn a_signed_event_is_applied_and_answers_ok() {
    let world = world();
    let (status, answer) = world
        .post(
            "E1",
            "scouts.paused",
            &json!({"reason": "section", "paused": true}),
        )
        .await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer, json!({"ok": true, "duplicate": false}));
    assert_eq!(world.paused(), ["section"]);
}

#[tokio::test]
async fn a_bad_signature_or_a_stale_time_is_401_and_does_nothing() {
    let world = world();
    let id = "E2";
    let pause = body(
        id,
        "scouts.paused",
        &json!({"reason": "stopped", "paused": true}),
    );
    let now = seconds(NOW);
    let wrong = Key::from_hex(&"ab".repeat(32)).unwrap();
    let (status, answer) = world.post_signed(id, &pause, &wrong, now).await;
    assert_eq!(
        (status, answer["error"].as_str().unwrap()),
        (401, "bad signature")
    );
    let (status, answer) = world.post_signed(id, &pause, &world.key, now - 301).await;
    assert_eq!(status, 401);
    assert_eq!(
        answer["error"],
        "stale timestamp: 301 s off this clock (at most 300)"
    );
    let (status, _) = world.post_signed(id, &pause, &world.key, now + 301).await;
    assert_eq!(status, 401);
    // Signed over another body.
    let timestamp = now.to_string();
    let response = reqwest::Client::new()
        .post(format!("{}/v1/events", world.server.base))
        .header("authorization", format!("Bearer {SERVICE}"))
        .header("Vigie-Event-Id", id)
        .header("Vigie-Timestamp", &timestamp)
        .header(
            "Vigie-Signature",
            signature(&world.key, &timestamp, id, b"{}"),
        )
        .body(pause.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
    // No signature headers at all.
    let response = reqwest::Client::new()
        .post(format!("{}/v1/events", world.server.base))
        .header("authorization", format!("Bearer {SERVICE}"))
        .body(pause.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
    let answer: Value = response.json().unwrap();
    assert_eq!(answer["error"], "missing Vigie-Event-Id header");
    assert!(world.paused().is_empty(), "nothing applied");
    // Exactly 300 s off is taken; a signed request without the bearer token is not.
    let (status, _) = world.post_signed(id, &pause, &world.key, now - 300).await;
    assert_eq!(status, 200);
    let response = reqwest::Client::new()
        .post(format!("{}/v1/events", world.server.base))
        .body(pause)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
}

#[tokio::test]
async fn a_repeated_id_answers_duplicate_with_no_second_effect() {
    let world = world();
    let data = json!({"reason": "stopped", "paused": true});
    assert_eq!(
        world.post("E3", "scouts.paused", &data).await,
        (200, json!({"ok": true, "duplicate": false}))
    );
    world
        .server
        .deps
        .db()
        .conn()
        .execute("DELETE FROM scout_pauses WHERE reason='stopped'", [])
        .unwrap();
    assert_eq!(
        world.post("E3", "scouts.paused", &data).await,
        (200, json!({"ok": true, "duplicate": true}))
    );
    assert!(world.paused().is_empty(), "not paused again");
}

#[tokio::test]
async fn a_body_that_is_no_event_is_400() {
    let world = world();
    let (status, answer) = world.post("E4", "ticket.reopened", &json!({})).await;
    assert_eq!(status, 400);
    assert_eq!(answer["error"], "unknown event type \"ticket.reopened\"");
    let (status, answer) = world
        .post_signed("E5", "nope", &world.key, seconds(NOW))
        .await;
    assert_eq!(status, 400);
    assert!(
        answer["error"]
            .as_str()
            .unwrap()
            .starts_with("not an event")
    );
}

#[tokio::test]
async fn a_ping_is_answered_like_any_event_and_sends_nothing() {
    let world = world();
    let (status, answer) = world.post("G1", "ping", &json!({})).await;
    assert_eq!(status, 200);
    assert_eq!(answer, json!({"ok": true, "duplicate": false}));
    assert!(world.recorder.received().is_empty());
    assert_eq!(
        vigie_hooks::outbox::list(&world.server.deps.db(), true)
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        world.post("G1", "ping", &json!({})).await,
        (200, json!({"ok": true, "duplicate": true}))
    );
}

#[tokio::test]
async fn ticket_events_link_and_close_through_the_route() {
    let world = world();
    let todo = vigie_testkit::seeds::add(&world.server.deps.db(), "fix", NOW);
    let (status, _) = world
        .post(
            "T1",
            "ticket.opened",
            &json!({"workspace": "/work/api", "slug": "fix", "todo_ids": [todo.id, "zz"]}),
        )
        .await;
    assert_eq!(status, 200);
    let read = |w: &World| {
        vigie_store::store::resolve_todo_id(&w.server.deps.db(), &todo.id, NOW)
            .unwrap()
            .state
    };
    assert_eq!(read(&world), "in_progress");
    let (status, answer) = world
        .post(
            "T2",
            "ticket.closed",
            &json!({"workspace": "/work/api", "slug": "fix", "closed_ts": NOW}),
        )
        .await;
    assert_eq!(
        (status, answer),
        (200, json!({"ok": true, "duplicate": false}))
    );
    assert_eq!(read(&world), "done");
}

#[tokio::test]
async fn health_shows_the_outbox() {
    let world = world();
    let health = |w: &World| {
        let base = w.server.base.clone();
        async move {
            reqwest::get(format!("{base}/v1/health"))
                .await
                .unwrap()
                .json::<Value>()
                .unwrap()
        }
    };
    let first = health(&world).await;
    assert_eq!(
        first["outbox"],
        json!({"pending": 0, "stuck": 0, "oldest_ts": null})
    );
    {
        let db = world.server.deps.db();
        db.tx(|conn| vigie_hooks::outbox::enqueue(conn, "scan.report", &json!({}), NOW - 5.0))
            .unwrap();
        db.tx(|conn| vigie_hooks::outbox::enqueue(conn, "scouts.paused", &json!({}), NOW))
            .unwrap();
        db.conn()
            .execute(
                "UPDATE outbox SET last_status=400, failed_ts=1 WHERE type='scan.report'",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO meta (key, value) VALUES ('imported_ts', '1')",
                [],
            )
            .unwrap();
    }
    let after = health(&world).await;
    assert_eq!(after["outbox"]["pending"], 2);
    assert_eq!(after["outbox"]["stuck"], 1);
    assert_eq!(after["outbox"]["oldest_ts"], NOW - 5.0);
    assert_eq!(after["scheduler"], "running");
}

#[tokio::test]
async fn the_outbox_lists_and_retries_through_the_api() {
    let world = world();
    let id = {
        let db = world.server.deps.db();
        let id = db
            .tx(|conn| {
                vigie_hooks::outbox::enqueue(conn, "scan.report", &json!({"source": "s"}), NOW)
            })
            .unwrap();
        db.conn()
            .execute(
                "UPDATE outbox SET last_status=422, last_error='HTTP 422', attempts=3, failed_ts=1",
                [],
            )
            .unwrap();
        id
    };
    let listed: Value = world
        .server
        .request("GET", "/v1/outbox")
        .send()
        .await
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], id.as_str());
    assert_eq!(listed[0]["stuck"], true);
    assert_eq!(listed[0]["last_error"], "HTTP 422");
    support::assert_fits("OutboxEvent", &listed[0]);
    let retried = world
        .server
        .request("POST", &format!("/v1/outbox/{id}/retry"))
        .send()
        .await
        .unwrap();
    assert_eq!(retried.status().as_u16(), 200);
    let retried: Value = retried.json().unwrap();
    assert_eq!(
        (
            retried["stuck"].clone(),
            retried["attempts"].clone(),
            retried["next_ts"].clone()
        ),
        (json!(false), json!(0), json!(NOW))
    );
    let missing = world
        .server
        .request("POST", "/v1/outbox/nope/retry")
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status().as_u16(), 404);
    let no_caller = world
        .server
        .with("POST", &format!("/v1/outbox/{id}/retry"), SERVICE, None)
        .send()
        .await
        .unwrap();
    assert_eq!(no_caller.status().as_u16(), 400);
}
