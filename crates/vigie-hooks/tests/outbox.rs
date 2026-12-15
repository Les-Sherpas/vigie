//! The webhook outbox (spec §3.3): rows written in the change's own transaction (`todo.closed`, `todos.changed`
//! coalesced, the scan's report), and the sender's rule: 2xx delivered, a 4xx other
//! than 401/408/429 failed for good with its error, anything else tried again after the configured backoff until the
//! configured retries are spent (then failed and kept), oldest `next_ts` first; with no webhook configured nothing is
//! delivered and nothing waits.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::sync::Arc;

use serde_json::{Value, json};
use support::World;
use vigie_core::{Error, FakeClock};
use vigie_db::Db;
use vigie_hooks::OutboxReporter;
use vigie_hooks::outbox::{self, Row, enqueue, health, list, retry};
use vigie_hooks::sender::{Outcome, prune};
use vigie_scout::reporter::{ScanReport, ScanReporter};
use vigie_store::generation::{bump, current};
use vigie_store::store::{set_todo_level, set_todo_state};
use vigie_testkit::db::{T0, base_db, count};
use vigie_testkit::seeds::add;

fn of_kind(db: &Db, kind: &str) -> Vec<Row> {
    list(db, true)
        .unwrap()
        .into_iter()
        .filter(|r| r.kind == kind)
        .collect()
}

#[test]
fn a_todo_moved_to_a_closed_state_queues_todo_closed() {
    let db = base_db();
    let todo = add(&db, "pay the rent", T0);
    set_todo_state(&db, &todo.id, "in_progress", None, T0 + 1.0).unwrap();
    assert_eq!(of_kind(&db, "todo.closed").len(), 0);
    set_todo_state(&db, &todo.id, "done", None, T0 + 2.0).unwrap();
    // The same state again moves nothing: no second event.
    set_todo_state(&db, &todo.id, "done", Some("again"), T0 + 3.0).unwrap();
    set_todo_state(&db, &todo.id, "noise", None, T0 + 4.0).unwrap();
    let closed = of_kind(&db, "todo.closed");
    assert_eq!(
        closed.iter().map(|r| r.data.clone()).collect::<Vec<_>>(),
        [
            json!({"todo_id": todo.id, "state": "done", "ts": T0 + 2.0}),
            json!({"todo_id": todo.id, "state": "noise", "ts": T0 + 4.0}),
        ]
    );
    assert_eq!(closed[0].created_ts, T0 + 2.0);
    assert_eq!(closed[0].next_ts, T0 + 2.0);
    assert_eq!(closed[0].id.len(), 26);
    for state in ["cancelled", "stale"] {
        let other = add(&db, state, T0);
        set_todo_state(&db, &other.id, state, None, T0 + 5.0).unwrap();
        assert_eq!(
            of_kind(&db, "todo.closed").last().unwrap().data["state"],
            state
        );
    }
}

#[test]
fn todos_changed_coalesces_to_the_newest_generation() {
    let db = base_db();
    let todo = add(&db, "one", T0);
    set_todo_level(&db, &todo.id, vigie_core::levels::Level::High, T0 + 1.0).unwrap();
    add(&db, "two", T0 + 2.0);
    let changed = of_kind(&db, "todos.changed");
    assert_eq!(changed.len(), 1, "{changed:?}");
    assert_eq!(
        changed[0].data,
        json!({"generation": current(&db).unwrap()})
    );
    assert_eq!(changed[0].coalesce_key.as_deref(), Some("todos"));
    assert_eq!(changed[0].next_ts, 0.0, "due at once, whatever the clock");
}

