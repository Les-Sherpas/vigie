//! The secrets store, from the TS store, settings and CLI secrets tests: sealing and framing (with a sealed vector), the read stamp, `!cmd` values. The table has no journal (spec §1.5). No log line, `Debug` or refusal names a value.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::PathBuf;

use serde_json::Value;
use vigie_channels::exec::{FakeExec, Ran};
use vigie_channels::secrets::age::{identities, open_with};
use vigie_channels::secrets::store::{FRAME, hint_of, valid_name, valid_value};
use vigie_channels::secrets::{
    COMMAND_TIMEOUT, PutOutcome, Scope, SecretStore, VIGIE_SECRETS, command_value, parse_place,
    read_secret, require_secret,
};
use vigie_core::{Env, Error};
use vigie_db::testdb;
use vigie_testkit::channels::Keys;

const T0: f64 = 1_800_000_000.0;
const TRICKY: &str = "it's $HOME `id`\nsecond line — é ü 鍵";

fn fixture(name: &str) -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/secrets")
                .join(name),
        )
        .unwrap(),
    )
    .unwrap()
}

fn unhex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

/// An environment whose `vigie.json` names the fixture's recipient and a file holding its identity.
fn fixture_env(dir: &tempfile::TempDir, fixture: &Value) -> Env {
    let keys = dir.path().join("fixture-keys.txt");
    std::fs::write(
        &keys,
        format!("{}\n", fixture["identity"].as_str().unwrap()),
    )
    .unwrap();
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("vigie.json"),
        serde_json::json!({"age": {"recipient": fixture["recipient"], "identity": keys}})
            .to_string(),
    )
    .unwrap();
    Env::empty()
        .with("HOME", dir.path().join("home").to_string_lossy())
        .with("VIGIE_UNDER_TEST", "1")
        .with("VIGIE_CONFIG_DIR", config.to_string_lossy())
}

// ── secrets-store.test.ts: sealing ──────────────────────────────────────────────────────────────────────────────────

/// A sealed vector opens here, and what is sealed here opens with the same identity under the same frame.
#[test]
fn a_sealed_secret_opens_here_and_one_sealed_here_opens_with_the_same_identity() {
    let file = "age-seal.json";
    let fixture = fixture(file);
    let text = |k: &str| fixture[k].as_str().unwrap().to_owned();
    let sealed = unhex(&text("sealed_hex"));
    let dir = tempfile::tempdir().unwrap();
    let env = fixture_env(&dir, &fixture);
    let db = testdb();
    let (scope, name) = (Scope::parse(&text("scope")).unwrap(), text("name"));
    db.conn()
        .execute(
            "INSERT INTO secrets (scope, name, sealed, hint, set_ts, rotated_ts) VALUES (?, ?, ?, NULL, 1, 1)",
            rusqlite::params![scope.name(), name, sealed],
        )
        .unwrap();
    let store = SecretStore::new(&db, &env);
    let row = store.stored_one(scope, &name).unwrap().unwrap();
    assert_eq!(store.open(&row).unwrap(), text("value"), "{file}");
    // The row is the fixture's byte for byte: read back, it is the bytes inserted.
    assert_eq!(row.sealed, unhex(&text("sealed_hex")));
    // Vigie's own seal: one binary age file to the same recipient, the framing inside it.
    let mine = store.seal(scope, &name, &text("value")).unwrap();
    assert!(mine.starts_with(b"age-encryption.org/v1\n-> X25519 "));
    let plain = open_with(&identities(&env, None).unwrap(), &mine).unwrap();
    assert_eq!(
        plain,
        format!("{FRAME}\n{scope}\n{name}\n{}", text("value")).as_bytes()
    );
}

#[test]
fn it_opens_what_it_sealed_quotes_backticks_newlines_and_non_ascii_alike() {
    let keys = Keys::new();
    let db = testdb();
    let store = SecretStore::new(&db, keys.env());
    store.put(Scope::Perso, "FOO", TRICKY, T0).unwrap();
    let row = store.stored_one(Scope::Perso, "FOO").unwrap().unwrap();
    assert_eq!(store.open(&row).unwrap(), TRICKY);
}

