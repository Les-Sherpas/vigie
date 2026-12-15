//! The forward-migration runner (`migrate`, `MIGRATIONS`, `SCHEMA_VERSION`), and migration 1: the whole §1.5 schema on an empty db.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use rusqlite::Connection;
use vigie_core::Env;
use vigie_db::{Db, MIGRATIONS, SCHEMA, SCHEMA_VERSION, Step, migrate, testdb};
/// A parent table another references, one row each.
const PARENT_CHILD: &str = "
    CREATE TABLE parent (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
    CREATE TABLE child (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL REFERENCES parent(id));
    INSERT INTO parent VALUES (1, 'one');
    INSERT INTO child VALUES (10, 1);
";

/// SQLite's 12-step `ALTER TABLE` procedure on `parent`: a new table, the rows copied, the old one dropped, the new
/// one renamed into place.
const REBUILD_PARENT: &str = "
    CREATE TABLE parent_new (id INTEGER PRIMARY KEY, name TEXT NOT NULL, note TEXT NOT NULL DEFAULT '');
    INSERT INTO parent_new (id, name) SELECT id, name FROM parent;
    DROP TABLE parent;
    ALTER TABLE parent_new RENAME TO parent;
";

/// Explicit both ways: the bundled SQLite turns foreign keys on by default (`SQLITE_DEFAULT_FOREIGN_KEYS=1`).
fn enforcing() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    conn
}

fn foreign_keys(conn: &Connection) -> bool {
    conn.pragma_query_value(None, "foreign_keys", |r| r.get(0))
        .unwrap()
}

fn version(conn: &Connection) -> i64 {
    conn.pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap()
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn master(conn: &Connection) -> Vec<(String, String, Option<String>)> {
    conn.prepare("SELECT type, name, sql FROM sqlite_master ORDER BY type, name")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn the_schema_version_is_the_step_count_and_step_one_is_schema_sql() {
    assert_eq!(SCHEMA_VERSION, i64::try_from(MIGRATIONS.len()).unwrap());
    let stepped = Connection::open_in_memory().unwrap();
    MIGRATIONS[0](&stepped).unwrap();
    let direct = Connection::open_in_memory().unwrap();
    direct.execute_batch(SCHEMA).unwrap();
    assert_eq!(master(&stepped), master(&direct));
}

#[test]
fn a_step_rebuilds_a_referenced_table_and_foreign_keys_are_on_again_after() {
    let conn = enforcing();
    migrate(&conn, &[&|c: &Connection| c.execute_batch(PARENT_CHILD)]).unwrap();
    // What the runner spares a step: with foreign keys on, dropping the referenced table fails.
    let refused = conn.execute_batch(&format!("BEGIN; {REBUILD_PARENT} COMMIT;"));
    assert!(
        refused
            .unwrap_err()
            .to_string()
            .contains("FOREIGN KEY constraint failed"),
        "the rebuild needs foreign keys off"
    );
    conn.execute_batch("ROLLBACK").unwrap();

    migrate(
        &conn,
        &[
            &|c: &Connection| c.execute_batch(PARENT_CHILD),
            &|c: &Connection| c.execute_batch(REBUILD_PARENT),
        ],
    )
    .unwrap();
    assert_eq!(version(&conn), 2);
    assert!(foreign_keys(&conn));
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM child JOIN parent ON parent.id = child.parent_id WHERE note = ''"
        ),
        1
    );
}

#[test]
fn a_step_leaving_a_dangling_reference_is_refused_and_rolled_back() {
    let conn = enforcing();
    migrate(&conn, &[&|c: &Connection| c.execute_batch(PARENT_CHILD)]).unwrap();
    let err = migrate(
        &conn,
        &[
            &|c: &Connection| c.execute_batch(PARENT_CHILD),
            &|c: &Connection| c.execute_batch("DELETE FROM parent WHERE id = 1"),
        ],
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "migration 2 left a dangling reference: child row 10 has no parent row"
    );
    assert_eq!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation)
    );
    assert_eq!(version(&conn), 1);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM parent"), 1);
    assert!(foreign_keys(&conn));
}

