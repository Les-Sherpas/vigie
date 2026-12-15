//! `next_id` over Vigie's one sequence , the TS writer child
//! process becoming a writer thread with its own `Db::open`; and `find_id`, `near_ids`, `require_id`. The pure half
//! (`encode`, `decode`, `next_seq`, `pad_id`) is `vigie_core::ids`'s test.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::sync::{Arc, Barrier};
use std::thread;

use vigie_core::ids::decode;
use vigie_core::{Env, Error};
use vigie_db::ids::{FoundId, IdTable, find_id, near_ids, next_id, require_id};
use vigie_db::{Db, testdb};

const T0: f64 = 1_800_000_000.0;

fn tx_next_id(db: &Db) -> String {
    db.tx(|_| next_id(db)).unwrap()
}

#[test]
fn allocates_b_c_d_inside_a_transaction_only() {
    let db = testdb();
    let err = next_id(&db).unwrap_err();
    assert!(err.message().contains("db.tx"), "{err}");
    let ids: Vec<String> = (0..3).map(|_| tx_next_id(&db)).collect();
    assert_eq!(ids, ["B", "C", "D"]);
    let last: i64 = db
        .conn()
        .query_row("SELECT last FROM id_seq WHERE one = 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(last, 3);
}

#[test]
fn continues_a_sequence_an_import_set() {
    let db = testdb();
    db.conn()
        .execute("INSERT INTO id_seq (one, last) VALUES (1, 162)", [])
        .unwrap();
    assert_eq!(tx_next_id(&db), "Cj");
}

#[test]
fn skips_the_dash_and_underscore_leaders() {
    let db = testdb();
    db.conn()
        .execute(
            "INSERT OR REPLACE INTO id_seq (one, last) VALUES (1, 61)",
            [],
        )
        .unwrap();
    assert_eq!(tx_next_id(&db), "BA");
}

#[test]
fn the_sequence_holds_one_row() {
    let db = testdb();
    let err = db
        .conn()
        .execute("INSERT INTO id_seq (one, last) VALUES (2, 0)", [])
        .unwrap_err();
    assert!(err.to_string().contains("CHECK constraint failed"), "{err}");
}

#[test]
fn two_writers_on_one_file_never_share_an_id_and_each_sees_its_own_ids_rise() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vigie.db");
    let env = Env::empty()
        .with("HOME", dir.path().to_str().unwrap())
        .with("VIGIE_UNDER_TEST", "1");
    drop(Db::open(&path, &env).unwrap());
    // Both writers start allocating at once, each on a connection it opened itself.
    let start = Arc::new(Barrier::new(2));
    let writers: Vec<_> = (0..2)
        .map(|_| {
            let (path, env, start) = (path.clone(), env.clone(), Arc::clone(&start));
            thread::spawn(move || -> Result<Vec<String>, Error> {
                let db = Db::open(&path, &env)?;
                start.wait();
                // Few enough that the writer SQLite's busy handler keeps waiting is never held past the 10 s busy
                // timeout on a slow (coverage) run: the other one takes the lock back after each commit.
                (0..50).map(|_| db.tx(|_| next_id(&db))).collect()
            })
        })
        .collect();
    let outs: Vec<Vec<String>> = writers
        .into_iter()
        .map(|w| w.join().unwrap().unwrap())
        .collect();
    let all: std::collections::BTreeSet<&String> = outs.iter().flatten().collect();
    assert_eq!(all.len(), 100);
    for out in &outs {
        let ns: Vec<u64> = out.iter().map(|id| decode(id).unwrap()).collect();
        assert!(ns.windows(2).all(|w| w[0] < w[1]), "{out:?}");
    }
}

/// A todo row with id `id` and old id `old`.
fn add_todo(db: &Db, id: &str, old: Option<&str>) {
    db.conn()
        .execute(
            "INSERT INTO todos (id, text, source, state, created_ts, updated_ts, old_id)
             VALUES (?1, 't', 'scout', 'new', ?2, ?2, ?3)",
            rusqlite::params![id, T0, old],
        )
        .unwrap();
}

#[test]
fn find_id_by_id_else_by_old_id() {
    let db = testdb();
    add_todo(&db, "B", Some("ab12"));
    let found = |given: &str| find_id(&db, IdTable::Todos, given).unwrap();
    assert_eq!(
        found("B"),
        Some(FoundId {
            id: "B".into(),
            old: false
        })
    );
    assert_eq!(
        found("ab12"),
        Some(FoundId {
            id: "B".into(),
            old: true
        })
    );
    assert_eq!(found("b"), None);
}

#[test]
fn near_ids_names_the_case_near_misses_never_the_id_itself() {
    let db = testdb();
    add_todo(&db, "Bc", Some("AB12"));
    assert_eq!(near_ids(&db, IdTable::Todos, "bc").unwrap(), ["Bc"]);
    assert_eq!(near_ids(&db, IdTable::Todos, "ab12").unwrap(), ["AB12"]);
    let none: [&str; 0] = [];
    assert_eq!(near_ids(&db, IdTable::Todos, "Bc").unwrap(), none);
}

#[test]
fn require_id_resolves_an_old_id_and_refuses_naming_a_case_near_miss() {
    let db = testdb();
    add_todo(&db, "Bc", Some("ab12"));
    assert_eq!(
        require_id(&db, IdTable::Todos, "ab12", "todo").unwrap(),
        "Bc"
    );
    let err = require_id(&db, IdTable::Todos, "bc", "todo").unwrap_err();
    assert!(matches!(err, Error::Refused { .. }), "{err:?}");
    assert_eq!(
        err.message(),
        "no todo 'bc': ids are case-sensitive, did you mean Bc?"
    );
    let err = require_id(&db, IdTable::Todos, "zz", "todo").unwrap_err();
    assert_eq!(err.message(), "no todo 'zz'");
}
