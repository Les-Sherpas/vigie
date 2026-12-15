//! `POST /v1/todos/{id}/investigate` (spec §3.2): the integrator opens the ticket
//! `investigate-<id>` itself and names it here; Vigie sets the to-do `in_progress` and does not link the ticket to it.

use axum::extract::State;
use serde::Deserialize;
use serde_json::json;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vigie_store::store::{resolve_todo_id, set_todo_state};

use crate::error::{ApiResult, not_found, ok};
use crate::extract::{Json, Path};
use crate::schema;
use crate::{Caller, Shared};

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new().routes(routes!(todo_investigate))
}

#[derive(Debug, Deserialize)]
struct TodoId {
    id: String,
}

/// Set the to-do in progress: the integrator opened a ticket on it.
#[utoipa::path(
    post,
    path = "/todos/{id}/investigate",
    tag = "todos",
    params(("id" = String, Path, min_length = 1)),
    request_body(content = schema::InvestigateBody),
    responses(
        (status = 200, description = "The ticket the integrator opened on the todo, and the todo in progress; its subjects are the slugs of the tickets linked in the ticket's workspace", body = schema::Investigating),
        (status = 400, description = "The body or the path does not fit, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such todo", body = crate::Problem),
        (status = 413, description = "The body is larger than this route's cap", body = crate::Problem)
    )
)]
async fn todo_investigate(
    State(deps): State<Shared>,
    _caller: Caller,
    Path(TodoId { id }): Path<TodoId>,
    Json(body): Json<schema::InvestigateBody>,
) -> ApiResult {
    let db = deps.db();
    let found = resolve_todo_id(&db, &id, deps.now()).map_err(not_found)?;
    let todo = set_todo_state(&db, &found.id, "in_progress", None, deps.now())?;
    ok(json!({ "slug": body.slug, "todo": todo.viewed_by(&body.workspace) }))
}
