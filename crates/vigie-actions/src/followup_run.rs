//! Carrying out a todo's follow-ups (`followups`), each only on the user's confirmation in their panel.
//!
//! - A **decision**: [`draft_answer`] writes their reply for the answer they picked (Yes or No), in their voice, with the
//!   reply drafts' model call and the `reply-draft` prompt; they edit it, and [`send_answer`] sends what they
//!   confirmed on the message's channel (or answers it copied where Vigie can't send there), then closes the todo,
//!   as `reply-decide` does.
//! - A **calendar** change is carried out by vigied itself: the user's confirmation records the order (a token, `looking` or
//!   `sending`) and spawns [`run_order`] as a tokio task ([`crate::followup_order`]), which runs the `calendar-order`
//!   prompt through the calendar tool loop of `vigie-model` against the payload's Google MCP server (`google-workspace`,
//!   `google-perso`), reads its report and records it ([`record_result`]). [`look_up`] orders it to find the event an
//!   update or a delete acts on, so the confirmation shows it; [`apply`] orders the change the user confirmed. An order with
//!   no report after [`STALL_SECONDS`] (a `vigied` restart drops running orders) can be sent again. A retried create
//!   finds the event the first one made by the marker it carries in its description, so it never makes two.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use vigie_core::digest::{hex, random_bytes};
use vigie_core::json::js_trim;
use vigie_core::template::{TemplateValue, Values, render};
use vigie_core::{Clock, Error};
use vigie_db::Db;
use vigie_model::{
    ACK_MAX_TOKENS, ACK_TIMEOUT, CalendarOrder, DRAFT_MAX_TOKENS, DRAFT_TIMEOUT, MimicClient,
    Report,
};
use vigie_store::followups::{
    CalendarSpec, Change, CommitmentSpec, DecisionSpec, Followup, Op, Origin, Spec, State, insert,
    open_done_reply, read, transition,
};
use vigie_store::prompts::effective;
use vigie_store::store::{commit_todo, resolve_todo_id, set_todo_state};

use super::channels::send_failed;
use super::followup_order::{OrderDeps, start};
use super::replies::{
    DecideDeps, DraftDeps, PromptInput, Target, build_prompt, conversation_of, deliver_to,
    mimic_down, model_of, parse_options, target_of,
};
use super::reply_send::SendResult;
use super::voice::Voice;

/// An order whose run has not reported this long after it went out is shown stalled, and may be sent again.
pub const STALL_SECONDS: f64 = 600.0;
/// The longest answer the user may send, in characters.
pub const BODY_MAX: usize = 10_000;
/// Who a calendar order is recorded as sent to: the scout column's value.
pub const EXECUTOR: &str = "vigie";

fn locked(db: &Mutex<Db>) -> MutexGuard<'_, Db> {
    db.lock().unwrap_or_else(PoisonError::into_inner)
}

fn decision_of(f: &Followup) -> Result<&DecisionSpec, Error> {
    f.decision
        .as_ref()
        .ok_or_else(|| Error::refused(format!("follow-up {} is not a yes/no decision", f.id)))
}

fn calendar_of(f: &Followup) -> Result<&CalendarSpec, Error> {
    f.calendar
        .as_ref()
        .ok_or_else(|| Error::refused(format!("follow-up {} is not a calendar change", f.id)))
}

fn commitment_of(f: &Followup) -> Result<&CommitmentSpec, Error> {
    f.commitment
        .as_ref()
        .ok_or_else(|| Error::refused(format!("follow-up {} is not a commitment", f.id)))
}

const fn answer_word(yes: bool) -> &'static str {
    if yes { "yes" } else { "no" }
}

/// The language a commitment's answers are written in, as the drafting prompt names it.
fn language_name(code: &str) -> &'static str {
    if code == "fr" { "French" } else { "English" }
}

/// The longest acknowledgement Accept sends, in words: the user asked for a very short one.
pub const ACK_WORDS_MAX: usize = 8;

/// What [`draft_answer`] and [`draft_refusal`] answer: the follow-up holding the draft, and who it goes to.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Drafted {
    pub followup: Followup,
    pub target: Target,
}

