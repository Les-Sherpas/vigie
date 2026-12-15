//! One ntfy push, and the verdict collector run by hand.

use std::sync::Arc;

use serde_json::json;
use vigie_channels::exec::RealExec;
use vigie_core::Error;
use vigie_core::http::HttpClient;
use vigie_notify::ntfy::notify;
use vigie_notify::sync::notify_sync;

use crate::verb::{Ctx, Output};

/// `vigie notify`: one ntfy push to the user; exit 1 unless sent.
pub(crate) async fn notify_verb(ctx: Ctx) -> Result<Output, Error> {
    let title = ctx.required("title")?;
    let message = ctx.required("message")?;
    let refused = |e: Error| Error::refused(e.message());
    let http = HttpClient::new(&ctx.deps.env).map_err(refused)?;
    let result = notify(&http, &ctx.deps.env, ctx.now, title, message)
        .await
        .map_err(refused)?;
    if result != "sent" {
        return Err(Error::refused(result));
    }
    Ok(Output::Json(json!({ "notify": result })))
}

/// `vigie notify-sync`: fold the verdicts from the ntfy topic into the notification log, as `vigied` does every five
/// minutes.
pub(crate) async fn notify_sync_verb(ctx: Ctx) -> Result<Output, Error> {
    let http = HttpClient::new(&ctx.deps.env)?;
    let exec = Arc::new(RealExec::new(ctx.deps.env.clone()));
    Ok(Output::Json(
        notify_sync(&ctx.deps.env, exec, &http, ctx.now).await?,
    ))
}
