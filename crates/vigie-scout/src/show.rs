//! `vigie scout show`: one source's scans, whether the scouts are paused, its schedule's last firing and its cursors.

use serde::Serialize;
use serde_json::{Value, json};
use vigie_core::Error;
use vigie_core::iso::iso;
use vigie_db::Db;

use super::pauses::paused;
use super::row::find_row;
use super::schedule::scan_cron;
use super::tracker::read_scout;

/// One cursor of the source.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CursorView {
    pub scope: String,
    pub cursor: String,
    pub updated_ts: f64,
}

/// `vigie scout show`, in TS's key order.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScoutView {
    pub source: String,
    pub tab: Option<String>,
    pub last_scan_start: Option<String>,
    pub last_scan_end: Option<String>,
    /// Why no scan starts (a pause), or none while the scouts run.
    pub paused: Option<String>,
    /// The `scout-scan:<source>` row's last firing: a slot skipped (working, nothing new) says so here.
    pub last_fire: Value,
    pub cursors: Vec<CursorView>,
}

pub fn show(db: &Db, source: &str) -> Result<ScoutView, Error> {
    let scout = read_scout(db, source)?;
    let mut stmt = db.conn().prepare(
        "SELECT scope, cursor, updated_ts FROM scout_cursors WHERE source=? ORDER BY scope",
    )?;
    let cursors = stmt
        .query_map([source], |r| {
            Ok(CursorView {
                scope: r.get(0)?,
                cursor: r.get(1)?,
                updated_ts: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let last_fire = find_row(db, &scan_cron(source))?
        .and_then(|row| row.last_fire_ts.map(|at| (at, row.last_result)))
        .map_or(
            Value::Null,
            |(at, status)| json!({ "at": iso(Some(at)), "status": status }),
        );
    Ok(ScoutView {
        source: source.to_owned(),
        tab: None,
        last_scan_start: iso(scout.scan_start_ts),
        last_scan_end: iso(scout.scan_end_ts),
        paused: paused(db)?,
        last_fire,
        cursors,
    })
}
