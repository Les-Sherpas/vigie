//! `/v1/schedules`: the rows of the `schedules` table in the shape of `cron list` (spec §3.2), and the three
//! things `vigie cron run|enable|disable --name <row>` does to one.

use axum::extract::State;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vigie_scout::index::{listing, set_enabled};
use vigie_scout::scheduler::Scheduler;

use crate::error::{ApiResult, ok};
use crate::extract::Path;
use crate::{Caller, Shared};

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new()
        .routes(routes!(schedules_list))
        .routes(routes!(schedule_run))
        .routes(routes!(schedule_enable))
        .routes(routes!(schedule_disable))
}

/// One schedule row, as `cron list` prints one.
#[derive(Debug, Serialize, ToSchema)]
pub struct Schedule {
    pub name: String,
    pub schedule: String,
    pub action: String,
    /// The action's arguments: `{source}` for `scout.scan`, else `{}`.
    #[schema(value_type = Object)]
    pub args: Value,
    pub enabled: bool,
    /// A `schedules` row keeps no creation time: always null.
    pub created: Option<String>,
    /// A `schedules` row keeps no update time: always null.
    pub updated: Option<String>,
    pub last_run: Option<String>,
    /// What the last firing did (`woke: …`, `skipped: …`, `error: …`, `no handler`).
    pub last_status: Option<String>,
    pub next_run: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NamePath {
    name: String,
}

/// Every schedule, by name.
#[utoipa::path(
    get,
    path = "/schedules",
    tag = "schedules",
    responses(
        (status = 200, description = "The schedule rows, by name: the scans of every scout, the verdict collector, the backup", body = Vec<Schedule>),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem)
    )
)]
async fn schedules_list(State(deps): State<Shared>) -> ApiResult {
    ok(listing(&deps.db())?)
}

/// Fire one schedule now, as `vigie cron run --name` does: through its action, with the checks the action makes.
#[utoipa::path(
    post,
    path = "/schedules/{name}/run",
    tag = "schedules",
    params(("name" = String, Path, min_length = 1)),
    responses(
        (status = 200, description = "The row after the firing", body = Schedule),
        (status = 400, description = "The Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such schedule", body = crate::Problem),
        (status = 409, description = "The schedule is disabled, or its action is running", body = crate::Problem)
    )
)]
async fn schedule_run(
    State(_deps): State<Shared>,
    axum::Extension(scheduler): axum::Extension<Scheduler>,
    _caller: Caller,
    Path(NamePath { name }): Path<NamePath>,
) -> ApiResult {
    ok(scheduler.run_now(&name).await?)
}

/// Turn one schedule on: it fires at its next slot.
#[utoipa::path(
    post,
    path = "/schedules/{name}/enable",
    tag = "schedules",
    params(("name" = String, Path, min_length = 1)),
    responses(
        (status = 200, description = "The row, enabled", body = Schedule),
        (status = 400, description = "The Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such schedule", body = crate::Problem)
    )
)]
async fn schedule_enable(
    State(deps): State<Shared>,
    _caller: Caller,
    Path(NamePath { name }): Path<NamePath>,
) -> ApiResult {
    ok(set_enabled(&deps.db(), &name, true, deps.now())?)
}

/// Turn one schedule off: it fires no more, and keeps its row.
#[utoipa::path(
    post,
    path = "/schedules/{name}/disable",
    tag = "schedules",
    params(("name" = String, Path, min_length = 1)),
    responses(
        (status = 200, description = "The row, disabled", body = Schedule),
        (status = 400, description = "The Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such schedule", body = crate::Problem)
    )
)]
async fn schedule_disable(
    State(deps): State<Shared>,
    _caller: Caller,
    Path(NamePath { name }): Path<NamePath>,
) -> ApiResult {
    ok(set_enabled(&deps.db(), &name, false, deps.now())?)
}
