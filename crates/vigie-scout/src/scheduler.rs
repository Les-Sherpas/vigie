//! The scheduler (spec §1.6) over the `schedules` table: a 1 s tick reads
//! the enabled rows, fires the ones whose `next_run` has come and moves each on. A slot late by at most
//! [`MISFIRE_GRACE`] fires once; an older one is skipped and the next computed. A running job is not started again.
//! What a firing does is its action's: the scheduler dispatches by the row's `action` through a registry, and a row
//! whose action has no handler records `no handler` as its last result without failing.
//!
//! Locks: the db guard is taken before the state's, never the reverse. No guard is held across an await.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::future::join_all;
use serde_json::{Map, Value};
use vigie_channels::BoxFuture;
use vigie_core::json::{repr, slice_utf16};
use vigie_core::{Clock, Env, Error};
use vigie_db::Db;

use super::row::{ScheduleRow, all_rows, format_row, get_row};
use super::trigger::trigger_in;

/// How far behind its fire time a slot may be and still fire (TS `MISFIRE_GRACE`, 12 h).
pub const MISFIRE_GRACE: f64 = 43_200.0;
/// The scheduler's tick.
pub const TICK: Duration = Duration::from_secs(1);
/// The last result a firing writes is cut to this many UTF-16 units.
pub const RESULT_MAX: usize = 300;
/// What a firing of an action nobody registered records.
pub const NO_HANDLER: &str = "no handler";

/// What a firing's action reaches: the db, the clock and the environment.
#[derive(Clone, Debug)]
pub struct ActionCtx {
    pub db: Arc<Mutex<Db>>,
    pub clock: Arc<dyn Clock>,
    pub env: Env,
}

/// What a schedule's action does: the one line a firing records as its row's `last_result` (`skipped: …`, `woke: …`),
/// or the error it failed with (recorded as `error: …`).
pub trait Action: Send + Sync + std::fmt::Debug {
    fn run<'a>(&'a self, ctx: &'a ActionCtx, row: &'a ScheduleRow) -> BoxFuture<'a, String>;
}