#[test]
fn a_sealed_value_is_one_binary_age_file_that_does_not_carry_the_value() {
    let keys = Keys::new();
    let db = testdb();
    let value = "x7Kq9mN2pL4vR8tW1zY6";
    let sealed = SecretStore::new(&db, keys.env())
        .seal(Scope::Perso, "FOO", value)
        .unwrap();
    assert_eq!(&sealed[..21], b"age-encryption.org/v1");
    assert!(!sealed.windows(value.len()).any(|w| w == value.as_bytes()));
}

#[test]
fn a_blob_under_another_name_or_scope_or_another_key_does_not_open() {
    let keys = Keys::new();
    let db = testdb();
    let store = SecretStore::new(&db, keys.env());
    store.put(Scope::Perso, "FOO", "value", T0).unwrap();
    let row = store.stored_one(Scope::Perso, "FOO").unwrap().unwrap();
    for (scope, name) in [(Scope::Perso, "BAR"), (Scope::Work, "FOO")] {
        let moved = vigie_channels::secrets::StoredRow {
            scope,
            name: name.to_owned(),
            ..row.clone()
        };
        assert_eq!(
            store.open(&moved).unwrap_err().0,
            "sealed for another secret"
        );
    }
    let other = keys.other_env();
    assert!(
        SecretStore::new(&db, &other)
            .open(&row)
            .unwrap_err()
            .0
            .starts_with("not sealed to this key")
    );
    // And the other way: what the other key seals does not open here.
    let theirs = SecretStore::new(&db, &other);
    theirs.put(Scope::Work, "THEIRS", "value", T0).unwrap();
    let their_row = theirs.stored_one(Scope::Work, "THEIRS").unwrap().unwrap();
    assert_eq!(theirs.open(&their_row).unwrap(), "value");
    assert!(
        store
            .open(&their_row)
            .unwrap_err()
            .0
            .starts_with("not sealed to this key")
    );
    let absent = Env::empty()
        .with("HOME", keys.root().join("nowhere").to_string_lossy())
        .with("VIGIE_UNDER_TEST", "1")
        .with(
            "VIGIE_CONFIG_DIR",
            keys.root().join("config-absent").to_string_lossy(),
        );
    assert!(
        SecretStore::new(&db, &absent)
            .open(&row)
            .unwrap_err()
            .0
            .contains("is missing")
    );
}

// ── secrets-store.test.ts: rules ────────────────────────────────────────────────────────────────────────────────────

#[test]
fn hints_the_last_4_characters_of_a_value_of_20_or_more_counted_in_characters() {
    assert_eq!(hint_of(&"a".repeat(19)), None);
    assert_eq!(
        hint_of(&format!("{}wxyz", "a".repeat(16))).as_deref(),
        Some("wxyz")
    );
    assert_eq!(
        hint_of(&format!("{}鍵鍵鍵鍵", "é".repeat(16))).as_deref(),
        Some("鍵鍵鍵鍵")
    );
}

#[test]
fn takes_names_as_a_var_does_and_never_echoes_a_refused_one() {
    assert_eq!(valid_name("A_1").unwrap(), "A_1");
    let long = format!("A{}", "B".repeat(64));
    for bad in ["foo", "1A", "A-B", long.as_str(), ""] {
        assert!(
            valid_name(bad)
                .unwrap_err()
                .message()
                .contains("A-Z, 0-9 and _"),
            "{bad}"
        );
    }
    assert!(
        !valid_name("sk-live-not-a-name")
            .unwrap_err()
            .message()
            .contains("sk-live")
    );
}

#[test]
fn takes_1_byte_to_64_kib() {
    assert!(valid_value("").unwrap_err().message().contains("empty"));
    assert_eq!(
        valid_value(&"x".repeat(64 * 1024)).unwrap().len(),
        64 * 1024
    );
    assert!(
        valid_value(&"x".repeat(64 * 1024 + 1))
            .unwrap_err()
            .message()
            .contains("65537 bytes")
    );
}

