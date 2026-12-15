//! The `schedules` verbs (`index`), a scout's run phases (`run`), the scouts listing (`status`) and the zone-aware
//! formatting of fire times (`trigger`).
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use serde_json::json;
use vigie_core::Error;
use vigie_db::{Db, testdb};
use vigie_scout::index::{ScheduleInput, add, listing, rm, set_enabled};
use vigie_scout::run::scan_run;
use vigie_scout::status::scouts;
use vigie_scout::trigger::{format_in, format_paris_iso, trigger, trigger_in};

/// 2026-11-20T12:00:00+01:00.
const T0: f64 = 1_795_172_400.0;

fn input<'a>(name: &'a str, schedule: &'a str, action: &'a str) -> ScheduleInput<'a> {
    ScheduleInput {
        name,
        schedule,
        action,
        arg: None,
        tz: "Europe/Paris",
    }
}

#[test]
fn a_bad_schedule_is_refused_before_a_bad_action() {
    let db = testdb();
    let err = add(&db, &input("n", "not a cron", "nope"), T0).unwrap_err();
    assert!(
        err.message().starts_with("schedule 'not a cron': "),
        "{}",
        err.message()
    );
    let err = add(&db, &input("n", " ; ", "nope"), T0).unwrap_err();
    assert_eq!(err.message(), "empty schedule");
    let mut zoned = input("n", "0 9 * * *", "notify.sync");
    zoned.tz = "Mars/Olympus";
    assert_eq!(
        add(&db, &zoned, T0).unwrap_err().message(),
        "unknown time zone 'Mars/Olympus': an IANA name like Europe/Paris"
    );
}

#[test]
fn an_unknown_action_lists_the_known_ones_and_a_scan_needs_its_source() {
    let db = testdb();
    let err = add(&db, &input("n", "0 9 * * *", "nope"), T0).unwrap_err();
    assert_eq!(
        err.message(),
        "unknown action 'nope': one of notify.sync, scout.scan, vigie.backup"
    );
    for arg in [None, Some("")] {
        let mut scan = input("n", "0 9 * * *", "scout.scan");
        scan.arg = arg;
        assert_eq!(
            add(&db, &scan, T0).unwrap_err().message(),
            "scout.scan needs the source it scans"
        );
    }
    assert_eq!(listing(&db).unwrap(), Vec::<serde_json::Value>::new());
}

#[test]
fn an_added_row_is_enabled_with_its_next_fire_in_its_zone() {
    let db = testdb();
    let mut row = input("tokyo", "0 18 * * *", "scout.scan");
    row.arg = Some("slack");
    row.tz = "Asia/Tokyo";
    let shown = add(&db, &row, T0).unwrap();
    assert_eq!(shown["enabled"], true);
    assert_eq!(shown["args"], json!({"source": "slack"}));
    assert_eq!(shown["next_run"], "2026-11-21T18:00:00+09:00");
    assert_eq!(shown["last_run"], serde_json::Value::Null);
}

#[test]
fn replacing_a_row_with_the_same_schedule_keeps_its_fire_time_and_a_new_schedule_moves_it() {
    let db = testdb();
    let first = add(&db, &input("n", "0 18 * * *", "notify.sync"), T0).unwrap();
    assert_eq!(first["next_run"], "2026-11-20T18:00:00+01:00");
    let same = add(
        &db,
        &input("n", "0 18 * * *", "notify.sync"),
        T0 + 7.0 * 3600.0,
    )
    .unwrap();
    assert_eq!(same["next_run"], "2026-11-20T18:00:00+01:00");
    let moved = add(&db, &input("n", "0 9 * * *", "notify.sync"), T0).unwrap();
    assert_eq!(moved["next_run"], "2026-11-21T09:00:00+01:00");
    assert_eq!(listing(&db).unwrap().len(), 1);
}

