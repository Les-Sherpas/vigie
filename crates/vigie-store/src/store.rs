//! The scout's triage list, findings the panel shows the user and they work from. Rows are never
//! deleted; each state change appends to `todo_events`. Every write bumps `generation` in its own transaction.

use std::collections::{BTreeMap, HashMap};

use rusqlite::types::Value;
use rusqlite::{OptionalExtension as _, params_from_iter};
use serde::Serialize;
use vigie_core::Error;
use vigie_core::citation::{MESSAGE_SOURCES, provenance};
use vigie_core::json::{js_trim, repr};
use vigie_core::levels::Level;
use vigie_db::Db;
use vigie_db::ids::{IdTable, next_id, require_id};

use crate::followups::{self, Origin};
use crate::generation;
use crate::outbox;
use crate::query;
use crate::sources::{BARE_SOURCES, is_message_source};
use crate::title::derived_titles;

pub const TODO_STATES: [&str; 9] = [
    "new",
    "postponed",
    "in_progress",
    "done",
    "stale",
    "ask",
    "error",
    "cancelled",
    "noise",
];

/// What `set-state` may set: `new` (back to not started) besides `add` and `undo`, `postponed` only from `postpone`.
/// `noise` closes a todo the scout should never have proposed: never something to do, which `scout prefilter-report`
/// counts per source.
pub const SET_STATES: [&str; 8] = [
    "done",
    "stale",
    "cancelled",
    "noise",
    "in_progress",
    "ask",
    "error",
    "new",
];

pub const POSTPONE_WINDOWS: [&str; 5] = ["1h", "1d", "1w", "1m", "forever"];

pub const TITLE_MAX: usize = 60;

/// Who journalled a move: the link sync (`links.rs`), or anyone else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventSource {
    Main,
    Sync,
}

impl EventSource {
    pub fn as_str(self) -> &'static str {
        match self {
            EventSource::Main => "main",
            EventSource::Sync => "sync",
        }
    }
}

/// One message a todo rests on: the channel it came from, and what that channel can name of it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TodoSource {
    pub channel: String,
    pub msg_id: String,
    pub permalink: Option<String>,
    pub sender: Option<String>,
    pub msg_ts: Option<f64>,
    /// The `WhatsApp` JID or `iMessage` chat id the message is in: where a reply goes. None elsewhere, or unknown.
    pub chat: Option<String>,
}

/// What `list --json` carries, and nothing else: the panel reads only this shape.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Todo {
    pub id: String,
    /// One line, at most `TITLE_MAX` characters: what the folded panel row draws.
    pub title: String,
    pub text: String,
    pub source: String,
    /// The messages it rests on, in the order they were cited; empty for a bare writer.
    pub sources: Vec<TodoSource>,
    /// The slugs of the tickets it is linked to in one workspace, oldest link first: empty until [`Todo::viewed_by`]
    /// names the workspace looking (`tickets` holds every link, whatever its workspace).
    pub subjects: Vec<String>,
    /// The tickets it is linked to (`todo_tickets`), oldest link first: their state drives this one's.
    pub tickets: Vec<TodoTicket>,
    pub state: String,
    /// The user's criticity level: set by the main session, `NONE` for a row from before the gate.
    pub level: String,
    pub postponed_until: Option<f64>,
    pub note: String,
    /// The session bound to the pane that recorded it; none when no binding was there to ask.
    pub recorded_by: Option<String>,
    pub created_ts: f64,
    /// When the row last moved to another state. Not `updated_ts`: a rename bumps that and journals an event in the
    /// same state, so this is the newest event whose state differs from the one before it.
    pub state_ts: f64,
    /// When the user last opened it in their panel; none until they have.
    pub seen_ts: Option<f64>,
    /// The channel it came from (`vigie_core::citation::provenance`): its first cited message's, a scan finding's
    /// cited channel, else its source as written.
    pub channel: String,
    /// When the message it rests on was sent, the earliest of them; none when no citation says.
    pub cited_ts: Option<f64>,
    /// What the user has to do about it (`query::Band`): `needs`, `hand`, `later` or `closed`.
    pub band: String,
    /// Never opened in their panel, or back on them (`ask`/`error`) since they last did.
    pub unseen: bool,
    /// Whom the user's commitment to it came from: `asked` (they accepted the sender's ask) or `made` (they wrote they would do
    /// it); none when they did not commit to it. Kept whatever its state becomes.
    pub commitment: Option<String>,
    /// When the commitment is due, stated or implied by its message; none without one.
    pub due_ts: Option<f64>,
}