/// Refuse a follow-up that is not `open` or `failed`: nothing left to answer.
fn answerable(f: &Followup) -> Result<(), Error> {
    if matches!(f.state, State::Open | State::Failed) {
        return Ok(());
    }
    Err(Error::refused(format!(
        "follow-up {} is {}: nothing to answer",
        f.id,
        f.state.as_str()
    )))
}

/// A model call's room for the answer and its deadline.
#[derive(Debug, Clone, Copy)]
struct Budget {
    max_tokens: u64,
    timeout: Duration,
}

/// Decision, refusal and done-note drafts.
const DRAFT: Budget = Budget {
    max_tokens: DRAFT_MAX_TOKENS,
    timeout: DRAFT_TIMEOUT,
};
/// A commitment's acknowledgement.
const ACK: Budget = Budget {
    max_tokens: ACK_MAX_TOKENS,
    timeout: ACK_TIMEOUT,
};

/// One reply in the user's voice to the follow-up's message: one model call with the `reply-draft` prompt and
/// the voice sent with the request, the todo's note followed by `brief` (what the reply must say). `check` refuses the wrong follow-up
/// before any run. Answers the reply and who it goes to; nothing is written or sent.
async fn draft_one(
    db: &Mutex<Db>,
    id: i64,
    check: impl FnOnce(&Followup) -> Result<String, Error>,
    budget: Budget,
    voice: &Voice,
    deps: &DraftDeps,
    clock: &dyn Clock,
) -> Result<(String, Target), Error> {
    let (followup, todo, (_, model), template, brief) = {
        let db = locked(db);
        let followup = read(&db, id)?.followup;
        let brief = check(&followup)?;
        answerable(&followup)?;
        let todo = resolve_todo_id(&db, &followup.todo_id, clock.now())?;
        let model = model_of(&db)?;
        (followup, todo, model, effective(&db, "reply-draft")?, brief)
    };
    let target = recipient_of(&followup);
    let (conversation, read_error) = conversation_of(db, &followup.target, deps).await;
    let mut noted = todo.clone();
    noted.text = format!("{}\n\n{brief}", todo.text);
    let prompt = build_prompt(&PromptInput {
        template: &template,
        voice: voice.as_str(),
        target: &target,
        todo: &noted,
        conversation: conversation.as_ref(),
        read_error: read_error.as_deref(),
        revision: None,
    })?;
    let stdout = deps
        .mimic
        .text(&model, &prompt, budget.max_tokens, budget.timeout)
        .await
        .map_err(mimic_down)?;
    Ok((parse_options(&stdout)?.swap_remove(0), target))
}

/// Who an answer goes to: the message's sender, or for a commitment the user made in their own message, the person they made
/// it to, as the message named them.
fn recipient_of(f: &Followup) -> Target {
    let mut target = target_of(&f.target);
    if let Some(to) = f
        .commitment
        .as_ref()
        .filter(|c| c.origin == Origin::Made)
        .and_then(|c| c.to.clone())
    {
        target.recipient = to;
    }
    target
}

/// The user did what they committed to: draft the message telling its person so, in their voice and the thread's language, as
/// a `done` follow-up on the commitment's message (`commitment_id` is the commitment follow-up; an unsent done reply
/// already there is drafted again). Refused unless its todo is done. Nothing is sent.
pub async fn draft_done(
    db: &Mutex<Db>,
    commitment_id: i64,
    voice: &Voice,
    deps: &DraftDeps,
    clock: &dyn Clock,
) -> Result<Drafted, Error> {
    let id = {
        let db = locked(db);
        let commitment = read(&db, commitment_id)?.followup;
        let spec = commitment_of(&commitment)?;
        if commitment.kind != "commitment" {
            return Err(Error::refused(format!(
                "follow-up {commitment_id} is not a commitment"
            )));
        }
        let todo = resolve_todo_id(&db, &commitment.todo_id, clock.now())?;
        if todo.state != "done" {
            return Err(Error::refused(format!(
                "todo {} is {}: mark it done before telling them it is",
                todo.id, todo.state
            )));
        }
        match open_done_reply(&db, &todo.id)? {
            Some(held) => held.id,
            None => insert(
                &db,
                &todo.id,
                &commitment.target,
                &Spec::Done(spec.clone()),
                clock.now(),
            )?,
        }
    };
    let (body, target) = draft_one(
        db,
        id,
        |f| {
            let spec = commitment_of(f)?;
            Ok(format!(
                "The user did what they said they would: {}. Write a short message, in {}, in their voice, telling them it is \
                 done; say only what is done, no new promise.",
                spec.ask,
                language_name(&spec.language)
            ))
        },
        DRAFT,
        voice,
        deps,
        clock,
    )
    .await?;
    store_draft(db, id, "yes", &body, None, clock)?;
    Ok(Drafted {
        followup: read(&locked(db), id)?.followup,
        target,
    })
}

