//! `GET /v1/health`, no token: whether `vigied` runs and its db answers. an integrator's status line and clock-skew
//! check read it (spec §3.2).

use std::sync::PoisonError;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use rusqlite::OptionalExtension as _;
use serde::Serialize;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vigie_core::Error;
use vigie_core::errors::{json_response, problem};
use vigie_db::Db;
use vigie_hooks::events::IMPORTED_TS;
use vigie_hooks::outbox::{Health as Outbox, health as outbox_health};
use vigie_import::tables::SHA256_KEY;
use vigie_model::health::mimic_status;
use vigie_scout::pauses::paused;

use crate::{Problem, Shared};

/// What `GET /v1/health` answers.
#[derive(Debug, Serialize, ToSchema)]
pub struct Health {
    pub ok: bool,
    /// The running `vigied`'s version.
    pub version: String,
    /// This build supports exact OMP model refs. Older builds omit this field. It does not probe gateway readiness.
    #[schema(required = false)]
    pub omp_model_selectors: bool,
    /// Its clock, epoch seconds: what a clock-skew check compares.
    pub now: f64,
    /// `ok` when the db answers.
    pub db: String,
    /// `ok` when Mimic answers its model list to the configured key, else why not (probed at most every 60 s).
    pub mimic: String,
    /// `running`, or `paused: <reasons>` while `scout_pauses` holds a row: no scan starts.
    pub scheduler: String,
    /// The webhook outbox.
    pub outbox: OutboxHealth,
    /// The import that filled this db: when, and the SHA-256 of the snapshot it came from; none before one.
    pub imported: Option<Imported>,
}

/// The import `vigie.db` holds (`meta`).
#[derive(Debug, Serialize, ToSchema)]
pub struct Imported {
    /// When it ran, epoch seconds.
    pub ts: f64,
    /// The SHA-256 of the `state.db` snapshot it imported, hex.
    pub source_sha256: String,
}

/// The webhook outbox's state.
#[derive(Debug, Serialize, ToSchema)]
pub struct OutboxHealth {
    /// Undelivered events, the stuck ones included.
    pub pending: i64,
    /// Undelivered events marked failed: rejected for good (a 4xx other than 401, 408, 429), or out of retries.
    pub stuck: i64,
    /// When the oldest undelivered event was queued; none when nothing waits.
    pub oldest_ts: Option<f64>,
}

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new().routes(routes!(health))
}

/// What the db says: the scouts' pauses, the outbox, the import.
fn facts(db: &Db) -> Result<Facts, Error> {
    let meta = |key: &str| -> Result<Option<String>, Error> {
        Ok(db
            .conn()
            .query_row("SELECT value FROM meta WHERE key=?", [key], |row| {
                row.get(0)
            })
            .optional()?)
    };
    let imported = match (
        meta(IMPORTED_TS)?.and_then(|ts| ts.parse().ok()),
        meta(SHA256_KEY)?,
    ) {
        (Some(ts), Some(source_sha256)) => Some(Imported { ts, source_sha256 }),
        _ => None,
    };
    Ok(Facts {
        paused: paused(db)?,
        outbox: outbox_health(db)?,
        imported,
    })
}

struct Facts {
    paused: Option<String>,
    outbox: Outbox,
    imported: Option<Imported>,
}

/// Whether `vigied` runs, its db answers and Mimic is usable.
#[utoipa::path(
    get,
    path = "/health",
    tag = "health",
    security(()),
    responses(
        (status = 200, description = "vigied runs and its db answers", body = Health),
        (status = 503, description = "the db does not answer", body = Problem),
    )
)]
async fn health(State(deps): State<Shared>) -> Response {
    let answered = {
        let db = deps.db.lock().unwrap_or_else(PoisonError::into_inner);
        db.conn()
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|e| format!("{}: {e}", db.path().display()))
            .and_then(|_| facts(&db).map_err(|e| e.message().to_owned()))
    };
    match answered {
        Ok(Facts {
            paused: held,
            outbox,
            imported,
        }) => {
            let mimic = mimic_status(&deps.env, deps.clock.as_ref()).await;
            let health = Health {
                ok: true,
                version: env!("CARGO_PKG_VERSION").to_owned(),
                omp_model_selectors: true,
                now: deps.clock.now(),
                db: "ok".to_owned(),
                mimic,
                scheduler: held.unwrap_or_else(|| "running".to_owned()),
                outbox: OutboxHealth {
                    pending: outbox.pending,
                    stuck: outbox.stuck,
                    oldest_ts: outbox.oldest_ts,
                },
                imported,
            };
            match serde_json::to_value(&health) {
                Ok(value) => json_response(StatusCode::OK, &value),
                Err(e) => problem(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
            }
        }
        Err(why) => problem(StatusCode::SERVICE_UNAVAILABLE, &why),
    }
}
