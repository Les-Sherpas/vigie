//! Who may run a verb: the access class of every leaf (`Access`, spec §1.3), and the main-session and
//! user gates a leaf's own code applies. The integrator may apply every gate before it forwards, with the main session's name
//! in its words; Vigie is the second line: it knows the caller's class (`Vigie-Caller`), never a session's name.

use vigie_core::Error;

use crate::Caller;

/// Who may run a leaf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Any session, the user, the service.
    Any,
    /// The main session, the user, the service.
    Main,
    /// The user and the service alone.
    User,
    /// Where it is typed: the user and the service, never a session.
    Local,
}

impl Access {
    /// The class as `GET /v1/verbs` names it.
    pub fn name(self) -> &'static str {
        match self {
            Access::Any => "any",
            Access::Main => "main",
            Access::User => "user",
            Access::Local => "local",
        }
    }
}

/// What a gate tells a caller it refuses: what only the main session (or the user) `does`, and what to do `instead`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gate {
    pub does: &'static str,
    pub instead: &'static str,
}

/// The session the caller claims to be: a main session, or any other. None for the user and the service.
pub fn session_of(caller: &Caller) -> Option<String> {
    match caller {
        Caller::User | Caller::Service => None,
        Caller::Main { .. } => Some(caller.label()),
        Caller::Session { name, .. } => Some(name.clone()),
    }
}

/// Who a finding is recorded by: the caller as `Vigie-Caller` names it when it is a session, never a guess; none for
/// the user and the service.
pub fn recorded_by(caller: &Caller) -> Option<String> {
    session_of(caller).map(|_| caller.label())
}

/// Refused unless the caller's class may run the leaf `path` of class `access`.
pub fn check_access(path: &str, access: Access, caller: &Caller) -> Result<(), Error> {
    let Some(session) = session_of(caller) else {
        return Ok(());
    };
    match access {
        Access::Any => Ok(()),
        Access::Local => Err(Error::refused(format!(
            "`vigie {path}` runs where it is typed, never for a session"
        ))),
        Access::User => Err(Error::refused(format!(
            "only the user runs `vigie {path}` (you are {session})"
        ))),
        Access::Main => match caller {
            Caller::Main { .. } => Ok(()),
            _ => Err(Error::refused(format!(
                "only the main session or the user runs `vigie {path}` (you are {session})"
            ))),
        },
    }
}

/// Only the main session passes: the refusal says what only it `does` and what to do `instead`. Its answer is the
/// session as `Vigie-Caller` names it.
pub fn require_main(caller: &Caller, gate: &Gate) -> Result<String, Error> {
    match caller {
        Caller::Main { .. } => Ok(caller.label()),
        _ => Err(Error::refused(format!(
            "only the main session {}{}: {}",
            gate.does,
            session_of(caller).map_or_else(String::new, |a| format!(" (you are {a})")),
            gate.instead
        ))),
    }
}

/// The main session, or a caller that is no session at all: the user or the service. Every other session is refused.
pub fn require_main_or_user(caller: &Caller, gate: &Gate) -> Result<Option<String>, Error> {
    if session_of(caller).is_none() {
        return Ok(None);
    }
    require_main(caller, gate).map(Some)
}

/// The user alone: a caller that is no session (their CLI, their panel, the service). Every session is refused, the main
/// session included.
pub fn require_user(caller: &Caller, gate: &Gate) -> Result<(), Error> {
    match session_of(caller) {
        None => Ok(()),
        Some(session) => Err(Error::refused(format!(
            "only the user {}, from the panel (you are {session}): {}",
            gate.does, gate.instead
        ))),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{Access, Gate, check_access, recorded_by, require_main, require_user};
    use crate::Caller;

    fn callers() -> [Caller; 4] {
        [
            Caller::User,
            Caller::Service,
            Caller::Main {
                workspace: "/w".to_owned(),
            },
            Caller::Session {
                name: "ann".to_owned(),
                workspace: "/w".to_owned(),
            },
        ]
    }

    #[test]
    fn each_class_admits_the_callers_it_names_and_refuses_the_rest_in_the_hosts_words() {
        let admitted = |access| -> Vec<bool> {
            callers()
                .iter()
                .map(|c| check_access("todo add", access, c).is_ok())
                .collect()
        };
        assert_eq!(admitted(Access::Any), [true, true, true, true]);
        assert_eq!(admitted(Access::Main), [true, true, true, false]);
        assert_eq!(admitted(Access::User), [true, true, false, false]);
        assert_eq!(admitted(Access::Local), [true, true, false, false]);
        let [_, _, main, ann] = callers();
        assert_eq!(
            check_access("todo undo", Access::User, &ann)
                .unwrap_err()
                .message(),
            "only the user runs `vigie todo undo` (you are ann)"
        );
        assert_eq!(
            check_access("todo undo", Access::User, &main)
                .unwrap_err()
                .message(),
            "only the user runs `vigie todo undo` (you are main@/w)"
        );
        assert_eq!(
            check_access("scout add", Access::Main, &ann)
                .unwrap_err()
                .message(),
            "only the main session or the user runs `vigie scout add` (you are ann)"
        );
    }

    #[test]
    fn only_the_main_session_passes_its_gate_and_only_a_non_session_passes_the_users() {
        let gate = Gate {
            does: "sets todo levels",
            instead: "message it",
        };
        let [user, _, main, ann] = callers();
        assert_eq!(require_main(&main, &gate).unwrap(), "main@/w");
        assert_eq!(
            require_main(&ann, &gate).unwrap_err().message(),
            "only the main session sets todo levels (you are ann): message it"
        );
        assert_eq!(
            require_main(&user, &gate).unwrap_err().message(),
            "only the main session sets todo levels: message it"
        );
        assert!(require_user(&user, &gate).is_ok());
        assert_eq!(
            require_user(&main, &gate).unwrap_err().message(),
            "only the user sets todo levels, from the panel (you are main@/w): message it"
        );
        assert_eq!(recorded_by(&main).as_deref(), Some("main@/w"));
        assert_eq!(recorded_by(&ann).as_deref(), Some("session:ann@/w"));
        assert_eq!(recorded_by(&user), None);
    }
}
