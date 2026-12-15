//! The event inbox (spec §3.4): what an integrator tells Vigie through `POST /v1/events`, signed as webhooks are. Each
//! event is applied once: its id is recorded in `inbox_events`, and a repeated id answers a duplicate with no second
//! effect. Where the effect is pause or meta rows, the id is recorded in the effect's transaction; a link effect runs
//! the store's own transactions first and the id is recorded after it, so a crash in between replays a link write
//! that is idempotent (`link_todo` ignores a known link, `ticket_closed` sets the same time).

use rusqlite::OptionalExtension as _;
use serde::Deserialize;
use serde_json::Value;
use vigie_core::Error;
use vigie_db::Db;
use vigie_scout::pauses;
use vigie_store::links::{link_todo, ticket_closed};
use vigie_store::store::resolve_todo_id;

/// The pause reasons a `scouts.paused` event may name.
pub const PAUSE_REASONS: [&str; 2] = ["section", "stopped"];

/// The `meta` key the import writes last (spec §6.1).
pub const IMPORTED_TS: &str = "imported_ts";

/// One event an integrator sends.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// `dispatch --todo` opened ticket `slug` of `workspace` for these to-dos.
    TicketOpened {
        workspace: String,
        slug: String,
        todo_ids: Vec<String>,
    },
    /// Ticket `slug` of `workspace` closed at `closed_ts`.
    TicketClosed {
        workspace: String,
        slug: String,
        closed_ts: f64,
    },
    /// The scouts' pause for `reason` set or lifted.
    ScoutsPaused { reason: String, paused: bool },
    /// A liveness check: recorded, nothing else.
    Ping,
}

/// One signed request's event.
#[derive(Debug, Clone, PartialEq)]
pub struct Received {
    pub id: String,
    pub kind: String,
    pub event: Event,
}

#[derive(Deserialize)]
struct Envelope {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    #[allow(
        dead_code,
        reason = "part of the envelope; Vigie stamps its own receive time"
    )]
    ts: f64,
    #[serde(default)]
    data: Value,
}

#[derive(Deserialize)]
struct Opened {
    workspace: String,
    slug: String,
    todo_ids: Vec<String>,
}

#[derive(Deserialize)]
struct Closed {
    workspace: String,
    slug: String,
    closed_ts: f64,
}

#[derive(Deserialize)]
struct Paused {
    reason: String,
    paused: bool,
}

fn data<T: serde::de::DeserializeOwned>(kind: &str, data: Value) -> Result<T, String> {
    serde_json::from_value(data).map_err(|e| format!("{kind}: data: {e}"))
}

/// The event `body` carries, sent under the `Vigie-Event-Id` header `id`. A body that does not parse, an unknown
/// type, data that does not fit it or an id other than the header's is refused with why (a 400).
pub fn parse(body: &[u8], id: &str) -> Result<Received, String> {
    let envelope: Envelope =
        serde_json::from_slice(body).map_err(|e| format!("not an event: {e}"))?;
    if envelope.id != id {
        return Err(format!(
            "the body's id {} is not the Vigie-Event-Id header's {id}",
            envelope.id
        ));
    }
    let kind = envelope.kind.as_str();
    let event = match kind {
        "ticket.opened" => {
            let d: Opened = data(kind, envelope.data)?;
            Event::TicketOpened {
                workspace: d.workspace,
                slug: d.slug,
                todo_ids: d.todo_ids,
            }
        }
        "ticket.closed" => {
            let d: Closed = data(kind, envelope.data)?;
            Event::TicketClosed {
                workspace: d.workspace,
                slug: d.slug,
                closed_ts: d.closed_ts,
            }
        }
        "scouts.paused" => {
            let d: Paused = data(kind, envelope.data)?;
            if !PAUSE_REASONS.contains(&d.reason.as_str()) {
                return Err(format!(
                    "scouts.paused: reason {:?} is not one of section, stopped",
                    d.reason
                ));
            }
            Event::ScoutsPaused {
                reason: d.reason,
                paused: d.paused,
            }
        }
        "ping" => Event::Ping,
        other => return Err(format!("unknown event type {other:?}")),
    };
    Ok(Received {
        id: envelope.id,
        kind: envelope.kind,
        event,
    })
}

/// What applying an event did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Its id was known: nothing done.
    Duplicate,
    /// Applied. `skipped` names the to-dos of a `ticket.opened` that do not exist (nothing to link).
    Done { skipped: Vec<String> },
}

/// Whether event `id` was applied already.
pub fn seen(db: &Db, id: &str) -> Result<bool, Error> {
    Ok(db
        .conn()
        .query_row("SELECT 1 FROM inbox_events WHERE id=?", [id], |r| {
            r.get::<_, i64>(0)
        })
        .optional()?
        .is_some())
}

fn record(db: &Db, received: &Received, now: f64) -> Result<(), Error> {
    db.conn().execute(
        "INSERT OR IGNORE INTO inbox_events (id, type, received_ts) VALUES (?,?,?)",
        rusqlite::params![received.id, received.kind, now],
    )?;
    Ok(())
}

/// Apply `received` once, at `now`.
pub fn apply(db: &Db, received: &Received, now: f64) -> Result<Outcome, Error> {
    if seen(db, &received.id)? {
        return Ok(Outcome::Duplicate);
    }
    match &received.event {
        Event::TicketOpened {
            workspace,
            slug,
            todo_ids,
        } => {
            let mut skipped = Vec::new();
            for id in todo_ids {
                match resolve_todo_id(db, id, now) {
                    Ok(todo) => {
                        link_todo(db, &todo.id, workspace, slug, None, now)?;
                    }
                    Err(e) if e.is_refusal() => {
                        tracing::warn!(
                            "ticket.opened {}: {workspace} {slug}: {}",
                            received.id,
                            e.message()
                        );
                        skipped.push(id.clone());
                    }
                    Err(e) => return Err(e),
                }
            }
            record(db, received, now)?;
            Ok(Outcome::Done { skipped })
        }
        Event::TicketClosed {
            workspace,
            slug,
            closed_ts,
        } => {
            ticket_closed(db, workspace, slug, *closed_ts, now)?;
            record(db, received, now)?;
            Ok(Outcome::Done {
                skipped: Vec::new(),
            })
        }
        Event::ScoutsPaused { reason, paused } => db.tx(|_| -> Result<Outcome, Error> {
            if *paused {
                pauses::insert(db, reason, now)?;
            } else {
                pauses::delete(db, reason)?;
            }
            record(db, received, now)?;
            Ok(Outcome::Done {
                skipped: Vec::new(),
            })
        }),
        Event::Ping => {
            record(db, received, now)?;
            Ok(Outcome::Done {
                skipped: Vec::new(),
            })
        }
    }
}
