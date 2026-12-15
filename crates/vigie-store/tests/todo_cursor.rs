//! Keyset pages of the todo list (`vigie_store::cursor`): reading by cursor walks every row once in the page's order,
//! whatever is added or removed between two pages, and a cursor only reads on under the sort and filters it was read
//! with.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::HashSet;

use vigie_core::levels::parse_level;
use vigie_db::Db;
use vigie_store::cursor::{decode, encode, page_after};
use vigie_store::query::{DEFAULT_SORT, Filters, Sort, page, parse_sort};
use vigie_store::store::{set_todo_level, set_todo_state};
use vigie_testkit::db::{T0, base_db};
use vigie_testkit::seeds::add;

/// Every row, page by page, reading on with each page's cursor; `between` runs after each page.
fn walk(
    db: &Db,
    filters: &Filters,
    sort: &[Sort],
    size: usize,
    mut between: impl FnMut(&Db, usize),
) -> Vec<String> {
    let mut seen = Vec::new();
    let mut keys = None;
    for n in 0.. {
        let (rows, more) = page_after(db, filters, sort, keys.as_deref(), size, T0).unwrap();
        assert!(rows.len() <= size);
        seen.extend(rows.iter().map(|t| t.id.clone()));
        if !more {
            break;
        }
        let cursor = encode(db, sort, filters, &rows.last().unwrap().id, T0).unwrap();
        keys = Some(decode(&cursor, sort, filters).unwrap());
        between(db, n);
    }
    seen
}

fn seeded(n: usize) -> Db {
    let db = base_db();
    let levels = ["CRITICAL", "HIGH", "MEDIUM", "LOW", "NONE"];
    for i in 0..n {
        let todo = add(
            &db,
            &format!("todo {i:02}"),
            T0 - 60.0 * f64::from(u32::try_from(i).unwrap()),
        );
        let level = parse_level(levels[i % levels.len()]).unwrap();
        set_todo_level(&db, &todo.id, level, T0).unwrap();
    }
    db
}

#[test]
fn reading_by_cursor_gives_the_same_rows_in_the_same_order_as_one_page() {
    let db = seeded(23);
    for sort in [
        "",
        "title",
        "-title",
        "state,-age",
        "source,level",
        "-level,age",
    ] {
        let sort = parse_sort(sort, &DEFAULT_SORT).unwrap();
        let whole: Vec<String> = page(&db, &Filters::default(), &sort, None, 0, T0)
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        for size in [1, 4, 7, 23, 50] {
            assert_eq!(
                walk(&db, &Filters::default(), &sort, size, |_, _| {}),
                whole
            );
        }
    }
}

#[test]
fn a_row_added_between_two_pages_never_repeats_or_hides_a_row_already_listed_or_to_come() {
    let db = seeded(12);
    let sort = parse_sort("title", &DEFAULT_SORT).unwrap();
    let before: HashSet<String> = page(&db, &Filters::default(), &sort, None, 0, T0)
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    // An offset page would shift by one here and show a row twice; the cursor does not.
    let seen = walk(&db, &Filters::default(), &sort, 5, |db, n| {
        if n == 0 {
            add(db, "aaa sorts first", T0);
        }
    });
    let unique: HashSet<&String> = seen.iter().collect();
    assert_eq!(unique.len(), seen.len(), "no row twice: {seen:?}");
    assert!(before.iter().all(|id| seen.contains(id)), "no row skipped");
}

#[test]
fn a_row_leaving_the_filter_between_two_pages_skips_no_other_row() {
    let db = seeded(12);
    let sort = parse_sort("title", &DEFAULT_SORT).unwrap();
    let open = Filters {
        states: vec!["new".to_owned()],
        ..Filters::default()
    };
    let all: Vec<String> = page(&db, &open, &sort, None, 0, T0)
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(all.len(), 12);
    let gone = all[1].clone();
    let seen = walk(&db, &open, &sort, 4, |db, n| {
        if n == 0 {
            set_todo_state(db, &gone, "done", None, T0).unwrap();
        }
    });
    assert_eq!(seen, all, "the row that left was on page one already");
}

#[test]
fn a_cursor_reads_on_only_under_its_own_sort_and_filters() {
    let db = seeded(6);
    let sort = parse_sort("title", &DEFAULT_SORT).unwrap();
    let filters = Filters::default();
    let (rows, _) = page_after(&db, &filters, &sort, None, 2, T0).unwrap();
    let cursor = encode(&db, &sort, &filters, &rows[1].id, T0).unwrap();
    let other_sort = parse_sort("-title", &DEFAULT_SORT).unwrap();
    let refused = decode(&cursor, &other_sort, &filters).unwrap_err();
    assert!(refused.message().contains("another sort"), "{refused:?}");
    let narrower = Filters {
        q: "todo".to_owned(),
        ..Filters::default()
    };
    let refused = decode(&cursor, &sort, &narrower).unwrap_err();
    assert!(refused.message().contains("other filters"), "{refused:?}");
    for junk in ["", "zz", "7b7d", &cursor[..cursor.len() - 2]] {
        assert!(decode(junk, &sort, &filters).is_err(), "{junk:?}");
    }
}
