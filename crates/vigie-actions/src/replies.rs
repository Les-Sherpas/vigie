//! Suggested replies on a todo: drafts of an answer to the message it cites, in the user's voice,
//! every version kept, sent only on their Yes. [`draft`] writes versions (a model call), [`decide`] records Yes or No and,
//! on Yes, sends. The target is one cited message, so every read keys on (todo, channel, `msg_id`): a todo id reused
//! after a reset finds an old draft only if it cites the same message.
//!
//! Differences from TS, none in behaviour: the db sits behind a `Mutex` locked around each sync step and never across
//! an await; `now` is the injected clock read at each step (TS's `() => Date.now() / 1000`); the drafting model call is
//! Mimic's ([`DraftDeps::mimic`]), on `replies.model` else `models.default` (spec §1.7). The voice is Overlord's
//! setting ([`Voice`], sent with each draft request); the drafting prompt is the Prompts store's
//! (`vigie_store::prompts::effective`: the user's override, else the shipped default), read at each call.

use std::sync::{Mutex, MutexGuard, PoisonError};

use rusqlite::{Row, params};
use serde::Serialize;
use serde_json::Value;
use vigie_core::json::js_trim;
use vigie_core::template::{TemplateValue, Values, render};
use vigie_core::{Clock, Error};
use vigie_db::Db;
use vigie_model::{
    DRAFT_MAX_TOKENS, DRAFT_TIMEOUT, MimicClient, Target as ModelTarget, json_reply,
};
use vigie_scout::settings::{DEFAULT_MODEL, DEFAULT_MODEL_FALLBACK};
use vigie_store::prompts::effective;
use vigie_store::sources::is_message_source;
use vigie_store::store::{Todo, TodoSource, resolve_todo_id, set_todo_state};
use vigie_store::stored::stored_text;

use super::channels::send_failed;
use super::chat::{ChatChannel, ChatDeps, ChatLookup, lookup_chat, set_chat};
use super::reply_fetch::{Conversation, FetchDeps, read_conversation};
use super::reply_send::{SendDeps, SendResult, SendTarget, send};
use super::voice::Voice;

pub const INSTRUCTION_MAX: usize = 500;
/// The model of drafts and acknowledgements: empty uses `models.default`.
pub const REPLIES_MODEL: &str = "replies.model";
/// Options version 1 may carry; a revision always has one.
const OPTIONS_MAX: usize = 3;

/// What a draft's decision can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    Sending,
    Sent,
    Copied,
    Declined,
    Failed,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Sending => "sending",
            Decision::Sent => "sent",
            Decision::Copied => "copied",
            Decision::Declined => "declined",
            Decision::Failed => "failed",
        }
    }

    pub fn parse(text: &str) -> Option<Decision> {
        match text {
            "sending" => Some(Decision::Sending),
            "sent" => Some(Decision::Sent),
            "copied" => Some(Decision::Copied),
            "declined" => Some(Decision::Declined),
            "failed" => Some(Decision::Failed),
            _ => None,
        }
    }
}

/// One `reply_drafts` row: a version the user was shown, and what they decided on it. Serialized in `DRAFT_COLUMNS` order.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Draft {
    pub id: i64,
    pub todo_id: String,
    pub channel: String,
    pub msg_id: String,
    pub recipient: String,
    pub version: i64,
    pub option: i64,
    pub parent_id: Option<i64>,
    pub instruction: Option<String>,
    pub body: String,
    pub model: String,
    pub created_ts: f64,
    pub decision: Option<Decision>,
    pub decided_ts: Option<f64>,
    pub sent_id: Option<String>,
    pub error: Option<String>,
}

const DRAFT_COLUMNS: &str = "id, todo_id, channel, msg_id, recipient, version, option, parent_id, instruction, body, model, created_ts, decision, decided_ts, sent_id, error";

