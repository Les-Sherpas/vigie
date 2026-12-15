//! A state dir, a config dir and a `vigie.db`, with the bundle of the fixture written beside them.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

use std::path::PathBuf;

use tempfile::TempDir;
use vigie_core::{ConfigDir, Env, StateDir};
use vigie_db::Db;
use vigie_import::Target;
use vigie_testkit::seeds::Bundle;

pub const NOW: f64 = 1_800_000_000.0 + 41.0 * 86_400.0;

pub struct World {
    pub dir: TempDir,
    pub env: Env,
    pub state: StateDir,
    pub config: ConfigDir,
    pub db: Db,
}

impl World {
    pub fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let state = StateDir::at(dir.path().join("state"));
        let config = ConfigDir::at(dir.path().join("config"));
        let env = Env::empty()
            .with("HOME", dir.path().to_string_lossy())
            .with("VIGIE_UNDER_TEST", "1");
        vigie_core::state::private_dir(state.path()).unwrap();
        vigie_core::state::private_dir(config.path()).unwrap();
        let db = Db::open(&state.db_file(), &env).unwrap();
        World {
            dir,
            env,
            state,
            config,
            db,
        }
    }

    pub fn target(&self) -> Target<'_> {
        Target {
            state: &self.state,
            config: &self.config,
            env: &self.env,
        }
    }

    /// The bundle written to a file beside the state dir.
    pub fn tar(&self, bundle: &Bundle) -> PathBuf {
        let path = self.dir.path().join("bundle.tar");
        bundle.write(&path);
        path
    }

    pub fn count(&self, table: &str) -> i64 {
        self.db
            .conn()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    pub fn read(&self, file: &str) -> Vec<u8> {
        std::fs::read(self.dir.path().join(file)).unwrap()
    }

    /// What is left in the state dir that an import should have cleaned up: its temp dirs.
    pub fn leftovers(&self) -> Vec<String> {
        std::fs::read_dir(self.state.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("vigie-import-") || name.starts_with("vigie-dry-run-"))
            .collect()
    }
}
