//! Migration 4: the scouts run from first boot. `scout_pauses` loses the reasons `backend` and `cutover`, `meta`
//! loses `cutover_ts` and `rollback_ts`, and `meta.migration_4_report` says what was dropped.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use rusqlite::Connection;
use vigie_db::{MIGRATIONS, migrate};

fn reasons(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT reason FROM scout_pauses ORDER BY reason")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn report(conn: &Connection) -> String {
    conn.query_row(
        "SELECT value FROM meta WHERE key = 'migration_4_report'",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

fn at_v3() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    migrate(&conn, &MIGRATIONS[..3]).unwrap();
    conn
}

#[test]
fn a_v3_db_loses_the_backend_and_cutover_pauses_and_the_cutover_marks() {
    let conn = at_v3();
    conn.execute_batch(
        "INSERT INTO scout_pauses (reason, since_ts) VALUES ('cutover', 2), ('stopped', 3), ('section', 4);
         INSERT INTO meta (key, value) VALUES ('cutover_ts', '5'), ('rollback_ts', '6'), ('imported_ts', '7');",
    )
    .unwrap();
    assert_eq!(reasons(&conn), ["backend", "cutover", "section", "stopped"]);
    migrate(&conn, MIGRATIONS).unwrap();
    assert_eq!(reasons(&conn), ["section", "stopped"]);
    let since: f64 = conn
        .query_row(
            "SELECT since_ts FROM scout_pauses WHERE reason = 'stopped'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(since, 3.0);
    let keys: Vec<String> = conn
        .prepare("SELECT key FROM meta ORDER BY key")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        keys,
        [
            "imported_ts",
            "migration_3_report",
            "migration_4_report",
            "migration_7_report"
        ]
    );
    assert_eq!(
        report(&conn),
        r#"{"backend_pause_removed":true,"cutover_pause_removed":true,"cutover_ts_dropped":true,"rollback_ts_dropped":true}"#
    );
}

#[test]
fn the_report_says_false_for_what_was_not_there() {
    let conn = at_v3();
    conn.execute("DELETE FROM scout_pauses", []).unwrap();
    migrate(&conn, MIGRATIONS).unwrap();
    assert_eq!(
        report(&conn),
        r#"{"backend_pause_removed":false,"cutover_pause_removed":false,"cutover_ts_dropped":false,"rollback_ts_dropped":false}"#
    );
}

#[test]
fn a_fresh_db_has_no_pause_and_refuses_the_removed_reasons() {
    let conn = Connection::open_in_memory().unwrap();
    migrate(&conn, MIGRATIONS).unwrap();
    assert_eq!(reasons(&conn), Vec::<String>::new());
    for reason in ["backend", "cutover"] {
        let error = conn
            .execute(
                "INSERT INTO scout_pauses (reason, since_ts) VALUES (?, 1)",
                [reason],
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("CHECK constraint failed"),
            "{error}"
        );
    }
    conn.execute(
        "INSERT INTO scout_pauses (reason, since_ts) VALUES ('section', 1)",
        [],
    )
    .unwrap();
}
