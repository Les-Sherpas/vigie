//! The log lines of one verb run, which are its client's to print on its stderr (`vigie todo set-state` naming an old
//! id, `vigie notify-sync` skipping): a `tracing` layer that, inside [`capture`], appends each event's line (its
//! message and its other fields as ` name=value`, unstamped) to the run's buffer. `vigied`'s own subscriber keeps
//! logging them as well.

use std::fmt::{self, Write as _};
use std::sync::{Arc, Mutex, PoisonError};

use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

type Buffer = Arc<Mutex<String>>;

tokio::task_local! {
    static SINK: Buffer;
}

/// Appends each event of a captured run to its buffer.
#[derive(Debug, Clone, Copy, Default)]
pub struct SinkLayer;

/// An event's message, and any other field as ` name=value`.
#[derive(Default)]
struct Fields {
    message: String,
    rest: String,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            let _ = write!(self.rest, " {}={value:?}", field.name());
        }
    }
}

impl<S: Subscriber> Layer<S> for SinkLayer {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let _ = SINK.try_with(|sink| {
            let mut fields = Fields::default();
            event.record(&mut fields);
            let Fields { message, rest } = fields;
            let mut held = sink.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = writeln!(held, "{message}{rest}");
        });
    }
}

/// `future`, and the log lines it wrote on its own task (a task it spawns logs to the daemon alone).
pub async fn capture<F: Future>(future: F) -> (F::Output, String) {
    let sink: Buffer = Arc::default();
    let out = SINK.scope(Arc::clone(&sink), future).await;
    let lines = std::mem::take(&mut *sink.lock().unwrap_or_else(PoisonError::into_inner));
    (out, lines)
}

/// A process-wide subscriber that holds [`SinkLayer`] alone, at info and above: what a test of a verb installs to read
/// the lines a run wrote. A subscriber already installed stays.
pub fn capture_logs() {
    use tracing_subscriber::filter::LevelFilter;
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;
    let _ = tracing_subscriber::registry()
        .with(LevelFilter::INFO)
        .with(SinkLayer)
        .try_init();
}
