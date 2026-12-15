//! How `delivery.webhook` and `VIGIE_WEBHOOK_URL` become a channel: no url is no channel, a url needs the key, and the
//! configured retries reach the channel.
#![allow(clippy::unwrap_used)]

use serde_json::json;
use vigie_core::Env;
use vigie_hooks::webhook::Webhook;

const KEY: &str = "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f";

fn env_in(dir: &tempfile::TempDir) -> Env {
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
}

fn write_config(dir: &tempfile::TempDir, config: &serde_json::Value) {
    let path = dir.path().join("config");
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join("vigie.json"), config.to_string()).unwrap();
}

fn write_key(dir: &tempfile::TempDir) {
    let path = dir.path().join("state");
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join("webhook-key"), KEY).unwrap();
}

#[test]
fn no_url_is_no_channel_and_no_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(Webhook::from_env(&env_in(&dir)).unwrap().is_none());
    write_config(&dir, &json!({"delivery": {"webhook": {"url": "  "}}}));
    assert!(Webhook::from_env(&env_in(&dir)).unwrap().is_none());
}

#[test]
fn the_configured_retries_reach_the_channel() {
    let dir = tempfile::tempdir().unwrap();
    write_key(&dir);
    write_config(
        &dir,
        &json!({"delivery": {"webhook": {"url": "http://hook-config.fake/", "retries": 7}}}),
    );
    let webhook = Webhook::from_env(&env_in(&dir)).unwrap().unwrap();
    assert_eq!(webhook.retries, 7);
}

#[test]
fn the_url_env_var_enables_the_channel_and_a_missing_key_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let env = env_in(&dir).with("VIGIE_WEBHOOK_URL", "http://hook-env.fake/");
    let err = Webhook::from_env(&env).unwrap_err();
    assert!(
        err.message()
            .ends_with("webhook-key is missing: run `vigie init` first"),
        "{}",
        err.message()
    );
    write_key(&dir);
    assert!(Webhook::from_env(&env).unwrap().is_some());
}

#[test]
fn a_config_that_is_not_json_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config");
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join("vigie.json"), "{nope").unwrap();
    assert!(Webhook::from_env(&env_in(&dir)).is_err());
}
