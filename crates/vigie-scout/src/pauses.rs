//! Why the scouts start nothing (spec §3.4): the rows of `scout_pauses`, one per reason, that the host's events insert
//! and delete. A scan starts only while the table is empty.

use rusqlite::OptionalExtension as _;
use vigie_core::Error;
use vigie_db::Db;

/// The reasons a pause row can have, in the order a report names them.
pub const REASONS: [&str; 2] = ["section", "stopped"];

/// One row of `scout_pauses`.
#[derive(Debug, Clone, PartialEq)]
pub struct Pause {
    pub reason: String,
    pub since_ts: f64,
}

fn check(reason: &str) -> Result<&'static str, Error> {
    vigie_core::errors::one_of(
        reason,
        &REASONS,
        "unknown pause reason",
        Some(&vigie_core::json::repr(reason)),
    )
}

/// Pause the scouts for `reason` since `now`; a reason already held keeps its first time. Answers whether the row is
/// new.
pub fn insert(db: &Db, reason: &str, now: f64) -> Result<bool, Error> {
    let reason = check(reason)?;
    Ok(db.conn().execute(
        "INSERT OR IGNORE INTO scout_pauses (reason, since_ts) VALUES (?, ?)",
        rusqlite::params![reason, now],
    )? > 0)
}

/// Lift the pause of `reason`. Answers whether there was one.
pub fn delete(db: &Db, reason: &str) -> Result<bool, Error> {
    let reason = check(reason)?;
    Ok(db
        .conn()
        .execute("DELETE FROM scout_pauses WHERE reason=?", [reason])?
        > 0)
}

/// Every pause, in [`REASONS`] order.
pub fn list(db: &Db) -> Result<Vec<Pause>, Error> {
    let mut stmt = db
        .conn()
        .prepare("SELECT reason, since_ts FROM scout_pauses")?;
    let mut rows = stmt
        .query_map([], |r| {
            Ok(Pause {
                reason: r.get(0)?,
                since_ts: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.sort_by_key(|p| REASONS.iter().position(|r| *r == p.reason));
    Ok(rows)
}

/// Why no scan starts, or none while the scouts run: `paused: <reasons>`.
pub fn paused(db: &Db) -> Result<Option<String>, Error> {
    let reasons: Vec<String> = list(db)?.into_iter().map(|p| p.reason).collect();
    Ok((!reasons.is_empty()).then(|| format!("paused: {}", reasons.join(", "))))
}

/// Whether one reason is held.
pub fn held(db: &Db, reason: &str) -> Result<bool, Error> {
    let reason = check(reason)?;
    let found: Option<i64> = db
        .conn()
        .query_row("SELECT 1 FROM scout_pauses WHERE reason=?", [reason], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(found.is_some())
}
