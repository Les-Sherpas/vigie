//! `POST /v1/import` (spec §6.1, §6.2): an exported bundle (a tar) streamed to a file, unpacked, checked and imported
//! into `vigie.db` in one transaction, or, with `dry_run=1`, into a temporary database that is deleted after, or, with
//! `config_only=1`, only the files the host's preflight needs written (no row). The
//! answer is the report: counts, files and checks, never a row's content. 200 when every check passes; 409 with the
//! same report (and an `error` line) when the database is not empty without `replace=1`, the snapshot's schema is not
//! the one the import reads, another workspace holds rows, or a check failed; 400 when the bundle is not a bundle.

use std::io::Write as _;

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use futures_util::StreamExt as _;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vigie_core::errors::json_response;
use vigie_core::{ConfigDir, Env, Error, StateDir};
use vigie_import::bundle::BUNDLE_MAX;
use vigie_import::{ImportError, Report, Target, prepare};

use crate::error::{ApiError, ApiResult};
use crate::extract::Query;
use crate::{Caller, Shared};

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new().routes(routes!(import_bundle))
}

/// The bundle, as sent: a tar.
#[derive(Debug, Serialize, ToSchema)]
#[schema(value_type = String, format = Binary)]
pub struct BundleTar(pub Vec<u8>);

/// Which import: `dry_run=1` imports into a temporary database and deletes it; `replace=1` backs `vigie.db` up and
/// clears what the import owns before it imports; `config_only=1` writes only the preflight's files.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct ImportQuery {
    /// `1` to check the bundle on a temporary database and change nothing.
    #[serde(default)]
    dry_run: Option<String>,
    /// `1` to import into a database that is not empty, after a backup.
    #[serde(default)]
    replace: Option<String>,
    /// `1` to write only `config/mcp.json`, `state/mimic-key` and `vigie.json`'s `mimic.url` from the bundle (what the
    /// host's preflight needs, before Vigie's MCP logins), no row; neither `dry_run` nor `replace` with it.
    #[serde(default)]
    config_only: Option<String>,
}

fn flag(name: &str, value: Option<&str>) -> Result<bool, ApiError> {
    match value {
        None | Some("" | "0" | "false") => Ok(false),
        Some("1" | "true") => Ok(true),
        Some(other) => Err(ApiError::invalid(format!(
            "{name} is 1 or 0, not {other:?}"
        ))),
    }
}

/// The body into a private file in the state dir, at most [`BUNDLE_MAX`]: it is read as it comes, never held whole.
async fn spool(body: Body, state: &StateDir) -> Result<tempfile::NamedTempFile, ApiError> {
    let mut file = tempfile::Builder::new()
        .prefix("vigie-upload-")
        .tempfile_in(state.path())
        .map_err(|e| Error::io(state.path(), &e))?;
    let mut stream = body.into_data_stream();
    let mut size: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| ApiError::invalid(format!("the body could not be read: {e}")))?;
        size = size.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if size > BUNDLE_MAX {
            return Err(ApiError::http(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("the bundle is larger than {BUNDLE_MAX} bytes"),
            ));
        }
        file.write_all(&chunk)
            .map_err(|e| Error::io(file.path(), &e))?;
    }
    file.flush().map_err(|e| Error::io(file.path(), &e))?;
    Ok(file)
}

fn answer(report: &Report, status: StatusCode) -> ApiResult {
    Ok(json_response(status, &report.to_json()?))
}

/// Import an exported bundle: into `vigie.db` in one transaction, or with `dry_run=1` into a temporary database that
/// is deleted after. Only the user and the service import.
#[utoipa::path(
    post,
    path = "/import",
    tag = "import",
    params(ImportQuery),
    request_body(content((BundleTar = "application/x-tar"))),
    responses(
        (status = 200, description = "Every check passed; the report counts the tables, lists the files and the 12 reads", body = Report),
        (status = 400, description = "The body is not a bundle: not a tar, a file missing, JSON that does not parse, a size or hash that is not the manifest's", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 409, description = "Refused, the report in the body: the database is not empty and replace is not set, the snapshot's schema is not the one read, another workspace holds rows, or a check failed", body = Report),
        (status = 413, description = "The bundle is too large", body = crate::Problem)
    )
)]
async fn import_bundle(
    State(deps): State<Shared>,
    caller: Caller,
    Query(query): Query<ImportQuery>,
    body: Body,
) -> ApiResult {
    if !matches!(caller, Caller::User | Caller::Service) {
        return Err(Error::refused("only the user and the service import a bundle").into());
    }
    let dry_run = flag("dry_run", query.dry_run.as_deref())?;
    let replace = flag("replace", query.replace.as_deref())?;
    let config_only = flag("config_only", query.config_only.as_deref())?;
    if config_only && (dry_run || replace) {
        return Err(ApiError::invalid(
            "config_only writes the preflight's files only: neither dry_run nor replace with it",
        ));
    }
    let state = StateDir::resolve(&deps.env)?;
    let config = ConfigDir::resolve(&deps.env)?;
    let file = spool(body, &state).await?;
    let now = deps.now();
    let env: Env = deps.env.clone();
    let db = std::sync::Arc::clone(&deps.db);
    let outcome = tokio::task::spawn_blocking(move || {
        let target = Target {
            state: &state,
            config: &config,
            env: &env,
        };
        let prepared = prepare(file.path(), target)?;
        if config_only {
            prepared.config_only(target)
        } else if dry_run {
            prepared.dry_run(target, now)
        } else {
            let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            prepared.import(&db, replace, target, now)
        }
    })
    .await
    .map_err(|e| Error::internal(format!("the import task failed: {e}")))?;
    match outcome {
        Ok(report) => answer(&report, StatusCode::OK),
        Err(ImportError::Refused(report)) => answer(&report, StatusCode::CONFLICT),
        Err(ImportError::Bad(why)) => Err(ApiError::invalid(why)),
        Err(ImportError::Core(e)) => Err(e.into()),
    }
}
