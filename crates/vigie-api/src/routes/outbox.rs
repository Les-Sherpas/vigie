//! `/v1/outbox`: the webhook outbox as `vigie outbox list|retry <id>` reads and moves it (spec §1.3, §3.3): the events
//! not yet delivered (a stuck one, marked failed, included), and one put back in line.

use axum::extract::State;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vigie_hooks::outbox::{list, retry};

use crate::error::{ApiResult, ok};
use crate::extract::{Path, Query};
use crate::{Caller, Shared};

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new()
        .routes(routes!(outbox_list))
        .routes(routes!(outbox_retry))
}

/// One outbox event.
#[derive(Debug, Serialize, ToSchema)]
pub struct OutboxEvent {
    /// The event's id (a ULID), sent as `Vigie-Event-Id`.
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[schema(value_type = Object)]
    pub data: Value,
    /// `todos` for `todos.changed`: a newer one replaces an undelivered older one.
    pub coalesce_key: Option<String>,
    pub created_ts: f64,
    pub attempts: i64,
    /// When the sender tries it next.
    pub next_ts: f64,
    pub delivered_ts: Option<f64>,
    /// The HTTP status of the last attempt; none when it got no answer.
    pub last_status: Option<i64>,
    pub last_error: Option<String>,
    /// Marked failed (rejected for good by a 4xx other than 401, 408, 429, or out of retries): never tried again
    /// until retried.
    pub stuck: bool,
    /// When it was marked failed.
    pub failed_ts: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    #[serde(default)]
    all: Option<String>,
}

#[derive(Debug, Deserialize)]
struct IdPath {
    id: String,
}

/// The outbox's undelivered events, in the order the sender takes them.
#[utoipa::path(
    get,
    path = "/outbox",
    tag = "outbox",
    params(("all" = Option<String>, Query, description = "1: the delivered events too")),
    responses(
        (status = 200, description = "The events, the undelivered ones first, oldest next_ts first", body = Vec<OutboxEvent>),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem)
    )
)]
async fn outbox_list(State(deps): State<Shared>, Query(query): Query<ListQuery>) -> ApiResult {
    let all = query.all.is_some_and(|all| all == "1" || all == "true");
    ok(list(&deps.db(), all)?)
}

/// Put one undelivered event back in line: due now, its attempts from zero.
#[utoipa::path(
    post,
    path = "/outbox/{id}/retry",
    tag = "outbox",
    params(("id" = String, Path, min_length = 1)),
    responses(
        (status = 200, description = "The event, due now", body = OutboxEvent),
        (status = 400, description = "The Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such event", body = crate::Problem),
        (status = 409, description = "The event was delivered", body = crate::Problem)
    )
)]
async fn outbox_retry(
    State(deps): State<Shared>,
    _caller: Caller,
    Path(IdPath { id }): Path<IdPath>,
) -> ApiResult {
    ok(retry(&deps.db(), &id, deps.now())?)
}
