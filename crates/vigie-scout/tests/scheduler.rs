//! The scheduler over `schedules` (spec §1.6):
//! a slot missed by at most `MISFIRE_GRACE` fires once and an older one is skipped, a running row is not started again,
//! fire times are computed in the row's zone (`;`-separated alternatives included), a disabled row never fires, and
//! `run` fires one row now, recording what an action with no handler or a failing one did.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::Semaphore;
use vigie_channels::BoxFuture;
use vigie_core::{Error, FakeClock};
use vigie_db::{Db, testdb};
use vigie_scout::index::{ScheduleInput, add, set_enabled};
use vigie_scout::row::{ScheduleRow, get_row};
use vigie_scout::scheduler::{
    Action, ActionCtx, Actions, MISFIRE_GRACE, NO_HANDLER, RESULT_MAX, Scheduler,
};

/// 2026-11-20 12:00 in Paris, 11:00 UTC.
const T0: f64 = 1_795_172_400.0;

/// An action counting its runs (registered as `notify.sync`, a name `schedules` accepts); with a gate, each run first waits for a permit.
#[derive(Debug, Default)]
struct Count {
    runs: AtomicUsize,
    gate: Option<Arc<Semaphore>>,
    answer: Option<String>,
}

impl Action for Count {
    fn run<'a>(&'a self, _ctx: &'a ActionCtx, _row: &'a ScheduleRow) -> BoxFuture<'a, String> {
        Box::pin(async move {
            self.runs.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.acquire().await.unwrap().forget();
            }
            Ok(self.answer.clone().unwrap_or_else(|| "ran".to_owned()))
        })
    }
}

#[derive(Debug)]
struct Failing;

impl Action for Failing {
    fn run<'a>(&'a self, _ctx: &'a ActionCtx, _row: &'a ScheduleRow) -> BoxFuture<'a, String> {
        Box::pin(async { Err(Error::internal("the sync binary is gone")) })
    }
}

struct Fx {
    db: Arc<Mutex<Db>>,
    count: Arc<Count>,
}

impl Fx {
    fn new(count: Count) -> Fx {
        Fx {
            db: Arc::new(Mutex::new(testdb())),
            count: Arc::new(count),
        }
    }

    fn db(&self) -> MutexGuard<'_, Db> {
        self.db.lock().unwrap()
    }

    fn scheduler(&self) -> Scheduler {
        let count = Arc::clone(&self.count);
        let actions = Actions::default()
            .with("notify.sync", count)
            .with("vigie.backup", Arc::new(Failing));
        Scheduler::new(
            Arc::clone(&self.db),
            Arc::new(FakeClock::new(T0)),
            support::env(),
            actions,
        )
    }

    fn add(&self, name: &str, schedule: &str, action: &str) {
        add(
            &self.db(),
            &ScheduleInput {
                name,
                schedule,
                action,
                arg: (action == "scout.scan").then_some("slack"),
                tz: vigie_core::iso::TZ,
            },
            T0,
        )
        .unwrap();
    }

    fn row(&self, name: &str) -> ScheduleRow {
        get_row(&self.db(), name).unwrap()
    }

    fn set_next(&self, name: &str, next: f64) {
        self.db()
            .conn()
            .execute(
                "UPDATE schedules SET next_run=? WHERE name=?",
                rusqlite::params![next, name],
            )
            .unwrap();
    }

    fn runs(&self) -> usize {
        self.count.runs.load(Ordering::SeqCst)
    }
}

#[test]
fn fire_times_are_computed_in_the_rows_zone_and_alternatives_take_the_nearest() {
    let fx = Fx::new(Count::default());
    fx.add("daily", "0 9 * * *", "notify.sync");
    fx.add("twice", "0 9 * * *;0 18 * * *", "notify.sync");
    // 09:00 in Paris is 08:00 UTC in November: the next one is tomorrow's, 21 h after noon.
    assert_eq!(fx.row("daily").next_run, Some(T0 + 21.0 * 3600.0));
    // Of 09:00 and 18:00, after noon: 18:00 today.
    assert_eq!(fx.row("twice").next_run, Some(T0 + 6.0 * 3600.0));
    assert_eq!(fx.row("daily").tz, "Europe/Paris");
}