/// Draft the user's reply for `yes` (else no) to a decision, told the question, their answer and what it tells the sender.
/// Nothing is sent.
pub async fn draft_answer(
    db: &Mutex<Db>,
    id: i64,
    yes: bool,
    voice: &Voice,
    deps: &DraftDeps,
    clock: &dyn Clock,
) -> Result<Drafted, Error> {
    let (body, target) = draft_one(
        db,
        id,
        |f| {
            let decision = decision_of(f)?;
            Ok(format!(
                "The user's answer to \"{}\": {}. Their reply tells them: {}",
                decision.question,
                if yes { "Yes" } else { "No" },
                if yes { &decision.yes } else { &decision.no }
            ))
        },
        DRAFT,
        voice,
        deps,
        clock,
    )
    .await?;
    store_draft(db, id, answer_word(yes), &body, None, clock)?;
    Ok(Drafted {
        followup: read(&locked(db), id)?.followup,
        target,
    })
}

/// The longest reason the user may give a refusal, in characters.
pub const COMMENT_MAX: usize = 1000;

/// Draft the user's refusal of a commitment, in the thread's language, with `comment` (their reason, in their words) as its
/// reason. Each call replaces the draft; nothing is sent.
pub async fn draft_refusal(
    db: &Mutex<Db>,
    id: i64,
    comment: &str,
    voice: &Voice,
    deps: &DraftDeps,
    clock: &dyn Clock,
) -> Result<Drafted, Error> {
    let comment = js_trim(comment);
    if comment.chars().count() > COMMENT_MAX {
        return Err(Error::refused(format!(
            "the comment is longer than {COMMENT_MAX} characters"
        )));
    }
    let (body, target) = draft_one(
        db,
        id,
        |f| {
            let ask = commitment_of(f)?;
            let reason = if comment.is_empty() {
                "They give no reason: do not invent one.".to_owned()
            } else {
                format!("Their reason, in their words (say it, do not quote it): {comment}")
            };
            Ok(format!(
                "The user declines what they were asked to take on: {}. Write a short, polite refusal, in {}. {reason}",
                ask.ask,
                language_name(&ask.language)
            ))
        },
        DRAFT,
        voice,
        deps,
        clock,
    )
    .await?;
    store_draft(db, id, "no", &body, Some(comment), clock)?;
    Ok(Drafted {
        followup: read(&locked(db), id)?.followup,
        target,
    })
}

/// The answer a draft is asked for: `yes` or `no` to a decision, a commitment's refusal (`no`), or `done` to tell its
/// person a done commitment is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    Done,
}

impl Answer {
    /// `yes`, `no` or `done`.
    pub fn parse(word: &str) -> Option<Answer> {
        match word {
            "yes" => Some(Answer::Yes),
            "no" => Some(Answer::No),
            "done" => Some(Answer::Done),
            _ => None,
        }
    }
}