/// The registry: an action's name (`scout.scan`, `notify.sync`, `vigie.backup`) and what runs for it.
#[derive(Clone, Debug, Default)]
pub struct Actions(BTreeMap<&'static str, Arc<dyn Action>>);

impl Actions {
    /// These and the ones before them; a name registered again replaces its handler.
    #[must_use]
    pub fn with(mut self, name: &'static str, action: Arc<dyn Action>) -> Actions {
        self.0.insert(name, action);
        self
    }

    fn get(&self, name: &str) -> Option<&Arc<dyn Action>> {
        self.0.get(name)
    }
}

#[derive(Debug, Default)]
struct State {
    /// The rows whose action runs now.
    running: BTreeSet<String>,
    /// `name|schedule|tz` of rows known to have no fire time, so a tick does not search for one every second.
    no_fire: BTreeSet<String>,
}

fn lock_state(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lock(db: &Mutex<Db>) -> MutexGuard<'_, Db> {
    db.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A row's place in the running set, given back when its firing ends, however it ends.
struct Running {
    state: Arc<Mutex<State>>,
    name: String,
}

impl Drop for Running {
    fn drop(&mut self) {
        lock_state(&self.state).running.remove(&self.name);
    }
}

/// The scheduler: the rows are the table's, the registry and the running set are in memory. Clones share both.
#[derive(Clone, Debug)]
pub struct Scheduler {
    ctx: ActionCtx,
    actions: Actions,
    state: Arc<Mutex<State>>,
}

fn store_next(db: &Db, name: &str, next: Option<f64>) -> Result<(), Error> {
    db.conn().execute(
        "UPDATE schedules SET next_run=? WHERE name=?",
        rusqlite::params![next, name],
    )?;
    Ok(())
}

impl Scheduler {
    pub fn new(db: Arc<Mutex<Db>>, clock: Arc<dyn Clock>, env: Env, actions: Actions) -> Scheduler {
        Scheduler {
            ctx: ActionCtx { db, clock, env },
            actions,
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    /// The rows whose action is running now, sorted.
    pub fn running(&self) -> Vec<String> {
        lock_state(&self.state).running.iter().cloned().collect()
    }

    /// One pass over the rows (TS `tick`): the due ones advance their fire time, then fire together, each marked
    /// running until its action returns. A slot past [`MISFIRE_GRACE`] advances without firing.
    pub async fn tick(&self, now: f64) {
        let due = match self.take_due(now) {
            Ok(due) => due,
            Err(e) => {
                tracing::warn!("scheduler: tick failed: {}", e.message());
                return;
            }
        };
        join_all(due.into_iter().map(|(row, held)| async move {
            let _held = held;
            if let Err(e) = self.execute(&row).await {
                tracing::warn!("scheduler: {} firing failed: {}", row.name, e.message());
            }
        }))
        .await;
    }

    /// The rows due at `now`, each advanced and marked running; the mark lasts as long as the guard.
    fn take_due(&self, now: f64) -> Result<Vec<(ScheduleRow, Running)>, Error> {
        let db = lock(&self.ctx.db);
        let mut state = lock_state(&self.state);
        let mut due = Vec::new();
        for row in all_rows(&db)?.into_iter().filter(|r| r.enabled) {
            if state.running.contains(&row.name) {
                continue;
            }
            let trigger = match trigger_in(&row.schedule, &row.tz) {
                Ok(trigger) => trigger,
                Err(e) => {
                    tracing::info!("scheduler: {} is not scheduled: {}", row.name, e.message());
                    continue;
                }
            };
            let Some(next) = row.next_run else {
                let known = format!("{}|{}|{}", row.name, row.schedule, row.tz);
                if state.no_fire.contains(&known) {
                    continue;
                }
                // A schedule with no fire inside the matcher's window gets no fire time at all.
                match trigger.next_epoch(now, None) {
                    Some(first) => store_next(&db, &row.name, Some(first))?,
                    None => {
                        state.no_fire.insert(known);
                    }
                }
                continue;
            };
            if now < next {
                continue;
            }
            let lateness = now - next;
            if let Err(e) = store_next(&db, &row.name, trigger.next_epoch(now, Some(next))) {
                // The slot fires all the same: the next tick stores the one after it.
                tracing::info!(
                    "scheduler: {} fire time not stored: {}",
                    row.name,
                    e.message()
                );
            }
            if lateness <= MISFIRE_GRACE {
                state.running.insert(row.name.clone());
                let held = Running {
                    state: Arc::clone(&self.state),
                    name: row.name.clone(),
                };
                due.push((row, held));
            }
        }
        Ok(due)
    }

    /// Run `row`'s action and record what it did: its `last_fire_ts` (when it started) and `last_result`.
    async fn execute(&self, row: &ScheduleRow) -> Result<String, Error> {
        let fired = self.ctx.clock.now();
        let result = match self.actions.get(&row.action) {
            None => NO_HANDLER.to_owned(),
            Some(action) => match action.run(&self.ctx, row).await {
                Ok(text) => text,
                Err(e) => format!("error: {}", e.message()),
            },
        };
        let result = slice_utf16(&result, RESULT_MAX).to_owned();
        lock(&self.ctx.db).tx(|conn| {
            conn.execute(
                "UPDATE schedules SET last_fire_ts=?, last_result=? WHERE name=?",
                rusqlite::params![fired, result, row.name],
            )
            .map(|_| ())
        })?;
        tracing::info!(at = fired, "scheduler: {} {result}", row.name);
        Ok(result)
    }

    /// `POST /v1/schedules/{name}/run`: fire one row now through its action, as `vigie cron run --name` fires a
    /// row. Refused: a row that does not exist (404), a disabled one, one whose action is running. A row whose action
    /// has no handler records [`NO_HANDLER`]. Answers the row as the listing prints it.
    pub async fn run_now(&self, name: &str) -> Result<Map<String, Value>, Error> {
        let row = get_row(&lock(&self.ctx.db), name)?;
        if !row.enabled {
            return Err(Error::refused(format!(
                "schedule {} is disabled: enable it first",
                repr(name)
            )));
        }
        let _held = {
            let mut state = lock_state(&self.state);
            if !state.running.insert(row.name.clone()) {
                return Err(Error::refused(format!(
                    "schedule {} is running: it is not started again",
                    repr(name)
                )));
            }
            Running {
                state: Arc::clone(&self.state),
                name: row.name.clone(),
            }
        };
        self.execute(&row).await?;
        Ok(format_row(&get_row(&lock(&self.ctx.db), name)?))
    }

    /// The tick loop, until `stop` resolves: each second the due rows fire, on a task of their own, so a long action
    /// never holds the next tick.
    pub async fn run<S: Future<Output = ()>>(&self, stop: S) {
        tokio::pin!(stop);
        loop {
            tokio::select! {
                () = &mut stop => return,
                () = tokio::time::sleep(TICK) => {
                    let scheduler = self.clone();
                    let now = self.ctx.clock.now();
                    tokio::spawn(async move { scheduler.tick(now).await });
                }
            }
        }
    }

    /// Wait until no action runs, or `grace` has passed: what shutdown does before it exits.
    pub async fn wait_idle(&self, grace: Duration) {
        let deadline = tokio::time::Instant::now() + grace;
        while !self.running().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
