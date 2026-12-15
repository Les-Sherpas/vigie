//! The write half of the webhook outbox (spec §3.3): a row of `outbox` is written inside the transaction of the change
//! that causes it, so the change and its webhook commit or roll back together. The sender, the signing, the retry rule
//! and the listing are `vigie-hooks`'s.
//!
//! Two events are written by the store itself: `todo.closed` (a to-do moved to a closed state) and `todos.changed`
//! (every [`generation::bump`](crate::generation::bump), coalesced).

use rusqlite::{Connection, OptionalExtension as _};
use serde_json::{Value, json};
use vigie_core::digest::random_bytes;
use vigie_core::{Clock as _, Error, SystemClock};

/// The `coalesce_key` of `todos.changed`: a newer row replaces the undelivered older one.
pub const TODOS_KEY: &str = "todos";

/// The rows the sender never tries again: its attempts are used up, or the receiver rejected it for good (a 4xx other
/// than 401/408/429). Such a row stays undelivered with its `last_error` and a `failed_ts` until `vigie outbox retry`
/// clears it (spec §3.3).
pub const STUCK: &str = "(failed_ts IS NOT NULL)";

/// Crockford's base 32, the ULID alphabet.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// A ULID: 48 bits of `at` in milliseconds, 80 random bits, 26 characters of Crockford base 32.
pub fn ulid(at: f64) -> Result<String, Error> {
    let millis = if at.is_finite() && at > 0.0 {
        // A time in milliseconds is below 2^48 for the next nine thousand years: the cast only truncates the fraction.
        #[allow(
            clippy::as_conversions,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let millis = (at * 1000.0) as u64;
        millis & ((1 << 48) - 1)
    } else {
        0
    };
    let random = random_bytes(10)?
        .into_iter()
        .fold(0_u128, |acc, byte| (acc << 8) | u128::from(byte));
    Ok(encode((u128::from(millis) << 80) | random))
}

fn encode(value: u128) -> String {
    (0..26)
        .rev()
        .map(|i| {
            let digit = usize::try_from((value >> (i * 5)) & 0x1f).unwrap_or(0);
            ALPHABET.get(digit).copied().map_or('0', char::from)
        })
        .collect()
}

fn in_transaction(conn: &Connection) -> Result<(), Error> {
    if conn.is_autocommit() {
        return Err(Error::internal(
            "an outbox row is written inside db.tx: a change and its webhook are one transaction",
        ));
    }
    Ok(())
}

/// Insert a row due at `next_ts`. `coalesce` replaces an undelivered, not stuck row of the same key; the new row keeps
/// its attempts and its place in the retry schedule, so a stream of writes never hammers a receiver that is down.
fn insert(
    conn: &Connection,
    kind: &str,
    data: &Value,
    coalesce: Option<&str>,
    created_ts: f64,
    next_ts: f64,
) -> Result<String, Error> {
    in_transaction(conn)?;
    let (attempts, next_ts) = match coalesce {
        Some(key) => {
            let older: Option<(i64, f64)> = conn
                .query_row(
                    &format!(
                        "SELECT attempts, next_ts FROM outbox
                         WHERE coalesce_key=? AND delivered_ts IS NULL AND NOT COALESCE({STUCK}, 0)
                         ORDER BY next_ts LIMIT 1"
                    ),
                    [key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            conn.execute(
                &format!(
                    "DELETE FROM outbox
                     WHERE coalesce_key=? AND delivered_ts IS NULL AND NOT COALESCE({STUCK}, 0)"
                ),
                [key],
            )?;
            older.unwrap_or((0, next_ts))
        }
        None => (0, next_ts),
    };
    let id = ulid(created_ts)?;
    conn.execute(
        "INSERT INTO outbox (id, type, payload, coalesce_key, created_ts, attempts, next_ts)
         VALUES (?,?,?,?,?,?,?)",
        rusqlite::params![
            id,
            kind,
            data.to_string(),
            coalesce,
            created_ts,
            attempts,
            next_ts
        ],
    )?;
    Ok(id)
}

/// Queue webhook `kind` with `data`, due at once. Inside the caller's `Db::tx` only. Answers the event's id.
pub fn enqueue(conn: &Connection, kind: &str, data: &Value, now: f64) -> Result<String, Error> {
    insert(conn, kind, data, None, now, now)
}

/// `todo.closed {todo_id, state, ts}`: the to-do moved to a closed state (done, cancelled, noise, stale).
pub fn todo_closed(conn: &Connection, todo_id: &str, state: &str, now: f64) -> Result<(), Error> {
    enqueue(
        conn,
        "todo.closed",
        &json!({"todo_id": todo_id, "state": state, "ts": now}),
        now,
    )
    .map(drop)
}

/// `todos.changed {generation}`, coalesced. `bump` has no `now` to read, so the row is stamped by the system clock and
/// is due at once whatever clock the daemon runs on.
pub(crate) fn todos_changed(conn: &Connection, generation: i64) -> Result<(), Error> {
    insert(
        conn,
        "todos.changed",
        &json!({"generation": generation}),
        Some(TODOS_KEY),
        SystemClock.now(),
        0.0,
    )
    .map(drop)
}