fn draft_row(r: &Row<'_>) -> rusqlite::Result<Draft> {
    let decision: Option<String> = r.get(12)?;
    let decision = match decision {
        None => None,
        Some(text) => Some(Decision::parse(&text).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                12,
                rusqlite::types::Type::Text,
                format!("no decision {text}").into(),
            )
        })?),
    };
    Ok(Draft {
        id: r.get(0)?,
        todo_id: r.get(1)?,
        channel: r.get(2)?,
        msg_id: r.get(3)?,
        recipient: r.get(4)?,
        version: r.get(5)?,
        option: r.get(6)?,
        parent_id: r.get(7)?,
        instruction: r.get(8)?,
        body: r.get(9)?,
        model: r.get(10)?,
        created_ts: r.get(11)?,
        decision,
        decided_ts: r.get(13)?,
        sent_id: r.get(14)?,
        error: r.get(15)?,
    })
}

/// A draft run that produced nothing to write (TS `DraftFailed`): a refusal with exit code 2.
fn draft_failed(message: impl Into<String>) -> Error {
    Error::refused_with(message, 2)
}

/// The message a reply answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Target {
    pub channel: String,
    pub msg_id: String,
    pub recipient: String,
}

/// The message a reply answers: the newest cited message (`msg_ts`), ties and unknown dates going to the earliest
/// cited. `None` when the todo cites none.
pub fn pick_target(todo: &Todo) -> Option<&TodoSource> {
    let mut best: Option<&TodoSource> = None;
    for source in &todo.sources {
        if !is_message_source(&source.channel) {
            continue;
        }
        if best.is_none_or(|held| source.msg_ts.unwrap_or(-1.0) > held.msg_ts.unwrap_or(-1.0)) {
            best = Some(source);
        }
    }
    best
}

pub(crate) fn target_of(source: &TodoSource) -> Target {
    Target {
        channel: source.channel.clone(),
        msg_id: source.msg_id.clone(),
        recipient: source
            .sender
            .clone()
            .unwrap_or_else(|| "unknown sender".to_owned()),
    }
}

pub fn drafts_of(db: &Db, todo_id: &str, channel: &str, msg_id: &str) -> Result<Vec<Draft>, Error> {
    let mut stmt = db.conn().prepare(&format!(
        "SELECT {DRAFT_COLUMNS} FROM reply_drafts WHERE todo_id=? AND channel=? AND msg_id=?
         ORDER BY version, option"
    ))?;
    Ok(stmt
        .query_map(params![todo_id, channel, msg_id], draft_row)?
        .collect::<Result<_, _>>()?)
}

fn read_draft(db: &Db, id: i64) -> Result<Draft, Error> {
    let mut stmt = db.conn().prepare(&format!(
        "SELECT {DRAFT_COLUMNS} FROM reply_drafts WHERE id=?"
    ))?;
    let mut rows = stmt.query_map(params![id], draft_row)?;
    match rows.next() {
        Some(row) => Ok(row?),
        None => Err(Error::refused(format!("no reply draft {id}"))),
    }
}

/// The model ref a draft, a refusal, a done note and an acknowledgement run on, and the setting it comes from:
/// `replies.model`, else `models.default`, else `mimic/auto`.
pub fn model_ref(db: &Db) -> Result<(&'static str, String), Error> {
    let stored = stored_text(db, REPLIES_MODEL, "")?;
    if !stored.is_empty() {
        return Ok((REPLIES_MODEL, stored));
    }
    let default = stored_text(db, DEFAULT_MODEL, "")?;
    Ok((
        DEFAULT_MODEL,
        if default.is_empty() {
            DEFAULT_MODEL_FALLBACK.to_owned()
        } else {
            default
        },
    ))
}

/// [`model_ref`] resolved for Mimic; a stored ref Mimic cannot be called with is refused naming its setting.
pub fn model_of(db: &Db) -> Result<(String, ModelTarget), Error> {
    let (setting, model) = model_ref(db)?;
    let target = ModelTarget::parse(setting, &model)?;
    Ok((model, target))
}