/// One link of a todo to a host ticket: its workspace and slug, and whether the host last said it closed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TodoTicket {
    pub workspace: String,
    pub slug: String,
    pub closed: bool,
}

impl Todo {
    /// The todo as `workspace`'s reader sees it: `subjects` holds the slugs of the tickets linked in that workspace.
    #[must_use]
    pub fn viewed_by(mut self, workspace: &str) -> Todo {
        self.subjects = self
            .tickets
            .iter()
            .filter(|t| t.workspace == workspace)
            .map(|t| t.slug.clone())
            .collect();
        self
    }
}

/// The note a todo the user committed to carries when it goes in progress; undo reads it to take the flag back.
pub const COMMIT_NOTE: &str = "committed";

/// `1m` is 30 days; `forever` is the null window, not a duration.
fn window_seconds(window: &str) -> Option<f64> {
    match window {
        "1h" => Some(3600.0),
        "1d" => Some(86_400.0),
        "1w" => Some(604_800.0),
        "1m" => Some(30.0 * 86_400.0),
        _ => None,
    }
}

/// A row as the query's select reads it, before its sources and links are attached: the row's columns, its band and
/// its unseen flag.
#[derive(Clone, Debug)]
pub(crate) struct TodoRow {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) text: String,
    pub(crate) source: String,
    pub(crate) state: String,
    pub(crate) level: String,
    pub(crate) postponed_until: Option<f64>,
    pub(crate) note: String,
    pub(crate) recorded_by: Option<String>,
    pub(crate) created_ts: f64,
    pub(crate) state_ts: f64,
    pub(crate) seen_ts: Option<f64>,
    pub(crate) channel: String,
    pub(crate) cited_ts: Option<f64>,
    pub(crate) band: String,
    pub(crate) unseen: bool,
    pub(crate) commitment: Option<String>,
    pub(crate) due_ts: Option<f64>,
}

fn todo_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TodoRow> {
    Ok(TodoRow {
        id: r.get("id")?,
        title: r.get("title")?,
        text: r.get("text")?,
        source: r.get("source")?,
        state: r.get("state")?,
        level: r.get("level")?,
        postponed_until: r.get("postponed_until")?,
        note: r.get("note")?,
        recorded_by: r.get("recorded_by")?,
        created_ts: r.get("created_ts")?,
        state_ts: r.get("state_ts")?,
        seen_ts: r.get("seen_ts")?,
        channel: r.get("channel")?,
        cited_ts: r.get("cited_ts")?,
        band: r.get("band")?,
        unseen: r.get("unseen")?,
        commitment: r.get("commitment")?,
        due_ts: r.get("due_ts")?,
    })
}

fn todo_of(r: TodoRow) -> Todo {
    Todo {
        id: r.id,
        title: r.title,
        text: r.text,
        source: r.source,
        sources: Vec::new(),
        subjects: Vec::new(),
        tickets: Vec::new(),
        state: r.state,
        level: r.level,
        postponed_until: r.postponed_until,
        note: r.note,
        recorded_by: r.recorded_by,
        created_ts: r.created_ts,
        state_ts: r.state_ts,
        seen_ts: r.seen_ts,
        channel: r.channel,
        cited_ts: r.cited_ts,
        band: r.band,
        unseen: r.unseen,
        commitment: r.commitment,
        due_ts: r.due_ts,
    }
}

