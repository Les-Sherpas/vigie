//! An integrator's events (spec §3.4), each applied once: what each type does to the store (links and the link sync,
//! pauses), the duplicate that does nothing, and the bodies refused before anything is done.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use serde_json::{Value, json};
use vigie_db::Db;
use vigie_hooks::events::{Event, Outcome, Received, apply, parse, seen};
use vigie_scout::pauses::list;
use vigie_store::links::list_links;
use vigie_store::store::{resolve_todo_id, set_todo_state};
use vigie_testkit::db::{T0, base_db, count};
use vigie_testkit::seeds::add;

fn event(id: &str, kind: &str, data: &Value) -> Received {
    let body = json!({"id": id, "type": kind, "ts": T0, "data": data}).to_string();
    parse(body.as_bytes(), id).unwrap()
}

fn state(db: &Db, id: &str) -> String {
    resolve_todo_id(db, id, T0).unwrap().state
}

#[test]
fn ticket_opened_links_each_todo_open_and_moves_it_to_in_progress() {
    let db = base_db();
    let a = add(&db, "a", T0);
    let b = add(&db, "b", T0);
    let got = apply(
        &db,
        &event(
            "E1",
            "ticket.opened",
            &json!({"workspace": "/work/api", "slug": "fix-it", "todo_ids": [a.id, b.id, "nope"]}),
        ),
        T0 + 1.0,
    )
    .unwrap();
    assert_eq!(
        got,
        Outcome::Done {
            skipped: vec!["nope".to_owned()]
        }
    );
    let links = list_links(&db, true).unwrap();
    assert_eq!(links.len(), 2);
    assert!(links.iter().all(|l| l.workspace == "/work/api"
        && l.slug == "fix-it"
        && l.closed_ts.is_none()
        && l.created_ts == T0 + 1.0));
    assert_eq!(state(&db, &a.id), "in_progress");
    assert_eq!(state(&db, &b.id), "in_progress");
    assert!(seen(&db, "E1").unwrap());
}

#[test]
fn ticket_closed_runs_the_link_sync_and_a_todo_a_person_closed_stays_closed() {
    let db = base_db();
    let a = add(&db, "a", T0);
    let b = add(&db, "b", T0);
    let c = add(&db, "c", T0);
    let ws = "/work/api";
    apply(
        &db,
        &event(
            "O1",
            "ticket.opened",
            &json!({"workspace": ws, "slug": "one", "todo_ids": [a.id, b.id, c.id]}),
        ),
        T0,
    )
    .unwrap();
    apply(
        &db,
        &event(
            "O2",
            "ticket.opened",
            &json!({"workspace": ws, "slug": "two", "todo_ids": [b.id]}),
        ),
        T0,
    )
    .unwrap();
    set_todo_state(&db, &c.id, "cancelled", None, T0 + 1.0).unwrap();
    apply(
        &db,
        &event(
            "C1",
            "ticket.closed",
            &json!({"workspace": ws, "slug": "one", "closed_ts": T0 + 2.0}),
        ),
        T0 + 3.0,
    )
    .unwrap();
    assert_eq!(state(&db, &a.id), "done", "every ticket closed");
    assert_eq!(state(&db, &b.id), "in_progress", "ticket two is still open");
    assert_eq!(state(&db, &c.id), "cancelled", "a person closed it");
    assert!(
        list_links(&db, false)
            .unwrap()
            .iter()
            .filter(|l| l.slug == "one")
            .all(|l| l.closed_ts == Some(T0 + 2.0))
    );
    // The webhook of the closed one is queued by the same move.
    assert_eq!(
        count(&db, "SELECT count(*) FROM outbox WHERE type='todo.closed'"),
        2
    );
}