#[test]
fn a_disabled_row_has_no_fire_time_and_is_re_enabled_from_now() {
    let db = testdb();
    add(&db, &input("n", "0 18 * * *", "notify.sync"), T0).unwrap();
    let off = set_enabled(&db, "n", false, T0).unwrap();
    assert_eq!(
        (&off["enabled"], &off["next_run"]),
        (&json!(false), &json!(null))
    );
    let on = set_enabled(&db, "n", true, T0 + 8.0 * 3600.0).unwrap();
    assert_eq!(on["next_run"], "2026-11-21T18:00:00+01:00");
    let readded = add(
        &db,
        &input("n", "0 18 * * *", "notify.sync"),
        T0 + 9.0 * 3600.0,
    )
    .unwrap();
    assert_eq!(readded["next_run"], "2026-11-21T18:00:00+01:00");
    assert!(matches!(
        set_enabled(&db, "missing", true, T0),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn a_re_added_disabled_row_is_enabled_with_a_fresh_fire_time() {
    let db = testdb();
    add(&db, &input("n", "0 18 * * *", "notify.sync"), T0).unwrap();
    set_enabled(&db, "n", false, T0).unwrap();
    let again = add(
        &db,
        &input("n", "0 18 * * *", "notify.sync"),
        T0 + 8.0 * 3600.0,
    )
    .unwrap();
    assert_eq!(again["enabled"], true);
    assert_eq!(again["next_run"], "2026-11-21T18:00:00+01:00");
}

#[test]
fn rm_removes_once_and_the_listing_is_by_name() {
    let db = testdb();
    for name in ["b", "a", "c"] {
        add(&db, &input(name, "0 9 * * *", "vigie.backup"), T0).unwrap();
    }
    let names: Vec<_> = listing(&db)
        .unwrap()
        .iter()
        .map(|r| r["name"].clone())
        .collect();
    assert_eq!(names, [json!("a"), json!("b"), json!("c")]);
    assert_eq!(rm(&db, "b").unwrap(), json!({"removed": "b"}));
    assert!(matches!(rm(&db, "b"), Err(Error::NotFound(_))));
    assert_eq!(listing(&db).unwrap().len(), 2);
}

fn scout(db: &Db, source: &str, start: Option<f64>, end: Option<f64>) {
    db.conn()
        .execute(
            "INSERT INTO scout_scans (source, created_ts, scan_start_ts, scan_end_ts) VALUES (?,?,?,?)",
            rusqlite::params![source, T0 - 100_000.0, start, end],
        )
        .unwrap();
}

fn scan_row(db: &Db, source: &str, schedule: &str, fired: Option<f64>, result: Option<&str>) {
    db.conn()
        .execute(
            "INSERT INTO schedules (name, action, arg, schedule, enabled, next_run, last_fire_ts, last_result)
             VALUES (?, 'scout.scan', ?, ?, 1, ?, ?, ?)",
            rusqlite::params![format!("scout-scan:{source}"), source, schedule, T0 + 600.0, fired, result],
        )
        .unwrap();
}

#[test]
fn a_failed_firing_reads_as_error_with_its_detail_until_a_scan_ends_after_it() {
    let db = testdb();
    scout(&db, "slack", None, None);
    scan_row(
        &db,
        "slack",
        "*/10 * * * *",
        Some(T0 - 100.0),
        Some("error:   the scout broke"),
    );
    let run = scan_run(&db, "slack", T0).unwrap();
    assert_eq!(run["phase"], "error");
    assert_eq!(run["detail"], "the scout broke");
    assert_eq!(run["at"], "2026-11-20T10:58:20Z");
    db.conn()
        .execute("UPDATE schedules SET last_result='error'", [])
        .unwrap();
    assert_eq!(scan_run(&db, "slack", T0).unwrap()["detail"], "");
    db.conn()
        .execute("UPDATE scout_scans SET scan_end_ts=?", [T0 - 50.0])
        .unwrap();
    assert_eq!(scan_run(&db, "slack", T0).unwrap()["phase"], "done");
}

#[test]
fn a_woken_scan_is_running_until_its_end_is_recorded() {
    let db = testdb();
    scout(&db, "slack", None, None);
    scan_row(
        &db,
        "slack",
        "*/10 * * * *",
        Some(T0 - 100.0),
        Some("woke the scout"),
    );
    let run = scan_run(&db, "slack", T0).unwrap();
    assert_eq!(
        (run["phase"].clone(), run["detail"].clone()),
        (json!("running"), json!("woke the scout"))
    );
    db.conn()
        .execute("UPDATE scout_scans SET scan_end_ts=?", [T0 - 20.0])
        .unwrap();
    let run = scan_run(&db, "slack", T0).unwrap();
    assert_eq!(
        (run["phase"].clone(), run["detail"].clone()),
        (json!("done"), json!(null))
    );
    assert_eq!(run["at"], "2026-11-20T10:59:40Z");
}

#[test]
fn a_run_is_stale_only_beyond_two_periods_of_its_schedule() {
    let db = testdb();
    scout(&db, "slack", None, Some(T0 - 1200.0));
    scan_row(&db, "slack", "*/10 * * * *", None, None);
    assert_eq!(scan_run(&db, "slack", T0).unwrap()["phase"], "done");
    assert_eq!(scan_run(&db, "slack", T0 + 1.0).unwrap()["phase"], "stale");
}

#[test]
fn a_scout_that_never_ran_is_never_and_one_with_no_schedule_is_never_stale() {
    let db = testdb();
    scout(&db, "slack", None, None);
    scout(&db, "imessage", None, Some(T0 - 10_000_000.0));
    let never = scan_run(&db, "slack", T0).unwrap();
    assert_eq!(
        (
            never["phase"].clone(),
            never["at"].clone(),
            never["detail"].clone()
        ),
        (json!("never"), json!(null), json!(null))
    );
    assert_eq!(scan_run(&db, "imessage", T0).unwrap()["phase"], "done");
    assert_eq!(scan_run(&db, "whatsapp", T0).unwrap()["phase"], "never");
}

#[test]
fn the_scouts_listing_gives_each_source_its_next_scan_when_its_row_is_enabled() {
    let db = testdb();
    scout(&db, "slack", Some(T0 - 30.0), None);
    scout(&db, "imessage", None, Some(T0 - 60.0));
    scan_row(&db, "slack", "0 18 * * *", None, None);
    scan_row(&db, "imessage", "0 18 * * *", None, None);
    db.conn()
        .execute("UPDATE schedules SET enabled=0 WHERE arg='imessage'", [])
        .unwrap();
    let listed = scouts(&db, T0).unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0]["source"], "imessage");
    assert_eq!(listed[0]["next_scan"], json!(null));
    assert_eq!(listed[0]["scan_end_ts"], "2026-11-20T10:59:00Z");
    assert_eq!(listed[1]["source"], "slack");
    assert_eq!(listed[1]["next_scan"], "2026-11-20T17:00:00Z");
    assert_eq!(listed[1]["run"]["phase"], "running");
    assert_eq!(listed[1]["scan_start_ts"], "2026-11-20T10:59:30Z");
}

#[test]
fn a_zone_the_database_does_not_know_falls_back_to_the_paris_clock() {
    assert_eq!(format_in(T0, "Asia/Tokyo"), "2026-11-20T20:00:00+09:00");
    assert_eq!(format_in(T0, "Mars/Olympus"), format_paris_iso(T0));
    assert_eq!(format_in(T0, "Europe/Paris"), "2026-11-20T12:00:00+01:00");
    assert_eq!(
        format_in(f64::NAN, "Asia/Tokyo"),
        "1970-01-01T01:00:00+01:00"
    );
    assert_eq!(format_paris_iso(f64::INFINITY), "1970-01-01T00:00:00+01:00");
}

#[test]
fn the_earliest_of_several_expressions_fires_and_a_previous_fire_is_skipped() {
    let t = trigger("0 18 * * *;30 13 * * *").unwrap();
    assert_eq!(t.next_epoch(T0, None), Some(T0 + 90.0 * 60.0));
    assert_eq!(
        t.next_epoch(T0, Some(T0 + 90.0 * 60.0)),
        Some(T0 + 6.0 * 3600.0)
    );
    assert_eq!(t.next_epoch(f64::NAN, None), None);
    assert!(trigger_in("0 9 * * *", "UTC").is_ok());
}