/// `PRAGMA foreign_key_check` reports no rowid for a `WITHOUT ROWID` table (`mail_deliveries` is one).
#[test]
fn a_dangling_reference_from_a_without_rowid_table_names_no_row() {
    let conn = enforcing();
    let setup = |c: &Connection| {
        c.execute_batch(PARENT_CHILD)?;
        c.execute_batch(
            "CREATE TABLE wr (a INTEGER PRIMARY KEY, p INTEGER NOT NULL REFERENCES parent(id)) WITHOUT ROWID;
             INSERT INTO wr VALUES (1, 1);",
        )
    };
    migrate(&conn, &[&setup]).unwrap();
    let err = migrate(
        &conn,
        &[&setup, &|c: &Connection| {
            c.execute_batch("DELETE FROM child; DELETE FROM parent WHERE id = 1")
        }],
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "migration 2 left a dangling reference: wr a row has no parent row"
    );
    assert_eq!(version(&conn), 1);
    assert!(foreign_keys(&conn));
}

#[test]
fn a_failing_step_keeps_the_version_and_turns_foreign_keys_back_on() {
    let conn = enforcing();
    let err = migrate(
        &conn,
        &[
            &|c: &Connection| c.execute_batch(PARENT_CHILD),
            &|c: &Connection| c.execute_batch("CREATE TABLE parent (id INTEGER)"),
        ],
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("table parent already exists"),
        "{err}"
    );
    assert_eq!(version(&conn), 1);
    assert!(foreign_keys(&conn));
}

#[test]
fn a_connection_without_foreign_keys_keeps_them_off_and_is_not_checked() {
    let conn = Connection::open_in_memory().unwrap();
    conn.pragma_update(None, "foreign_keys", false).unwrap();
    migrate(
        &conn,
        &[
            &|c: &Connection| c.execute_batch(PARENT_CHILD),
            &|c: &Connection| c.execute_batch("DELETE FROM parent WHERE id = 1"),
        ],
    )
    .unwrap();
    assert_eq!(version(&conn), 2);
    assert!(!foreign_keys(&conn));
}

