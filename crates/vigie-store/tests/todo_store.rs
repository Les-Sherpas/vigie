//! The triage list's store, one `#[test]` per TS `it`, over `testdb()` (`vigie_testkit::db::base_db`): one inbox, no
//! workspace. The TS `add` helper is `seeds::add` here. Left out: the unknown-workspace refusals of `add` and `list`
//! (no workspace) and the `scout prefilter-report` counts of the noise case (`vigie-scout`'s `scout_prefilter.rs`);
//! the `Todo`s it reads are checked whole (`todos_of`'s attachments included).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use vigie_core::levels::Level;
use vigie_db::Db;
use vigie_store::store::{
    NewTodo, POSTPONE_WINDOWS, SET_STATES, TODO_STATES, Todo, TodoSource, add_todo, list_todos,
    mark_todos_seen, move_todo, postpone_todo, resolve_todo_id, set_todo_level, set_todo_state,
    set_todo_title, undo_todo,
};
use vigie_testkit::db::{T0, base_db, count, refusal};
use vigie_testkit::seeds::{add, cited, message as one, panel};

/// The journal lines of a todo: state, postpone window and note, oldest first (`ORDER BY id`).
fn events(db: &Db, todo: &Todo) -> Vec<(String, Option<f64>, String)> {
    let mut stmt = db
        .conn()
        .prepare("SELECT state, postponed_until, note FROM todo_events WHERE todo_id=? ORDER BY id")
        .unwrap();
    stmt.query_map([todo.id.as_str()], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn last_event(db: &Db, todo: &Todo) -> Option<(String, Option<f64>, String)> {
    events(db, todo).pop()
}

fn texts(todos: &[Todo]) -> Vec<&str> {
    todos.iter().map(|t| t.text.as_str()).collect()
}

#[test]
fn keeps_who_recorded_the_finding_and_reads_unknown_when_nobody_did() {
    let db = base_db();
    let named = add_todo(
        &db,
        &NewTodo {
            recorded_by: Some("Ann".to_owned()),
            ..cited("one", "One", vec![one("gmail-work", "m1")])
        },
        T0,
    )
    .unwrap();
    assert_eq!(named.recorded_by.as_deref(), Some("Ann"));
    assert_eq!(named.source, "gmail-work");
    assert_eq!(
        resolve_todo_id(&db, &named.id, T0)
            .unwrap()
            .recorded_by
            .as_deref(),
        Some("Ann")
    );
    let unnamed = add_todo(&db, &cited("two", "Two", vec![one("gmail-work", "m2")]), T0).unwrap();
    assert_eq!(unnamed.recorded_by, None);
}

#[test]
fn set_title_renames_journals_the_rename_and_leaves_the_triage_clock_alone() {
    let db = base_db();
    let todo = add(&db, "A finding whose title migration cut", T0);
    let later = T0 + 3600.0;
    let renamed = set_todo_title(&db, &todo.id, " A title the scout meant ", later).unwrap();
    assert_eq!(renamed.title, "A title the scout meant");
    assert_eq!(renamed.state, todo.state);
    assert_eq!(renamed.state_ts, todo.state_ts);
    // The journal keeps the state each edit left behind, so a rename is a row like any other.
    assert_eq!(events(&db, &todo).len(), 2);
    let last = last_event(&db, &todo).unwrap();
    assert_eq!(
        (last.2.as_str(), last.0.as_str()),
        ("", todo.state.as_str())
    );
    refusal(set_todo_title(&db, &todo.id, &"x".repeat(61), later));
    refusal(set_todo_title(&db, &todo.id, "two\nlines", later));
    assert_eq!(events(&db, &todo).len(), 2);
}

#[test]
fn keeps_the_title_apart_from_the_text_and_refuses_one_the_folded_row_cannot_draw_whole() {
    let db = base_db();
    let todo = add_todo(
        &db,
        &NewTodo {
            title: "  Short  ".to_owned(),
            ..panel("A long paragraph.", "")
        },
        T0,
    )
    .unwrap();
    assert_eq!(todo.title, "Short");
    assert_eq!(todo.text, "A long paragraph.");
    let long = "x".repeat(61);
    for title in ["", "   ", "two\nlines", long.as_str()] {
        refusal(add_todo(&db, &panel(&format!("t {title}"), title), T0));
    }
    let sixty = "é".repeat(60);
    assert_eq!(
        add_todo(&db, &panel("sixty", &sixty), T0).unwrap().title,
        sixty
    );
}

#[test]
fn a_row_stored_with_an_empty_title_reads_as_migration_26s_derived_title_and_the_row_keeps_its_empty_one()
 {
    // The texts and titles of migration 26's own backfill test: the read side derives the same.
    let texts: [(&str, String, String); 5] = [
        (
            "a",
            "Is the deploy script missing a timeout? It hangs on ssh.".to_owned(),
            "Is the deploy script missing a timeout?".to_owned(),
        ),
        (
            "b",
            "The host advises applying the security updates. Released on 21/10.".to_owned(),
            "The host advises applying the security updates".to_owned(),
        ),
        (
            "c",
            "GitHub asks the user to review the updated permissions of the Acme Terraform App, installation 1234"
                .to_owned(),
            "GitHub asks the user to review the updated permissions of…".to_owned(),
        ),
        ("d", "x".repeat(70), format!("{}…", "x".repeat(59))),
        ("e", "short.".to_owned(), "short".to_owned()),
    ];
    let db = base_db();
    // What a CLI older than migration 26 leaves: no `--title`, so the column's default.
    for (id, text, _) in &texts {
        db.conn()
            .execute(
                "INSERT INTO todos (id, text, source, state, created_ts, updated_ts) VALUES (?, ?, 'scout', 'new', ?, ?)",
                rusqlite::params![id, text, T0, T0],
            )
            .unwrap();
    }
    let titled = add(&db, "Has its own title.", T0);
    let listed = list_todos(&db, true, T0).unwrap();
    for (id, _, title) in &texts {
        let row = listed.iter().find(|t| t.id == *id).unwrap();
        assert_eq!(&row.title, title);
    }
    assert_eq!(
        listed.iter().find(|t| t.id == titled.id).unwrap().title,
        "Title of Has its own title."
    );
    assert_eq!(
        resolve_todo_id(&db, "c", T0).unwrap().title,
        "GitHub asks the user to review the updated permissions of…"
    );
    let stored: Vec<String> = db
        .conn()
        .prepare("SELECT title FROM todos WHERE id IN ('a','b','c','d','e')")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(stored, vec![String::new(); 5]);
}

#[test]
fn state_ts_is_the_last_state_change_a_postpone_moves_it_a_rename_does_not() {
    let db = base_db();
    let todo = add(&db, "watched", T0);
    assert_eq!(todo.state_ts, T0);
    assert_eq!(
        set_todo_state(&db, &todo.id, "in_progress", None, T0 + 10.0)
            .unwrap()
            .state_ts,
        T0 + 10.0
    );
    assert_eq!(
        set_todo_title(&db, &todo.id, "Renamed", T0 + 20.0)
            .unwrap()
            .state_ts,
        T0 + 10.0
    );
    assert_eq!(
        postpone_todo(&db, &todo.id, "1h", T0 + 30.0)
            .unwrap()
            .state_ts,
        T0 + 30.0
    );
    let listed = list_todos(&db, true, T0).unwrap();
    assert_eq!(
        listed.iter().find(|t| t.id == todo.id).unwrap().state_ts,
        T0 + 30.0
    );
}

#[test]
fn undo_puts_back_the_state_note_and_window_before_the_last_state_change_journalled() {
    let db = base_db();
    let todo = add(&db, "misclicked", T0);
    set_todo_state(&db, &todo.id, "ask", Some("what is missing"), T0 + 10.0).unwrap();
    set_todo_title(&db, &todo.id, "Renamed meanwhile", T0 + 15.0).unwrap();
    set_todo_state(&db, &todo.id, "done", None, T0 + 20.0).unwrap();
    let undone = undo_todo(&db, &todo.id, T0 + 30.0).unwrap();
    assert_eq!(
        (
            undone.state.as_str(),
            undone.note.as_str(),
            undone.title.as_str()
        ),
        ("ask", "what is missing", "Renamed meanwhile")
    );
    assert_eq!(undone.state_ts, T0 + 30.0);
    assert_eq!(
        last_event(&db, &todo),
        Some(("ask".to_owned(), None, "what is missing".to_owned()))
    );
    assert_eq!(events(&db, &todo).len(), 5);
}

#[test]
fn undo_reaches_back_to_new_which_set_state_cannot_set_and_puts_back_a_postpone_window() {
    let db = base_db();
    let todo = add(&db, "snoozed", T0);
    postpone_todo(&db, &todo.id, "1d", T0 + 10.0).unwrap();
    postpone_todo(&db, &todo.id, "forever", T0 + 20.0).unwrap();
    let back = undo_todo(&db, &todo.id, T0 + 30.0).unwrap();
    assert_eq!(back.state, "postponed");
    assert_eq!(back.postponed_until, Some(T0 + 10.0 + 86_400.0));
    let fresh = add(&db, "fresh", T0);
    set_todo_state(&db, &fresh.id, "cancelled", None, T0 + 40.0).unwrap();
    assert_eq!(undo_todo(&db, &fresh.id, T0 + 50.0).unwrap().state, "new");
}

#[test]
fn a_second_undo_redoes_and_a_todo_that_never_changed_state_has_nothing_to_undo() {
    let db = base_db();
    let todo = add(&db, "toggled", T0);
    set_todo_state(&db, &todo.id, "done", None, T0 + 10.0).unwrap();
    assert_eq!(undo_todo(&db, &todo.id, T0 + 20.0).unwrap().state, "new");
    assert_eq!(undo_todo(&db, &todo.id, T0 + 30.0).unwrap().state, "done");
    let still = add(&db, "still", T0);
    set_todo_title(&db, &still.id, "Only renamed", T0 + 40.0).unwrap();
    let message = refusal(undo_todo(&db, &still.id, T0 + 50.0));
    assert!(message.contains("no change to undo"), "{message}");
    assert_eq!(events(&db, &still).len(), 2);
}

#[test]
fn undo_takes_back_a_level_change_and_a_state_change_after_it_keeps_the_new_level() {
    let db = base_db();
    let todo = add(&db, "ranked", T0);
    let high = set_todo_level(&db, &todo.id, Level::High, T0 + 10.0).unwrap();
    assert_eq!((high.level.as_str(), high.state.as_str()), ("HIGH", "new"));
    let back = undo_todo(&db, &todo.id, T0 + 20.0).unwrap();
    assert_eq!((back.level.as_str(), back.state.as_str()), ("NONE", "new"));
    // The undo is a change itself: a second one redoes.
    assert_eq!(undo_todo(&db, &todo.id, T0 + 30.0).unwrap().level, "HIGH");
    // A state change after the level's: undo takes back the state, the level stays where the user set it.
    set_todo_state(&db, &todo.id, "done", None, T0 + 40.0).unwrap();
    let reopened = undo_todo(&db, &todo.id, T0 + 50.0).unwrap();
    assert_eq!(
        (reopened.level.as_str(), reopened.state.as_str()),
        ("HIGH", "new")
    );
}

#[test]
fn undo_reverts_a_move_the_link_sync_made() {
    let db = base_db();
    let todo = add(&db, "synced", T0);
    move_todo(
        &db,
        &todo.id,
        "in_progress",
        "",
        vigie_store::store::EventSource::Sync,
        T0 + 10.0,
    )
    .unwrap();
    assert_eq!(undo_todo(&db, &todo.id, T0 + 20.0).unwrap().state, "new");
}

#[test]
fn a_todo_arrives_unseen_marking_it_seen_stamps_seen_ts_and_leaves_its_clocks_and_journal_alone() {
    let db = base_db();
    let todo = add(&db, "fresh", T0);
    let other = add(&db, "other", T0);
    assert_eq!(todo.seen_ts, None);
    let before = events(&db, &todo);
    assert_eq!(
        mark_todos_seen(&db, std::slice::from_ref(&todo.id), T0 + 60.0).unwrap(),
        1
    );
    let rows = list_todos(&db, true, T0).unwrap();
    let seen = rows.iter().find(|t| t.id == todo.id).unwrap();
    assert_eq!(seen.seen_ts, Some(T0 + 60.0));
    assert_eq!(seen.state_ts, T0);
    assert_eq!(
        rows.iter().find(|t| t.id == other.id).unwrap().seen_ts,
        None
    );
    assert_eq!(events(&db, &todo), before);
    let updated: f64 = db
        .conn()
        .query_row("SELECT updated_ts FROM todos WHERE id=?", [&todo.id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(updated, T0);
    assert_eq!(mark_todos_seen(&db, &[], T0 + 90.0).unwrap(), 0);
}

#[test]
fn lists_by_level_first_then_the_oldest_inside_a_level() {
    let db = base_db();
    let at = |level: Level, text: &str, age: f64| {
        add_todo(
            &db,
            &NewTodo {
                level: Some(level),
                ..panel(text, text)
            },
            T0 - age,
        )
        .unwrap()
    };
    let low = at(Level::Low, "low", 0.0);
    let critical = at(Level::Critical, "critical", 3600.0);
    let none = at(Level::None, "none", 0.0);
    let high_old = at(Level::High, "high old", 7200.0);
    let high_new = at(Level::High, "high new", 60.0);
    let medium = at(Level::Medium, "medium", 600.0);
    let order: Vec<String> = list_todos(&db, true, T0)
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(
        order,
        vec![
            critical.id,
            high_old.id,
            high_new.id,
            medium.id,
            low.id,
            none.id
        ]
    );
}

#[test]
fn numbers_todos_from_the_workspace_sequence_and_refuses_the_same_text_twice() {
    let db = base_db();
    let todos: Vec<Todo> = ["alpha", "beta", "gamma"]
        .iter()
        .map(|text| add(&db, text, T0))
        .collect();
    let ids: Vec<&str> = todos.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["B", "C", "D"]);
    assert_eq!(
        todos[0],
        Todo {
            created_ts: T0,
            id: "B".to_owned(),
            level: "NONE".to_owned(),
            note: String::new(),
            postponed_until: None,
            recorded_by: None,
            source: "panel".to_owned(),
            sources: Vec::new(),
            state: "new".to_owned(),
            subjects: Vec::new(),
            tickets: Vec::new(),
            state_ts: T0,
            seen_ts: None,
            channel: "panel".to_owned(),
            cited_ts: None,
            text: "alpha".to_owned(),
            title: "Title of alpha".to_owned(),
            band: "needs".to_owned(),
            unseen: true,
            commitment: None,
            due_ts: None,
        }
    );
    let message = refusal(add_todo(&db, &panel("alpha", "Title of alpha"), T0));
    assert_eq!(message, "todo B already exists");
    // A refused write spends no id.
    assert_eq!(add(&db, "delta", T0).id, "E");
}

#[test]
fn postpones_each_window_to_its_own_epoch_forever_to_null_and_surfaces_only_when_due() {
    let db = base_db();
    let seconds: [(&str, Option<f64>); 5] = [
        ("1h", Some(3600.0)),
        ("1d", Some(86_400.0)),
        ("1w", Some(604_800.0)),
        ("1m", Some(30.0 * 86_400.0)),
        ("forever", None),
    ];
    assert_eq!(
        seconds.map(|(w, _)| w),
        POSTPONE_WINDOWS,
        "the windows are the five the CLI names"
    );
    let listed = |id: &str, now: f64| -> bool {
        list_todos(&db, false, now)
            .unwrap()
            .iter()
            .any(|t| t.id == id)
    };
    for (window, span) in seconds {
        let todo = add(&db, &format!("finding {window}"), T0);
        let postponed = postpone_todo(&db, &todo.id, window, T0).unwrap();
        assert_eq!(postponed.state, "postponed");
        assert_eq!(postponed.postponed_until, span.map(|s| T0 + s));
        assert_eq!(last_event(&db, &todo).unwrap().1, span.map(|s| T0 + s));
        assert!(!listed(&todo.id, T0));
        match span {
            None => assert!(!listed(&todo.id, T0 + 10.0 * 365.0 * 86_400.0)),
            Some(s) => {
                assert!(!listed(&todo.id, T0 + s - 1.0));
                assert!(listed(&todo.id, T0 + s));
            }
        }
        assert!(
            list_todos(&db, true, T0)
                .unwrap()
                .iter()
                .any(|t| t.id == todo.id)
        );
    }
}

#[test]
fn keeps_the_note_unless_given_one_clears_the_window_on_a_state_move_and_needs_a_reason_for_ask_and_error()
 {
    let db = base_db();
    let todo = add(&db, "needs a reason", T0);
    let states: Vec<String> = events(&db, &todo).into_iter().map(|e| e.0).collect();
    assert_eq!(states, ["new"]);
    assert!(refusal(set_todo_state(&db, &todo.id, "error", None, T0)).contains("--note"));
    assert!(refusal(set_todo_state(&db, &todo.id, "ask", None, T0)).contains("--note"));
    let errored = set_todo_state(&db, &todo.id, "error", Some("mail 530"), T0 + 1.0).unwrap();
    assert_eq!(
        (errored.state.as_str(), errored.note.as_str()),
        ("error", "mail 530")
    );
    let asked = set_todo_state(&db, &todo.id, "ask", Some("which project?"), T0 + 2.0).unwrap();
    assert_eq!(asked.note, "which project?");
    let moved = set_todo_state(&db, &todo.id, "in_progress", None, T0 + 3.0).unwrap();
    assert_eq!(
        (
            moved.state.as_str(),
            moved.note.as_str(),
            moved.postponed_until
        ),
        ("in_progress", "which project?", None)
    );
    let postponed = postpone_todo(&db, &todo.id, "forever", T0 + 4.0).unwrap();
    assert_eq!(postponed.postponed_until, None);
    let reopened = set_todo_state(&db, &todo.id, "in_progress", Some("Claire"), T0 + 5.0).unwrap();
    assert_eq!(
        (reopened.state.as_str(), reopened.postponed_until),
        ("in_progress", None)
    );
}

#[test]
fn records_every_set_state_move_from_every_state_to_every_state() {
    let db = base_db();
    for source in TODO_STATES {
        let todo = add(&db, &format!("from {source}"), T0);
        if source == "postponed" {
            postpone_todo(&db, &todo.id, "1d", T0).unwrap();
        } else if source != "new" {
            set_todo_state(&db, &todo.id, source, Some("why"), T0).unwrap();
        }
        for target in SET_STATES {
            let moved = set_todo_state(&db, &todo.id, target, Some("why"), T0 + 1.0).unwrap();
            assert_eq!(moved.state, target);
            assert_eq!(last_event(&db, &todo).unwrap().0, target);
        }
        // add, the move into the source (unless new), then one event per target, all kept.
        let expected = 1 + usize::from(source != "new") + SET_STATES.len();
        assert_eq!(events(&db, &todo).len(), expected, "from {source}");
    }
}

#[test]
fn lists_live_rows_oldest_first_whatever_their_state_ties_by_id_then_closes_them_behind_all() {
    let db = base_db();
    let first = add(&db, "first new", T0);
    let error = add(&db, "error", T0 + 2.0);
    set_todo_state(&db, &error.id, "error", Some("why"), T0 + 2.0).unwrap();
    let ask = add(&db, "ask", T0 + 3.0);
    set_todo_state(&db, &ask.id, "ask", Some("why"), T0 + 3.0).unwrap();
    let in_progress = add(&db, "in_progress", T0 + 4.0);
    set_todo_state(&db, &in_progress.id, "in_progress", None, T0 + 4.0).unwrap();
    add(&db, "second new", T0 + 5.0);
    assert_eq!(
        texts(&list_todos(&db, false, T0 + 6.0).unwrap()),
        ["first new", "error", "ask", "in_progress", "second new"]
    );
    set_todo_state(&db, &first.id, "done", None, T0 + 7.0).unwrap();
    assert_eq!(
        texts(&list_todos(&db, false, T0 + 8.0).unwrap()),
        ["error", "ask", "in_progress", "second new"]
    );
    assert_eq!(
        texts(&list_todos(&db, true, T0 + 8.0).unwrap()),
        ["first new", "error", "ask", "in_progress", "second new"]
    );
    let mut tied = [
        add(&db, "tie one", T0 + 9.0).id,
        add(&db, "tie two", T0 + 9.0).id,
    ];
    tied.sort();
    let live = list_todos(&db, false, T0 + 10.0).unwrap();
    // The newest two (the list's tail, oldest first): equal `created_ts`, by id.
    let tail: Vec<&str> = live.iter().skip(4).map(|t| t.id.as_str()).collect();
    assert_eq!(tail, [tied[0].as_str(), tied[1].as_str()]);
    assert_eq!(live.len(), 6);
}

#[test]
fn add_refuses_a_finding_with_no_provenance_and_a_channel_with_no_cited_message() {
    let db = base_db();
    assert!(refusal(add_todo(&db, &cited("x", "X", vec![]), T0)).contains("cites the message"));
    assert!(
        refusal(add_todo(
            &db,
            &NewTodo {
                source: Some("gmail-work".to_owned()),
                ..panel("y", "Y")
            },
            T0
        ))
        .contains("needs --from")
    );
    for bad in ["whatever", "janitor"] {
        let message = refusal(add_todo(
            &db,
            &NewTodo {
                source: Some(bad.to_owned()),
                ..panel("z", "Z")
            },
            T0,
        ));
        assert!(message.contains("only panel records"), "{message}");
    }
    // The janitor is not a writer: its sweep's findings go in its mail, never the todo list.
    assert_eq!(list_todos(&db, true, T0).unwrap(), Vec::new());
}

#[test]
fn stores_every_cited_message_the_first_ones_channel_becoming_the_source() {
    let db = base_db();
    let gmail = TodoSource {
        channel: "gmail-work".to_owned(),
        msg_id: "18c1f".to_owned(),
        permalink: Some("https://mail.example/18c1f".to_owned()),
        sender: Some("Séverine Dupont".to_owned()),
        msg_ts: Some(1_795_300_000.0),
        chat: None,
    };
    let slack = one("slack", "1795353808.320649");
    let todo = add_todo(
        &db,
        &cited(
            "one finding resting on two messages",
            "Two messages",
            vec![gmail.clone(), slack.clone()],
        ),
        T0,
    )
    .unwrap();
    assert_eq!(todo.source, "gmail-work");
    assert_eq!(todo.sources, vec![gmail, slack]);
    assert_eq!(list_todos(&db, false, T0).unwrap()[0].sources, todo.sources);
}

#[test]
fn refuses_a_channel_outside_the_five_a_citation_with_no_id_and_one_message_cited_twice() {
    let db = base_db();
    assert!(
        refusal(add_todo(
            &db,
            &cited("a", "A", vec![one("github", "m")]),
            T0
        ))
        .contains("not one of")
    );
    assert!(
        refusal(add_todo(
            &db,
            &cited("b", "B", vec![one("slack", "  ")]),
            T0
        ))
        .contains("needs the message id")
    );
    assert!(
        refusal(add_todo(
            &db,
            &cited("c", "C", vec![one("slack", "m"), one("slack", "m")]),
            T0
        ))
        .contains("twice")
    );
    assert!(
        refusal(add_todo(
            &db,
            &NewTodo {
                source: Some("whatsapp".to_owned()),
                ..cited("d", "D", vec![one("slack", "m")])
            },
            T0
        ))
        .contains("contradicts the first --from")
    );
}

#[test]
fn deleting_a_todo_takes_its_cited_messages_with_it() {
    let db = base_db();
    let todo = add_todo(
        &db,
        &cited(
            "a finding that will be deleted",
            "Cascade",
            vec![one("slack", "m1")],
        ),
        T0,
    )
    .unwrap();
    db.conn()
        .execute(
            "DELETE FROM todo_events WHERE todo_id=?",
            [todo.id.as_str()],
        )
        .unwrap();
    db.conn()
        .execute("DELETE FROM todos WHERE id=?", [todo.id.as_str()])
        .unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM todo_sources"), 0);
}

#[test]
fn resolves_a_new_id_an_old_id_with_a_note_and_refuses_a_case_near_miss_naming_it() {
    let db = base_db();
    let first = add(&db, "first", T0);
    db.conn()
        .execute(
            "UPDATE todos SET old_id='3a0f' WHERE id=?",
            [first.id.as_str()],
        )
        .unwrap();
    assert_eq!(resolve_todo_id(&db, &first.id, T0).unwrap().text, "first");
    assert_eq!(resolve_todo_id(&db, "3a0f", T0).unwrap().id, first.id);
    assert_eq!(
        set_todo_state(&db, "3a0f", "in_progress", None, T0)
            .unwrap()
            .id,
        first.id
    );
    let lower = refusal(resolve_todo_id(&db, &first.id.to_lowercase(), T0));
    assert!(
        lower.contains(&format!("did you mean {}?", first.id)),
        "{lower}"
    );
    let upper = refusal(resolve_todo_id(&db, "3A0F", T0));
    assert!(upper.contains("did you mean 3a0f?"), "{upper}");
    assert_eq!(refusal(resolve_todo_id(&db, "zz", T0)), "no todo 'zz'");
}

/// `state_ts` is the journal's rule, kept where every state write passes: a line whose state differs from the row's
/// own. A rename or a level moves `updated_ts` and journals a line in the same state; it does not move this.
#[test]
fn state_ts_moves_only_when_the_state_does() {
    let db = base_db();
    let t = add(&db, "Renew the domain", T0);
    assert_eq!(t.state_ts, T0, "a new todo's state_ts is its creation");
    assert_eq!(
        set_todo_title(&db, &t.id, "Renew it", T0 + 1.0)
            .unwrap()
            .state_ts,
        T0,
        "a rename is not a state change"
    );
    assert_eq!(
        vigie_store::store::set_todo_level(&db, &t.id, Level::High, T0 + 2.0)
            .unwrap()
            .state_ts,
        T0,
        "a level is not a state change"
    );
    assert_eq!(
        move_todo(
            &db,
            &t.id,
            "done",
            "",
            vigie_store::store::EventSource::Main,
            T0 + 3.0
        )
        .unwrap()
        .state_ts,
        T0 + 3.0
    );
    assert_eq!(undo_todo(&db, &t.id, T0 + 4.0).unwrap().state_ts, T0 + 4.0);
}

/// Noise is closed: off the live list like done, and back on it once undone. Its count per source (`scout
/// prefilter-report`) is `vigie-scout`'s `scout_prefilter.rs`.
#[test]
fn noise_closes_a_todo_and_counts_against_its_source_until_undone() {
    let db = base_db();
    let slack = add_todo(
        &db,
        &cited("a lunch emoji", "Lunch", vec![one("slack", "C1:1.0")]),
        T0,
    )
    .unwrap();
    let other = add_todo(
        &db,
        &cited("a reaction", "Reaction", vec![one("slack", "C1:2.0")]),
        T0,
    )
    .unwrap();
    let kept = add(&db, "real work", T0);
    set_todo_state(&db, &slack.id, "noise", None, T0 + 10.0).unwrap();
    set_todo_state(&db, &other.id, "noise", None, T0 + 20.0).unwrap();
    let live = list_todos(&db, false, T0 + 30.0).unwrap();
    assert_eq!(texts(&live), vec!["real work"]);
    let all = list_todos(&db, true, T0 + 30.0).unwrap();
    let noise: Vec<&str> = all
        .iter()
        .filter(|t| t.state == "noise")
        .map(|t| t.title.as_str())
        .collect();
    assert_eq!(noise, vec!["Lunch", "Reaction"]);
    // A rename after the mark leaves it noise.
    set_todo_title(&db, &slack.id, "Lunch emoji", T0 + 50.0).unwrap();
    assert_eq!(
        resolve_todo_id(&db, &slack.id, T0 + 50.0).unwrap().state,
        "noise"
    );
    assert_eq!(undo_todo(&db, &other.id, T0 + 40.0).unwrap().state, "new");
    assert_eq!(
        texts(&list_todos(&db, false, T0 + 60.0).unwrap()),
        vec!["a reaction", "real work"]
    );
    assert_eq!(kept.state, "new");
}
