//! A scan's finding claims its to-do's id: refused when it repeats an open to-do, otherwise the next id, which
//! `add_finding_todo` then writes the to-do under. Over `base_db()` (one inbox, no workspace).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use vigie_core::Error;
use vigie_core::levels::Level;
use vigie_db::Db;
use vigie_store::finding::{NewFinding, claim_id};
use vigie_store::store::{
    FindingTodo, NewTodo, TodoSource, add_finding_todo, add_todo, list_todos, set_todo_state,
};
use vigie_testkit::db::{T0, base_db, refusal};

fn claim(db: &Db, title: &str, source: &str) -> Result<String, Error> {
    claim_with(db, title, source, &[])
}

fn claim_with(db: &Db, title: &str, source: &str, siblings: &[String]) -> Result<String, Error> {
    claim_id(
        db,
        &NewFinding {
            title,
            source,
            siblings,
        },
        T0,
    )
}

fn known_finding(db: &Db, id: &str, title: &str, source: &str) {
    add_finding_todo(
        db,
        &FindingTodo {
            id,
            title,
            text: "evidence",
            source,
            level: Level::High,
            recorded_by: Some("scout:test"),
            msg_ts: None,
        },
        T0,
    )
    .unwrap();
}

#[test]
fn a_finding_repeating_an_open_todos_message_or_title_is_refused_naming_it() {
    let db = base_db();
    known_finding(
        &db,
        "S1",
        "Answer Nadine about the quarterly report",
        "gmail-work:0000000000000001 (https://mail.google.com/mail/u/0/#inbox/0000000000000001)",
    );
    let from_flag = add_todo(
        &db,
        &NewTodo {
            title: "Pay the URSSAF bill".to_owned(),
            text: "due Friday".to_owned(),
            sources: vec![TodoSource {
                channel: "slack".to_owned(),
                msg_id: "1700.42".to_owned(),
                permalink: Some("https://x.slack.com/p1700".to_owned()),
                sender: None,
                msg_ts: None,
                chat: None,
            }],
            ..NewTodo::default()
        },
        T0,
    )
    .unwrap();

    assert!(
        refusal(claim(&db, "Reply to Nadine", "gmail-work:0000000000000001"))
            .contains("todo S1 has the same source")
    );
    assert!(
        refusal(claim(
            &db,
            "Reply to Nadine",
            "https://mail.google.com/mail/u/0/#inbox/0000000000000001"
        ))
        .contains("todo S1 has the same source")
    );
    assert!(
        refusal(claim(
            &db,
            "URSSAF",
            "slack:1700.42 (https://x.slack.com/p1700)"
        ))
        .contains(&format!("todo {} has the same source", from_flag.id))
    );
    let refused = refusal(claim(
        &db,
        "answer NADINE — about the quarterly report!",
        "gmail-work:other",
    ));
    assert!(
        refused.starts_with("already known: todo S1 has the same title"),
        "{refused}"
    );
    assert!(refused.ends_with("not recorded"), "{refused}");
}

#[test]
fn a_bare_channel_names_no_message_and_matches_nothing() {
    let db = base_db();
    known_finding(&db, "S1", "Pay the rent", "slack:1700.42");
    assert_eq!(claim(&db, "Something else", "slack").unwrap(), "B");
}

#[test]
fn another_message_of_the_same_chat_is_no_duplicate_but_the_same_message_is() {
    let db = base_db();
    known_finding(
        &db,
        "S1",
        "Buy the mattress",
        "whatsapp:3A00000000000000000A (Claire Dubois)",
    );
    assert!(
        claim(
            &db,
            "Order the matifying papers on Amazon",
            "whatsapp:AC000000000000000000000000000001 (Claire Dubois)"
        )
        .is_ok()
    );
    assert!(
        refusal(claim(
            &db,
            "Reply to Claire",
            "whatsapp:3A00000000000000000A (Claire Dubois)"
        ))
        .contains("todo S1 has the same source")
    );
}

#[test]
fn a_closed_todo_no_longer_blocks_a_finding() {
    let db = base_db();
    let done = add_todo(
        &db,
        &NewTodo {
            title: "Call the bank".to_owned(),
            text: "about the loan".to_owned(),
            source: Some("panel".to_owned()),
            ..NewTodo::default()
        },
        T0,
    )
    .unwrap();
    assert!(refusal(claim(&db, "call the bank", "slack:9")).contains("has the same title"));
    set_todo_state(&db, &done.id, "done", None, T0 + 1.0).unwrap();
    assert!(claim(&db, "Call the bank", "slack:9").is_ok());
}

#[test]
fn a_refused_claim_spends_no_id() {
    let db = base_db();
    known_finding(&db, "S1", "Renew the domain", "slack:1");
    assert!(refusal(claim(&db, "renew the domain", "slack:2")).contains("same title"));
    assert!(refusal(claim(&db, "", "slack:3")).contains("one non-empty line"));
    assert_eq!(claim(&db, "Something else", "slack:4").unwrap(), "B");
}

#[test]
fn a_claimed_id_is_taken_from_the_sequence_each_time() {
    let db = base_db();
    assert_eq!(claim(&db, "First", "slack:1").unwrap(), "B");
    assert_eq!(claim(&db, "Second", "slack:2").unwrap(), "C");
}

#[test]
fn a_sibling_shares_the_source_of_its_message_but_not_its_title() {
    let db = base_db();
    known_finding(&db, "S1", "Pay the invoice", "slack:1700.42");
    let siblings = vec!["S1".to_owned()];
    assert!(claim_with(&db, "Book the venue", "slack:1700.42", &siblings).is_ok());
    assert!(
        refusal(claim_with(
            &db,
            "pay the invoice!",
            "slack:1700.42",
            &siblings
        ))
        .contains("todo S1 has the same title")
    );
    assert!(
        refusal(claim_with(&db, "Book the venue", "slack:1700.42", &[]))
            .contains("todo S1 has the same source")
    );
}

#[test]
fn a_title_that_is_empty_or_runs_over_two_lines_is_refused() {
    let db = base_db();
    for title in ["", "   ", "one\ntwo"] {
        assert!(
            refusal(claim(&db, title, "slack:1")).contains("--title must be one non-empty line"),
            "{title:?}"
        );
    }
}

#[test]
fn a_finding_todo_is_written_under_its_claimed_id_at_the_findings_level_and_source() {
    let db = base_db();
    let id = claim(&db, "Disk full", "message disk full").unwrap();
    let todo = add_finding_todo(
        &db,
        &FindingTodo {
            id: &id,
            title: "Disk full",
            text: "the volume is at 99%",
            source: "message disk full",
            level: Level::High,
            recorded_by: Some("scout:slack"),
            msg_ts: None,
        },
        T0,
    )
    .unwrap();
    assert_eq!(
        (
            todo.id.as_str(),
            todo.level.as_str(),
            todo.source.as_str(),
            todo.recorded_by.as_deref()
        ),
        (
            id.as_str(),
            "HIGH",
            "message disk full",
            Some("scout:slack")
        )
    );
    let listed: Vec<String> = list_todos(&db, true, T0)
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(listed, [id]);
}
