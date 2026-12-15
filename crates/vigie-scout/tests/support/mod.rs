//! What the scout suites share: a fake Mimic with a client of it, and the shapes the suites script their
//! model with.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

use std::sync::Arc;

use tempfile::TempDir;
use vigie_core::{Env, StateDir};
use vigie_model::{MimicClient, Target};
use vigie_testkit::channels::AutoClock;
use vigie_testkit::mimic::{FakeMimic, Turn};

pub const KEY: &str = "mimic-key-of-the-tests";

/// A fake Mimic, its state dir holding a key, and a client of it on a clock that never waits.
pub struct Mimic {
    pub fake: FakeMimic,
    pub client: MimicClient,
    pub dir: TempDir,
}

pub fn env() -> Env {
    Env::empty().with("VIGIE_UNDER_TEST", "1")
}

impl Mimic {
    pub fn start(now: f64) -> Mimic {
        let fake = FakeMimic::start();
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("mimic-key"), format!("{KEY}\n")).unwrap();
        let client = MimicClient::new(
            &env(),
            &fake.url,
            StateDir::at(dir.path()),
            Arc::new(AutoClock::new(now)),
        )
        .unwrap();
        Mimic { fake, client, dir }
    }

    /// A Mimic that answers `answers` in turn: an `Ok` is the model's text, an `Err` Mimic's failure of that text.
    pub fn scripted(now: f64, answers: &[Result<&str, &str>]) -> Mimic {
        let mimic = Mimic::start(now);
        for answer in answers {
            mimic.fake.push(turn(*answer));
        }
        mimic
    }

    /// The prompt of every call, in order.
    pub fn prompts(&self) -> Vec<String> {
        self.fake.prompts()
    }
}

/// The turn of one scripted answer.
pub fn turn(answer: Result<&str, &str>) -> Turn {
    match answer {
        Ok(text) => Turn::Text(text.to_owned()),
        Err(why) => Turn::error(402, "payment_required", why),
    }
}

/// `mimic/auto`, as a scan resolves it.
pub fn target() -> Target {
    Target::parse("scout.model", "mimic/auto").unwrap()
}
