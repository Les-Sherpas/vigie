//! The Inbox's query, one `#[test]` per rule it must hold: the band (the web's `bandOf`, case for case), the
//! filters, the search, the order and its keyset cursor, the counts a page's headers and filter menus read, and the
//! page's cost over a big list. `todo_store.rs` covers the store's writes; this covers what `GET /v1/todos` reads.
//! Added: a link to a ticket of another workspace puts a todo in hand too (one inbox for every workspace).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use rusqlite::params;
use vigie_core::levels::parse_level;
use vigie_db::Db;
use vigie_store::query::{
    AgeBucket, Band, Counts, DEFAULT_SORT, Filters, Sort, SortKey, counts, filters, page,
    parse_sort, summary, total,
};
use vigie_store::store::{
    EventSource, FindingTodo, NewTodo, Todo, TodoSource, add_finding_todo, add_todo, move_todo,
    set_todo_title,
};
use vigie_testkit::db::{T0, base_db};
use vigie_testkit::seeds::{add, link};

const KEY: &str = "/test/workspace";

/// A finding a channel reported, citing `sender`'s message, with a title and a text of their own.
fn titled(db: &Db, title: &str, text: &str, sender: Option<&str>) -> Todo {
    add_todo(
        db,
        &NewTodo {
            title: title.to_owned(),
            text: text.to_owned(),
            sources: vec![TodoSource {
                channel: "gmail-perso".to_owned(),
                msg_id: "m1".to_owned(),
                permalink: None,
                sender: sender.map(str::to_owned),
                msg_ts: Some(T0),
                chat: None,
            }],
            ..NewTodo::default()
        },
        T0,
    )
    .unwrap()
}

