//! The integrity half of the dry run's checks (spec §6.2): SQLite's own foreign-key and integrity checks, every
//! follow-up pointing at a to-do, and the id counter at or past the largest id in use.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension as _};
use vigie_core::Error;
use vigie_core::ids::decode;

use crate::report::Check;

fn check(name: &str, ok: bool, detail: impl Into<String>) -> Check {
    Check {
        check: name.to_owned(),
        ok,
        detail: detail.into(),
    }
}

/// `PRAGMA foreign_key_check`: how many dangling references, per table.
fn foreign_keys(conn: &Connection) -> Result<Check, Error> {
    let mut stmt = conn.prepare("PRAGMA foreign_key_check")?;
    let mut per_table: BTreeMap<String, i64> = BTreeMap::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        *per_table.entry(row.get::<_, String>(0)?).or_default() += 1;
    }
    if per_table.is_empty() {
        return Ok(check("foreign_key_check", true, "0 dangling"));
    }
    let dangling: Vec<String> = per_table
        .iter()
        .map(|(table, n)| format!("{table} {n}"))
        .collect();
    Ok(check("foreign_key_check", false, dangling.join(", ")))
}

/// `PRAGMA integrity_check`: `ok`, or how many problems it names (never what they say).
fn integrity(conn: &Connection) -> Result<Check, Error> {
    let mut stmt = conn.prepare("PRAGMA integrity_check")?;
    let lines = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let ok = lines.len() == 1 && lines.first().is_some_and(|line| line == "ok");
    let detail = if ok {
        "ok".to_owned()
    } else {
        format!("{} problem(s)", lines.len())
    };
    Ok(check("integrity_check", ok, detail))
}

/// Every follow-up's `todo_id` is a to-do.
fn followups(conn: &Connection) -> Result<Check, Error> {
    let orphans: i64 = conn.query_row(
        "SELECT count(*) FROM todo_followups f
         WHERE NOT EXISTS (SELECT 1 FROM todos t WHERE t.id = f.todo_id)",
        [],
        |row| row.get(0),
    )?;
    Ok(check(
        "followups_have_a_todo",
        orphans == 0,
        format!("{orphans} without a to-do"),
    ))
}

/// `id_seq.last` is at or past the largest decoded id among the to-dos.
fn id_seq(conn: &Connection) -> Result<Check, Error> {
    let last: i64 = conn
        .query_row("SELECT last FROM id_seq WHERE one = 1", [], |row| {
            row.get(0)
        })
        .optional()?
        .unwrap_or(0);
    let mut stmt = conn.prepare("SELECT id FROM todos")?;
    let largest = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .filter_map(|id| decode(id))
        .max()
        .unwrap_or(0);
    Ok(check(
        "id_seq",
        u64::try_from(last).is_ok_and(|last| last >= largest),
        format!("last {last}, largest id {largest}"),
    ))
}

/// The four checks, in the order a report lists them.
pub fn run(conn: &Connection) -> Result<Vec<Check>, Error> {
    Ok(vec![
        foreign_keys(conn)?,
        integrity(conn)?,
        followups(conn)?,
        id_seq(conn)?,
    ])
}
