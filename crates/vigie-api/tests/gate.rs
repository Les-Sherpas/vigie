//! The token gate: 401 without one of the two tokens, the exempt routes open, the CLI token accepted and told apart.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use axum::routing::get;
use axum::{Extension, Router, middleware};
use support::{CLI, SERVICE, api, serve, tokens};
use vigie_api::{TokenKind, Tokens, gate};
use vigie_core::{Error, StateDir};

const UNAUTHORIZED: &str = "{\n  \"error\": \"missing or wrong bearer token\"\n}\n";

#[tokio::test]
async fn a_guarded_route_without_a_good_token_is_401() {
    let base = api();
    let url = format!("{base}/v1/todos");
    for authorization in [
        None,
        Some("Bearer nope".to_owned()),
        Some(format!("bearer {SERVICE}")),
        Some(format!("Bearer {SERVICE}x")),
        Some(format!("Basic {SERVICE}")),
        Some(SERVICE.to_owned()),
        Some("Bearer ".to_owned()),
    ] {
        let (status, body) = support::get(&url, authorization.as_deref()).await;
        assert_eq!(
            (status, body.as_str()),
            (401, UNAUTHORIZED),
            "{authorization:?}"
        );
    }
}

#[tokio::test]
async fn the_service_token_and_the_cli_token_pass_the_gate() {
    let base = api();
    let url = format!("{base}/v1/no-such-route");
    for token in [SERVICE, CLI] {
        let (status, body) = support::get(&url, Some(&format!("Bearer {token}"))).await;
        assert_eq!(status, 404, "{token}");
        assert_eq!(
            body,
            "{\n  \"error\": \"no route GET /v1/no-such-route\"\n}\n"
        );
    }
}

#[tokio::test]
async fn health_the_document_and_the_oauth_callback_need_no_token() {
    let base = api();
    let (status, _) = support::get(&format!("{base}/v1/health"), None).await;
    assert_eq!(status, 200);
    let (status, _) = support::get(&format!("{base}/v1/openapi.json"), None).await;
    assert_eq!(status, 200);
    // The gate lets the redirect through: the route answers 400 (no login waits for this state), not 401.
    let (status, _) =
        support::get(&format!("{base}/v1/mcp-auth/callback?code=c&state=s"), None).await;
    assert_eq!(status, 400);
    // Only the exact paths are open.
    let (status, _) = support::get(&format!("{base}/v1/health/x"), None).await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn the_gate_tells_the_cli_token_from_the_service_token() {
    async fn probe(Extension(kind): Extension<TokenKind>) -> &'static str {
        match kind {
            TokenKind::Service => "service",
            TokenKind::Cli => "cli",
        }
    }
    let router = Router::new()
        .route("/v1/probe", get(probe))
        .layer(middleware::from_fn_with_state(tokens(), gate));
    let base = serve(router);
    let url = format!("{base}/v1/probe");
    assert_eq!(
        support::get(&url, Some(&format!("Bearer {SERVICE}"))).await,
        (200, "service".to_owned())
    );
    assert_eq!(
        support::get(&url, Some(&format!("Bearer {CLI}"))).await,
        (200, "cli".to_owned())
    );
    assert_eq!(support::get(&url, None).await.0, 401);
}

#[test]
fn tokens_come_from_the_state_dir_and_a_missing_file_names_vigie_init() {
    let dir = tempfile::tempdir().unwrap();
    let state = StateDir::at(dir.path());
    match Tokens::from_state(&state) {
        Err(Error::Refused { message, .. }) => {
            assert!(
                message.ends_with("service-token.sha256 is missing: run `vigie init` first"),
                "{message}"
            );
        }
        other => panic!("{other:?}"),
    }
    std::fs::write(state.service_token_hash_file(), "not hex\n").unwrap();
    std::fs::write(state.cli_token_file(), CLI).unwrap();
    let err = Tokens::from_state(&state).unwrap_err();
    assert!(err.message().contains("is not a SHA-256 in hex"), "{err}");
    std::fs::write(
        state.service_token_hash_file(),
        format!("{}\n", vigie_core::digest::sha256_hex(SERVICE.as_bytes())),
    )
    .unwrap();
    let read = Tokens::from_state(&state).unwrap();
    assert_eq!(
        read.check(Some(&format!("Bearer {SERVICE}"))),
        Some(TokenKind::Service)
    );
    assert_eq!(
        read.check(Some(&format!("Bearer {CLI}"))),
        Some(TokenKind::Cli)
    );
    assert_eq!(read.check(Some("Bearer other")), None);
    assert_eq!(read.check(None), None);
    assert_eq!(format!("{read:?}"), "Tokens { .. }");
}
