//! `vigied`'s HTTP API (spec §3): the axum router built with its `OpenAPI` document (`routes`, `openapi`), behind the
//! token gate.
//!
//! The gate: every route but `/v1/health`, `/v1/mcp-auth/callback` and `/v1/openapi.json` needs
//! `Authorization: Bearer <token>`, its SHA-256 compared in constant time with the service token's hash
//! (`state/service-token.sha256`) and the CLI token's (`state/cli-token`, hashed at boot). Anything else is 401
//! `{"error": …}`. The token that matched rides the request as a [`TokenKind`] extension: a CLI token's call always
//! runs as caller `user`.
//!
//! The routes: the to-do, link, icon, settings, prompt and id groups of spec §3.2 (`routes`), the follow-ups and the
//! investigate of a to-do (`vigie-actions`, [`app_with_actions`]); who acts is [`Caller`]
//! (`Vigie-Caller`), what a route fails with is [`ApiError`] in the one error body, and a body is read within its cap
//! (`caps`). The rows and writes of settings a later feature owns are registered with [`settings::Providers`].

pub mod caller;
pub mod caps;
pub mod error;
pub mod extract;
pub mod openapi;
pub mod routes;
pub mod schema;
pub mod settings;
pub mod verb;

pub use caller::Caller;
pub use error::{ApiError, ApiResult};

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Serialize;
use utoipa::ToSchema;
use vigie_actions::live::ActionDeps;
use vigie_core::digest::{same_bytes, sha256, unhex};
use vigie_core::errors::problem;
use vigie_core::{Clock, Env, Error, StateDir};
use vigie_db::Db;
use vigie_scout::scheduler::{Actions, Scheduler};

/// The routes no token guards: the health probe, the OAuth redirect a browser lands on, the document.
pub const OPEN_PATHS: [&str; 3] = ["/v1/health", "/v1/mcp-auth/callback", "/v1/openapi.json"];

/// What every route shares.
#[derive(Debug)]
pub struct ApiDeps {
    pub db: Arc<Mutex<Db>>,
    pub clock: Arc<dyn Clock>,
    pub env: Env,
    pub tokens: Arc<Tokens>,
}

impl ApiDeps {
    /// The db, for one synchronous stretch of a route (never held across an await).
    pub fn db(&self) -> MutexGuard<'_, Db> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Now, epoch seconds.
    pub fn now(&self) -> f64 {
        self.clock.now()
    }
}

/// The deps every route shares.
pub type Shared = Arc<ApiDeps>;

/// The body of every failure: `{"error": <text>}`.
#[derive(Debug, Serialize, ToSchema)]
pub struct Problem {
    pub error: String,
}

/// Which token a request carried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    /// The integrator's service token.
    Service,
    /// The local CLI's token: its calls run as caller `user`.
    Cli,
}

/// The two tokens' SHA-256 hashes. `vigied` never holds the service token itself.
pub struct Tokens {
    service: Vec<u8>,
    cli: Vec<u8>,
}

impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Tokens { .. }")
    }
}

impl Tokens {
    /// From the two hashes (32 bytes each).
    pub fn new(service_hash: Vec<u8>, cli_hash: Vec<u8>) -> Tokens {
        Tokens {
            service: service_hash,
            cli: cli_hash,
        }
    }

    /// From the state dir: the service token's hash as `vigie init` wrote it, and the CLI token hashed here. A missing
    /// or malformed file is refused, naming it and `vigie init`.
    pub fn from_state(state: &StateDir) -> Result<Tokens, Error> {
        let read = |path: std::path::PathBuf| -> Result<String, Error> {
            match std::fs::read_to_string(&path) {
                Ok(text) => Ok(text.trim().to_owned()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::refused(format!(
                    "{} is missing: run `vigie init` first",
                    path.display()
                ))),
                Err(e) => Err(Error::io(&path, &e)),
            }
        };
        let hash_file = state.service_token_hash_file();
        let service = unhex(&read(hash_file.clone())?)
            .filter(|hash| hash.len() == 32)
            .ok_or_else(|| {
                Error::refused(format!(
                    "{} is not a SHA-256 in hex: run `vigie init` again on a fresh state dir",
                    hash_file.display()
                ))
            })?;
        let cli_file = state.cli_token_file();
        let cli = read(cli_file.clone())?;
        if cli.is_empty() {
            return Err(Error::refused(format!(
                "{} is empty: run `vigie init` again on a fresh state dir",
                cli_file.display()
            )));
        }
        Ok(Tokens::new(service, sha256(cli.as_bytes())))
    }

