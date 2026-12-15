//! Why a call to Mimic gave nothing, in the words a scan report, a follow-up's `error` and a route's 409 or 503 say.

use std::fmt;

use vigie_core::Error;

/// A model call that gave nothing usable: a refusal with exit code 2 ([`crate::model_failed`]).
pub type ModelError = Error;

/// What went wrong between Vigie and Mimic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MimicError {
    /// `mimic.url` or the key is not set: `missing` names which row.
    NotConfigured { missing: &'static str },
    /// The configuration cannot be read (an unreadable key file, a state dir that cannot be resolved).
    Config(String),
    /// Nothing answered at `url`, or what answered is not Mimic's JSON: `why`.
    Unreachable { url: String, why: String },
    /// Mimic answered `status`; `text` is `"<status> <type>: <message>"`.
    Status {
        url: String,
        status: u16,
        text: String,
    },
}

impl MimicError {
    /// The HTTP status Mimic answered, when it answered one.
    pub fn status(&self) -> Option<u16> {
        match self {
            MimicError::Status { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// The message: `Mimic unreachable at <url>: <why>`, `Mimic at <url> refused its key (<status>)`, …
    pub fn report(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for MimicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MimicError::NotConfigured { missing } => write!(
                f,
                "Mimic is not set up: give Vigie its address and key ({missing}): `mimic.url` is in vigie.json, `mimic.key` is the file state/mimic-key"
            ),
            MimicError::Config(why) => f.write_str(why),
            MimicError::Unreachable { url, why } => write!(f, "Mimic unreachable at {url}: {why}"),
            MimicError::Status {
                url,
                status: 401 | 403,
                ..
            } => {
                write!(f, "Mimic at {url} refused its key: set the key again")
            }
            MimicError::Status { url, text, .. } => write!(f, "Mimic at {url} answered {text}"),
        }
    }
}

impl std::error::Error for MimicError {}

impl From<MimicError> for Error {
    fn from(e: MimicError) -> Error {
        crate::model_failed(e.report())
    }
}
