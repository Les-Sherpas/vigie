//! Vigie's SQLite db (`vigie.db`, spec §1.5), built by `MIGRATIONS`: migration 1 is the whole schema
//! (`schema.sql`), later steps append.
//! Vigie's db is its own and every opener migrates.
//!
//! Every handle runs with WAL, foreign keys and a 10 s busy timeout. A db already past `SCHEMA_VERSION` (a binary
//! rolled back over a migration) opens as it is. The file is created 0600, and SQLite gives its `-wal` and `-shm` the
//! db's mode.

pub mod ids;
pub mod migrations;
pub mod waiting;

pub use migrations::MIGRATIONS;

use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use rusqlite::backup::Backup;
use rusqlite::{Connection, Transaction, TransactionBehavior};
use vigie_core::state::{FILE_MODE, refuse_live};
use vigie_core::{Env, Error};

/// The whole schema: step 1 of `MIGRATIONS`.
pub const SCHEMA: &str = include_str!("../schema.sql");
/// `user_version` of a db every step of `MIGRATIONS` has run on.
#[allow(
    clippy::as_conversions,
    clippy::cast_possible_wrap,
    reason = "a list's length in a const, where `i64::try_from` cannot run; a list of 2^63 steps does not build"
)]
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

/// One migration step, run inside its own `BEGIN IMMEDIATE`.
pub type Step<'a> = &'a dyn Fn(&Connection) -> rusqlite::Result<()>;

fn read_user_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
}

/// Run every step past the db's `user_version`, each in its own `BEGIN IMMEDIATE`. The version is read again under
/// each step's write lock: a connection that waited for the lock while another migrated finds the step applied and
/// runs only what is still missing, so a step never runs twice. A db already current takes no lock. A failing step
/// rolls back whole and leaves the version.
///
/// Steps run with foreign keys off, so one may rebuild a table others reference: `PRAGMA foreign_keys` cannot change
/// inside a transaction, so a step cannot turn them off itself. When the connection enforced them, each step ends
/// with `PRAGMA foreign_key_check` and a step that leaves a dangling reference is refused (rolled back, version
/// kept). The setting is restored on every return (`ran.and(restored)`: a step's error wins over the restore's).
pub fn migrate(conn: &Connection, steps: &[Step<'_>]) -> rusqlite::Result<()> {
    let count = i64::try_from(steps.len()).unwrap_or(i64::MAX);
    if read_user_version(conn)? >= count {
        return Ok(());
    }
    let enforced: bool = conn.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    if enforced {
        conn.pragma_update(None, "foreign_keys", false)?;
    }
    let ran = run_steps(conn, steps, enforced);
    let restored = if enforced {
        conn.pragma_update(None, "foreign_keys", true)
    } else {
        Ok(())
    };
    ran.and(restored)
}

fn run_steps(conn: &Connection, steps: &[Step<'_>], check: bool) -> rusqlite::Result<()> {
    loop {
        // Dropped on any error before `commit`: rolled back.
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let version = read_user_version(&tx)?;
        let Some(step) = usize::try_from(version).ok().and_then(|v| steps.get(v)) else {
            return tx.commit();
        };
        step(&tx)?;
        if check {
            foreign_key_check(&tx, version + 1)?;
        }
        tx.pragma_update(None, "user_version", version + 1)?;
        tx.commit()?;
    }
}

/// The first dangling reference `PRAGMA foreign_key_check` finds after step `step`, as a constraint error naming it.
fn foreign_key_check(conn: &Connection, step: i64) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare("PRAGMA foreign_key_check")?;
    let mut rows = stmt.query([])?;
    let Some(row) = rows.next()? else {
        return Ok(());
    };
    let table: String = row.get(0)?;
    let rowid: Option<i64> = row.get(1)?;
    let parent: String = row.get(2)?;
    let at = rowid.map_or_else(|| "a row".to_owned(), |id| format!("row {id}"));
    Err(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY),
        Some(format!(
            "migration {step} left a dangling reference: {table} {at} has no {parent} row"
        )),
    ))
}

/// `PRAGMA journal_mode=WAL`, retried while SQLite answers busy. Switching a fresh file to WAL needs a lock SQLite
/// will not wait for through the busy handler when another first open holds one (deadlock avoidance answers
/// `SQLITE_BUSY` at once), so two processes opening a new db together would see "database is locked": retry for up
/// to the busy timeout instead.
fn wal(conn: &Connection) -> rusqlite::Result<()> {
    let deadline = std::time::Instant::now() + BUSY_TIMEOUT;
    loop {
        match conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get::<_, String>(0))
        {
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            done => return done.map(drop),
        }
    }
}