#[test]
fn a_coalesced_row_replaces_only_the_undelivered_and_keeps_its_retry_place() {
    let db = base_db();
    add(&db, "one", T0);
    let first = of_kind(&db, "todos.changed").remove(0);
    // Tried twice and failed: the next row inherits the attempts and the wait.
    db.conn()
        .execute(
            "UPDATE outbox SET attempts=2, next_ts=?, last_status=503 WHERE id=?",
            rusqlite::params![T0 + 60.0, first.id],
        )
        .unwrap();
    add(&db, "two", T0 + 1.0);
    let rows = of_kind(&db, "todos.changed");
    assert_eq!(rows.len(), 1);
    assert_ne!(rows[0].id, first.id);
    assert_eq!((rows[0].attempts, rows[0].next_ts), (2, T0 + 60.0));
    // A delivered row and a stuck row stay; the new one is beside them.
    db.conn()
        .execute(
            "UPDATE outbox SET delivered_ts=? WHERE id=?",
            rusqlite::params![T0 + 2.0, rows[0].id],
        )
        .unwrap();
    add(&db, "three", T0 + 3.0);
    let stuck = of_kind(&db, "todos.changed")
        .into_iter()
        .find(|r| r.delivered_ts.is_none())
        .unwrap();
    db.conn()
        .execute(
            "UPDATE outbox SET last_status=400, last_error='HTTP 400', failed_ts=1 WHERE id=?",
            [&stuck.id],
        )
        .unwrap();
    add(&db, "four", T0 + 4.0);
    let rows = of_kind(&db, "todos.changed");
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(rows.iter().filter(|r| r.stuck).count(), 1);
    assert_eq!(rows.iter().filter(|r| r.delivered_ts.is_some()).count(), 1);
    assert_eq!(
        rows.iter()
            .find(|r| !r.stuck && r.delivered_ts.is_none())
            .unwrap()
            .data,
        json!({"generation": current(&db).unwrap()})
    );
}

#[test]
fn the_webhook_and_its_write_roll_back_together() {
    let db = base_db();
    let todo = add(&db, "kept", T0);
    let before = count(&db, "SELECT count(*) FROM outbox");
    let failed: Result<(), Error> = db.tx(|conn| {
        conn.execute("UPDATE todos SET state='done' WHERE id=?", [&todo.id])?;
        bump(conn)?;
        outbox::todo_closed(conn, &todo.id, "done", T0 + 1.0)?;
        Err(Error::internal("the write failed after its webhook"))
    });
    assert!(failed.is_err());
    assert_eq!(count(&db, "SELECT count(*) FROM outbox"), before);
    assert_eq!(
        count(&db, "SELECT count(*) FROM outbox WHERE type='todo.closed'"),
        0
    );
    // A refused store write leaves no row either.
    assert!(set_todo_state(&db, &todo.id, "ask", None, T0 + 2.0).is_err());
    assert_eq!(count(&db, "SELECT count(*) FROM outbox"), before);
}

#[test]
fn a_row_is_written_inside_a_transaction_only() {
    let db = base_db();
    assert!(enqueue(db.conn(), "scan.report", &json!({}), T0).is_err());
    assert_eq!(count(&db, "SELECT count(*) FROM outbox"), 0);
}

#[test]
fn the_reporter_queues_a_scan_report() {
    let db = base_db();
    let reporter = OutboxReporter::new(Arc::new(FakeClock::new(T0)));
    reporter
        .scan_report(
            &db,
            &ScanReport {
                source: "slack".into(),
                text: "3 judge failures".into(),
            },
        )
        .unwrap();
    let rows = list(&db, false).unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| (r.kind.as_str(), r.data.clone()))
            .collect::<Vec<_>>(),
        [(
            "scan.report",
            json!({"source": "slack", "text": "3 judge failures"})
        )]
    );
}

fn queue(world: &World, kind: &str, data: &Value) -> String {
    let now = world.now();
    world
        .db()
        .tx(|conn| enqueue(conn, kind, data, now))
        .unwrap()
}

#[tokio::test]
async fn a_2xx_delivers_the_signed_event() {
    let world = World::new();
    let id = queue(
        &world,
        "scan.report",
        &json!({"source": "slack", "text": "stopped"}),
    );
    let attempts = world.sender.tick().await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].outcome, Outcome::Delivered { status: 200 });
    let got = world.recorder.received();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].refused, None);
    assert_eq!(got[0].id.as_deref(), Some(id.as_str()));
    assert_eq!(got[0].timestamp.as_deref(), Some("1800000000"));
    assert_eq!(
        got[0].event(),
        json!({"id": id, "type": "scan.report", "ts": T0, "data": {"source": "slack", "text": "stopped"}})
    );
    let row = outbox::get(&world.db(), &id).unwrap().unwrap();
    assert_eq!(
        (row.delivered_ts, row.attempts, row.last_status),
        (Some(T0), 1, Some(200))
    );
    assert_eq!(health(&world.db()).unwrap().pending, 0);
    // Delivered: never sent again.
    world.advance(600.0);
    assert_eq!(world.sender.tick().await.unwrap().len(), 0);
}