/// `followup-draft`: a decision's answer drafts for that answer; a commitment's `no` drafts its refusal, with `comment`
/// as its reason; a commitment's `done`, once its todo is done, drafts the message telling its person so.
pub async fn draft_for(
    db: &Mutex<Db>,
    id: i64,
    answer: Answer,
    comment: Option<&str>,
    voice: &Voice,
    deps: &DraftDeps,
    clock: &dyn Clock,
) -> Result<Drafted, Error> {
    let kind = read(&locked(db), id)?.followup.kind;
    if answer == Answer::Done {
        if comment.is_some() {
            return Err(Error::refused("--comment is a commitment refusal's reason"));
        }
        return draft_done(db, id, voice, deps, clock).await;
    }
    let yes = answer == Answer::Yes;
    if kind == "commitment" {
        if yes {
            return Err(Error::refused(format!(
                "follow-up {id}: Accept sends its own acknowledgement (followup-accept)"
            )));
        }
        return draft_refusal(db, id, comment.unwrap_or_default(), voice, deps, clock).await;
    }
    if comment.is_some() {
        return Err(Error::refused("--comment is a commitment refusal's reason"));
    }
    draft_answer(db, id, yes, voice, deps, clock).await
}

fn store_draft(
    db: &Mutex<Db>,
    id: i64,
    answer: &str,
    body: &str,
    comment: Option<&str>,
    clock: &dyn Clock,
) -> Result<(), Error> {
    transition(
        &locked(db),
        id,
        &[State::Open, State::Failed],
        State::Open,
        &Change {
            answer: Some(answer),
            draft: Some(body),
            comment,
            error: Some(None),
            ..Change::default()
        },
        clock.now(),
    )
}

/// What [`send_answer`] and [`accept`] answer: the follow-up, the todo's state, and when the answer could not be sent
/// there, the body for the clipboard and why.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Answered {
    pub followup: Followup,
    pub todo_state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// How the todo closes once its answer went out (or was copied): `copied` is why it could not be sent.
type Close<'a> = Box<dyn FnOnce(&Db, Option<&str>) -> Result<String, Error> + Send + 'a>;

/// Claim the follow-up (`open`/`failed` → `sending`), send `body` as a reply to its message (or copy it where Vigie
/// can't send there), then mark it done and run `close` on the todo. A failed send leaves it `failed` with the error and
/// the todo as it was.
async fn deliver(
    db: &Mutex<Db>,
    id: i64,
    (answer, body): (&str, &str),
    deps: &DecideDeps,
    close: Close<'_>,
    clock: &dyn Clock,
) -> Result<Answered, Error> {
    let followup = {
        let db = locked(db);
        let held = read(&db, id)?.followup;
        if held.state == State::Sending {
            return Err(Error::refused(format!(
                "a send of follow-up {id} did not finish: check {} before sending again, or dismiss it",
                held.target.channel
            )));
        }
        transition(
            &db,
            id,
            &[State::Open, State::Failed],
            State::Sending,
            &Change {
                answer: Some(answer),
                draft: Some(body),
                error: Some(None),
                ..Change::default()
            },
            clock.now(),
        )?;
        held
    };
    let sent = deliver_to(db, &followup.target, body, deps).await;
    let db = locked(db);
    let outcome = match sent {
        Ok(outcome) => outcome,
        Err(e) => {
            let error = e.message().to_owned();
            transition(
                &db,
                id,
                &[State::Sending],
                State::Failed,
                &Change {
                    error: Some(Some(&error)),
                    ..Change::default()
                },
                clock.now(),
            )?;
            return Err(send_failed(
                &e,
                format!("{}: {error}", followup.target.channel),
                2,
            ));
        }
    };
    let (result, copied) = match &outcome {
        SendResult::Sent(sent_id) => (json!({ "sent_id": sent_id }), None),
        SendResult::Copied(reason) => (json!({ "copied": reason }), Some(reason.clone())),
    };
    transition(
        &db,
        id,
        &[State::Sending],
        State::Done,
        &Change {
            result: Some(&result),
            ..Change::default()
        },
        clock.now(),
    )?;
    let todo_state = close(&db, copied.as_deref()).map_err(|e| {
        Error::refused_with(
            format!(
                "the answer is {}, but todo {} could not be updated: {}",
                if copied.is_none() { "sent" } else { "copied" },
                followup.todo_id,
                e.message()
            ),
            2,
        )
    })?;
    Ok(Answered {
        followup: read(&db, id)?.followup,
        todo_state,
        body: copied.as_ref().map(|_| body.to_owned()),
        reason: copied,
    })
}