#[test]
fn a_current_db_runs_nothing_and_keeps_foreign_keys_on() {
    let conn = enforcing();
    let steps: [Step<'_>; 1] = [&|c: &Connection| c.execute_batch(PARENT_CHILD)];
    migrate(&conn, &steps).unwrap();
    // A second run would fail on `CREATE TABLE parent`.
    migrate(&conn, &steps).unwrap();
    assert_eq!(version(&conn), 1);
    assert!(foreign_keys(&conn));
}

/// A db already current takes no lock: it migrates while another connection holds the write lock, without waiting.
#[test]
fn a_current_db_migrates_while_another_connection_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("current.db");
    let conn = Connection::open(&path).unwrap();
    let steps: [Step<'_>; 1] = [&|c: &Connection| c.execute_batch(PARENT_CHILD)];
    migrate(&conn, &steps).unwrap();
    let writer = Connection::open(&path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    migrate(&conn, &steps).unwrap();
    assert_eq!(version(&conn), 1);
}

// ── migration 1 ──────────────────────────────────────────────────────────────────────────────────────────────────

/// Every table of spec §1.5 (`todos_fts`'s shadow tables aside), every index and the five FTS triggers.
const TABLES: [&str; 22] = [
    "generation",
    "id_seq",
    "inbox_events",
    "meta",
    "outbox",
    "prompt_overrides",
    "reply_drafts",
    "schedules",
    "scout_cursors",
    "scout_pauses",
    "scout_scans",
    "scout_seen",
    "secrets",
    "settings",
    "source_icons",
    "todo_events",
    "todo_followups",
    "todo_sources",
    "todo_tickets",
    "todos",
    "todos_fts",
    "sqlite_sequence",
];

const INDEXES: [&str; 7] = [
    "outbox_due",
    "reply_drafts_by_message",
    "todo_events_by_todo",
    "todo_followups_todo",
    "todo_tickets_by_ticket",
    "todos_by_old_id",
    "todos_by_state",
];

const TRIGGERS: [&str; 5] = [
    "todo_sources_fts_ad",
    "todo_sources_fts_ai",
    "todos_fts_ad",
    "todos_fts_ai",
    "todos_fts_au",
];

fn names(conn: &Connection, kind: &str) -> Vec<String> {
    conn.prepare(
        "SELECT name FROM sqlite_master WHERE type = ?1 AND name NOT LIKE 'todos_fts_%' \
         AND name NOT LIKE 'sqlite_autoindex_%' ORDER BY name",
    )
    .unwrap()
    .query_map([kind], |r| r.get(0))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

#[test]
fn the_migrations_apply_on_an_empty_db() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vigie.db");
    let env = Env::empty()
        .with("HOME", dir.path().to_str().unwrap())
        .with("VIGIE_UNDER_TEST", "1");
    let db = Db::open(&path, &env).unwrap();
    let conn = db.conn();
    assert_eq!(version(conn), SCHEMA_VERSION);
    let mut tables = TABLES.map(str::to_owned).to_vec();
    tables.sort();
    assert_eq!(names(conn, "table"), tables);
    assert_eq!(names(conn, "index"), INDEXES);
    let mut triggers = names(conn, "trigger");
    triggers.extend(
        conn.prepare(
            "SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'todos_fts_%'",
        )
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap),
    );
    triggers.sort();
    assert_eq!(triggers, TRIGGERS);
    assert_eq!(count(conn, "SELECT COUNT(*) FROM scout_pauses"), 0);
    assert_eq!(
        count(conn, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
        0
    );
    assert_eq!(count(conn, "PRAGMA foreign_keys"), 1);
    assert_eq!(
        count(
            conn,
            "SELECT COUNT(*) FROM meta WHERE key NOT LIKE 'migration\\_%\\_report' ESCAPE '\\'"
        ),
        0
    );
    for table in TABLES
        .iter()
        .filter(|t| !["scout_pauses", "sqlite_sequence", "meta"].contains(t))
    {
        assert_eq!(
            count(conn, &format!("SELECT COUNT(*) FROM {table}")),
            0,
            "{table}"
        );
    }
}

#[test]
fn migration_1_keeps_the_ones_and_the_checks_of_the_schema() {
    let db = testdb();
    let conn = db.conn();
    for refused in [
        "INSERT INTO scout_pauses (reason, since_ts) VALUES ('nap', 1)",
        "INSERT INTO generation (one, n) VALUES (2, 0)",
        "INSERT INTO schedules (name, action, schedule) VALUES ('x', 'cron.run', '* * * * *')",
        "INSERT INTO secrets (scope, name, sealed, set_ts, rotated_ts) VALUES ('team', 'X', x'00', 1, 1)",
        "INSERT INTO todo_followups (todo_id, channel, msg_id, kind, spec, created_ts, updated_ts) \
         VALUES ('B', 'slack', 'm', 'calendar', '{}', 1, 1)",
    ] {
        let err = conn.execute(refused, []).unwrap_err();
        assert!(
            err.to_string().contains("CHECK constraint failed"),
            "{refused}: {err}"
        );
    }
    conn.execute(
        "INSERT INTO schedules (name, action, arg, schedule) VALUES ('scout-scan:slack', 'scout.scan', 'slack', '*/10 * * * *')",
        [],
    )
    .unwrap();
    let (tz, enabled): (String, i64) = conn
        .query_row("SELECT tz, enabled FROM schedules", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!((tz.as_str(), enabled), ("Europe/Paris", 1));
}

/// The triggers keep `todos_fts` true: a to-do's title, text, id, the senders and channels of what it cites.
#[test]
fn migration_1_search_follows_every_write_of_a_todo_and_its_citations() {
    let db = testdb();
    let conn = db.conn();
    let hits = |q: &str| -> Vec<String> {
        conn.prepare(
            "SELECT t.id FROM todos_fts f JOIN todos t ON t.rowid = f.rowid WHERE todos_fts MATCH ?1 ORDER BY t.id",
        )
        .unwrap()
        .query_map([q], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };
    let channels = |id: &str| -> String {
        conn.query_row(
            "SELECT f.channels FROM todos_fts f JOIN todos t ON t.rowid = f.rowid WHERE t.id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    };
    conn.execute(
        "INSERT INTO todos (id, text, source, state, created_ts, updated_ts, title) \
         VALUES ('B', 'Relire le devis', 'scout', 'new', 1, 1, 'Café chez Zoé')",
        [],
    )
    .unwrap();
    assert_eq!(hits("cafe"), ["B"]);
    assert_eq!(hits("devis"), ["B"]);
    assert_eq!(channels("B"), "scout");
    conn.execute(
        "INSERT INTO todo_sources (todo_id, channel, msg_id, sender) VALUES ('B', 'slack', 'C1:1', 'Claire Dubois')",
        [],
    )
    .unwrap();
    assert_eq!(hits("senders:dubois"), ["B"]);
    assert_eq!(channels("B"), "slack");
    conn.execute("DELETE FROM todo_sources WHERE todo_id = 'B'", [])
        .unwrap();
    assert_eq!(hits("senders:dubois"), Vec::<String>::new());
    assert_eq!(channels("B"), "scout");
    conn.execute("UPDATE todos SET title = 'Appeler Marc' WHERE id = 'B'", [])
        .unwrap();
    assert_eq!(hits("cafe"), Vec::<String>::new());
    assert_eq!(hits("marc"), ["B"]);
    conn.execute("DELETE FROM todos WHERE id = 'B'", [])
        .unwrap();
    assert_eq!(count(conn, "SELECT COUNT(*) FROM todos_fts"), 0);
}

/// Step 2 adds `scout_unclear` to a db at step 1 and leaves what it held; a message is one row.
#[test]
fn migration_2_adds_the_to_check_table_to_a_db_at_step_1() {
    let conn = Connection::open_in_memory().unwrap();
    migrate(&conn, &MIGRATIONS[..1]).unwrap();
    conn.execute(
        "INSERT INTO scout_scans (source, created_ts) VALUES ('slack', 1)",
        [],
    )
    .unwrap();
    migrate(&conn, &MIGRATIONS[..2]).unwrap();
    assert_eq!(version(&conn), 2);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM scout_scans"), 1);
    let insert = "INSERT INTO scout_unclear (channel, msg_id, excerpt, reason, ts) VALUES ('slack', 'm1', 'x', 'why', 1)";
    conn.execute(insert, []).unwrap();
    let again = conn.execute(insert, []).unwrap_err();
    assert!(
        again.to_string().contains("UNIQUE constraint failed"),
        "{again}"
    );
}

const DELEGATING_INSERT: &str =
    "INSERT INTO todos (id, text, source, state, note, created_ts, updated_ts, title)
    VALUES ('x', 't', 'panel', 'delegating', '', 1, 1, 't')";

/// Step 3 rebuilds `todos` without `delegating`: rows, rowids, search, links, indexes and triggers survive, the
/// delegating todos and journal lines become `in_progress`, and the counts are in `meta.migration_3_report`.
#[test]
fn migration_3_removes_the_delegating_state_and_keeps_everything_else() {
    let conn = enforcing();
    migrate(&conn, &MIGRATIONS[..2]).unwrap();
    conn.execute_batch(
        "INSERT INTO todos (rowid, id, text, source, state, note, created_ts, updated_ts, title, level, old_id, commitment)
           VALUES (7, 'D', 'ask claire about the invoice', 'panel', 'delegating', 'Claire | whatsapp | hi', 1, 2, 'Invoice', 'HIGH', 'o1', 1),
                  (9, 'H', 'review the quarterly report', 'slack', 'in_progress', 'sent to the lead 12:00', 1, 2, 'Quarterly', 'LOW', NULL, 0),
                  (12, 'N', 'plain', 'panel', 'new', '', 1, 2, 'Plain', 'NONE', NULL, 0);
         INSERT INTO todo_sources (todo_id, channel, msg_id, sender) VALUES ('D', 'slack', 'm1', 'marc');
         INSERT INTO todo_tickets (todo_id, workspace, slug, created_ts) VALUES ('D', '/w', 't1', 3);
         INSERT INTO todo_events (todo_id, ts, state, source) VALUES
           ('D', 1, 'new', 'main'), ('D', 2, 'delegating', 'main'), ('H', 2, 'in_progress', 'main');",
    )
    .unwrap();
    let rows = |conn: &Connection| -> Vec<(i64, String, String, String)> {
        conn.prepare("SELECT rowid, id, state, note FROM todos ORDER BY rowid")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    let before_master: Vec<String> = names(&conn, "index");

    migrate(&conn, MIGRATIONS).unwrap();

    assert_eq!(version(&conn), SCHEMA_VERSION);
    assert_eq!(
        rows(&conn),
        [
            (
                7,
                "D".to_owned(),
                "in_progress".to_owned(),
                "Claire | whatsapp | hi".to_owned()
            ),
            (
                9,
                "H".to_owned(),
                "in_progress".to_owned(),
                "sent to the lead 12:00".to_owned()
            ),
            (12, "N".to_owned(), "new".to_owned(), String::new()),
        ]
    );
    let (level, old_id, commitment): (String, String, i64) = conn
        .query_row(
            "SELECT level, old_id, commitment FROM todos WHERE id = 'D'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (level.as_str(), old_id.as_str(), commitment),
        ("HIGH", "o1", 1)
    );
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM todo_events WHERE state = 'delegating'"
        ),
        0
    );
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM todo_events WHERE todo_id = 'D' AND state = 'in_progress'"
        ),
        1
    );
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM todo_tickets"), 1);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM todo_sources"), 1);
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
        0
    );
    assert_eq!(names(&conn, "index"), before_master);

    let hits = |term: &str| -> Vec<i64> {
        conn.prepare("SELECT rowid FROM todos_fts WHERE todos_fts MATCH ?1 ORDER BY rowid")
            .unwrap()
            .query_map([term], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(hits("invoice"), [7]);
    assert_eq!(hits("quarterly"), [9]);
    assert_eq!(hits("marc"), [7]);

    // The triggers still keep the search true, and the new CHECK refuses `delegating`.
    conn.execute(
        "UPDATE todos SET title = 'Receipt', text = 'chase claire' WHERE id = 'D'",
        [],
    )
    .unwrap();
    assert_eq!(hits("receipt"), [7]);
    assert_eq!(hits("invoice"), Vec::<i64>::new());
    conn.execute("INSERT INTO todo_sources (todo_id, channel, msg_id, sender) VALUES ('N', 'gmail', 'm2', 'zed')", [])
        .unwrap();
    assert_eq!(hits("zed"), [12]);
    conn.execute("DELETE FROM todo_sources WHERE msg_id = 'm2'", [])
        .unwrap();
    assert_eq!(hits("zed"), Vec::<i64>::new());
    conn.execute("DELETE FROM todo_tickets WHERE todo_id = 'N'", [])
        .unwrap();
    conn.execute("DELETE FROM todo_events WHERE todo_id = 'N'", [])
        .unwrap();
    conn.execute("DELETE FROM todos WHERE id = 'N'", [])
        .unwrap();
    assert_eq!(hits("plain"), Vec::<i64>::new());
    let refused = conn.execute(DELEGATING_INSERT, []).unwrap_err();
    assert!(
        refused.to_string().contains("CHECK constraint failed"),
        "{refused}"
    );

    let report: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'migration_3_report'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        report,
        r#"{"delegating_todos_to_in_progress":1,"delegating_events_to_in_progress":1,"handoff_todos_kept":1}"#
    );
}

#[test]
fn migration_3_on_a_fresh_db_reports_zeros_and_refuses_delegating() {
    let db = testdb();
    let conn = db.conn();
    let report: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'migration_3_report'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        report,
        r#"{"delegating_todos_to_in_progress":0,"delegating_events_to_in_progress":0,"handoff_todos_kept":0}"#
    );
    let refused = conn.execute(DELEGATING_INSERT, []).unwrap_err();
    assert!(
        refused.to_string().contains("CHECK constraint failed"),
        "{refused}"
    );
}

