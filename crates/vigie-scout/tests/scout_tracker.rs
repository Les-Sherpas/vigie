//! The TS tracker test (5 cases) and scan-end test (1 case), over a scout per source.
//!
//! Rust's `ack` takes the batch's source, ids and cursors as typed arguments (the `scout ack` verb that read a JSON
//! batch from stdin is cut), so "an unknown source is refused" checks `check_source`, which the scan resolves its
//! source through, and "a scout on the older brief still sends `proposed`" keeps its outcome (two ids seen, cursors
//! recorded) without the `proposed` field it can no longer be handed. `scanStart` (the cut `scout scan-start` verb)
//! is `claim_scan`, what the `scout.scan` job records the start with.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use vigie_core::Error;
use vigie_db::{Db, testdb};
use vigie_scout::pauses;
use vigie_scout::show::{CursorView, ScoutView, show};
use vigie_scout::switch::disable_source;
use vigie_scout::tracker::{
    AckResult, Push, SOURCES, Source, ack, backfill_seconds, check_source, claim_scan, cursors,
    scan_end, unseen,
};
use vigie_store::store::{NewTodo, TodoSource, add_todo, list_todos};
use vigie_store::stored::store_value;

/// `Date.parse("2026-11-20T12:00:00+01:00") / 1000`: noon in Paris is 11:00 UTC in November.
const T0: f64 = 1_795_172_400.0;

/// `fixture()`: a scout per source, the scouts running (no pause held).
fn fixture() -> Db {
    let db = testdb();
    for source in SOURCES {
        db.conn()
            .execute(
                "INSERT INTO scout_scans (source, created_ts) VALUES (?1, ?2)",
                rusqlite::params![source, T0],
            )
            .unwrap();
    }
    db
}