/// The error opening `path` failed with, naming the path (SQLite's own message does not).
fn open_error(path: &Path, e: &rusqlite::Error) -> Error {
    Error::internal(format!("{}: {e}", path.display()))
}

/// The db file, created empty 0600 when missing, so SQLite (which keeps an existing file's mode, and gives its `-wal`
/// and `-shm` the same) never creates it with the process umask.
fn create_private(path: &Path) -> Result<(), Error> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(Error::io(path, &e)),
    }
}

/// A handle on the db, and the file it opened.
#[derive(Debug)]
pub struct Db {
    conn: Connection,
    path: PathBuf,
}

impl Db {
    /// Open the db with WAL, foreign keys and a 10 s busy timeout, its parent dir and the file (0600) created, and
    /// migrate it to `SCHEMA_VERSION`. A test process (`VIGIE_UNDER_TEST`) never opens the live state dir.
    pub fn open(path: &Path, env: &Env) -> Result<Db, Error> {
        refuse_live(path, env)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, &e))?;
        }
        create_private(path)?;
        let open = || -> Result<Connection, Error> {
            let conn = Connection::open(path).map_err(|e| open_error(path, &e))?;
            conn.busy_timeout(BUSY_TIMEOUT)?;
            wal(&conn).map_err(|e| open_error(path, &e))?;
            conn.pragma_update(None, "foreign_keys", true)?;
            Ok(conn)
        };
        // Migrated on a handle of its own, closed before the handle callers get.
        let migrating = open()?;
        migrate(&migrating, MIGRATIONS)?;
        drop(migrating);
        Ok(Db {
            conn: open()?,
            path: path.to_path_buf(),
        })
    }

    /// The file this handle opened: a backup beside it is the db's own.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Inside `tx`: what `ids::next_id` requires.
    pub fn in_transaction(&self) -> bool {
        !self.conn.is_autocommit()
    }

    /// `BEGIN IMMEDIATE` … `COMMIT` when `f` returns `Ok`, rolled back when it returns `Err`.
    pub fn tx<T, E: From<rusqlite::Error>>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, E>,
    ) -> Result<T, E> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        // An `Err` drops `tx` uncommitted: rolled back.
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    pub fn user_version(&self) -> rusqlite::Result<i64> {
        read_user_version(&self.conn)
    }
}

/// The schema built once per process, in memory, by every step of `MIGRATIONS` with foreign keys enforced as
/// `Db::open` runs them: each `testdb` copies it.
#[allow(
    clippy::expect_used,
    reason = "fixed steps on an in-memory db: a failure is a bug in a migration"
)]
static TEMPLATE: LazyLock<Mutex<Connection>> = LazyLock::new(|| {
    let conn = Connection::open_in_memory().expect("an in-memory db opens");
    conn.pragma_update(None, "foreign_keys", true)
        .expect("foreign keys turn on");
    migrate(&conn, MIGRATIONS).expect("the migrations build");
    Mutex::new(conn)
});

/// A fresh in-memory db at `SCHEMA_VERSION`, foreign keys on: a page copy (the backup API) of a per-process template,
/// so no test replays the schema. Two calls give two independent dbs.
///
/// # Panics
///
/// When SQLite cannot open or copy an in-memory db, or a step of `MIGRATIONS` fails: a bug in the test infrastructure,
/// never an outcome a test checks.
#[allow(
    clippy::expect_used,
    reason = "copying a fixed in-memory db into another: a failure is a test-infrastructure bug, not an outcome"
)]
pub fn testdb() -> Db {
    let mut conn = Connection::open_in_memory().expect("an in-memory db opens");
    {
        // A panic while copying only poisons the lock: the template itself is never written after it is built.
        let template = TEMPLATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Backup::new(&template, &mut conn)
            .expect("a backup of the template starts")
            // Every page in one step (rusqlite 0.43 asserts a positive count, where SQLite's -1 means "all").
            .run_to_completion(i32::MAX, Duration::ZERO, None)
            .expect("the template copies");
    }
    conn.pragma_update(None, "foreign_keys", true)
        .expect("foreign keys turn on");
    Db {
        conn,
        path: PathBuf::from(":memory:"),
    }
}