/// A body the user confirmed: trimmed, not empty, at most [`BODY_MAX`] characters.
fn checked_body(body: &str) -> Result<&str, Error> {
    let body = js_trim(body);
    if body.is_empty() {
        return Err(Error::refused("an answer needs a body"));
    }
    if body.chars().count() > BODY_MAX {
        return Err(Error::refused(format!(
            "the answer is longer than {BODY_MAX} characters"
        )));
    }
    Ok(body)
}

/// Send `body`, the answer the user confirmed, as a reply to the follow-up's message, then close its todo. A decision's
/// answer is `yes` or no and the todo goes `done`; a commitment's is its refusal (`yes` is refused: Accept sends its
/// own) and the todo goes `cancelled`. Where Vigie can't send, the answer is copied: the body comes back for the
/// clipboard, with why.
pub async fn send_answer(
    db: &Mutex<Db>,
    id: i64,
    yes: bool,
    body: &str,
    deps: &DecideDeps,
    clock: &dyn Clock,
) -> Result<Answered, Error> {
    let body = checked_body(body)?;
    let (todo_id, refusal, done_reply) = {
        let db = locked(db);
        let held = read(&db, id)?.followup;
        let refusal = match held.kind {
            "decision" | "done" => false,
            "commitment" if !yes => true,
            "commitment" => {
                return Err(Error::refused(format!(
                    "follow-up {id}: Accept sends its own acknowledgement (followup-accept)"
                )));
            }
            _ => {
                return Err(Error::refused(format!(
                    "follow-up {id} is a calendar change: confirm it (followup-apply)"
                )));
            }
        };
        if held.kind == "done" && !yes {
            return Err(Error::refused(format!(
                "follow-up {id} tells them it is done: send it with --answer yes"
            )));
        }
        (held.todo_id, refusal, held.kind == "done")
    };
    let now = clock.now();
    let close: Close<'_> = Box::new(move |db: &Db, copied: Option<&str>| {
        // The todo is already done: telling them so changes nothing on it.
        if done_reply {
            return resolve_todo_id(db, &todo_id, now).map(|t| t.state);
        }
        let verb = if copied.is_none() {
            "answered"
        } else {
            "copied"
        };
        let (state, note) = if refusal {
            (
                "cancelled",
                if copied.is_none() {
                    "refused".to_owned()
                } else {
                    "copied refusal".to_owned()
                },
            )
        } else {
            ("done", format!("{verb} {}", answer_word(yes)))
        };
        set_todo_state(db, &todo_id, state, Some(&note), now).map(|t| t.state)
    });
    deliver(db, id, (answer_word(yes), body), deps, close, clock).await
}

/// The user accepts what the sender asked them to take on: one model run writes the shortest acknowledgement in their voice
/// and the thread's language, which is sent at once (their click is the confirmation), then the todo goes in progress
/// with its commitment flag. Where Vigie can't send, it is copied and the todo still moves.
pub async fn accept(
    db: &Mutex<Db>,
    id: i64,
    voice: &Voice,
    draft_deps: &DraftDeps,
    deps: &DecideDeps,
    clock: &dyn Clock,
) -> Result<Answered, Error> {
    let (body, _) = draft_one(
        db,
        id,
        |f| {
            let ask = commitment_of(f)?;
            let examples = if ask.language == "fr" {
                "\"Je prends\", \"C'est pris\", \"Je m'en occupe\""
            } else {
                "\"On it\", \"Will do\", \"I'll take it\""
            };
            Ok(format!(
                "The user takes on what the sender asked: {}. Write the shortest possible commitment, at most six words, in {}, \
                 in their voice, worded freshly each time (like {examples}); no promise of a date the user did not make.",
                ask.ask,
                language_name(&ask.language)
            ))
        },
        ACK,
        voice,
        draft_deps,
        clock,
    )
    .await?;
    if body.split_whitespace().count() > ACK_WORDS_MAX {
        return Err(Error::refused(format!(
            "the acknowledgement came out longer than {ACK_WORDS_MAX} words, nothing was sent: try again"
        )));
    }
    let held = read(&locked(db), id)?.followup;
    let due = held.commitment.as_ref().and_then(CommitmentSpec::due_ts);
    let todo_id = held.todo_id;
    let now = clock.now();
    let close: Close<'_> =
        Box::new(move |db: &Db, _| commit_todo(db, &todo_id, due, now).map(|t| t.state));
    deliver(db, id, ("yes", &body), deps, close, clock).await
}

