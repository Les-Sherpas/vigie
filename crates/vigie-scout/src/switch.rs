//! A scout is a source switched on: its `scout_scans` row and its `scout-scan:<source>` schedule row. `scout enable`
//! writes both, `scout disable` drops both and keeps the source's cursors and judged ids, `scout remove` disables first
//! and takes the source off the list. No session, home, brief or identity.

use serde::Serialize;
use vigie_core::Error;
use vigie_db::Db;
use vigie_store::sources::{keep_listed, listed_sources, store_listed};

use super::index::rm as rm_schedule;
use super::row::find_row;
use super::schedule::{scan_cron, scan_seed};
use super::seed::ensure_row;
use super::tracker::{Source, check_source, find_scout};

/// What `scout enable` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Enabled {
    pub source: Source,
    pub cron: String,
    pub schedule: String,
    /// The source was on already: its row and its schedule are left as they are.
    pub already: bool,
}

/// Turn `source` on: its row, and its schedule row on the source's default crontab unless one stands (edited or
/// disabled, it is kept). The source is listed from then on.
pub fn enable_source(db: &Db, source: &str, now: f64) -> Result<Enabled, Error> {
    let checked = check_source(source)?;
    let name = checked.name();
    let seed = scan_seed(name)?;
    let inserted = db.conn().execute(
        "INSERT OR IGNORE INTO scout_scans (source, created_ts) VALUES (?, ?)",
        rusqlite::params![name, now],
    )?;
    keep_listed(db, name, now)?;
    ensure_row(db, &seed, now)?;
    Ok(Enabled {
        source: checked,
        cron: seed.name,
        schedule: seed.schedule,
        already: inserted == 0,
    })
}

/// What `scout disable` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Disabled {
    pub source: Source,
    pub was_on: bool,
    pub cron_removed: bool,
}

/// Turn `source` off: its row and its schedule row go; its cursors and judged ids stay, so turning it on again resumes
/// where it stopped. It stays listed (only `remove` takes it off), even a source listed only because it was on. A scan
/// in flight still ends (`tracker::scan_end` tolerates the missing row).
pub fn disable_source(db: &Db, source: &str, now: f64) -> Result<Disabled, Error> {
    let checked = check_source(source)?;
    if find_scout(db, checked.name())?.is_some() {
        keep_listed(db, checked.name(), now)?;
    }
    let was_on = db
        .conn()
        .execute("DELETE FROM scout_scans WHERE source=?", [checked.name()])?
        > 0;
    let cron = scan_cron(checked.name());
    let cron_removed = find_row(db, &cron)?.is_some();
    if cron_removed {
        rm_schedule(db, &cron)?;
    }
    Ok(Disabled {
        source: checked,
        was_on,
        cron_removed,
    })
}

/// What `scout remove` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Removed {
    pub listed: Vec<Source>,
    pub disabled: bool,
}

/// Take `source` off the list; it is turned off first. Refused when it is not listed.
pub fn remove_source(db: &Db, source: &str, now: f64) -> Result<Removed, Error> {
    let checked = check_source(source)?;
    let listed = listed_sources(db)?;
    if !listed.contains(&checked.name()) {
        return Err(Error::refused(format!("{checked} is not listed")));
    }
    let disabled = disable_source(db, checked.name(), now)?.was_on;
    let rest: Vec<&str> = listed
        .iter()
        .copied()
        .filter(|l| *l != checked.name())
        .collect();
    store_listed(db, &rest, now)?;
    Ok(Removed {
        listed: listed_sources(db)?
            .into_iter()
            .filter_map(Source::parse)
            .collect(),
        disabled,
    })
}
