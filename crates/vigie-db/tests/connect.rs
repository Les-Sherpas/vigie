//! `connect`, concurrent first opens, `tx`,
//! the test guard and `testdb`. The install check and the read-only open have no counterpart (every Vigie opener
//! migrates its own db). Added: the file modes of §1.4.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use rusqlite::Connection;
use tempfile::TempDir;
use vigie_core::{Env, Error};
use vigie_db::{Db, SCHEMA_VERSION, migrate, testdb};

const T0: f64 = 1_800_000_000.0;

/// A test process's env: `HOME` in the temp dir, so the live db is never the machine's.
fn env_in(dir: &Path) -> Env {
    Env::empty()
        .with("HOME", dir.to_str().unwrap())
        .with("VIGIE_UNDER_TEST", "1")
}

struct World {
    _dir: TempDir,
    path: PathBuf,
    env: Env,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vigie.db");
    let env = env_in(dir.path());
    World {
        _dir: dir,
        path,
        env,
    }
}

fn count(db: &Db, sql: &str) -> i64 {
    db.conn().query_row(sql, [], |r| r.get(0)).unwrap()
}

fn add_setting(db: &Db, id: &str) {
    db.conn()
        .execute(
            "INSERT INTO settings (id, value, updated_ts) VALUES (?1, 'x', ?2)",
            rusqlite::params![id, T0],
        )
        .unwrap();
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

// ── connect ──────────────────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn connect_wal_foreign_keys_on_at_the_schema_version() {
    let w = world();
    let db = Db::open(&w.path, &w.env).unwrap();
    let journal: String = db
        .conn()
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(journal, "wal");
    assert_eq!(count(&db, "PRAGMA foreign_keys"), 1);
    assert_eq!(db.user_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(db.path(), w.path);
}

#[test]
fn connect_the_db_and_its_wal_and_shm_are_0600() {
    let w = world();
    let db = Db::open(&w.path, &w.env).unwrap();
    add_setting(&db, "a");
    assert_eq!(mode(&w.path), 0o600);
    for suffix in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{suffix}", w.path.display()));
        assert_eq!(mode(&side), 0o600, "{suffix}");
    }
}

#[test]
fn connect_reopening_runs_no_migration_again() {
    let w = world();
    let first = Db::open(&w.path, &w.env).unwrap();
    add_setting(&first, "a");
    let again = Db::open(&w.path, &w.env).unwrap();
    assert_eq!(count(&again, "SELECT COUNT(*) FROM settings"), 1);
    assert_eq!(count(&again, "SELECT COUNT(*) FROM scout_pauses"), 0);
}

#[test]
fn connect_check_constraints_hold() {
    let w = world();
    let db = Db::open(&w.path, &w.env).unwrap();
    let err = db
        .conn()
        .execute(
            "INSERT INTO todos (id, text, source, state, created_ts, updated_ts, level)
             VALUES ('B', 't', 'scout', 'new', ?1, ?1, 'bogus')",
            [T0],
        )
        .unwrap_err();
    assert!(err.to_string().contains("CHECK constraint failed"), "{err}");
}

#[test]
fn connect_foreign_keys_are_enforced() {
    let w = world();
    let db = Db::open(&w.path, &w.env).unwrap();
    let err = db
        .conn()
        .execute(
            "INSERT INTO todo_events (todo_id, ts, state) VALUES ('nope', ?1, 'new')",
            [T0],
        )
        .unwrap_err();
    assert!(err.to_string().contains("FOREIGN KEY"), "{err}");
}

#[test]
fn a_db_ahead_of_this_code_opens_as_it_is() {
    let w = world();
    drop(Db::open(&w.path, &w.env).unwrap());
    let raw = Connection::open(&w.path).unwrap();
    raw.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    drop(raw);
    let db = Db::open(&w.path, &w.env).unwrap();
    assert_eq!(db.user_version().unwrap(), SCHEMA_VERSION + 1);
}

// ── concurrent first opens ───────────────────────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Started {
    n: Mutex<usize>,
    cv: Condvar,
}

fn version_on_disk(path: &Path) -> i64 {
    let raw =
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    raw.pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap()
}