/// The user sets a follow-up aside: it stays listed, done with. A stalled order may be set aside, and so may an answer whose
/// send never finished (no order watches it: only the user can clear it).
pub fn dismiss(db: &Db, id: i64, now: f64) -> Result<Followup, Error> {
    let held = read(db, id)?.followup;
    let dead_send = held.state == State::Sending && held.calendar.is_none();
    let mut from = vec![State::Open, State::Ready, State::Failed];
    if is_stalled(&held, now) || dead_send {
        from.push(held.state);
    }
    transition(db, id, &from, State::Dismissed, &Change::default(), now)?;
    Ok(read(db, id)?.followup)
}

/// Whether an order went out and its run has not reported in [`STALL_SECONDS`].
pub fn is_stalled(f: &Followup, now: f64) -> bool {
    matches!(f.state, State::Looking | State::Sending)
        && f.calendar.is_some()
        && f.dispatched_ts.is_some_and(|at| now - at > STALL_SECONDS)
}

/// Sixteen random hex characters, from the CSPRNG: only the run holding it may report its order.
fn token() -> Result<String, Error> {
    Ok(hex(&random_bytes(8)?))
}

/// What an order is: find the event, or make the change (`notify`: Google mails the guests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Lookup,
    Apply { notify: bool },
}

/// The marker a created event carries in its description: how a retried create finds the event the first one made.
pub fn marker(f: &Followup) -> String {
    format!("vigie-followup:{}/{}", f.todo_id, f.id)
}

/// The order's payload: everything the run does, nothing it decides.
fn payload(f: &Followup, spec: &CalendarSpec, order: Order) -> Value {
    let mut event = serde_json::to_value(&spec.event).unwrap_or_else(|_| json!({}));
    if spec.op == Op::Create
        && let Value::Object(map) = &mut event
    {
        let mark = marker(f);
        let description = match map.get("description").and_then(Value::as_str) {
            Some(text) => format!("{text}\n\n{mark}"),
            None => mark,
        };
        map.insert("description".to_owned(), Value::String(description));
    }
    json!({
        "order": match order { Order::Lookup => "lookup", Order::Apply { .. } => "apply" },
        "followup": f.id,
        "server": spec.calendar.server(),
        "calendar": spec.calendar.as_str(),
        "calendar_id": "primary",
        "op": spec.op.as_str(),
        "event_id": f.event_id,
        "match": spec.matches,
        "event": event,
        "send_updates": match order { Order::Apply { notify: true } => "all", _ => "none" },
        "marker": marker(f),
    })
}

/// The order's numbered steps, ending in the report the run answers with.
fn order_steps(order: Order, op: Op, server: &str) -> String {
    match (order, op) {
        (Order::Lookup, _) => format!(
            "1. With `{server}`'s `get_events` (calendar_id primary, detailed), find the ONE event that `match` \
             describes (same start, else the same title within a day of it; no start: the next 60 days). Read only.\n\
             2. Found: `status` done, `event_id` its ID, `event` it as read.\n\
             3. None, or several that fit equally: `status` error, `detail` what you found."
        ),
        (Order::Apply { .. }, Op::Create) => format!(
            "1. With `{server}`'s `get_events` (query: the `marker`, over the event's day), check it was not created \
             already. If an event carries the marker, report it (step 3) and change nothing.\n\
             2. Else `manage_event` action create, calendar_id primary, with exactly `event`'s fields (summary = \
             title, start_time, end_time, timezone, attendees, location, description) and send_updates as given. \
             No other guest, no other field.\n\
             3. `status` done, `event_id` its ID, `link` its link; on any error `status` error, `detail` the error."
        ),
        (Order::Apply { .. }, Op::Update) => format!(
            "1. With `{server}`'s `get_events` (event_id given, detailed), check the event still exists; if not, \
             report the error.\n\
             2. `manage_event` action update, calendar_id primary, event_id as given, with only `event`'s fields \
             (summary = title, start_time, end_time, timezone, attendees, location, description) and send_updates \
             as given. Change nothing else.\n\
             3. `status` done, `event_id` its ID, `link` its link; on any error `status` error, `detail` the error."
        ),
        (Order::Apply { .. }, Op::Delete) => format!(
            "1. With `{server}`'s `get_events` (event_id given), check the event still exists; if not, report the \
             error.\n\
             2. `manage_event` action delete, calendar_id primary, event_id as given, send_updates as given.\n\
             3. `status` done, `event_id` its ID; on any error `status` error, `detail` the error."
        ),
    }
}

