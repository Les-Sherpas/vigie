//! A schedule (`;`-separated crontab expressions on a time zone's wall clock, Europe/Paris by default) and its next
//! fire time, through `croner`: five POSIX fields (weekdays 0 or 7 = Sunday, `L`, `#`, `W`, names), day of month AND
//! day of week when both are given, and the earliest of the expressions' next fires for a `;`-separated list. On the
//! Paris clock a fixed-time expression (one minute, one hour) fires once on the fall-back day and at 03:00 on the
//! spring-forward day; any other fires on both passes of the repeated hour and skips the missing one. Plus wall-clock
//! formatting.
//!
//! The offset comes from jiff's tz database (UTC on a host without one, as `vigie_core::iso`). Instants are whole
//! epoch seconds; an instant jiff cannot hold names no fire time.

use std::sync::LazyLock;

use croner::Cron;
use croner::parser::{CronParser, Seconds, Year};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use vigie_core::Error;
use vigie_core::iso::TZ;
use vigie_core::json::repr;

static PARIS: LazyLock<TimeZone> = LazyLock::new(|| TimeZone::get(TZ).unwrap_or(TimeZone::UTC));

/// Five fields, no seconds or year; day of month AND day of week, as the schedules have always read.
static PARSER: LazyLock<CronParser> = LazyLock::new(|| {
    CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .dom_and_dow(true)
        .build()
});

/// `x` as a whole `i64` when it is finite and inside jiff's range (far inside `i64`).
fn whole(x: f64) -> Option<i64> {
    // jiff's Timestamp range is about ±2.6e11 seconds.
    if !x.is_finite() || x.abs() > 1e15 {
        return None;
    }
    #[allow(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        reason = "finite, whole by the caller's floor/ceil and bounded by 1e15 just above"
    )]
    Some(x as i64)
}

#[allow(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "an epoch second inside jiff's range: far below 2^53"
)]
fn float(n: i64) -> f64 {
    n as f64
}

/// `floor(epoch)` on the Europe/Paris wall clock, with its offset (`2026-03-29T03:00:00+02:00`); an instant no clock
/// holds reads as 1970-01-01T00:00:00+01:00.
pub fn format_paris_iso(epoch: f64) -> String {
    whole(epoch.floor())
        .and_then(|sec| Timestamp::from_second(sec).ok())
        .map_or_else(
            || "1970-01-01T00:00:00+01:00".to_owned(),
            |ts| {
                ts.to_zoned_datetime(PARIS.clone())
                    .strftime("%Y-%m-%dT%H:%M:%S%:z")
                    .to_string()
            },
        )
}

/// `floor(epoch)` on the wall clock of the IANA zone `tz`, with its offset; the Paris clock for a zone jiff does not
/// know, and the same text as [`format_paris_iso`] for Europe/Paris.
pub fn format_in(epoch: f64, tz: &str) -> String {
    if tz == TZ {
        return format_paris_iso(epoch);
    }
    let Ok(zone) = TimeZone::get(tz) else {
        return format_paris_iso(epoch);
    };
    whole(epoch.floor())
        .and_then(|sec| Timestamp::from_second(sec).ok())
        .map_or_else(
            || format_paris_iso(0.0),
            |ts| {
                ts.to_zoned_datetime(zone)
                    .strftime("%Y-%m-%dT%H:%M:%S%:z")
                    .to_string()
            },
        )
}

/// A compiled schedule on its time zone.
#[derive(Clone, Debug)]
pub struct CronTrigger {
    compiled: Vec<Cron>,
    zone: TimeZone,
}

impl CronTrigger {
    /// The next fire at or after `now` (ceiled to the minute); with a previous fire, a later minute than it. `None`:
    /// no fire time.
    pub fn next_epoch(&self, now: f64, previous: Option<f64>) -> Option<f64> {
        let now_minute = (now / 60.0).ceil() * 60.0;
        let start = match previous {
            None => now_minute,
            Some(prev) => now_minute.max((prev / 60.0).floor() * 60.0 + 60.0),
        };
        let start = Timestamp::from_second(whole(start)?)
            .ok()?
            .to_zoned_datetime(self.zone.clone());
        self.compiled
            .iter()
            .filter_map(|cron| cron.find_next_occurrence(&start, true).ok())
            .map(|fire| fire.timestamp().as_second())
            .min()
            .map(float)
    }
}

/// Compile a schedule string (`;`-separated crontab expressions in Europe/Paris); refused on invalid syntax.
pub fn trigger(schedule: &str) -> Result<CronTrigger, Error> {
    trigger_in(schedule, TZ)
}

/// Compile a schedule string on the wall clock of the IANA zone `tz`; refused on invalid syntax or an unknown zone.
pub fn trigger_in(schedule: &str, tz: &str) -> Result<CronTrigger, Error> {
    let zone = if tz == TZ {
        PARIS.clone()
    } else {
        TimeZone::get(tz).map_err(|_| {
            Error::refused(format!(
                "unknown time zone {}: an IANA name like {TZ}",
                repr(tz)
            ))
        })?
    };
    let parts: Vec<&str> = schedule
        .split(';')
        .map(vigie_core::json::js_trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return Err(Error::refused("empty schedule"));
    }
    let compiled = parts
        .into_iter()
        .map(|part| PARSER.parse(part))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| Error::refused(format!("schedule {}: {e}", repr(schedule))))?;
    Ok(CronTrigger { compiled, zone })
}
