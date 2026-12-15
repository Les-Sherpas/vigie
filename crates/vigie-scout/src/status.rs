//! What `GET /v1/scouts` lists: the `status.scouts` items, one per source switched on.

use serde_json::{Value, json};
use vigie_core::Error;
use vigie_core::iso::iso;
use vigie_db::Db;

use super::row::find_row;
use super::run::scan_run;
use super::schedule::scan_cron;
use super::trigger::trigger_in;

/// `scout_scans` by source, each with its schedule row's next fire (none when absent, disabled or unparsable) and where
/// its scans stand ([`scan_run`]): `{source, next_scan, run, scan_start_ts, scan_end_ts}`.
pub fn scouts(db: &Db, now: f64) -> Result<Vec<Value>, Error> {
    let rows: Vec<(String, Option<f64>, Option<f64>)> = db
        .conn()
        .prepare("SELECT source, scan_start_ts, scan_end_ts FROM scout_scans ORDER BY source")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter()
        .map(|(source, start, end)| {
            let next = find_row(db, &scan_cron(&source))?
                .filter(|row| row.enabled)
                .and_then(|row| trigger_in(&row.schedule, &row.tz).ok())
                .and_then(|t| t.next_epoch(now, None));
            Ok(json!({
                "source": source,
                "next_scan": iso(next),
                "run": scan_run(db, &source, now)?,
                "scan_start_ts": iso(start),
                "scan_end_ts": iso(end),
            }))
        })
        .collect()
}