/// A Mimic that cannot be reached or is not set up is a service the request needs, not a refusal of it: 503 on a route.
pub(crate) fn mimic_down(e: Error) -> Error {
    match e {
        Error::Refused { message, .. }
            if message.starts_with("Mimic unreachable at ")
                || message.starts_with("Mimic is not set up") =>
        {
            Error::Unavailable(message)
        }
        other => other,
    }
}

/// What a draft run goes through: Mimic, the reads of the cited conversation and the chat lookup.
#[derive(Clone)]
pub struct DraftDeps {
    pub mimic: MimicClient,
    pub fetch: FetchDeps,
    pub chats: ChatDeps,
}

impl std::fmt::Debug for DraftDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DraftDeps").finish_non_exhaustive()
    }
}

/// The model's `{"options": […]}`, one code fence allowed around it.
pub fn parse_options(stdout: &str) -> Result<Vec<String>, Error> {
    // `json_reply`'s only failure is TS's `ModelFailed`, which a draft reports as its own `DraftFailed` (the same
    // refusal, exit 2).
    let parsed = json_reply(stdout)?;
    let items = parsed
        .as_object()
        .and_then(|object| object.get("options"))
        .and_then(Value::as_array)
        .and_then(|items| items.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
        .ok_or_else(|| draft_failed("the model did not answer {\"options\": [...]}"))?;
    let options: Vec<String> = items
        .into_iter()
        .map(|option| js_trim(option).to_owned())
        .filter(|option| !option.is_empty())
        .collect();
    if options.is_empty() {
        return Err(draft_failed("the model answered no option"));
    }
    Ok(options)
}

/// The previous draft and the change the user asked of it.
#[derive(Debug, Clone, Copy)]
pub struct Revision<'a> {
    pub body: &'a str,
    pub instruction: &'a str,
}

/// Everything the drafting prompt is made of.
#[derive(Debug, Clone, Copy)]
pub struct PromptInput<'a> {
    /// The `reply-draft` prompt that runs.
    pub template: &'a str,
    pub voice: &'a str,
    pub target: &'a Target,
    pub todo: &'a Todo,
    pub conversation: Option<&'a Conversation>,
    pub read_error: Option<&'a str>,
    pub revision: Option<Revision<'a>>,
}

/// The drafting prompt: `input.template` (the `reply-draft` prompt) filled with the voice, the conversation and the
/// revision, if any.
pub fn build_prompt(input: &PromptInput<'_>) -> Result<String, Error> {
    let PromptInput {
        template,
        voice,
        target,
        todo,
        conversation,
        read_error,
        revision,
    } = *input;
    let lines: Vec<String> = conversation
        .map_or_default(|c| c.lines.as_slice())
        .iter()
        .map(|l| format!("{}: {}", l.sender, l.text))
        .collect();
    let count = if revision.is_some() {
        "exactly one reply".to_owned()
    } else {
        format!("one to {OPTIONS_MAX} distinct replies")
    };
    let conversation = if lines.is_empty() {
        let why = match read_error {
            Some(error) if !error.is_empty() => format!(": {error}"),
            _ => String::new(),
        };
        format!("(the message could not be read{why}; draft from the triage note alone)")
    } else {
        lines.join("\n")
    };
    let mut values: Values = [
        ("VOICE", js_trim(voice).to_owned()),
        ("CHANNEL", target.channel.clone()),
        ("RECIPIENT", target.recipient.clone()),
        ("NOTE", todo.text.clone()),
        ("CONVERSATION", conversation),
        ("COUNT", count),
        (
            "PREVIOUS",
            revision.map_or_else(String::new, |r| r.body.to_owned()),
        ),
        (
            "CHANGE",
            revision.map_or_else(String::new, |r| r.instruction.to_owned()),
        ),
    ]
    .into_iter()
    .map(|(n, v)| (n.to_owned(), TemplateValue::Text(v)))
    .collect();
    values.insert("REVISING".to_owned(), revision.is_some().into());
    render(template, &values, "the reply-draft prompt")
}