/// The `calendar-order` prompt for one order: its server, its steps and its payload between fresh nonce markers.
pub fn order_prompt(
    template: &str,
    f: &Followup,
    spec: &CalendarSpec,
    order: Order,
    nonce: Option<&str>,
) -> Result<String, Error> {
    let nonce = match nonce {
        Some(given) => given.to_owned(),
        None => vigie_scout::scan::nonce()?,
    };
    let server = spec.calendar.server();
    let values: Values = [
        ("SERVER", server.to_owned()),
        ("STEPS", order_steps(order, spec.op, server)),
        ("OPEN", format!("<<<ORDER-{nonce}")),
        ("CLOSE", format!("ORDER-{nonce}>>>")),
        (
            "ORDER",
            serde_json::to_string_pretty(&payload(f, spec, order)).unwrap_or_default(),
        ),
    ]
    .into_iter()
    .map(|(n, v)| (n.to_owned(), TemplateValue::Text(v)))
    .collect();
    render(template, &values, "the calendar-order prompt")
}

/// Record `order` for follow-up `id` (`from` → `to`, a fresh token, `vigie` as its executor) and spawn the task that
/// carries it out ([`start`]). Answers the follow-up as it was recorded.
fn dispatch(
    deps: &OrderDeps,
    id: i64,
    from: &[State],
    to: State,
    order: Order,
) -> Result<Followup, Error> {
    let fresh = token()?;
    let now = deps.clock.now();
    let followup = {
        let db = locked(&deps.db);
        let followup = read(&db, id)?.followup;
        calendar_of(&followup)?;
        let mut allowed = from.to_vec();
        if is_stalled(&followup, now) {
            allowed.push(followup.state);
        }
        transition(
            &db,
            id,
            &allowed,
            to,
            &Change {
                scout: Some(EXECUTOR),
                token: Some(Some(&fresh)),
                dispatched_ts: Some(now),
                error: Some(None),
                ..Change::default()
            },
            now,
        )?;
        read(&db, id)?.followup
    };
    start(deps, id, fresh, order);
    Ok(followup)
}

/// Have Vigie find the event an update or a delete acts on; its run's report ([`record_result`]) makes the
/// follow-up `ready`, with the event shown for confirmation.
pub fn look_up(deps: &OrderDeps, id: i64) -> Result<Followup, Error> {
    {
        let db = locked(&deps.db);
        let held = read(&db, id)?.followup;
        if calendar_of(&held)?.op == Op::Create {
            return Err(Error::refused(format!(
                "follow-up {id} creates an event: there is none to find"
            )));
        }
    }
    dispatch(
        deps,
        id,
        &[State::Open, State::Ready, State::Failed],
        State::Looking,
        Order::Lookup,
    )
}

