//! Each group's routes, each route with its `#[utoipa::path]`: the router and the document are built together. A group
//! is one module and one `.merge` line here.

pub mod allowlists;
pub mod backup;
pub mod events;
pub mod followups;
pub mod health;
pub mod icons;
pub mod ids;
pub mod import;
pub mod investigate;
pub mod mcp_auth;
pub mod outbox;
pub mod prompts;
pub mod schedules;
pub mod scouts;
pub mod settings;
pub mod test_seed;
pub mod todos;
pub mod verb;

use utoipa_axum::router::OpenApiRouter;

use crate::Shared;

/// Every route, paths under `/v1`.
pub fn router() -> OpenApiRouter<Shared> {
    OpenApiRouter::new()
        .merge(health::routes())
        .merge(mcp_auth::routes())
        .merge(allowlists::routes())
        .merge(todos::routes())
        .merge(investigate::routes())
        .merge(followups::routes())
        .merge(icons::routes())
        .merge(settings::routes())
        .merge(prompts::routes())
        .merge(ids::routes())
        .merge(scouts::routes())
        .merge(schedules::routes())
        .merge(events::routes())
        .merge(outbox::routes())
        .merge(backup::routes())
        .merge(import::routes())
        .merge(test_seed::routes())
        .merge(verb::routes())
}