/// What `reply-draft` asks.
#[derive(Debug, Clone, Default)]
pub struct DraftRequest {
    pub id: String,
    /// Revise this draft with `instruction`; absent: version 1, or the drafts already there.
    pub parent: Option<i64>,
    pub instruction: Option<String>,
}

/// `{drafts, target}`, in TS's key order.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DraftResult {
    pub drafts: Vec<Draft>,
    pub target: Target,
}

fn locked(db: &Mutex<Db>) -> MutexGuard<'_, Db> {
    db.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The chat of a `WhatsApp`/iMessage target: recorded, or looked up now and written for next time.
async fn chat_of(
    db: &Mutex<Db>,
    source: &TodoSource,
    deps: &ChatDeps,
) -> Result<Option<String>, Error> {
    let Some(channel) = ChatChannel::parse(&source.channel) else {
        return Ok(source.chat.clone());
    };
    if source.chat.is_some() {
        return Ok(source.chat.clone());
    }
    match lookup_chat(channel, &source.msg_id, source.msg_ts, deps).await? {
        ChatLookup::Chat(chat) => {
            set_chat(&locked(db), &source.channel, &source.msg_id, &chat)?;
            Ok(Some(chat))
        }
        ChatLookup::Unresolved(_) => Ok(None),
    }
}

fn resolve_target(db: &Db, id: &str, now: f64) -> Result<(Todo, TodoSource), Error> {
    let todo = resolve_todo_id(db, id, now)?;
    match pick_target(&todo).cloned() {
        Some(source) => Ok((todo, source)),
        None => Err(Error::refused(format!(
            "todo {} cites no message: nothing to reply to",
            todo.id
        ))),
    }
}

/// The draft a revision starts from, checked: it answers this todo's reply, it is still open, and the instruction is
/// there and short enough. A refusal names what is wrong.
fn revision_parent(
    db: &Db,
    parent: i64,
    instruction: Option<&str>,
    todo: &Todo,
    target: &Target,
) -> Result<Draft, Error> {
    let parent = read_draft(db, parent)?;
    if parent.todo_id != todo.id
        || parent.channel != target.channel
        || parent.msg_id != target.msg_id
    {
        return Err(Error::refused(format!(
            "draft {} is not a draft of todo {}'s reply",
            parent.id, todo.id
        )));
    }
    if let Some(decision @ (Decision::Sending | Decision::Sent | Decision::Copied)) =
        parent.decision
    {
        return Err(Error::refused(format!(
            "draft {} is {}: nothing left to revise",
            parent.id,
            decision.as_str()
        )));
    }
    let instruction = js_trim(instruction.unwrap_or(""));
    if instruction.is_empty() {
        return Err(Error::refused("a revision needs --instruction"));
    }
    if instruction.chars().count() > INSTRUCTION_MAX {
        return Err(Error::refused(format!(
            "--instruction is longer than {INSTRUCTION_MAX} characters"
        )));
    }
    Ok(parent)
}

/// The cited conversation, or why it could not be read: a draft still goes ahead from the triage note alone.
pub(crate) async fn conversation_of(
    db: &Mutex<Db>,
    source: &TodoSource,
    deps: &DraftDeps,
) -> (Option<Conversation>, Option<String>) {
    let read = async {
        let chat = chat_of(db, source, &deps.chats).await?;
        read_conversation(source, chat.as_deref(), &deps.fetch).await
    };
    match read.await {
        Ok(conversation) => (Some(conversation), None),
        Err(e) => (None, Some(e.message().to_owned())),
    }
}

/// What one draft run writes: the options of one version, under the parent and instruction it answers.
struct DraftRows<'a> {
    todo: &'a Todo,
    target: &'a Target,
    parent: Option<&'a Draft>,
    instruction: Option<&'a str>,
    options: &'a [String],
    model: &'a str,
    at: f64,
}

