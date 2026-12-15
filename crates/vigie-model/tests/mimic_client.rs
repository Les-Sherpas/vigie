//! The Mimic client against the fake Mimic: the request, the retry schedule, fail-fast 4xx, the deadline, the failures'
//! texts, and `Target`'s mapping of a model ref.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use support::{KEY, StepClock, client, state};
use tempfile::TempDir;
use vigie_core::{StateDir, SystemClock};
use vigie_model::{DRAFT_MAX_TOKENS, DRAFT_TIMEOUT, Target};
use vigie_testkit::mimic::{FakeMimic, Turn};

const ANSWER: &str = "{\"ok\": true}";

fn target(model: &str) -> Target {
    Target::parse("replies.model", model).unwrap()
}

fn setup() -> (FakeMimic, TempDir, StateDir, Arc<StepClock>) {
    let mimic = FakeMimic::start();
    let (dir, state) = state();
    (mimic, dir, state, Arc::new(StepClock::default()))
}

#[tokio::test]
async fn mimic_auto_and_a_level_map_to_the_right_body_and_headers() {
    let (mimic, _dir, state, clock) = setup();
    mimic
        .push(Turn::Text(ANSWER.into()))
        .push(Turn::Text(ANSWER.into()));
    let client = client(&mimic.url, &state, clock);
    let answer = client
        .text(
            &target("mimic/auto"),
            "prompt",
            DRAFT_MAX_TOKENS,
            DRAFT_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(answer, ANSWER);
    client
        .json(
            &target("mimic/claude-sonnet-5-5:low"),
            "prompt",
            2_000,
            DRAFT_TIMEOUT,
        )
        .await
        .unwrap();
    let seen = mimic.requests();
    assert_eq!(
        seen[0].body,
        json!({
            "model": "auto",
            "max_tokens": 8000,
            "messages": [{"role": "user", "content": "prompt"}],
        })
    );
    assert_eq!(
        seen[1].body,
        json!({
            "model": "claude-sonnet-5-5",
            "max_tokens": 2000,
            "messages": [{"role": "user", "content": "prompt"}],
            "output_config": {"effort": "low"},
        })
    );
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some(&*format!("Bearer {KEY}"))
    );
    assert_eq!(seen[0].anthropic_version.as_deref(), Some("2023-06-01"));
    assert_eq!(seen[0].content_type.as_deref(), Some("application/json"));
}

#[test]
fn a_ref_of_another_provider_or_level_is_refused_naming_the_setting() {
    for other in ["openai/gpt-5", "anthropic/claude-sonnet-5-5:low", "auto"] {
        let err = Target::parse("scout.model", other).unwrap_err();
        assert!(err.message().starts_with("scout.model is "), "{err:?}");
        assert!(err.message().contains("only mimic/ models"), "{err:?}");
    }
    let err = Target::parse("scout.model", "mimic/claude-haiku-5-5:minimal").unwrap_err();
    assert!(
        err.message().contains("low, medium, high, xhigh, max"),
        "{err:?}"
    );
    assert!(Target::parse("scout.model", "mimic/").is_err());
    assert_eq!(
        Target::parse("scout.model", "mimic/auto-eco:xhigh").unwrap(),
        Target {
            model: "auto-eco".to_owned(),
            effort: Some("xhigh".to_owned())
        }
    );
}