/// The ids the index finds for an FTS expression (the tests below write their own `"word"*` queries).
fn search(db: &Db, q: &str) -> Vec<String> {
    let mut stmt = db
        .conn()
        .prepare("SELECT t.id FROM todos t JOIN todos_fts f ON f.rowid = t.rowid WHERE todos_fts MATCH ?")
        .unwrap();
    stmt.query_map([q], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn the_search_index_follows_titles_senders_and_citations() {
    let db = base_db();
    let t = titled(
        &db,
        "Alpha bravo",
        "charlie delta",
        Some("marie@exemple.fr"),
    );
    assert!(
        search(&db, "\"marie\"*").contains(&t.id),
        "a sender is searchable"
    );
    assert!(search(&db, "\"alpha\"*").contains(&t.id), "a title is");
    assert!(search(&db, "\"charlie\"*").contains(&t.id), "a body is");
    set_todo_title(&db, &t.id, "Echo foxtrot", T0 + 1.0).unwrap();
    assert!(
        search(&db, "\"alpha\"*").is_empty(),
        "a rename leaves the old title out"
    );
    assert!(
        search(&db, "\"charlie\"*").contains(&t.id),
        "the body stays"
    );
    assert!(search(&db, "\"echo\"*").contains(&t.id));
}

/// A todo moved into `state` at `at`, with `level`.
fn in_state(db: &Db, state: &str, level: &str, at: f64) -> Todo {
    let todo = add_todo(
        db,
        &NewTodo {
            title: format!("{state} {level}"),
            text: format!("{state} {level}"),
            source: Some("panel".to_owned()),
            level: Some(parse_level(level).unwrap()),
            ..NewTodo::default()
        },
        at,
    )
    .unwrap();
    if state == "new" {
        return todo;
    }
    move_todo(db, &todo.id, state, "", EventSource::Main, at).unwrap()
}

/// Link `todo` to the open ticket `slug` of `workspace`, as `ticket.opened` leaves it before the sync.
fn link_subject(db: &Db, todo: &Todo, workspace: &str, slug: &str) {
    link(db, &todo.id, workspace, slug, None, T0);
}

/// `todo`'s band at `now`.
fn band(db: &Db, todo: &Todo, now: f64) -> String {
    vigie_store::store::resolve_todo_id(db, &todo.id, now)
        .unwrap()
        .band
}

/// `counts` under a name of its own: a local `let counts` would shadow the function it calls.
fn counts_of(db: &Db, filters: &Filters, now: f64) -> Counts {
    counts(db, filters, now).unwrap()
}

/// The ids one page reads, in its order: `limit` rows after the first `offset`.
fn ids(
    db: &Db,
    filters: &Filters,
    sort: &[Sort],
    limit: usize,
    offset: usize,
    now: f64,
) -> Vec<String> {
    page(db, filters, sort, Some(limit), offset, now)
        .unwrap()
        .iter()
        .map(|t| t.id.clone())
        .collect()
}

/// `bandOf`'s cases, one row each: the band the whole Inbox is built on.
#[test]
fn the_band_is_the_web_s_band_of() {
    let db = base_db();
    // Nothing to act on: off the default list, stale and noise with the finished ones.
    for state in ["cancelled", "done", "noise", "postponed", "stale"] {
        let t = in_state(&db, state, "HIGH", T0);
        assert_eq!(band(&db, &t, T0 + 1.0), "closed", "{state} is closed");
    }
    let t = in_state(&db, "in_progress", "HIGH", T0);
    assert_eq!(band(&db, &t, T0), "hand", "in_progress is in hand");
    let linked = add(&db, "carried", T0);
    link_subject(&db, &linked, KEY, "s1");
    assert_eq!(band(&db, &linked, T0), "hand", "a linked ticket carries it");
    let elsewhere = add(&db, "carried elsewhere", T0);
    link_subject(&db, &elsewhere, "/perso/other", "s2");
    assert_eq!(
        band(&db, &elsewhere, T0),
        "hand",
        "a ticket of another workspace carries it too"
    );
    for level in ["LOW", "NONE"] {
        let t = in_state(&db, "new", level, T0);
        assert_eq!(
            band(&db, &t, T0 + 14.0 * 86_400.0),
            "needs",
            "on the fourteenth day it still needs you"
        );
        assert_eq!(
            band(&db, &t, T0 + 14.0 * 86_400.0 + 1.0),
            "later",
            "past it, it is later"
        );
    }
    let high = in_state(&db, "new", "HIGH", T0);
    assert_eq!(
        band(&db, &high, T0 + 400.0 * 86_400.0),
        "needs",
        "a high level never ages out"
    );
    let ask = in_state(&db, "ask", "NONE", T0);
    assert_eq!(
        band(&db, &ask, T0 + 400.0 * 86_400.0),
        "needs",
        "a question always needs you"
    );
}

#[test]
fn filters_combine_and_a_band_filter_is_one_of() {
    let db = base_db();
    let needs = in_state(&db, "new", "HIGH", T0);
    let hand = in_state(&db, "in_progress", "HIGH", T0);
    let stale = in_state(&db, "stale", "HIGH", T0);
    let closed = in_state(&db, "done", "HIGH", T0);
    let now = T0 + 1.0;
    let all = Filters::default();
    let two = Filters {
        bands: vec![Band::Needs, Band::Hand],
        ..Filters::default()
    };
    assert_eq!(
        ids(&db, &two, &DEFAULT_SORT, 50, 0, now),
        [needs.id.as_str(), hand.id.as_str()]
    );
    let closed_only = Filters {
        bands: vec![Band::Closed],
        ..Filters::default()
    };
    assert_eq!(
        ids(&db, &closed_only, &DEFAULT_SORT, 50, 0, now).len(),
        2,
        "done and stale"
    );
    // The default view (every band but closed) shows neither.
    let open = Filters {
        bands: vec![Band::Needs, Band::Hand, Band::Later],
        ..Filters::default()
    };
    let shown = ids(&db, &open, &DEFAULT_SORT, 50, 0, now);
    assert!(!shown.contains(&closed.id) && !shown.contains(&stale.id));
    let stale_only = Filters {
        states: vec!["stale".into()],
        ..Filters::default()
    };
    assert_eq!(
        ids(&db, &stale_only, &DEFAULT_SORT, 50, 0, now),
        [stale.id.as_str()]
    );
    // The last three checks read the whole list: nothing else is left out.
    assert_eq!(total(&db, &all, now).unwrap(), 4);
}

/// The Age filter's steps read the message's time, else the todo's, at the server's clock; they are disjoint, any of
/// them within the filter and all with the others, and the menu counts each step under every other filter.
#[test]
fn the_age_filter_steps_by_the_message_s_time_and_counts_each_step() {
    let db = base_db();
    let now = T0 + 100.0 * 86_400.0;
    // Unlevelled (NONE), but the week's, which is LOW.
    let today = add(&db, "today", now - 3_600.0);
    let week = in_state(&db, "new", "LOW", now - 3.0 * 86_400.0);
    let month = add(&db, "month", now - 20.0 * 86_400.0);
    let older = add(&db, "older", now - 60.0 * 86_400.0);
    let ages = |steps: Vec<AgeBucket>, levels: Vec<String>| Filters {
        ages: steps,
        levels,
        ..Filters::default()
    };
    let one = |steps: Vec<AgeBucket>| ids(&db, &ages(steps, vec![]), &DEFAULT_SORT, 50, 0, now);
    assert_eq!(one(vec![AgeBucket::Today]), [today.id.as_str()]);
    assert_eq!(one(vec![AgeBucket::Week]), [week.id.as_str()]);
    assert_eq!(one(vec![AgeBucket::Older]), [older.id.as_str()]);
    let mut two = one(vec![AgeBucket::Today, AgeBucket::Month]);
    two.sort();
    let mut want = vec![today.id.clone(), month.id.clone()];
    want.sort();
    assert_eq!(two, want, "two steps are one or the other");
    let high_recent = ages(vec![AgeBucket::Today, AgeBucket::Week], vec!["NONE".into()]);
    assert_eq!(
        ids(&db, &high_recent, &DEFAULT_SORT, 50, 0, now),
        [today.id.as_str()],
        "and the level filter too"
    );
    let tally = counts(&db, &high_recent, now).unwrap();
    // Each step counted under the level filter, its own filter left out; a step holding none still listed.
    assert_eq!(tally.age["today"], 1);
    assert_eq!(tally.age["week"], 0);
    assert_eq!(tally.age["month"], 1);
    assert_eq!(tally.age["older"], 1);
    assert!(filters(&[], &["yesterday".into()], &[], &[], &[], "").is_err());
}

/// An accepted proposal's citation (`gmail-work:<message id> (…)`) is its source, not a value of its own: the menu
/// counts one Gmail work for many messages, lists every source Settings → Scout lists even at 0, and filters by it.
#[test]
fn the_source_menu_lists_the_scouts_not_the_message_ids() {
    let db = base_db();
    let now = T0 + 1.0;
    // As an accepted proposal writes it: the proposer's citation as the source, no cited message.
    let accepted = |citation: &str, text: &str| {
        vigie_store::store::add_finding_todo(
            &db,
            &vigie_store::store::FindingTodo {
                id: &format!("P{text}").replace(' ', ""),
                title: &format!("Title of {text}"),
                text,
                source: citation,
                level: parse_level("NONE").unwrap(),
                recorded_by: Some("Lead"),
                msg_ts: None,
            },
            T0,
        )
        .unwrap()
    };
    for i in 0..5 {
        accepted(
            &format!("gmail-work:1a1cc47{i:09x} (https://mail.google.com/x)"),
            &format!("work {i}"),
        );
    }
    let perso = accepted(
        "gmail-perso:1a1cc99000000000 (https://mail.google.com/y)",
        "perso",
    );
    let tally = counts_of(&db, &Filters::default(), now);
    assert_eq!(tally.source["gmail-work"], 5);
    assert_eq!(tally.source["gmail-perso"], 1);
    // Slack is listed by default and holds none; no message id is a value.
    assert_eq!(tally.source["slack"], 0);
    assert!(tally.source.keys().all(|k| !k.contains(':')), "{tally:?}");
    let only = Filters {
        sources: vec!["gmail-perso".into()],
        ..Filters::default()
    };
    assert_eq!(
        ids(&db, &only, &DEFAULT_SORT, 50, 0, now),
        [perso.id.as_str()]
    );
}

#[test]
fn the_search_finds_a_title_a_body_a_sender_and_a_channel() {
    let db = base_db();
    let found = titled(
        &db,
        "Renew the domain",
        "the certificate expires",
        Some("marie@exemple.fr"),
    );
    let other = add(&db, "Buy stamps", T0);
    let now = T0 + 1.0;
    let mut q = Filters {
        q: "certificate".into(),
        ..Filters::default()
    };
    assert_eq!(ids(&db, &q, &DEFAULT_SORT, 50, 0, now), [found.id.as_str()]);
    q.q = "marie".into();
    assert_eq!(ids(&db, &q, &DEFAULT_SORT, 50, 0, now), [found.id.as_str()]);
    q.q = "renew".into();
    assert_eq!(ids(&db, &q, &DEFAULT_SORT, 50, 0, now), [found.id.as_str()]);
    q.q = "buy".into();
    assert_eq!(ids(&db, &q, &DEFAULT_SORT, 50, 0, now), [other.id.as_str()]);
    q.q = "  ...  ".into();
    assert_eq!(
        ids(&db, &q, &DEFAULT_SORT, 50, 0, now).len(),
        2,
        "no word filters nothing"
    );
}

#[test]
fn an_unknown_sort_is_refused_and_an_empty_one_is_the_default() {
    assert!(parse_sort("nope", &DEFAULT_SORT).is_err());
    assert_eq!(
        parse_sort("", &DEFAULT_SORT).unwrap(),
        DEFAULT_SORT.to_vec()
    );
    assert_eq!(
        parse_sort("-age,level", &DEFAULT_SORT).unwrap(),
        [
            Sort {
                key: SortKey::Age,
                desc: true
            },
            Sort {
                key: SortKey::Level,
                desc: false
            }
        ]
    );
}

#[test]
fn the_default_order_is_level_then_oldest_first_and_any_page_is_read_by_its_offset() {
    let db = base_db();
    let now = T0 + 100.0;
    let order = [0.0, 1.0, 2.0, 3.0, 4.0];
    let mut ordered: Vec<String> = Vec::new();
    for (level, at) in ["CRITICAL", "HIGH", "MEDIUM", "LOW", "NONE"]
        .iter()
        .zip(order)
    {
        ordered.push(in_state(&db, "new", level, T0 + at).id);
    }
    let all = Filters::default();
    let unpaged = ids(&db, &all, &DEFAULT_SORT, 200, 0, now);
    assert_eq!(unpaged, ordered);
    // Page 3 of 2 rows, read first and alone: the jump a numbered pager makes.
    assert_eq!(ids(&db, &all, &DEFAULT_SORT, 2, 4, now), unpaged[4..]);
    let walked = [0, 2, 4].map(|offset| ids(&db, &all, &DEFAULT_SORT, 2, offset, now));
    assert_eq!(walked.concat(), unpaged);
    assert!(
        ids(&db, &all, &DEFAULT_SORT, 2, 6, now).is_empty(),
        "past the last page reads nothing"
    );
}

/// A todo accepted from a proposal cites its message in its source (`gmail-work:<id> (<link>)`): it reads as that
/// channel, filters and counts under it, and its age is the message's, not the acceptance's.
#[test]
fn an_accepted_proposal_reads_as_its_cited_channel_and_ages_from_its_message() {
    let db = base_db();
    let accept = |id: &str, source: &str| {
        add_finding_todo(
            &db,
            &FindingTodo {
                id,
                title: id,
                text: id,
                source,
                level: parse_level("MEDIUM").unwrap(),
                recorded_by: None,
                msg_ts: None,
            },
            T0 + 7_000.0,
        )
        .unwrap()
    };
    // 1a19000000000000 is a Gmail id sent at 1 793 417 281.536 s, weeks before T0.
    let old = accept(
        "OLD",
        "gmail-work:1a19000000000000 (https://mail.google.com/mail/u/0/#all/1a19000000000000)",
    );
    let chat = accept("CHAT", "whatsapp:3A00000000000000000B (Claire Dubois)");
    let typed = add(&db, "typed today", T0 + 6_000.0);
    assert_eq!(old.channel, "gmail-work");
    assert!((old.cited_ts.unwrap() - 1_793_417_281.536).abs() < 0.001);
    assert_eq!((chat.channel.as_str(), chat.cited_ts), ("whatsapp", None));
    assert_eq!((typed.channel.as_str(), typed.cited_ts), ("panel", None));
    let now = T0 + 8_000.0;
    let counts = counts_of(&db, &Filters::default(), now);
    assert_eq!(counts.source["gmail-work"], 1);
    assert_eq!(counts.source["whatsapp"], 1);
    let gmail = Filters {
        sources: vec!["gmail-work".to_owned()],
        ..Filters::default()
    };
    assert_eq!(ids(&db, &gmail, &DEFAULT_SORT, 50, 0, now), ["OLD"]);
    // Oldest first: the month-old message before the one typed after T0, before the chat accepted last.
    let oldest = parse_sort("-age", &DEFAULT_SORT).unwrap();
    assert_eq!(
        ids(&db, &Filters::default(), &oldest, 50, 0, now),
        ["OLD", typed.id.as_str(), "CHAT"]
    );
}

#[test]
fn counts_are_faceted_by_every_other_filter() {
    let db = base_db();
    let now = T0 + 1.0;
    in_state(&db, "new", "HIGH", T0);
    in_state(&db, "in_progress", "HIGH", T0);
    in_state(&db, "done", "HIGH", T0);
    let counts: Counts = counts(&db, &Filters::default(), now).unwrap();
    assert_eq!(counts.band["needs"], 1);
    assert_eq!(counts.band["hand"], 1);
    assert_eq!(counts.band["closed"], 1);
    assert_eq!(counts.band["later"], 0, "a band with no row still counts");
    assert_eq!(counts.state["new"], 1);
    assert_eq!(counts.source["panel"], 3);
    // A band filter leaves the band counts alone (the menu shows what each band would add) and moves the others.
    let only_needs = Filters {
        bands: vec![Band::Needs],
        ..Filters::default()
    };
    let faceted = counts_of(&db, &only_needs, now);
    assert_eq!(faceted.band["hand"], 1);
    assert!(
        !faceted.state.contains_key("done"),
        "the state menu follows the band filter"
    );
    assert_eq!(faceted.source["panel"], 1);
}

#[test]
fn the_summary_counts_the_badge_without_a_page() {
    let db = base_db();
    add(&db, "never looked at", T0);
    let seen = add(&db, "looked at", T0);
    vigie_store::store::mark_todos_seen(&db, std::slice::from_ref(&seen.id), T0 + 1.0).unwrap();
    let summary = summary(&db, T0 + 2.0).unwrap();
    assert_eq!(summary.bands["needs"], 2);
    assert_eq!(summary.unseen_needs, 1, "one of them they have seen");
}

#[test]
fn a_deep_page_over_five_thousand_todos_reads_its_rows_and_counts() {
    let db = base_db();
    let now = T0 + 1.0;
    db.tx(|_| -> Result<(), vigie_core::Error> {
        let conn = db.conn();
        let mut stmt = conn.prepare(
            "INSERT INTO todos (id, title, text, source, state, level, note, created_ts, updated_ts, state_ts)
             VALUES (?,?,?, 'panel', 'new', ?, '', ?, ?, ?)",
        )?;
        for i in 0..5_000 {
            let level = ["CRITICAL", "HIGH", "MEDIUM", "LOW", "NONE"][i % 5];
            let at = T0 - 30.0 * 86_400.0 + f64::from(u32::try_from(i % 400).unwrap_or(0));
            stmt.execute(params![format!("t{i}"), format!("t{i}"), format!("text {i}"), level, at, at, at])?;
        }
        Ok(())
    })
    .unwrap();
    // A deep page, read by its offset: the pager's Last.
    let last = page(
        &db,
        &Filters::default(),
        &DEFAULT_SORT,
        Some(50),
        4_950,
        now,
    )
    .unwrap();
    let counts = counts(&db, &Filters::default(), now).unwrap();
    assert_eq!(last.len(), 50);
    assert_eq!(counts.band["needs"], 3_000, "the pressing levels");
    assert_eq!(counts.band["later"], 2_000, "the stale low ones");
}

/// `todos_fts` holds one row per todo whatever the store writes: an insert adds one, a rename, a state move or a
/// citation keeps the count, a reset takes them all.
#[test]
fn the_search_index_holds_one_row_per_todo_through_every_write() {
    let disk = vigie_testkit::db::disk_db();
    let db = &disk.db;
    let rows = |db: &Db| {
        (
            vigie_testkit::db::count(db, "SELECT count(*) FROM todos"),
            vigie_testkit::db::count(db, "SELECT count(*) FROM todos_fts"),
        )
    };
    let first = titled(
        db,
        "Renew the domain",
        "the certificate expires",
        Some("marie@exemple.fr"),
    );
    let second = add(db, "Buy stamps", T0);
    assert_eq!(rows(db), (2, 2));
    set_todo_title(db, &first.id, "Renew it", T0 + 1.0).unwrap();
    move_todo(db, &second.id, "done", "", EventSource::Main, T0 + 2.0).unwrap();
    vigie_store::store::attach_citation(
        db,
        &second.id,
        &vigie_testkit::seeds::message("slack", "C1:1795353808.320649"),
        None,
        T0 + 3.0,
    )
    .unwrap();
    add_finding_todo(
        db,
        &FindingTodo {
            id: "P1",
            title: "Accepted",
            text: "an accepted proposal",
            source: "gmail-work:1a19000000000000 (https://mail.google.com/x)",
            level: parse_level("LOW").unwrap(),
            recorded_by: None,
            msg_ts: None,
        },
        T0 + 4.0,
    )
    .unwrap();
    assert_eq!(rows(db), (3, 3));
    assert_eq!(
        page(
            db,
            &Filters {
                q: "stamps".into(),
                ..Filters::default()
            },
            &DEFAULT_SORT,
            None,
            0,
            T0 + 5.0
        )
        .unwrap()
        .len(),
        1,
        "the index still finds the moved todo"
    );
    vigie_store::reset::reset_todos(
        db,
        &vigie_store::reset::ResetPlan {
            since: T0,
            channels: vec!["slack".to_owned()],
        },
        T0 + 6.0,
        true,
    )
    .unwrap();
    assert_eq!(rows(db), (0, 0));
}
