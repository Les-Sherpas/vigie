//! Model access through direct Mimic or exact OMP, with JSON replies and the calendar tool loop (spec §1.7, §1.8).

pub mod calendar;
pub mod client;
pub mod config;
mod conversation;
pub mod error;
pub mod health;
mod omp;
pub mod reply;
pub mod report;
pub mod target;

pub use calendar::{ALLOWED_TOOLS, CalendarOrder, MAX_TURNS, ORDER_TIMEOUT, TOOL_RESULT_MAX};
pub use client::{
    ACK_MAX_TOKENS, ACK_TIMEOUT, CALENDAR_TURN_MAX_TOKENS, CONNECT_TIMEOUT, DRAFT_MAX_TOKENS,
    DRAFT_TIMEOUT, JUDGE_MAX_TOKENS, JUDGE_TIMEOUT, ModelClient, RETRY_DELAYS,
};
pub use config::MimicConfig;
pub use error::{MimicError, ModelError};
pub use reply::{json_reply, model_failed};
pub use report::{Report, parse_report};
pub use target::{Target, check_model};
