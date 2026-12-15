//! `vigie todo followups|followup-draft|followup-send|followup-accept|followup-lookup|followup-apply|followup-dismiss`:
//! a todo's follow-ups (`vigie_store::followups`), carried out through `vigie_actions::followup_run`. Every step that
//! drafts, sends or orders a change is the user's alone (their panel calls these verbs as their shell): no session sends in their
//! name or changes their calendar unasked.

use vigie_actions::followup_run::{
    Answer, accept, apply, dismiss, draft_for, look_up, send_answer,
};
use vigie_actions::voice::Voice;
use vigie_core::Error;
use vigie_store::followups::{of_todo, read};
use vigie_store::store::resolve_todo_id;

use crate::verb::gate::{Gate, require_user};
use crate::verb::{Ctx, Output, json};

const USER: Gate = Gate {
    does: "answers or carries out a todo's follow-ups",
    instead: "The user confirms each one in their panel",
};

fn yes_of(ctx: &Ctx) -> Result<bool, Error> {
    Ok(ctx.required("answer")? == "yes")
}

/// The follow-up `--id` names, held by the db.
fn held(ctx: &Ctx) -> Result<i64, Error> {
    let id = ctx.required_int("id")?;
    read(&ctx.db(), id)?;
    Ok(id)
}

pub(crate) fn list(ctx: Ctx) -> Result<Output, Error> {
    let db = ctx.db();
    let todo = resolve_todo_id(&db, ctx.required("id")?, ctx.now)?;
    json(of_todo(&db, &todo.id)?)
}

/// A decision's answer drafts for that answer; a commitment's `no` drafts its refusal, with `--comment` as its reason;
/// a commitment's `done`, once its todo is done, drafts the message telling its person so.
pub(crate) async fn draft_verb(ctx: Ctx) -> Result<Output, Error> {
    require_user(&ctx.caller, &USER)?;
    let id = held(&ctx)?;
    let voice = Voice::required(ctx.voice.as_deref())?;
    let answer = match ctx.required("answer")? {
        "yes" => Answer::Yes,
        "no" => Answer::No,
        _ => Answer::Done,
    };
    let live = ctx.actions()?.clients()?;
    json(
        draft_for(
            &ctx.deps.db,
            id,
            answer,
            ctx.args.str("comment"),
            &voice,
            &live.draft,
            ctx.deps.clock.as_ref(),
        )
        .await?,
    )
}

pub(crate) async fn accept_verb(ctx: Ctx) -> Result<Output, Error> {
    require_user(&ctx.caller, &USER)?;
    let id = held(&ctx)?;
    let voice = Voice::required(ctx.voice.as_deref())?;
    let live = ctx.actions()?.clients()?;
    json(
        accept(
            &ctx.deps.db,
            id,
            &voice,
            &live.draft,
            &live.decide,
            ctx.deps.clock.as_ref(),
        )
        .await?,
    )
}

pub(crate) async fn send_verb(ctx: Ctx) -> Result<Output, Error> {
    require_user(&ctx.caller, &USER)?;
    let id = held(&ctx)?;
    let live = ctx.actions()?.clients()?;
    json(
        send_answer(
            &ctx.deps.db,
            id,
            yes_of(&ctx)?,
            ctx.required("body")?,
            &live.decide,
            ctx.deps.clock.as_ref(),
        )
        .await?,
    )
}

pub(crate) fn lookup_verb(ctx: Ctx) -> Result<Output, Error> {
    require_user(&ctx.caller, &USER)?;
    let id = held(&ctx)?;
    json(look_up(&ctx.actions()?.orders, id)?)
}

pub(crate) fn apply_verb(ctx: Ctx) -> Result<Output, Error> {
    require_user(&ctx.caller, &USER)?;
    let id = held(&ctx)?;
    json(apply(&ctx.actions()?.orders, id, ctx.args.flag("notify"))?)
}

pub(crate) fn dismiss_verb(ctx: Ctx) -> Result<Output, Error> {
    require_user(&ctx.caller, &USER)?;
    let id = held(&ctx)?;
    json(dismiss(&ctx.db(), id, ctx.now)?)
}
