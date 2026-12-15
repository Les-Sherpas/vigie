//! The host's secrets, each sealed with age in `vigie.db` (`store`), the key pair that seals and opens them (`age`),
//! which MCP servers read which (`refs`), and the registry of the secrets Vigie itself reads ([`VIGIE_SECRETS`]), the
//! only handles [`read_secret`] takes. `!cmd` values resolve through [`command_value`].

pub mod age;
pub mod refs;
pub mod store;

use std::time::Duration;

use serde::{Deserialize, Serialize};
use vigie_core::{Env, Error, StateDir};
use vigie_db::Db;

use crate::exec::{Call, Exec};

pub use store::{CannotOpen, PutOutcome, SecretStore, StoredRow};

/// The two lists a `${VAR}` comes from, `perso` first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Perso,
    Work,
}

impl Scope {
    /// Both scopes, in order.
    pub const ALL: [Scope; 2] = [Scope::Perso, Scope::Work];

    pub const fn name(self) -> &'static str {
        match self {
            Scope::Perso => "perso",
            Scope::Work => "work",
        }
    }

    pub fn parse(text: &str) -> Option<Scope> {
        Scope::ALL.into_iter().find(|scope| scope.name() == text)
    }
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// One secret Vigie reads itself: where it lives. Read at each use: the next one sees a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecretRef {
    pub scope: Scope,
    pub name: &'static str,
}

/// The registry's handles: the secrets Vigie's own readers take.
#[derive(Debug, Clone, Copy)]
pub struct VigieSecrets {
    pub ntfy_token: SecretRef,
}

pub const VIGIE_SECRETS: VigieSecrets = VigieSecrets {
    ntfy_token: SecretRef {
        scope: Scope::Perso,
        name: "NTFY_TOKEN",
    },
};

/// `scope/NAME` from what `vigie secret set perso/NAME` takes: a scope, a slash, a name.
pub fn parse_place(text: &str) -> Result<(Scope, &str), Error> {
    let shown = "a secret is named <scope>/<NAME>, the scope perso or work";
    let (scope, name) = text.split_once('/').ok_or_else(|| Error::refused(shown))?;
    let scope = Scope::parse(scope).ok_or_else(|| Error::refused(shown))?;
    Ok((scope, store::valid_name(name)?))
}

/// One registry secret's value for Vigie's own readers, on a short connection of its own to the state dir's db, the
/// read stamped best effort. `None`: never set. A value that cannot be opened is `Skipped`, naming it.
pub fn read_secret(env: &Env, secret: &SecretRef, now: f64) -> Result<Option<String>, Error> {
    let db = Db::open(&StateDir::resolve(env)?.db_file(), env)?;
    let store = SecretStore::new(&db, env);
    let Some(row) = store.stored_one(secret.scope, secret.name)? else {
        return Ok(None);
    };
    let value = store.open(&row).map_err(|e| {
        Error::Skipped(format!(
            "{}/{} cannot be opened: {}",
            secret.scope, secret.name, e.0
        ))
    })?;
    store.mark_read(secret.scope, secret.name, now);
    Ok(Some(value))
}

/// [`read_secret`] for a reader that cannot go on without it: never set is `Skipped` too, naming it.
pub fn require_secret(env: &Env, secret: &SecretRef, now: f64) -> Result<String, Error> {
    read_secret(env, secret, now)?
        .ok_or_else(|| Error::Skipped(format!("{}/{} not set", secret.scope, secret.name)))
}

/// How long a `!cmd` value's command may run.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// `!cmd` → the command's stdout, trimmed, resolved at call time the way an MCP header is; anything else is the value
/// itself. `what` names it in the refusal (`Skipped`), so a failing command says which one died.
pub fn command_value(
    exec: &dyn Exec,
    value: &str,
    what: &str,
    timeout: Duration,
) -> Result<String, Error> {
    let Some(command) = value.strip_prefix('!') else {
        return Ok(value.to_owned());
    };
    let call = Call::new(["/bin/sh", "-c", command]).timeout(timeout);
    let ran = exec.run(&call);
    let out = ran.out.trim();
    if ran.code == 0 && !out.is_empty() {
        return Ok(out.to_owned());
    }
    // Never its stderr: a command that prints the secret there would put it in the refusal.
    let why = if ran.timed_out {
        "timed out".to_owned()
    } else if ran.code != 0 {
        format!("exit {}", ran.code)
    } else {
        "no output".to_owned()
    };
    Err(Error::Skipped(format!("{what} command failed: {why}")))
}
