//! The outbox sender (spec §3.3, `vigied` boot step 5): one task delivering the oldest due row first through the
//! webhook channel `vigie.json` configures.
//!
//! - A 2xx marks the row delivered.
//! - A 4xx other than 401/408/429 is a permanent rejection: the row is marked failed at once.
//! - Anything else (no answer, 5xx, 401, 408, 429) is tried again after the configured backoff, `delivery.webhook.retries`
//!   times; the attempt after the last retry marks the row failed.
//! - A failed row is kept undelivered with its `last_error`, counted by `GET /v1/health`, and put back in line by
//!   `vigie outbox retry <id>`; it is never dropped.
//! - The queue channels (AMQP, SQS, Redis) are given each row once, before its first webhook attempt; with no webhook,
//!   that is its delivery.
//! - With no channel configured nothing is delivered and nothing waits: the undelivered rows are deleted.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use vigie_core::config::{Backoff, Config, Delivery};
use vigie_core::digest::random_bytes;
use vigie_core::{Clock, ConfigDir, Env, Error};
use vigie_db::Db;

use crate::outbox::{self, Row, permanent};
use crate::queues;
use crate::retry::delay_seconds;
use crate::webhook::{Webhook, envelope};

/// How often an idle sender looks for a due row.
pub const POLL: Duration = Duration::from_millis(500);
/// How long a delivered row is kept, in seconds.
pub const KEEP_DELIVERED: f64 = 30.0 * 86_400.0;

/// What one attempt did.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The receiver took it.
    Delivered { status: u16 },
    /// Tried again at `next_ts`.
    Retry {
        status: Option<u16>,
        why: String,
        next_ts: f64,
    },
    /// Marked failed, kept undelivered: rejected for good, or out of retries.
    Failed { status: Option<u16>, why: String },
    /// No webhook: handed to the queue channels, which is all there is to do.
    Published,
}

/// One attempt at one row.
#[derive(Debug, Clone, PartialEq)]
pub struct Attempt {
    pub id: String,
    pub kind: String,
    pub outcome: Outcome,
}

/// The sender over the daemon's db. The channel (url, key, retries, backoff) is read at each attempt.
#[derive(Debug, Clone)]
pub struct Sender {
    db: Arc<Mutex<Db>>,
    clock: Arc<dyn Clock>,
    env: Env,
}

/// A draw in `[0, 1)` for the jittered backoff.
fn unit() -> f64 {
    let bytes = random_bytes(8).unwrap_or_default();
    let n = bytes
        .iter()
        .fold(0_u64, |acc, b| (acc << 8) | u64::from(*b))
        >> 11;
    // 53 random bits over 2^53: exact in f64, so the cast loses nothing.
    #[allow(clippy::as_conversions, clippy::cast_precision_loss)]
    let unit = n as f64 / 9_007_199_254_740_992.0;
    unit
}

/// What follows a failed attempt number `attempts` (counting it): another try after the backoff, or failure once
/// `retries` retries were spent.
fn after_failure(
    attempts: i64,
    retries: u32,
    backoff: &Backoff,
    now: f64,
    status: Option<u16>,
    why: String,
) -> Outcome {
    if attempts > i64::from(retries) {
        return Outcome::Failed {
            status,
            why: format!("{why} (gave up after {attempts} attempts)"),
        };
    }
    Outcome::Retry {
        status,
        why,
        next_ts: now + delay_seconds(backoff, attempts, unit()),
    }
}

impl Sender {
    pub fn new(db: Arc<Mutex<Db>>, clock: Arc<dyn Clock>, env: Env) -> Sender {
        Sender { db, clock, env }
    }