#[tokio::test]
async fn a_transient_failure_is_retried_with_exponential_backoff_capped_at_five_minutes() {
    let world = World::new();
    let id = queue(
        &world,
        "todo.closed",
        &json!({"todo_id": "B", "state": "done", "ts": T0}),
    );
    let statuses = [503, 401, 408, 429, 500, 503, 503, 503, 503, 503, 503];
    for status in statuses {
        world.recorder.answer(status, "{\"error\": \"later\"}");
    }
    // A 401 the recorder answers itself only for a bad signature: this one is scripted.
    let mut waited = Vec::new();
    for (n, status) in statuses.iter().enumerate() {
        let attempts = world.sender.tick().await.unwrap();
        assert_eq!(attempts.len(), 1, "attempt {n}");
        let Outcome::Retry {
            status: got,
            next_ts,
            why,
        } = &attempts[0].outcome
        else {
            panic!("{attempts:?}");
        };
        assert_eq!(*got, Some(*status));
        assert!(why.starts_with(&format!("HTTP {status}")), "{why}");
        waited.push(next_ts - world.now());
        // Not due before its wait is out.
        assert_eq!(world.sender.tick().await.unwrap().len(), 0);
        world.advance(next_ts - world.now());
    }
    assert_eq!(
        waited,
        [
            1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0, 300.0, 300.0
        ]
    );
    let row = outbox::get(&world.db(), &id).unwrap().unwrap();
    assert_eq!(row.attempts, 11);
    assert!(!row.stuck);
    let attempts = world.sender.tick().await.unwrap();
    assert_eq!(attempts[0].outcome, Outcome::Delivered { status: 200 });
}

#[tokio::test]
async fn a_receiver_that_is_down_is_retried_and_the_row_kept() {
    let world = World::new();
    let env = support::env_at(&world.dir, &vigie_testkit::dead_url());
    let sender =
        vigie_hooks::Sender::new(Arc::clone(&world.db), Arc::new(world.clock.clone()), env);
    let id = queue(&world, "scan.report", &json!({"source": "s", "text": "t"}));
    let attempts = sender.tick().await.unwrap();
    let Outcome::Retry {
        status,
        why,
        next_ts,
    } = &attempts[0].outcome
    else {
        panic!("{attempts:?}");
    };
    assert_eq!(*status, None);
    assert!(
        why.starts_with("webhook unreachable at http://dead-"),
        "{why}"
    );
    assert_eq!(*next_ts, T0 + 1.0);
    let row = outbox::get(&world.db(), &id).unwrap().unwrap();
    assert_eq!((row.attempts, row.last_status), (1, None));
    assert_eq!(row.last_error.as_deref(), Some(why.as_str()));
    let shown = health(&world.db()).unwrap();
    assert_eq!(
        (shown.pending, shown.stuck, shown.oldest_ts),
        (1, 0, Some(T0))
    );
}

#[tokio::test]
async fn a_missing_key_is_retried_naming_vigie_init() {
    let world = World::new();
    std::fs::remove_file(world.dir.path().join("state/webhook-key")).unwrap();
    queue(&world, "scan.report", &json!({"source": "s", "text": "t"}));
    let attempts = world.sender.tick().await.unwrap();
    let Outcome::Retry { why, .. } = &attempts[0].outcome else {
        panic!("{attempts:?}");
    };
    assert!(
        why.ends_with("webhook-key is missing: run `vigie init` first"),
        "{why}"
    );
    assert_eq!(world.recorder.received().len(), 0);
}

#[tokio::test]
async fn a_permanent_4xx_is_kept_with_its_error_and_never_retried_until_asked() {
    let world = World::new();
    let id = queue(&world, "scan.report", &json!({"source": "B"}));
    world
        .recorder
        .answer(400, "{\"error\": \"cannot parse scan.report\"}");
    let attempts = world.sender.tick().await.unwrap();
    assert_eq!(
        attempts[0].outcome,
        Outcome::Failed {
            status: Some(400),
            why: "HTTP 400: {\"error\": \"cannot parse scan.report\"}".to_owned()
        }
    );
    let row = outbox::get(&world.db(), &id).unwrap().unwrap();
    assert!(row.stuck && row.delivered_ts.is_none());
    assert_eq!(row.last_status, Some(400));
    assert_eq!(
        row.last_error.as_deref(),
        Some("HTTP 400: {\"error\": \"cannot parse scan.report\"}")
    );
    let shown = health(&world.db()).unwrap();
    assert_eq!(
        (shown.pending, shown.stuck, shown.oldest_ts),
        (1, 1, Some(T0))
    );
    world.advance(3600.0);
    assert_eq!(world.sender.tick().await.unwrap().len(), 0);
    // 404 is permanent too.
    let other = queue(&world, "scan.report", &json!({}));
    world.recorder.answer(404, "");
    let attempts = world.sender.tick().await.unwrap();
    assert!(matches!(
        attempts[0].outcome,
        Outcome::Failed {
            status: Some(404),
            ..
        }
    ));
    assert!(outbox::get(&world.db(), &other).unwrap().unwrap().stuck);

    // `vigie outbox retry <id>`: due now, from zero, and taken this time.
    let retried = retry(&world.db(), &id, world.now()).unwrap();
    assert_eq!(
        (retried.attempts, retried.stuck, retried.next_ts),
        (0, false, world.now())
    );
    let attempts = world.sender.tick().await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].id, id);
    assert_eq!(attempts[0].outcome, Outcome::Delivered { status: 200 });
    let refused = retry(&world.db(), &id, world.now()).unwrap_err();
    assert!(refused.is_refusal(), "{refused:?}");
    assert!(matches!(
        retry(&world.db(), "nope", world.now()),
        Err(Error::NotFound(_))
    ));
}

