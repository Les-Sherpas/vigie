//! `/v1/prompts/{id}`: the three prompts Vigie ships and their overrides (spec §3.2): reply-draft, scout-scan,
//! calendar-order. `vigie prompt show|set|unset` forward here.

use axum::extract::State;
use serde::Deserialize;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vigie_store::prompts::{self, PromptState, State as PromptMode};

use crate::caps::PROMPT_MAX;
use crate::error::{ApiError, ApiResult, ok};
use crate::extract::{Path, RawBody};
use crate::{Caller, Shared, schema};

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new().routes(routes!(prompt_show, prompt_set, prompt_unset))
}

#[derive(Debug, Deserialize)]
struct PromptPath {
    id: String,
}

fn answer(state: &PromptState) -> serde_json::Value {
    let def = prompts::find(&state.id);
    serde_json::json!({
        "id": state.id,
        "text": state.text,
        "default_sha": def.map_or_default(prompts::default_sha),
        "overridden": state.state == PromptMode::Overridden,
    })
}

/// The text that runs: the override, else the shipped default.
#[utoipa::path(
    get,
    path = "/prompts/{id}",
    tag = "prompts",
    params(("id" = String, Path, min_length = 1)),
    responses(
        (status = 200, description = "The prompt: the text that runs, the hash of the shipped default, whether an override runs", body = schema::PromptText),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "Not one of reply-draft, scout-scan, calendar-order", body = crate::Problem)
    )
)]
async fn prompt_show(
    State(deps): State<Shared>,
    Path(PromptPath { id }): Path<PromptPath>,
) -> ApiResult {
    let state = prompts::state_of(&deps.db(), &id)?;
    ok(answer(&state))
}

/// Override a prompt with this text (a template keeps its required placeholders); the default's own text reverts it.
#[utoipa::path(
    put,
    path = "/prompts/{id}",
    tag = "prompts",
    params(("id" = String, Path, min_length = 1)),
    request_body(content = schema::RawText, content_type = "text/plain"),
    responses(
        (status = 200, description = "The prompt after the write", body = schema::PromptText),
        (status = 400, description = "The text is not UTF-8, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "Not one of the five prompts", body = crate::Problem),
        (status = 409, description = "Refused, in the CLI's own words: empty, or a template that drops a required placeholder", body = crate::Problem),
        (status = 413, description = "The text is longer than the longest override", body = crate::Problem)
    )
)]
async fn prompt_set(
    State(deps): State<Shared>,
    _caller: Caller,
    Path(PromptPath { id }): Path<PromptPath>,
    RawBody(body): RawBody<PROMPT_MAX>,
) -> ApiResult {
    // Unknown ids are 404 before the text is read as anything.
    prompts::def(&id)?;
    let text = std::str::from_utf8(&body)
        .map_err(|_| ApiError::invalid("the prompt text is not UTF-8"))?;
    let state = prompts::set(&deps.db(), &id, text, deps.now())?;
    ok(answer(&state))
}

/// Give a prompt its shipped default back.
#[utoipa::path(
    delete,
    path = "/prompts/{id}",
    tag = "prompts",
    params(("id" = String, Path, min_length = 1)),
    responses(
        (status = 200, description = "The prompt with its default running; an override never set is no error", body = schema::PromptText),
        (status = 400, description = "The Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "Not one of the five prompts", body = crate::Problem)
    )
)]
async fn prompt_unset(
    State(deps): State<Shared>,
    _caller: Caller,
    Path(PromptPath { id }): Path<PromptPath>,
) -> ApiResult {
    let db = deps.db();
    prompts::unset(&db, &id)?;
    ok(answer(&prompts::state_of(&db, &id)?))
}
