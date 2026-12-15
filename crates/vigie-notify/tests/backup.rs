//! The daily sealed backup (spec §1.6): `vigie-<date>.tar.age` in `backup.dir` (default `state/backups`), sealed to
//! `age.recipient`, holding a snapshot of the db, the config files and the state files; the newest `backup.keep` (14)
//! kept; fired by the `vigie-backup` schedule row through the registry.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::json;
use vigie_channels::secrets::age::{identities, open_with};
use vigie_core::config::Config;
use vigie_core::{ConfigDir, Env, FakeClock, StateDir};
use vigie_notify::backup::{VigieBackup, backup_dir, backup_name, backup_now, prune, run_backup};
use vigie_scout::schedule::ensure_schedules;
use vigie_scout::scheduler::{Actions, Scheduler};
use vigie_store::store::{NewTodo, add_todo};
use vigie_testkit::channels::Keys;

/// 2027-01-15 08:00 UTC.
const T0: f64 = 1_800_000_000.0;

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// A world whose state dir holds a db with one to-do, the state files a backup takes, and some it does not.
struct World {
    keys: Keys,
}

impl World {
    fn new() -> World {
        let keys = Keys::new();
        let db = keys.state_db();
        add_todo(
            &db,
            &NewTodo {
                title: "Water the plants".to_owned(),
                text: "Water the plants before the trip".to_owned(),
                sources: vec![],
                source: Some("panel".to_owned()),
                recorded_by: None,
                level: None,
            },
            T0,
        )
        .unwrap();
        drop(db);
        let state = keys.state_dir();
        for (name, text) in [
            ("webhook-key", "00ff"),
            ("service-token.sha256", "abcd"),
            ("ntfy-log.jsonl", "{\"decision\":\"send\"}\n"),
            ("ntfy-cursor", "1800000003\n"),
            ("not-backed-up.txt", "left out"),
        ] {
            std::fs::write(state.join(name), text).unwrap();
        }
        for (dir, name) in [
            ("slack-threads", "C1.json"),
            ("scout-failing", "slack.json"),
        ] {
            std::fs::create_dir_all(state.join(dir)).unwrap();
            std::fs::write(state.join(dir).join(name), "{}").unwrap();
        }
        std::fs::write(keys.config_dir().join("channels.json"), "{\"ntfy\":{}}").unwrap();
        World { keys }
    }

    fn env(&self) -> &Env {
        self.keys.env()
    }

    fn state(&self) -> StateDir {
        StateDir::at(self.keys.state_dir())
    }

    fn config_dir(&self) -> ConfigDir {
        ConfigDir::at(self.keys.config_dir())
    }

    fn db_file(&self) -> PathBuf {
        self.keys.state_dir().join("vigie.db")
    }

    fn config(&self) -> Config {
        Config::load(&self.config_dir(), self.env()).unwrap()
    }

    /// The sealed file opened with the world's identity: its members' bytes by name.
    fn members(&self, file: &Path) -> BTreeMap<String, Vec<u8>> {
        members(self.env(), file)
    }
}

fn members(env: &Env, file: &Path) -> BTreeMap<String, Vec<u8>> {
    let plain = open_with(
        &identities(env, None).unwrap(),
        &std::fs::read(file).unwrap(),
    )
    .unwrap();
    let mut out = BTreeMap::new();
    for entry in tar::Archive::new(plain.as_slice()).entries().unwrap() {
        let mut entry = entry.unwrap();
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        out.insert(name, bytes);
    }
    out
}