#[tokio::test]
async fn the_oldest_next_ts_goes_first() {
    let world = World::new();
    let a = queue(&world, "scan.report", &json!({"n": 1}));
    world.advance(1.0);
    let b = queue(&world, "scan.report", &json!({"n": 2}));
    world.advance(1.0);
    let c = queue(&world, "scan.report", &json!({"n": 3}));
    // `a` failed earlier and waits until after `c`.
    world
        .db()
        .conn()
        .execute(
            "UPDATE outbox SET next_ts=? WHERE id=?",
            rusqlite::params![world.now() + 0.5, a],
        )
        .unwrap();
    world.advance(1.0);
    let order: Vec<String> = world
        .sender
        .tick()
        .await
        .unwrap()
        .into_iter()
        .map(|attempt| attempt.id)
        .collect();
    assert_eq!(order, [b, c, a]);
}

#[tokio::test]
async fn a_replaced_todos_changed_is_sent_once_with_the_newest_generation() {
    let world = World::new();
    {
        let db = world.db();
        add(&db, "one", T0);
        add(&db, "two", T0);
        add(&db, "three", T0);
    }
    world.sender.tick().await.unwrap();
    let taken = world.recorder.taken();
    assert_eq!(taken.len(), 1, "{taken:?}");
    assert_eq!(taken[0]["type"], "todos.changed");
    assert_eq!(taken[0]["data"], json!({"generation": 3}));
}

