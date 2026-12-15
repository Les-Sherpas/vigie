//! `GET /v1/scouts`: the `status.scouts` items, one per source switched on (spec §3.2): when its next
//! scan is due, where its scans stand and when the last one started and ended.

use axum::extract::State;
use serde::Serialize;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vigie_scout::status::scouts;

use crate::Shared;
use crate::error::{ApiResult, ok};

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new().routes(routes!(scouts_list))
}

/// Where a scout's scans stand.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ScoutPhase {
    Never,
    Running,
    Done,
    Error,
    Stale,
}

/// A scout's run: its last end (or the start of the one under way), what the schedule said of it, its phase.
#[derive(Debug, Serialize, ToSchema)]
pub struct ScoutRun {
    pub at: Option<String>,
    pub detail: Option<String>,
    pub phase: ScoutPhase,
}

/// One source switched on.
#[derive(Debug, Serialize, ToSchema)]
pub struct ScoutItem {
    pub source: String,
    /// The next scan its schedule fires, none while the row is absent or disabled.
    pub next_scan: Option<String>,
    pub run: ScoutRun,
    pub scan_start_ts: Option<String>,
    pub scan_end_ts: Option<String>,
}

/// Every scout, by source.
#[utoipa::path(
    get,
    path = "/scouts",
    tag = "scouts",
    responses(
        (status = 200, description = "The sources switched on, by source, as the status lists its scouts", body = Vec<ScoutItem>),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem)
    )
)]
async fn scouts_list(State(deps): State<Shared>) -> ApiResult {
    ok(scouts(&deps.db(), deps.now())?)
}
