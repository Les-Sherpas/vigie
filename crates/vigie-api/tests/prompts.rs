//! The three prompts Vigie ships and their overrides (`/v1/prompts/{id}`, spec §3.2).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use serde_json::json;
use support::{SERVICE, answer, assert_fits, server};
use vigie_core::digest::sha256_hex;
use vigie_store::prompts::{DEFS, TEXT_MAX, find};

const IDS: [&str; 3] = ["reply-draft", "scout-scan", "calendar-order"];

async fn put_text(api: &support::Server, id: &str, text: &str) -> support::Answer {
    answer(
        api.request("PUT", &format!("/v1/prompts/{id}"))
            .header("content-type", "text/plain")
            .body(text.to_owned()),
    )
    .await
}

#[tokio::test]
async fn each_of_the_three_shows_its_default_text_and_the_hash_of_it() {
    let api = server();
    assert_eq!(DEFS.iter().map(|d| d.id).collect::<Vec<_>>(), IDS);
    for id in IDS {
        let res = api.get(&format!("/v1/prompts/{id}")).await;
        assert_eq!(res.status, 200, "{id}: {}", res.text());
        assert_fits("PromptText", &res.json());
        let default = find(id).unwrap().default;
        assert!(!default.trim().is_empty(), "{id}");
        assert_eq!(
            res.json(),
            json!({"id": id, "text": default, "default_sha": sha256_hex(default.as_bytes()), "overridden": false})
        );
    }
}

#[tokio::test]
async fn an_override_runs_in_place_of_the_default_until_deleted() {
    let api = server();
    let default = find("scout-scan").unwrap().default;
    let mine = format!("{default}\nShort. Dry.");
    let put = put_text(&api, "scout-scan", &mine).await;
    assert_eq!(put.status, 200, "{}", put.text());
    assert_eq!(put.json()["text"], mine);
    assert_eq!(put.json()["overridden"], true);
    let default_sha = put.json()["default_sha"].clone();
    assert_eq!(api.get("/v1/prompts/scout-scan").await.json()["text"], mine);
    assert_eq!(
        vigie_store::prompts::effective(&api.deps.db(), "scout-scan").unwrap(),
        mine
    );
    let reverted = api.delete("/v1/prompts/scout-scan").await;
    assert_eq!(reverted.status, 200);
    assert_eq!(reverted.json()["overridden"], false);
    assert_eq!(reverted.json()["text"], default);
    assert_eq!(reverted.json()["default_sha"], default_sha);
    // Nothing to revert is no error; the default's own text is no override.
    assert_eq!(api.delete("/v1/prompts/scout-scan").await.status, 200);
    let same = put_text(&api, "scout-scan", default).await;
    assert_eq!(same.json()["overridden"], false);
}

#[tokio::test]
async fn a_template_keeps_its_required_placeholders_and_reads_only_names_that_exist() {
    let api = server();
    let scan = find("scout-scan").unwrap().default;
    let dropped = scan.replace("{{ MESSAGES }}", "(nothing)");
    assert_ne!(dropped, scan, "the default reads {{ MESSAGES }}");
    let res = put_text(&api, "scout-scan", &dropped).await;
    assert_eq!(res.status, 409);
    assert!(
        res.error().contains("must keep {{ MESSAGES }}"),
        "{}",
        res.error()
    );
    let unknown = format!("{scan}\n{{{{ NOTHING_FILLS_THIS }}}}");
    let res = put_text(&api, "scout-scan", &unknown).await;
    assert_eq!(res.status, 409);
    assert!(
        res.error().contains("does not render") && res.error().contains("NOTHING_FILLS_THIS"),
        "{}",
        res.error()
    );
    // Read only in a branch the check's render does not take, it is refused all the same.
    let hidden = format!("{scan}\n{{% if false %}}{{{{ NOTHING_FILLS_THIS }}}}{{% endif %}}");
    let res = put_text(&api, "scout-scan", &hidden).await;
    assert_eq!(res.status, 409);
    assert!(
        res.error()
            .contains("{{ NOTHING_FILLS_THIS }}, which nothing fills in"),
        "{}",
        res.error()
    );
    let res = put_text(&api, "scout-scan", "  \n").await;
    assert_eq!(res.status, 409);
    assert!(res.error().contains("cannot be empty"), "{}", res.error());
    let edited = put_text(&api, "scout-scan", &format!("{scan}\nOne more rule.")).await;
    assert_eq!(edited.status, 200, "{}", edited.text());
    assert_eq!(
        api.get("/v1/prompts/scout-scan").await.json()["overridden"],
        true
    );
}

#[tokio::test]
async fn an_unknown_prompt_is_404_on_every_verb_and_a_text_over_its_length_is_413() {
    let api = server();
    for res in [
        api.get("/v1/prompts/footprint-rank").await,
        api.get("/v1/prompts/voice").await,
        put_text(&api, "common", "x").await,
        api.delete("/v1/prompts/watcher-state").await,
    ] {
        assert_eq!(res.status, 404, "{}", res.text());
        assert!(
            res.error()
                .contains("the prompts are reply-draft, scout-scan"),
            "{}",
            res.error()
        );
    }
    let scan = find("scout-scan").unwrap().default;
    let long = format!("{scan}{}", "a".repeat(TEXT_MAX - scan.len()));
    assert_eq!(put_text(&api, "scout-scan", &long).await.status, 200);
    let res = put_text(&api, "scout-scan", &format!("{long}a")).await;
    assert_eq!(res.status, 413);
    assert_eq!(
        res.error(),
        format!("the body is larger than {TEXT_MAX} bytes")
    );
    let bad = answer(
        api.request("PUT", "/v1/prompts/scout-scan")
            .body(vec![0xff, 0xfe]),
    )
    .await;
    assert_eq!(bad.status, 400);
    assert_eq!(bad.error(), "the prompt text is not UTF-8");
}

#[tokio::test]
async fn a_write_names_its_caller() {
    let api = server();
    let res = answer(
        api.with("PUT", "/v1/prompts/scout-scan", SERVICE, None)
            .body("x"),
    )
    .await;
    assert_eq!(res.status, 400);
    let res = answer(api.with("DELETE", "/v1/prompts/scout-scan", SERVICE, None)).await;
    assert_eq!(res.status, 400);
    let read = answer(api.with("GET", "/v1/prompts/scout-scan", SERVICE, None)).await;
    assert_eq!(read.status, 200);
}
