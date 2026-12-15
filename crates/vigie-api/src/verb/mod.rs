//! The verb runner (spec §1.3): one implementation of the leaves of `vigie todo|scout|notify|notify-sync`, which
//! `POST /v1/verb` runs for both binaries and `GET /v1/verbs` lists. The tree is the leaves' own ([`catalogue`]: their
//! options, help and access class, with their printed text), parsed by `clap` ([`cli`]); [`runner`] runs an argv for a
//! caller and answers what the CLI prints and its exit code; each leaf's body is in [`leaves`].

pub mod catalogue;
pub mod cli;
pub mod gate;
pub mod leaves;
pub mod runner;
pub mod sink;

use std::pin::Pin;
use std::sync::MutexGuard;

use serde_json::Value;
use vigie_actions::live::ActionDeps;
use vigie_core::Error;
use vigie_db::Db;
use vigie_store::store::Todo;

use crate::{Caller, Shared};
use cli::ParsedArgs;
pub use gate::Access;

/// What a handler prints.
#[derive(Clone, Debug, PartialEq)]
pub enum Output {
    /// Printed as `json::dumps` and a newline.
    Json(Value),
    /// Printed as is with a newline; nothing when empty.
    Text(String),
    /// A usage error the handler found (`todo add`'s `--from`): printed as a parse error of its leaf, `error:
    /// <message>` and the leaf's usage, on stderr, exit 2.
    Usage(String),
}

/// What a handler is given.
#[derive(Debug)]
pub struct Ctx {
    /// Its parsed options.
    pub args: ParsedArgs,
    /// The db, the clock and the env every route shares.
    pub deps: Shared,
    /// What the follow-ups, the replies and the chat lookup reach through; none in a `vigied` that has
    /// no actions wired.
    pub actions: Option<ActionDeps>,
    /// Who runs the verb.
    pub caller: Caller,
    /// What the client read on its side: stdin, whole.
    pub stdin: Option<Vec<u8>>,
    /// The user's voice text the request carried: what the draft verbs write in; none for a request without one.
    pub voice: Option<String>,
    /// Epoch seconds at the start of the verb.
    pub now: f64,
}

impl Ctx {
    /// The db, for one synchronous stretch of a handler (never held across an await).
    pub fn db(&self) -> MutexGuard<'_, Db> {
        self.deps.db()
    }

    /// The actions' deps, or `Unavailable` where this `vigied` was wired without them.
    pub fn actions(&self) -> Result<&ActionDeps, Error> {
        self.actions
            .as_ref()
            .ok_or_else(|| Error::Unavailable("this verb is not served by this vigied".to_owned()))
    }

    /// A required option the parser has already checked.
    pub fn required(&self, name: &str) -> Result<&str, Error> {
        self.args
            .str(name)
            .ok_or_else(|| Error::internal(format!("--{name} is required")))
    }

    /// A required integer option the parser has already checked.
    pub fn required_int(&self, name: &str) -> Result<i64, Error> {
        self.args
            .int(name)
            .ok_or_else(|| Error::internal(format!("--{name} is required")))
    }
}

/// A handler's serializable answer, printed as JSON.
pub(crate) fn json(value: impl serde::Serialize) -> Result<Output, Error> {
    Ok(Output::Json(serde_json::to_value(value)?))
}

/// A todo as the verbs print it: the panel's shape, `subjects` the slugs of the tickets linked in the caller's own
/// workspace (none for the user, who names none), and no `tickets` (the API's field, not the CLI's).
pub(crate) fn todo_json(todo: Todo, caller: &Caller) -> Result<Value, Error> {
    let todo = match caller {
        Caller::Main { workspace } | Caller::Session { workspace, .. } => todo.viewed_by(workspace),
        Caller::User | Caller::Service => todo,
    };
    let mut value = serde_json::to_value(todo)?;
    if let Some(map) = value.as_object_mut() {
        map.shift_remove("tickets");
    }
    Ok(value)
}

pub type HandlerFuture = Pin<Box<dyn Future<Output = Result<Output, Error>> + Send>>;
pub type Handle = Box<dyn Fn(Ctx) -> HandlerFuture + Send + Sync>;

/// One verb's code.
pub struct Handler(Handle);

impl Handler {
    pub fn sync(f: impl Fn(Ctx) -> Result<Output, Error> + Send + Sync + 'static) -> Handler {
        Handler(Box::new(move |ctx| Box::pin(std::future::ready(f(ctx)))))
    }

    pub fn async_fn<F, Fut>(f: F) -> Handler
    where
        F: Fn(Ctx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Output, Error>> + Send + 'static,
    {
        Handler(Box::new(move |ctx| Box::pin(f(ctx))))
    }

    pub(crate) fn run(&self, ctx: Ctx) -> HandlerFuture {
        (self.0)(ctx)
    }
}

impl std::fmt::Debug for Handler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Handler")
    }
}

/// A leaf's payload in the tree: who may run it and its code.
#[derive(Debug)]
pub struct Verb {
    pub access: Access,
    pub handler: Handler,
}
