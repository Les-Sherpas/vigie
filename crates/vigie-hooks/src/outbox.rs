//! The webhook outbox (spec §3.3), table `outbox`: its rows written by the change that causes them
//! (`vigie_store::outbox`, re-exported here), read by `GET /v1/health`, `vigie outbox list` and the sender, and put
//! back in line by `vigie outbox retry <id>`.

use rusqlite::OptionalExtension as _;
use serde::Serialize;
use serde_json::Value;
use vigie_core::Error;
use vigie_core::json::repr;
use vigie_db::Db;

pub use vigie_store::outbox::{STUCK, TODOS_KEY, enqueue, todo_closed, ulid};

/// One `outbox` row, as `vigie outbox list` prints it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub data: Value,
    pub coalesce_key: Option<String>,
    pub created_ts: f64,
    pub attempts: i64,
    pub next_ts: f64,
    pub delivered_ts: Option<f64>,
    pub last_status: Option<i64>,
    pub last_error: Option<String>,
    /// Marked failed (rejected for good, or out of retries): kept, never tried again until retried.
    pub stuck: bool,
    /// When it was marked failed.
    pub failed_ts: Option<f64>,
    /// When the queue channels were given it.
    pub published_ts: Option<f64>,
}

const COLUMNS: &str = "id, type, payload, coalesce_key, created_ts, attempts, next_ts, delivered_ts, last_status, \
                       last_error, failed_ts, published_ts";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    let payload: String = r.get(2)?;
    let last_status: Option<i64> = r.get(8)?;
    let delivered_ts: Option<f64> = r.get(7)?;
    let failed_ts: Option<f64> = r.get(10)?;
    Ok(Row {
        id: r.get(0)?,
        kind: r.get(1)?,
        data: serde_json::from_str(&payload).unwrap_or(Value::String(payload)),
        coalesce_key: r.get(3)?,
        created_ts: r.get(4)?,
        attempts: r.get(5)?,
        next_ts: r.get(6)?,
        delivered_ts,
        last_status,
        last_error: r.get(9)?,
        stuck: delivered_ts.is_none() && failed_ts.is_some(),
        failed_ts,
        published_ts: r.get(11)?,
    })
}

/// A status a receiver answered that is never tried again: a 4xx other than 401 (signature or time), 408 and 429.
pub fn permanent(status: i64) -> bool {
    (400..500).contains(&status) && ![401, 408, 429].contains(&status)
}

/// The undelivered rows (stuck ones included), in the order the sender takes them; `all` adds the delivered ones.
pub fn list(db: &Db, all: bool) -> Result<Vec<Row>, Error> {
    let only = if all {
        ""
    } else {
        " WHERE delivered_ts IS NULL"
    };
    let mut stmt = db.conn().prepare(&format!(
        "SELECT {COLUMNS} FROM outbox{only} ORDER BY delivered_ts IS NOT NULL, next_ts, created_ts, rowid"
    ))?;
    Ok(stmt
        .query_map([], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// One row by id.
pub fn get(db: &Db, id: &str) -> Result<Option<Row>, Error> {
    Ok(db
        .conn()
        .query_row(
            &format!("SELECT {COLUMNS} FROM outbox WHERE id=?"),
            [id],
            row,
        )
        .optional()?)
}

/// The oldest due row, not stuck: what the sender posts next (oldest `next_ts` first).
pub fn next_due(db: &Db, now: f64) -> Result<Option<Row>, Error> {
    Ok(db
        .conn()
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM outbox
                 WHERE delivered_ts IS NULL AND NOT COALESCE({STUCK}, 0) AND next_ts <= ?
                 ORDER BY next_ts, created_ts, rowid LIMIT 1"
            ),
            [now],
            row,
        )
        .optional()?)
}

/// `vigie outbox retry <id>`: an undelivered row is due now again, its attempts from zero, its status cleared (its
/// last error kept until the next attempt says another). Refused for a delivered row; 404 for no such id.
pub fn retry(db: &Db, id: &str, now: f64) -> Result<Row, Error> {
    let found =
        get(db, id)?.ok_or_else(|| Error::NotFound(format!("no outbox event {}", repr(id))))?;
    if found.delivered_ts.is_some() {
        return Err(Error::refused(format!(
            "outbox event {} was delivered: nothing to retry",
            repr(id)
        )));
    }
    db.conn().execute(
        "UPDATE outbox SET next_ts=?, attempts=0, last_status=NULL, failed_ts=NULL WHERE id=?",
        rusqlite::params![now, id],
    )?;
    get(db, id)?.ok_or_else(|| Error::internal(format!("outbox event {id} disappeared")))
}

/// The outbox as `GET /v1/health` shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Health {
    /// Undelivered events, the stuck ones included.
    pub pending: i64,
    /// Undelivered events marked failed: rejected for good, or out of retries.
    pub stuck: i64,
    /// When the oldest undelivered event was queued; none when nothing waits.
    pub oldest_ts: Option<f64>,
}

/// The counts of [`Health`].
pub fn health(db: &Db) -> Result<Health, Error> {
    Ok(db.conn().query_row(
        &format!(
            "SELECT COUNT(*), COALESCE(SUM(COALESCE({STUCK}, 0)), 0), MIN(created_ts)
             FROM outbox WHERE delivered_ts IS NULL"
        ),
        [],
        |r| {
            Ok(Health {
                pending: r.get(0)?,
                stuck: r.get(1)?,
                oldest_ts: r.get(2)?,
            })
        },
    )?)
}

/// Delete every row still waiting to be delivered: with no channel configured nothing is delivered, so nothing waits.
/// A failed row is kept: it waits for `vigie outbox retry`, not for a channel. Answers how many went.
pub fn discard_undelivered(db: &Db) -> Result<usize, Error> {
    Ok(db.conn().execute(
        "DELETE FROM outbox WHERE delivered_ts IS NULL AND failed_ts IS NULL",
        [],
    )?)
}
