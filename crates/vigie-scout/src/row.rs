//! The `schedules` table's row, its output shape and its lookups (spec §1.5, §1.6).

use rusqlite::OptionalExtension as _;
use serde_json::{Map, Value, json};
use vigie_core::Error;
use vigie_core::iso::iso;
use vigie_core::json::repr;
use vigie_db::Db;

use super::trigger::format_in;

/// The columns [`ScheduleRow`] reads.
pub(crate) const COLUMNS: &str =
    "name, action, arg, schedule, tz, enabled, next_run, last_fire_ts, last_result";

/// One `schedules` row.
#[derive(Debug, Clone, PartialEq)]
pub struct ScheduleRow {
    pub name: String,
    pub action: String,
    /// The source for `scout.scan`.
    pub arg: Option<String>,
    pub schedule: String,
    pub tz: String,
    pub enabled: bool,
    pub next_run: Option<f64>,
    pub last_fire_ts: Option<f64>,
    pub last_result: Option<String>,
}

impl ScheduleRow {
    pub(crate) fn from_sql(r: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduleRow> {
        Ok(ScheduleRow {
            name: r.get(0)?,
            action: r.get(1)?,
            arg: r.get(2)?,
            schedule: r.get(3)?,
            tz: r.get(4)?,
            enabled: r.get::<_, i64>(5)? != 0,
            next_run: r.get(6)?,
            last_fire_ts: r.get(7)?,
            last_result: r.get(8)?,
        })
    }

    /// What the row asks its action: `{source}` for `scout.scan`, else nothing.
    pub fn args(&self) -> Value {
        match (&self.arg, self.action.as_str()) {
            (Some(source), "scout.scan") => json!({ "source": source }),
            _ => json!({}),
        }
    }
}

/// The row as the `cron list` listing prints it: keys `name, schedule, action, args,
/// enabled, created, updated, last_run, last_status, next_run`. A `schedules` row keeps no creation or update time:
/// `created` and `updated` are null. `last_status` is the row's `last_result`.
pub fn format_row(r: &ScheduleRow) -> Map<String, Value> {
    let iso_of = |ts: Option<f64>| iso(ts).map_or(Value::Null, Value::from);
    let mut out = Map::new();
    out.insert("name".into(), Value::from(r.name.as_str()));
    out.insert("schedule".into(), Value::from(r.schedule.as_str()));
    out.insert("action".into(), Value::from(r.action.as_str()));
    out.insert("args".into(), r.args());
    out.insert("enabled".into(), Value::Bool(r.enabled));
    out.insert("created".into(), Value::Null);
    out.insert("updated".into(), Value::Null);
    out.insert("last_run".into(), iso_of(r.last_fire_ts));
    out.insert(
        "last_status".into(),
        r.last_result.as_deref().map_or(Value::Null, Value::from),
    );
    out.insert(
        "next_run".into(),
        r.next_run
            .filter(|_| r.enabled)
            .map_or(Value::Null, |next| Value::from(format_in(next, &r.tz))),
    );
    out
}

/// The row `name`; `None` when there is none.
pub fn find_row(db: &Db, name: &str) -> Result<Option<ScheduleRow>, Error> {
    Ok(db
        .conn()
        .query_row(
            &format!("SELECT {COLUMNS} FROM schedules WHERE name=?"),
            [name],
            ScheduleRow::from_sql,
        )
        .optional()?)
}

/// The row `name`, `NotFound` when there is none.
pub fn get_row(db: &Db, name: &str) -> Result<ScheduleRow, Error> {
    find_row(db, name)?.ok_or_else(|| Error::NotFound(format!("no schedule {}", repr(name))))
}

/// Every row, by name.
pub fn all_rows(db: &Db) -> Result<Vec<ScheduleRow>, Error> {
    let mut stmt = db
        .conn()
        .prepare(&format!("SELECT {COLUMNS} FROM schedules ORDER BY name"))?;
    let rows = stmt
        .query_map([], ScheduleRow::from_sql)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}
