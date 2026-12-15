//! What a scan tells the main session, as the webhook of spec §3.3: `scan.report` for a scan's urgent findings. The
//! scan reports through [`ScanReporter`]; `vigie_hooks::OutboxReporter` writes the outbox row, [`RecordingReporter`]
//! is the test one.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use vigie_core::Error;
use vigie_db::Db;

/// A scan's report: the data of a `scan.report` event. The main session reads it as `[scout] <source>: <text>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanReport {
    pub source: String,
    pub text: String,
}

/// Where a scan's reports go. A report that could not be told fails the scan's end.
pub trait ScanReporter: Send + Sync + std::fmt::Debug {
    /// Tell a scan's report.
    fn scan_report(&self, db: &Db, report: &ScanReport) -> Result<(), Error>;
}

/// A reporter that records what it is told.
#[derive(Debug, Default)]
pub struct RecordingReporter {
    told: Mutex<Vec<ScanReport>>,
}

impl RecordingReporter {
    pub fn new() -> Arc<RecordingReporter> {
        Arc::new(RecordingReporter::default())
    }

    fn told(&self) -> MutexGuard<'_, Vec<ScanReport>> {
        self.told.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Every report told so far, in order.
    pub fn all(&self) -> Vec<ScanReport> {
        self.told().clone()
    }
}

impl ScanReporter for RecordingReporter {
    fn scan_report(&self, _db: &Db, report: &ScanReport) -> Result<(), Error> {
        self.told().push(report.clone());
        Ok(())
    }
}
