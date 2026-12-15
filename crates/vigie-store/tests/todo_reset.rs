//! `vigie todo reset`'s store half, one `#[test]` per TS `it`, over an on-disk db in a temp dir (the backup is
//! `VACUUM INTO` a file beside it; `testdb()` has no path to back up). The TS `describe("reset")` block is this file's
//! module. Left out: none. `cursorOf` is `py_float_repr`, as TS's. The verb's own refusals and output (`todo reset
//! --yes`, `--since` parsing) are `todo_cli.rs`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::os::unix::fs::PermissionsExt as _;

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use vigie_core::pyfloat::py_float_repr as cursor_of;
use vigie_db::Db;
use vigie_store::reset::{ResetPlan, reset_todos};
use vigie_store::store::{NewTodo, add_todo};
use vigie_testkit::db::{T0, count, disk_db as fixture, refusal};
use vigie_testkit::seeds::message as one;

/// `Date.parse("2026-11-12T00:00:00Z") / 1000`.
const SINCE: f64 = 1_794_441_600.0;

fn plan(since: f64, channels: &[&str]) -> ResetPlan {
    ResetPlan {
        since,
        channels: channels.iter().map(|c| (*c).to_owned()).collect(),
    }
}

/// `{todos, events, sources}`.
fn counts(db: &Db) -> Value {
    json!({
        "todos": count(db, "SELECT count(*) FROM todos"),
        "events": count(db, "SELECT count(*) FROM todo_events"),
        "sources": count(db, "SELECT count(*) FROM todo_sources"),
    })
}

/// Two cited todos with their events, seen rows for two channels, cursors of three shapes.
fn seed(db: &Db) {
    for text in ["first finding", "second finding"] {
        add_todo(
            db,
            &NewTodo {
                title: format!("Title of {text}"),
                text: text.to_owned(),
                sources: vec![one("gmail-work", &format!("m-{text}"))],
                ..NewTodo::default()
            },
            T0,
        )
        .unwrap();
    }
    for (source, ids) in [
        ("gmail-work", vec!["a", "b"]),
        ("slack", vec!["c"]),
        ("imessage", vec!["keep"]),
    ] {
        for id in ids {
            db.conn()
                .execute(
                    "INSERT INTO scout_seen (source, msg_id, seen_ts) VALUES (?,?,?)",
                    rusqlite::params![source, id, T0],
                )
                .unwrap();
        }
    }
    let todo: String = db
        .conn()
        .query_row("SELECT id FROM todos LIMIT 1", [], |r| r.get(0))
        .unwrap();
    db.conn()
        .execute(
            "INSERT INTO reply_drafts (todo_id, channel, msg_id, recipient, version, option, body, model, created_ts)
             VALUES (?, 'gmail-work', 'm-first finding', 'a@b.c', 1, 1, 'Sure.', 'm', ?)",
            rusqlite::params![todo, T0],
        )
        .unwrap();
    db.conn()
        .execute(
            "INSERT INTO scout_cursors (source, scope, cursor, updated_ts) VALUES ('gmail-work', 'all', '1.0', ?)",
            rusqlite::params![T0],
        )
        .unwrap();
    for scope in ["chan-a@s.whatsapp.net", "chan-b@s.whatsapp.net"] {
        db.conn()
            .execute(
                "INSERT INTO scout_cursors (source, scope, cursor, updated_ts) VALUES ('whatsapp', ?, '1.0', ?)",
                rusqlite::params![scope, T0],
            )
            .unwrap();
    }
}

#[test]
fn a_dry_run_counts_what_yes_would_delete_and_changes_nothing() {
    let f = fixture();
    seed(&f.db);
    let before = counts(&f.db);
    let result = reset_todos(&f.db, &plan(SINCE, &["gmail-work", "slack"]), T0, false).unwrap();
    assert_eq!(result["backup"], Value::Null);
    assert_eq!(result["counts"]["todos"], before["todos"]);
    assert_eq!(result["counts"]["events"], before["events"]);
    assert_eq!(result["counts"]["sources"], before["sources"]);
    assert_eq!(
        result["counts"]["seen"],
        json!({"gmail-work": 2, "slack": 1})
    );
    assert_eq!(
        result["counts"]["cursors"],
        json!({
            "gmail-work": {"all": cursor_of(SINCE)},
            "slack": {"all": cursor_of(SINCE)},
        })
    );
    assert_eq!(counts(&f.db), before);
    let backup = format!("{}.backup", f.db.path().display());
    assert!(!std::path::Path::new(&backup).exists());
}

#[test]
fn yes_backs_the_db_up_then_deletes_every_todo_with_its_children_and_moves_the_channels_to_since() {
    let f = fixture();
    seed(&f.db);
    let result = reset_todos(
        &f.db,
        &plan(SINCE, &["gmail-work", "slack", "whatsapp"]),
        T0,
        true,
    )
    .unwrap();
    let backup = format!("{}.backup", f.db.path().display());
    assert_eq!(result["backup"], json!(backup));
    let mode = std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "the backup is as private as the db: {mode:o}");
    let parent = f.db.path().parent().unwrap();
    let staged: Vec<_> = std::fs::read_dir(parent)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".vacuum."))
        .collect();
    assert!(staged.is_empty(), "{staged:?}");
    // The backup is the db as it was: its todos are still there.
    let kept = Connection::open_with_flags(&backup, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let kept_todos: i64 = kept
        .query_row("SELECT count(*) FROM todos", [], |r| r.get(0))
        .unwrap();
    assert_eq!(kept_todos, 2);
    drop(kept);
    assert_eq!(
        counts(&f.db),
        json!({"todos": 0, "events": 0, "sources": 0})
    );
    // Drafts stay: ids are never reused, so they stay on the old id.
    assert_eq!(count(&f.db, "SELECT count(*) FROM reply_drafts"), 1);
    let seen: Vec<(String, i64)> =
        f.db.conn()
            .prepare("SELECT source, count(*) FROM scout_seen GROUP BY source")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
    assert_eq!(seen, vec![("imessage".to_owned(), 1)]);
    let cursors: Vec<(String, String, String)> =
        f.db.conn()
            .prepare("SELECT source, scope, cursor FROM scout_cursors ORDER BY source, scope")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
    let at = cursor_of(SINCE);
    assert_eq!(
        cursors,
        vec![
            ("gmail-work".to_owned(), "all".to_owned(), at.clone()),
            ("slack".to_owned(), "all".to_owned(), at.clone()),
            (
                "whatsapp".to_owned(),
                "chan-a@s.whatsapp.net".to_owned(),
                at.clone()
            ),
            (
                "whatsapp".to_owned(),
                "chan-b@s.whatsapp.net".to_owned(),
                at
            ),
        ]
    );
    let after = reset_todos(&f.db, &plan(SINCE, &["gmail-work"]), T0, true).unwrap();
    assert_eq!(
        after["backup"],
        json!(format!("{}.backup-2", f.db.path().display()))
    );
}

#[test]
fn refuses_a_channel_outside_the_five_and_an_unparseable_instant() {
    let f = fixture();
    assert!(
        refusal(reset_todos(&f.db, &plan(SINCE, &["github"]), T0, false)).contains("not one of")
    );
    assert_eq!(
        refusal(reset_todos(&f.db, &plan(f64::NAN, &["slack"]), T0, false)),
        "--since must be an instant (ISO 8601)"
    );
    assert!(
        refusal(reset_todos(&f.db, &plan(SINCE, &[]), T0, false))
            .contains("--channels needs at least one of")
    );
}
