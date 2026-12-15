//! The scouts' tracker: one row per enabled source in `scout_scans`, one high-water cursor per (source,
//! scope), and the ids already judged. A cursor advances only through [`ack`], after the scan has judged the batch, so
//! an interrupted scan re-reads it and [`unseen`] drops what was already judged.
//!
//! The verbs that drove it by hand (`scout cursor|unseen|ack|scan-start|scan-end`) are cut: vigied's stateless
//! scan (`scan`) is its only writer.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use rusqlite::OptionalExtension as _;
use serde::Serialize;
use vigie_channels::BoxFuture;
use vigie_core::Error;
use vigie_core::citation::citation;
use vigie_core::errors::one_of;
use vigie_core::iso::iso;
use vigie_core::json::repr;
use vigie_core::pyfloat::float_or_null;
use vigie_db::Db;
use vigie_store::stored::stored_int;

pub use vigie_store::reset::{SOURCE_SCOPE, rewind_scopes, rewind_sources};

use super::lock;
use crate::pauses::paused;
use crate::settings::{BACKFILL_DAYS, BACKFILL_DAYS_SETTING};

/// One scout per source, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Source {
    Slack,
    GmailWork,
    GmailPerso,
    Whatsapp,
    Imessage,
}

impl Source {
    pub const ALL: [Source; 5] = [
        Source::Slack,
        Source::GmailWork,
        Source::GmailPerso,
        Source::Whatsapp,
        Source::Imessage,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Source::Slack => "slack",
            Source::GmailWork => "gmail-work",
            Source::GmailPerso => "gmail-perso",
            Source::Whatsapp => "whatsapp",
            Source::Imessage => "imessage",
        }
    }

    pub fn parse(value: &str) -> Option<Source> {
        Source::ALL.into_iter().find(|s| s.name() == value)
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl Serialize for Source {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.name())
    }
}

/// The sources' names, in [`Source::ALL`] order.
pub const SOURCES: [&str; 5] = vigie_store::sources::SCOUT_SOURCES;

/// `oneOf(source, SOURCES, "unknown source", repr(source))`.
pub fn check_source(source: &str) -> Result<Source, Error> {
    let known = one_of(source, &SOURCES, "unknown source", Some(&repr(source)))?;
    Source::parse(known).ok_or_else(|| Error::internal(format!("no source {known}")))
}

/// One enabled source's row in `scout_scans`: when it was turned on, and its last scan's start and end.
#[derive(Debug, Clone, PartialEq)]
pub struct Scout {
    pub source: String,
    pub created_ts: f64,
    pub scan_start_ts: Option<f64>,
    pub scan_end_ts: Option<f64>,
}

/// The source's row; none while the source is off.
pub fn find_scout(db: &Db, source: &str) -> Result<Option<Scout>, Error> {
    Ok(db
        .conn()
        .query_row(
            "SELECT source, created_ts, scan_start_ts, scan_end_ts FROM scout_scans WHERE source=?",
            [source],
            |r| {
                Ok(Scout {
                    source: r.get(0)?,
                    created_ts: r.get(1)?,
                    scan_start_ts: r.get(2)?,
                    scan_end_ts: r.get(3)?,
                })
            },
        )
        .optional()?)
}

/// The source's row; an off source is refused, with the verb that turns it on.
pub fn read_scout(db: &Db, source: &str) -> Result<Scout, Error> {
    find_scout(db, source)?.ok_or_else(|| {
        Error::refused(format!(
            "source {source} is off: `vigie scout enable --source {source}` turns it on"
        ))
    })
}

/// A source's cursors; `first` is true before its first ack (then a scan backfills `scout.backfill-days`).
#[derive(Debug, Clone, PartialEq)]
pub struct Cursors {
    pub source: Source,
    pub first: bool,
    /// The cursor of a scope never acked: now − [`backfill_seconds`].
    pub default: f64,
    pub cursors: BTreeMap<String, String>,
}

