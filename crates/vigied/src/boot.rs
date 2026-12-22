//! `vigied`'s start (spec §1.2): the settings, the state dir, the logs, then the boot steps in their order, one line
//! each, then serve until SIGTERM. A later step appends its line where the spec's order puts it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tracing::{info, warn};
use vigie_actions::followup_order::OrderTasks;
use vigie_actions::live::ActionDeps;
use vigie_api::settings::Providers;
use vigie_api::settings::scout::ScoutSettings;
use vigie_api::{ApiDeps, Tokens, app_with_actions};
use vigie_channels::exec::{Exec, RealExec};
use vigie_core::state::private_dir;
use vigie_core::{Env, Error, clock_from_env};
use vigie_db::Db;
use vigie_hooks::{OutboxReporter, Sender};
use vigie_model::ModelClient;
use vigie_notify::backup::VigieBackup;
use vigie_notify::ntfy::scan_push;
use vigie_notify::sync::NotifySync;
use vigie_scout::handlers::{ScanTasks, ScoutScan};
use vigie_scout::scan::LiveScan;
use vigie_scout::schedule::ensure_schedules;
use vigie_scout::scheduler::{Actions, Scheduler};
use vigie_scout::tracker::close_open_scans;

use crate::{config, logs};

/// How long a running scan or firing is given to end once SIGTERM came.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(30);

/// Run `vigied` until SIGTERM (or SIGINT): every boot step in order, then serve HTTP.
pub async fn run(env: Env) -> Result<(), Error> {
    let settings = config::load(&env)?;
    let clock = clock_from_env(&env)?;
    private_dir(settings.state.path())?;
    logs::init(&settings.state.logs_dir(), Arc::clone(&clock))?;
    info!(
        "vigied {} starting: state {}, config {}, webhook {}, Mimic {}",
        env!("CARGO_PKG_VERSION"),
        settings.state.path().display(),
        settings.config_dir.path().display(),
        settings
            .config
            .delivery
            .webhook
            .url
            .as_deref()
            .map_or_else(|| "off".to_owned(), vigie_hooks::webhook::redacted),
        settings.config.mimic.url,
    );
    if let Some(note) = &settings.legacy_note {
        warn!("{}", note.0);
    }
    let tokens = Arc::new(Tokens::from_state(&settings.state)?);

    let db = Db::open(&settings.state.db_file(), &env)?;
    info!(
        "1. opened and migrated {} (schema {})",
        db.path().display(),
        db.user_version()?
    );
    let closed = close_open_scans(&db, clock.now())?;
    info!("2. closed {} scan(s) left open: {closed:?}", closed.len());
    let ensured = ensure_schedules(&db, clock.now())?;
    info!(
        "3. ensured the schedule rows: {}",
        vigie_core::json::stringify(&serde_json::Value::Object(ensured))
    );
    let db = Arc::new(Mutex::new(db));
    let tasks = ScanTasks::default();
    let model_client = ModelClient::from_env(&env, Arc::clone(&clock))?;
    let exec: Arc<dyn Exec> = Arc::new(RealExec::new(env.clone()));
    let scout_scan = ScoutScan {
        live: Some(LiveScan {
            model: model_client.clone(),
            reporter: Arc::new(OutboxReporter::new(Arc::clone(&clock))),
            push: scan_push(env.clone(), Arc::clone(&clock)),
            exec: Arc::clone(&exec),
        }),
        tasks: tasks.clone(),
        ..ScoutScan::default()
    };
    let scheduler = Scheduler::new(
        Arc::clone(&db),
        Arc::clone(&clock),
        env.clone(),
        Actions::default()
            .with("scout.scan", Arc::new(scout_scan))
            .with("notify.sync", Arc::new(NotifySync::live(&env)))
            .with("vigie.backup", Arc::new(VigieBackup)),
    );
    let (stop_scheduler, scheduler_stopped) = tokio::sync::oneshot::channel::<()>();
    let ticking = {
        let scheduler = scheduler.clone();
        tokio::spawn(async move {
            scheduler
                .run(async {
                    let _ = scheduler_stopped.await;
                })
                .await;
        })
    };
    info!("4. started the scheduler");

    let sender = Sender::new(Arc::clone(&db), Arc::clone(&clock), env.clone());
    let (stop_sender, sender_stopped) = tokio::sync::oneshot::channel::<()>();
    let sending = tokio::spawn(async move {
        sender
            .run(async {
                let _ = sender_stopped.await;
            })
            .await;
    });
    info!("5. started the outbox sender");

    let orders = OrderTasks::default();
    let actions = ActionDeps::live(
        Arc::clone(&db),
        &env,
        Arc::clone(&clock),
        model_client,
        exec,
        orders.clone(),
    );
    info!("started the follow-up actions: calendar orders run as tasks");

    tokio::spawn(vigie_channels::mcp_auth::refresher::run(
        env.clone(),
        Arc::clone(&clock),
    ));
    info!("started the MCP token refresher");

    let listener = TcpListener::bind(settings.listen)
        .await
        .map_err(|e| Error::internal(format!("cannot listen on {}: {e}", settings.listen)))?;
    let local = listener.local_addr()?;
    info!("6. serving HTTP on {local}");
    let deps = Arc::new(ApiDeps {
        db,
        clock,
        env,
        tokens,
    });
    let providers = Providers::default().with(Arc::new(ScoutSettings));
    let served = axum::serve(
        listener,
        app_with_actions(deps, providers, scheduler.clone(), Some(actions)),
    )
    .with_graceful_shutdown(stop_signal())
    .await;
    // Stopped or failed, the scheduler stops; running firings, scans and calendar orders get 30 s to reach their
    // next ack point (spec §1.2). The sender finishes the attempt under way, then stops (spec §1.2).
    let _ = stop_sender.send(());
    let _ = stop_scheduler.send(());
    let _ = ticking.await;
    scheduler.wait_idle(SHUTDOWN_GRACE).await;
    tasks.wait(SHUTDOWN_GRACE).await;
    orders.wait(SHUTDOWN_GRACE).await;
    let _ = sending.await;
    info!("stopped");
    served?;
    Ok(())
}

/// Resolves on SIGTERM (launchd's and systemd's stop) or SIGINT.
async fn stop_signal() {
    let term = async {
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                term.recv().await;
            }
            Err(e) => {
                tracing::error!("no SIGTERM handler: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        () = term => info!("SIGTERM: stopping"),
        _ = tokio::signal::ctrl_c() => info!("SIGINT: stopping"),
    }
}