/// Every ticket the todos are linked to, grouped by todo, oldest link first.
fn links_of(db: &Db) -> Result<HashMap<String, Vec<TodoTicket>>, Error> {
    let mut stmt = db.conn().prepare(
        "SELECT todo_id, workspace, slug, closed_ts IS NOT NULL FROM todo_tickets ORDER BY created_ts, workspace, slug",
    )?;
    let mut grouped: HashMap<String, Vec<TodoTicket>> = HashMap::new();
    for row in stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            TodoTicket {
                workspace: r.get(1)?,
                slug: r.get(2)?,
                closed: r.get(3)?,
            },
        ))
    })? {
        let (todo_id, ticket) = row?;
        grouped.entry(todo_id).or_default().push(ticket);
    }
    Ok(grouped)
}

/// Every cited message of the todos, grouped by todo, in the order it was cited (`rowid`).
fn sources_of(db: &Db) -> Result<HashMap<String, Vec<TodoSource>>, Error> {
    let mut stmt = db.conn().prepare(
        "SELECT todo_id, channel, msg_id, permalink, sender, msg_ts, chat FROM todo_sources ORDER BY rowid",
    )?;
    let mut grouped: HashMap<String, Vec<TodoSource>> = HashMap::new();
    for row in stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            TodoSource {
                channel: r.get(1)?,
                msg_id: r.get(2)?,
                permalink: r.get(3)?,
                sender: r.get(4)?,
                msg_ts: r.get(5)?,
                chat: r.get(6)?,
            },
        ))
    })? {
        let (todo_id, one) = row?;
        grouped.entry(todo_id).or_default().push(one);
    }
    Ok(grouped)
}

/// The rows as `Todo`s; a row stored with an empty title reads as the title its text derives (`derived_titles`).
pub(crate) fn todos_of(db: &Db, rows: Vec<TodoRow>) -> Result<Vec<Todo>, Error> {
    let mut sources = sources_of(db)?;
    let mut links = links_of(db)?;
    let untitled: Vec<(String, String)> = rows
        .iter()
        .filter(|row| row.title.is_empty())
        .map(|row| (row.id.clone(), row.text.clone()))
        .collect();
    let derived = if untitled.is_empty() {
        BTreeMap::new()
    } else {
        derived_titles(db, &untitled)?
    };
    Ok(rows
        .into_iter()
        .map(|mut row| {
            if row.title.is_empty() {
                row.title = derived.get(&row.id).cloned().unwrap_or_default();
            }
            let mut todo = todo_of(row);
            todo.sources = sources.remove(&todo.id).unwrap_or_default();
            todo.tickets = links.remove(&todo.id).unwrap_or_default();
            todo
        })
        .collect())
}

