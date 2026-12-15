//! The actions on a to-do: follow-up runs and replies.
//!
//! - [`followup_run`] (also [`followups`]): a follow-up's decision, calendar, commitment and done kinds: the drafts, the
//!   send, Accept, the lookup and apply orders, dismissing one; [`followup_order`] runs a calendar order as a tokio task
//!   over the calendar tool loop of `vigie-model`.
//! - [`replies`], [`reply_fetch`], [`reply_send`], [`reply_deps`], [`chat`]: the reply drafts, the conversation they
//!   answer, the send on the message's channel, the live clients behind them, and the lookup of a citation's chat.
//! - [`channels`]: how a failed channel call is told.
//! - [`live`]: the clients all of these reach through, built once by `vigied`.

pub mod channels;
pub mod chat;
pub mod followup_order;
pub mod followup_run;
pub mod live;
pub mod replies;
pub mod reply_deps;
pub mod reply_fetch;
pub mod reply_send;
pub mod voice;

pub use followup_run as followups;
