//! Every case of the TS scout schedule tests, over a scout per source, plus the two host-wide rows and the pause
//! cases of `scout.scan` (spec §1.6).
//!
//! TS's `ensureSchedule` took the `cron.add` it writes through (the test passed a bare insert); Rust's writes through
//! `index::add` itself, so the rows checked are the real ones, and "an add that rejects" makes that add fail (its
//! table gone) rather than handing in a rejecting stub.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use serde_json::{Map, Value, json};
use vigie_db::{Db, testdb};
use vigie_scout::handlers::SCAN_STUCK_SECONDS;
use vigie_scout::run::scan_run;
use vigie_scout::schedule::{SCAN_SCHEDULES, ensure_schedules, source_of_cron};
use vigie_scout::tracker::SOURCES;
use vigie_scout::trigger::trigger;

/// `Date.parse("2026-11-20T12:00:00+01:00") / 1000`: noon in Paris is 11:00 UTC in November.
const T0: f64 = 1_795_172_400.0;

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

/// A Paris wall-clock time on 2026-11-20 (UTC+1), as epoch seconds.
fn paris(hour: f64, minute: f64) -> f64 {
    T0 + (hour - 12.0) * 3600.0 + minute * 60.0
}

/// The sources whose default crontab fires at `at` (a whole minute).
fn due_at(at: f64) -> Vec<&'static str> {
    let mut due: Vec<&'static str> = SOURCES
        .into_iter()
        .filter(|source| {
            let (_, schedule) = SCAN_SCHEDULES.iter().find(|(s, _)| s == source).unwrap();
            trigger(schedule).unwrap().next_epoch(at - 1.0, None) == Some(at)
        })
        .collect();
    due.sort_unstable();
    due
}

fn sorted(mut list: Vec<&'static str>) -> Vec<&'static str> {
    list.sort_unstable();
    list
}

#[test]
fn chats_every_ten_minutes_work_mail_every_two_hours_personal_mail_at_09_00_and_18_00_paris() {
    assert_eq!(
        due_at(paris(9.0, 0.0)),
        sorted(vec!["gmail-perso", "imessage", "slack", "whatsapp"])
    );
    assert_eq!(
        due_at(paris(9.0, 10.0)),
        sorted(vec!["imessage", "slack", "whatsapp"])
    );
    assert_eq!(due_at(paris(9.0, 5.0)), Vec::<&str>::new());
    assert_eq!(
        due_at(paris(10.0, 0.0)),
        sorted(vec!["gmail-work", "imessage", "slack", "whatsapp"])
    );
    assert_eq!(due_at(paris(18.0, 0.0)), sorted(SOURCES.to_vec()));
}

#[test]
fn covers_every_source_and_nothing_else() {
    let mut keys: Vec<&str> = SCAN_SCHEDULES.iter().map(|(s, _)| *s).collect();
    keys.sort_unstable();
    assert_eq!(keys, sorted(SOURCES.to_vec()));
}

#[test]
fn a_scan_rows_name_gives_its_source_back() {
    assert_eq!(source_of_cron("scout-scan:slack"), Some("slack"));
    assert_eq!(source_of_cron("scout-scan:"), None);
    assert_eq!(source_of_cron("notify-sync"), None);
}

/// `(name, schedule, action, arg, enabled, tz)` of each row, by name.
type Row = (String, String, String, Option<String>, i64, String);

fn rows(db: &Db) -> Vec<Row> {
    let mut stmt = db
        .conn()
        .prepare("SELECT name, schedule, action, arg, enabled, tz FROM schedules ORDER BY name")
        .unwrap();
    stmt.query_map([], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
        ))
    })
    .unwrap()
    .collect::<rusqlite::Result<Vec<_>>>()
    .unwrap()
}

fn row(name: &str, schedule: &str, action: &str, arg: Option<&str>, enabled: i64) -> Row {
    (
        name.to_owned(),
        schedule.to_owned(),
        action.to_owned(),
        arg.map(str::to_owned),
        enabled,
        "Europe/Paris".to_owned(),
    )
}

fn map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(m) => m,
        other => panic!("not an object: {other}"),
    }
}