fn ids(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

fn curs(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[test]
fn the_backfill_window_is_the_settings_and_never_rewinds_a_source_that_has_a_cursor() {
    let db = fixture();
    assert_eq!(
        cursors(&db, Source::Slack, T0).unwrap().default,
        T0 - 10.0 * 86_400.0
    );
    store_value(&db, "scout.backfill-days", "30", T0).unwrap();
    assert_eq!(
        cursors(&db, Source::Slack, T0).unwrap().default,
        T0 - 30.0 * 86_400.0
    );
    ack(
        &db,
        Source::Slack,
        &ids(&["a"]),
        &curs(&[("all", "100")]),
        T0,
    )
    .unwrap();
    store_value(&db, "scout.backfill-days", "1", T0).unwrap();
    let after = cursors(&db, Source::Slack, T0).unwrap();
    assert_eq!(after.cursors, curs(&[("all", "100")]));
    assert!(!after.first);
}

#[test]
fn first_is_true_until_an_ack_then_only_the_cursor_is_left() {
    let db = fixture();
    let first = cursors(&db, Source::Slack, T0).unwrap();
    assert!(first.first);
    assert_eq!(first.default, T0 - backfill_seconds(&db).unwrap());
    ack(
        &db,
        Source::Slack,
        &ids(&["a", "b"]),
        &curs(&[("all", "100")]),
        T0,
    )
    .unwrap();
    let after = cursors(&db, Source::Slack, T0).unwrap();
    assert!(!after.first);
    assert_eq!(after.cursors, curs(&[("all", "100")]));
    assert_eq!(
        unseen(&db, Source::Slack, &ids(&["a", "c", "b"])).unwrap(),
        ids(&["c"])
    );
}

#[test]
fn a_numeric_cursor_never_moves_back() {
    let db = fixture();
    ack(&db, Source::Slack, &[], &curs(&[("all", "100")]), T0).unwrap();
    ack(&db, Source::Slack, &[], &curs(&[("all", "90")]), T0).unwrap();
    assert_eq!(
        cursors(&db, Source::Slack, T0).unwrap().cursors,
        curs(&[("all", "100")])
    );
}

#[test]
fn an_unknown_source_is_refused() {
    let err = check_source("fax").unwrap_err();
    assert!(matches!(err, Error::Refused { .. }), "{err:?}");
    assert!(
        err.message().contains("unknown source"),
        "{}",
        err.message()
    );
}

#[test]
fn an_ack_records_the_ids_and_cursors_it_is_handed_and_says_so() {
    let db = fixture();
    let got = ack(
        &db,
        Source::Slack,
        &ids(&["m1", "m2"]),
        &curs(&[("all", "100")]),
        T0,
    )
    .unwrap();
    assert_eq!(
        got,
        AckResult {
            cursors: curs(&[("all", "100")]),
            seen: 2,
            source: Source::Slack,
        }
    );
    assert_eq!(
        unseen(&db, Source::Slack, &ids(&["m1", "m2", "m3"])).unwrap(),
        ids(&["m3"])
    );
}

fn deck(db: &Db, now: f64) -> Result<vigie_store::store::Todo, Error> {
    add_todo(
        db,
        &NewTodo {
            title: "Send the deck".to_owned(),
            text: "Send the deck by Thursday, Nadine asked twice".to_owned(),
            sources: vec![TodoSource {
                channel: "gmail-work".to_owned(),
                msg_id: "m1".to_owned(),
                permalink: None,
                sender: None,
                msg_ts: None,
                chat: None,
            }],
            source: None,
            recorded_by: None,
            level: None,
        },
        now,
    )
}

#[tokio::test]
async fn scan_end_pushes_the_titles_of_the_scans_new_todos_from_its_source_and_a_repeat_scan_records_none()
 {
    let db = Arc::new(Mutex::new(fixture()));
    assert!(claim_scan(&db.lock().unwrap(), "gmail-work", T0, T0 - 3.0 * 3600.0).unwrap());
    let todo = deck(&db.lock().unwrap(), T0 + 1.0).unwrap();
    let pushes: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let push: Push = {
        let pushes = Arc::clone(&pushes);
        Arc::new(move |title, message| {
            pushes.lock().unwrap().push((title, message));
            Box::pin(async { Ok(Some("sent".to_owned())) })
        })
    };
    // Another source's scout, ending a scan over the same window, pushes nothing: the todo is gmail-work's.
    assert_eq!(
        scan_end(&db, "slack", T0 + 2.0, &push).await.unwrap().todos,
        Vec::<String>::new()
    );
    let out = scan_end(&db, "gmail-work", T0 + 2.0, &push).await.unwrap();
    assert_eq!(out.pushed.as_deref(), Some("sent"));
    assert_eq!(out.todos, vec![todo.id.clone()]);
    assert_eq!(
        *pushes.lock().unwrap(),
        vec![(
            "scout: 1 finding(s)".to_owned(),
            format!("T{} Send the deck", todo.id)
        )]
    );
    // The next scan meets the same finding, refused as already known: nothing new is recorded or pushed.
    assert!(
        claim_scan(
            &db.lock().unwrap(),
            "gmail-work",
            T0 + 3.0,
            T0 - 3.0 * 3600.0
        )
        .unwrap()
    );
    let refused = deck(&db.lock().unwrap(), T0 + 4.0).unwrap_err();
    assert!(matches!(refused, Error::Refused { .. }), "{refused:?}");
    let again = scan_end(&db, "gmail-work", T0 + 5.0, &push).await.unwrap();
    assert_eq!(again.todos, Vec::<String>::new());
    assert_eq!(again.pushed, None);
    assert_eq!(
        list_todos(&db.lock().unwrap(), false, T0 + 6.0)
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn scan_end_of_a_source_turned_off_mid_scan_pushes_nothing() {
    let db = Arc::new(Mutex::new(fixture()));
    // A todo an earlier scan recorded from the source: never this scan's finding.
    deck(&db.lock().unwrap(), T0 - 3600.0).unwrap();
    assert!(claim_scan(&db.lock().unwrap(), "gmail-work", T0, T0 - 3.0 * 3600.0).unwrap());
    disable_source(&db.lock().unwrap(), "gmail-work", T0 + 1.0).unwrap();
    let pushes: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let push: Push = {
        let pushes = Arc::clone(&pushes);
        Arc::new(move |title, message| {
            pushes.lock().unwrap().push((title, message));
            Box::pin(async { Ok(Some("sent".to_owned())) })
        })
    };
    let out = scan_end(&db, "gmail-work", T0 + 2.0, &push).await.unwrap();
    assert_eq!(out.todos, Vec::<String>::new());
    assert_eq!(out.pushed, None);
    assert!(pushes.lock().unwrap().is_empty());
}

// ── Rust-only: `vigie scout show` ───────────────────────────────────────────────────────────────────────────────

#[test]
fn show_reads_the_scan_times_the_pause_the_last_fire_and_the_cursors_by_scope() {
    let db = fixture();
    db.conn()
        .execute(
            "UPDATE scout_scans SET scan_start_ts=?, scan_end_ts=? WHERE source='slack'",
            rusqlite::params![T0 + 0.5, T0 + 90.0],
        )
        .unwrap();
    ack(
        &db,
        Source::Slack,
        &[],
        &curs(&[("b", "2.0"), ("a", "1.0")]),
        T0 + 100.0,
    )
    .unwrap();
    pauses::insert(&db, "section", T0).unwrap();
    db.conn()
        .execute(
            "INSERT INTO schedules (name, action, arg, schedule, last_fire_ts, last_result)
             VALUES ('scout-scan:slack', 'scout.scan', 'slack', '0 * * * *', ?, 'skipped: nothing new')",
            rusqlite::params![T0 + 60.0],
        )
        .unwrap();

    let view = show(&db, "slack").unwrap();
    assert_eq!(
        view,
        ScoutView {
            source: "slack".to_owned(),
            tab: None,
            last_scan_start: Some("2026-11-20T11:00:00Z".to_owned()),
            last_scan_end: Some("2026-11-20T11:01:30Z".to_owned()),
            paused: Some("paused: section".to_owned()),
            last_fire: serde_json::json!({"at": "2026-11-20T11:01:00Z", "status": "skipped: nothing new"}),
            cursors: vec![
                CursorView {
                    scope: "a".to_owned(),
                    cursor: "1.0".to_owned(),
                    updated_ts: T0 + 100.0,
                },
                CursorView {
                    scope: "b".to_owned(),
                    cursor: "2.0".to_owned(),
                    updated_ts: T0 + 100.0,
                },
            ],
        }
    );

    // A source never switched on has no view.
    let off = fixture();
    off.conn()
        .execute("DELETE FROM scout_scans WHERE source='whatsapp'", [])
        .unwrap();
    assert!(show(&off, "whatsapp").is_err());
    assert!(show(&db, "fax").is_err());
}