/// The window a scope never acked reads, in seconds: `scout.backfill-days`, else [`BACKFILL_DAYS`].
/// It only says where a source with no cursor starts; a source that has one keeps it, whatever this reads now.
pub fn backfill_seconds(db: &Db) -> Result<f64, Error> {
    let days = stored_int(db, BACKFILL_DAYS_SETTING, BACKFILL_DAYS)?;
    Ok(day_seconds(days))
}

/// `days` days in seconds.
#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "a day count: far below 2^53"
)]
fn day_seconds(days: i64) -> f64 {
    days as f64 * 86_400.0
}

/// `{scope: cursor}` for a source. Each source's own cursor format is the fetcher's business.
pub fn cursors(db: &Db, source: Source, now: f64) -> Result<Cursors, Error> {
    let mut stmt = db
        .conn()
        .prepare("SELECT scope, cursor FROM scout_cursors WHERE source=?")?;
    let rows = stmt
        .query_map([source.name()], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
    Ok(Cursors {
        source,
        first: rows.is_empty(),
        default: now - backfill_seconds(db)?,
        cursors: rows.into_iter().collect(),
    })
}

/// The ids not judged yet, input order kept.
pub fn unseen(db: &Db, source: Source, ids: &[String]) -> Result<Vec<String>, Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let marks = vec!["?"; ids.len()].join(",");
    let mut stmt = db.conn().prepare(&format!(
        "SELECT msg_id FROM scout_seen WHERE source=? AND msg_id IN ({marks})"
    ))?;
    let params: Vec<&str> = [source.name()]
        .into_iter()
        .chain(ids.iter().map(String::as_str))
        .collect();
    let seen = stmt
        .query_map(rusqlite::params_from_iter(params), |r| {
            r.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<std::collections::HashSet<String>>>()?;
    Ok(ids
        .iter()
        .filter(|id| !seen.contains(*id))
        .cloned()
        .collect())
}

/// What `ack` recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AckResult {
    pub source: Source,
    pub seen: usize,
    pub cursors: BTreeMap<String, String>,
}

/// Record a judged batch: its ids as seen, then its cursors, in one transaction: both or neither. A cursor never moves
/// backwards when it is numeric.
pub fn ack(
    db: &Db,
    source: Source,
    ids: &[String],
    curs: &BTreeMap<String, String>,
    now: f64,
) -> Result<AckResult, Error> {
    db.tx(|conn| -> Result<(), Error> {
        for id in ids {
            conn.execute(
                "INSERT OR IGNORE INTO scout_seen (source, msg_id, seen_ts) VALUES (?,?,?)",
                rusqlite::params![source.name(), id, now],
            )?;
        }
        for (scope, cursor) in curs {
            upsert_cursor(conn, source, scope, cursor, now)?;
        }
        Ok(())
    })?;
    Ok(AckResult {
        source,
        seen: ids.len(),
        cursors: curs.clone(),
    })
}

/// Write one cursor, unless both it and the stored one are numeric and it would move backwards.
fn upsert_cursor(
    conn: &rusqlite::Connection,
    source: Source,
    scope: &str,
    cursor: &str,
    now: f64,
) -> Result<(), Error> {
    let old: Option<String> = conn
        .query_row(
            "SELECT cursor FROM scout_cursors WHERE source=? AND scope=?",
            [source.name(), scope],
            |r| r.get(0),
        )
        .optional()?;
    let before = float_or_null(old.as_deref());
    let next = float_or_null(Some(cursor));
    if let (Some(before), Some(next)) = (before, next)
        && next < before
    {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO scout_cursors (source, scope, cursor, updated_ts) VALUES (?,?,?,?)
         ON CONFLICT(source, scope) DO UPDATE SET cursor=excluded.cursor,
           updated_ts=excluded.updated_ts",
        rusqlite::params![source.name(), scope, cursor, now],
    )?;
    Ok(())
}

/// Record a scan's start only if none is in progress: no start after the last end, or one older than `stuck_before`.
/// One statement, so of two firings that both passed a read of the row, one claims it and the other is told no.
pub fn claim_scan(db: &Db, source: &str, now: f64, stuck_before: f64) -> Result<bool, Error> {
    let changed = db.conn().execute(
        "UPDATE scout_scans SET scan_start_ts=? WHERE source=?
           AND (scan_start_ts IS NULL OR scan_start_ts <= COALESCE(scan_end_ts, 0) OR scan_start_ts < ?)",
        rusqlite::params![now, source, stuck_before],
    )?;
    Ok(changed == 1)
}

/// At boot, before any consumer runs: close every scan still open. A scan runs only as a task of the vigied that
/// claimed it, so one left open died with the previous vigied; left open it would make `scout.scan` skip its
/// source as "in progress" for hours. Answers the source of each scan closed.
pub fn close_open_scans(db: &Db, now: f64) -> Result<Vec<String>, Error> {
    let mut stmt = db.conn().prepare(
        "UPDATE scout_scans SET scan_end_ts=?
          WHERE scan_start_ts IS NOT NULL AND scan_start_ts > COALESCE(scan_end_ts, 0)
          RETURNING source",
    )?;
    let mut closed = stmt
        .query_map([now], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    closed.sort();
    Ok(closed)
}

/// One push to the phone: its title and message in, what the push answered out (`sent`, `off`, …).
pub type Push = Arc<dyn Fn(String, String) -> BoxFuture<'static, Option<String>> + Send + Sync>;

/// What closing a scan did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScanEnd {
    pub scan_end: Option<String>,
    pub todos: Vec<String>,
    pub pushed: Option<String>,
}

/// Close a scan: push the titles of the findings this scan added as todos from its source to the phone, then record
/// the end (which the overlap guard reads). A todo is the source's when its `source` is the source's name, or a
/// citation of one of its messages (`<source>:<id> …`, as a scan's findings are recorded). A scan that added nothing
/// new pushes nothing.
pub async fn scan_end(
    db: &Mutex<Db>,
    source: &str,
    now: f64,
    push: &Push,
) -> Result<ScanEnd, Error> {
    let (fresh, held) = {
        let db = lock(db);
        // A source turned off mid-scan has no row left to end, nor a start to tell its findings by: it pushes nothing.
        let Some(scout) = find_scout(&db, source)? else {
            tracing::info!(
                "scout.scan {source}: the source was turned off mid-scan, nothing pushed"
            );
            return Ok(ScanEnd {
                scan_end: None,
                todos: Vec::new(),
                pushed: None,
            });
        };
        let fresh = fresh_todos(&db, source, scout.scan_start_ts.unwrap_or(0.0))?;
        db.tx(|conn| {
            conn.execute(
                "UPDATE scout_scans SET scan_end_ts=? WHERE source=?",
                rusqlite::params![now, source],
            )
        })?;
        (fresh, paused(&db)?)
    };
    let mut pushed = None;
    // A scan that was running when the scouts were paused still records its end, but nothing reaches the phone.
    if !fresh.is_empty() && held.is_none() {
        let lines: Vec<String> = fresh
            .iter()
            .map(|(id, title)| format!("T{id} {title}"))
            .collect();
        pushed = push(
            format!("scout: {} finding(s)", fresh.len()),
            lines.join("\n"),
        )
        .await?;
    }
    Ok(ScanEnd {
        scan_end: iso(Some(now)),
        todos: fresh.into_iter().map(|(id, _)| id).collect(),
        pushed,
    })
}

/// The todos created since `started` that are `source`'s: named after it, or citing one of its messages. Each as
/// `(id, title)`, oldest first.
fn fresh_todos(db: &Db, source: &str, started: f64) -> Result<Vec<(String, String)>, Error> {
    let mut stmt = db
        .conn()
        .prepare("SELECT id, title, source FROM todos WHERE created_ts>=? ORDER BY id")?;
    let rows = stmt
        .query_map(rusqlite::params![started], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter(|(_, _, cited)| {
            cited == source || citation(cited).is_some_and(|(channel, _)| channel == source)
        })
        .map(|(id, title, _)| (id, title))
        .collect())
}
