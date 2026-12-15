//! The scouts: one tracker per source, its cursors and judged ids ([`tracker`]); the fetchers each source reads through
//! ([`fetch`], [`gmail`], [`slack`], [`chats`]); the stateless scan vigied runs from the `scout.scan` schedule
//! ([`scan`], [`handlers`]); the Slack pre-filter in shadow mode ([`prefilter`]);
//! the scout's schedule ([`schedule`]), its switch ([`switch`]), `scout show` ([`show`]) and each source's uploaded icon
//! ([`icons`]).
//!
//! The scheduler (spec §1.6): the `schedules` table ([`row`], [`index`], [`seed`]), its firing loop ([`scheduler`]), the
//! next fire time of a croner expression ([`trigger`]) and where a scout's scans stand ([`run`]). `scout_pauses`
//! ([`pauses`]) holds the reasons no scan starts. What a scan tells the main session goes through [`reporter`].
//!
//! The Settings → Scout rows are `vigie-api`'s ([`settings`] holds the ids they and the scouts share); the sources a
//! scout may list and the settings' reads are `vigie-store`'s.

use std::sync::{Mutex, MutexGuard, PoisonError};

use vigie_db::Db;

pub mod batch;
pub mod chats;
pub mod fetch;
pub mod gmail;
pub mod handlers;
pub mod icons;
pub mod index;
pub mod pauses;
pub mod prefilter;
pub mod probe;
pub mod reporter;
pub mod row;
pub mod run;
pub mod scan;
pub mod schedule;
pub mod scheduler;
pub mod seed;
pub mod settings;
pub mod show;
pub mod slack;
pub mod status;
pub mod switch;
pub mod tracker;
pub mod trigger;

pub use reporter::{ScanReport, ScanReporter};
pub use tracker::{SOURCES, Source};

/// The db behind its lock; a poisoned lock still holds a usable connection.
pub(crate) fn lock(db: &Mutex<Db>) -> MutexGuard<'_, Db> {
    db.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A number as JS serializes it into a tool's arguments: whole numbers without a fraction, NaN and ±Infinity null.
pub(crate) fn js_number(n: f64) -> serde_json::Value {
    if !n.is_finite() {
        serde_json::Value::Null
    } else if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        serde_json::Value::from(vigie_channels::secrets::store::whole_seconds(n))
    } else {
        serde_json::Number::from_f64(n).map_or(serde_json::Value::Null, serde_json::Value::Number)
    }
}

/// `Number.parseFloat(text)`: the longest decimal prefix, NaN when there is none.
pub(crate) fn parse_float(text: &str) -> f64 {
    let t = vigie_core::json::js_trim(text);
    let mut best = f64::NAN;
    for (i, c) in t.char_indices() {
        if !matches!(c, '+' | '-' | '.' | 'e' | 'E') && !c.is_ascii_digit() {
            break;
        }
        if let Some(n) = t
            .get(..i + c.len_utf8())
            .and_then(|p| p.parse::<f64>().ok())
        {
            best = n;
        }
    }
    best
}
