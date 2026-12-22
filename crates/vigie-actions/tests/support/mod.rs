//! Shared by the actions' suites: a clock that never waits, and a state dir holding Mimic's key.
#![allow(clippy::unwrap_used, clippy::expect_used, dead_code)]

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tempfile::TempDir;
use vigie_core::{Clock, Env, StateDir};
use vigie_model::ModelClient;
use vigie_testkit::omp::FakeOmp;

pub const MIMIC_KEY: &str = "mimic-key-of-the-tests";

/// `now` is set by the test; a sleep returns at once, `monotonic` stays at zero.
#[derive(Debug)]
pub struct StepClock(Mutex<f64>);

impl StepClock {
    pub fn at(t: f64) -> StepClock {
        StepClock(Mutex::new(t))
    }

    pub fn set(&self, t: f64) {
        *self.0.lock().unwrap() = t;
    }
}

impl Clock for StepClock {
    fn now(&self) -> f64 {
        *self.0.lock().unwrap()
    }

    fn monotonic(&self) -> Duration {
        Duration::ZERO
    }

    fn sleep(&self, _: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        Box::pin(std::future::ready(()))
    }
}

/// A state dir holding Mimic's key.
pub fn state() -> (TempDir, StateDir) {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("mimic-key"), format!("{MIMIC_KEY}\n")).unwrap();
    let state = StateDir::at(dir.path());
    (dir, state)
}

pub fn omp_client(fake: &FakeOmp, state: &TempDir, clock: Arc<dyn Clock>) -> ModelClient {
    let env = Env::empty()
        .with("VIGIE_UNDER_TEST", "1")
        .with("VIGIE_OMP_SOCKET", &fake.socket);
    ModelClient::new(
        &env,
        "http://mimic-unused.invalid",
        StateDir::at(state.path()),
        clock,
    )
    .unwrap()
}
