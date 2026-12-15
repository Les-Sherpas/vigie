//! `vigie todo reset`, which starts the todo list and the named channels over from an instant,
//! for a scan that re-reads recent days with provenance. The backup is written before anything is deleted, and the
//! deletes and the cursor moves are one transaction, so an interrupted reset leaves the db as it was.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use serde_json::{Map, Value, json};
use vigie_core::Error;
use vigie_core::json::stringify;
use vigie_db::Db;

use vigie_core::citation::MESSAGE_SOURCES;
use vigie_core::pyfloat::py_float_repr;

use crate::generation;

/// What a reset is asked to do: the instant the channels resume from (epoch seconds), and the channels it starts over.
#[derive(Clone, Debug, PartialEq)]
pub struct ResetPlan {
    pub since: f64,
    pub channels: Vec<String>,
}

fn check_plan(plan: &ResetPlan) -> Result<(), Error> {
    if !plan.since.is_finite() || plan.since <= 0.0 {
        return Err(Error::refused("--since must be an instant (ISO 8601)"));
    }
    if plan.channels.is_empty() {
        return Err(Error::refused(format!(
            "--channels needs at least one of {}",
            MESSAGE_SOURCES.join(", ")
        )));
    }
    for channel in &plan.channels {
        if !MESSAGE_SOURCES.contains(&channel.as_str()) {
            return Err(Error::refused(format!(
                "--channels: {} is not one of {}",
                stringify(&Value::String(channel.clone())),
                MESSAGE_SOURCES.join(", ")
            )));
        }
    }
    Ok(())
}

/// The scope a source's cursor has when it keeps one for the whole source.
pub const SOURCE_SCOPE: &str = "all";

/// `str(float)`: the tracker stores cursors as this text and compares them numerically.
fn cursor_of(epoch: f64) -> String {
    py_float_repr(epoch)
}

fn count_of(db: &Db, sql: &str) -> Result<i64, Error> {
    Ok(db.conn().query_row(sql, [], |r| r.get(0))?)
}

/// The scopes a rewind of `source` moves: its own, else the source-wide one.
pub fn rewind_scopes(conn: &rusqlite::Connection, source: &str) -> Result<Vec<String>, Error> {
    let scopes = conn
        .prepare("SELECT scope FROM scout_cursors WHERE source=? ORDER BY scope")?
        .query_map([source], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(if scopes.is_empty() {
        vec![SOURCE_SCOPE.to_owned()]
    } else {
        scopes
    })
}

/// Start `sources` over from `cursor`: forget what they judged and move each [`rewind_scopes`] scope there. One step
/// of the caller's transaction.
pub fn rewind_sources(
    conn: &rusqlite::Connection,
    sources: &[String],
    cursor: &str,
    now: f64,
) -> Result<(), Error> {
    for source in sources {
        conn.execute("DELETE FROM scout_seen WHERE source=?", [source.as_str()])?;
        for scope in rewind_scopes(conn, source)? {
            conn.execute(
                "INSERT INTO scout_cursors (source, scope, cursor, updated_ts) VALUES (?,?,?,?)
                 ON CONFLICT(source, scope) DO UPDATE SET cursor=excluded.cursor, updated_ts=excluded.updated_ts",
                rusqlite::params![source, scope, cursor, now],
            )?;
        }
    }
    Ok(())
}

/// What the plan would delete, and the cursor each channel's scopes would hold afterwards:
/// `{todos, events, sources, seen, cursors}`, the maps in plan order.
pub fn reset_counts(db: &Db, plan: &ResetPlan) -> Result<Value, Error> {
    check_plan(plan)?;
    let cursor = cursor_of(plan.since);
    let mut seen = Map::new();
    let mut cursors = Map::new();
    for channel in &plan.channels {
        let held = db.conn().query_row(
            "SELECT count(*) FROM scout_seen WHERE source=?",
            [channel.as_str()],
            |r| r.get::<_, i64>(0),
        )?;
        seen.insert(channel.clone(), json!(held));
        let per_scope: Map<String, Value> = rewind_scopes(db.conn(), channel)?
            .into_iter()
            .map(|scope| (scope, json!(cursor)))
            .collect();
        cursors.insert(channel.clone(), Value::Object(per_scope));
    }
    Ok(json!({
        "todos": count_of(db, "SELECT count(*) FROM todos")?,
        "events": count_of(db, "SELECT count(*) FROM todo_events")?,
        "sources": count_of(db, "SELECT count(*) FROM todo_sources")?,
        "seen": Value::Object(seen),
        "cursors": Value::Object(cursors),
    }))
}

/// The first free `<db>.backup`, then `-2`, `-3`: a reset never overwrites an earlier backup.
pub fn backup_path(db: &Path) -> std::path::PathBuf {
    let base = db.display().to_string();
    let mut n = 1_u32;
    loop {
        let candidate = if n == 1 {
            format!("{base}.backup")
        } else {
            format!("{base}.backup-{n}")
        };
        let path = std::path::PathBuf::from(candidate);
        if !path.exists() {
            return path;
        }
        n += 1;
    }
}

/// `VACUUM INTO` `target`, a consistent snapshot (WAL included) as private as the db: SQLite writes it inside a fresh
/// 0700 directory beside `target`, it is made 0600 there, then linked into place, which refuses to overwrite.
pub fn vacuum_into_private(db: &Db, target: &Path) -> Result<(), Error> {
    let parent = match target.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let staging = tempfile::Builder::new()
        .prefix(".vacuum.")
        .tempdir_in(parent)?;
    let staged = staging.path().join("copy.db");
    db.conn()
        .execute("VACUUM INTO ?", [staged.display().to_string()])?;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))?;
    std::fs::hard_link(&staged, target)?;
    Ok(())
}

/// Delete every todo with its events, cited messages, follow-ups and reply drafts, clear the channels' `scout_seen`,
/// and set their cursors to `since`. `apply` false counts only (`{backup: null, counts}`); true backs the db up first
/// (`{backup: <path>, counts}`).
pub fn reset_todos(db: &Db, plan: &ResetPlan, now: f64, apply: bool) -> Result<Value, Error> {
    let counts = reset_counts(db, plan)?;
    if !apply {
        return Ok(json!({"backup": null, "counts": counts}));
    }
    let path = backup_path(db.path());
    let backup = path.display().to_string();
    vacuum_into_private(db, &path)?;
    let cursor = cursor_of(plan.since);
    db.tx(|conn| -> Result<(), Error> {
        conn.execute("DELETE FROM todo_sources", [])?;
        conn.execute("DELETE FROM todo_events", [])?;
        conn.execute("DELETE FROM todo_followups", [])?;
        conn.execute("DELETE FROM todos", [])?;
        rewind_sources(conn, &plan.channels, &cursor, now)?;
        generation::bump(conn)?;
        Ok(())
    })?;
    Ok(json!({"backup": backup, "counts": counts}))
}