/// The options as one new version: 1 for a first draft, the next free version for a revision. Two panels drafting
/// version 1 at once: the unique index refuses the second, which then shows the first one's.
fn insert_drafts(db: &Db, rows: &DraftRows<'_>) -> Result<(), Error> {
    let written = db.tx(|conn| -> rusqlite::Result<()> {
        let version = match rows.parent {
            Some(_) => {
                let newest: Option<i64> = conn.query_row(
                    "SELECT max(version) AS v FROM reply_drafts WHERE todo_id=? AND channel=? AND msg_id=?",
                    params![rows.todo.id, rows.target.channel, rows.target.msg_id],
                    |r| r.get(0),
                )?;
                newest.unwrap_or(0).saturating_add(1)
            }
            None => 1,
        };
        for (option, body) in (1_i64..).zip(rows.options) {
            conn.execute(
                "INSERT INTO reply_drafts (todo_id, channel, msg_id, recipient, version, option, parent_id,
                   instruction, body, model, created_ts)
                 VALUES (?,?,?,?,?,?,?,?,?,?,?)",
                params![
                    rows.todo.id,
                    rows.target.channel,
                    rows.target.msg_id,
                    rows.target.recipient,
                    version,
                    option,
                    rows.parent.map(|p| p.id),
                    rows.instruction,
                    body,
                    rows.model,
                    rows.at,
                ],
            )?;
        }
        Ok(())
    });
    match written {
        Ok(()) => Ok(()),
        Err(rusqlite::Error::SqliteFailure(_, Some(message)))
            if rows.parent.is_none() && message.contains("UNIQUE constraint") =>
        {
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// `vigie todo reply-draft`: the drafts already there, or one new version from one model call.
pub async fn draft(
    db: &Mutex<Db>,
    request: &DraftRequest,
    voice: &Voice,
    deps: &DraftDeps,
    clock: &dyn Clock,
) -> Result<DraftResult, Error> {
    let (model, callable, todo, source, target, parent) = {
        let db = locked(db);
        let (todo, source) = resolve_target(&db, &request.id, clock.now())?;
        let target = target_of(&source);
        let parent = match request.parent {
            None => {
                let held = drafts_of(&db, &todo.id, &target.channel, &target.msg_id)?;
                if !held.is_empty() {
                    return Ok(DraftResult {
                        drafts: held,
                        target,
                    });
                }
                None
            }
            Some(id) => Some(revision_parent(
                &db,
                id,
                request.instruction.as_deref(),
                &todo,
                &target,
            )?),
        };
        let (model, callable) = model_of(&db)?;
        (model, callable, todo, source, target, parent)
    };
    let template = effective(&locked(db), "reply-draft")?;
    let (conversation, read_error) = conversation_of(db, &source, deps).await;
    let instruction = parent
        .as_ref()
        .map(|_| js_trim(request.instruction.as_deref().unwrap_or("")).to_owned());
    let revision = match (&parent, &instruction) {
        (Some(parent), Some(instruction)) if !instruction.is_empty() => Some(Revision {
            body: &parent.body,
            instruction,
        }),
        _ => None,
    };
    let prompt = build_prompt(&PromptInput {
        template: &template,
        voice: voice.as_str(),
        target: &target,
        todo: &todo,
        conversation: conversation.as_ref(),
        read_error: read_error.as_deref(),
        revision,
    })?;
    let stdout = deps
        .mimic
        .text(&callable, &prompt, DRAFT_MAX_TOKENS, DRAFT_TIMEOUT)
        .await
        .map_err(mimic_down)?;
    let mut options = parse_options(&stdout)?;
    options.truncate(if parent.is_some() { 1 } else { OPTIONS_MAX });
    let db = locked(db);
    insert_drafts(
        &db,
        &DraftRows {
            todo: &todo,
            target: &target,
            parent: parent.as_ref(),
            instruction: instruction.as_deref(),
            options: &options,
            model: &model,
            at: clock.now(),
        },
    )?;
    Ok(DraftResult {
        drafts: drafts_of(&db, &todo.id, &target.channel, &target.msg_id)?,
        target,
    })
}

/// What a decision goes through: the reads and the send of the cited message's channel, and the chat lookup.
#[derive(Clone)]
pub struct DecideDeps {
    pub fetch: FetchDeps,
    pub send: SendDeps,
    pub chats: ChatDeps,
}

impl std::fmt::Debug for DecideDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecideDeps").finish_non_exhaustive()
    }
}