#[tokio::test]
async fn the_loop_sends_until_stopped() {
    let world = World::new();
    queue(&world, "scan.report", &json!({"source": "s", "text": "t"}));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let sender = world.sender.clone();
    let running = tokio::spawn(async move {
        sender
            .run(async {
                let _ = stopped.await;
            })
            .await;
    });
    for _ in 0..100 {
        if !world.recorder.taken().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(world.recorder.kinds(), ["scan.report"]);
    stop.send(()).unwrap();
    running.await.unwrap();
}

#[test]
fn delivered_rows_go_after_thirty_days() {
    let db = base_db();
    add(&db, "one", T0);
    db.conn()
        .execute("UPDATE outbox SET delivered_ts=?", [T0])
        .unwrap();
    assert_eq!(prune(&db, T0 + 29.0 * 86_400.0).unwrap(), 0);
    assert_eq!(prune(&db, T0 + 31.0 * 86_400.0).unwrap(), 1);
    assert_eq!(count(&db, "SELECT count(*) FROM outbox"), 0);
}

#[tokio::test]
async fn each_attempt_says_its_number_and_the_event_keeps_its_id() {
    let world = World::new();
    let id = queue(&world, "scan.report", &json!({"source": "s", "text": "t"}));
    world.recorder.answer(503, "");
    world.recorder.answer(503, "");
    for _ in 0..3 {
        world.sender.tick().await.unwrap();
        world.advance(10.0);
    }
    let got = world.recorder.received();
    assert_eq!(
        got.iter()
            .map(|r| (r.id.clone().unwrap(), r.attempt.clone().unwrap()))
            .collect::<Vec<_>>(),
        [
            (id.clone(), "1".to_owned()),
            (id.clone(), "2".to_owned()),
            (id, "3".to_owned())
        ]
    );
}

#[tokio::test]
async fn an_event_is_failed_and_kept_once_its_retries_are_spent() {
    let world = World::configured(json!({"retries": 2}));
    let id = queue(&world, "todo.closed", &json!({"todo_id": "B"}));
    for _ in 0..3 {
        world.recorder.answer(503, "down");
    }
    let mut outcomes = Vec::new();
    for _ in 0..3 {
        let attempts = world.sender.tick().await.unwrap();
        assert_eq!(attempts.len(), 1);
        outcomes.push(attempts[0].outcome.clone());
        world.advance(600.0);
    }
    assert!(matches!(outcomes[0], Outcome::Retry { .. }), "{outcomes:?}");
    assert!(matches!(outcomes[1], Outcome::Retry { .. }), "{outcomes:?}");
    assert_eq!(
        outcomes[2],
        Outcome::Failed {
            status: Some(503),
            why: "HTTP 503: down (gave up after 3 attempts)".to_owned()
        }
    );
    let row = outbox::get(&world.db(), &id).unwrap().unwrap();
    assert!(row.stuck && row.delivered_ts.is_none() && row.failed_ts.is_some());
    assert_eq!(row.attempts, 3);
    assert_eq!(health(&world.db()).unwrap().stuck, 1);
    // Failed is final until asked: nothing is sent again, and `retry` puts it back with fresh attempts.
    assert_eq!(world.sender.tick().await.unwrap().len(), 0);
    assert_eq!(world.recorder.received().len(), 3);
    retry(&world.db(), &id, world.now()).unwrap();
    let attempts = world.sender.tick().await.unwrap();
    assert_eq!(attempts[0].outcome, Outcome::Delivered { status: 200 });
}

#[tokio::test]
async fn zero_retries_tries_once() {
    let world = World::configured(json!({"retries": 0}));
    queue(&world, "todo.closed", &json!({"todo_id": "B"}));
    world.recorder.answer(500, "");
    let attempts = world.sender.tick().await.unwrap();
    assert!(matches!(attempts[0].outcome, Outcome::Failed { .. }));
}

#[tokio::test]
async fn the_configured_backoff_sets_each_wait() {
    let fixed = World::configured(json!({
        "retries": 5, "backoff": {"strategy": "fixed", "base_seconds": 7, "max_seconds": 300}
    }));
    queue(&fixed, "todo.closed", &json!({"todo_id": "B"}));
    let mut waits = Vec::new();
    for _ in 0..3 {
        fixed.recorder.answer(500, "");
        let attempts = fixed.sender.tick().await.unwrap();
        let Outcome::Retry { next_ts, .. } = &attempts[0].outcome else {
            panic!("{attempts:?}");
        };
        waits.push(next_ts - fixed.now());
        fixed.advance(next_ts - fixed.now());
    }
    assert_eq!(waits, [7.0, 7.0, 7.0]);

    let jittered = World::configured(json!({
        "retries": 40, "backoff": {"strategy": "exponential_jitter", "base_seconds": 4, "max_seconds": 64}
    }));
    queue(&jittered, "todo.closed", &json!({"todo_id": "B"}));
    let mut waits = Vec::new();
    for _ in 0..8 {
        jittered.recorder.answer(500, "");
        let attempts = jittered.sender.tick().await.unwrap();
        let Outcome::Retry { next_ts, .. } = &attempts[0].outcome else {
            panic!("{attempts:?}");
        };
        waits.push(next_ts - jittered.now());
        jittered.advance(next_ts - jittered.now());
    }
    let caps = [4.0, 8.0, 16.0, 32.0, 64.0, 64.0, 64.0, 64.0];
    for (n, (wait, cap)) in waits.iter().zip(caps).enumerate() {
        assert!(
            (0.0..=cap).contains(wait),
            "retry {}: {wait} over {cap}",
            n + 1
        );
    }
    assert!(
        waits
            .windows(2)
            .any(|pair| (pair[0] - pair[1]).abs() > f64::EPSILON),
        "jitter draws differ: {waits:?}"
    );
}

#[tokio::test]
async fn with_no_webhook_configured_nothing_is_sent_nothing_waits_and_nothing_fails() {
    let world = World::without_webhook();
    queue(&world, "scan.report", &json!({"source": "s", "text": "t"}));
    queue(&world, "todo.closed", &json!({"todo_id": "B"}));
    assert_eq!(world.sender.tick().await.unwrap().len(), 0);
    assert_eq!(world.recorder.received().len(), 0);
    let shown = health(&world.db()).unwrap();
    assert_eq!((shown.pending, shown.stuck), (0, 0));
    assert_eq!(count(&world.db(), "SELECT count(*) FROM outbox"), 0);
    // The store keeps writing and the loop keeps running without a listener.
    add(&world.db(), "one", T0);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let sender = world.sender.clone();
    let running = tokio::spawn(async move {
        sender
            .run(async {
                let _ = stopped.await;
            })
            .await;
    });
    for _ in 0..100 {
        if health(&world.db()).unwrap().pending == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    stop.send(()).unwrap();
    running.await.unwrap();
    assert_eq!(health(&world.db()).unwrap().pending, 0);
    assert_eq!(world.recorder.received().len(), 0);
}

/// A receiver that redirects (an http to https move, a load balancer) never counts as having taken the event: a
/// 302 would turn the signed POST into a GET without the body, a 307 would send it to another host.
#[tokio::test]
async fn a_redirect_is_never_followed_and_never_counts_as_delivered() {
    for status in [301, 302, 303, 307, 308] {
        let world = World::new();
        let id = queue(&world, "todo.closed", &json!({"todo_id": "B"}));
        world.recorder.answer(status, "");
        let attempts = world.sender.tick().await.unwrap();
        let Outcome::Retry { status: got, .. } = &attempts[0].outcome else {
            panic!("{status}: {attempts:?}");
        };
        assert_eq!(*got, Some(status));
        assert_eq!(
            world.recorder.received().len(),
            1,
            "{status}: no second request"
        );
        let row = outbox::get(&world.db(), &id).unwrap().unwrap();
        assert!(row.delivered_ts.is_none() && !row.stuck, "{status}");
    }
}

/// Unsetting the url drops what waits, never what failed: a failed event waits for `vigie outbox retry`.
#[tokio::test]
async fn a_failed_event_survives_the_webhook_being_switched_off() {
    let failing = World::configured(json!({"retries": 0}));
    let failed = queue(&failing, "todo.closed", &json!({"todo_id": "B"}));
    failing.recorder.answer(500, "");
    failing.sender.tick().await.unwrap();
    assert!(outbox::get(&failing.db(), &failed).unwrap().unwrap().stuck);
    let waiting = queue(
        &failing,
        "scan.report",
        &json!({"source": "s", "text": "t"}),
    );
    let off = vigie_hooks::Sender::new(
        Arc::clone(&failing.db),
        Arc::new(failing.clock.clone()),
        failing.env.clone().with("VIGIE_WEBHOOK_URL", ""),
    );
    std::fs::write(failing.dir.path().join("config/vigie.json"), "{}").unwrap();
    assert_eq!(off.tick().await.unwrap().len(), 0);
    assert!(
        outbox::get(&failing.db(), &failed).unwrap().is_some(),
        "the failed row stays"
    );
    assert!(
        outbox::get(&failing.db(), &waiting).unwrap().is_none(),
        "the waiting row goes"
    );
}

/// With a queue channel beside the webhook, an event is published once, before its first webhook attempt, and a
/// webhook retry never publishes it again; a queue that cannot be reached does not hold the webhook back.
#[tokio::test]
async fn a_queue_channel_is_given_each_event_once_whatever_the_webhook_retries() {
    let world = World::configured(json!({"retries": 5}));
    let config = world.dir.path().join("config/vigie.json");
    let mut written: Value =
        serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    written["delivery"]["sqs"] = json!({
        "queue_url": format!("{}/queue", vigie_testkit::dead_url()),
        "region": "eu-west-1",
        "timeout_seconds": 1
    });
    std::fs::write(&config, written.to_string()).unwrap();
    let id = queue(&world, "todo.closed", &json!({"todo_id": "B"}));
    world.recorder.answer(503, "");
    world.sender.tick().await.unwrap();
    let first = outbox::get(&world.db(), &id).unwrap().unwrap();
    let published = first
        .published_ts
        .expect("published before the first webhook attempt");
    world.advance(600.0);
    let attempts = world.sender.tick().await.unwrap();
    assert_eq!(attempts[0].outcome, Outcome::Delivered { status: 200 });
    let row = outbox::get(&world.db(), &id).unwrap().unwrap();
    assert_eq!(row.published_ts, Some(published), "not published again");
    assert_eq!(world.recorder.received().len(), 2);
}

struct SqsHost {
    seen: Arc<std::sync::Mutex<Vec<vigie_core::http::HostRequest>>>,
}

impl vigie_core::http::InProcessHost for SqsHost {
    fn handle(&self, request: vigie_core::http::HostRequest) -> vigie_core::http::HostFuture {
        self.seen.lock().unwrap().push(request);
        Box::pin(std::future::ready(Ok(vigie_core::http::RawReply {
            status: 200,
            headers: Vec::new(),
            body: String::new(),
        })))
    }
}

/// A sender whose only channel is an SQS queue mounted at `http://<host>/0/q`.
fn queue_only(
    world: &World,
    host: &str,
) -> (
    vigie_hooks::Sender,
    Arc<std::sync::Mutex<Vec<vigie_core::http::HostRequest>>>,
) {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    vigie_core::http::mount_host(
        host,
        Arc::new(SqsHost {
            seen: Arc::clone(&seen),
        }),
    );
    let config = world.dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("vigie.json"),
        json!({"delivery": {"sqs": {"queue_url": format!("http://{host}/0/q"), "region": "eu-west-1"}}})
            .to_string(),
    )
    .unwrap();
    let env = vigie_core::Env::empty()
        .with("HOME", world.dir.path().to_str().unwrap())
        .with("VIGIE_UNDER_TEST", "1")
        .with(
            "VIGIE_STATE_DIR",
            world.dir.path().join("state").to_str().unwrap(),
        )
        .with("VIGIE_CONFIG_DIR", config.to_str().unwrap())
        .with("AWS_ACCESS_KEY_ID", "AKID")
        .with("AWS_SECRET_ACCESS_KEY", "secret");
    let sender =
        vigie_hooks::Sender::new(Arc::clone(&world.db), Arc::new(world.clock.clone()), env);
    (sender, seen)
}

#[tokio::test]
async fn with_only_a_queue_configured_an_event_is_published_once_and_marked_delivered() {
    let world = World::without_webhook();
    let (sender, seen) = queue_only(&world, "outbox-queue-only.fake");
    let id = queue(&world, "todo.closed", &json!({"todo_id": "B"}));
    let attempts = sender.tick().await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].outcome, Outcome::Published);
    let row = outbox::get(&world.db(), &id).unwrap().unwrap();
    assert_eq!(
        (row.attempts, row.delivered_ts, row.published_ts),
        (0, Some(T0), Some(T0))
    );
    assert_eq!(row.last_error, None);
    assert_eq!(sender.tick().await.unwrap(), vec![]);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let body = String::from_utf8(seen[0].body.clone()).unwrap();
    assert!(body.contains(&format!("StringValue={id}")), "{body}");
    assert!(body.contains("StringValue=todo.closed"), "{body}");
}

