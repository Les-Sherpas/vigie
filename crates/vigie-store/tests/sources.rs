//! The list Settings → Scout shows: the sources listed, and what listing and unlisting one writes.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use vigie_store::generation::current;
use vigie_store::sources::{add_source, keep_listed, listed_sources, unlist_source};
use vigie_testkit::db::{T0, base_db, refusal};

#[test]
fn a_source_is_listed_by_default_added_unlisted_and_kept_once_its_scout_ran() {
    let db = base_db();
    assert_eq!(
        listed_sources(&db).unwrap(),
        ["slack", "gmail-work", "gmail-perso"]
    );
    let before = current(&db).unwrap();
    assert_eq!(
        add_source(&db, "imessage", T0).unwrap(),
        ["slack", "gmail-work", "gmail-perso", "imessage"]
    );
    assert!(
        current(&db).unwrap() > before,
        "a source write bumps the generation"
    );
    assert_eq!(
        refusal(add_source(&db, "imessage", T0)),
        "imessage is already listed"
    );
    assert!(refusal(add_source(&db, "telegram", T0)).starts_with("unknown source 'telegram'"));
    assert_eq!(
        unlist_source(&db, "slack", T0).unwrap(),
        ["gmail-work", "gmail-perso", "imessage"]
    );
    assert_eq!(
        refusal(unlist_source(&db, "slack", T0)),
        "slack is not listed"
    );
    keep_listed(&db, "slack", T0).unwrap();
    assert_eq!(
        listed_sources(&db).unwrap(),
        ["slack", "gmail-work", "gmail-perso", "imessage"]
    );
}

#[test]
fn a_running_scout_stays_listed_and_cannot_be_unlisted_until_it_is_off() {
    let db = base_db();
    db.conn()
        .execute(
            "INSERT INTO scout_scans (source, created_ts) VALUES ('whatsapp', 0)",
            [],
        )
        .unwrap();
    assert!(listed_sources(&db).unwrap().contains(&"whatsapp"));
    assert!(refusal(unlist_source(&db, "whatsapp", T0)).contains("turn it off first"));
    db.conn().execute("DELETE FROM scout_scans", []).unwrap();
    assert!(!listed_sources(&db).unwrap().contains(&"whatsapp"));
}