#[test]
fn a_place_is_a_scope_a_slash_and_a_name_and_a_refusal_never_repeats_it() {
    assert_eq!(
        parse_place("perso/NTFY_TOKEN").unwrap(),
        (Scope::Perso, "NTFY_TOKEN")
    );
    assert_eq!(parse_place("work/A").unwrap(), (Scope::Work, "A"));
    for bad in ["FOO", "home/FOO", "perso/foo", "perso/", "/FOO"] {
        assert!(parse_place(bad).is_err(), "{bad}");
    }
    let refused = parse_place("sk-live-0123456789/FOO").unwrap_err();
    assert!(!refused.message().contains("sk-live"), "{refused}");
}

// ── secrets-store.test.ts: put, remove, reads ───────────────────────────────────────────────────────────────────────

#[test]
fn adds_then_changes_nothing_for_the_same_value_then_rotates_on_a_set() {
    let keys = Keys::new();
    let db = testdb();
    let store = SecretStore::new(&db, keys.env());
    let first = "first-value-long-enough-AAAA";
    assert_eq!(
        store.put(Scope::Perso, "FOO", first, T0 + 0.7).unwrap(),
        PutOutcome::Added
    );
    assert_eq!(
        store.put(Scope::Perso, "FOO", first, T0 + 10.0).unwrap(),
        PutOutcome::Unchanged
    );
    let row = store.stored_one(Scope::Perso, "FOO").unwrap().unwrap();
    assert_eq!(
        (row.set_ts, row.rotated_ts, row.hint.as_deref()),
        (1_800_000_000, 1_800_000_000, Some("AAAA"))
    );
    assert_eq!(
        store
            .put(
                Scope::Perso,
                "FOO",
                "second-value-long-enough-BBBB",
                T0 + 20.0
            )
            .unwrap(),
        PutOutcome::Rotated
    );
    let row = store.stored_one(Scope::Perso, "FOO").unwrap().unwrap();
    assert_eq!(
        (row.set_ts, row.rotated_ts, row.hint.as_deref()),
        (1_800_000_000, 1_800_000_020, Some("BBBB"))
    );
    assert_eq!(store.open(&row).unwrap(), "second-value-long-enough-BBBB");
}

#[test]
fn keeps_one_value_per_scope_under_one_name() {
    let keys = Keys::new();
    let db = testdb();
    let store = SecretStore::new(&db, keys.env());
    store
        .put(Scope::Perso, "ARGOCD_API_TOKEN", "perso-token", T0)
        .unwrap();
    store
        .put(Scope::Work, "ARGOCD_API_TOKEN", "work-token", T0)
        .unwrap();
    for (scope, value) in [(Scope::Perso, "perso-token"), (Scope::Work, "work-token")] {
        let row = store
            .stored_one(scope, "ARGOCD_API_TOKEN")
            .unwrap()
            .unwrap();
        assert_eq!(store.open(&row).unwrap(), value);
    }
    let all: Vec<(Scope, String)> = store
        .stored(None)
        .unwrap()
        .into_iter()
        .map(|row| (row.scope, row.name))
        .collect();
    assert_eq!(
        all,
        [
            (Scope::Perso, "ARGOCD_API_TOKEN".to_owned()),
            (Scope::Work, "ARGOCD_API_TOKEN".to_owned())
        ]
    );
    assert_eq!(store.stored(Some(Scope::Work)).unwrap().len(), 1);
}

#[test]
fn leaves_no_value_in_the_db_or_its_wal_while_the_handle_is_open() {
    let keys = Keys::new();
    let db = keys.state_db();
    let value = format!("wal-{}", std::process::id());
    SecretStore::new(&db, keys.env())
        .put(Scope::Perso, "WAL", &value, T0)
        .unwrap();
    let path = db.path().to_path_buf();
    let wal = PathBuf::from(format!("{}-wal", path.display()));
    assert!(wal.exists());
    for file in [path, wal] {
        let bytes = std::fs::read(&file).unwrap();
        assert!(
            !bytes.windows(value.len()).any(|w| w == value.as_bytes()),
            "{}",
            file.display()
        );
    }
}

