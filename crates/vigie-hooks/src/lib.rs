//! Event delivery and the event inbox (spec §3.3, §3.4).
//!
//! - [`sign`]: the `Vigie-Signature` HMAC both directions share, pinned by `tests/hooks-vectors.json`.
//! - [`outbox`]: the `outbox` rows (written by the change that causes them, `vigie_store::outbox`), their listing,
//!   retry and health; [`sender`]: the task that delivers them; [`reporter`]: the scan's reporter over them.
//! - [`webhook`]: the webhook channel (at-least-once HTTP, signed); [`retry`]: its backoff; [`queues`]: the AMQP, SQS
//!   and Redis channels (fire and forget).
//! - [`events`]: what an integrator's signed events do, each applied once.

pub mod events;
pub mod outbox;
pub mod queues;
pub mod reporter;
pub mod retry;
pub mod sender;
pub mod sign;
pub mod webhook;

pub use reporter::OutboxReporter;
pub use sender::Sender;
pub use sign::{Key, Rejected, signature, verify};
pub use webhook::{Answer, Webhook};
