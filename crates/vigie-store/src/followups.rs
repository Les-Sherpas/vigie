//! A todo's follow-ups: what the scout proposed the user do about the message besides the todo itself, each run only on
//! their confirmation in the panel.
//!
//! - A **decision** is a yes/no question the message asks them ("Approve PR #123?"), with what each answer tells its
//!   sender. Answering drafts a reply in their voice for that answer, they edit and send it, on the message's channel
//!   (`followup_run`).
//! - A **calendar** change creates, updates or deletes one event of their work or perso calendar. A scout carries it out
//!   with the Google MCP (`followup_run`, the calendar tool loop): the scan's model run holds no tool.
//! - A **commitment** is something the user takes on. *Asked* of them: the sender asks them to ("tu peux t'en charger ?");
//!   accepting sends a short acknowledgement at once and puts the todo in progress with its commitment flag, refusing
//!   drafts a polite refusal from their comment, which they edit and send, and cancels the todo. *Made* by them: they wrote
//!   that they would do it ("je cherche ailleurs, en vrac"); its todo is created in progress, flagged, and the follow-up
//!   is done at once, nothing to answer.
//! - A **done** reply tells the person a commitment was made to that it is done, once its todo is: drafted in their
//!   voice on their click, edited, sent on the commitment's message's channel.
//!
//! The scan writes them (`scout::scan`) under its finding's id, which its todo keeps (`store::add_finding_todo`), with
//! the message they answer: a finding's todo cites no `todo_sources` row, only `todos.source`, so the row holds its own
//! citation, built from the batch's message, never by the model.

use std::collections::HashMap;

use rusqlite::{OptionalExtension as _, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use vigie_core::Error;
use vigie_core::json::js_trim;
use vigie_db::Db;

use crate::generation;
use crate::store::TodoSource;

/// Follow-ups one finding may carry; the rest are dropped.
pub const PER_FINDING: usize = 2;
/// The longest question, in characters.
pub const QUESTION_MAX: usize = 200;
/// The longest answer intent, in characters.
pub const INTENT_MAX: usize = 300;
/// The longest event title, location or description, in characters.
pub const FIELD_MAX: usize = 1000;
/// Guests one event may list.
pub const ATTENDEES_MAX: usize = 50;
/// The longest name of whom a commitment was made to, in characters.
pub const NAME_MAX: usize = 120;

/// A yes/no question asked of the user, with what each answer tells the sender.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionSpec {
    pub question: String,
    pub yes: String,
    pub no: String,
}

/// The languages a commitment's answers are written in: the thread's.
pub const LANGUAGES: [&str; 2] = ["fr", "en"];

/// Who a commitment comes from: the sender asked the user to take it on, or the user said they would do it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    #[default]
    Asked,
    Made,
}

impl Origin {
    pub const fn as_str(self) -> &'static str {
        match self {
            Origin::Asked => "asked",
            Origin::Made => "made",
        }
    }

    pub fn parse(value: &str) -> Option<Origin> {
        [Origin::Asked, Origin::Made]
            .into_iter()
            .find(|o| o.as_str() == value)
    }

    /// `todos.commitment`'s value for it: `1` asked, `2` made (`0` is no commitment).
    pub const fn flag(self) -> i64 {
        match self {
            Origin::Asked => 1,
            Origin::Made => 2,
        }
    }
}

/// Something the user takes on, in one line: asked of them or made by them (`origin`), whom to (`to`, as the message names
/// them), its deadline as the message words it (`deadline`) and resolved (`due`: a date, or an RFC 3339 time), and the
/// language of the thread, which every answer follows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitmentSpec {
    pub ask: String,
    #[serde(default)]
    pub deadline: Option<String>,
    pub language: String,
    #[serde(default)]
    pub origin: Origin,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub due: Option<String>,
}

impl CommitmentSpec {
    /// When it is due, as Vigie stores it on the todo (`todos.due_ts`).
    pub fn due_ts(&self) -> Option<f64> {
        self.due
            .as_deref()
            .and_then(|d| vigie_core::iso::due_ts(d).ok())
    }
}