#[tokio::test]
async fn a_queue_that_cannot_be_published_to_does_not_keep_the_row_waiting() {
    let world = World::without_webhook();
    let (sender, seen) = queue_only(&world, "outbox-queue-refuses.fake");
    let env_without_keys = vigie_core::Env::empty()
        .with("HOME", world.dir.path().to_str().unwrap())
        .with(
            "VIGIE_STATE_DIR",
            world.dir.path().join("state").to_str().unwrap(),
        )
        .with(
            "VIGIE_CONFIG_DIR",
            world.dir.path().join("config").to_str().unwrap(),
        );
    drop(sender);
    let sender = vigie_hooks::Sender::new(
        Arc::clone(&world.db),
        Arc::new(world.clock.clone()),
        env_without_keys,
    );
    let id = queue(&world, "todo.closed", &json!({"todo_id": "B"}));
    let attempts = sender.tick().await.unwrap();
    assert_eq!(attempts[0].outcome, Outcome::Published);
    assert!(
        seen.lock().unwrap().is_empty(),
        "no credentials, no request"
    );
    let row = outbox::get(&world.db(), &id).unwrap().unwrap();
    assert!(row.delivered_ts.is_some() && row.published_ts.is_some());
}

#[tokio::test]
async fn an_unreadable_config_is_retried_with_its_error_and_never_given_up_on() {
    let world = World::without_webhook();
    let config = world.dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("vigie.json"), "{not json").unwrap();
    let id = queue(&world, "todo.closed", &json!({"todo_id": "B"}));
    for round in 1..=3_i64 {
        let attempts = world.sender.tick().await.unwrap();
        let Outcome::Retry { status, why, .. } = &attempts[0].outcome else {
            panic!("{attempts:?}");
        };
        assert_eq!(*status, None);
        assert_ne!(why, "");
        let row = outbox::get(&world.db(), &id).unwrap().unwrap();
        assert_eq!((row.attempts, row.failed_ts), (round, None));
        world.advance(600.0);
    }
}

