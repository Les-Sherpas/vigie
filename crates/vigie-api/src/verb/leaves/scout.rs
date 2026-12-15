//! `vigie scout enable|disable|sources|add|remove|show|prefilter-report`. A scout is a source switched on; its
//! `scout.scan` schedule row runs its scans on `scout.model`.

use serde_json::json as object;
use vigie_core::{Error, StateDir};
use vigie_scout::prefilter::report;
use vigie_scout::show::show;
use vigie_scout::switch::{disable_source, enable_source, remove_source};
use vigie_store::sources::{add_source, listed_sources};

use crate::verb::gate::{Gate, require_main_or_user};
use crate::verb::{Ctx, Output, json};

const ADD_GATE: Gate = Gate {
    does: "adds scout sources",
    instead: "message the main session the source to add",
};

const REMOVE_GATE: Gate = Gate {
    does: "removes scout sources",
    instead: "message the main session the source to remove",
};

pub(crate) fn enable(ctx: Ctx) -> Result<Output, Error> {
    json(enable_source(&ctx.db(), ctx.required("source")?, ctx.now)?)
}

pub(crate) fn disable(ctx: Ctx) -> Result<Output, Error> {
    json(disable_source(&ctx.db(), ctx.required("source")?, ctx.now)?)
}

pub(crate) fn sources(ctx: Ctx) -> Result<Output, Error> {
    Ok(Output::Json(
        object!({ "listed": listed_sources(&ctx.db())? }),
    ))
}

pub(crate) fn add(ctx: Ctx) -> Result<Output, Error> {
    require_main_or_user(&ctx.caller, &ADD_GATE)?;
    let listed = add_source(&ctx.db(), ctx.required("source")?, ctx.now)?;
    Ok(Output::Json(object!({ "listed": listed })))
}

pub(crate) fn remove(ctx: Ctx) -> Result<Output, Error> {
    require_main_or_user(&ctx.caller, &REMOVE_GATE)?;
    json(remove_source(&ctx.db(), ctx.required("source")?, ctx.now)?)
}

pub(crate) fn show_verb(ctx: Ctx) -> Result<Output, Error> {
    json(show(&ctx.db(), ctx.required("source")?)?)
}

pub(crate) fn prefilter_report(ctx: Ctx) -> Result<Output, Error> {
    let dir = StateDir::resolve(&ctx.deps.env)?;
    json(report(&ctx.db(), ctx.args.str("since"), dir.path())?)
}
