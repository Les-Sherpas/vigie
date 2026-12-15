//! The API's router run in-process (no socket), over a fresh in-memory db, with known tokens.
#![allow(clippy::unwrap_used, clippy::expect_used, dead_code)]

use std::sync::{Arc, Mutex};

pub mod reqwest;

use vigie_api::{ApiDeps, Shared, Tokens, app};
use vigie_core::digest::sha256;
use vigie_core::{Env, FixedClock};
use vigie_db::testdb;

pub const SERVICE: &str = "service-token";
pub const CLI: &str = "cli-token-of-user";
pub const NOW: f64 = 1_800_000_000.5;

pub fn tokens() -> Arc<Tokens> {
    Arc::new(Tokens::new(
        sha256(SERVICE.as_bytes()),
        sha256(CLI.as_bytes()),
    ))
}

pub fn deps() -> Shared {
    Arc::new(ApiDeps {
        db: Arc::new(Mutex::new(testdb())),
        clock: Arc::new(FixedClock::new(NOW)),
        env: Env::empty().with("VIGIE_UNDER_TEST", "1"),
        tokens: tokens(),
    })
}

/// `router` mounted for the `reqwest` shim, its base URL.
pub fn serve(router: axum::Router) -> String {
    reqwest::mount(router)
}

/// The whole API, served.
pub fn api() -> String {
    serve(app(deps()))
}

/// A GET with an optional `Authorization` header: its status and body.
pub async fn get(url: &str, authorization: Option<&str>) -> (u16, String) {
    let client = reqwest::Client::new();
    let mut request = client.get(url);
    if let Some(value) = authorization {
        request = request.header("authorization", value);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.text())
}

/// A served API and the deps it runs over, to seed and read the db beside the HTTP calls.
pub struct Server {
    pub base: String,
    pub deps: Shared,
}

/// The whole API over a fresh db, served.
pub fn server() -> Server {
    server_with(vigie_api::settings::Providers::default())
}

/// [`server`] with these settings providers.
pub fn server_with(providers: vigie_api::settings::Providers) -> Server {
    let deps = deps();
    let base = serve(vigie_api::app_with(Arc::clone(&deps), providers));
    Server { base, deps }
}

/// [`server`] over this environment.
pub fn server_in(env: Env) -> Server {
    let deps = Arc::new(ApiDeps {
        db: Arc::new(Mutex::new(testdb())),
        clock: Arc::new(FixedClock::new(NOW)),
        env,
        tokens: tokens(),
    });
    let base = serve(app(Arc::clone(&deps)));
    Server { base, deps }
}

/// What an answer was.
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub headers: axum::http::HeaderMap,
    pub bytes: Vec<u8>,
}

impl Answer {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.bytes).unwrap_or_else(|e| panic!("{e}: {}", self.text()))
    }

    /// The `error` of a failure's body.
    pub fn error(&self) -> String {
        self.json()["error"].as_str().unwrap_or_default().to_owned()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

impl Server {
    /// A request as The integrator's service token sends it, as `user`.
    pub fn request(&self, method: &str, path: &str) -> reqwest::RequestBuilder {
        self.with(method, path, SERVICE, Some("user"))
    }

    /// A request with this token and `Vigie-Caller` (none: no header).
    pub fn with(
        &self,
        method: &str,
        path: &str,
        token: &str,
        caller: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut request = reqwest::Client::new()
            .request(method, format!("{}{path}", self.base))
            .header("authorization", format!("Bearer {token}"));
        if let Some(caller) = caller {
            request = request.header("vigie-caller", caller);
        }
        request
    }

    pub async fn get(&self, path: &str) -> Answer {
        answer(self.request("GET", path)).await
    }

    pub async fn post(&self, path: &str, body: &serde_json::Value) -> Answer {
        answer(self.request("POST", path).json(body)).await
    }

    pub async fn put(&self, path: &str, body: &serde_json::Value) -> Answer {
        answer(self.request("PUT", path).json(body)).await
    }

    pub async fn delete(&self, path: &str) -> Answer {
        answer(self.request("DELETE", path)).await
    }

    /// A todo written straight into the store.
    pub fn todo(&self, text: &str) -> vigie_store::store::Todo {
        vigie_testkit::seeds::add(&self.deps.db(), text, NOW)
    }
}

pub async fn answer(request: reqwest::RequestBuilder) -> Answer {
    let response = request.send().await.unwrap();
    Answer {
        status: response.status().as_u16(),
        headers: response.headers().clone(),
        bytes: response.bytes(),
    }
}

/// `value` against the schema `name` of the generated document: the failures it names, none when it fits.
pub fn misfits(name: &str, value: &serde_json::Value) -> Vec<String> {
    let doc = vigie_api::openapi::document();
    let schema = serde_json::json!({
        "$ref": format!("#/components/schemas/{name}"),
        "components": doc["components"],
    });
    let validator = jsonschema::validator_for(&schema).unwrap();
    validator
        .iter_errors(value)
        .map(|e| format!("{e} at {}", e.instance_path()))
        .collect()
}

/// Every misfit of an answer's JSON against the schema `name`, as one failing assert.
pub fn assert_fits(name: &str, value: &serde_json::Value) {
    let misfits = misfits(name, value);
    assert!(misfits.is_empty(), "{name}: {misfits:#?}\n{value:#}");
}
