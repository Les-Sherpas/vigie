//! The change counter the Inbox's stream watches (spec §3.3): the `generation` table's one row, `n`, which every
//! write of a to-do, source, link or follow-up bumps inside its own transaction, so any change shows
//! within one tick, including the ones that move no count (a title, a note, a level). Each bump queues the
//! `todos.changed {generation}` webhook in the same transaction, coalesced (`outbox::todos_changed`).

use rusqlite::{Connection, OptionalExtension as _};
use vigie_core::Error;
use vigie_db::Db;

use crate::outbox;

/// Add one to `n` and answer the new value. The row is not seeded: the first bump creates it. Inside the caller's
/// `Db::tx` only, so the write, its bump and its `todos.changed` row commit or roll back together.
pub fn bump(conn: &Connection) -> Result<i64, Error> {
    if conn.is_autocommit() {
        return Err(Error::internal(
            "generation::bump runs inside db.tx: a write and its bump are one transaction",
        ));
    }
    let n: i64 = conn.query_row(
        "INSERT INTO generation (one, n) VALUES (1, 1) ON CONFLICT(one) DO UPDATE SET n = n + 1 RETURNING n",
        [],
        |row| row.get(0),
    )?;
    outbox::todos_changed(conn, n)?;
    Ok(n)
}

/// The counter now: 0 before the first write.
pub fn current(db: &Db) -> Result<i64, Error> {
    let n: Option<i64> = db
        .conn()
        .query_row("SELECT n FROM generation WHERE one=1", [], |row| row.get(0))
        .optional()?;
    Ok(n.unwrap_or(0))
}