    /// The token an `Authorization` header carries, if it is one of the two. Both hashes are compared in constant
    /// time, whichever matches.
    pub fn check(&self, authorization: Option<&str>) -> Option<TokenKind> {
        let token = authorization?.strip_prefix("Bearer ")?;
        let given = sha256(token.as_bytes());
        let service = same_bytes(&given, &self.service);
        let cli = same_bytes(&given, &self.cli);
        if service {
            Some(TokenKind::Service)
        } else if cli {
            Some(TokenKind::Cli)
        } else {
            None
        }
    }
}

/// The token gate, as a middleware over the whole router: an open path passes, any other needs one of the two tokens
/// (401 otherwise), whose kind it leaves on the request.
pub async fn gate(State(tokens): State<Arc<Tokens>>, mut request: Request, next: Next) -> Response {
    if OPEN_PATHS.contains(&request.uri().path()) {
        return next.run(request).await;
    }
    let authorization = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    match tokens.check(authorization) {
        Some(kind) => {
            request.extensions_mut().insert(kind);
            next.run(request).await
        }
        None => problem(StatusCode::UNAUTHORIZED, "missing or wrong bearer token"),
    }
}

/// A path no route serves: 404 in the error body every route uses.
async fn no_route(request: Request) -> Response {
    problem(
        StatusCode::NOT_FOUND,
        &format!("no route {} {}", request.method(), request.uri().path()),
    )
}

/// A route asked with a method it does not serve: 405 in the same body.
async fn no_method(request: Request) -> Response {
    problem(
        StatusCode::METHOD_NOT_ALLOWED,
        &format!(
            "{} {} is not served",
            request.method(),
            request.uri().path()
        ),
    )
}

/// `GET /v1/openapi.json`: the document, as `openapi::text` writes it.
async fn openapi_json() -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        openapi::text(),
    )
        .into_response()
}

/// The whole API: every route of `routes`, the document, the 404 and 405 fallbacks, behind the gate.
pub fn app(deps: Shared) -> Router {
    app_with(deps, settings::Providers::default())
}

/// [`app`] with the settings rows and writes a feature beyond Vigie's own contributes (`settings::SettingsProvider`),
/// over a scheduler with no action registered: `POST /v1/schedules/{name}/run` then records `no handler`.
pub fn app_with(deps: Shared, providers: settings::Providers) -> Router {
    let scheduler = Scheduler::new(
        Arc::clone(&deps.db),
        Arc::clone(&deps.clock),
        deps.env.clone(),
        Actions::default(),
    );
    app_with_scheduler(deps, providers, scheduler)
}

/// [`app_with`] over the scheduler `vigied` runs: `POST /v1/schedules/{name}/run` fires a row through its actions. The
/// follow-up routes answer 503 (`follow-ups are not served by this vigied`): see [`app_with_actions`].
pub fn app_with_scheduler(
    deps: Shared,
    providers: settings::Providers,
    scheduler: Scheduler,
) -> Router {
    app_with_actions(deps, providers, scheduler, None)
}

/// The whole API as `vigied` serves it: [`app_with_scheduler`] with the actions (`vigie-actions`: Mimic, the channels, the
/// calendar orders' tasks) the follow-up routes carry out.
pub fn app_with_actions(
    deps: Shared,
    providers: settings::Providers,
    scheduler: Scheduler,
    actions: Option<ActionDeps>,
) -> Router {
    let (router, _) = openapi::routed().split_for_parts();
    let router = match actions {
        Some(actions) => router.layer(axum::Extension(actions)),
        None => router,
    };
    router
        .layer(axum::Extension(providers))
        .layer(axum::Extension(scheduler))
        .route("/v1/openapi.json", get(openapi_json))
        .fallback(no_route)
        .method_not_allowed_fallback(no_method)
        .layer(middleware::from_fn_with_state(
            Arc::clone(&deps.tokens),
            gate,
        ))
        .with_state(deps)
}
