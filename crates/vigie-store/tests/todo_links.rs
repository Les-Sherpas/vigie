//! Todos follow their linked tickets.
//!
//! The integrator checks that
//! a ticket exists before it links one (spec §3.2), so the unknown-slug refusal is its own. A ticket closes here as
//! a host `ticket.closed` leaves its links (`closed_ts` set); the close hook is `ticket_closed`, a removed
//! ticket's link is gone the way the reconcile pass removes it.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use vigie_db::Db;
use vigie_store::links::{link_todo, sync_todo_links, ticket_closed, unlink_todo};
use vigie_store::store::{NewTodo, Todo, TodoTicket, add_todo, resolve_todo_id, set_todo_state};
use vigie_testkit::db::{T0, base_db};

const KEY: &str = "/test/workspace";

fn todo(db: &Db, text: &str) -> Todo {
    add_todo(
        db,
        &NewTodo {
            title: text.to_owned(),
            text: text.to_owned(),
            source: Some("panel".to_owned()),
            ..NewTodo::default()
        },
        T0,
    )
    .unwrap()
}

/// Link `t` to the open ticket `slug` of the workspace, then sync.
fn link(db: &Db, t: &Todo, slug: &str, now: f64) -> Todo {
    link_todo(db, &t.id, KEY, slug, None, now).unwrap()
}

/// The ticket closes: its links say so, as `ticket.closed` leaves them before the sync.
fn finish(db: &Db, slug: &str, now: f64) {
    db.conn()
        .execute(
            "UPDATE todo_tickets SET closed_ts=? WHERE workspace=? AND slug=?",
            rusqlite::params![now, KEY, slug],
        )
        .unwrap();
}

fn state(db: &Db, t: &Todo) -> String {
    resolve_todo_id(db, &t.id, T0).unwrap().state
}