// ── migration 7 ──────────────────────────────────────────────────────────────────────────────────────────────────

/// A db at step 6 holding what waited for a review: three proposals (one new, one whose text a to-do already holds,
/// one the user committed to themselves with a deadline), two To check messages (one fresh, one older than three
/// days), the review's setting, prompt override and webhooks.
fn waiting_for_review() -> Connection {
    let conn = enforcing();
    migrate(&conn, &MIGRATIONS[..6]).unwrap();
    conn.execute_batch(
        "INSERT INTO id_seq (one, last) VALUES (1, 10);
         INSERT INTO generation (one, n) VALUES (1, 4);
         INSERT INTO todos (id, text, source, state, created_ts, updated_ts, title)
           VALUES ('A', 'Marie asked for the quote', 'panel', 'new', 1, 1, 'The quote');
         INSERT INTO todo_proposals (seq, id, level, title, source, evidence, proposer, ts, msg_ts) VALUES
           (1, 'B', 'HIGH', 'Reply to Marie about the quote', 'slack:C1:1761813033.000200 (Marie)',
            'Marie wants the new quote by Friday', 'scout:slack', 100, 7),
           (2, 'C', 'LOW', 'Marie again', 'slack:C1:1761813040.000100 (Marie)',
            'Marie asked for the quote', 'scout:slack', 150, NULL),
           (3, 'D', 'LOW', 'Send the contract', 'whatsapp:3A0001 (Léa)',
            'I will send it Monday', NULL, 200, 9);
         INSERT INTO todo_followups (todo_id, channel, msg_id, kind, spec, created_ts, updated_ts) VALUES
           ('C', 'slack', 'C1:1761813040.000100', 'decision', '{}', 150, 150),
           ('D', 'whatsapp', '3A0001', 'commitment',
            '{\"origin\":\"made\",\"due\":\"2026-12-24T10:00:00+01:00\"}', 200, 200);
         INSERT INTO scout_unclear (channel, msg_id, permalink, sender, msg_ts, chat, excerpt, reason, ts) VALUES
           ('slack', 'C2:1761813100.000100', 'https://slack.test/p1', 'Marie', 1761813100.0001, 'ops',
            'Can you look at the thing?
thanks', 'no clear ask', unixepoch('subsec') - 3600),
           ('slack', 'C2:1761000000.000100', NULL, 'Marie', NULL, 'ops',
            'Old question', 'no clear ask', unixepoch('subsec') - 4 * 86400);
         INSERT INTO settings (id, value, updated_ts) VALUES ('todos.triage', 'mimic/auto', 1), ('scout.model', 'm', 1);
         INSERT INTO prompt_overrides (id, text, default_sha, set_ts)
           VALUES ('todo-triage', 'Triage.', 'sha', 1), ('voice', 'Plainly.', 'sha', 1);
         INSERT INTO outbox (id, type, payload, created_ts, next_ts) VALUES
           ('u', 'proposal.unsure', '{}', 1, 1), ('k', 'todo.closed', '{}', 2, 2);",
    )
    .unwrap();
    conn
}

type TodoRow = (String, String, String, String, String, String, String, f64);

fn todo_row(conn: &Connection, id: &str) -> TodoRow {
    conn.query_row(
        "SELECT title, text, level, source, state, recorded_by, channel, created_ts FROM todos WHERE id = ?1",
        [id],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        },
    )
    .unwrap()
}

