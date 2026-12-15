//! A to-do's follow-ups, carried out on the user's click (spec §3.2): `draft` writes their answer in their voice,
//! `send` sends what they confirmed (or copies it where Vigie cannot send), `accept` sends a commitment's
//! acknowledgement, `lookup` and `apply` order a calendar change as a task of `vigied`, `dismiss` sets one aside. Each
//! is the `vigie todo followup-*` verb's work over `vigie-actions`, the user's alone (`Vigie-Caller: user`): nothing
//! sends in their name or changes their calendar unasked. The clients a draft or a send reaches through are `vigied`'s
//! ([`ActionDeps`]).

use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use serde::Deserialize;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vigie_actions::followup_run::{
    Answer, accept, apply, dismiss, draft_for, look_up, send_answer,
};
use vigie_actions::live::ActionDeps;
use vigie_actions::voice::Voice;
use vigie_core::Error;
use vigie_store::followups::read;

use crate::error::{ApiError, ApiResult, not_found, ok};
use crate::extract::{Json, Path};
use crate::schema::{self, FollowupAnswerBodyAnswer, FollowupSendBodyAnswer};
use crate::{Caller, Shared};

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new()
        .routes(routes!(followup_draft))
        .routes(routes!(followup_send))
        .routes(routes!(followup_accept))
        .routes(routes!(followup_lookup))
        .routes(routes!(followup_apply))
        .routes(routes!(followup_dismiss))
}

const USER_ONLY: &str = "only the user's panel carries out a todo's follow-up";

/// The actions `vigied` runs on; a router served without them (a test of another group) answers 503.
#[derive(Debug)]
pub struct Wired(ActionDeps);

impl<S: Send + Sync> FromRequestParts<S> for Wired {
    type Rejection = ApiError;

    fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> impl Future<Output = Result<Wired, ApiError>> + Send {
        std::future::ready(
            parts
                .extensions
                .get::<ActionDeps>()
                .cloned()
                .map(Wired)
                .ok_or_else(|| {
                    ApiError::Core(Error::Unavailable(
                        "follow-ups are not served by this vigied".to_owned(),
                    ))
                }),
        )
    }
}

#[derive(Debug, Deserialize)]
struct FollowupId {
    id: String,
}

/// The follow-up an id names: an integer, held by the db (404 otherwise).
fn followup_id(deps: &Shared, given: &str) -> Result<i64, ApiError> {
    let id = given
        .trim()
        .parse::<i64>()
        .map_err(|_| ApiError::invalid(format!("follow-up id {given:?} is not an integer")))?;
    read(&deps.db(), id).map_err(not_found)?;
    Ok(id)
}

/// Draft the user's answer in their voice; nothing is sent.
#[utoipa::path(
    post,
    path = "/followups/{id}/draft",
    tag = "followups",
    params(("id" = String, Path, description = "the follow-up's id", min_length = 1)),
    request_body(content = schema::FollowupDraftBody),
    responses(
        (status = 200, description = "The follow-up holding the user's drafted answer, in their voice; nothing is sent", body = schema::FollowupDraft),
        (status = 400, description = "The body or the path does not fit, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such follow-up", body = crate::Problem),
        (status = 409, description = "Refused, in the CLI's own words: not the user's call, no voice sent, no such answer for this kind, a model that gave nothing usable", body = crate::Problem),
        (status = 413, description = "The body is larger than this route's cap", body = crate::Problem),
        (status = 503, description = "Mimic is not set up or cannot be reached", body = crate::Problem)
    )
)]
async fn followup_draft(
    State(deps): State<Shared>,
    caller: Caller,
    Wired(actions): Wired,
    Path(FollowupId { id }): Path<FollowupId>,
    Json(body): Json<schema::FollowupDraftBody>,
) -> ApiResult {
    caller.require_user(USER_ONLY)?;
    let id = followup_id(&deps, &id)?;
    let voice = Voice::required(body.voice.as_deref())?;
    let answer = match body.answer {
        FollowupAnswerBodyAnswer::Yes => Answer::Yes,
        FollowupAnswerBodyAnswer::No => Answer::No,
        FollowupAnswerBodyAnswer::Done => Answer::Done,
    };
    let live = actions.clients()?;
    ok(draft_for(
        &deps.db,
        id,
        answer,
        body.comment.as_deref(),
        &voice,
        &live.draft,
        deps.clock.as_ref(),
    )
    .await?)
}

