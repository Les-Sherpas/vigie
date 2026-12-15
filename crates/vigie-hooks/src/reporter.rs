//! The scan's reporter `vigied` runs with: each `scan.report` is an outbox row (spec §3.3), written in its own
//! transaction and sent by the sender, so a report outlives a receiver that is down.

use std::sync::Arc;

use serde_json::json;
use vigie_core::{Clock, Error};
use vigie_db::Db;
use vigie_scout::reporter::{ScanReport, ScanReporter};

use crate::outbox::enqueue;

/// [`ScanReporter`] over the outbox.
#[derive(Debug, Clone)]
pub struct OutboxReporter {
    pub clock: Arc<dyn Clock>,
}

impl OutboxReporter {
    pub fn new(clock: Arc<dyn Clock>) -> OutboxReporter {
        OutboxReporter { clock }
    }
}

impl ScanReporter for OutboxReporter {
    fn scan_report(&self, db: &Db, report: &ScanReport) -> Result<(), Error> {
        let data = json!({"source": report.source, "text": report.text});
        db.tx(|conn| enqueue(conn, "scan.report", &data, self.clock.now()).map(drop))
    }
}