pub(crate) fn select_rows(db: &Db, sql: &str, params: &[Value]) -> Result<Vec<TodoRow>, Error> {
    let mut stmt = db.conn().prepare(sql)?;
    let rows = stmt
        .query_map(params_from_iter(params), todo_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn read_row(db: &Db, id: &str, now: f64) -> Result<Option<TodoRow>, Error> {
    Ok(db
        .conn()
        .query_row(
            &format!("{} WHERE id=?", query::select_todo(now)),
            [id],
            todo_row,
        )
        .optional()?)
}

fn read_todo(db: &Db, id: &str, now: f64) -> Result<Todo, Error> {
    let row =
        read_row(db, id, now)?.ok_or_else(|| Error::internal(format!("todo {id} disappeared")))?;
    todos_of(db, vec![row])?
        .into_iter()
        .next()
        .ok_or_else(|| Error::internal(format!("todo {id} disappeared")))
}

fn event(db: &Db, row: &TodoRow, now: f64, source: EventSource) -> Result<(), Error> {
    db.conn().execute(
        "INSERT INTO todo_events (todo_id, ts, state, postponed_until, note, source, level)
     VALUES (?,?,?,?,?,?,?)",
        rusqlite::params![
            row.id,
            now,
            row.state,
            row.postponed_until,
            row.note,
            source.as_str(),
            row.level
        ],
    )?;
    Ok(())
}

/// One edit: `set` (columns for `UPDATE todos SET`; `updated_ts` is added here), its values, who journals it.
struct Change {
    set: &'static str,
    values: Vec<Value>,
    source: EventSource,
}

/// One journalled edit of an existing row, then the row's journal line, in one transaction. `change` runs inside
/// that transaction. Returns the todo as it now reads.
fn update_todo(
    db: &Db,
    id: &str,
    change: impl FnOnce() -> Result<Change, Error>,
    now: f64,
) -> Result<Todo, Error> {
    db.tx(|conn| -> Result<(), Error> {
        let edit = change()?;
        let before = read_row(db, id, now)?
            .ok_or_else(|| Error::internal(format!("todo {id} disappeared")))?;
        let mut values = edit.values;
        values.extend([Value::Real(now), Value::Text(id.to_owned())]);
        db.conn().execute(
            &format!("UPDATE todos SET {}, updated_ts=? WHERE id=?", edit.set),
            params_from_iter(&values),
        )?;
        let row = read_row(db, id, now)?
            .ok_or_else(|| Error::internal(format!("todo {id} disappeared")))?;
        // The journal's rule, kept where every state write passes: a line whose state differs from the row's own.
        if row.state != before.state {
            db.conn().execute(
                "UPDATE todos SET state_ts=? WHERE id=?",
                rusqlite::params![now, id],
            )?;
            if crate::links::CLOSED.contains(&row.state.as_str()) {
                outbox::todo_closed(conn, id, &row.state, now)?;
            }
        }
        event(db, &row, now, edit.source)?;
        generation::bump(conn)?;
        Ok(())
    })?;
    read_todo(db, id, now)
}

/// What `add_todo` records.
#[derive(Clone, Debug, Default)]
pub struct NewTodo {
    pub title: String,
    pub text: String,
    /// The messages it rests on: at least one for a channel finding, refused with a bare source.
    pub sources: Vec<TodoSource>,
    /// Only for a writer with no message (`panel`); refused alongside `sources`.
    pub source: Option<String>,
    /// Who records it: the caller resolves this from its bind file, and none means it could not.
    pub recorded_by: Option<String>,
    /// The user's criticity level; `todo add` never sets one, the main session's accept does. Defaults to `NONE`.
    pub level: Option<Level>,
}

/// A todo's provenance, settled before anything is written: a channel finding must cite its messages and take its
/// source from the first one; only a writer with no message may pass a bare source.
fn check_provenance(todo: &NewTodo) -> Result<String, Error> {
    let bare = todo.source.as_deref().map_or("", js_trim);
    let mut cited: Vec<String> = Vec::new();
    for one in &todo.sources {
        if !is_message_source(&one.channel) {
            return Err(Error::refused(format!(
                "--from channel {} is not one of {}",
                repr(&one.channel),
                MESSAGE_SOURCES.join(", ")
            )));
        }
        if js_trim(&one.msg_id).is_empty() {
            return Err(Error::refused(format!(
                "--from {} needs the message id",
                repr(&one.channel)
            )));
        }
        let key = format!("{}:{}", one.channel, one.msg_id);
        if cited.contains(&key) {
            return Err(Error::refused(format!("--from cites {key} twice")));
        }
        cited.push(key);
    }
    if let Some(first) = todo.sources.first() {
        if !bare.is_empty() && bare != first.channel {
            return Err(Error::refused(format!(
                "--source {} contradicts the first --from ({})",
                repr(bare),
                first.channel
            )));
        }
        return Ok(first.channel.clone());
    }
    if bare.is_empty() {
        return Err(Error::refused(format!(
            "a finding cites the message it rests on: --from channel=<channel>;id=<message id> (repeatable, {}), or --source {} for a writer with no message",
            MESSAGE_SOURCES.join(", "),
            BARE_SOURCES.join("|")
        )));
    }
    if !BARE_SOURCES.contains(&bare) {
        return Err(Error::refused(format!(
            "--source {} needs --from: only {} records a finding with no message",
            repr(bare),
            BARE_SOURCES.join(", ")
        )));
    }
    Ok(bare.to_owned())
}

/// A title is one line the folded row can draw whole; anything else refuses rather than being cut here.
pub fn check_title(title: &str) -> Result<String, Error> {
    let trimmed = js_trim(title);
    if trimmed.is_empty() || trimmed.contains(['\r', '\n']) {
        return Err(Error::refused("--title must be one non-empty line"));
    }
    let length = trimmed.chars().count();
    if length > TITLE_MAX {
        return Err(Error::refused(format!(
            "--title is {length} characters; at most {TITLE_MAX}"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Record a finding under the next id; the same text twice refuses loudly.
pub fn add_todo(db: &Db, todo: &NewTodo, now: f64) -> Result<Todo, Error> {
    let source = check_provenance(todo)?;
    write_todo(
        db,
        &Written {
            id: None,
            title: &todo.title,
            text: &todo.text,
            source: &source,
            sources: &todo.sources,
            recorded_by: todo.recorded_by.as_deref(),
            sent: None,
            level: todo.level.unwrap_or(Level::None),
            made: Made::No,
        },
        now,
    )
}

/// A todo a scan recorded from a finding (`add_finding_todo`), under the id `finding::claim_id` gave it.
#[derive(Clone, Copy, Debug)]
pub struct FindingTodo<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub text: &'a str,
    pub source: &'a str,
    pub level: Level,
    pub recorded_by: Option<&'a str>,
    /// When the message it rests on was sent, when the scan knew it.
    pub msg_ts: Option<f64>,
}

/// A todo a scan recorded from a finding: its `source` is the message the scan cited (`<channel>:<id> (<link>)`), not
/// a channel of `sources.rs`, and the evidence is the todo's text. It keeps the id the follow-ups were written under;
/// same dedup and journal as `add_todo`. A finding carrying a commitment the user made themselves is in progress from the
/// start, flagged `made`, with the commitment's deadline.
pub fn add_finding_todo(db: &Db, todo: &FindingTodo<'_>, now: f64) -> Result<Todo, Error> {
    let source = js_trim(todo.source);
    if source.is_empty() {
        return Err(Error::refused("a finding needs the message it cites"));
    }
    write_todo(
        db,
        &Written {
            id: Some(todo.id),
            title: todo.title,
            text: todo.text,
            source,
            sources: &[],
            recorded_by: todo.recorded_by,
            sent: todo.msg_ts,
            level: todo.level,
            made: match followups::commitment_of(db, todo.id)? {
                Some(f) => match f.commitment {
                    Some(c) if c.origin == Origin::Made => Made::Yes(c.due_ts()),
                    _ => Made::No,
                },
                None => Made::No,
            },
        },
        now,
    )
}

/// What `write_todo` inserts: provenance already settled.
struct Written<'a> {
    id: Option<&'a str>,
    title: &'a str,
    text: &'a str,
    source: &'a str,
    sources: &'a [TodoSource],
    recorded_by: Option<&'a str>,
    /// When its message was sent, known apart from `sources` (a scan finding cites none): its age when neither its
    /// citations nor its source's id say.
    sent: Option<f64>,
    level: Level,
    /// A commitment the user made themselves, and its deadline: the todo starts in progress, flagged.
    made: Made,
}

/// Whether the todo is a commitment the user made themselves (`Yes`, with its deadline if its message states one) or not.
#[derive(Clone, Copy)]
enum Made {
    No,
    Yes(Option<f64>),
}

/// The one INSERT: provenance already settled by the caller (`check_provenance`, or the finding's source). The id is
/// the given one (a finding's), else the next.
fn write_todo(db: &Db, todo: &Written<'_>, now: f64) -> Result<Todo, Error> {
    let title = check_title(todo.title)?;
    let id = db.tx(|_| -> Result<String, Error> {
        let conn = db.conn();
        let held: Option<String> = conn
            .query_row(
                "SELECT id FROM todos WHERE text=?",
                [todo.text],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(held) = held {
            return Err(Error::refused(format!("todo {held} already exists")));
        }
        let id = match todo.id {
            Some(id) => id.to_owned(),
            None => next_id(db)?,
        };
        let (channel, cited) = provenance(
            todo.source,
            todo.sources
                .iter()
                .map(|s| (s.channel.as_str(), s.msg_id.as_str(), s.msg_ts)),
        );
        let cited_ts = cited.or(todo.sent);
        let (state, note, commitment, due_ts) = match todo.made {
            Made::Yes(due) => ("in_progress", COMMIT_NOTE, Origin::Made.flag(), due),
            Made::No => ("new", "", 0, None),
        };
        conn.execute(
            "INSERT INTO todos (id, title, text, source, state, level, postponed_until, note, recorded_by,
         created_ts, updated_ts, state_ts, channel, cited_ts, commitment, due_ts)
       VALUES (?,?,?,?,?,?, NULL, ?,?,?,?,?,?,?,?,?)",
            rusqlite::params![
                id,
                title,
                todo.text,
                todo.source,
                state,
                todo.level.as_str(),
                note,
                todo.recorded_by,
                now,
                now,
                now,
                channel,
                cited_ts,
                commitment,
                due_ts
            ],
        )?;
        for one in todo.sources {
            conn.execute(
                "INSERT INTO todo_sources (todo_id, channel, msg_id, permalink, sender, msg_ts, chat)
         VALUES (?,?,?,?,?,?,?)",
                rusqlite::params![
                    id,
                    one.channel,
                    one.msg_id,
                    one.permalink,
                    one.sender,
                    one.msg_ts,
                    one.chat
                ],
            )?;
        }
        let row = read_row(db, &id, now)?.ok_or_else(|| {
            Error::internal(format!("todo {id} was written and cannot be read back"))
        })?;
        event(db, &row, now, EventSource::Main)?;
        generation::bump(conn)?;
        Ok(id)
    })?;
    read_todo(db, &id, now)
}

/// The user opened these todos in their panel. Written for their session alone (`POST /v1/todos/seen`, which the integrator lets through for them only), never by
/// a CLI verb, so no session can mark a todo seen for them. Not an edit: `updated_ts` and the journal stay as they were.
pub fn mark_todos_seen(db: &Db, ids: &[String], now: f64) -> Result<usize, Error> {
    if ids.is_empty() {
        return Ok(0);
    }
    let marks = vec!["?"; ids.len()].join(",");
    let mut values = vec![Value::Real(now)];
    values.extend(ids.iter().map(|id| Value::Text(id.clone())));
    db.tx(|conn| -> Result<usize, Error> {
        let marked = conn.execute(
            &format!("UPDATE todos SET seen_ts=? WHERE id IN ({marks})"),
            params_from_iter(&values),
        )?;
        if marked > 0 {
            generation::bump(conn)?;
        }
        Ok(marked)
    })
}

/// The main session moves a todo's level; the edit is journalled like a rename (`state_ts` untouched).
pub fn set_todo_level(db: &Db, id: &str, level: Level, now: f64) -> Result<Todo, Error> {
    let found = resolve_todo_id(db, id, now)?;
    update_todo(
        db,
        &found.id,
        || {
            Ok(Change {
                set: "level=?",
                values: vec![Value::Text(level.as_str().to_owned())],
                source: EventSource::Main,
            })
        },
        now,
    )
}

/// Rename a todo: the one line the folded row draws. A title is not a triage state, so `state_ts` stays where it
/// was; the edit is journalled in `todo_events` like every other move.
pub fn set_todo_title(db: &Db, id: &str, title: &str, now: f64) -> Result<Todo, Error> {
    let found = resolve_todo_id(db, id, now)?;
    let title = check_title(title)?;
    update_todo(
        db,
        &found.id,
        || {
            Ok(Change {
                set: "title=?",
                values: vec![Value::Text(title)],
                source: EventSource::Main,
            })
        },
        now,
    )
}

/// Live rows, most urgent level first, then the oldest request (its message's time, else when it was added; ties by
/// id): the Inbox's default order, the panel's (`todo::query::DEFAULT_SORT`).
/// `all` also carries the closed ones. A postponed row surfaces when its window elapsed; the forever one (null) never
/// does until `set-state` moves it.
pub fn list_todos(db: &Db, all: bool, now: f64) -> Result<Vec<Todo>, Error> {
    // `links::CLOSED`, in SQL, with postponed rows waiting their window out (not the Inbox's bands, which put both
    // stale and postponed rows in `closed`).
    let live = if all {
        ""
    } else {
        " AND state NOT IN ('done','stale','cancelled','noise')
        AND (state <> 'postponed' OR (postponed_until IS NOT NULL AND postponed_until <= ?))"
    };
    let mut params = Vec::new();
    if !all {
        params.push(Value::Real(now));
    }
    let rows = select_rows(
        db,
        &format!(
            "{} WHERE 1=1{live} ORDER BY {}",
            query::select_todo(now),
            query::order_by(&query::DEFAULT_SORT)
        ),
        &params,
    )?;
    todos_of(db, rows)
}

/// The row `given` names, by id or old id; ids are case-sensitive.
pub fn resolve_todo_id(db: &Db, given: &str, now: f64) -> Result<Todo, Error> {
    let id = require_id(db, IdTable::Todos, given, "todo")?;
    read_todo(db, &id, now)
}

/// Hide a todo until the window elapses; `forever` leaves `postponed_until` null and never surfaces.
pub fn postpone_todo(db: &Db, id: &str, window: &str, now: f64) -> Result<Todo, Error> {
    if !POSTPONE_WINDOWS.contains(&window) {
        return Err(Error::internal(format!("no postpone window {window}")));
    }
    let found = resolve_todo_id(db, id, now)?;
    let until = window_seconds(window).map_or(Value::Null, |seconds| Value::Real(now + seconds));
    update_todo(
        db,
        &found.id,
        || {
            Ok(Change {
                set: "state='postponed', postponed_until=?",
                values: vec![until],
                source: EventSource::Main,
            })
        },
        now,
    )
}

/// `error` and `ask` carry the reason a person must read; every other state keeps the note unless given one.
pub fn set_todo_state(
    db: &Db,
    id: &str,
    state: &str,
    note: Option<&str>,
    now: f64,
) -> Result<Todo, Error> {
    let found = resolve_todo_id(db, id, now)?;
    if (state == "error" || state == "ask") && note.is_none() {
        return Err(Error::refused(format!(
            "todo {} set to {state} needs --note: the reason",
            found.id
        )));
    }
    move_todo(
        db,
        &found.id,
        state,
        note.unwrap_or(&found.note),
        EventSource::Main,
        now,
    )
}

/// The one write of a state: the row, then its journal line. `set-state` checks what a person may set first; the
/// link sync (`EventSource::Sync`) writes what the todo's tickets say.
pub fn move_todo(
    db: &Db,
    id: &str,
    state: &str,
    note: &str,
    source: EventSource,
    now: f64,
) -> Result<Todo, Error> {
    update_todo(
        db,
        id,
        || {
            Ok(Change {
                set: "state=?, postponed_until=NULL, note=?",
                values: vec![Value::Text(state.to_owned()), Value::Text(note.to_owned())],
                source,
            })
        },
        now,
    )
}

/// One `todo_events` line as undo reads it.
struct JournalLine {
    state: String,
    postponed_until: Option<f64>,
    note: String,
    level: String,
}

/// The user's undo: the journal line before the todo's last change of state, postpone window or level comes back as a new
/// line. The undo is such a change itself, so a second one redoes; nothing sent goes back. Undoing the move a
/// commitment made ([`commit_todo`]) takes its flag back too, and redoing it sets the flag again.
pub fn undo_todo(db: &Db, id: &str, now: f64) -> Result<Todo, Error> {
    let found = resolve_todo_id(db, id, now)?;
    update_todo(
        db,
        &found.id,
        || {
            let mut stmt = db.conn().prepare(
                "SELECT state, postponed_until, note, level FROM todo_events WHERE todo_id=? ORDER BY ts, id",
            )?;
            let lines = stmt
                .query_map([found.id.as_str()], |r| {
                    Ok(JournalLine {
                        state: r.get(0)?,
                        postponed_until: r.get(1)?,
                        note: r.get(2)?,
                        level: r.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let before = lines
                .windows(2)
                .rposition(|pair| match pair {
                    [prev, line] => {
                        line.state != prev.state
                            || line.postponed_until != prev.postponed_until
                            || line.level != prev.level
                    }
                    _ => false,
                })
                .and_then(|at| lines.get(at));
            let Some(before) = before else {
                return Err(Error::refused(format!(
                    "todo {} has no change to undo",
                    found.id
                )));
            };
            // A commitment the user made themselves (`2`) was never a move: undo leaves its flag alone.
            let committed = |state: &str, note: &str| state == "in_progress" && note == COMMIT_NOTE;
            let set = if committed(&before.state, &before.note) {
                "state=?, postponed_until=?, note=?, level=?, commitment=MAX(commitment,1)"
            } else if committed(&found.state, &found.note) {
                "state=?, postponed_until=?, note=?, level=?, commitment=CASE WHEN commitment=1 THEN 0 ELSE commitment END"
            } else {
                "state=?, postponed_until=?, note=?, level=?"
            };
            Ok(Change {
                set,
                values: vec![
                    Value::Text(before.state.clone()),
                    before.postponed_until.map_or(Value::Null, Value::Real),
                    Value::Text(before.note.clone()),
                    Value::Text(before.level.clone()),
                ],
                source: EventSource::Main,
            })
        },
        now,
    )
}

/// The user took on what the sender asked: the todo goes in progress under [`COMMIT_NOTE`], flagged committed (a flag
/// already `made` stays), with `due` as its deadline unless it holds one.
pub fn commit_todo(db: &Db, id: &str, due: Option<f64>, now: f64) -> Result<Todo, Error> {
    let found = resolve_todo_id(db, id, now)?;
    update_todo(
        db,
        &found.id,
        || {
            Ok(Change {
                set: "state='in_progress', postponed_until=NULL, note=?, commitment=MAX(commitment,1), \
                      due_ts=COALESCE(due_ts, ?)",
                values: vec![
                    Value::Text(COMMIT_NOTE.to_owned()),
                    due.map_or(Value::Null, Value::Real),
                ],
                source: EventSource::Main,
            })
        },
        now,
    )
}

/// A later message about a commitment the todo holds: cited by it too (once), its time the todo's age when the todo
/// knew none or an earlier one, and its deadline when the todo had none. Not a change of state: no journal line.
pub fn attach_citation(
    db: &Db,
    id: &str,
    cited: &TodoSource,
    due: Option<f64>,
    now: f64,
) -> Result<Todo, Error> {
    db.tx(|conn| -> Result<(), Error> {
        let held: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM todo_sources WHERE todo_id=? AND channel=? AND msg_id=?)",
            rusqlite::params![id, cited.channel, cited.msg_id],
            |r| r.get(0),
        )?;
        if !held {
            conn.execute(
                "INSERT INTO todo_sources (todo_id, channel, msg_id, permalink, sender, msg_ts, chat)
                 VALUES (?,?,?,?,?,?,?)",
                rusqlite::params![
                    id,
                    cited.channel,
                    cited.msg_id,
                    cited.permalink,
                    cited.sender,
                    cited.msg_ts,
                    cited.chat
                ],
            )?;
        }
        conn.execute(
            "UPDATE todos SET due_ts=COALESCE(due_ts, ?1), cited_ts=COALESCE(MIN(cited_ts, ?2), cited_ts, ?2),
                    updated_ts=?3 WHERE id=?4",
            rusqlite::params![due, cited.msg_ts, now, id],
        )?;
        generation::bump(conn)?;
        Ok(())
    })?;
    read_todo(db, id, now)
}