#[test]
fn scouts_paused_inserts_and_deletes_its_row() {
    let db = base_db();
    db.conn().execute("DELETE FROM scout_pauses", []).unwrap();
    apply(
        &db,
        &event(
            "P1",
            "scouts.paused",
            &json!({"reason": "section", "paused": true}),
        ),
        T0,
    )
    .unwrap();
    apply(
        &db,
        &event(
            "P2",
            "scouts.paused",
            &json!({"reason": "stopped", "paused": true}),
        ),
        T0 + 1.0,
    )
    .unwrap();
    let reasons: Vec<String> = list(&db).unwrap().into_iter().map(|p| p.reason).collect();
    assert_eq!(reasons, ["section", "stopped"]);
    apply(
        &db,
        &event(
            "P3",
            "scouts.paused",
            &json!({"reason": "section", "paused": false}),
        ),
        T0 + 2.0,
    )
    .unwrap();
    apply(
        &db,
        &event(
            "P4",
            "scouts.paused",
            &json!({"reason": "stopped", "paused": false}),
        ),
        T0 + 3.0,
    )
    .unwrap();
    assert_eq!(list(&db).unwrap().len(), 0, "scans may start again");
}

#[test]
fn ping_is_recorded_and_a_repeat_is_a_duplicate() {
    let db = base_db();
    assert_eq!(
        apply(&db, &event("G1", "ping", &json!({})), T0).unwrap(),
        Outcome::Done {
            skipped: Vec::new()
        }
    );
    assert_eq!(
        apply(&db, &event("G1", "ping", &json!({})), T0).unwrap(),
        Outcome::Duplicate
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM inbox_events WHERE id='G1' AND type='ping'"
        ),
        1
    );
}

#[test]
fn a_repeated_id_does_nothing_again() {
    let db = base_db();
    db.conn().execute("DELETE FROM scout_pauses", []).unwrap();
    let pause = event(
        "D1",
        "scouts.paused",
        &json!({"reason": "section", "paused": true}),
    );
    assert!(matches!(
        apply(&db, &pause, T0).unwrap(),
        Outcome::Done { .. }
    ));
    db.conn().execute("DELETE FROM scout_pauses", []).unwrap();
    assert_eq!(apply(&db, &pause, T0 + 1.0).unwrap(), Outcome::Duplicate);
    assert_eq!(list(&db).unwrap().len(), 0, "no second effect");
    assert_eq!(count(&db, "SELECT count(*) FROM inbox_events"), 1);

    let a = add(&db, "a", T0);
    let opened = event(
        "D2",
        "ticket.opened",
        &json!({"workspace": "w", "slug": "s", "todo_ids": [a.id]}),
    );
    apply(&db, &opened, T0).unwrap();
    set_todo_state(&db, &a.id, "in_progress", None, T0 + 1.0).unwrap();
    assert_eq!(apply(&db, &opened, T0 + 2.0).unwrap(), Outcome::Duplicate);
    assert_eq!(state(&db, &a.id), "in_progress");
}

#[test]
fn a_body_that_is_no_event_is_refused_before_anything_is_done() {
    let cases = [
        ("not json", "E", "not an event"),
        (
            r#"{"id":"E","type":"ticket.reopened","ts":1,"data":{}}"#,
            "E",
            "unknown event type",
        ),
        (
            r#"{"id":"E","type":"ticket.closed","ts":1,"data":{"workspace":"w"}}"#,
            "E",
            "ticket.closed: data:",
        ),
        (
            r#"{"id":"E","type":"scouts.paused","ts":1,"data":{"reason":"cutover","paused":true}}"#,
            "E",
            "is not one of section, stopped",
        ),
        (
            r#"{"id":"E","type":"backend.switched","ts":1,"data":{"backend":"vigie","ts":1}}"#,
            "E",
            "unknown event type",
        ),
        (
            r#"{"id":"E","type":"ping","ts":1,"data":{}}"#,
            "F",
            "is not the Vigie-Event-Id header's F",
        ),
    ];
    for (body, id, why) in cases {
        let refused = parse(body.as_bytes(), id).unwrap_err();
        assert!(refused.contains(why), "{body}: {refused}");
    }
    assert_eq!(
        event(
            "E",
            "scouts.paused",
            &json!({"reason": "stopped", "paused": false})
        )
        .event,
        Event::ScoutsPaused {
            reason: "stopped".to_owned(),
            paused: false
        }
    );
}
