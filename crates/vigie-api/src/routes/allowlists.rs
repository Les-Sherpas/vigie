//! `GET /v1/allowlists/{source}` (spec §3.2): what the settings' allowlist rows pick from, the chats of `whatsapp` and
//! `imessage` or the channels of `slack` that `channels.json` lists, named, and the ones their source holds besides.
//! The names are private contacts: they answer here, never in a log line.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use serde::Serialize;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vigie_channels::allowlist::{Allowlist, Chat, allowlist, read_chats, source_of};
use vigie_core::Error;
use vigie_core::errors::{json_response, problem};

use crate::{Problem, Shared};

/// One chat or channel: its id and the name it shows.
#[derive(Debug, Serialize, ToSchema)]
pub struct ChatBody {
    pub id: String,
    pub label: String,
}

/// The row's chats.
#[derive(Debug, Serialize, ToSchema)]
pub struct AllowlistBody {
    /// The source's chats the list does not hold
    pub available: Vec<ChatBody>,
    /// Why the source could not be read
    #[schema(required = true)]
    pub error: Option<String>,
    /// The listed chats, each by its stored label, else its name at the source, else its id
    pub selected: Vec<ChatBody>,
}

fn chats(list: Vec<Chat>) -> Vec<ChatBody> {
    list.into_iter()
        .map(|Chat { id, label }| ChatBody { id, label })
        .collect()
}

impl From<Allowlist> for AllowlistBody {
    fn from(a: Allowlist) -> AllowlistBody {
        AllowlistBody {
            available: chats(a.available),
            error: a.error,
            selected: chats(a.selected),
        }
    }
}

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new().routes(routes!(source_allowlist))
}

/// The chats (Slack: channels) `channels.json` lists for `whatsapp`, `imessage` or `slack`, named, and the ones the
/// source holds besides. A source that cannot be read still answers the listed chats, and says why in `error`.
#[utoipa::path(
    get,
    path = "/allowlists/{source}",
    tag = "allowlists",
    params(("source" = String, Path, description = "whatsapp, imessage or slack")),
    responses(
        (status = 200, description = "The row's chats", body = AllowlistBody),
        (status = 401, description = "Missing or wrong bearer token", body = Problem),
        (status = 404, description = "No such source", body = Problem),
        (status = 409, description = "channels.json cannot be read", body = Problem),
    )
)]
async fn source_allowlist(State(deps): State<Shared>, Path(source): Path<String>) -> Response {
    let Some(which) = source_of(&source) else {
        return Error::NotFound(format!(
            "no allowlist {source:?}: one of whatsapp, imessage, slack"
        ))
        .into_response();
    };
    let read = read_chats(deps.env.clone(), which).await;
    match allowlist(&deps.env, which, read) {
        Ok(found) => match serde_json::to_value(AllowlistBody::from(found)) {
            Ok(value) => json_response(StatusCode::OK, &value),
            Err(e) => problem(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        },
        Err(e) => e.into_response(),
    }
}
