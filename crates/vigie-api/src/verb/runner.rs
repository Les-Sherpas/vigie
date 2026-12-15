//! Run one argv for a caller: the leaf's access class, its gates and its code, then what the CLI prints and its exit
//! code, a refusal included (`{"error": …}` on stdout, exit 1; a usage error on stderr, exit 2), so a thin client prints
//! it as it is.

use std::fmt::Write as _;

use serde::Serialize;
use serde_json::{Map, Value};
use utoipa::ToSchema;
use vigie_actions::live::ActionDeps;
use vigie_core::Error;
use vigie_core::json::dumps;

use super::catalogue::tree;
use super::cli::{Resolved, leaf_usage_error, resolve, unknown_verb};
use super::gate::check_access;
use super::{Ctx, Output, sink};
use crate::error::ApiError;
use crate::{Caller, Shared};

/// The program name help and usage errors carry.
const PROG: &str = "vigie";

/// Help and usage errors wrap at this width: `vigied` has no terminal of the client's.
const WIDTH: usize = 80;

/// What a verb printed and its exit code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct VerbRun {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// `{"error": …}`, or `{"needs": …, …detail}`, as the CLI prints a refusal.
fn refusal(e: &Error) -> String {
    let mut body = Map::new();
    if let Error::NeedsHuman { message, detail } = e {
        body.insert("needs".to_owned(), Value::from(message.as_str()));
        body.extend(detail.iter().map(|(k, v)| (k.clone(), v.clone())));
    } else {
        body.insert("error".to_owned(), Value::from(e.message()));
    }
    format!("{}\n", dumps(&Value::Object(body)))
}

/// Run `argv` as `caller`. An argv that names a verb the tree does not have is `400`; anything else is a run, whatever
/// it ends in.
pub async fn run(
    deps: &Shared,
    actions: Option<ActionDeps>,
    caller: Caller,
    argv: &[String],
    stdin: Option<Vec<u8>>,
    voice: Option<String>,
) -> Result<VerbRun, ApiError> {
    let root = tree();
    if let Some(unknown) = unknown_verb(root, argv) {
        return Err(ApiError::invalid(format!(
            "no verb `{unknown}`: GET /v1/verbs lists them"
        )));
    }
    let (path, leaf, parsed) = match resolve(root, PROG, argv, WIDTH) {
        Resolved::Help(text) => {
            return Ok(VerbRun {
                code: 0,
                stdout: text,
                stderr: String::new(),
            });
        }
        Resolved::Usage(text) => {
            return Ok(VerbRun {
                code: 2,
                stdout: String::new(),
                stderr: text,
            });
        }
        Resolved::Run { path, leaf, args } => (path, leaf, args),
    };
    let names = path.get(1..).unwrap_or_default();
    let shown = names.join(" ");
    let (result, logged) = if let Err(e) = check_access(&shown, leaf.data.access, &caller) {
        (Err(e), String::new())
    } else {
        let ctx = Ctx {
            args: parsed,
            deps: deps.clone(),
            actions,
            caller,
            stdin,
            voice,
            now: deps.now(),
        };
        sink::capture(leaf.data.handler.run(ctx)).await
    };
    let mut ran = VerbRun {
        code: 0,
        stdout: String::new(),
        stderr: logged,
    };
    match result {
        Ok(Output::Usage(message)) => {
            ran.code = 2;
            ran.stderr
                .push_str(&leaf_usage_error(root, PROG, names, &message, WIDTH));
        }
        Ok(Output::Json(value)) => ran.stdout = format!("{}\n", dumps(&value)),
        Ok(Output::Text(text)) if text.is_empty() => {}
        Ok(Output::Text(text)) => ran.stdout = format!("{text}\n"),
        Err(e) if e.is_refusal() => {
            ran.code = e.exit_code();
            ran.stdout = refusal(&e);
        }
        Err(e) => {
            ran.code = 1;
            let _ = writeln!(ran.stderr, "{PROG}: {shown}: {}", e.message());
        }
    }
    Ok(ran)
}
