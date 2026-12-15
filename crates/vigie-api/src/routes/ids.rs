//! `GET /v1/ids/{id}`: what an id names in Vigie, a to-do by its id or an old id of it (spec §5).
//! `vigie id` prints these lines after its own, each led by its kind.

use axum::extract::State;
use serde::Deserialize;
use serde_json::{Value, json};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vigie_core::Error;
use vigie_core::json::repr;

use crate::Shared;
use crate::error::{ApiResult, ok};
use crate::extract::Path;
use crate::schema;

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new().routes(routes!(ids))
}

#[derive(Debug, Deserialize)]
struct IdPath {
    id: String,
}

/// Every to-do `id` names.
#[utoipa::path(
    get,
    path = "/ids/{id}",
    tag = "ids",
    params(("id" = String, Path, min_length = 1)),
    responses(
        (status = 200, description = "Every to-do the id names (by its id or an old id of it), each led by its kind", body = schema::Ids),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No to-do", body = crate::Problem)
    )
)]
async fn ids(State(deps): State<Shared>, Path(IdPath { id }): Path<IdPath>) -> ApiResult {
    let hits = {
        let db = deps.db();
        let mut hits: Vec<Value> = Vec::new();
        let mut todos = db
            .conn()
            .prepare("SELECT id, old_id, title FROM todos WHERE id=?1 OR old_id=?1 ORDER BY rowid")
            .map_err(Error::from)?;
        let rows = todos
            .query_map([&id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(Error::from)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)?;
        hits.extend(rows.into_iter().map(|(id, old_id, title)| {
            json!({"kind": "todo", "id": id, "old_id": old_id, "title": title})
        }));
        hits
    };
    if hits.is_empty() {
        return Err(Error::NotFound(format!("no to-do {}", repr(&id))).into());
    }
    ok(hits)
}
