//! Migration 5: `outbox.failed_ts`. An undelivered event a receiver had rejected for good is marked failed; every other
//! row, delivered or waiting, is left to the sender.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use rusqlite::Connection;
use vigie_db::{MIGRATIONS, migrate};

#[test]
fn rows_rejected_for_good_are_marked_failed_and_the_others_are_left_alone() {
    let conn = Connection::open_in_memory().unwrap();
    migrate(&conn, &MIGRATIONS[..4]).unwrap();
    conn.execute_batch(
        "INSERT INTO outbox (id, type, payload, created_ts, next_ts, delivered_ts, last_status) VALUES
           ('rejected', 'todo.closed', '{}', 10, 11, NULL, 400),
           ('gone', 'todo.closed', '{}', 20, 21, NULL, 404),
           ('signature', 'todo.closed', '{}', 30, 31, NULL, 401),
           ('busy', 'todo.closed', '{}', 40, 41, NULL, 503),
           ('waiting', 'todo.closed', '{}', 50, 51, NULL, NULL),
           ('delivered', 'todo.closed', '{}', 60, 61, 62, 200);",
    )
    .unwrap();
    migrate(&conn, MIGRATIONS).unwrap();
    let rows: Vec<(String, Option<f64>)> = conn
        .prepare("SELECT id, failed_ts FROM outbox ORDER BY created_ts")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            ("rejected".to_owned(), Some(10.0)),
            ("gone".to_owned(), Some(20.0)),
            ("signature".to_owned(), None),
            ("busy".to_owned(), None),
            ("waiting".to_owned(), None),
            ("delivered".to_owned(), None),
        ]
    );
}

#[test]
fn rows_handled_before_step_6_count_as_published_and_waiting_ones_do_not() {
    let conn = Connection::open_in_memory().unwrap();
    migrate(&conn, &MIGRATIONS[..5]).unwrap();
    conn.execute_batch(
        "INSERT INTO outbox (id, type, payload, created_ts, next_ts, delivered_ts, failed_ts) VALUES
           ('delivered', 'todo.closed', '{}', 10, 11, 12, NULL),
           ('failed', 'todo.closed', '{}', 20, 21, NULL, 22),
           ('waiting', 'todo.closed', '{}', 30, 31, NULL, NULL);",
    )
    .unwrap();
    migrate(&conn, MIGRATIONS).unwrap();
    let rows: Vec<(String, Option<f64>)> = conn
        .prepare("SELECT id, published_ts FROM outbox ORDER BY created_ts")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            ("delivered".to_owned(), Some(12.0)),
            ("failed".to_owned(), Some(22.0)),
            ("waiting".to_owned(), None),
        ]
    );
}
