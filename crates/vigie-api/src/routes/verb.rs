//! `POST /v1/verb` and `GET /v1/verbs` (spec §3.2): one runner for the `vigie` CLI and for the integrator's forwarded
//! leaves. The body carries the argv and what the client read on its side (stdin); the answer is what the CLI prints and
//! its exit code, a refusal included. The caller is `Vigie-Caller` (the CLI token's calls run as `user`).

use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vigie_actions::live::ActionDeps;

use crate::error::{ApiError, ApiResult, ok};
use crate::extract::Json;
use crate::verb::catalogue::{VerbLeaf, leaves};
use crate::verb::runner::{VerbRun, run};
use crate::{Caller, Shared};

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new()
        .routes(routes!(run_verb))
        .routes(routes!(list_verbs))
}

/// The actions `vigied` runs on, when it was wired with them: the verbs that need them answer 503 without.
#[derive(Debug)]
pub struct Maybe(Option<ActionDeps>);

impl<S: Send + Sync> FromRequestParts<S> for Maybe {
    type Rejection = ApiError;

    fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> impl Future<Output = Result<Maybe, ApiError>> + Send {
        std::future::ready(Ok(Maybe(parts.extensions.get::<ActionDeps>().cloned())))
    }
}

/// The argv of a verb and what its client read.
#[derive(Debug, Deserialize, ToSchema)]
pub struct VerbBody {
    /// The words after `vigie`: `["todo", "add", "--title", …]`.
    pub argv: Vec<String>,
    /// Stdin's bytes, base64-encoded; none when the client has none.
    pub stdin: Option<String>,
    /// The user's voice text, sent by Overlord with `todo reply-draft`, `followup-draft` and `followup-accept`: those
    /// refuse to draft without it.
    pub voice: Option<String>,
}

/// Run one verb for the caller: the leaf's access class, then its own gates, decide; the answer is what the CLI prints
/// and its exit code.
#[utoipa::path(
    post,
    path = "/verb",
    tag = "verbs",
    request_body(content = VerbBody),
    responses(
        (status = 200, description = "The verb ran (a refusal included): its exit code, stdout and stderr", body = VerbRun),
        (status = 400, description = "The body does not fit, the argv names a verb `vigie` does not have, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 413, description = "The body is larger than 64 KiB", body = crate::Problem)
    )
)]
async fn run_verb(
    State(deps): State<Shared>,
    caller: Caller,
    Maybe(actions): Maybe,
    Json(body): Json<VerbBody>,
) -> ApiResult {
    let stdin = body
        .stdin
        .as_deref()
        .map(|text| {
            STANDARD
                .decode(text)
                .map_err(|_| ApiError::invalid("stdin is not base64-encoded bytes"))
        })
        .transpose()?;
    ok(run(&deps, actions, caller, &body.argv, stdin, body.voice).await?)
}

/// Every leaf `vigie` serves: its words, its options, its help and who may run it.
#[utoipa::path(
    get,
    path = "/verbs",
    tag = "verbs",
    responses(
        (status = 200, description = "The leaves, in the tree's order", body = Vec<VerbLeaf>),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem)
    )
)]
async fn list_verbs() -> ApiResult {
    ok(leaves())
}