/// Send what the user confirmed as a reply to the message, then close its todo.
#[utoipa::path(
    post,
    path = "/followups/{id}/send",
    tag = "followups",
    params(("id" = String, Path, description = "the follow-up's id", min_length = 1)),
    request_body(content = schema::FollowupSendBody),
    responses(
        (status = 200, description = "The answer sent on the message's channel (or copied, with why), and the todo closed: done, or cancelled for a refused commitment", body = schema::FollowupAnswered),
        (status = 400, description = "The body or the path does not fit, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such follow-up", body = crate::Problem),
        (status = 409, description = "Refused, in the CLI's own words: not the user's call, a send that failed (the follow-up is then failed with why), an answer already sent", body = crate::Problem),
        (status = 413, description = "The body is larger than this route's cap", body = crate::Problem),
        (status = 503, description = "A service the send needs cannot be reached", body = crate::Problem)
    )
)]
async fn followup_send(
    State(deps): State<Shared>,
    caller: Caller,
    Wired(actions): Wired,
    Path(FollowupId { id }): Path<FollowupId>,
    Json(body): Json<schema::FollowupSendBody>,
) -> ApiResult {
    caller.require_user(USER_ONLY)?;
    let id = followup_id(&deps, &id)?;
    let yes = matches!(body.answer, FollowupSendBodyAnswer::Yes);
    let live = actions.clients()?;
    ok(send_answer(
        &deps.db,
        id,
        yes,
        &body.body,
        &live.decide,
        deps.clock.as_ref(),
    )
    .await?)
}

/// Accept a commitment: its shortest acknowledgement, sent at once.
#[utoipa::path(
    post,
    path = "/followups/{id}/accept",
    tag = "followups",
    params(("id" = String, Path, description = "the follow-up's id", min_length = 1)),
    request_body(content = schema::FollowupAcceptBody),
    responses(
        (status = 200, description = "The user's short acknowledgement sent on the message's channel (or copied, with why), the todo in progress and flagged committed", body = schema::FollowupAnswered),
        (status = 400, description = "The path does not fit, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such follow-up", body = crate::Problem),
        (status = 409, description = "Refused, in the CLI's own words", body = crate::Problem),
        (status = 503, description = "Mimic or a service the send needs cannot be reached", body = crate::Problem)
    )
)]
async fn followup_accept(
    State(deps): State<Shared>,
    caller: Caller,
    Wired(actions): Wired,
    Path(FollowupId { id }): Path<FollowupId>,
    Json(body): Json<schema::FollowupAcceptBody>,
) -> ApiResult {
    caller.require_user(USER_ONLY)?;
    let id = followup_id(&deps, &id)?;
    let voice = Voice::required(body.voice.as_deref())?;
    let live = actions.clients()?;
    ok(accept(
        &deps.db,
        id,
        &voice,
        &live.draft,
        &live.decide,
        deps.clock.as_ref(),
    )
    .await?)
}

/// Have Vigie find the event an update or a delete acts on.
#[utoipa::path(
    post,
    path = "/followups/{id}/lookup",
    tag = "followups",
    params(("id" = String, Path, description = "the follow-up's id", min_length = 1)),
    responses(
        (status = 200, description = "The follow-up, its order to find the event started", body = schema::Followup),
        (status = 400, description = "The path does not fit, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such follow-up", body = crate::Problem),
        (status = 409, description = "Refused, in the CLI's own words", body = crate::Problem)
    )
)]
async fn followup_lookup(
    State(deps): State<Shared>,
    caller: Caller,
    Wired(actions): Wired,
    Path(FollowupId { id }): Path<FollowupId>,
) -> ApiResult {
    caller.require_user(USER_ONLY)?;
    let id = followup_id(&deps, &id)?;
    ok(look_up(&actions.orders, id)?)
}

/// Order the calendar change the user confirmed.
#[utoipa::path(
    post,
    path = "/followups/{id}/apply",
    tag = "followups",
    params(("id" = String, Path, description = "the follow-up's id", min_length = 1)),
    request_body(content = schema::FollowupApplyBody),
    responses(
        (status = 200, description = "The follow-up, its order to make the change the user confirmed started", body = schema::Followup),
        (status = 400, description = "The body or the path does not fit, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such follow-up", body = crate::Problem),
        (status = 409, description = "Refused, in the CLI's own words", body = crate::Problem),
        (status = 413, description = "The body is larger than this route's cap", body = crate::Problem)
    )
)]
async fn followup_apply(
    State(deps): State<Shared>,
    caller: Caller,
    Wired(actions): Wired,
    Path(FollowupId { id }): Path<FollowupId>,
    Json(body): Json<schema::FollowupApplyBody>,
) -> ApiResult {
    caller.require_user(USER_ONLY)?;
    let id = followup_id(&deps, &id)?;
    ok(apply(&actions.orders, id, body.notify == Some(true))?)
}

/// Set a follow-up aside: it stays listed, done with.
#[utoipa::path(
    post,
    path = "/followups/{id}/dismiss",
    tag = "followups",
    params(("id" = String, Path, description = "the follow-up's id", min_length = 1)),
    responses(
        (status = 200, description = "The follow-up, set aside", body = schema::Followup),
        (status = 400, description = "The path does not fit, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such follow-up", body = crate::Problem),
        (status = 409, description = "Refused, in the CLI's own words", body = crate::Problem)
    )
)]
async fn followup_dismiss(
    State(deps): State<Shared>,
    caller: Caller,
    Path(FollowupId { id }): Path<FollowupId>,
) -> ApiResult {
    caller.require_user(USER_ONLY)?;
    let id = followup_id(&deps, &id)?;
    ok(dismiss(&deps.db(), id, deps.now())?)
}
