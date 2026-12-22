//! A clock that never waits (its sleeps are recorded and moved over), a state dir holding a Mimic key, a client.
#![allow(clippy::unwrap_used, clippy::expect_used, dead_code)]

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tempfile::TempDir;
use vigie_core::{Clock, Env, StateDir};
use vigie_model::ModelClient;

pub const KEY: &str = "mimic-key-of-the-tests";

/// `monotonic` moves only by sleeping or by [`StepClock::advance`]; a sleep returns at once.
#[derive(Debug, Default)]
pub struct StepClock {
    now: Mutex<Duration>,
    sleeps: Mutex<Vec<Duration>>,
}

impl StepClock {
    pub fn sleeps(&self) -> Vec<Duration> {
        self.sleeps.lock().unwrap().clone()
    }

    pub fn advance(&self, by: Duration) {
        *self.now.lock().unwrap() += by;
    }
}

impl Clock for StepClock {
    fn now(&self) -> f64 {
        1_800_000_000.0 + self.now.lock().unwrap().as_secs_f64()
    }

    fn monotonic(&self) -> Duration {
        *self.now.lock().unwrap()
    }

    fn sleep(&self, d: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        self.sleeps.lock().unwrap().push(d);
        self.advance(d);
        Box::pin(std::future::ready(()))
    }
}

pub fn env() -> Env {
    Env::empty().with("VIGIE_UNDER_TEST", "1")
}

/// A state dir holding Mimic's key.
pub fn state() -> (TempDir, StateDir) {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("mimic-key"), format!("{KEY}\n")).unwrap();
    let state = StateDir::at(dir.path());
    (dir, state)
}

pub fn client(url: &str, state: &StateDir, clock: Arc<dyn Clock>) -> ModelClient {
    ModelClient::new(&env(), url, state.clone(), clock).unwrap()
}