/// What a calendar change does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    Create,
    Update,
    Delete,
}

impl Op {
    pub const fn as_str(self) -> &'static str {
        match self {
            Op::Create => "create",
            Op::Update => "update",
            Op::Delete => "delete",
        }
    }

    pub fn parse(value: &str) -> Option<Op> {
        [Op::Create, Op::Update, Op::Delete]
            .into_iter()
            .find(|op| op.as_str() == value)
    }
}

/// Which of the user's calendars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Calendar {
    Work,
    Perso,
}

impl Calendar {
    pub const fn as_str(self) -> &'static str {
        match self {
            Calendar::Work => "work",
            Calendar::Perso => "perso",
        }
    }

    /// The calendar of the account a message came in on: a personal channel's is perso, anything else work.
    pub fn of_channel(channel: &str) -> Calendar {
        match channel {
            "gmail-perso" | "whatsapp" | "imessage" => Calendar::Perso,
            _ => Calendar::Work,
        }
    }

    /// The MCP server of Vigie's `config/mcp.json` that reaches it.
    pub const fn server(self) -> &'static str {
        match self {
            Calendar::Work => "google-workspace",
            Calendar::Perso => "google-perso",
        }
    }

    /// The scout source whose account it is.
    pub const fn source(self) -> &'static str {
        match self {
            Calendar::Work => "gmail-work",
            Calendar::Perso => "gmail-perso",
        }
    }
}

/// An event's fields as a change names them; null ones stay as they are (update) or unset (create).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventFields {
    #[serde(default)]
    pub title: Option<String>,
    /// RFC 3339 with its offset.
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    /// IANA zone the times are written in.
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub attendees: Vec<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

impl EventFields {
    fn is_empty(&self) -> bool {
        self == &EventFields::default()
    }
}

/// How the existing event an update or a delete acts on is recognised: its title, its start, or both.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Match {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub start: Option<String>,
}

/// One calendar change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarSpec {
    pub op: Op,
    pub calendar: Calendar,
    /// The new event (create), the fields that change (update); empty for a delete.
    #[serde(default)]
    pub event: EventFields,
    #[serde(default, rename = "match")]
    pub matches: Option<Match>,
}

/// What a follow-up proposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Spec {
    Decision(DecisionSpec),
    Calendar(CalendarSpec),
    Commitment(CommitmentSpec),
    /// Telling the person a commitment (its spec) was made to that it is done.
    Done(CommitmentSpec),
}

impl Spec {
    pub const fn kind(&self) -> &'static str {
        match self {
            Spec::Decision(_) => "decision",
            Spec::Calendar(_) => "calendar",
            Spec::Commitment(_) => "commitment",
            Spec::Done(_) => "done",
        }
    }

    /// A commitment the user made themselves: nothing for them to answer, so it is written done.
    fn made(&self) -> bool {
        matches!(self, Spec::Commitment(c) if c.origin == Origin::Made)
    }
}

/// Where a follow-up stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Proposed; a decision may hold a draft of its answer.
    Open,
    /// A scout was asked to find the event an update or a delete acts on.
    Looking,
    /// The event was found (`current`): ready for the user's confirmation.
    Ready,
    /// Sending the answer, or a scout was ordered to make the change.
    Sending,
    Done,
    Failed,
    /// The user set it aside.
    Dismissed,
}

impl State {
    pub const fn as_str(self) -> &'static str {
        match self {
            State::Open => "open",
            State::Looking => "looking",
            State::Ready => "ready",
            State::Sending => "sending",
            State::Done => "done",
            State::Failed => "failed",
            State::Dismissed => "dismissed",
        }
    }

    fn parse(value: &str) -> Option<State> {
        [
            State::Open,
            State::Looking,
            State::Ready,
            State::Sending,
            State::Done,
            State::Failed,
            State::Dismissed,
        ]
        .into_iter()
        .find(|s| s.as_str() == value)
    }
}

