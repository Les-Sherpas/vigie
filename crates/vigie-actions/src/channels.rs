//! How a failed channel call is told: the errors the reply drafts, sends and follow-up runs share.

use vigie_channels::mcp::McpFailure;
use vigie_core::Error;

/// A server that gave no reply is the channel unreachable (503); a refusal of a tool call is a plain failure of the
/// send, by its text.
pub(super) fn mcp_error(e: &McpFailure) -> Error {
    match e {
        McpFailure::Unreachable(text) => Error::Unavailable(text.clone()),
        McpFailure::Mcp(text) => Error::internal(text),
    }
}

/// A send that did not go out, told as `message`: 503 when its channel could not be reached (spec §3.1), else a
/// refusal with `exit_code`.
pub(super) fn send_failed(cause: &Error, message: String, exit_code: i32) -> Error {
    if matches!(cause, Error::Unavailable(_)) {
        Error::Unavailable(message)
    } else {
        Error::refused_with(message, exit_code)
    }
}