#[test]
fn migration_7_turns_a_waiting_proposal_into_a_to_do_under_its_own_id() {
    let conn = waiting_for_review();
    migrate(&conn, MIGRATIONS).unwrap();
    assert_eq!(version(&conn), SCHEMA_VERSION);
    assert_eq!(
        todo_row(&conn, "B"),
        (
            "Reply to Marie about the quote".to_owned(),
            "Marie wants the new quote by Friday".to_owned(),
            "HIGH".to_owned(),
            "slack:C1:1761813033.000200 (Marie)".to_owned(),
            "new".to_owned(),
            "scout:slack".to_owned(),
            "slack".to_owned(),
            100.0
        )
    );
    let (cited, commitment, due): (f64, i64, Option<f64>) = conn
        .query_row(
            "SELECT cited_ts, commitment, due_ts FROM todos WHERE id = 'B'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert!((cited - 1_761_813_033.000_2).abs() < 0.001, "{cited}");
    assert_eq!((commitment, due), (0, None));
    let journal: Vec<(String, String, String)> = conn
        .prepare("SELECT state, source, level FROM todo_events WHERE todo_id = 'B'")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        journal,
        [("new".to_owned(), "main".to_owned(), "HIGH".to_owned())]
    );
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM todos_fts f JOIN todos t ON t.rowid = f.rowid WHERE t.id = 'B' AND f.todos_fts MATCH 'friday'"
        ),
        1
    );
}

