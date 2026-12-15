//! Whether a source has anything its scout has not judged: Slack's newest search page, or one fetch of a single message
//! for the other sources. It marks nothing read and advances no cursor, so a scan (and the model run behind it) starts
//! only when there is news.

use std::sync::{Arc, Mutex};

use vigie_core::Error;
use vigie_core::pyfloat::py_float_repr;
use vigie_db::Db;

use super::fetch::{FetchDeps, FetchOptions, Fetched, fetch_source};
use super::slack::slack_news;
use super::tracker::{Source, check_source};
use vigie_channels::BoxFuture;
use vigie_channels::channels::budget::is_slack_capped_text;

/// The calls a probe may spend: one search page, and its retries after a 429.
pub const PROBE_MAX_CALLS: i64 = 3;

/// What the probe found: news to judge, and why (or why not).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub news: bool,
    pub why: String,
}

/// The check for news before a scan starts; tests replace it.
pub trait ScanProbe: Send + Sync + std::fmt::Debug {
    fn probe<'a>(
        &'a self,
        db: &'a Arc<Mutex<Db>>,
        source: &'a str,
        now: f64,
    ) -> BoxFuture<'a, Probe>;
}

/// The live probe: one fetch of one message through the scout's own clients.
#[derive(Debug, Clone)]
pub struct LiveProbe(pub FetchDeps);

impl ScanProbe for LiveProbe {
    fn probe<'a>(
        &'a self,
        db: &'a Arc<Mutex<Db>>,
        source: &'a str,
        now: f64,
    ) -> BoxFuture<'a, Probe> {
        Box::pin(probe(db, source, now, &self.0))
    }
}

/// News when the source holds a message its scout has not judged; nothing is marked read and no cursor moves. Slack is
/// asked for its newest page ([`slack_news`]) under a pace identity of the probe's own, on [`PROBE_MAX_CALLS`]: a probe
/// charged to the scan that last ran would be refused on every firing once that scan spent its budget, and only a scan
/// resets it, so it would gate the very scan that moves it on. Every other source is fetched for a single message.
pub async fn probe(
    db: &Arc<Mutex<Db>>,
    source: &str,
    now: f64,
    deps: &FetchDeps,
) -> Result<Probe, Error> {
    let source = check_source(source)?;
    let news = if source == Source::Slack {
        let scan = format!("probe {}", py_float_repr(now));
        slack_news(db, now, scan, PROBE_MAX_CALLS, deps).await
    } else {
        let options = FetchOptions {
            now,
            limit: Some(1),
            ..FetchOptions::default()
        };
        match fetch_source(db, source, options, deps).await? {
            Fetched::Skipped { skipped, .. } => Err(Error::Skipped(skipped)),
            Fetched::Batch(batch) => Ok(!batch.ids.is_empty()),
        }
    };
    Ok(match news {
        Ok(true) => Probe {
            news: true,
            why: "unjudged messages".to_owned(),
        },
        Ok(false) => Probe {
            news: false,
            why: "nothing new".to_owned(),
        },
        // A budget spent before the probe could look is not an empty source: the scan reads it, on a budget of its own.
        Err(Error::Skipped(skipped)) if is_slack_capped_text(&skipped) => Probe {
            news: true,
            why: format!("{skipped} (the scan reads it)"),
        },
        Err(Error::Skipped(skipped)) => Probe {
            news: false,
            why: format!("skipped: {skipped}"),
        },
        Err(e) => return Err(e),
    })
}