#[test]
fn each_source_switched_on_before_its_row_existed_gets_one_with_its_source_as_the_rows_arg() {
    let db = fixture();
    db.conn()
        .execute(
            "DELETE FROM scout_scans WHERE source NOT IN ('slack', 'gmail-perso')",
            [],
        )
        .unwrap();
    assert_eq!(
        ensure_schedules(&db, T0).unwrap(),
        map(json!({
            "notify-sync": "added",
            "vigie-backup": "added",
            "scout-scan:gmail-perso": "added",
            "scout-scan:slack": "added",
        }))
    );
    assert_eq!(
        rows(&db),
        vec![
            row("notify-sync", "*/5 * * * *", "notify.sync", None, 1),
            row(
                "scout-scan:gmail-perso",
                "0 9,18 * * *",
                "scout.scan",
                Some("gmail-perso"),
                1
            ),
            row(
                "scout-scan:slack",
                "*/10 * * * *",
                "scout.scan",
                Some("slack"),
                1
            ),
            row("vigie-backup", "30 3 * * *", "vigie.backup", None, 1),
        ]
    );
}

#[test]
fn a_fresh_vigie_has_the_two_host_wide_rows_and_no_scan_row() {
    let db = testdb();
    ensure_schedules(&db, T0).unwrap();
    let names: Vec<String> = rows(&db).into_iter().map(|r| r.0).collect();
    assert_eq!(names, ["notify-sync", "vigie-backup"]);
}

#[test]
fn every_ensured_row_has_its_next_fire_computed_in_its_zone() {
    let db = fixture();
    ensure_schedules(&db, T0).unwrap();
    let next: Vec<(String, f64)> = db
        .conn()
        .prepare("SELECT name, next_run FROM schedules ORDER BY name")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let expected = |name: &str| next.iter().find(|(n, _)| n == name).unwrap().1;
    // Noon in Paris: the 18:00 slot of personal mail, the 12:10 slot of the chats, 12:05 and 03:30 the next day.
    assert_eq!(expected("scout-scan:gmail-perso"), paris(18.0, 0.0));
    assert_eq!(expected("scout-scan:slack"), paris(12.0, 0.0));
    assert_eq!(expected("notify-sync"), paris(12.0, 0.0));
    assert_eq!(expected("vigie-backup"), paris(27.0, 30.0));
    assert_eq!(expected("scout-scan:gmail-work"), paris(12.0, 0.0));
}

#[test]
fn an_existing_row_is_left_alone_edited_or_disabled() {
    let db = fixture();
    ensure_schedules(&db, T0).unwrap();
    db.conn()
        .execute(
            "UPDATE schedules SET enabled=0, schedule='0 9 * * *' WHERE name=?",
            ["scout-scan:slack"],
        )
        .unwrap();
    let again = ensure_schedules(&db, T0).unwrap();
    assert_eq!(again.len(), 2 + SOURCES.len());
    assert!(again.values().all(|v| v == "present"), "{again:?}");
    let slack = rows(&db)
        .into_iter()
        .find(|r| r.0 == "scout-scan:slack")
        .unwrap();
    assert_eq!((slack.1.as_str(), slack.4), ("0 9 * * *", 0));
}

#[test]
fn an_add_that_fails_makes_ensure_schedules_fail_so_vigieds_boot_sees_it() {
    let db = fixture();
    db.conn().execute_batch("DROP TABLE schedules").unwrap();
    let err = ensure_schedules(&db, T0).unwrap_err();
    assert!(err.message().contains("schedules"), "{}", err.message());
}

/// A scan that started and never ended runs until it is stuck: then it no longer reads as running.
#[test]
fn a_scan_open_past_the_stuck_bound_is_not_running() {
    let db = testdb();
    for (source, started) in [
        ("slack", T0 - 60.0),
        ("imessage", T0 - SCAN_STUCK_SECONDS - 1.0),
    ] {
        db.conn()
            .execute(
                "INSERT INTO scout_scans (source, created_ts, scan_start_ts) VALUES (?1, ?2, ?2)",
                rusqlite::params![source, started],
            )
            .unwrap();
    }
    assert_eq!(scan_run(&db, "slack", T0).unwrap()["phase"], "running");
    assert_ne!(scan_run(&db, "imessage", T0).unwrap()["phase"], "running");
}