/// One `todo_followups` row, as the API shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Followup {
    pub id: i64,
    pub todo_id: String,
    pub kind: &'static str,
    /// The message it answers.
    pub target: TodoSource,
    pub decision: Option<DecisionSpec>,
    pub calendar: Option<CalendarSpec>,
    /// A commitment's, or the one a done reply tells about.
    pub commitment: Option<CommitmentSpec>,
    pub state: State,
    /// The answer the user picked, once they did: `yes`/`no`, a commitment's accept/refuse, `yes` for a done reply.
    pub answer: Option<String>,
    /// The drafted answer, as the user last saw it.
    pub draft: Option<String>,
    /// A commitment refusal's reason, in the user's words, as they last wrote it.
    pub comment: Option<String>,
    /// The event an update or a delete acts on, once a scout found it.
    pub event_id: Option<String>,
    /// That event as the scout read it: `{title, start, end, location, attendees, link}`.
    pub current: Option<Value>,
    /// The scout an order went to.
    pub scout: Option<String>,
    /// When the order went out; an order unanswered for `STALL_SECONDS` is shown stalled.
    pub dispatched_ts: Option<f64>,
    /// A decision's `{sent_id}` or `{copied}`; a calendar change's `{event_id, link}`.
    pub result: Option<Value>,
    pub error: Option<String>,
    pub created_ts: f64,
    pub updated_ts: f64,
}

/// What [`Followup`] holds that the API never shows: the one-time token of its current scout order.
#[derive(Debug, Clone, PartialEq)]
pub struct Held {
    pub followup: Followup,
    pub token: Option<String>,
}

const COLUMNS: &str = "id, todo_id, channel, msg_id, permalink, sender, msg_ts, chat, kind, op, spec, state, answer, draft, \
     event_id, current, scout, token, dispatched_ts, result, error, created_ts, updated_ts, comment";

fn json_col(text: Option<String>) -> Option<Value> {
    text.and_then(|t| serde_json::from_str(&t).ok())
}

fn row_of(r: &Row<'_>) -> rusqlite::Result<Held> {
    let bad = |i: usize, what: String| {
        rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, what.into())
    };
    let kind: String = r.get(8)?;
    let op: Option<String> = r.get(9)?;
    let spec: String = r.get(10)?;
    let parsed = |i: usize| move |e: serde_json::Error| bad(i, e.to_string());
    let (kind, decision, calendar, commitment) = match kind.as_str() {
        "decision" => (
            "decision",
            Some(serde_json::from_str::<DecisionSpec>(&spec).map_err(parsed(10))?),
            None,
            None,
        ),
        "commitment" | "done" => (
            if kind == "done" { "done" } else { "commitment" },
            None,
            None,
            Some(serde_json::from_str::<CommitmentSpec>(&spec).map_err(parsed(10))?),
        ),
        _ => {
            let mut calendar = serde_json::from_str::<CalendarSpec>(&spec).map_err(parsed(10))?;
            if let Some(op) = op.as_deref().and_then(Op::parse) {
                calendar.op = op;
            }
            ("calendar", None, Some(calendar), None)
        }
    };
    let state: String = r.get(11)?;
    Ok(Held {
        followup: Followup {
            id: r.get(0)?,
            todo_id: r.get(1)?,
            kind,
            target: TodoSource {
                channel: r.get(2)?,
                msg_id: r.get(3)?,
                permalink: r.get(4)?,
                sender: r.get(5)?,
                msg_ts: r.get(6)?,
                chat: r.get(7)?,
            },
            decision,
            calendar,
            commitment,
            state: State::parse(&state).ok_or_else(|| bad(11, format!("state {state}")))?,
            answer: r.get(12)?,
            draft: r.get(13)?,
            comment: r.get(23)?,
            event_id: r.get(14)?,
            current: json_col(r.get(15)?),
            scout: r.get(16)?,
            dispatched_ts: r.get(18)?,
            result: json_col(r.get(19)?),
            error: r.get(20)?,
            created_ts: r.get(21)?,
            updated_ts: r.get(22)?,
        },
        token: r.get(17)?,
    })
}