#[test]
fn migration_7_does_not_write_a_proposal_a_to_do_already_holds_and_drops_its_follow_ups() {
    let conn = waiting_for_review();
    migrate(&conn, MIGRATIONS).unwrap();
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM todos WHERE id = 'C'"), 0);
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM todo_followups WHERE todo_id = 'C'"
        ),
        0
    );
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM todo_followups WHERE todo_id = 'D'"
        ),
        1
    );
}

#[test]
fn migration_7_starts_a_commitment_the_user_made_in_progress_with_its_deadline() {
    let conn = waiting_for_review();
    migrate(&conn, MIGRATIONS).unwrap();
    let (state, note, commitment, due): (String, String, i64, f64) = conn
        .query_row(
            "SELECT state, note, commitment, due_ts FROM todos WHERE id = 'D'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        (state.as_str(), note.as_str(), commitment, due),
        ("in_progress", "committed", 2, 1_798_102_800.0)
    );
    let (recorded_by, channel, cited): (String, String, f64) = conn
        .query_row(
            "SELECT recorded_by, channel, cited_ts FROM todos WHERE id = 'D'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (recorded_by.as_str(), channel.as_str(), cited),
        ("scout", "whatsapp", 9.0)
    );
    let journal: (String, String) = conn
        .query_row(
            "SELECT state, note FROM todo_events WHERE todo_id = 'D'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(journal, ("in_progress".to_owned(), "committed".to_owned()));
}

#[test]
fn migration_7_turns_a_fresh_to_check_message_into_a_to_do_citing_it_and_drops_an_expired_one() {
    let conn = waiting_for_review();
    migrate(&conn, MIGRATIONS).unwrap();
    // The ids of id_seq (last 10) go to the new to-do: the next number is 11.
    let id = vigie_core::ids::encode(11).unwrap();
    let (title, text, level, source, state, recorded_by, channel, _) = todo_row(&conn, &id);
    assert_eq!(title, "Can you look at the thing?");
    assert_eq!(
        text,
        "Can you look at the thing?\nthanks\n\nThe scout could not tell: no clear ask"
    );
    assert_eq!(
        (
            level.as_str(),
            source.as_str(),
            state.as_str(),
            recorded_by.as_str(),
            channel.as_str()
        ),
        ("NONE", "slack", "new", "scout:slack", "slack")
    );
    let cited: (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT channel, msg_id, permalink, sender, chat FROM todo_sources WHERE todo_id = ?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!(
        cited,
        (
            "slack".to_owned(),
            "C2:1761813100.000100".to_owned(),
            Some("https://slack.test/p1".to_owned()),
            Some("Marie".to_owned()),
            Some("ops".to_owned())
        )
    );
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM todos WHERE text LIKE 'Old question%'"
        ),
        0
    );
    assert_eq!(
        count(&conn, "SELECT last FROM id_seq WHERE one = 1"),
        11,
        "one id taken, for the fresh message only"
    );
}