/// What `reply-decide` answers: `{draft, todo_state}`, and on `copied` `{body, draft, reason, todo_state}` (the body
/// the panel puts on the clipboard, and why it wasn't sent), in TS's key order.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DecideResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    pub draft: Draft,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub todo_state: String,
}

/// What `reply-decide` was told.
#[derive(Debug, Clone, Copy)]
pub struct DecideRequest {
    pub draft: i64,
    pub yes: bool,
}

/// The fields `setDecision` writes; every field not named is cleared (TS writes null for it).
struct Decided<'a> {
    decision: Decision,
    decided_ts: Option<f64>,
    sent_id: Option<&'a str>,
    error: Option<&'a str>,
}

fn set_decision(db: &Db, id: i64, fields: &Decided<'_>) -> Result<(), Error> {
    db.conn().execute(
        "UPDATE reply_drafts SET decision=?, decided_ts=?, sent_id=?, error=? WHERE id=?",
        params![
            fields.decision.as_str(),
            fields.decided_ts,
            fields.sent_id,
            fields.error,
            id
        ],
    )?;
    Ok(())
}

/// No: the draft is declined, the todo keeps its state. A `sending` row may be declined: that clears a dead send.
fn decline(db: &Db, row: &Draft, now: f64) -> Result<DecideResult, Error> {
    if let Some(decision) = row.decision
        && decision != Decision::Sending
    {
        return Err(Error::refused(format!(
            "draft {} is already {}",
            row.id,
            decision.as_str()
        )));
    }
    set_decision(
        db,
        row.id,
        &Decided {
            decision: Decision::Declined,
            decided_ts: Some(now),
            sent_id: None,
            error: None,
        },
    )?;
    Ok(DecideResult {
        body: None,
        draft: read_draft(db, row.id)?,
        reason: None,
        todo_state: resolve_todo_id(db, &row.todo_id, now)?.state,
    })
}

/// Claim the draft for its send: nothing else of its target may be sending, sent or copied.
fn claim(db: &Db, row: &Draft) -> Result<(), Error> {
    db.tx(|_| -> Result<(), Error> {
        let fresh = read_draft(db, row.id)?;
        if let Some(decision) = fresh.decision {
            return Err(Error::refused(format!(
                "draft {} is already {}",
                row.id,
                decision.as_str()
            )));
        }
        let held = drafts_of(db, &row.todo_id, &row.channel, &row.msg_id)?;
        let busy = held.iter().find(|d| {
            matches!(
                d.decision,
                Some(Decision::Sending | Decision::Sent | Decision::Copied)
            )
        });
        if let Some(busy) = busy {
            return Err(Error::refused(match busy.decision {
                Some(Decision::Sending) => format!(
                    "a send of v{} did not finish: check {} before sending again (clear it with --decision no on draft {})",
                    busy.version, busy.channel, busy.id
                ),
                other => format!(
                    "v{} of this reply is already {}",
                    busy.version,
                    other.map_or("", Decision::as_str)
                ),
            }));
        }
        set_decision(
            db,
            row.id,
            &Decided {
                decision: Decision::Sending,
                decided_ts: None,
                sent_id: None,
                error: None,
            },
        )
    })
}

/// The send itself: the cited message's chat, its conversation (read again, for the thread a reply lands in) and the
/// body on its channel. A failure is the message that fails the draft.
async fn deliver(
    db: &Mutex<Db>,
    row: &Draft,
    todo: &Todo,
    deps: &DecideDeps,
) -> Result<SendResult, Error> {
    let Some(source) = todo
        .sources
        .iter()
        .find(|s| s.channel == row.channel && s.msg_id == row.msg_id)
    else {
        return Err(Error::internal(format!(
            "todo {} no longer cites {} {}",
            todo.id, row.channel, row.msg_id
        )));
    };
    deliver_to(db, source, &row.body, deps).await
}

