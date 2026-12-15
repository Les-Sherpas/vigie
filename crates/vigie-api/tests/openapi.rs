//! The `OpenAPI` document: `GET /v1/openapi.json` serves it, every operation needs the bearer token unless it says
//! otherwise. `VIGIE_OPENAPI_OUT=<file>` writes it there (`just openapi`, the release's asset).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use support::reqwest;

use serde_json::{Value, json};
use support::api;
use vigie_api::openapi::{document, text};
use vigie_core::Env;

#[test]
fn the_document_frames_the_routes_with_the_bearer_token() {
    let doc = document();
    assert!(doc["openapi"].as_str().unwrap().starts_with("3.1"), "{doc}");
    assert_eq!(doc["info"]["title"], "vigied API");
    assert_eq!(doc["info"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        doc["components"]["securitySchemes"]["bearer"],
        json!({"type": "http", "scheme": "bearer"})
    );
    assert_eq!(doc["security"], json!([{"bearer": []}]));
    let health = &doc["paths"]["/v1/health"]["get"];
    assert_eq!(health["security"], json!([{}]));
    assert!(health.get("operationId").is_none());
    assert_eq!(
        health["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/Health"
    );
    assert_eq!(
        doc["components"]["schemas"]["Problem"]["properties"]["error"]["type"],
        "string"
    );
    assert!(text().ends_with("}\n"));
    if let Some(out) = Env::process().get("VIGIE_OPENAPI_OUT") {
        std::fs::write(out, text()).unwrap();
    }
}

#[tokio::test]
async fn the_route_serves_the_document() {
    let base = api();
    let response = reqwest::get(format!("{base}/v1/openapi.json"))
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/json"
    );
    let body = response.text();
    assert_eq!(body, text());
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(&parsed, document());
}