#[test]
fn a_backup_opens_with_the_identity_and_holds_the_db_snapshot_the_config_and_the_state_files() {
    let w = World::new();
    let out = run_backup(&w.db_file(), &w.state(), &w.config_dir(), &w.config(), T0).unwrap();

    // `vigie-<date>.tar.age` in `state/backups`, 0600 in a 0700 dir.
    let backups = w.keys.state_dir().join("backups");
    assert_eq!(out.file, backups.join("vigie-2027-01-15.tar.age"));
    assert_eq!(mode(&out.file), 0o600);
    assert_eq!(mode(&backups), 0o700);
    assert_eq!(out.bytes, std::fs::metadata(&out.file).unwrap().len());
    assert_eq!(out.pruned, Vec::<String>::new());

    let held = w.members(&out.file);
    let names: Vec<&str> = held.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "config/channels.json",
            "config/vigie.json",
            "state/ntfy-cursor",
            "state/ntfy-log.jsonl",
            "state/scout-failing/slack.json",
            "state/service-token.sha256",
            "state/slack-threads/C1.json",
            "state/vigie.db",
            "state/webhook-key",
        ]
    );
    assert_eq!(out.parts.len(), 9, "{:?}", out.parts);
    assert_eq!(held["state/webhook-key"], b"00ff");
    assert_eq!(held["config/channels.json"], b"{\"ntfy\":{}}");
    assert_eq!(
        held["config/vigie.json"],
        std::fs::read(w.keys.config_dir().join("vigie.json")).unwrap()
    );

    // The db member is a whole, openable snapshot holding the to-do.
    let copy = w.keys.root().join("restored.db");
    std::fs::write(&copy, &held["state/vigie.db"]).unwrap();
    let conn = rusqlite::Connection::open(&copy).unwrap();
    let title: String = conn
        .query_row("SELECT title FROM todos", [], |r| r.get(0))
        .unwrap();
    assert_eq!(title, "Water the plants");
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(check, "ok");

    // Nothing partial is left beside it.
    let left: Vec<String> = std::fs::read_dir(&backups)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(left, ["vigie-2027-01-15.tar.age"]);
}

#[test]
fn a_backup_is_sealed_to_age_recipient_so_another_identity_cannot_open_it() {
    let w = World::new();
    let out = run_backup(&w.db_file(), &w.state(), &w.config_dir(), &w.config(), T0).unwrap();
    let other = w.keys.other_env();
    let sealed = std::fs::read(&out.file).unwrap();
    assert!(sealed.starts_with(b"age-encryption.org/v1"));
    assert!(open_with(&identities(&other, None).unwrap(), &sealed).is_err());
    // The plaintext tar is nowhere in the file.
    assert!(!sealed.windows(5).any(|w| w == b"ustar"));
}

#[test]
fn the_defaults_are_state_backups_keep_14_and_age_recipient() {
    let config = Config::default();
    let state = StateDir::at("/s");
    assert_eq!(backup_dir(&state, &config), PathBuf::from("/s/backups"));
    assert_eq!(config.backup.keep, 14);
    assert_eq!(
        config.age.recipient,
        "age1a83ee8atea5gq7mu7mjvjazwnyuy26aejtcfm37ffayepkzjkamstur93z"
    );
    let mut named = Config::default();
    named.backup.dir = Some("vault".to_owned());
    assert_eq!(backup_dir(&state, &named), PathBuf::from("/s/vault"));
    named.backup.dir = Some("/mnt/nas/vigie".to_owned());
    assert_eq!(backup_dir(&state, &named), PathBuf::from("/mnt/nas/vigie"));
}

#[test]
fn backups_past_keep_are_pruned_oldest_first_and_other_files_stay() {
    let w = World::new();
    let dir = w.keys.state_dir().join("backups");
    std::fs::create_dir_all(&dir).unwrap();
    // 2026-12-31 and 2027-01-01 … 2027-01-14: fifteen earlier days; with today's, sixteen.
    let mut older = vec!["vigie-2026-12-31.tar.age".to_owned()];
    older.extend((1..=14).map(|d| format!("vigie-2027-01-{d:02}.tar.age")));
    for name in older.iter().chain(&[
        "notes.txt".to_owned(),
        "vigie-latest.tar.age".to_owned(),
        "vigie-2027-01-1.tar.age".to_owned(),
    ]) {
        std::fs::write(dir.join(name), "x").unwrap();
    }
    let out = run_backup(&w.db_file(), &w.state(), &w.config_dir(), &w.config(), T0).unwrap();
    assert_eq!(
        out.pruned,
        ["vigie-2027-01-01.tar.age", "vigie-2026-12-31.tar.age"]
    );
    let mut left: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    // Fourteen backups: 2027-01-02 … 2027-01-15; the three files that are no backup's are untouched.
    let mut expected: Vec<String> = (2..=15)
        .map(|d| format!("vigie-2027-01-{d:02}.tar.age"))
        .collect();
    expected.extend([
        "notes.txt".to_owned(),
        "vigie-2027-01-1.tar.age".to_owned(),
        "vigie-latest.tar.age".to_owned(),
    ]);
    expected.sort();
    assert_eq!(left, expected);
}

