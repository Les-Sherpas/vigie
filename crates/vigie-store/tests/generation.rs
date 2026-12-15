//! `generation` (spec §3.3): every write of a to-do, source, link or follow-up bumps it once, in the
//! write's own transaction, including the ones that move no count; a refused write and a no-op leave it.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use serde_json::json;
use vigie_core::levels::Level;
use vigie_db::Db;
use vigie_store::followups::{self, Change, State};
use vigie_store::generation::{bump, current};
use vigie_store::links::{link_todo, ticket_closed, unlink_todo};
use vigie_store::store::{
    attach_citation, mark_todos_seen, postpone_todo, set_todo_level, set_todo_state,
    set_todo_title, undo_todo,
};
use vigie_testkit::db::{T0, base_db, disk_db, refusal};
use vigie_testkit::seeds::{add, message};

const KEY: &str = "/test/workspace";

/// Runs `write` and answers how much it moved the generation.
fn moved(db: &Db, write: impl FnOnce()) -> i64 {
    let before = current(db).unwrap();
    write();
    current(db).unwrap() - before
}

#[test]
fn starts_at_zero_with_no_row_and_the_first_write_creates_it() {
    let db = base_db();
    assert_eq!(current(&db).unwrap(), 0);
    let rows: i64 = db
        .conn()
        .query_row("SELECT count(*) FROM generation", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0, "migration 1 seeds no generation row");
    add(&db, "first", T0);
    assert_eq!(current(&db).unwrap(), 1);
}

#[test]
fn a_bump_outside_a_transaction_is_refused() {
    let db = base_db();
    assert!(bump(db.conn()).is_err());
    assert_eq!(current(&db).unwrap(), 0);
}

#[test]
fn a_title_a_note_and_a_level_each_bump_it_once() {
    let db = base_db();
    let todo = add(&db, "watched", T0);
    assert_eq!(
        moved(&db, || {
            set_todo_title(&db, &todo.id, "Renamed", T0 + 1.0).unwrap();
        }),
        1
    );
    set_todo_state(&db, &todo.id, "ask", Some("which one?"), T0 + 2.0).unwrap();
    // The same state, another note: no count moves, the generation does.
    assert_eq!(
        moved(&db, || {
            set_todo_state(&db, &todo.id, "ask", Some("which one, now?"), T0 + 3.0).unwrap();
        }),
        1
    );
    assert_eq!(
        moved(&db, || {
            set_todo_level(&db, &todo.id, Level::High, T0 + 4.0).unwrap();
        }),
        1
    );
    assert_eq!(
        moved(&db, || {
            postpone_todo(&db, &todo.id, "1d", T0 + 5.0).unwrap();
            undo_todo(&db, &todo.id, T0 + 6.0).unwrap();
        }),
        2
    );
}

#[test]
fn a_refused_write_and_a_seen_mark_that_changes_nothing_leave_it() {
    let db = base_db();
    let todo = add(&db, "needs a reason", T0);
    assert_eq!(
        moved(&db, || {
            refusal(set_todo_state(&db, &todo.id, "ask", None, T0 + 1.0));
            refusal(set_todo_title(&db, &todo.id, "two\nlines", T0 + 1.0));
            refusal(vigie_store::store::add_todo(
                &db,
                &vigie_testkit::seeds::panel("needs a reason", "Again"),
                T0 + 1.0,
            ));
            assert_eq!(
                mark_todos_seen(&db, &["nope".to_owned()], T0 + 1.0).unwrap(),
                0
            );
        }),
        0
    );
    assert_eq!(
        moved(&db, || {
            mark_todos_seen(&db, std::slice::from_ref(&todo.id), T0 + 2.0).unwrap();
        }),
        1,
        "the unseen dot moves"
    );
}

#[test]
fn a_source_attach_bumps_it() {
    let db = base_db();
    let todo = add(&db, "a commitment", T0);
    let cited = message("slack", "C1:1795353808.320649");
    assert_eq!(
        moved(&db, || {
            attach_citation(&db, &todo.id, &cited, Some(T0 + 86_400.0), T0 + 1.0).unwrap();
        }),
        1
    );
}

#[test]
fn a_link_an_unlink_and_a_ticket_close_bump_it_a_repeated_link_does_not() {
    let db = base_db();
    let todo = add(&db, "fix the deploy", T0);
    // The link, then the sync's move to in_progress.
    assert_eq!(
        moved(&db, || {
            link_todo(&db, &todo.id, KEY, "m1", None, T0 + 1.0).unwrap();
        }),
        2
    );
    assert_eq!(
        moved(&db, || {
            link_todo(&db, &todo.id, KEY, "m1", None, T0 + 2.0).unwrap();
        }),
        0
    );
    // The close on the link, then the sync's move to done.
    assert_eq!(
        moved(&db, || {
            ticket_closed(&db, KEY, "m1", T0 + 3.0, T0 + 3.0).unwrap();
        }),
        2
    );
    assert_eq!(
        moved(&db, || {
            unlink_todo(&db, &todo.id, KEY, "m1", T0 + 4.0).unwrap();
        }),
        1
    );
}

#[test]
fn a_follow_up_written_then_moved_from_looking_to_ready_bumps_it_each_time() {
    let db = base_db();
    let todo = add(&db, "move the review", T0);
    let spec = followups::parse(
        &json!({
            "kind": "calendar",
            "op": "update",
            "calendar": "work",
            "match": {"title": "Review"},
            "event": {"title": "Review, moved"}
        }),
        "gmail-work",
    )
    .unwrap();
    let target = message("gmail-work", "18c1f");
    let mut id = 0;
    assert_eq!(
        moved(&db, || {
            id = followups::insert(&db, &todo.id, &target, &spec, T0).unwrap();
        }),
        1
    );
    let order = Change {
        token: Some(Some("t1")),
        scout: Some("gmail-work"),
        dispatched_ts: Some(T0 + 1.0),
        ..Change::default()
    };
    followups::transition(&db, id, &[State::Open], State::Looking, &order, T0 + 1.0).unwrap();
    let found = json!({"title": "Review", "start": "2026-12-08T10:00:00+01:00"});
    let ready = Change {
        event_id: Some("ev1"),
        current: Some(&found),
        token: Some(None),
        held_token: Some("t1"),
        ..Change::default()
    };
    assert_eq!(
        moved(&db, || {
            followups::transition(&db, id, &[State::Looking], State::Ready, &ready, T0 + 2.0)
                .unwrap();
        }),
        1
    );
    assert_eq!(
        followups::read(&db, id).unwrap().followup.state,
        State::Ready
    );
    assert_eq!(
        moved(&db, || {
            refusal(followups::transition(
                &db,
                id,
                &[State::Looking],
                State::Ready,
                &ready,
                T0 + 3.0,
            ));
        }),
        0,
        "a refused move bumps nothing"
    );
}

#[test]
fn a_reset_bumps_it() {
    let disk = disk_db();
    add(&disk.db, "to be reset", T0);
    let plan = vigie_store::reset::ResetPlan {
        since: T0,
        channels: vec!["slack".to_owned()],
    };
    assert_eq!(
        moved(&disk.db, || {
            vigie_store::reset::reset_todos(&disk.db, &plan, T0 + 1.0, true).unwrap();
        }),
        1
    );
}
