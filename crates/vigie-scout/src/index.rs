//! The `schedules` table's verbs ([`add`], [`set_enabled`], [`rm`], [`next_runs`], [`listing`]); the scheduler picks a
//! row's change up from the table at its next tick.
//!
//! A row's `next_run` is when the scheduler fires it next: set when the row is added or enabled, moved on by each
//! firing, cleared when the row is disabled.

use rusqlite::OptionalExtension as _;
use serde_json::{Map, Value};
use vigie_core::Error;
use vigie_core::json::repr;
use vigie_db::Db;

use super::row::{all_rows, format_row, get_row};
use super::trigger::trigger_in;

/// The actions a schedule may name (the `schedules.action` CHECK), in the order the refusals list them. Which have a
/// handler is the scheduler's registry's business.
pub const ACTIONS: [&str; 3] = ["notify.sync", "scout.scan", "vigie.backup"];

/// What `add` writes: one row's name, schedule, action, argument and zone.
#[derive(Debug, Clone, Copy)]
pub struct ScheduleInput<'a> {
    pub name: &'a str,
    pub schedule: &'a str,
    pub action: &'a str,
    pub arg: Option<&'a str>,
    pub tz: &'a str,
}

/// The first fire of `schedule` on `tz` after `now`, none for a schedule that names no fire time.
fn first_fire(schedule: &str, tz: &str, now: f64) -> Result<Option<f64>, Error> {
    Ok(trigger_in(schedule, tz)?.next_epoch(now, None))
}

/// Create or replace a row, enabled. Refused in this order: a bad schedule or zone, an unknown action, a `scout.scan`
/// without a source. A row replaced with the same schedule and zone keeps the fire time it had.
pub fn add(db: &Db, row: &ScheduleInput<'_>, now: f64) -> Result<Map<String, Value>, Error> {
    let next = first_fire(row.schedule, row.tz, now)?;
    if !ACTIONS.contains(&row.action) {
        return Err(Error::refused(format!(
            "unknown action {}: one of {}",
            repr(row.action),
            ACTIONS.join(", ")
        )));
    }
    if row.action == "scout.scan" && row.arg.is_none_or(str::is_empty) {
        return Err(Error::refused("scout.scan needs the source it scans"));
    }
    db.tx(|conn| -> Result<(), Error> {
        let held: Option<(String, String, i64, Option<f64>)> = conn
            .query_row(
                "SELECT schedule, tz, enabled, next_run FROM schedules WHERE name=?",
                [row.name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let next = match held {
            Some((schedule, tz, 1, Some(held))) if schedule == row.schedule && tz == row.tz => {
                Some(held)
            }
            _ => next,
        };
        conn.execute(
            "INSERT INTO schedules (name, action, arg, schedule, tz, enabled, next_run)
             VALUES (?,?,?,?,?,1,?)
             ON CONFLICT(name) DO UPDATE SET action=excluded.action, arg=excluded.arg,
               schedule=excluded.schedule, tz=excluded.tz, enabled=1, next_run=excluded.next_run",
            rusqlite::params![row.name, row.action, row.arg, row.schedule, row.tz, next],
        )?;
        Ok(())
    })?;
    Ok(format_row(&get_row(db, row.name)?))
}

/// Enable or disable a row: an enabled one gets its next fire from `now` (a row off for a day does not fire the slots
/// it missed), a disabled one has none. A row whose schedule no longer parses is refused, as `add` refuses it.
pub fn set_enabled(
    db: &Db,
    name: &str,
    enabled: bool,
    now: f64,
) -> Result<Map<String, Value>, Error> {
    let row = get_row(db, name)?;
    let next = if enabled {
        first_fire(&row.schedule, &row.tz, now)?
    } else {
        None
    };
    db.tx(|conn| {
        conn.execute(
            "UPDATE schedules SET enabled=?, next_run=? WHERE name=?",
            rusqlite::params![i64::from(enabled), next, name],
        )
        .map(|_| ())
    })?;
    Ok(format_row(&get_row(db, name)?))
}

/// Delete a row: `{removed}`.
pub fn rm(db: &Db, name: &str) -> Result<Value, Error> {
    get_row(db, name)?;
    db.tx(|conn| {
        conn.execute("DELETE FROM schedules WHERE name=?", [name])
            .map(|_| ())
    })?;
    let mut out = Map::new();
    out.insert("removed".into(), Value::from(name));
    Ok(Value::Object(out))
}

/// Every row by name, in the shape `cron list` prints (`next_run` last, `null` for none).
pub fn listing(db: &Db) -> Result<Vec<Value>, Error> {
    Ok(all_rows(db)?
        .iter()
        .map(|r| Value::Object(format_row(r)))
        .collect())
}