/// `body` sent as a reply to `source`: its chat, its conversation (read again, for the thread a reply lands in), then
/// the send on its channel, or the copy where Vigie can't send.
pub(crate) async fn deliver_to(
    db: &Mutex<Db>,
    source: &TodoSource,
    body: &str,
    deps: &DecideDeps,
) -> Result<SendResult, Error> {
    let chat = chat_of(db, source, &deps.chats).await?;
    let read = read_conversation(source, chat.as_deref(), &deps.fetch).await;
    send(
        &SendTarget {
            source,
            chat: chat.as_deref(),
            conversation: read.as_ref().ok(),
            read_error: read.as_ref().err().map(Error::message),
        },
        body,
        &deps.send,
    )
    .await
}

/// Yes: claim, send (or copy), then close the todo.
async fn accept(
    db: &Mutex<Db>,
    row: &Draft,
    deps: &DecideDeps,
    clock: &dyn Clock,
) -> Result<DecideResult, Error> {
    claim(&locked(db), row)?;
    // The todo is read before the send, as TS does: its vanishing is the send's failure.
    let todo = resolve_todo_id(&locked(db), &row.todo_id, clock.now());
    let sent = match todo {
        Ok(todo) => deliver(db, row, &todo, deps)
            .await
            .map(|outcome| (todo, outcome)),
        Err(e) => Err(e),
    };
    let (todo, outcome) = match sent {
        Ok(sent) => sent,
        Err(e) => {
            let error = e.message().to_owned();
            set_decision(
                &locked(db),
                row.id,
                &Decided {
                    decision: Decision::Failed,
                    decided_ts: Some(clock.now()),
                    sent_id: None,
                    error: Some(&error),
                },
            )?;
            return Err(send_failed(&e, format!("{}: {error}", row.channel), 2));
        }
    };
    let (copied, sent_id) = match &outcome {
        SendResult::Copied(reason) => (Some(reason.as_str()), None),
        SendResult::Sent(id) => (None, Some(id.as_str())),
    };
    let db = locked(db);
    set_decision(
        &db,
        row.id,
        &Decided {
            decision: if copied.is_none() {
                Decision::Sent
            } else {
                Decision::Copied
            },
            decided_ts: Some(clock.now()),
            sent_id,
            error: None,
        },
    )?;
    let note = format!(
        "{} v{}",
        if copied.is_none() {
            "replied"
        } else {
            "copied"
        },
        row.version
    );
    let state = match set_todo_state(&db, &todo.id, "done", Some(&note), clock.now()) {
        Ok(closed) => closed.state,
        Err(e) => {
            return Err(draft_failed(format!(
                "draft {} is {}, but todo {} could not be closed: {}",
                row.id,
                if copied.is_none() { "sent" } else { "copied" },
                todo.id,
                e.message()
            )));
        }
    };
    let draft = read_draft(&db, row.id)?;
    Ok(match copied {
        None => DecideResult {
            body: None,
            draft,
            reason: None,
            todo_state: state,
        },
        Some(reason) => DecideResult {
            body: Some(row.body.clone()),
            draft,
            reason: Some(reason.to_owned()),
            todo_state: state,
        },
    })
}

/// `vigie todo reply-decide`: Yes sends (or copies), No declines.
pub async fn decide(
    db: &Mutex<Db>,
    request: &DecideRequest,
    deps: &DecideDeps,
    clock: &dyn Clock,
) -> Result<DecideResult, Error> {
    let row = {
        let db = locked(db);
        read_draft(&db, request.draft)?
    };
    if request.yes {
        accept(db, &row, deps, clock).await
    } else {
        decline(&locked(db), &row, clock.now())
    }
}