#[test]
fn keep_and_dir_come_from_vigie_json_and_keep_never_prunes_the_backup_just_written() {
    let w = World::new();
    let file = w.keys.config_dir().join("vigie.json");
    let mut written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    written["backup"] = json!({ "dir": "vault", "keep": 0 });
    std::fs::write(&file, written.to_string()).unwrap();
    let vault = w.keys.state_dir().join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(vault.join("vigie-2027-01-14.tar.age"), "x").unwrap();
    let out = run_backup(&w.db_file(), &w.state(), &w.config_dir(), &w.config(), T0).unwrap();
    assert_eq!(out.file, vault.join("vigie-2027-01-15.tar.age"));
    assert_eq!(out.pruned, ["vigie-2027-01-14.tar.age"]);
    assert!(out.file.is_file());
    assert!(!w.keys.state_dir().join("backups").exists());
    assert_eq!(prune(&vault, 14).unwrap(), Vec::<String>::new());
}

#[test]
fn a_run_that_fails_leaves_the_earlier_backups_and_no_partial_file() {
    let w = World::new();
    let dir = w.keys.state_dir().join("backups");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("vigie-2027-01-14.tar.age"), "yesterday").unwrap();
    let mut config = w.config();
    config.age.recipient = "not-a-recipient".to_owned();
    let error = run_backup(&w.db_file(), &w.state(), &w.config_dir(), &config, T0).unwrap_err();
    assert!(error.message().contains("is no age recipient"), "{error}");
    let left: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(left, ["vigie-2027-01-14.tar.age"]);
    assert_eq!(
        std::fs::read_to_string(dir.join("vigie-2027-01-14.tar.age")).unwrap(),
        "yesterday"
    );
}

/// A scratch dir a killed run left (its plaintext tar and db copy) goes at the next run; a fresh one, maybe a
/// concurrent run's, stays.
#[test]
fn a_run_removes_the_scratch_a_dead_run_left_and_keeps_a_fresh_one() {
    let w = World::new();
    let dir = w.keys.state_dir().join("backups");
    std::fs::create_dir_all(&dir).unwrap();
    let (dead, fresh) = (dir.join(".scratch.dead"), dir.join(".scratch.fresh"));
    for scratch in [&dead, &fresh] {
        std::fs::create_dir(scratch).unwrap();
        std::fs::write(scratch.join("archive.tar"), "plaintext").unwrap();
    }
    let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    std::fs::File::open(&dead)
        .unwrap()
        .set_modified(two_hours_ago)
        .unwrap();
    run_backup(&w.db_file(), &w.state(), &w.config_dir(), &w.config(), T0).unwrap();
    assert!(!dead.exists());
    assert!(fresh.join("archive.tar").exists());
}

#[test]
fn a_backup_is_named_for_its_utc_date() {
    assert_eq!(backup_name(T0).unwrap(), "vigie-2027-01-15.tar.age");
    // 23:59:59 UTC and the second after.
    assert_eq!(
        backup_name(1_799_971_199.0).unwrap(),
        "vigie-2027-01-14.tar.age"
    );
    assert_eq!(
        backup_name(1_799_971_200.0).unwrap(),
        "vigie-2027-01-15.tar.age"
    );
}

#[tokio::test]
async fn the_vigie_backup_row_fires_the_backup_through_the_registry_and_records_its_line() {
    let w = World::new();
    let db = w.keys.state_db();
    ensure_schedules(&db, T0).unwrap();
    let scheduler = Scheduler::new(
        Arc::new(Mutex::new(db)),
        Arc::new(FakeClock::new(T0)),
        w.env().clone(),
        Actions::default().with("vigie.backup", Arc::new(VigieBackup)),
    );
    let row = scheduler.run_now("vigie-backup").await.unwrap();
    let status = row["last_status"].as_str().unwrap();
    assert!(
        status.starts_with("ok vigie-2027-01-15.tar.age ") && status.ends_with(" B, pruned 0"),
        "{status}"
    );
    let file = w.keys.state_dir().join("backups/vigie-2027-01-15.tar.age");
    assert!(w.members(&file).contains_key("state/vigie.db"));
}

#[tokio::test]
async fn backup_now_reads_the_dirs_and_the_recipient_the_environment_names() {
    let w = World::new();
    let out = backup_now(w.env(), w.db_file(), T0).await.unwrap();
    assert!(w.members(&out.file).contains_key("config/vigie.json"));
    assert_eq!(out.json()["file"], out.file.to_string_lossy().as_ref());
}
