//! `/v1/settings`: the rows Vigie owns (spec §1.5) and the writes `config set|unset` make on them. The integrator may merge
//! the rows into its own page, forward the writes of Vigie's ids and keep the main-only check and the `direct` flag.

use axum::Extension;
use axum::extract::{Request, State};
use serde::Deserialize;
use serde_json::json;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::caps::{read, setting_max};
use crate::error::{ApiResult, ok};
use crate::extract::{Path, decode};
use crate::settings::{Providers, remove_listed, rows_json, set_setting, unset_setting};
use crate::{Caller, Shared, schema};

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new()
        .routes(routes!(settings_read))
        .routes(routes!(setting_set, setting_unset))
        .routes(routes!(setting_remove))
}

#[derive(Debug, Deserialize)]
struct SettingId {
    id: String,
}

/// Every row Vigie owns, in the `Setting` shape and order, with each row's `set` argv.
#[utoipa::path(
    get,
    path = "/settings",
    tag = "settings",
    responses(
        (status = 200, description = "The rows Vigie owns: the model rows, the todo gate, the Scout section, the five prompts", body = schema::SettingRows),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem)
    )
)]
async fn settings_read(
    State(deps): State<Shared>,
    Extension(providers): Extension<Providers>,
) -> ApiResult {
    let rows = rows_json(&deps.db(), &deps.env, &providers)?;
    ok(rows)
}

/// Write one Vigie setting, as `vigie config set` writes it.
#[utoipa::path(
    put,
    path = "/settings/{id}",
    tag = "settings",
    params(("id" = String, Path, min_length = 1)),
    request_body(content = schema::ValueBody),
    responses(
        (status = 200, description = "The row after the write", body = schema::SettingRow),
        (status = 400, description = "The body does not fit, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "Not a Vigie setting", body = crate::Problem),
        (status = 409, description = "Refused, in the CLI's own words (a model that is not a mimic/ one, a number below its floor)", body = crate::Problem),
        (status = 413, description = "The body is larger than its cap (64 KiB; a prompt row's, 512 KiB)", body = crate::Problem)
    )
)]
async fn setting_set(
    State(deps): State<Shared>,
    Extension(providers): Extension<Providers>,
    _caller: Caller,
    Path(SettingId { id }): Path<SettingId>,
    request: Request,
) -> ApiResult {
    let body = read(request.into_body(), setting_max(&id), "the body").await?;
    let schema::ValueBody { value } = decode(&body)?;
    let row = set_setting(&deps.db(), &deps.env, &providers, &id, &value, deps.now())?;
    ok(row)
}

/// Give a Vigie setting its default back, as `vigie config unset` does.
#[utoipa::path(
    delete,
    path = "/settings/{id}",
    tag = "settings",
    params(("id" = String, Path, min_length = 1)),
    responses(
        (status = 200, description = "The row with its default back", body = schema::SettingRow),
        (status = 400, description = "The Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "Not a Vigie setting", body = crate::Problem),
        (status = 409, description = "Refused, in the CLI's own words (a row with no default)", body = crate::Problem)
    )
)]
async fn setting_unset(
    State(deps): State<Shared>,
    Extension(providers): Extension<Providers>,
    _caller: Caller,
    Path(SettingId { id }): Path<SettingId>,
) -> ApiResult {
    let row = unset_setting(&deps.db(), &deps.env, &providers, &id, deps.now())?;
    ok(row)
}

/// Take a listed scout off Settings → Scout: one that is on is turned off first.
#[utoipa::path(
    post,
    path = "/settings/{id}/remove",
    tag = "settings",
    params(("id" = String, Path, min_length = 1)),
    responses(
        (status = 200, description = "The scout is no longer listed", body = schema::SettingRemoved),
        (status = 400, description = "The Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 409, description = "Not a listed scout (scout.source.*), or not the user's own hand", body = crate::Problem)
    )
)]
async fn setting_remove(
    State(deps): State<Shared>,
    Extension(providers): Extension<Providers>,
    caller: Caller,
    Path(SettingId { id }): Path<SettingId>,
) -> ApiResult {
    let source = id.strip_prefix("scout.source.").unwrap_or("<source>");
    caller.require_user(&format!(
        "{id} is removed by its own verb: vigie scout remove --source {source}"
    ))?;
    remove_listed(&deps.db(), &deps.env, &providers, &id, deps.now())?;
    ok(json!({ "removed": id }))
}
