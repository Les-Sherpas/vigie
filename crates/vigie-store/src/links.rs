//! Todos ↔ tickets (`todo_tickets`), written by `ticket.opened` and `todo link|unlink`, and the one sync that moves a
//! linked todo after its tickets. A link names a host ticket by its workspace and slug; whether it is closed is
//! what the host last said (`closed_ts`: `link_todo`'s argument, `ticket_closed`).
//!
//! A linked todo is `done` once every linked ticket is closed (`closed_ts`). The sync runs on each write
//! below and on every close; the reconcile pass (spec §3.4) calls it for a move no write made.

use std::collections::HashMap;

use rusqlite::OptionalExtension as _;
use serde::Serialize;
use vigie_core::Error;
use vigie_core::json::repr;
use vigie_db::Db;

use crate::generation;
use crate::store::{EventSource, Todo, move_todo, resolve_todo_id};

/// States a person closes a todo with; one closed by anyone but the sync stays closed.
pub const CLOSED: [&str; 4] = ["cancelled", "done", "noise", "stale"];

/// One `todo_tickets` row, as `GET /v1/links` lists it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Link {
    pub todo_id: String,
    pub workspace: String,
    pub slug: String,
    pub created_ts: f64,
    pub closed_ts: Option<f64>,
}

/// Link `id` (a todo id or old id) to ticket `slug` of `workspace`, closed at `closed_ts` when the host says so, then
/// sync. Linking twice is a no-op.
pub fn link_todo(
    db: &Db,
    id: &str,
    workspace: &str,
    slug: &str,
    closed_ts: Option<f64>,
    now: f64,
) -> Result<Todo, Error> {
    let todo = resolve_todo_id(db, id, now)?;
    db.tx(|conn| -> Result<(), Error> {
        let linked = conn.execute(
            "INSERT OR IGNORE INTO todo_tickets (todo_id, workspace, slug, created_ts, closed_ts) VALUES (?,?,?,?,?)",
            rusqlite::params![todo.id, workspace, slug, now, closed_ts],
        )?;
        if linked > 0 {
            generation::bump(conn)?;
        }
        Ok(())
    })?;
    sync_todo_links(db, now)?;
    resolve_todo_id(db, &todo.id, now)
}

/// Remove one link, then sync; a link that does not exist is refused.
pub fn unlink_todo(
    db: &Db,
    id: &str,
    workspace: &str,
    slug: &str,
    now: f64,
) -> Result<Todo, Error> {
    let todo = resolve_todo_id(db, id, now)?;
    let gone = db.tx(|conn| -> Result<usize, Error> {
        let gone = conn.execute(
            "DELETE FROM todo_tickets WHERE todo_id=? AND workspace=? AND slug=?",
            [todo.id.as_str(), workspace, slug],
        )?;
        if gone > 0 {
            generation::bump(conn)?;
        }
        Ok(gone)
    })?;
    if gone == 0 {
        return Err(Error::refused(format!(
            "todo {} is not linked to subject {}",
            todo.id,
            repr(slug)
        )));
    }
    sync_todo_links(db, now)?;
    resolve_todo_id(db, &todo.id, now)
}

/// The host closed ticket `slug` of `workspace` at `closed_ts`: every link to it says so, then sync. Answers the moves
/// the sync made.
pub fn ticket_closed(
    db: &Db,
    workspace: &str,
    slug: &str,
    closed_ts: f64,
    now: f64,
) -> Result<Vec<String>, Error> {
    db.tx(|conn| -> Result<(), Error> {
        let marked = conn.execute(
            "UPDATE todo_tickets SET closed_ts=?1 WHERE workspace=?2 AND slug=?3 AND closed_ts IS NOT ?1",
            rusqlite::params![closed_ts, workspace, slug],
        )?;
        if marked > 0 {
            generation::bump(conn)?;
        }
        Ok(())
    })?;
    sync_todo_links(db, now)
}

/// Every link, oldest first; `open` keeps those whose ticket is not closed.
pub fn list_links(db: &Db, open: bool) -> Result<Vec<Link>, Error> {
    let only_open = if open { " WHERE closed_ts IS NULL" } else { "" };
    let mut stmt = db.conn().prepare(&format!(
        "SELECT todo_id, workspace, slug, created_ts, closed_ts FROM todo_tickets{only_open}
         ORDER BY created_ts, todo_id, workspace, slug"
    ))?;
    let links = stmt
        .query_map([], |r| {
            Ok(Link {
                todo_id: r.get(0)?,
                workspace: r.get(1)?,
                slug: r.get(2)?,
                created_ts: r.get(3)?,
                closed_ts: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(links)
}

/// The newest journal line of a todo (only the sync's with `sync`): its state and who wrote it.
fn last_event(db: &Db, id: &str, sync: bool) -> Result<Option<(String, String)>, Error> {
    let only_sync = if sync { " AND source='sync'" } else { "" };
    Ok(db
        .conn()
        .query_row(
            &format!(
                "SELECT state, source FROM todo_events WHERE todo_id=?{only_sync}
                 ORDER BY ts DESC, id DESC LIMIT 1"
            ),
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// The state a todo had before the sync's latest run of moves: its newest journal line not written by the sync.
fn state_before_sync(db: &Db, id: &str) -> Result<Option<String>, Error> {
    Ok(db
        .conn()
        .query_row(
            "SELECT state FROM todo_events WHERE todo_id=? AND source!='sync'
             ORDER BY ts DESC, id DESC LIMIT 1",
            [id],
            |r| r.get(0),
        )
        .optional()?)
}

/// A linked todo follows its tickets: `in_progress` while any is open, `done` once all are closed. The sync writes only
/// when what the tickets say differs from what it last wrote, so a person's move after it stands until a ticket
/// moves; a todo closed by anyone but the sync is never reopened. A todo the sync left `in_progress` whose last link
/// went returns to `ask`, `error` or `new`, whichever it was before the sync moved it. Returns `<id> → <state>` per move.
pub fn sync_todo_links(db: &Db, now: f64) -> Result<Vec<String>, Error> {
    // Per todo: whether each linked ticket is closed.
    let mut tickets: HashMap<String, Vec<bool>> = HashMap::new();
    {
        let mut stmt = db
            .conn()
            .prepare("SELECT todo_id, closed_ts IS NOT NULL FROM todo_tickets")?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))? {
            let (todo_id, closed) = row?;
            tickets.entry(todo_id).or_default().push(closed);
        }
    }
    let todos: Vec<(String, String, String)> = {
        let mut stmt = db.conn().prepare("SELECT id, state, note FROM todos")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?
    };
    let mut moved = Vec::new();
    for (id, state, note) in todos {
        let by_sync = last_event(db, &id, false)?.is_some_and(|(_, source)| source == "sync");
        let want = match tickets.get(&id) {
            None if state == "in_progress" && by_sync => {
                match state_before_sync(db, &id)?.as_deref() {
                    Some("in_progress") => None,
                    Some(before @ ("ask" | "error")) => Some(before.to_owned()),
                    _ => Some("new".to_owned()),
                }
            }
            None => None,
            Some(_) if CLOSED.contains(&state.as_str()) && !by_sync => None,
            Some(linked) => {
                let say = if linked.iter().all(|closed| *closed) {
                    "done"
                } else {
                    "in_progress"
                };
                let said = last_event(db, &id, true)?.map(|(state, _)| state);
                (said.as_deref() != Some(say)).then(|| say.to_owned())
            }
        };
        if let Some(want) = want {
            move_todo(db, &id, &want, &note, EventSource::Sync, now)?;
            moved.push(format!("{id} → {want}"));
        }
    }
    Ok(moved)
}