#[test]
fn migration_7_removes_the_reviews_setting_prompt_webhooks_and_tables_and_reports_the_counts() {
    let conn = waiting_for_review();
    migrate(&conn, MIGRATIONS).unwrap();
    let ids = |sql: &str| -> Vec<String> {
        conn.prepare(sql)
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(ids("SELECT id FROM settings"), ["scout.model"]);
    assert_eq!(ids("SELECT id FROM prompt_overrides"), ["voice"]);
    assert_eq!(ids("SELECT id FROM outbox"), ["k"]);
    for gone in ["todo_proposals", "scout_unclear"] {
        assert_eq!(
            count(
                &conn,
                &format!("SELECT COUNT(*) FROM sqlite_master WHERE name = '{gone}'")
            ),
            0,
            "{gone}"
        );
        assert_eq!(
            count(
                &conn,
                &format!("SELECT COUNT(*) FROM sqlite_sequence WHERE name = '{gone}'")
            ),
            0,
            "{gone}"
        );
    }
    let report: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'migration_7_report'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        report,
        r#"{"proposals_recorded":2,"proposals_held":1,"unclear_recorded":1,"unclear_held":0,"unclear_expired":1,"proposal_unsure_webhooks_dropped":1}"#
    );
    assert_eq!(count(&conn, "SELECT n FROM generation WHERE one = 1"), 5);
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
        0
    );
}