#[test]
fn remove_deletes_the_row_and_a_read_is_stamped_at_most_once_a_minute() {
    let keys = Keys::new();
    let db = testdb();
    let store = SecretStore::new(&db, keys.env());
    store.put(Scope::Perso, "FOO", "value", T0).unwrap();
    assert!(store.remove(Scope::Perso, "FOO").unwrap());
    assert!(!store.remove(Scope::Perso, "FOO").unwrap());
    assert!(store.stored_one(Scope::Perso, "FOO").unwrap().is_none());

    store.put(Scope::Perso, "FOO", "value", T0).unwrap();
    let stamp = || {
        store
            .stored_one(Scope::Perso, "FOO")
            .unwrap()
            .unwrap()
            .last_read_ts
    };
    store.mark_read(Scope::Perso, "FOO", T0 + 100.0);
    store.mark_read(Scope::Perso, "FOO", T0 + 130.0);
    assert_eq!(stamp(), Some(1_800_000_100));
    store.mark_read(Scope::Perso, "FOO", T0 + 161.0);
    assert_eq!(stamp(), Some(1_800_000_161));
}

#[test]
fn read_secret_reads_a_registry_secret_and_tells_never_set_from_cannot_be_opened() {
    let keys = Keys::new();
    let r = &VIGIE_SECRETS.ntfy_token;
    assert_eq!(read_secret(keys.env(), r, T0).unwrap(), None);
    assert_eq!(
        require_secret(keys.env(), r, T0).unwrap_err(),
        Error::Skipped("perso/NTFY_TOKEN not set".to_owned())
    );
    {
        let db = keys.state_db();
        SecretStore::new(&db, keys.env())
            .put(Scope::Perso, "NTFY_TOKEN", "tk_value", T0)
            .unwrap();
    }
    assert_eq!(
        read_secret(keys.env(), r, T0).unwrap().as_deref(),
        Some("tk_value")
    );
    let db = keys.state_db();
    assert!(
        SecretStore::new(&db, keys.env())
            .stored_one(Scope::Perso, "NTFY_TOKEN")
            .unwrap()
            .unwrap()
            .last_read_ts
            .is_some()
    );
    let e = read_secret(&keys.other_env(), r, T0).unwrap_err();
    assert!(
        matches!(&e, Error::Skipped(m) if m.starts_with("perso/NTFY_TOKEN cannot be opened")),
        "{e:?}"
    );
    assert!(!e.message().contains("tk_value"));
}

#[test]
fn a_bang_value_resolves_through_its_command_and_a_failing_one_is_skipped_naming_it() {
    let exec = FakeExec::new()
        .on("echo tok", Ran::ok(" tok \n"))
        .otherwise(Ran::code(1).with_err("nope"));
    assert_eq!(
        command_value(&exec, "plain", "x", COMMAND_TIMEOUT).unwrap(),
        "plain"
    );
    assert_eq!(
        command_value(&exec, "!echo tok", "x", COMMAND_TIMEOUT).unwrap(),
        "tok"
    );
    assert_eq!(
        command_value(&exec, "!false", "the header", COMMAND_TIMEOUT).unwrap_err(),
        Error::Skipped("the header command failed: exit 1".to_owned())
    );
    assert_eq!(exec.calls()[0].argv, ["/bin/sh", "-c", "echo tok"]);
}

#[test]
fn a_failing_command_never_quotes_its_stderr() {
    let exec = FakeExec::new()
        .on("leaks", Ran::ok("").with_err("sk-secret-value"))
        .otherwise(Ran::code(2).with_err("sk-secret-value"));
    for (command, why) in [("!leaks", "no output"), ("!fails", "exit 2")] {
        let refused = command_value(&exec, command, "header X", COMMAND_TIMEOUT).unwrap_err();
        assert_eq!(
            refused,
            Error::Skipped(format!("header X command failed: {why}"))
        );
        assert!(!refused.message().contains("sk-secret"));
    }
}

#[test]
fn a_bang_value_is_the_commands_output_and_an_empty_answer_is_a_failure() {
    let exec = FakeExec::new()
        .on("secret-from-a-command", Ran::ok("secret-from-a-command\n"))
        .otherwise(Ran::ok(""));
    assert_eq!(
        command_value(&exec, "!printf secret-from-a-command", "x", COMMAND_TIMEOUT).unwrap(),
        "secret-from-a-command"
    );
    assert_eq!(
        command_value(&exec, "!true", "header Authorization", COMMAND_TIMEOUT).unwrap_err(),
        Error::Skipped("header Authorization command failed: no output".to_owned())
    );
}