#[tokio::test]
async fn a_fire_missed_within_the_grace_runs_once_and_one_past_it_is_skipped_and_the_next_stored() {
    let fx = Fx::new(Count::default());
    fx.add("late", "0 9 * * *", "notify.sync");
    let scheduler = fx.scheduler();
    // An hour late: it fires, once.
    fx.set_next("late", T0 - 3600.0);
    scheduler.tick(T0).await;
    scheduler.tick(T0 + 1.0).await;
    assert_eq!(fx.runs(), 1);
    let row = fx.row("late");
    assert_eq!(row.next_run, Some(T0 + 21.0 * 3600.0));
    assert_eq!(row.last_result.as_deref(), Some("ran"));
    assert_eq!(row.last_fire_ts, Some(T0));
    // 13 h late: past the grace, so no run for the missed fire; the next occurrence is stored.
    const { assert!(13.0 * 3600.0 > MISFIRE_GRACE) };
    fx.set_next("late", T0 - 13.0 * 3600.0);
    scheduler.tick(T0).await;
    assert_eq!(fx.runs(), 1);
    assert_eq!(fx.row("late").next_run, Some(T0 + 21.0 * 3600.0));
    // Exactly at the grace still fires.
    fx.set_next("late", T0 - MISFIRE_GRACE);
    scheduler.tick(T0).await;
    assert_eq!(fx.runs(), 2);
}

#[tokio::test]
async fn a_running_row_is_not_started_again_by_a_tick_nor_by_run() {
    let gate = Arc::new(Semaphore::new(0));
    let fx = Fx::new(Count {
        gate: Some(Arc::clone(&gate)),
        ..Count::default()
    });
    fx.add("slow", "* * * * *", "notify.sync");
    let scheduler = fx.scheduler();
    fx.set_next("slow", T0 - 1.0);
    let first = {
        let scheduler = scheduler.clone();
        tokio::spawn(async move { scheduler.tick(T0).await })
    };
    while fx.runs() == 0 {
        tokio::task::yield_now().await;
    }
    assert_eq!(scheduler.running(), vec!["slow".to_owned()]);
    // Its next slot comes while it still runs: not started again.
    fx.set_next("slow", T0);
    scheduler.tick(T0 + 60.0).await;
    let refused = scheduler.run_now("slow").await.unwrap_err();
    assert!(
        refused.message().contains("is running"),
        "{}",
        refused.message()
    );
    assert_eq!(fx.runs(), 1);
    gate.add_permits(1);
    first.await.unwrap();
    assert_eq!(scheduler.running(), Vec::<String>::new());
    // Ended: the next slot starts it again.
    fx.set_next("slow", T0 + 60.0);
    gate.add_permits(1);
    scheduler.tick(T0 + 60.0).await;
    assert_eq!(fx.runs(), 2);
}

#[tokio::test]
async fn a_disabled_row_never_fires_and_run_refuses_it() {
    let fx = Fx::new(Count::default());
    fx.add("off", "* * * * *", "notify.sync");
    fx.db()
        .conn()
        .execute("UPDATE schedules SET enabled=0 WHERE name='off'", [])
        .unwrap();
    fx.set_next("off", T0 - 1.0);
    let scheduler = fx.scheduler();
    scheduler.tick(T0).await;
    assert_eq!(fx.runs(), 0);
    let refused = scheduler.run_now("off").await.unwrap_err();
    assert!(
        refused.message().contains("disabled"),
        "{}",
        refused.message()
    );
    assert_eq!(fx.row("off").last_result, None);
}

