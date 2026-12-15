//! Who a request acts for (spec §3.1). A mutation carries `Vigie-Caller`, one of `user`, `main@<workspace>`,
//! `session:<name>@<workspace>` or `service`; the CLI token's calls always run as `user`, whatever the header says.
//! The integrator applies its own access rules before it calls, so Vigie trusts the header and only refuses, as a second line, a
//! caller class a leaf never accepts ([`Caller::require_user`]).

use axum::extract::FromRequestParts;
use axum::http::request::Parts;

use crate::TokenKind;
use crate::error::ApiError;
use vigie_core::Error;

/// The header a service-token call names its caller in.
pub const HEADER: &str = "vigie-caller";

/// What the header may say.
pub const FORMS: &str = "user, main@<workspace>, session:<name>@<workspace> or service";

/// The user's former header value, still read as [`Caller::User`] for one release so an integrator that sends it keeps
/// working while it moves to `user`.
const LEGACY_USER: &str = "loup";

/// Who acts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    /// The user whose inbox it is: the CLI, or a passkey session in the panel.
    User,
    /// A main session, by its workspace.
    Main { workspace: String },
    /// Any other session.
    Session { name: String, workspace: String },
    /// The integrator itself, acting for nobody in particular.
    Service,
}

impl Caller {
    /// The caller a header value names.
    pub fn parse(value: &str) -> Option<Caller> {
        match value {
            "user" | LEGACY_USER => return Some(Caller::User),
            "service" => return Some(Caller::Service),
            _ => {}
        }
        if let Some(workspace) = value.strip_prefix("main@") {
            return (!workspace.is_empty()).then(|| Caller::Main {
                workspace: workspace.to_owned(),
            });
        }
        let (name, workspace) = value.strip_prefix("session:")?.split_once('@')?;
        (!name.is_empty() && !workspace.is_empty()).then(|| Caller::Session {
            name: name.to_owned(),
            workspace: workspace.to_owned(),
        })
    }

    /// The caller as the header writes it: what `recorded_by` holds where a write records its caller.
    pub fn label(&self) -> String {
        match self {
            Caller::User => "user".to_owned(),
            Caller::Service => "service".to_owned(),
            Caller::Main { workspace } => format!("main@{workspace}"),
            Caller::Session { name, workspace } => format!("session:{name}@{workspace}"),
        }
    }

    /// A leaf only the user's own hand reaches (their CLI, their panel): any other caller is refused in `refusal`'s
    /// words.
    pub fn require_user(&self, refusal: &str) -> Result<(), Error> {
        if *self == Caller::User {
            Ok(())
        } else {
            Err(Error::refused(refusal))
        }
    }
}

/// The caller `parts` carry: the CLI token's call is the user's whatever the header says; any other names its caller.
fn caller_of(parts: &Parts) -> Result<Caller, ApiError> {
    if parts.extensions.get::<TokenKind>() == Some(&TokenKind::Cli) {
        return Ok(Caller::User);
    }
    let value = parts.headers.get(HEADER).ok_or_else(|| {
        ApiError::invalid(format!("a mutation needs a Vigie-Caller header: {FORMS}"))
    })?;
    value
        .to_str()
        .ok()
        .and_then(Caller::parse)
        .ok_or_else(|| ApiError::invalid(format!("Vigie-Caller is one of {FORMS}")))
}

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = ApiError;

    fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> impl Future<Output = Result<Caller, ApiError>> + Send {
        std::future::ready(caller_of(parts))
    }
}

#[cfg(test)]
mod tests {
    use super::Caller;

    #[test]
    fn a_header_names_one_of_the_four_callers_and_writes_back_as_it_was_read() {
        for value in ["user", "service", "main@/work/api", "session:ann@/work/api"] {
            assert_eq!(
                Caller::parse(value).map(|c| c.label()).as_deref(),
                Some(value)
            );
        }
        for value in [
            "",
            "User",
            "Loup",
            "main@",
            "main",
            "session:@w",
            "session:x",
            "session:x@",
            "root",
        ] {
            assert_eq!(Caller::parse(value), None, "{value}");
        }
    }

    #[test]
    fn the_former_loup_value_still_names_the_user_and_writes_back_as_user() {
        assert_eq!(Caller::parse("loup"), Some(Caller::User));
        assert_eq!(Caller::User.label(), "user");
    }
}