fn one_line(raw: &Value, key: &str, max: usize) -> Result<Option<String>, String> {
    match raw.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let text = js_trim(text);
            if text.is_empty() {
                return Ok(None);
            }
            if text.contains(['\r', '\n']) && key != "description" {
                return Err(format!("{key} is not one line"));
            }
            if text.chars().count() > max {
                return Err(format!("{key} is longer than {max} characters"));
            }
            Ok(Some(text.to_owned()))
        }
        Some(_) => Err(format!("{key} is not a string")),
    }
}

fn required(raw: &Value, key: &str, max: usize) -> Result<String, String> {
    one_line(raw, key, max)?.ok_or_else(|| format!("{key} is missing"))
}

/// An RFC 3339 instant with its offset (`2026-12-03T14:00:00+01:00`), or a date for an all-day event.
fn instant(value: &str) -> Result<jiff::Timestamp, String> {
    if let Ok(at) = value.parse::<jiff::Timestamp>() {
        return Ok(at);
    }
    value
        .parse::<jiff::civil::Date>()
        .ok()
        .and_then(|d| format!("{d}T00:00:00Z").parse::<jiff::Timestamp>().ok())
        .ok_or_else(|| format!("{value} is not an RFC 3339 time with its offset, nor a date"))
}

fn is_email(value: &str) -> bool {
    let Some((user, host)) = value.split_once('@') else {
        return false;
    };
    !user.is_empty()
        && host.contains('.')
        && !host.starts_with('.')
        && !host.ends_with('.')
        && !value.contains(char::is_whitespace)
        && !host.contains('@')
}