/// Two connections migrate one db behind the code's schema at once. Step 2 holds the write lock until both have
/// started migrating: the one that waits for the lock has then already read the old version, which is what made the
/// old code run that step a second time. Threads stand in for processes: each has its own connection, and the race
/// is between two SQLite connections on one WAL file.
#[test]
fn concurrent_first_opens_both_end_at_the_last_version_and_each_step_runs_exactly_once() {
    let w = world();
    // Seeded in WAL, as `Db::open` leaves every db: a connection switching the journal mode would need the lock the
    // other holds, and wait for it before it ever reached the barrier.
    let seed = Connection::open(&w.path).unwrap();
    seed.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))
        .unwrap();
    migrate(
        &seed,
        &[&|c: &Connection| c.execute_batch("CREATE TABLE ran (step TEXT NOT NULL)")],
    )
    .unwrap();
    drop(seed);
    let started = Arc::new(Started::default());
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let path = w.path.clone();
            let started = Arc::clone(&started);
            thread::spawn(move || -> rusqlite::Result<()> {
                let raw = Connection::open(&path)?;
                raw.busy_timeout(Duration::from_secs(10))?;
                *started.n.lock().unwrap() += 1;
                started.cv.notify_all();
                let barrier = |c: &Connection| {
                    let n = started.n.lock().unwrap();
                    drop(
                        started
                            .cv
                            .wait_timeout_while(n, Duration::from_secs(3), |n| *n < 2)
                            .unwrap(),
                    );
                    thread::sleep(Duration::from_millis(100));
                    c.execute_batch("INSERT INTO ran VALUES ('two')")
                };
                migrate(
                    &raw,
                    &[
                        &|c: &Connection| c.execute_batch("CREATE TABLE ran (step TEXT NOT NULL)"),
                        &barrier,
                        &|c: &Connection| c.execute_batch("INSERT INTO ran VALUES ('three')"),
                    ],
                )
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap().unwrap();
    }
    let after =
        Connection::open_with_flags(&w.path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let steps: Vec<String> = after
        .prepare("SELECT step FROM ran ORDER BY step")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(steps, ["three", "two"]);
    assert_eq!(version_on_disk(&w.path), 3);
}

/// Two `Db::open`s of one fresh file: both succeed at the schema version, and the schema is built once (a second
/// build would fail on its first `CREATE TABLE`).
#[test]
fn concurrent_first_opens_of_a_fresh_file_both_succeed_building_the_schema_once() {
    let w = world();
    let barrier = Arc::new(Barrier::new(2));
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let (path, env, barrier) = (w.path.clone(), w.env.clone(), Arc::clone(&barrier));
            thread::spawn(move || {
                barrier.wait();
                Db::open(&path, &env).map(|db| db.user_version().unwrap())
            })
        })
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap().unwrap(), SCHEMA_VERSION);
    }
    let db = Db::open(&w.path, &w.env).unwrap();
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM sqlite_master"),
        count(&testdb(), "SELECT COUNT(*) FROM sqlite_master")
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM scout_pauses"), 0);
}

/// A fresh file another connection holds the write lock on: switching it to WAL answers busy at once (no busy
/// handler), and `Db::open` retries until the lock is released.
#[test]
fn a_first_open_waits_out_a_write_lock_on_the_fresh_file() {
    let w = world();
    let holder = Connection::open(&w.path).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let raw = Connection::open(&w.path).unwrap();
    raw.busy_timeout(Duration::from_secs(10)).unwrap();
    let busy = raw.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0));
    assert!(
        matches!(&busy, Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::DatabaseBusy),
        "{busy:?}"
    );
    drop(raw);
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        holder.execute_batch("ROLLBACK").unwrap();
    });
    let db = Db::open(&w.path, &w.env).unwrap();
    release.join().unwrap();
    assert_eq!(db.user_version().unwrap(), SCHEMA_VERSION);
}

/// A file that is not a db is refused at once, naming the file: only a busy answer is retried.
#[test]
fn opening_a_file_that_is_not_a_db_fails_at_once_naming_it() {
    let w = world();
    std::fs::write(&w.path, [b'x'; 4096]).unwrap();
    let err = Db::open(&w.path, &w.env).unwrap_err();
    assert!(err.message().contains(w.path.to_str().unwrap()), "{err:?}");
    assert!(err.message().contains("not a database"), "{err:?}");
}

// ── tx ───────────────────────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn tx_commits_on_return_rolls_back_on_error() {
    let w = world();
    let db = Db::open(&w.path, &w.env).unwrap();
    assert!(!db.in_transaction());
    db.tx(|c| {
        c.execute(
            "INSERT INTO settings (id, value, updated_ts) VALUES ('a', 'x', 1)",
            [],
        )
    })
    .unwrap();
    let err = db
        .tx(|c| -> Result<(), Error> {
            assert!(db.in_transaction());
            c.execute(
                "INSERT INTO settings (id, value, updated_ts) VALUES ('b', 'x', 1)",
                [],
            )?;
            Err(Error::internal("boom"))
        })
        .unwrap_err();
    assert_eq!(err.message(), "boom");
    assert!(!db.in_transaction());
    let ids: Vec<String> = db
        .conn()
        .prepare("SELECT id FROM settings")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(ids, ["a"]);
}

#[test]
fn tx_a_row_of_the_wrong_shape_fails_at_the_read() {
    let w = world();
    let db = Db::open(&w.path, &w.env).unwrap();
    add_setting(&db, "a");
    let read = db
        .conn()
        .query_row("SELECT id FROM settings", [], |r| r.get::<_, i64>(0));
    assert!(read.is_err(), "{read:?}");
}

// ── isolation, testdb ────────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn opening_the_live_db_refuses_before_creating_anything() {
    let dir = tempfile::tempdir().unwrap();
    let env = env_in(dir.path()).with(
        "VIGIE_STATE_DIR",
        dir.path().join("elsewhere").to_str().unwrap(),
    );
    match Db::open(&dir.path().join(".local/state/vigie/vigie.db"), &env) {
        Err(Error::Refused { message, .. }) => assert!(
            message.contains("a test must not open the live state dir"),
            "{message}"
        ),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(!dir.path().join(".local/state/vigie").exists());
}

#[test]
fn testdb_twice_gives_two_independent_dbs() {
    let a = testdb();
    let b = testdb();
    add_setting(&a, "a");
    assert_eq!(count(&a, "SELECT COUNT(*) FROM settings"), 1);
    assert_eq!(count(&b, "SELECT COUNT(*) FROM settings"), 0);
    assert_eq!(count(&b, "PRAGMA foreign_keys"), 1);
    assert_eq!(b.user_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(b.path(), Path::new(":memory:"));
}
