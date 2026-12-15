//! A source's own icon: stored by hash, listed in source order, and every change of it moves the generation.
#![allow(clippy::unwrap_used)]

use vigie_db::testdb;
use vigie_scout::Source;
use vigie_scout::icons::{list, reset, set, sha_of, stored, url};
use vigie_store::generation::current;

#[test]
fn the_version_in_the_url_is_the_first_16_hex_digits_of_the_sha256() {
    assert_eq!(sha_of(b"abc"), "ba7816bf8f01cfea");
    assert_eq!(
        url(Source::GmailWork, "ba7816bf8f01cfea"),
        "/v1/sources/gmail-work/icon?v=ba7816bf8f01cfea"
    );
}

#[test]
fn a_set_icon_is_stored_listed_and_replaced_by_a_new_upload() {
    let db = testdb();
    assert_eq!(stored(&db, Source::Slack).unwrap(), None);
    assert_eq!(list(&db).unwrap(), vec![]);
    let first = set(&db, Source::Slack, "image/png", b"one", 10.0).unwrap();
    assert_eq!(first.url, url(Source::Slack, &sha_of(b"one")));
    let icon = stored(&db, Source::Slack).unwrap().unwrap();
    assert_eq!(
        (icon.mime.as_str(), icon.bytes.as_slice(), icon.sha.as_str()),
        ("image/png", b"one".as_slice(), sha_of(b"one").as_str())
    );
    let second = set(&db, Source::Slack, "image/webp", b"two", 11.0).unwrap();
    assert_ne!(first.url, second.url);
    let icon = stored(&db, Source::Slack).unwrap().unwrap();
    assert_eq!(
        (icon.mime.as_str(), icon.bytes),
        ("image/webp", b"two".to_vec())
    );
    assert_eq!(list(&db).unwrap(), vec![second]);
}

#[test]
fn listed_icons_follow_the_source_order_not_the_upload_order() {
    let db = testdb();
    set(&db, Source::Imessage, "image/png", b"i", 1.0).unwrap();
    set(&db, Source::Slack, "image/png", b"s", 2.0).unwrap();
    set(&db, Source::GmailPerso, "image/png", b"g", 3.0).unwrap();
    let order: Vec<Source> = list(&db).unwrap().iter().map(|i| i.source).collect();
    assert_eq!(order, [Source::Slack, Source::GmailPerso, Source::Imessage]);
}

#[test]
fn an_icon_change_bumps_the_generation_and_a_reset_of_nothing_does_not() {
    let db = testdb();
    let start = current(&db).unwrap();
    set(&db, Source::Whatsapp, "image/png", b"w", 1.0).unwrap();
    assert_eq!(current(&db).unwrap(), start + 1);
    assert!(!reset(&db, Source::Slack).unwrap());
    assert_eq!(current(&db).unwrap(), start + 1);
    assert!(reset(&db, Source::Whatsapp).unwrap());
    assert_eq!(current(&db).unwrap(), start + 2);
    assert_eq!(stored(&db, Source::Whatsapp).unwrap(), None);
    assert!(!reset(&db, Source::Whatsapp).unwrap());
}
