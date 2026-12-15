//! `POST /v1/events` (spec §3.4): an integrator's signed events. The bearer token passes the gate; the body must then carry
//! the webhook signature headers (`Vigie-Event-Id`, `Vigie-Timestamp`, `Vigie-Signature`), checked in constant time
//! with the time at most 300 s off (401 otherwise). Each id is applied once; a repeated one answers
//! `{ok: true, duplicate: true}`. A `ping` is recorded and answered like any event.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use serde::Serialize;
use serde_json::Value;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vigie_core::{Error, StateDir};
use vigie_hooks::events::{Outcome, apply, parse};
use vigie_hooks::sign::{EVENT_ID, Key, SIGNATURE, TIMESTAMP, verify};

use crate::Shared;
use crate::caps::BODY_MAX;
use crate::error::{ApiError, ApiResult, ok};
use crate::extract::RawBody;

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new().routes(routes!(events))
}

/// One event, as an integrator sends it.
#[derive(Debug, Serialize, ToSchema)]
pub struct EventBody {
    /// The event's id (a ULID), equal to the `Vigie-Event-Id` header.
    pub id: String,
    /// `ticket.opened`, `ticket.closed`, `scouts.paused` or `ping`.
    #[serde(rename = "type")]
    pub kind: String,
    /// When it happened, epoch seconds.
    pub ts: f64,
    /// The type's data (spec §3.4).
    #[schema(value_type = Object)]
    pub data: Value,
}

/// What `POST /v1/events` answers.
#[derive(Debug, Serialize, ToSchema)]
pub struct EventAnswer {
    pub ok: bool,
    /// The id was known: nothing done again.
    pub duplicate: bool,
    /// A `ticket.opened`'s to-do ids that name no to-do: nothing linked for them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Take one signed event from an integrator.
#[utoipa::path(
    post,
    path = "/events",
    tag = "events",
    params(
        ("Vigie-Event-Id" = String, Header, description = "The event's id"),
        ("Vigie-Timestamp" = String, Header, description = "When it was signed, unix seconds"),
        ("Vigie-Signature" = String, Header, description = "v1=<hex HMAC-SHA256(webhook key, \"<timestamp>.<id>.\" + body)>"),
    ),
    request_body(content = EventBody, content_type = "application/json"),
    responses(
        (status = 200, description = "Applied, or a duplicate of an applied id", body = EventAnswer),
        (status = 400, description = "Not an event, an unknown type, or data that does not fit it", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token, bad signature or stale timestamp", body = crate::Problem),
        (status = 503, description = "The webhook key is missing", body = crate::Problem)
    )
)]
async fn events(
    State(deps): State<Shared>,
    headers: HeaderMap,
    RawBody(body): RawBody<BODY_MAX>,
) -> ApiResult {
    let key = StateDir::resolve(&deps.env)
        .and_then(|state| Key::of_state(&state))
        .map_err(|e| Error::Unavailable(e.message().to_owned()))?;
    let id = header(&headers, EVENT_ID);
    verify(
        &key,
        id,
        header(&headers, TIMESTAMP),
        header(&headers, SIGNATURE),
        &body,
        deps.now(),
    )
    .map_err(|why| ApiError::http(StatusCode::UNAUTHORIZED, why.to_string()))?;
    let received = parse(&body, id.unwrap_or_default()).map_err(ApiError::invalid)?;
    let outcome = apply(&deps.db(), &received, deps.now())?;
    let mut answer = EventAnswer {
        ok: true,
        duplicate: false,
        skipped: Vec::new(),
    };
    match outcome {
        Outcome::Duplicate => answer.duplicate = true,
        Outcome::Done { skipped } => answer.skipped = skipped,
    }
    ok(answer)
}
