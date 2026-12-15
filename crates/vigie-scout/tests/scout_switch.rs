//! `scout enable|disable|remove`: a scout is a source switched on, a `scout_scans` row and its `scout-scan:<source>`
//! schedule row; off drops both and keeps the source's cursors.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use vigie_core::Error;
use vigie_db::{Db, testdb};
use vigie_scout::Source;
use vigie_scout::switch::{disable_source, enable_source, remove_source};
use vigie_scout::tracker::{find_scout, read_scout};
use vigie_store::sources::{add_source, listed_sources, running_sources};

const T0: f64 = 1_800_000_000.0;

fn cron(db: &Db, name: &str) -> Option<(String, String, Option<String>, Option<f64>)> {
    use rusqlite::OptionalExtension as _;
    db.conn()
        .query_row(
            "SELECT schedule, action, arg, next_run FROM schedules WHERE name=?",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .unwrap()
}

fn listed(db: &Db) -> Vec<String> {
    listed_sources(db)
        .unwrap()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

#[test]
fn enable_writes_the_row_and_the_sources_schedule_once_and_lists_it() {
    let db = testdb();
    let on = enable_source(&db, "whatsapp", T0).unwrap();
    assert_eq!((on.source, on.already), (Source::Whatsapp, false));
    assert_eq!(read_scout(&db, "whatsapp").unwrap().created_ts, T0);
    let (schedule, action, arg, next) = cron(&db, "scout-scan:whatsapp").unwrap();
    assert_eq!(
        (schedule.as_str(), action.as_str(), arg.as_deref()),
        ("*/10 * * * *", "scout.scan", Some("whatsapp"))
    );
    assert!(next.is_some_and(|n| n >= T0), "its next scan is computed");
    assert!(listed_sources(&db).unwrap().contains(&"whatsapp"));
    let again = enable_source(&db, "whatsapp", T0 + 1.0).unwrap();
    assert!(again.already);
    assert_eq!(
        read_scout(&db, "whatsapp").unwrap().created_ts,
        T0,
        "the first enable's row stays"
    );
    assert_eq!(
        running_sources(&db)
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>(),
        ["whatsapp"]
    );
    assert!(enable_source(&db, "all", T0).is_err(), "`all` is no source");
}

#[test]
fn disable_drops_the_row_and_the_schedule_keeps_the_cursors_and_the_listing() {
    let db = testdb();
    enable_source(&db, "slack", T0).unwrap();
    db.conn()
        .execute(
            "INSERT INTO scout_cursors (source, scope, cursor, updated_ts) VALUES ('slack', 'all', '42', ?)",
            rusqlite::params![T0],
        )
        .unwrap();
    let off = disable_source(&db, "slack", T0).unwrap();
    assert_eq!((off.was_on, off.cron_removed), (true, true));
    assert_eq!(find_scout(&db, "slack").unwrap(), None);
    assert_eq!(cron(&db, "scout-scan:slack"), None);
    let cursors: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM scout_cursors WHERE source='slack'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cursors, 1);
    assert!(listed_sources(&db).unwrap().contains(&"slack"));
    assert_eq!(
        read_scout(&db, "slack").unwrap_err().message(),
        "source slack is off: `vigie scout enable --source slack` turns it on"
    );
    let twice = disable_source(&db, "slack", T0).unwrap();
    assert_eq!((twice.was_on, twice.cron_removed), (false, false));
}

#[test]
fn remove_disables_first_then_unlists() {
    let db = testdb();
    enable_source(&db, "gmail-work", T0).unwrap();
    let out = remove_source(&db, "gmail-work", T0).unwrap();
    assert!(out.disabled);
    assert!(!out.listed.contains(&Source::GmailWork));
    assert_eq!(cron(&db, "scout-scan:gmail-work"), None);
    assert_eq!(
        remove_source(&db, "gmail-work", T0).unwrap_err().message(),
        "gmail-work is not listed"
    );
}

#[test]
fn lists_slack_and_both_gmails_by_default_and_every_source_switched_on_without_turning_any_off() {
    let db = testdb();
    assert_eq!(listed(&db), ["slack", "gmail-work", "gmail-perso"]);
    // A db from before the list, with a WhatsApp scan running: it stays, and is listed.
    db.conn()
        .execute(
            "INSERT INTO scout_scans (source, created_ts) VALUES ('whatsapp', ?1)",
            rusqlite::params![T0],
        )
        .unwrap();
    assert_eq!(
        listed(&db),
        ["slack", "gmail-work", "gmail-perso", "whatsapp"]
    );
}

#[test]
fn adds_a_source_with_its_switch_off_once_enabling_an_unlisted_source_lists_it() {
    let db = testdb();
    let added = add_source(&db, "imessage", T0).unwrap();
    assert!(added.contains(&"imessage"));
    assert!(running_sources(&db).unwrap().is_empty());
    let again = add_source(&db, "imessage", T0).unwrap_err();
    assert!(matches!(again, Error::Refused { .. }), "{again:?}");

    enable_source(&db, "whatsapp", T0).unwrap();
    // As a db from before the list: the source is on, nothing is stored.
    db.conn()
        .execute("DELETE FROM settings WHERE id='scout.sources'", [])
        .unwrap();
    disable_source(&db, "whatsapp", T0).unwrap();
    assert!(listed(&db).contains(&"whatsapp".to_owned()));
}

#[test]
fn a_disabled_scouts_schedule_row_is_back_with_a_fresh_fire_time_when_it_is_enabled_again() {
    let db = testdb();
    enable_source(&db, "slack", T0).unwrap();
    disable_source(&db, "slack", T0).unwrap();
    enable_source(&db, "slack", T0 + 86_400.0).unwrap();
    let (_, _, _, next) = cron(&db, "scout-scan:slack").unwrap();
    assert!(next.is_some_and(|n| n >= T0 + 86_400.0));
}