#[test]
fn only_a_4xx_other_than_401_408_and_429_is_never_retried() {
    let permanent: Vec<i64> = (300..=600).filter(|s| outbox::permanent(*s)).collect();
    let expected: Vec<i64> = (400..500)
        .filter(|s| ![401, 408, 429].contains(s))
        .collect();
    assert_eq!(permanent, expected);
    assert_eq!(permanent.len(), 97);
}

#[test]
fn an_error_quotes_the_status_and_at_most_500_utf16_units_of_the_trimmed_body() {
    use vigie_hooks::webhook::Answer;
    let quote = |status, body: &str| {
        Answer {
            status,
            body: body.to_owned(),
        }
        .why()
    };
    assert_eq!(quote(502, ""), "HTTP 502");
    assert_eq!(quote(502, " \n "), "HTTP 502");
    assert_eq!(quote(500, "  boom\n"), "HTTP 500: boom");
    assert_eq!(
        quote(500, &"x".repeat(501)),
        format!("HTTP 500: {}", "x".repeat(500))
    );
    assert!(
        Answer {
            status: 299,
            body: String::new()
        }
        .taken()
    );
    assert!(
        !Answer {
            status: 300,
            body: String::new()
        }
        .taken()
    );
    assert!(
        !Answer {
            status: 199,
            body: String::new()
        }
        .taken()
    );
}

