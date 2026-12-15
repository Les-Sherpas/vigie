//! The pause lookup, closing scans left open, and the schedule defaults.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

use serde_json::json;
use vigie_db::testdb;
use vigie_scout::pauses;
use vigie_scout::schedule::{scan_schedule, scan_seed};
use vigie_scout::tracker::{Source, close_open_scans};

const T0: f64 = 1_795_172_400.0;

#[test]
fn a_held_pause_is_found_by_its_reason_and_an_unknown_reason_is_refused() {
    let db = testdb();
    assert!(!pauses::held(&db, "section").unwrap());
    pauses::insert(&db, "section", T0).unwrap();
    assert!(pauses::held(&db, "section").unwrap());
    assert!(!pauses::held(&db, "stopped").unwrap());
    let err = pauses::held(&db, "lunch").unwrap_err();
    assert!(
        err.message().contains("unknown pause reason"),
        "{}",
        err.message()
    );
}

#[test]
fn closing_open_scans_ends_only_the_scans_that_started_after_their_last_end() {
    let db = testdb();
    for (source, start, end) in [
        ("slack", Some(T0 - 100.0), None),
        ("gmail-work", Some(T0 - 100.0), Some(T0 - 200.0)),
        ("gmail-perso", Some(T0 - 100.0), Some(T0 - 50.0)),
        ("whatsapp", None, None),
        ("imessage", Some(T0 - 100.0), Some(T0 - 100.0)),
    ] {
        db.conn()
            .execute(
                "INSERT INTO scout_scans (source, created_ts, scan_start_ts, scan_end_ts) VALUES (?,?,?,?)",
                rusqlite::params![source, T0 - 1000.0, start, end],
            )
            .unwrap();
    }
    assert_eq!(close_open_scans(&db, T0).unwrap(), ["gmail-work", "slack"]);
    let ends: Vec<Option<f64>> = ["slack", "gmail-work", "gmail-perso", "whatsapp", "imessage"]
        .iter()
        .map(|s| {
            db.conn()
                .query_row(
                    "SELECT scan_end_ts FROM scout_scans WHERE source=?",
                    [s],
                    |r| r.get(0),
                )
                .unwrap()
        })
        .collect();
    assert_eq!(
        ends,
        [Some(T0), Some(T0), Some(T0 - 50.0), None, Some(T0 - 100.0)]
    );
    assert_eq!(
        close_open_scans(&db, T0 + 1.0).unwrap(),
        Vec::<String>::new()
    );
}

#[test]
fn a_source_has_a_default_schedule_and_an_unknown_one_is_an_internal_error() {
    assert_eq!(
        scan_schedule("slack").unwrap(),
        scan_seed("slack").unwrap().schedule
    );
    assert_eq!(
        scan_schedule("fax").unwrap_err().message(),
        "no default scan schedule for source \"fax\""
    );
    assert!(scan_seed("fax").is_err());
}

#[test]
fn a_source_serialises_as_its_name() {
    assert_eq!(
        serde_json::to_value(Source::GmailWork).unwrap(),
        json!("gmail-work")
    );
}