#[tokio::test]
async fn a_transport_error_and_every_retryable_status_are_retried_after_2_s_then_8_s() {
    for first in [
        Turn::Reset,
        Turn::error(429, "rate_limit_error", "slow down"),
        Turn::error(500, "api_error", "boom"),
        Turn::error(502, "api_error", "bad gateway"),
        Turn::error(503, "api_error", "down"),
        Turn::error(529, "overloaded_error", "busy"),
    ] {
        let (mimic, _dir, state, clock) = setup();
        mimic
            .push(first.clone())
            .push(Turn::error(503, "api_error", "still down"))
            .push(Turn::Text(ANSWER.into()));
        let answered = client(&mimic.url, &state, clock.clone())
            .text(&target("mimic/auto"), "p", 10, Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(answered, ANSWER, "{first:?}");
        assert_eq!(mimic.requests().len(), 3, "{first:?}");
        assert_eq!(
            clock.sleeps(),
            [Duration::from_secs(2), Duration::from_secs(8)],
            "{first:?}"
        );
    }
}

#[tokio::test]
async fn three_failed_attempts_report_mimics_last_answer() {
    let (mimic, _dir, state, clock) = setup();
    for _ in 0..3 {
        mimic.push(Turn::error(529, "overloaded_error", "Overloaded"));
    }
    let err = client(&mimic.url, &state, clock)
        .text(&target("mimic/auto"), "p", 10, Duration::from_secs(60))
        .await
        .unwrap_err();
    assert_eq!(
        err.message(),
        format!(
            "Mimic at {} answered 529 overloaded_error: Overloaded",
            mimic.url
        )
    );
    assert_eq!(err.exit_code(), 2);
    assert_eq!(mimic.requests().len(), 3);
}

#[tokio::test]
async fn retry_after_replaces_the_schedule_when_the_deadline_allows_it() {
    let (mimic, _dir, state, clock) = setup();
    mimic
        .push(Turn::error(429, "rate_limit_error", "wait").retry_after("5"))
        .push(Turn::Text(ANSWER.into()));
    client(&mimic.url, &state, clock.clone())
        .text(&target("mimic/auto"), "p", 10, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(clock.sleeps(), [Duration::from_secs(5)]);

    let (mimic, _dir, state, clock) = setup();
    mimic.push(Turn::error(429, "rate_limit_error", "wait").retry_after("60"));
    let err = client(&mimic.url, &state, clock.clone())
        .text(&target("mimic/auto"), "p", 10, Duration::from_secs(30))
        .await
        .unwrap_err();
    assert!(
        err.message().contains("429 rate_limit_error: wait"),
        "{err:?}"
    );
    assert_eq!(mimic.requests().len(), 1);
    assert_eq!(clock.sleeps().len(), 0);
}

#[tokio::test]
async fn a_retry_that_would_pass_the_deadline_is_not_made() {
    let (mimic, _dir, state, clock) = setup();
    mimic
        .push(Turn::error(503, "api_error", "down"))
        .push(Turn::error(503, "api_error", "down"))
        .push(Turn::Text(ANSWER.into()));
    let err = client(&mimic.url, &state, clock.clone())
        .text(&target("mimic/auto"), "p", 10, Duration::from_secs(9))
        .await
        .unwrap_err();
    assert!(err.message().contains("503 api_error: down"), "{err:?}");
    assert_eq!(mimic.requests().len(), 2);
    assert_eq!(clock.sleeps(), [Duration::from_secs(2)]);
}

#[tokio::test]
async fn any_other_4xx_fails_at_once() {
    for (status, text) in [
        (400, "answered 400 invalid_request_error: bad body"),
        (404, "answered 404 not_found_error: no such model"),
    ] {
        let (mimic, _dir, state, clock) = setup();
        let kind = if status == 400 {
            "invalid_request_error"
        } else {
            "not_found_error"
        };
        let message = if status == 400 {
            "bad body"
        } else {
            "no such model"
        };
        mimic.push(Turn::error(status, kind, message));
        let err = client(&mimic.url, &state, clock.clone())
            .text(&target("mimic/auto"), "p", 10, Duration::from_secs(60))
            .await
            .unwrap_err();
        assert_eq!(err.message(), format!("Mimic at {} {text}", mimic.url));
        assert_eq!(mimic.requests().len(), 1);
        assert_eq!(clock.sleeps().len(), 0);
    }
    let (mimic, _dir, state, clock) = setup();
    mimic.push(Turn::error(
        401,
        "authentication_error",
        "invalid x-api-key",
    ));
    let err = client(&mimic.url, &state, clock)
        .text(&target("mimic/auto"), "p", 10, Duration::from_secs(60))
        .await
        .unwrap_err();
    assert_eq!(
        err.message(),
        format!("Mimic at {} refused its key: set the key again", mimic.url)
    );
    assert_eq!(mimic.requests().len(), 1);
}

#[tokio::test]
async fn max_tokens_and_refusal_are_failures_naming_the_stop_reason() {
    let (mimic, _dir, state, clock) = setup();
    mimic
        .push(Turn::Stop {
            reason: "max_tokens".into(),
            text: "{\"par".into(),
        })
        .push(Turn::Stop {
            reason: "refusal".into(),
            text: String::new(),
        });
    let client = client(&mimic.url, &state, clock);
    let ran_out = client
        .text(&target("mimic/auto"), "p", 2_000, Duration::from_secs(60))
        .await
        .unwrap_err();
    assert_eq!(
        ran_out.message(),
        "Mimic's model ran out of tokens (max_tokens 2000)"
    );
    let refused = client
        .json(&target("mimic/auto"), "p", 2_000, Duration::from_secs(60))
        .await
        .unwrap_err();
    assert_eq!(
        refused.message(),
        "Mimic's model refused to answer (stop_reason refusal)"
    );
}

#[tokio::test]
async fn an_answer_that_is_not_json_is_a_model_failure() {
    let (mimic, _dir, state, clock) = setup();
    mimic.push(Turn::Text("Sure, here you go.".into()));
    let err = client(&mimic.url, &state, clock)
        .json(&target("mimic/auto"), "p", 2_000, Duration::from_secs(60))
        .await
        .unwrap_err();
    assert!(
        err.message().starts_with("the model did not answer JSON ("),
        "{err:?}"
    );
    assert_eq!(err.exit_code(), 2);
}

#[tokio::test]
async fn no_key_is_mimic_is_not_set_up_and_a_dead_address_is_unreachable() {
    let dir = TempDir::new().unwrap();
    let state = StateDir::at(dir.path());
    let err = client("http://127.0.0.1:1", &state, Arc::new(SystemClock))
        .text(&target("mimic/auto"), "p", 10, Duration::from_secs(5))
        .await
        .unwrap_err();
    assert!(err.message().starts_with("Mimic is not set up"), "{err:?}");
    assert!(err.message().contains("mimic.key"), "{err:?}");

    let (_dir, state) = state_with_key();
    let clock = Arc::new(StepClock::default());
    let err = client("http://127.0.0.1:1", &state, clock.clone())
        .text(&target("mimic/auto"), "p", 10, Duration::from_secs(60))
        .await
        .unwrap_err();
    assert!(
        err.message()
            .starts_with("Mimic unreachable at http://127.0.0.1:1: "),
        "{err:?}"
    );
    assert_eq!(
        clock.sleeps(),
        [Duration::from_secs(2), Duration::from_secs(8)]
    );
}

fn state_with_key() -> (TempDir, StateDir) {
    state()
}

#[tokio::test]
async fn a_reply_slower_than_the_deadline_is_unreachable_not_a_hang() {
    let mimic = FakeMimic::start();
    let (_dir, state) = state();
    mimic.push(Turn::After(
        Duration::from_secs(5),
        Box::new(Turn::Text(ANSWER.into())),
    ));
    let err = client(&mimic.url, &state, Arc::new(SystemClock))
        .text(&target("mimic/auto"), "p", 10, Duration::from_millis(300))
        .await
        .unwrap_err();
    assert!(
        err.message().starts_with("Mimic unreachable at "),
        "{err:?}"
    );
}
