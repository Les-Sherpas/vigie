//! OMP Responses through an in-process gateway, without sockets, subprocesses or provider credentials.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use serde_json::{Value, json};
use vigie_core::{Env, StateDir, SystemClock};
use vigie_model::{DRAFT_TIMEOUT, ModelClient, Target};
use vigie_testkit::mimic::{FakeMimic, Turn};
use vigie_testkit::omp::FakeOmp;

fn client(socket: &str, state: &StateDir) -> ModelClient {
    let env = Env::empty()
        .with("VIGIE_UNDER_TEST", "1")
        .with("VIGIE_OMP_SOCKET", socket);
    ModelClient::new(&env, "", state.clone(), Arc::new(SystemClock)).unwrap()
}

#[tokio::test]
async fn responses_text_is_joined_and_parsed_as_json_without_handing_out_tools() {
    let omp = FakeOmp::start();
    let dir = tempfile::tempdir().unwrap();
    let client = client(&omp.socket, &StateDir::at(dir.path()));
    for model in [
        "openai-codex/gpt-6.1-terra",
        "openai/gpt-5:minimal",
        "openrouter/provider/model:literal",
    ] {
        omp.push(json!({"status": "completed", "output": [
            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "not the answer"}]},
            {"type": "message", "content": [
                {"type": "output_text", "text": "```json\n{\"draft\":"},
                {"type": "output_text", "text": "\"Confirmed\"}\n```"},
            ]},
        ]}));
        let target = Target::parse("replies.model", model).unwrap();
        assert_eq!(
            client
                .json(&target, "Draft a reply.", 2_000, DRAFT_TIMEOUT)
                .await
                .unwrap(),
            json!({"draft": "Confirmed"}),
        );
        assert_eq!(
            omp.requests().last(),
            Some(&json!({
                "model": model,
                "input": [{"role": "user", "content": "Draft a reply."}],
                "max_output_tokens": 2000,
            }))
        );
    }
}

#[tokio::test]
async fn responses_reject_truncation_refusals_and_unsolicited_tools_instead_of_accepting_partial_json()
 {
    let omp = FakeOmp::start();
    let dir = tempfile::tempdir().unwrap();
    let client = client(&omp.socket, &StateDir::at(dir.path()));
    let target = Target::parse("scout.model", "openai-codex/gpt-6.1-terra:high").unwrap();
    let cases: [(Value, &str); 7] = [
        (
            json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "output": []}),
            "ran out of tokens",
        ),
        (
            json!({"status": "incomplete", "incomplete_details": {"reason": "content_filter"}}),
            "content_filter",
        ),
        (
            json!({"status": "failed", "error": {"message": "provider rejected this request"}}),
            "provider rejected this request",
        ),
        (json!({"status": "queued"}), "status queued"),
        (json!({"status": "completed"}), "no output"),
        (
            json!({"status": "completed", "output": [{"type": "message", "content": [
                {"type": "output_text", "text": "{\"partial\":true}"},
                {"type": "refusal", "refusal": "cannot complete"},
            ]}]}),
            "refused to answer",
        ),
        (
            json!({"status": "completed", "output": [
                {"type": "function_call", "name": "manage_event", "call_id": "unexpected", "arguments": "{}"},
            ]}),
            "when none was offered",
        ),
    ];
    for (response, expected) in cases {
        omp.push(response);
        let err = client
            .json(&target, "p", 2_000, DRAFT_TIMEOUT)
            .await
            .unwrap_err();
        assert!(err.message().contains(expected), "{err:?}");
    }
}

#[tokio::test]
async fn an_unavailable_exact_model_is_reported_without_falling_back_to_configured_mimic() {
    let mimic = FakeMimic::start();
    mimic.push(Turn::Text("Fallback must not be used".to_owned()));
    let omp = FakeOmp::start();
    omp.push_status(
        404,
        json!({"error": {"message": "No available model matches that effort"}}),
    );
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("mimic-key"), "test-key").unwrap();
    let env = Env::empty()
        .with("VIGIE_UNDER_TEST", "1")
        .with("VIGIE_OMP_SOCKET", &omp.socket);
    let client = ModelClient::new(
        &env,
        &mimic.url,
        StateDir::at(dir.path()),
        Arc::new(SystemClock),
    )
    .unwrap();
    let target = Target::parse("scout.model", "openai-codex/gpt-6.1-terra:persistent").unwrap();
    let err = client
        .text(&target, "p", 2_000, DRAFT_TIMEOUT)
        .await
        .unwrap_err();
    assert!(
        err.message()
            .contains("No available model matches that effort"),
        "{err:?}"
    );
    assert!(mimic.requests().is_empty());
    assert_eq!(
        omp.requests()
            .first()
            .and_then(|r| r.get("model")?.as_str()),
        Some("openai-codex/gpt-6.1-terra:persistent")
    );

    let target = Target::parse("scout.model", "mimic/auto:low").unwrap();
    assert_eq!(
        client
            .text(&target, "p", 2_000, DRAFT_TIMEOUT)
            .await
            .unwrap(),
        "Fallback must not be used"
    );
    assert_eq!(
        mimic
            .requests()
            .first()
            .and_then(|r| r.body.get("output_config")),
        Some(&json!({"effort":"low"}))
    );
    assert_eq!(omp.requests().len(), 1);
}
