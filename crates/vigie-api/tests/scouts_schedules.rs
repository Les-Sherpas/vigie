//! `GET /v1/scouts` and `/v1/schedules*` (spec §3.2): the items carry exactly the keys of the `status.scouts`
//! items and of the `cron list` rows, fit the generated document, and the three schedule verbs do what `vigie cron
//! run|enable|disable` did, over the scheduler `app_with` runs (no action registered: a run records `no handler`).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::collections::BTreeSet;

use serde_json::{Value, json};
use support::{answer, assert_fits, server};
use vigie_scout::switch::enable_source;

fn keys(item: &Value) -> BTreeSet<String> {
    item.as_object().unwrap().keys().cloned().collect()
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

#[tokio::test]
async fn scouts_list_each_source_switched_on_in_the_shape_of_the_hosts_status_scouts() {
    let s = server();
    assert_eq!(s.get("/v1/scouts").await.json(), json!([]));
    let now = s.deps.now();
    enable_source(&s.deps.db(), "slack", now).unwrap();
    enable_source(&s.deps.db(), "gmail-work", now).unwrap();
    let got = s.get("/v1/scouts").await;
    assert_eq!(got.status, 200, "{}", got.text());
    let items = got.json();
    let sources: Vec<&str> = items
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["source"].as_str().unwrap())
        .collect();
    assert_eq!(sources, vec!["gmail-work", "slack"]);
    for item in items.as_array().unwrap() {
        // `swarm/status.rs`: source, next_scan, run, scan_start_ts, scan_end_ts; run: at, detail, phase.
        assert_eq!(
            keys(item),
            set(&["source", "next_scan", "run", "scan_start_ts", "scan_end_ts"])
        );
        assert_eq!(keys(&item["run"]), set(&["at", "detail", "phase"]));
        assert_eq!(item["run"]["phase"], json!("never"));
        assert!(item["next_scan"].is_string(), "{item}");
        assert_fits("ScoutItem", item);
    }
}

#[tokio::test]
async fn schedules_list_in_the_shape_of_the_hosts_cron_list_and_run_enable_disable_one() {
    let s = server();
    let now = s.deps.now();
    enable_source(&s.deps.db(), "slack", now).unwrap();
    let list = s.get("/v1/schedules").await.json();
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == json!("scout-scan:slack"))
        .unwrap()
        .clone();
    // `cron/row.rs`'s listing, with `next_run` from the schedule.
    assert_eq!(
        keys(&row),
        set(&[
            "name",
            "schedule",
            "action",
            "args",
            "enabled",
            "created",
            "updated",
            "last_run",
            "last_status",
            "next_run"
        ])
    );
    assert_eq!(
        (&row["action"], &row["args"], &row["enabled"]),
        (
            &json!("scout.scan"),
            &json!({ "source": "slack" }),
            &json!(true)
        )
    );
    assert_fits("Schedule", &row);

    let ran = s
        .post("/v1/schedules/scout-scan:slack/run", &json!({}))
        .await;
    assert_eq!(ran.status, 200, "{}", ran.text());
    assert_eq!(ran.json()["last_status"], json!("no handler"));
    assert!(ran.json()["last_run"].is_string());
    assert_fits("Schedule", &ran.json());

    let off = s
        .post("/v1/schedules/scout-scan:slack/disable", &json!({}))
        .await;
    assert_eq!(off.status, 200, "{}", off.text());
    assert_eq!(
        (&off.json()["enabled"], &off.json()["next_run"]),
        (&json!(false), &Value::Null)
    );
    let refused = s
        .post("/v1/schedules/scout-scan:slack/run", &json!({}))
        .await;
    assert_eq!(refused.status, 409, "{}", refused.text());
    let on = s
        .post("/v1/schedules/scout-scan:slack/enable", &json!({}))
        .await;
    assert_eq!(on.json()["enabled"], json!(true));
    assert!(on.json()["next_run"].is_string());

    assert_eq!(
        s.post("/v1/schedules/nope/run", &json!({})).await.status,
        404
    );
    let anonymous = answer(s.with(
        "POST",
        "/v1/schedules/scout-scan:slack/disable",
        support::SERVICE,
        None,
    ))
    .await;
    assert_eq!(anonymous.status, 400, "{}", anonymous.text());
}