/// Order the change the user confirmed. An update or a delete needs the event a lookup found; `notify` sends the guests
/// Google's update (none otherwise).
pub fn apply(deps: &OrderDeps, id: i64, notify: bool) -> Result<Followup, Error> {
    let from: &[State] = {
        let db = locked(&deps.db);
        let held = read(&db, id)?.followup;
        let spec = calendar_of(&held)?;
        if spec.op == Op::Create {
            &[State::Open, State::Failed]
        } else {
            if held.event_id.is_none() {
                return Err(Error::refused(format!(
                    "follow-up {id}: find the event first (followup-lookup)"
                )));
            }
            &[State::Ready, State::Failed]
        }
    };
    dispatch(deps, id, from, State::Sending, Order::Apply { notify })
}

/// The report of an order's run: `token` must be the order's. A lookup's success makes the follow-up `ready` with the
/// event; an apply's makes it `done` with the event's id and link.
pub fn record_result(
    db: &Db,
    id: i64,
    token: &str,
    report: &Report,
    now: f64,
) -> Result<Followup, Error> {
    let held = read(db, id)?;
    let f = &held.followup;
    calendar_of(f)?;
    if !matches!(f.state, State::Looking | State::Sending) || held.token.as_deref() != Some(token) {
        return Err(Error::refused(format!(
            "follow-up {id} has no open order with that token: it was answered, or sent again"
        )));
    }
    let change = match report {
        Report::Failed(error) => {
            transition(
                db,
                id,
                &[f.state],
                State::Failed,
                &Change {
                    token: Some(None),
                    error: Some(Some(error)),
                    held_token: Some(token),
                    ..Change::default()
                },
                now,
            )?;
            return Ok(read(db, id)?.followup);
        }
        Report::Done {
            event_id,
            link,
            event,
        } => (event_id, link, event),
    };
    let (event_id, link, event) = change;
    if f.state == State::Looking {
        let Some(event_id) = event_id.as_deref().filter(|e| !e.is_empty()) else {
            return Err(Error::refused("a lookup reports the event's id"));
        };
        let current = event.clone().unwrap_or_else(|| json!({}));
        if !current.is_object() {
            return Err(Error::refused("the event is not a JSON object"));
        }
        transition(
            db,
            id,
            &[State::Looking],
            State::Ready,
            &Change {
                event_id: Some(event_id),
                current: Some(&current),
                token: Some(None),
                held_token: Some(token),
                ..Change::default()
            },
            now,
        )?;
    } else {
        let result = json!({ "event_id": event_id.as_ref().or(f.event_id.as_ref()), "link": link });
        transition(
            db,
            id,
            &[State::Sending],
            State::Done,
            &Change {
                event_id: event_id.as_deref(),
                result: Some(&result),
                token: Some(None),
                held_token: Some(token),
                ..Change::default()
            },
            now,
        )?;
    }
    Ok(read(db, id)?.followup)
}

/// Carry out the order a follow-up holds: refused when it holds another token (answered, or sent again since); else
/// the `calendar-order` prompt run through the calendar tool loop on the scout's model with the follow-up's server, its
/// report recorded. A run that fails outright records its failure.
pub async fn run_order(
    deps: &OrderDeps,
    id: i64,
    token: &str,
    order: Order,
) -> Result<Followup, Error> {
    let (prompt, server, model) = {
        let db = locked(&deps.db);
        let held = read(&db, id)?;
        let f = &held.followup;
        let spec = calendar_of(f)?.clone();
        if !matches!(f.state, State::Looking | State::Sending)
            || held.token.as_deref() != Some(token)
        {
            return Err(Error::refused(format!(
                "follow-up {id} has no open order with that token: it was answered, or sent again"
            )));
        }
        let template = effective(&db, "calendar-order")?;
        (
            order_prompt(&template, f, &spec, order, None)?,
            spec.calendar.server().to_owned(),
            vigie_scout::scan::target_of(&db)?,
        )
    };
    let report = run_report(&deps.mimic, deps.mcp.as_ref(), &model, &server, &prompt).await;
    record_result(&locked(&deps.db), id, token, &report, deps.clock.now())
}

async fn run_report(
    mimic: &MimicClient,
    mcp: &dyn vigie_channels::mcp::McpOpener,
    model: &vigie_model::Target,
    server: &str,
    prompt: &str,
) -> Report {
    CalendarOrder::new(mimic, mcp, model, server, prompt)
        .run()
        .await
}
