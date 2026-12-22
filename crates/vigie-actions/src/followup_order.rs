//! The calendar order's task (spec §1.8): what the user's confirmation of a calendar change spawns once the order is
//! recorded on the follow-up (`followup_run::{look_up, apply}`). The task runs the order and records its report
//! (`followup_run::run_order`) on its own, so the request that confirmed it returns at once. A `vigied` restart drops a
//! running order: the follow-up stays `looking` or `sending` and shows stalled after `STALL_SECONDS`.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::task::JoinSet;
use vigie_channels::mcp::McpOpener;
use vigie_core::Clock;
use vigie_db::Db;
use vigie_model::{ModelClient, Report};

use super::followup_run::{Order, record_result, run_order};

/// One recorded order: the follow-up, the token only its run may report with, and what it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderRun {
    pub id: i64,
    pub token: String,
    pub order: Order,
}

/// What starts an order's run; the task of [`OrderDeps::tasks`] when none is given.
pub type Launcher = Arc<dyn Fn(&OrderDeps, OrderRun) + Send + Sync>;

/// The orders running as tasks of this process, so a test (or shutdown) can let them end.
#[derive(Clone, Debug, Default)]
pub struct OrderTasks(Arc<Mutex<JoinSet<()>>>);

impl OrderTasks {
    fn held(&self) -> MutexGuard<'_, JoinSet<()>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn spawn<F: Future<Output = ()> + Send + 'static>(&self, run: F) {
        let mut tasks = self.held();
        while tasks.try_join_next().is_some() {}
        tasks.spawn(run);
    }

    /// How many orders run now.
    pub fn running(&self) -> usize {
        let mut tasks = self.held();
        while tasks.try_join_next().is_some() {}
        tasks.len()
    }

    /// Let the running orders end, up to `grace`; the ones still running then are left to the process's exit.
    pub async fn wait(&self, grace: Duration) {
        let deadline = tokio::time::Instant::now() + grace;
        while self.running() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// What an order reaches: the db, the model client, the calendar's MCP server, the clock, and its tasks.
#[derive(Clone)]
pub struct OrderDeps {
    pub db: Arc<Mutex<Db>>,
    pub model_client: ModelClient,
    pub mcp: Arc<dyn McpOpener>,
    pub clock: Arc<dyn Clock>,
    pub tasks: OrderTasks,
    /// Starts an order's run instead of a task (tests that run the order by hand).
    pub launcher: Option<Launcher>,
}

impl std::fmt::Debug for OrderDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrderDeps")
            .field("tasks", &self.tasks)
            .finish_non_exhaustive()
    }
}

impl OrderDeps {
    /// Orders run as tasks.
    pub fn new(
        db: Arc<Mutex<Db>>,
        model_client: ModelClient,
        mcp: Arc<dyn McpOpener>,
        clock: Arc<dyn Clock>,
        tasks: OrderTasks,
    ) -> OrderDeps {
        OrderDeps {
            db,
            model_client,
            mcp,
            clock,
            tasks,
            launcher: None,
        }
    }
}

/// One order's run; what escapes it (no model, no db) fails the follow-up with that text, and is logged.
async fn carry_out(deps: OrderDeps, run: OrderRun) {
    let ran = run_order(&deps, run.id, &run.token, run.order).await;
    if let Err(e) = ran {
        tracing::info!("followup order {}: {}", run.id, e.message());
        if !e.message().contains("no open order with that token") {
            let db = deps.db.lock().unwrap_or_else(PoisonError::into_inner);
            if let Err(err) = record_result(
                &db,
                run.id,
                &run.token,
                &Report::Failed(e.message().to_owned()),
                deps.clock.now(),
            ) {
                tracing::warn!(
                    "followup order {}: failure not recorded: {}",
                    run.id,
                    err.message()
                );
            }
        }
    }
}

/// Start the run of the order just recorded on follow-up `id` under `token`.
pub fn start(deps: &OrderDeps, id: i64, token: String, order: Order) {
    let run = OrderRun { id, token, order };
    match &deps.launcher {
        Some(launch) => launch(deps, run),
        None => deps.tasks.spawn(carry_out(deps.clone(), run)),
    }
}
