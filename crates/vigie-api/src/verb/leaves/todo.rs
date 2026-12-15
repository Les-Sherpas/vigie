//! `vigie todo add|list|postpone|set-title|set-state|undo|reply-draft|reply-decide|resolve-chats|set-level|reset`, the
//! scans' triage list.
//!
//! `reply-draft` and `reply-decide` draft and send suggested replies through `vigie_actions::{replies, reply_deps}`.

use serde_json::Value;
use vigie_actions::chat::{ChatOutcome, resolve_chats};
use vigie_actions::replies::{DecideRequest, DraftRequest, decide, draft};
use vigie_actions::voice::Voice;
use vigie_channels::channels::time::date_parse;
use vigie_core::Error;
use vigie_core::citation::MESSAGE_SOURCES;
use vigie_core::ids::pad_id;
use vigie_core::iso::iso;
use vigie_core::json::{js_trim, stringify};
use vigie_core::levels::parse_level;
use vigie_store::query::{DEFAULT_SORT, MAX_LIMIT, filters, page, parse_sort};
use vigie_store::reset::{ResetPlan, reset_todos};
use vigie_store::sources::BARE_SOURCES;
use vigie_store::store::{
    NewTodo, Todo, TodoSource, add_todo, postpone_todo, set_todo_level, set_todo_state,
    set_todo_title, undo_todo,
};

use crate::verb::gate::{Gate, recorded_by, require_main};
use crate::verb::{Ctx, Output, json, todo_json};

/// What every todo gate tells a session it refuses: a finding goes to the main session, never onto the list or the queue.
const TO_MAIN: &str =
    "a finding worth a todo goes to the main session, which adds it with `vigie todo add`";

/// The main session gate on creating a todo.
const GATE: Gate = Gate {
    does: "creates todos",
    instead: TO_MAIN,
};

/// The gate on moving a todo's level: the main session's alone.
const LEVEL: Gate = Gate {
    does: "sets todo levels",
    instead: TO_MAIN,
};

const FROM_KEYS: [&str; 6] = ["channel", "id", "permalink", "sender", "date", "chat"];

/// JSON.stringify of a string.
fn quoted(text: &str) -> String {
    stringify(&Value::String(text.to_owned()))
}

/// One todo as `vigie todo list` prints it when the panel is not asking for JSON.
fn todo_line(t: &Todo) -> Result<String, Error> {
    let until = match t.postponed_until {
        None => String::new(),
        Some(at) => format!(
            " (until {})",
            iso(Some(at)).ok_or_else(|| Error::internal("Invalid time value"))?
        ),
    };
    let note = if t.note.is_empty() {
        String::new()
    } else {
        format!(" — {}", t.note)
    };
    Ok(format!(
        "{}  {}{until}  {}{note}",
        pad_id(&t.id),
        t.state,
        t.title
    ))
}

/// `--from` values, one per message: `channel=…;id=…` and what the channel can name of it (`permalink`, `sender`,
/// `date`, an ISO 8601 instant, `chat`, the `WhatsApp` JID or iMessage chat id). A key outside that set, or a `--from`
/// with no channel or no id, is a usage error (the `Err` message) before anything is written.
fn parse_from(values: &[String]) -> Result<Vec<TodoSource>, String> {
    values.iter().map(|value| parse_one(value)).collect()
}

fn parse_one(value: &str) -> Result<TodoSource, String> {
    let mut fields: Vec<(&str, &str)> = Vec::new();
    for part in value.split(';') {
        if js_trim(part).is_empty() {
            continue;
        }
        let Some((key, rest)) = part.split_once('=') else {
            return Err(format!(
                "--from {}: {} is not key=value",
                quoted(value),
                quoted(part)
            ));
        };
        let key = js_trim(key);
        if !FROM_KEYS.contains(&key) {
            return Err(format!(
                "--from: unknown key {} ({})",
                quoted(key),
                FROM_KEYS.join(", ")
            ));
        }
        fields.retain(|(held, _)| *held != key);
        fields.push((key, rest));
    }
    let field = |name: &str| {
        fields
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| *value)
    };
    let channel = field("channel").unwrap_or("");
    let msg_id = field("id").unwrap_or("");
    if channel.is_empty() || msg_id.is_empty() {
        return Err(format!(
            "--from {}: channel= and id= are required",
            quoted(value)
        ));
    }
    let date = field("date").unwrap_or("");
    let msg_ts =
        if date.is_empty() {
            None
        } else {
            Some(date_parse(date).ok_or_else(|| {
                format!("--from: date {} is not an ISO 8601 instant", quoted(date))
            })?)
        };
    Ok(TodoSource {
        channel: channel.to_owned(),
        msg_id: msg_id.to_owned(),
        permalink: field("permalink").map(str::to_owned),
        sender: field("sender").map(str::to_owned),
        msg_ts,
        chat: field("chat")
            .filter(|chat| !chat.is_empty())
            .map(str::to_owned),
    })
}

pub(crate) fn add(ctx: Ctx) -> Result<Output, Error> {
    let sources = match parse_from(ctx.args.strs("from").unwrap_or_default()) {
        Ok(sources) => sources,
        Err(usage) => return Ok(Output::Usage(usage)),
    };
    let bare = ctx.args.str("source").map(str::to_owned);
    // `--source panel` is the panel's `s` key: the user's own hand on a row, not a session proposing. The trust boundary
    // is the keypress — a session forging the flag is out of this check's reach, and named in the brief.
    if bare.as_deref() != Some("panel") {
        require_main(&ctx.caller, &GATE)?;
    }
    if sources.is_empty() && bare.is_none() {
        return Ok(Output::Usage(format!(
            "the following arguments are required: --from (channel=<channel>;id=<message id>, {}), or --source {}",
            MESSAGE_SOURCES.join(", "),
            BARE_SOURCES.join("|")
        )));
    }
    let todo = NewTodo {
        recorded_by: recorded_by(&ctx.caller),
        title: ctx.required("title")?.to_owned(),
        text: ctx.required("text")?.to_owned(),
        source: bare,
        sources,
        level: None,
    };
    Ok(Output::Text(add_todo(&ctx.db(), &todo, ctx.now)?.id))
}