#[tokio::test]
async fn run_fires_a_row_now_and_records_what_its_action_did_an_unknown_row_is_not_found() {
    let fx = Fx::new(Count {
        answer: Some("é".repeat(RESULT_MAX + 50)),
        ..Count::default()
    });
    fx.add("count", "0 9 * * *", "notify.sync");
    fx.add("fail", "0 9 * * *", "vigie.backup");
    fx.add("orphan", "0 9 * * *", "scout.scan");
    let scheduler = fx.scheduler();
    let listed = scheduler.run_now("count").await.unwrap();
    assert_eq!(listed["name"], serde_json::json!("count"));
    assert_eq!(fx.runs(), 1);
    // The last result is cut to RESULT_MAX UTF-16 units; the fire time is untouched.
    let row = fx.row("count");
    assert_eq!(
        row.last_result.as_deref().map(|r| r.chars().count()),
        Some(RESULT_MAX)
    );
    assert_eq!(row.next_run, Some(T0 + 21.0 * 3600.0));
    scheduler.run_now("fail").await.unwrap();
    assert_eq!(
        fx.row("fail").last_result.as_deref(),
        Some("error: the sync binary is gone")
    );
    scheduler.run_now("orphan").await.unwrap();
    assert_eq!(fx.row("orphan").last_result.as_deref(), Some(NO_HANDLER));
    assert_eq!(scheduler.run_now("nope").await.unwrap_err().status(), 404);
}

#[tokio::test]
async fn a_schedule_with_no_fire_time_gets_none_and_never_fires() {
    let fx = Fx::new(Count::default());
    // February 30th never comes.
    fx.add("never", "0 0 30 2 *", "notify.sync");
    assert_eq!(fx.row("never").next_run, None);
    let scheduler = fx.scheduler();
    scheduler.tick(T0).await;
    scheduler.tick(T0 + 86_400.0).await;
    assert_eq!(fx.runs(), 0);
    assert_eq!(fx.row("never").next_run, None);
}

/// Enabling a row whose stored schedule does not parse is refused, never left enabled with no next fire.
#[test]
fn enabling_a_row_with_a_broken_schedule_is_refused() {
    let db = testdb();
    db.conn()
        .execute(
            "INSERT INTO schedules (name, action, arg, schedule, tz, enabled, next_run)
             VALUES ('broken', 'notify.sync', NULL, 'not a cron', 'Europe/Paris', 0, NULL)",
            [],
        )
        .unwrap();
    assert!(set_enabled(&db, "broken", true, 1_795_172_400.0).is_err());
    let (enabled, next): (i64, Option<f64>) = db
        .conn()
        .query_row(
            "SELECT enabled, next_run FROM schedules WHERE name='broken'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((enabled, next), (0, None));
}

#[tokio::test]
async fn the_loop_fires_the_due_rows_each_tick_on_the_clocks_time_until_stopped() {
    let fx = Fx::new(Count::default());
    fx.add("sync", "* * * * *", "notify.sync");
    fx.set_next("sync", T0 - 1.0);
    let scheduler = fx.scheduler();
    scheduler
        .run(tokio::time::sleep(std::time::Duration::from_millis(1300)))
        .await;
    scheduler.wait_idle(std::time::Duration::from_secs(5)).await;
    assert_eq!(fx.runs(), 1);
    assert_eq!(fx.row("sync").last_result.as_deref(), Some("ran"));
    assert_eq!(scheduler.running(), Vec::<String>::new());
}

#[tokio::test]
async fn the_loop_stops_at_once_when_asked_before_its_first_tick() {
    let fx = Fx::new(Count::default());
    fx.add("sync", "* * * * *", "notify.sync");
    fx.set_next("sync", T0 - 1.0);
    let scheduler = fx.scheduler();
    scheduler.run(std::future::ready(())).await;
    assert_eq!(fx.runs(), 0);
}

#[tokio::test]
async fn wait_idle_gives_up_at_the_grace_while_an_action_still_runs() {
    let gate = Arc::new(Semaphore::new(0));
    let fx = Fx::new(Count {
        gate: Some(Arc::clone(&gate)),
        ..Count::default()
    });
    fx.add("slow", "* * * * *", "notify.sync");
    fx.set_next("slow", T0 - 1.0);
    let scheduler = fx.scheduler();
    let ticking = {
        let scheduler = scheduler.clone();
        tokio::spawn(async move { scheduler.tick(T0).await })
    };
    while fx.runs() == 0 {
        tokio::task::yield_now().await;
    }
    scheduler
        .wait_idle(std::time::Duration::from_millis(120))
        .await;
    assert_eq!(scheduler.running(), vec!["slow".to_owned()]);
    gate.add_permits(1);
    ticking.await.unwrap();
    scheduler.wait_idle(std::time::Duration::from_secs(5)).await;
    assert_eq!(scheduler.running(), Vec::<String>::new());
}
