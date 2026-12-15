//! Where a finding came from, and the messages that prove it. A finding from a channel cites
//! each message it rests on (`--from`); `panel` is the one writer with no message to cite (the user typing in the panel).
//! The janitor is not a source: its findings go in its sweep mail, never the todo list, and rows it wrote before keep
//! `janitor` as plain text. `github` is never a channel: a GitHub notification read in a mailbox is that mailbox's
//! finding.
//!
//! Also the scout sources the Inbox's source menu lists (`listed_sources`): what the scouts' own module needs a
//! `Source` for stays with it (spec §1.1, `vigie-scout`).

use std::collections::BTreeSet;

use vigie_core::Error;
use vigie_core::citation::MESSAGE_SOURCES;
use vigie_core::errors::one_of;
use vigie_core::json::repr;
use vigie_db::Db;

use crate::generation;
use crate::stored::{is_stored, stored_text};

/// The writer whose finding rests on no message: nothing to cite, so `--from` cannot apply.
pub const BARE_SOURCES: [&str; 1] = ["panel"];

/// Every value `todos.source` may hold from now on: the first `--from`'s channel, or a bare writer.
pub const SOURCES: [&str; 6] = [
    "gmail-work",
    "gmail-perso",
    "slack",
    "whatsapp",
    "imessage",
    "panel",
];

pub fn is_message_source(value: &str) -> bool {
    MESSAGE_SOURCES.contains(&value)
}

/// The scout sources, in the order Settings → Scout lists them.
pub const SCOUT_SOURCES: [&str; 5] = ["slack", "gmail-work", "gmail-perso", "whatsapp", "imessage"];

/// The settings row that holds the list of listed sources: the sources in [`SCOUT_SOURCES`] order, comma-joined, ""
/// once every one is removed. Absent, the default.
pub const LISTED_ID: &str = "scout.sources";

/// What Settings → Scout lists before anything is added or removed.
pub const DEFAULT_SOURCES: [&str; 3] = ["slack", "gmail-work", "gmail-perso"];

/// The sources switched on (`scout_scans`).
pub fn running_sources(db: &Db) -> Result<BTreeSet<String>, Error> {
    let mut stmt = db.conn().prepare("SELECT source FROM scout_scans")?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<BTreeSet<String>>>()?;
    Ok(rows)
}

/// The list as stored, else the default: what stays listed once no scout runs. A stored "" is an emptied list.
pub fn kept_sources(db: &Db) -> Result<BTreeSet<String>, Error> {
    if !is_stored(db, LISTED_ID)? {
        return Ok(DEFAULT_SOURCES.iter().map(|s| (*s).to_owned()).collect());
    }
    let stored = stored_text(db, LISTED_ID, "")?;
    if stored.is_empty() {
        return Ok(BTreeSet::new());
    }
    Ok(stored.split(',').map(str::to_owned).collect())
}

/// The sources listed: the stored list, else the default, with every running one; in [`SCOUT_SOURCES`] order.
pub fn listed_sources(db: &Db) -> Result<Vec<&'static str>, Error> {
    let kept = kept_sources(db)?;
    let running = running_sources(db)?;
    Ok(SCOUT_SOURCES
        .into_iter()
        .filter(|s| kept.contains(*s) || running.contains(*s))
        .collect())
}

/// `source` as a scout source, or the refusal naming the ones there are.
pub fn check_source(source: &str) -> Result<&'static str, Error> {
    one_of(
        source,
        &SCOUT_SOURCES,
        "unknown source",
        Some(&repr(source)),
    )
}

/// Store `sources` as the list, in [`SCOUT_SOURCES`] order. A change of the list is a source write: it bumps
/// `generation`.
pub fn store_listed<S: AsRef<str>>(db: &Db, sources: &[S], now: f64) -> Result<(), Error> {
    let joined: Vec<&str> = SCOUT_SOURCES
        .iter()
        .copied()
        .filter(|s| sources.iter().any(|given| given.as_ref() == *s))
        .collect();
    db.tx(|conn| -> Result<(), Error> {
        conn.execute(
            "INSERT INTO settings (id, value, updated_ts) VALUES (?,?,?)
             ON CONFLICT(id) DO UPDATE SET value=excluded.value, updated_ts=excluded.updated_ts",
            rusqlite::params![LISTED_ID, joined.join(","), now],
        )?;
        generation::bump(conn)?;
        Ok(())
    })
}

/// List `source`; refused when it already is. Nothing starts: its switch does.
pub fn add_source(db: &Db, source: &str, now: f64) -> Result<Vec<&'static str>, Error> {
    let checked = check_source(source)?;
    let listed = listed_sources(db)?;
    if listed.contains(&checked) {
        return Err(Error::refused(format!("{checked} is already listed")));
    }
    let mut names = listed;
    names.push(checked);
    store_listed(db, &names, now)?;
    listed_sources(db)
}

/// Take `source` off the list: refused while its scout runs (`scout_scans` row), which must be turned off first.
pub fn unlist_source(db: &Db, source: &str, now: f64) -> Result<Vec<&'static str>, Error> {
    let checked = check_source(source)?;
    let listed = listed_sources(db)?;
    if !listed.contains(&checked) {
        return Err(Error::refused(format!("{checked} is not listed")));
    }
    if running_sources(db)?.contains(checked) {
        return Err(Error::refused(format!(
            "the {checked} scout is on: turn it off first (scout disable --source {checked})"
        )));
    }
    let kept: Vec<&str> = listed.into_iter().filter(|s| *s != checked).collect();
    store_listed(db, &kept, now)?;
    listed_sources(db)
}

/// Keep `source` listed once its scout stops: a scout started for a source lists it.
pub fn keep_listed(db: &Db, source: &str, now: f64) -> Result<(), Error> {
    let mut kept = kept_sources(db)?;
    if !kept.contains(source) {
        kept.insert(source.to_owned());
        let kept: Vec<String> = kept.into_iter().collect();
        store_listed(db, &kept, now)?;
    }
    Ok(())
}
