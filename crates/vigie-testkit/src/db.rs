//! The test db helpers: the epoch every store test starts at, an in-memory db, an on-disk one in a temp
//! state dir (what a backup needs a path for), a row count and the text of a refusal.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::missing_panics_doc,
    reason = "test fixtures: a failure here is a broken fixture, reported where it happens"
)]

use std::path::PathBuf;

use tempfile::TempDir;
use vigie_core::{Env, Error};
use vigie_db::{Db, testdb};

/// Where every store test's clock starts (epoch seconds).
pub const T0: f64 = 1_800_000_000.0;

/// A fresh in-memory db at the current schema.
pub fn base_db() -> Db {
    testdb()
}

/// A db on disk, `vigie.db` in a temp dir that lives as long as it does, opened under test (`VIGIE_UNDER_TEST`).
#[derive(Debug)]
pub struct DiskDb {
    pub db: Db,
    pub env: Env,
    pub path: PathBuf,
    _dir: TempDir,
}

/// A new [`DiskDb`].
pub fn disk_db() -> DiskDb {
    let dir = tempfile::tempdir().expect("a temp dir");
    let home = dir.path().to_str().expect("a UTF-8 temp dir").to_owned();
    let env = Env::empty()
        .with("HOME", home)
        .with("VIGIE_UNDER_TEST", "1");
    let path = dir.path().join("vigie.db");
    let db = Db::open(&path, &env).expect("the db opens");
    DiskDb {
        db,
        env,
        path,
        _dir: dir,
    }
}

/// The one number `sql` answers (a `count(*)`).
pub fn count(db: &Db, sql: &str) -> i64 {
    db.conn()
        .query_row(sql, [], |r| r.get(0))
        .expect("the count reads")
}

/// The message of a refusal; anything else fails the test.
pub fn refusal<T: std::fmt::Debug>(result: Result<T, Error>) -> String {
    match result {
        Err(e) => {
            assert!(e.is_refusal(), "expected a refusal, got {e:?}");
            e.message().to_owned()
        }
        Ok(value) => panic!("expected a refusal, got {value:?}"),
    }
}
