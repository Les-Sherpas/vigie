//! Where a scout's scans stand, from its schedule row (`last_fire_ts`, `last_result`) and the end of its last scan
//! ([`scan_run`]): the `run` of a `GET /v1/scouts` item.

use serde_json::{Value, json};
use vigie_core::Error;
use vigie_core::iso::iso;
use vigie_db::Db;

use super::handlers::SCAN_STUCK_SECONDS;
use super::row::find_row;
use super::schedule::scan_cron;
use super::tracker::find_scout;
use super::trigger::trigger_in;

/// A result that starts this way woke the scan: its run is not done until the scout's end-of-scan column moves.
const WOKE: &str = "woke";
const ERROR: &str = "error";

/// Where a scheduled run stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunPhase {
    Never,
    Running,
    Done,
    Error,
    Stale,
}

impl RunPhase {
    pub const fn name(self) -> &'static str {
        match self {
            RunPhase::Never => "never",
            RunPhase::Running => "running",
            RunPhase::Done => "done",
            RunPhase::Error => "error",
            RunPhase::Stale => "stale",
        }
    }
}

/// What the caller knows of a run at `now`: its last end and whether a scan is mid-run.
#[derive(Clone, Copy)]
struct RunFacts {
    now: f64,
    done: Option<f64>,
    working: bool,
}

/// `{at, detail, phase}`.
fn answer(at: Option<f64>, detail: Option<&str>, phase: RunPhase) -> Value {
    json!({
        "at": iso(at),
        "detail": detail,
        "phase": phase.name(),
    })
}

/// Seconds between two firings of `schedule` from `now`; `None` when it never fires twice.
fn period(schedule: &str, tz: &str, now: f64) -> Result<Option<f64>, Error> {
    let t = trigger_in(schedule, tz)?;
    let Some(first) = t.next_epoch(now, None) else {
        return Ok(None);
    };
    Ok(t.next_epoch(first + 1.0, None).map(|second| second - first))
}

/// Where one source's scans stand: running while a scan is open (`scan_start_ts` after `scan_end_ts`) and not stuck
/// (started less than [`SCAN_STUCK_SECONDS`] ago), else its last end is `scout_scans.scan_end_ts`; an off source reads
/// as never run.
pub fn scan_run(db: &Db, source: &str, now: f64) -> Result<Value, Error> {
    let scout = find_scout(db, source)?;
    let (start, done) = scout.map_or((None, None), |s| (s.scan_start_ts, s.scan_end_ts));
    let working = start.is_some_and(|s| s > done.unwrap_or(0.0) && now - s < SCAN_STUCK_SECONDS);
    scheduled_run(db, &scan_cron(source), &RunFacts { now, done, working })
}

/// Where the run of schedule `name` stands, its last end at `done`. A run is stale once its last end is older than two
/// of its schedule's periods: it should have run twice since and has not.
fn scheduled_run(db: &Db, name: &str, facts: &RunFacts) -> Result<Value, Error> {
    let RunFacts { now, done, working } = *facts;
    let row = find_row(db, name)?;
    let fired = row.as_ref().and_then(|r| r.last_fire_ts);
    let result = row.as_ref().and_then(|r| r.last_result.as_deref());
    let woke = result.is_some_and(|r| r.starts_with(WOKE));
    let result_after_end = done.is_none_or(|d| d < fired.unwrap_or(0.0));
    if let Some(result) = result.filter(|r| r.starts_with(ERROR))
        && result_after_end
    {
        let rest = result.get(ERROR.len()..).unwrap_or("");
        let detail = rest.strip_prefix(':').map_or(rest, |after| {
            after.trim_start_matches(vigie_core::json::is_js_space)
        });
        return Ok(answer(fired, Some(detail), RunPhase::Error));
    }
    let woken = woke && result_after_end;
    if working || woken {
        return Ok(answer(fired, result, RunPhase::Running));
    }
    let end = done
        .unwrap_or(0.0)
        .max(if woke { 0.0 } else { fired.unwrap_or(0.0) });
    if end == 0.0 {
        return Ok(answer(None, None, RunPhase::Never));
    }
    let every = match &row {
        Some(r) => period(&r.schedule, &r.tz, now).unwrap_or(None),
        None => None,
    };
    let detail = if woke { None } else { result };
    let phase = if every.is_some_and(|every| now - end > 2.0 * every) {
        RunPhase::Stale
    } else {
        RunPhase::Done
    };
    Ok(answer(Some(end), detail, phase))
}