#[test]
fn nothing_that_holds_a_secret_shows_it_in_a_debug_or_a_refusal() {
    use vigie_channels::mcp_auth::AuthRecord;

    let value = "xoxp-the-value-nobody-may-read-0001";
    let record = AuthRecord {
        access: value.to_owned(),
        refresh: Some(value.to_owned()),
        client_secret: Some(value.to_owned()),
        ..AuthRecord::default()
    };
    let shown = format!("{record:?}");
    assert!(!shown.contains(value), "{shown}");
    // A refusal of the value itself says how long it is, not what it is.
    let keys = Keys::new();
    let db = testdb();
    let store = SecretStore::new(&db, keys.env());
    let refused = store.put(Scope::Perso, value, "v", T0).unwrap_err();
    assert!(!refused.message().contains(value), "{refused}");
}

/// A value sealed under the legacy frame (stored before the frame took its name, or copied from a host's bundle)
/// still opens; a fresh seal writes the current frame.
#[test]
fn a_secret_sealed_under_the_legacy_frame_still_opens() {
    let fixture = fixture("legacy-frame-ts.json");
    let text = |k: &str| fixture[k].as_str().unwrap().to_owned();
    let dir = tempfile::tempdir().unwrap();
    let env = fixture_env(&dir, &fixture);
    let db = testdb();
    let (scope, name) = (Scope::parse(&text("scope")).unwrap(), text("name"));
    db.conn()
        .execute(
            "INSERT INTO secrets (scope, name, sealed, hint, set_ts, rotated_ts) VALUES (?, ?, ?, NULL, 1, 1)",
            rusqlite::params![scope.name(), name, unhex(&text("sealed_hex"))],
        )
        .unwrap();
    let store = SecretStore::new(&db, &env);
    let row = store.stored_one(scope, &name).unwrap().unwrap();
    assert_eq!(store.open(&row).unwrap(), text("value"));
    let plain = open_with(
        &identities(&env, None).unwrap(),
        &store.seal(scope, &name, "x").unwrap(),
    )
    .unwrap();
    assert!(plain.starts_with(format!("{FRAME}\n").as_bytes()));
}

#[test]
fn a_cannot_open_reads_as_its_cause_and_a_place_names_the_scope_and_never_the_value() {
    let keys = Keys::new();
    let db = testdb();
    let store = SecretStore::new(&db, keys.env());
    store.put(Scope::Work, "TOKEN", "s3cret-value", T0).unwrap();
    let row = store.stored_one(Scope::Work, "TOKEN").unwrap().unwrap();
    let cannot = SecretStore::new(&db, &keys.other_env())
        .open(&row)
        .unwrap_err();
    assert_eq!(cannot.to_string(), cannot.0);
    assert!(!cannot.to_string().contains("s3cret-value"));
    assert_eq!(
        vigie_channels::secrets::store::place(Scope::Work, "TOKEN"),
        "work/TOKEN"
    );
}

#[test]
fn every_stored_secret_lists_perso_before_work_then_by_name_and_one_scope_lists_its_own() {
    let keys = Keys::new();
    let db = testdb();
    let store = SecretStore::new(&db, keys.env());
    for (scope, name) in [(Scope::Work, "A"), (Scope::Perso, "Z"), (Scope::Perso, "B")] {
        store.put(scope, name, "v", T0).unwrap();
    }
    let all: Vec<_> = store
        .stored(None)
        .unwrap()
        .into_iter()
        .map(|row| (row.scope, row.name))
        .collect();
    assert_eq!(
        all,
        [
            (Scope::Perso, "B".to_owned()),
            (Scope::Perso, "Z".to_owned()),
            (Scope::Work, "A".to_owned()),
        ]
    );
    let work: Vec<_> = store
        .stored(Some(Scope::Work))
        .unwrap()
        .into_iter()
        .map(|row| row.name)
        .collect();
    assert_eq!(work, ["A"]);
}
