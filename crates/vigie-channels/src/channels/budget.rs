//! `SlackCapped`, the `Skipped` that says this scan's Slack call budget is spent.
//!
//! TS tells it apart with `instanceof SlackCapped`; here it is an [`Error::Skipped`] whose text has the one shape
//! [`super::slack_mcp`] writes, told apart by [`is_slack_capped`].

use vigie_core::Error;

const PREFIX: &str = "slack: ";
const SUFFIX: &str = "calls this scan, the rest waits for the next scan";

/// `new SlackCapped(message)`.
pub fn slack_capped(message: String) -> Error {
    Error::Skipped(message)
}

/// `e instanceof SlackCapped`: a skip that names a spent Slack budget.
pub fn is_slack_capped(e: &Error) -> bool {
    matches!(e, Error::Skipped(message) if is_slack_capped_text(message))
}

/// Whether a skip's text is the one shape the paced Slack session writes when the budget refuses a call.
pub fn is_slack_capped_text(message: &str) -> bool {
    message.starts_with(PREFIX) && message.ends_with(SUFFIX)
}
