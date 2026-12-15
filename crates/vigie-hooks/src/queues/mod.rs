//! The queue channels (spec §3.3): AMQP, SQS-compatible and Redis. Each is fire and forget: an event is handed to every
//! configured queue once, a failure is logged and never retried, and subscribers own their queues. Every channel
//! carries the same message as the webhook's body ([`crate::webhook::envelope`]).

pub mod amqp;
pub mod redis;
pub mod sqs;

use vigie_core::Env;
use vigie_core::config::Delivery;

/// One event as the queues publish it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// The event's id (a ULID): the message id on every channel.
    pub id: String,
    /// The event's type, e.g. `todo.closed`.
    pub kind: String,
    /// The JSON envelope, the bytes every channel carries.
    pub body: String,
}

/// Whether any queue channel is configured.
pub fn any(delivery: &Delivery) -> bool {
    delivery.amqp.is_some() || delivery.sqs.is_some() || delivery.redis.is_some()
}

/// Hand `message` to every configured queue channel, each once. Answers each channel's name with what it did.
pub async fn publish_all(
    env: &Env,
    delivery: &Delivery,
    message: &Message,
) -> Vec<(&'static str, Result<(), String>)> {
    let mut done = Vec::new();
    if let Some(cfg) = &delivery.amqp {
        done.push(("amqp", amqp::publish(cfg, message).await));
    }
    if let Some(cfg) = &delivery.sqs {
        done.push(("sqs", sqs::publish(env, cfg, message).await));
    }
    if let Some(cfg) = &delivery.redis {
        done.push(("redis", redis::publish(cfg, message).await));
    }
    done
}