#[test]
fn migration_7_on_a_db_with_nothing_waiting_leaves_the_generation_and_reports_zeros() {
    let conn = enforcing();
    migrate(&conn, &MIGRATIONS[..6]).unwrap();
    conn.execute("INSERT INTO generation (one, n) VALUES (1, 4)", [])
        .unwrap();
    migrate(&conn, MIGRATIONS).unwrap();
    assert_eq!(count(&conn, "SELECT n FROM generation WHERE one = 1"), 4);
    let report: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'migration_7_report'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        report,
        r#"{"proposals_recorded":0,"proposals_held":0,"unclear_recorded":0,"unclear_held":0,"unclear_expired":0,"proposal_unsure_webhooks_dropped":0}"#
    );
}

// ── migration 8 ──────────────────────────────────────────────────────────────────────────────────────────────────

/// Step 8 renames the user's former caller `loup` to `user` in `todos.recorded_by` and leaves every other recorder.
#[test]
fn migration_8_names_the_users_to_dos_recorded_by_user_and_keeps_other_recorders() {
    let conn = enforcing();
    migrate(&conn, &MIGRATIONS[..7]).unwrap();
    conn.execute_batch(
        "INSERT INTO todos (id, text, source, state, note, created_ts, updated_ts, title, recorded_by) VALUES
           ('a', 't', 'panel', 'new', '', 1, 1, 't', 'loup'),
           ('b', 't', 'panel', 'new', '', 1, 1, 't', 'session:ann@/w'),
           ('c', 't', 'panel', 'new', '', 1, 1, 't', 'scout'),
           ('d', 't', 'panel', 'new', '', 1, 1, 't', NULL);",
    )
    .unwrap();
    migrate(&conn, MIGRATIONS).unwrap();
    assert_eq!(version(&conn), 8);
    let recorders: Vec<Option<String>> = conn
        .prepare("SELECT recorded_by FROM todos ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        recorders,
        [
            Some("user".to_owned()),
            Some("session:ann@/w".to_owned()),
            Some("scout".to_owned()),
            None
        ]
    );
}
