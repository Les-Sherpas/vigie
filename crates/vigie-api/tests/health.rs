//! Unauthenticated `GET /v1/health`: service status and the OMP model-selector capability.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use support::reqwest;

use serde_json::{Value, json};
use std::sync::Arc;

use support::{NOW, api};
use vigie_core::Env;
use vigie_testkit::mimic::FakeMimic;

#[tokio::test]
async fn health_answers_ok_the_version_the_clock_and_the_db() {
    let base = api();
    let response = reqwest::get(format!("{base}/v1/health")).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/json"
    );
    let mut body: Value = response.json().unwrap();
    support::assert_fits("Health", &body);
    assert_eq!(
        body.as_object_mut().unwrap().remove("omp_model_selectors"),
        Some(json!(true))
    );
    support::assert_fits("Health", &body);
    let mimic = body.as_object_mut().unwrap().remove("mimic").unwrap();
    assert!(mimic.is_string() && mimic != "ok", "{mimic}");
    assert_eq!(
        body,
        json!({"ok": true, "version": env!("CARGO_PKG_VERSION"), "now": NOW, "db": "ok", "scheduler": "running", "imported": null, "outbox": {"pending": 0, "stuck": 0, "oldest_ts": null}})
    );
}

async fn mimic_of(url: &str, key: Option<&str>) -> String {
    let dir = tempfile::TempDir::new().unwrap();
    if let Some(key) = key {
        std::fs::write(dir.path().join("mimic-key"), key).unwrap();
    }
    let mut deps = support::deps();
    let env = Env::empty()
        .with("VIGIE_UNDER_TEST", "1")
        .with("VIGIE_STATE_DIR", dir.path().to_str().unwrap())
        .with("VIGIE_CONFIG_DIR", dir.path().to_str().unwrap())
        .with("VIGIE_MIMIC_URL", url);
    Arc::get_mut(&mut deps).unwrap().env = env;
    let base = support::serve(vigie_api::app(deps));
    let body: Value = reqwest::get(format!("{base}/v1/health"))
        .await
        .unwrap()
        .json()
        .unwrap();
    body["mimic"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn health_says_whether_mimic_answers_its_key() {
    let mimic = FakeMimic::start();
    assert_eq!(mimic_of(&mimic.url, Some("the-key\n")).await, "ok");
    assert_eq!(mimic.probes(), [Some("Bearer the-key".to_owned())]);

    let refusing = FakeMimic::start();
    refusing.models_status(401);
    assert_eq!(
        mimic_of(&refusing.url, Some("the-key")).await,
        format!(
            "Mimic at {} refused its key: set the key again",
            refusing.url
        )
    );

    let silent = FakeMimic::start();
    assert!(
        mimic_of(&silent.url, None)
            .await
            .starts_with("Mimic is not set up")
    );
    assert_eq!(silent.probes().len(), 0);

    assert!(
        mimic_of("http://127.0.0.1:1", Some("k"))
            .await
            .starts_with("Mimic unreachable at http://127.0.0.1:1: ")
    );
}

#[tokio::test]
async fn another_method_on_health_is_405_in_the_error_body() {
    let base = api();
    let response = reqwest::Client::new()
        .post(format!("{base}/v1/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 405);
    assert_eq!(
        response.text(),
        "{\n  \"error\": \"POST /v1/health is not served\"\n}\n"
    );
}
