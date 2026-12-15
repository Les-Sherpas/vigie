//! Seeding default schedule rows: a row of that name that already stands is left as it is, edited or disabled.

use vigie_core::Error;
use vigie_db::Db;

use super::index::{ScheduleInput, add};
use super::row::find_row;

/// The row `add` writes: what to run, when, under which name, on which argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleSeed {
    pub name: String,
    pub schedule: String,
    pub action: String,
    pub arg: Option<String>,
}

/// Seed one row, once: `present` where a row of that name already stands, `added` where [`add`] ran.
pub fn ensure_row(db: &Db, seed: &ScheduleSeed, now: f64) -> Result<&'static str, Error> {
    if find_row(db, &seed.name)?.is_some() {
        return Ok("present");
    }
    add(
        db,
        &ScheduleInput {
            name: &seed.name,
            schedule: &seed.schedule,
            action: &seed.action,
            arg: seed.arg.as_deref(),
            tz: vigie_core::iso::TZ,
        },
        now,
    )?;
    Ok("added")
}
