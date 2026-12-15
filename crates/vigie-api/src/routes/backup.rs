//! `/v1/backup`: one sealed backup now, as `vigie backup` asks for it (spec §1.6): the same run the `vigie.backup`
//! schedule fires every night, whether or not that schedule is on.

use axum::extract::State;
use serde::Serialize;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vigie_notify::backup::backup_now;

use crate::error::{ApiResult, ok};
use crate::{Caller, Shared};

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new().routes(routes!(backup_run))
}

/// What one backup left.
#[derive(Debug, Serialize, ToSchema)]
pub struct BackupRun {
    /// The sealed archive, `vigie-<date>.tar.age` in the backup dir.
    pub file: String,
    pub bytes: u64,
    /// What the archive holds, by its path in the tar: `state/vigie.db`, `config/…`, `state/…`.
    pub parts: Vec<String>,
    /// The older backups the run removed, past `backup.keep`.
    pub pruned: Vec<String>,
}

/// Write a backup now: a snapshot of the db with the config and state files, sealed to `age.recipient`.
#[utoipa::path(
    post,
    path = "/backup",
    tag = "backup",
    responses(
        (status = 200, description = "The backup written and the older ones pruned", body = BackupRun),
        (status = 400, description = "The Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 409, description = "Only the user's CLI takes a backup", body = crate::Problem)
    )
)]
async fn backup_run(State(deps): State<Shared>, caller: Caller) -> ApiResult {
    caller.require_user("only the user's CLI takes a backup")?;
    let db_file = deps.db().path().to_path_buf();
    ok(backup_now(&deps.env, db_file, deps.now()).await?.json())
}