#[tokio::test]
async fn a_receiver_that_already_has_the_event_answers_duplicate_and_the_row_is_delivered() {
    let world = World::new();
    let id = queue(&world, "todo.closed", &json!({"todo_id": "B"}));
    world.sender.tick().await.unwrap();
    // The receiver took it but the 2xx never reached us: the row is put back and sent again under the same id.
    world
        .db()
        .conn()
        .execute(
            "UPDATE outbox SET delivered_ts=NULL, next_ts=? WHERE id=?",
            rusqlite::params![world.now(), id],
        )
        .unwrap();
    let attempts = world.sender.tick().await.unwrap();
    assert_eq!(attempts[0].outcome, Outcome::Delivered { status: 200 });
    let received = world.recorder.received();
    assert_eq!(received.len(), 2);
    assert!(!received[0].duplicate && received[1].duplicate);
    assert_eq!(received[0].id, received[1].id);
    assert!(
        outbox::get(&world.db(), &id)
            .unwrap()
            .unwrap()
            .delivered_ts
            .is_some()
    );
}

#[tokio::test]
async fn health_counts_what_waits_what_is_stuck_and_the_oldest_event() {
    let world = World::configured(json!({"retries": 0}));
    let first = queue(&world, "todo.closed", &json!({"todo_id": "A"}));
    world.advance(10.0);
    queue(&world, "todo.closed", &json!({"todo_id": "B"}));
    world.advance(10.0);
    queue(&world, "todo.closed", &json!({"todo_id": "C"}));
    world.recorder.answer(500, "");
    world.recorder.answer(200, "{}");
    world.recorder.answer(200, "{}");
    world.sender.tick().await.unwrap();
    let shown = health(&world.db()).unwrap();
    assert_eq!(
        (shown.pending, shown.stuck, shown.oldest_ts),
        (1, 1, Some(T0))
    );
    assert!(outbox::get(&world.db(), &first).unwrap().unwrap().stuck);
    let none = World::new();
    let shown = health(&none.db()).unwrap();
    assert_eq!((shown.pending, shown.stuck, shown.oldest_ts), (0, 0, None));
}

#[tokio::test]
async fn the_loop_survives_a_database_that_fails_and_stops_when_asked() {
    let world = World::without_webhook();
    world
        .db()
        .conn()
        .execute_batch("DROP TABLE outbox")
        .unwrap();
    world
        .sender
        .run(tokio::time::sleep(std::time::Duration::from_millis(150)))
        .await;
}

#[tokio::test]
async fn the_loop_delivers_a_due_row_then_prunes_and_stops_when_asked() {
    let world = World::new();
    let id = queue(&world, "todo.closed", &json!({"todo_id": "B"}));
    world
        .sender
        .run(tokio::time::sleep(std::time::Duration::from_millis(100)))
        .await;
    assert!(
        outbox::get(&world.db(), &id)
            .unwrap()
            .unwrap()
            .delivered_ts
            .is_some()
    );
    assert_eq!(world.recorder.received().len(), 1);
}