fn event_of(raw: Option<&Value>) -> Result<EventFields, String> {
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return Ok(EventFields::default());
    };
    if !raw.is_object() {
        return Err("event is not an object".to_owned());
    }
    let attendees = match raw.get("attendees") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|a| {
                a.as_str()
                    .map(|s| js_trim(s).to_ascii_lowercase())
                    .filter(|s| is_email(s))
                    .ok_or_else(|| format!("attendee {a} is not an e-mail address"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err("attendees is not a list".to_owned()),
    };
    if attendees.len() > ATTENDEES_MAX {
        return Err(format!("more than {ATTENDEES_MAX} attendees"));
    }
    let fields = EventFields {
        title: one_line(raw, "title", FIELD_MAX)?,
        start: one_line(raw, "start", 64)?,
        end: one_line(raw, "end", 64)?,
        timezone: one_line(raw, "timezone", 64)?,
        attendees,
        location: one_line(raw, "location", FIELD_MAX)?,
        description: one_line(raw, "description", FIELD_MAX)?,
    };
    if let Some(zone) = &fields.timezone
        && jiff::tz::TimeZone::get(zone).is_err()
    {
        return Err(format!("timezone {zone} is not an IANA zone"));
    }
    let start = fields.start.as_deref().map(instant).transpose()?;
    let end = fields.end.as_deref().map(instant).transpose()?;
    if let (Some(start), Some(end)) = (start, end)
        && end <= start
    {
        return Err("the event ends before it starts".to_owned());
    }
    Ok(fields)
}

fn match_of(raw: Option<&Value>) -> Result<Option<Match>, String> {
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let found = Match {
        title: one_line(raw, "title", FIELD_MAX)?,
        start: one_line(raw, "start", 64)?,
    };
    if let Some(start) = &found.start {
        instant(start)?;
    }
    Ok((found.title.is_some() || found.start.is_some()).then_some(found))
}

/// One follow-up as the scan's model wrote it, checked; `channel` is the cited message's, for a calendar change with no
/// `calendar` of its own. A refusal says what is wrong, for the scan's issue line.
pub fn parse(raw: &Value, channel: &str) -> Result<Spec, String> {
    if !raw.is_object() {
        return Err("not an object".to_owned());
    }
    match raw.get("kind").and_then(Value::as_str) {
        Some("decision") => Ok(Spec::Decision(DecisionSpec {
            question: required(raw, "question", QUESTION_MAX)?,
            yes: required(raw, "yes", INTENT_MAX)?,
            no: required(raw, "no", INTENT_MAX)?,
        })),
        Some("commitment") => {
            let language = required(raw, "language", 8)?.to_ascii_lowercase();
            if !LANGUAGES.contains(&language.as_str()) {
                return Err(format!(
                    "language {language} is not one of {}",
                    LANGUAGES.join(", ")
                ));
            }
            let origin = match raw.get("origin") {
                None | Some(Value::Null) => Origin::Asked,
                Some(value) => value
                    .as_str()
                    .and_then(Origin::parse)
                    .ok_or("origin is not asked or made")?,
            };
            let due = one_line(raw, "due", 64)?;
            if let Some(due) = &due {
                vigie_core::iso::due_ts(due)?;
            }
            Ok(Spec::Commitment(CommitmentSpec {
                ask: required(raw, "ask", QUESTION_MAX)?,
                deadline: one_line(raw, "deadline", 64)?,
                language,
                origin,
                to: one_line(raw, "to", NAME_MAX)?,
                due,
            }))
        }
        Some("calendar") => {
            let op = raw
                .get("op")
                .and_then(Value::as_str)
                .and_then(Op::parse)
                .ok_or("op is not create, update or delete")?;
            let calendar = match raw.get("calendar").and_then(Value::as_str) {
                None => Calendar::of_channel(channel),
                Some("work") => Calendar::Work,
                Some("perso") => Calendar::Perso,
                Some(other) => return Err(format!("calendar {other} is not work or perso")),
            };
            let event = event_of(raw.get("event"))?;
            let matches = match_of(raw.get("match"))?;
            match op {
                Op::Create => {
                    if event.title.is_none() || event.start.is_none() || event.end.is_none() {
                        return Err("a new event needs its title, start and end".to_owned());
                    }
                }
                Op::Update => {
                    if matches.is_none() {
                        return Err("an update names the event it changes (match)".to_owned());
                    }
                    if event.is_empty() {
                        return Err("an update changes at least one field".to_owned());
                    }
                }
                Op::Delete => {
                    if matches.is_none() {
                        return Err("a delete names the event it cancels (match)".to_owned());
                    }
                }
            }
            let event = if op == Op::Delete {
                EventFields::default()
            } else {
                event
            };
            Ok(Spec::Calendar(CalendarSpec {
                op,
                calendar,
                event,
                matches,
            }))
        }
        _ => Err("kind is not decision, calendar or commitment".to_owned()),
    }
}

/// Write one follow-up of `todo_id`, answering `target`. Answers its id.
pub fn insert(
    db: &Db,
    todo_id: &str,
    target: &TodoSource,
    spec: &Spec,
    now: f64,
) -> Result<i64, Error> {
    let (op, text) = match spec {
        Spec::Decision(d) => (None, serde_json::to_string(d)),
        Spec::Calendar(c) => (Some(c.op.as_str()), serde_json::to_string(c)),
        Spec::Commitment(c) | Spec::Done(c) => (None, serde_json::to_string(c)),
    };
    let text = text.map_err(Error::internal)?;
    let state = if spec.made() {
        State::Done
    } else {
        State::Open
    };
    db.tx(|conn| -> Result<i64, Error> {
        conn.execute(
            "INSERT INTO todo_followups (todo_id, channel, msg_id, permalink, sender, msg_ts, chat, kind, op, spec,
               created_ts, updated_ts, state)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                todo_id,
                target.channel,
                target.msg_id,
                target.permalink,
                target.sender,
                target.msg_ts,
                target.chat,
                spec.kind(),
                op,
                text,
                now,
                now,
                state.as_str()
            ],
        )?;
        let id = conn.last_insert_rowid();
        generation::bump(conn)?;
        Ok(id)
    })
}