pub(crate) fn list(ctx: Ctx) -> Result<Output, Error> {
    let bands = match ctx.args.strs("band") {
        Some(wanted) => wanted.to_vec(),
        None if ctx.args.flag("all") => Vec::new(),
        None => vec!["needs".to_owned(), "hand".to_owned()],
    };
    let none: Vec<String> = Vec::new();
    let want = filters(
        &bands,
        &none,
        ctx.args.strs("source").unwrap_or(&none),
        ctx.args.strs("level").unwrap_or(&none),
        ctx.args.strs("state").unwrap_or(&none),
        ctx.args.str("q").unwrap_or_default(),
    )?;
    let sort = parse_sort(ctx.args.str("sort").unwrap_or_default(), &DEFAULT_SORT)?;
    let limit = ctx
        .args
        .int("limit")
        .map(|n| usize::try_from(n.max(0)).unwrap_or(MAX_LIMIT));
    let rows = page(&ctx.db(), &want, &sort, limit, 0, ctx.now)?;
    if ctx.args.flag("json") {
        let shown = rows
            .into_iter()
            .map(|todo| todo_json(todo, &ctx.caller))
            .collect::<Result<Vec<_>, _>>()?;
        return json(shown);
    }
    if rows.is_empty() {
        return Ok(Output::Text("No todos.".to_owned()));
    }
    Ok(Output::Text(
        rows.iter()
            .map(todo_line)
            .collect::<Result<Vec<_>, _>>()?
            .join("\n"),
    ))
}

pub(crate) fn postpone(ctx: Ctx) -> Result<Output, Error> {
    let todo = postpone_todo(
        &ctx.db(),
        ctx.required("id")?,
        ctx.required("for")?,
        ctx.now,
    )?;
    json(todo_json(todo, &ctx.caller)?)
}

pub(crate) fn set_title(ctx: Ctx) -> Result<Output, Error> {
    let todo = set_todo_title(
        &ctx.db(),
        ctx.required("id")?,
        ctx.required("title")?,
        ctx.now,
    )?;
    json(todo_json(todo, &ctx.caller)?)
}

pub(crate) async fn set_state(ctx: Ctx) -> Result<Output, Error> {
    let todo = set_todo_state(
        &ctx.db(),
        ctx.required("id")?,
        ctx.required("state")?,
        ctx.args.str("note"),
        ctx.now,
    )?;
    json(todo_json(todo, &ctx.caller)?)
}

pub(crate) async fn resolve_chats_verb(ctx: Ctx) -> Result<Output, Error> {
    let chats = ctx.actions()?.clients()?.decide.chats;
    let outcomes = resolve_chats(&ctx.deps.db, &chats, ctx.args.flag("apply")).await?;
    Ok(Output::Json(Value::Array(
        outcomes.iter().map(ChatOutcome::to_json).collect(),
    )))
}

pub(crate) async fn reply_draft_verb(ctx: Ctx) -> Result<Output, Error> {
    let request = DraftRequest {
        id: ctx.required("id")?.to_owned(),
        parent: ctx.args.int("draft"),
        instruction: ctx.args.str("instruction").map(str::to_owned),
    };
    let voice = Voice::required(ctx.voice.as_deref())?;
    let live = ctx.actions()?.clients()?;
    json(
        draft(
            &ctx.deps.db,
            &request,
            &voice,
            &live.draft,
            ctx.deps.clock.as_ref(),
        )
        .await?,
    )
}

pub(crate) async fn reply_decide_verb(ctx: Ctx) -> Result<Output, Error> {
    let request = DecideRequest {
        draft: ctx.required_int("draft")?,
        yes: ctx.required("decision")? == "yes",
    };
    let live = ctx.actions()?.clients()?;
    json(
        decide(
            &ctx.deps.db,
            &request,
            &live.decide,
            ctx.deps.clock.as_ref(),
        )
        .await?,
    )
}

pub(crate) fn undo(ctx: Ctx) -> Result<Output, Error> {
    let todo = undo_todo(&ctx.db(), ctx.required("id")?, ctx.now)?;
    json(todo_json(todo, &ctx.caller)?)
}

pub(crate) fn set_level(ctx: Ctx) -> Result<Output, Error> {
    require_main(&ctx.caller, &LEVEL)?;
    let todo = set_todo_level(
        &ctx.db(),
        ctx.required("id")?,
        parse_level(ctx.required("level")?)?,
        ctx.now,
    )?;
    Ok(Output::Text(todo_line(&todo)?))
}

pub(crate) fn reset(ctx: Ctx) -> Result<Output, Error> {
    let plan = ResetPlan {
        since: date_parse(ctx.required("since")?).unwrap_or(f64::NAN),
        channels: ctx
            .required("channels")?
            .split(',')
            .map(js_trim)
            .filter(|channel| !channel.is_empty())
            .map(str::to_owned)
            .collect(),
    };
    json(reset_todos(
        &ctx.db(),
        &plan,
        ctx.now,
        ctx.args.flag("yes"),
    )?)
}
