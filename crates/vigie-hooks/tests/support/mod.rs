//! A sender's world: an in-memory db, a fake clock at `T0`, the webhook recorder, and the env that points the webhook
//! channel at it (state dir with the key, config dir, `VIGIE_WEBHOOK_URL`).
#![allow(dead_code, clippy::unwrap_used)]

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use vigie_core::{Env, FakeClock};
use vigie_db::{Db, testdb};
use vigie_hooks::Sender;
use vigie_testkit::db::T0;
use vigie_testkit::webhook::Recorder;

pub struct World {
    pub db: Arc<Mutex<Db>>,
    pub clock: FakeClock,
    pub recorder: Recorder,
    pub env: Env,
    pub sender: Sender,
    pub dir: TempDir,
}

impl World {
    pub fn new() -> World {
        World::delivering(None)
    }

    /// A world whose `vigie.json` carries `delivery.webhook` settings `webhook` over the url (a JSON object).
    pub fn configured(webhook: Value) -> World {
        World::delivering(Some(webhook))
    }

    /// A world with no webhook configured.
    pub fn without_webhook() -> World {
        let world = World::delivering(None);
        let env = Env::empty()
            .with("HOME", world.dir.path().to_str().unwrap())
            .with("VIGIE_UNDER_TEST", "1")
            .with(
                "VIGIE_STATE_DIR",
                world.dir.path().join("state").to_str().unwrap(),
            )
            .with(
                "VIGIE_CONFIG_DIR",
                world.dir.path().join("config").to_str().unwrap(),
            );
        let sender = Sender::new(
            Arc::clone(&world.db),
            Arc::new(world.clock.clone()),
            env.clone(),
        );
        World {
            env,
            sender,
            ..world
        }
    }

    fn delivering(webhook: Option<Value>) -> World {
        let clock = FakeClock::new(T0);
        let recorder = Recorder::start(Arc::new(clock.clone()));
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        recorder.write_key(&state);
        let env = env_at(&dir, &recorder.base);
        if let Some(mut webhook) = webhook {
            webhook["url"] = json!(recorder.base);
            let config = dir.path().join("config");
            std::fs::create_dir_all(&config).unwrap();
            std::fs::write(
                config.join("vigie.json"),
                json!({"delivery": {"webhook": webhook}}).to_string(),
            )
            .unwrap();
        }
        let db = Arc::new(Mutex::new(testdb()));
        let sender = Sender::new(Arc::clone(&db), Arc::new(clock.clone()), env.clone());
        World {
            db,
            clock,
            recorder,
            env,
            sender,
            dir,
        }
    }

    pub fn db(&self) -> MutexGuard<'_, Db> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn advance(&self, seconds: f64) {
        self.clock.advance(Duration::from_secs_f64(seconds));
    }

    pub fn now(&self) -> f64 {
        use vigie_core::Clock as _;
        self.clock.now()
    }
}

/// The env of a world in `dir` whose webhook is at `url`.
pub fn env_at(dir: &TempDir, url: &str) -> Env {
    Env::empty()
        .with("HOME", dir.path().to_str().unwrap())
        .with("VIGIE_UNDER_TEST", "1")
        .with(
            "VIGIE_STATE_DIR",
            dir.path().join("state").to_str().unwrap(),
        )
        .with(
            "VIGIE_CONFIG_DIR",
            dir.path().join("config").to_str().unwrap(),
        )
        .with("VIGIE_WEBHOOK_URL", url)
}