/// One follow-up, with its order's token.
pub fn read(db: &Db, id: i64) -> Result<Held, Error> {
    db.conn()
        .query_row(
            &format!("SELECT {COLUMNS} FROM todo_followups WHERE id=?"),
            params![id],
            row_of,
        )
        .optional()?
        .ok_or_else(|| Error::refused(format!("no follow-up {id}")))
}

/// A todo's follow-ups, oldest first.
pub fn of_todo(db: &Db, todo_id: &str) -> Result<Vec<Followup>, Error> {
    let mut stmt = db.conn().prepare(&format!(
        "SELECT {COLUMNS} FROM todo_followups WHERE todo_id=? ORDER BY id"
    ))?;
    let rows = stmt
        .query_map(params![todo_id], row_of)?
        .map(|r| r.map(|h| h.followup))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// The follow-ups of several todos at once (a page of the Inbox), by todo id.
pub fn of_todos(db: &Db, ids: &[&str]) -> Result<HashMap<String, Vec<Followup>>, Error> {
    let mut by: HashMap<String, Vec<Followup>> = HashMap::new();
    if ids.is_empty() {
        return Ok(by);
    }
    let marks = vec!["?"; ids.len()].join(",");
    let mut stmt = db.conn().prepare(&format!(
        "SELECT {COLUMNS} FROM todo_followups WHERE todo_id IN ({marks}) ORDER BY id"
    ))?;
    for row in stmt.query_map(rusqlite::params_from_iter(ids.iter().copied()), row_of)? {
        let held = row?;
        by.entry(held.followup.todo_id.clone())
            .or_default()
            .push(held.followup);
    }
    Ok(by)
}

/// What a state change writes besides the state; `None` leaves a column as it is.
#[derive(Debug, Clone, Default)]
pub struct Change<'a> {
    pub answer: Option<&'a str>,
    pub draft: Option<&'a str>,
    /// A refusal's reason in the user's words, as they last wrote it.
    pub comment: Option<&'a str>,
    pub event_id: Option<&'a str>,
    pub current: Option<&'a Value>,
    pub scout: Option<&'a str>,
    /// `Some(None)` clears the token.
    pub token: Option<Option<&'a str>>,
    pub dispatched_ts: Option<f64>,
    pub result: Option<&'a Value>,
    /// `Some(None)` clears the error.
    pub error: Option<Option<&'a str>>,
    /// The order a run reports for: the move is refused unless the row still holds this token.
    pub held_token: Option<&'a str>,
}

/// Move a follow-up from one of `from` to `to`, writing `change`; refused when it is no longer in one of `from`, when it
/// no longer holds the order `change.held_token` names, or when another writer moved it between the read and the write
/// (another panel or a scout got there first).
pub fn transition(
    db: &Db,
    id: i64,
    from: &[State],
    to: State,
    change: &Change<'_>,
    now: f64,
) -> Result<(), Error> {
    db.tx(|conn| -> Result<(), Error> {
    let held = read(db, id)?;
    if !from.contains(&held.followup.state) {
        return Err(Error::refused(format!(
            "follow-up {id} is {}",
            held.followup.state.as_str()
        )));
    }
    if let Some(expected) = change.held_token
        && held.token.as_deref() != Some(expected)
    {
        return Err(Error::refused(format!(
            "follow-up {id} has no open order with that token: it was answered, or sent again"
        )));
    }
    let to_text = |v: Option<&Value>| v.map(Value::to_string);
    let token_set = change.token.is_some();
    let error_set = change.error.is_some();
    let moved = conn.execute(
        "UPDATE todo_followups SET state=?, updated_ts=?,
           answer=COALESCE(?, answer), draft=COALESCE(?, draft), comment=COALESCE(?, comment),
           event_id=COALESCE(?, event_id),
           current=COALESCE(?, current), scout=COALESCE(?, scout), dispatched_ts=COALESCE(?, dispatched_ts),
           result=COALESCE(?, result),
           token=CASE WHEN ? THEN ? ELSE token END,
           error=CASE WHEN ? THEN ? ELSE error END
         WHERE id=? AND state=? AND token IS ?",
        params![
            to.as_str(),
            now,
            change.answer,
            change.draft,
            change.comment,
            change.event_id,
            to_text(change.current),
            change.scout,
            change.dispatched_ts,
            to_text(change.result),
            token_set,
            change.token.flatten(),
            error_set,
            change.error.flatten(),
            id,
            held.followup.state.as_str(),
            held.token,
        ],
    )?;
    if moved == 0 {
        return Err(Error::refused(format!(
            "follow-up {id} changed meanwhile: another panel or a scout got there first"
        )));
    }
    generation::bump(conn)?;
    Ok(())
    })
}