    fn db(&self) -> MutexGuard<'_, Db> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Deliver the oldest due row once; none when nothing is due, or when no channel is configured (the undelivered
    /// rows are deleted then). A row the queue channels were not given yet is published to them first, once.
    pub async fn step(&self) -> Result<Option<Attempt>, Error> {
        let delivery = ConfigDir::resolve(&self.env)
            .and_then(|dir| Config::load(&dir, &self.env))
            .map(|config| config.delivery);
        let (webhook, misconfigured) = match &delivery {
            Ok(delivery) => match Webhook::from_config(&self.env, &delivery.webhook) {
                Ok(webhook) => (webhook, None),
                Err(e) => (None, Some(e.message().to_owned())),
            },
            Err(e) => (None, Some(e.message().to_owned())),
        };
        let queued = delivery.as_ref().is_ok_and(queues::any);
        if webhook.is_none() && misconfigured.is_none() && !queued {
            outbox::discard_undelivered(&self.db())?;
            return Ok(None);
        }
        let Some(row) = outbox::next_due(&self.db(), self.clock.now())? else {
            return Ok(None);
        };
        if let (Ok(delivery), None) = (&delivery, row.published_ts)
            && queued
        {
            self.publish(delivery, &row).await?;
        }
        if webhook.is_none() && misconfigured.is_none() {
            let now = self.clock.now();
            record(&self.db(), &row, row.attempts, &Outcome::Published, now)?;
            return Ok(Some(Attempt {
                id: row.id,
                kind: row.kind,
                outcome: Outcome::Published,
            }));
        }
        let attempts = row.attempts.saturating_add(1);
        let (answer, retries, backoff) = match &webhook {
            Some(webhook) => (
                webhook
                    .post(
                        &row.id,
                        &row.kind,
                        row.created_ts,
                        &row.data,
                        attempts,
                        self.clock.now(),
                    )
                    .await,
                webhook.retries,
                webhook.backoff.clone(),
            ),
            None => (
                Err(misconfigured.unwrap_or_default()),
                u32::MAX,
                Backoff::default(),
            ),
        };
        let now = self.clock.now();
        let outcome = match answer {
            Ok(answer) if answer.taken() => Outcome::Delivered {
                status: answer.status,
            },
            Ok(answer) if permanent(i64::from(answer.status)) => Outcome::Failed {
                status: Some(answer.status),
                why: answer.why(),
            },
            Ok(answer) => after_failure(
                attempts,
                retries,
                &backoff,
                now,
                Some(answer.status),
                answer.why(),
            ),
            Err(why) => after_failure(attempts, retries, &backoff, now, None, why),
        };
        record(&self.db(), &row, attempts, &outcome, now)?;
        match &outcome {
            Outcome::Delivered { .. } | Outcome::Published => {}
            Outcome::Retry { why, .. } => {
                tracing::warn!("webhook {} {}: {why}; tried again", row.kind, row.id);
            }
            Outcome::Failed { why, .. } => {
                tracing::error!("webhook {} {}: failed for good: {why}", row.kind, row.id);
            }
        }
        Ok(Some(Attempt {
            id: row.id,
            kind: row.kind,
            outcome,
        }))
    }

    /// Hand `row` to every queue channel once (fire and forget: a failure is logged), then mark it published.
    async fn publish(&self, delivery: &Delivery, row: &Row) -> Result<(), Error> {
        let message = queues::Message {
            id: row.id.clone(),
            kind: row.kind.clone(),
            body: envelope(&row.id, &row.kind, row.created_ts, &row.data),
        };
        for (channel, done) in queues::publish_all(&self.env, delivery, &message).await {
            if let Err(why) = done {
                tracing::error!("{channel} {} {}: not published: {why}", row.kind, row.id);
            }
        }
        self.db().conn().execute(
            "UPDATE outbox SET published_ts=? WHERE id=?",
            rusqlite::params![self.clock.now(), row.id],
        )?;
        Ok(())
    }

    /// Deliver every row due now, oldest first, each once: a failed row waits its backoff out.
    pub async fn tick(&self) -> Result<Vec<Attempt>, Error> {
        let mut attempts = Vec::new();
        while let Some(attempt) = self.step().await? {
            attempts.push(attempt);
        }
        Ok(attempts)
    }

    /// The sender's loop until `stop` resolves. An attempt under way when it resolves finishes first.
    pub async fn run<S: Future<Output = ()>>(&self, stop: S) {
        tokio::pin!(stop);
        loop {
            let attempted = match self.step().await {
                Ok(attempt) => attempt.is_some(),
                Err(e) => {
                    tracing::error!("outbox sender: {}", e.message());
                    false
                }
            };
            if attempted {
                tokio::select! {
                    biased;
                    () = &mut stop => return,
                    () = std::future::ready(()) => continue,
                }
            }
            if let Err(e) = prune(&self.db(), self.clock.now()) {
                tracing::error!("outbox sender: {}", e.message());
            }
            tokio::select! {
                () = &mut stop => return,
                () = tokio::time::sleep(POLL) => {}
            }
        }
    }
}

/// What one attempt leaves in its row. A row a newer `todos.changed` replaced meanwhile is gone: nothing to write.
fn record(db: &Db, row: &Row, attempts: i64, outcome: &Outcome, now: f64) -> Result<(), Error> {
    match outcome {
        Outcome::Published => db.conn().execute(
            "UPDATE outbox SET delivered_ts=?, last_error=NULL WHERE id=?",
            rusqlite::params![now, row.id],
        )?,
        Outcome::Delivered { status } => db.conn().execute(
            "UPDATE outbox SET attempts=?, delivered_ts=?, last_status=?, last_error=NULL, failed_ts=NULL WHERE id=?",
            rusqlite::params![attempts, now, status, row.id],
        )?,
        Outcome::Failed { status, why } => db.conn().execute(
            "UPDATE outbox SET attempts=?, last_status=?, last_error=?, failed_ts=? WHERE id=?",
            rusqlite::params![attempts, status, why, now, row.id],
        )?,
        Outcome::Retry {
            status,
            why,
            next_ts,
        } => db.conn().execute(
            "UPDATE outbox SET attempts=?, next_ts=?, last_status=?, last_error=? WHERE id=?",
            rusqlite::params![attempts, next_ts, status, why, row.id],
        )?,
    };
    Ok(())
}

/// Delete the rows delivered more than [`KEEP_DELIVERED`] ago. Answers how many went.
pub fn prune(db: &Db, now: f64) -> Result<usize, Error> {
    Ok(db.conn().execute(
        "DELETE FROM outbox WHERE delivered_ts IS NOT NULL AND delivered_ts < ?",
        [now - KEEP_DELIVERED],
    )?)
}