fn sources(db: &Db, t: &Todo) -> Vec<String> {
    let mut stmt = db
        .conn()
        .prepare("SELECT source FROM todo_events WHERE todo_id=? ORDER BY id")
        .unwrap();
    stmt.query_map([t.id.as_str()], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn a_linked_todo_is_in_progress_while_its_ticket_is_open_done_once_it_is_closed() {
    let db = base_db();
    let t = todo(&db, "fix the deploy");
    let linked = link(&db, &t, "m1", T0 + 1.0);
    assert_eq!(linked.state, "in_progress");
    assert_eq!(
        linked.tickets,
        [TodoTicket {
            workspace: KEY.to_owned(),
            slug: "m1".to_owned(),
            closed: false
        }]
    );
    assert_eq!(linked.clone().viewed_by(KEY).subjects, ["m1"]);
    assert_eq!(
        linked.viewed_by("/perso/other").subjects,
        Vec::<String>::new()
    );
    finish(&db, "m1", T0 + 2.0);
    assert_eq!(
        sync_todo_links(&db, T0 + 3.0).unwrap(),
        [format!("{} → done", t.id)]
    );
    assert_eq!(state(&db, &t), "done");
    assert_eq!(sources(&db, &t), ["main", "sync", "sync"]);
    assert_eq!(
        sync_todo_links(&db, T0 + 4.0).unwrap(),
        Vec::<String>::new()
    );
}

#[test]
fn done_once_every_linked_ticket_is_closed() {
    let db = base_db();
    let t = todo(&db, "fix the deploy");
    link(&db, &t, "m1", T0);
    link(&db, &t, "m2", T0);
    finish(&db, "m1", T0 + 1.0);
    sync_todo_links(&db, T0 + 2.0).unwrap();
    assert_eq!(state(&db, &t), "in_progress");
    finish(&db, "m2", T0 + 3.0);
    sync_todo_links(&db, T0 + 4.0).unwrap();
    assert_eq!(state(&db, &t), "done");
}

#[test]
fn a_todo_closed_by_hand_stays_closed_whatever_its_tickets_do() {
    let db = base_db();
    let t = todo(&db, "fix the deploy");
    link(&db, &t, "m1", T0);
    set_todo_state(&db, &t.id, "cancelled", None, T0 + 1.0).unwrap();
    finish(&db, "m1", T0 + 2.0);
    sync_todo_links(&db, T0 + 3.0).unwrap();
    assert_eq!(state(&db, &t), "cancelled");
    link(&db, &t, "m2", T0 + 4.0);
    assert_eq!(state(&db, &t), "cancelled");
}

#[test]
fn a_persons_move_after_the_sync_stands_until_a_ticket_moves() {
    let db = base_db();
    let t = todo(&db, "fix the deploy");
    link(&db, &t, "m1", T0);
    set_todo_state(&db, &t.id, "ask", Some("waiting on Seb"), T0 + 1.0).unwrap();
    sync_todo_links(&db, T0 + 2.0).unwrap();
    assert_eq!(state(&db, &t), "ask");
    finish(&db, "m1", T0 + 3.0);
    sync_todo_links(&db, T0 + 4.0).unwrap();
    assert_eq!(state(&db, &t), "done");
}

#[test]
fn a_todo_the_sync_closed_reopens_when_a_new_open_ticket_is_linked() {
    let db = base_db();
    let t = todo(&db, "fix the deploy");
    link(&db, &t, "m1", T0);
    finish(&db, "m1", T0 + 1.0);
    sync_todo_links(&db, T0 + 2.0).unwrap();
    assert_eq!(link(&db, &t, "m2", T0 + 3.0).state, "in_progress");
}

#[test]
fn unlinking_the_last_ticket_sends_a_sync_started_todo_back_to_its_earlier_state_a_missing_link_refuses()
 {
    let db = base_db();
    let t = todo(&db, "fix the deploy");
    link(&db, &t, "m1", T0);
    let unlinked = unlink_todo(&db, &t.id, KEY, "m1", T0 + 1.0).unwrap();
    assert_eq!(unlinked.state, "new");
    assert_eq!(unlinked.tickets, Vec::<TodoTicket>::new());
    let again = unlink_todo(&db, &t.id, KEY, "m1", T0 + 2.0).unwrap_err();
    assert!(again.is_refusal(), "{again:?}");
    assert_eq!(
        again.message(),
        format!("todo {} is not linked to subject 'm1'", t.id)
    );
}

#[test]
fn a_removed_tickets_todo_catches_up_at_the_next_sync() {
    let db = base_db();
    let t = todo(&db, "fix the deploy");
    link(&db, &t, "m1", T0);
    db.conn()
        .execute("DELETE FROM todo_tickets WHERE slug='m1'", [])
        .unwrap();
    assert_eq!(state(&db, &t), "in_progress");
    assert_eq!(
        sync_todo_links(&db, T0 + 1.0).unwrap(),
        [format!("{} → new", t.id)]
    );
}

#[test]
fn a_todo_that_was_asking_returns_to_ask_when_its_last_link_goes() {
    let db = base_db();
    let t = todo(&db, "fix the deploy");
    vigie_store::store::set_todo_state(&db, &t.id, "ask", Some("which one?"), T0).unwrap();
    link(&db, &t, "m1", T0 + 1.0);
    assert_eq!(state(&db, &t), "in_progress");
    let unlinked = unlink_todo(&db, &t.id, KEY, "m1", T0 + 2.0).unwrap();
    assert_eq!(unlinked.state, "ask");
    assert_eq!(unlinked.note, "which one?");
}

#[test]
fn the_close_hook_moves_the_linked_todo() {
    let db = base_db();
    let t = todo(&db, "fix the deploy");
    let other = todo(&db, "elsewhere");
    link(&db, &t, "m1", T0);
    link_todo(&db, &other.id, "/perso/other", "m1", None, T0).unwrap();
    assert_eq!(
        ticket_closed(&db, KEY, "m1", T0 + 1.0, T0 + 5.0).unwrap(),
        [format!("{} → done", t.id)]
    );
    assert_eq!(state(&db, &t), "done");
    // The same slug in another workspace is another ticket: still open.
    assert_eq!(state(&db, &other), "in_progress");
    assert_eq!(
        ticket_closed(&db, KEY, "m1", T0 + 1.0, T0 + 6.0).unwrap(),
        Vec::<String>::new()
    );
}