/// A todo's follow-ups go: those of a finding whose todo was refused.
pub fn delete_for(db: &Db, todo_id: &str) -> Result<(), Error> {
    db.tx(|conn| -> Result<(), Error> {
        let gone = conn.execute(
            "DELETE FROM todo_followups WHERE todo_id=?",
            params![todo_id],
        )?;
        if gone > 0 {
            generation::bump(conn)?;
        }
        Ok(())
    })
}

/// A todo's commitment follow-up (asked of the user or made by them), the first one written; none when it has none.
pub fn commitment_of(db: &Db, todo_id: &str) -> Result<Option<Followup>, Error> {
    Ok(of_todo(db, todo_id)?
        .into_iter()
        .find(|f| f.kind == "commitment"))
}

/// The done reply already started for a todo and not yet sent (open, or failed): the one a second click drafts again.
pub fn open_done_reply(db: &Db, todo_id: &str) -> Result<Option<Followup>, Error> {
    Ok(of_todo(db, todo_id)?
        .into_iter()
        .find(|f| f.kind == "done" && matches!(f.state, State::Open | State::Failed)))
}

/// One commitment still open, as the scan's prompt lists it, so a later message about it is attached rather than
/// proposed again: its todo, its title, what was taken on and whom to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpenCommitment {
    pub todo: String,
    pub title: String,
    pub ask: String,
    pub to: Option<String>,
    /// `asked` or `made` once the user committed to it; `null` while an asked one waits for their answer.
    pub committed: Option<&'static str>,
}

/// The most commitments the scan's prompt lists, the newest first.
pub const OPEN_COMMITMENTS_MAX: i64 = 50;

/// The open commitments: open todos the user committed to, or holding an ask they have not answered yet.
pub fn open_commitments(db: &Db) -> Result<Vec<OpenCommitment>, Error> {
    let mut stmt = db.conn().prepare(
        "SELECT t.id, t.title, t.commitment, f.spec, f.sender
           FROM todos t
           JOIN todo_followups f ON f.todo_id = t.id AND f.kind = 'commitment'
          WHERE t.state NOT IN ('cancelled','done','noise','stale')
            AND (t.commitment > 0 OR f.state = 'open')
            AND f.id = (SELECT MIN(g.id) FROM todo_followups g
                         WHERE g.todo_id = t.id AND g.kind = 'commitment')
          ORDER BY t.created_ts DESC, t.id
          LIMIT ?",
    )?;
    let rows = stmt
        .query_map(params![OPEN_COMMITMENTS_MAX], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(todo, title, flag, spec, sender)| {
            let spec = serde_json::from_str::<CommitmentSpec>(&spec).ok()?;
            let to = match spec.origin {
                Origin::Made => spec.to,
                Origin::Asked => spec.to.or(sender),
            };
            Some(OpenCommitment {
                todo,
                title,
                ask: spec.ask,
                to,
                committed: match flag {
                    1 => Some(Origin::Asked.as_str()),
                    2 => Some(Origin::Made.as_str()),
                    _ => None,
                },
            })
        })
        .collect())
}
