//! The scout domain's schedule action: one source's stateless scan, fired by its `scout-scan:<source>` row (or by
//! `POST /v1/schedules/{name}/run`).
//!
//! The checks, in order (spec §1.6): the source is on, no pause is held, no scan started less than three
//! hours ago and unended, the probe finds news, the atomic `claim_scan`; then the scan task. The firing returns once
//! the scan is started and records what it did as the row's `last_result`.

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::task::JoinSet;
use vigie_channels::BoxFuture;
use vigie_core::Error;
use vigie_core::iso::iso;
use vigie_db::Db;
use vigie_store::stored::stored_text;

use super::fetch::FetchDeps;
use super::lock;
use super::pauses::paused;
use super::probe::{LiveProbe, ScanProbe};
use super::row::ScheduleRow;
use super::scan::{LiveScan, own_db, start_scan};
use super::scheduler::{Action, ActionCtx};
use super::tracker::{Source, check_source, claim_scan, find_scout};

/// A scan whose start is older than this is treated as stuck, not in progress: the `scout-scan` guard.
pub const SCAN_STUCK_SECONDS: f64 = 3.0 * 3600.0;

/// Starts the scan itself, left running: the source; tests replace it.
pub type StartScan = Arc<dyn Fn(Source, &ActionCtx) + Send + Sync>;

/// What `scout.scan` reaches outside the row's own context; tests replace them, production takes the live ones.
#[derive(Clone, Default)]
pub struct ScoutScanSeams {
    /// The check for news before a scan starts; the live fetch when none.
    pub probe: Option<Arc<dyn ScanProbe>>,
    /// The start of the scan itself; the live, stateless one, spawned, when none.
    pub scan: Option<StartScan>,
}

impl std::fmt::Debug for ScoutScanSeams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScoutScanSeams")
            .field("probe", &self.probe)
            .finish_non_exhaustive()
    }
}

/// The scans running as tasks of this process, so that shutdown can give them a moment (spec §1.2).
#[derive(Clone, Debug, Default)]
pub struct ScanTasks(Arc<Mutex<JoinSet<()>>>);

impl ScanTasks {
    fn held(&self) -> MutexGuard<'_, JoinSet<()>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `scan` as a task of its own, kept until it ends.
    pub fn spawn<F: Future<Output = ()> + Send + 'static>(&self, scan: F) {
        let mut tasks = self.held();
        // Finished scans are let go as new ones come.
        while tasks.try_join_next().is_some() {}
        tasks.spawn(scan);
    }

    /// How many scans run now.
    pub fn running(&self) -> usize {
        let mut tasks = self.held();
        while tasks.try_join_next().is_some() {}
        tasks.len()
    }

    /// Let the running scans end, up to `grace`; the ones still running then are left to the process's exit. A scan
    /// never loses a batch it did not ack: the next scan reads it again.
    pub async fn wait(&self, grace: Duration) {
        let deadline = tokio::time::Instant::now() + grace;
        while self.running() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// What the claim decided before anything starts: skip (why), or go (what the probe found).
enum Early {
    Skip(String),
    Go(String),
}

/// The checks before a scan: the source is on, the scouts run, no scan in progress, news.
async fn early(
    seams: &ScoutScanSeams,
    live: Option<&LiveScan>,
    source: &str,
    ctx: &ActionCtx,
) -> Result<Early, Error> {
    let db = &ctx.db;
    let now = ctx.clock.now();
    let Some(scout) = find_scout(&lock(db), source)? else {
        return Ok(Early::Skip(format!("source {source} is off")));
    };
    let (start, end) = (scout.scan_start_ts, scout.scan_end_ts);
    // A firing queued before the scouts were paused starts nothing either.
    if let Some(held) = paused(&lock(db))? {
        return Ok(Early::Skip(held));
    }
    if let Some(start) = start
        && start > end.unwrap_or(0.0)
        && now - start < SCAN_STUCK_SECONDS
    {
        return Ok(Early::Skip(format!(
            "scan in progress since {}",
            iso(Some(start)).unwrap_or_else(|| "null".to_owned())
        )));
    }
    let probed = if let Some(probe) = &seams.probe {
        probe.probe(db, source, now).await
    } else {
        let live = live.ok_or_else(|| Error::internal("scout.scan has no scan to start"))?;
        let probe = LiveProbe(FetchDeps::live(
            &ctx.env,
            Arc::clone(&live.exec),
            Arc::clone(&ctx.clock),
        ));
        probe.probe(db, source, now).await
    };
    let found = match probed {
        Ok(seen) if !seen.news => return Ok(Early::Skip(seen.why)),
        Ok(seen) => seen.why,
        Err(e) => format!("probe failed: {}", e.message()),
    };
    // The claim, not the read above, is what keeps two firings from scanning at once: it is one statement.
    if claim_scan(&lock(db), source, now, now - SCAN_STUCK_SECONDS)? {
        Ok(Early::Go(found))
    } else {
        Ok(Early::Skip("scan in progress".to_owned()))
    }
}

/// The word a scan goes by in what a firing records (`vocab.scan`, `scan` by default).
fn scan_word(db: &Db) -> Result<String, Error> {
    let stored = stored_text(db, "vocab.scan", "scan")?;
    Ok(stored
        .split('|')
        .next()
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .unwrap_or("scan")
        .to_owned())
}

/// Start one source's stateless scan (`scan`); its `scout-scan:<source>` row fires it. Nothing starts when the source
/// is off, while a pause is held, when its last scan started less than `SCAN_STUCK_SECONDS` ago and never ended, or
/// when the probe finds nothing unjudged: a judgement costs a model run, so it runs only with news. A probe that fails
/// outright still starts the scan, whose own fetch then fails and reports. The firing returns once the scan is
/// started; the scan reports, through its [`ScanReporter`](crate::ScanReporter), its urgent findings.
pub async fn scout_scan(
    seams: &ScoutScanSeams,
    live: Option<&LiveScan>,
    tasks: &ScanTasks,
    source: &str,
    ctx: &ActionCtx,
) -> Result<String, Error> {
    let word = scan_word(&lock(&ctx.db))?;
    let found = match early(seams, live, source, ctx).await? {
        Early::Skip(why) => {
            // A skip is logged: it is the one outcome of this action that starts nothing, and it must not look like a
            // lost firing.
            tracing::info!("scout.scan {source} skipped: {why}");
            return Ok(format!("skipped: {why}"));
        }
        Early::Go(found) => found,
    };
    let checked = check_source(source)?;
    if let Some(start) = &seams.scan {
        start(checked, ctx);
    } else {
        let live = live.ok_or_else(|| Error::internal("scout.scan has no scan to start"))?;
        let (env, clock) = (ctx.env.clone(), Arc::clone(&ctx.clock));
        let open = own_db(&env);
        tasks.spawn(start_scan(checked, live.clone(), open, env, clock));
    }
    Ok(format!("woke: {word} {source} started ({found})"))
}

/// The `scout.scan` action.
#[derive(Debug, Clone, Default)]
pub struct ScoutScan {
    pub seams: ScoutScanSeams,
    pub live: Option<LiveScan>,
    pub tasks: ScanTasks,
}

impl Action for ScoutScan {
    fn run<'a>(&'a self, ctx: &'a ActionCtx, row: &'a ScheduleRow) -> BoxFuture<'a, String> {
        Box::pin(async move {
            let source = row.arg.as_deref().unwrap_or("all");
            scout_scan(&self.seams, self.live.as_ref(), &self.tasks, source, ctx).await
        })
    }
}
