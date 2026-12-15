//! `POST /v1/import` (spec §6.1, §6.2, §3.2): the bundle streamed as a tar, the report answered, 400 for what is not
//! a bundle, 409 with the report for every refusal, and the import's trace in `GET /v1/health`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use support::reqwest;

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use support::{Answer, CLI, SERVICE, answer, serve, tokens};
use vigie_api::{ApiDeps, app};
use vigie_core::{ConfigDir, Env, FixedClock, StateDir};
use vigie_db::Db;
use vigie_testkit::seeds::{Bundle, Fixture, HOME, OTHER};

const NOW: f64 = 1_800_000_000.0 + 41.0 * 86_400.0;

struct Imports {
    base: String,
    dir: tempfile::TempDir,
    deps: Arc<ApiDeps>,
}

impl Imports {
    fn new() -> Imports {
        let dir = tempfile::tempdir().unwrap();
        let state = StateDir::at(dir.path().join("state"));
        let config = ConfigDir::at(dir.path().join("config"));
        vigie_core::state::private_dir(state.path()).unwrap();
        vigie_core::state::private_dir(config.path()).unwrap();
        let env = Env::empty()
            .with("HOME", dir.path().to_string_lossy())
            .with("VIGIE_UNDER_TEST", "1")
            .with("VIGIE_STATE_DIR", state.path().to_string_lossy())
            .with("VIGIE_CONFIG_DIR", config.path().to_string_lossy());
        let deps = Arc::new(ApiDeps {
            db: Arc::new(Mutex::new(Db::open(&state.db_file(), &env).unwrap())),
            clock: Arc::new(FixedClock::new(NOW)),
            env,
            tokens: tokens(),
        });
        let base = serve(app(Arc::clone(&deps)));
        Imports { base, dir, deps }
    }

    fn request(
        &self,
        query: &str,
        bundle: &Bundle,
        caller: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let mut request = reqwest::Client::new()
            .post(format!("{}/v1/import{query}", self.base))
            .header("authorization", format!("Bearer {SERVICE}"))
            .header("content-type", "application/x-tar")
            .body(bundle.tar());
        if let Some(caller) = caller {
            request = request.header("vigie-caller", caller);
        }
        request
    }

    async fn post(&self, query: &str, bundle: &Bundle) -> Answer {
        answer(self.request(query, bundle, Some("service"))).await
    }

    async fn get(&self, path: &str) -> Value {
        reqwest::Client::new()
            .get(format!("{}{path}", self.base))
            .header("authorization", format!("Bearer {SERVICE}"))
            .send()
            .await
            .unwrap()
            .json()
            .unwrap()
    }

    fn todos(&self) -> i64 {
        self.deps
            .db()
            .conn()
            .query_row("SELECT count(*) FROM todos", [], |r| r.get(0))
            .unwrap()
    }

    fn leftovers(&self) -> Vec<String> {
        std::fs::read_dir(self.dir.path().join("state"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| {
                n.starts_with("vigie-upload-")
                    || n.starts_with("vigie-import-")
                    || n.starts_with("vigie-dry-run-")
            })
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bundle_imports_and_the_report_counts_it_and_health_remembers_it() {
    let server = Imports::new();
    assert_eq!(server.get("/v1/health").await["imported"], Value::Null);
    let answer = server.post("", &Fixture::default().bundle()).await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    let report = answer.json();
    assert_eq!(report["ok"], true);
    assert_eq!(report["dry_run"], false);
    assert_eq!(report["workspace"], HOME);
    let todos = report["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["table"] == "todos")
        .unwrap();
    assert_eq!(todos["source"], 15);
    assert_eq!(todos["imported"], 15);
    assert_eq!(report["behaviour"].as_array().unwrap().len(), 12);
    assert!(
        report["behaviour"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["ok"] == true)
    );
    assert_eq!(server.todos(), 16);
    assert!(server.leftovers().is_empty(), "{:?}", server.leftovers());

    // the Inbox reads it through the API
    assert_eq!(server.get("/v1/todos?limit=0").await["total"], 16);

    let health = server.get("/v1/health").await;
    assert_eq!(health["imported"]["ts"], NOW);
    assert_eq!(
        health["imported"]["source_sha256"],
        report["source"]["sha256"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_answers_the_report_and_changes_nothing() {
    let server = Imports::new();
    let answer = server
        .post("?dry_run=1", &Fixture::default().bundle())
        .await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    let report = answer.json();
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["ok"], true);
    assert_eq!(server.todos(), 0);
    assert_eq!(server.get("/v1/health").await["imported"], Value::Null);
    assert!(server.leftovers().is_empty(), "{:?}", server.leftovers());
    assert!(!server.dir.path().join("config/mcp.json").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn config_only_writes_the_preflights_files_and_refuses_dry_run_or_replace_with_it() {
    let server = Imports::new();
    let bundle = Fixture::default().bundle();
    for query in ["?config_only=1&dry_run=1", "?config_only=1&replace=1"] {
        let refused = server.post(query, &bundle).await;
        assert_eq!(refused.status, 400, "{query}: {}", refused.text());
        assert!(
            refused.error().contains("config_only"),
            "{}",
            refused.text()
        );
    }
    assert!(!server.dir.path().join("config/mcp.json").exists());
    let answer = server.post("?config_only=1", &bundle).await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    let report = answer.json();
    assert_eq!(report["config_only"], true);
    assert_eq!(report["ok"], true);
    assert!(server.dir.path().join("config/mcp.json").exists());
    assert!(server.dir.path().join("state/mimic-key").exists());
    assert_eq!(server.todos(), 0);
    assert_eq!(server.get("/v1/health").await["imported"], Value::Null);
    assert_eq!(server.post("", &bundle).await.status, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_that_is_not_empty_is_409_unless_replace_and_the_backup_is_written() {
    let server = Imports::new();
    let bundle = Fixture::default().bundle();
    assert_eq!(server.post("", &bundle).await.status, 200);
    let refused = server.post("", &bundle).await;
    assert_eq!(refused.status, 409);
    let report = refused.json();
    assert_eq!(report["ok"], false);
    assert!(
        report["error"].as_str().unwrap().contains("not empty"),
        "{report}"
    );
    assert!(
        report["non_empty"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["table"] == "todos" && n["rows"] == 16)
    );
    assert_eq!(server.todos(), 16);
    assert!(!server.dir.path().join("state/vigie.db.backup").exists());

    let replaced = server.post("?replace=1", &bundle).await;
    assert_eq!(replaced.status, 200, "{}", replaced.text());
    assert_eq!(replaced.json()["replace"], true);
    assert!(server.dir.path().join("state/vigie.db.backup").exists());
    assert_eq!(server.todos(), 16);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schema_mismatch_and_another_workspaces_rows_are_409_with_what_was_found() {
    let server = Imports::new();
    let mut shaped = Fixture::default().bundle();
    shaped.edit_db(|c| {
        c.execute_batch("ALTER TABLE todos DROP COLUMN note")
            .unwrap();
    });
    let answer = server.post("", &shaped).await;
    assert_eq!(answer.status, 409);
    let report = answer.json();
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("todos.note missing"),
        "{report}"
    );
    assert_eq!(report["schema"][0]["table"], "todos");
    assert_eq!(report["schema"][0]["column"], "note");

    let mut crowded = Fixture::default().bundle();
    crowded.edit_db(|c| {
        c.execute_batch(&format!(
            "INSERT INTO scout_seen (workspace, source, msg_id, seen_ts) VALUES ('{OTHER}', 'slack', 'a', 1), ('{OTHER}', 'slack', 'b', 1)"
        ))
        .unwrap();
    });
    let answer = server.post("?dry_run=1", &crowded).await;
    assert_eq!(answer.status, 409);
    assert_eq!(
        answer.json()["workspaces"],
        json!([{"workspace": OTHER, "table": "scout_seen", "rows": 2}])
    );
    assert_eq!(server.todos(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bundle_failing_a_check_is_409_with_the_report_and_rolled_back() {
    let server = Imports::new();
    let mut bundle = Fixture::default().bundle();
    bundle.edit_expected(|v| v["reads"][3]["ids"] = json!([]));
    for query in ["", "?dry_run=1"] {
        let answer = server.post(query, &bundle).await;
        assert_eq!(answer.status, 409, "{}", answer.text());
        let report = answer.json();
        assert_eq!(report["ok"], false);
        assert!(
            report["error"]
                .as_str()
                .unwrap()
                .contains("read band-later differs in ids"),
            "{report}"
        );
        let read = report["behaviour"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["read"] == "band-later")
            .unwrap();
        assert_eq!(read["differs"], json!(["ids"]));
    }
    assert_eq!(server.todos(), 0);
    assert_eq!(server.leftovers(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_bundle_is_400_and_leaves_nothing_behind() {
    let server = Imports::new();
    for body in [b"not a tar".repeat(100), Vec::new()] {
        let response = answer(
            reqwest::Client::new()
                .post(format!("{}/v1/import", server.base))
                .header("authorization", format!("Bearer {SERVICE}"))
                .header("vigie-caller", "service")
                .body(body),
        )
        .await;
        assert_eq!(response.status, 400, "{}", response.text());
        assert_ne!(response.error(), "");
    }
    let mut sealed = Fixture::default().bundle();
    sealed.drop_entry("expected.json");
    let response = server.post("", &sealed).await;
    assert_eq!(response.status, 400);
    assert!(
        response
            .error()
            .contains("expected.json is not in the bundle")
    );
    assert!(server.leftovers().is_empty(), "{:?}", server.leftovers());
    assert_eq!(server.todos(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn who_may_import_and_what_the_query_may_say() {
    let server = Imports::new();
    let bundle = Fixture::default().bundle();
    // a session is refused (409), a missing caller is 400, the CLI token is the user
    let session = answer(server.request("", &bundle, Some("session:ann@/work/api"))).await;
    assert_eq!(session.status, 409);
    assert!(session.error().contains("only the user and the service"));
    assert_eq!(answer(server.request("", &bundle, None)).await.status, 400);
    let cli = answer(
        reqwest::Client::new()
            .post(format!("{}/v1/import?dry_run=1", server.base))
            .header("authorization", format!("Bearer {CLI}"))
            .body(bundle.tar()),
    )
    .await;
    assert_eq!(cli.status, 200, "{}", cli.text());
    assert_eq!(server.post("?replace=2", &bundle).await.status, 400);
    assert_eq!(
        server.post("?dry_run=true&replace=0", &bundle).await.status,
        200
    );
    let unauthorized = reqwest::Client::new()
        .post(format!("{}/v1/import", server.base))
        .body(bundle.tar())
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status().as_u16(), 401);
    assert_eq!(server.todos(), 0);
}

#[test]
fn the_document_lists_the_import_and_the_report_and_not_the_seed_route() {
    let doc = vigie_api::openapi::document();
    let post = &doc["paths"]["/v1/import"]["post"];
    assert_eq!(
        post["requestBody"]["content"]["application/x-tar"]["schema"]["$ref"],
        "#/components/schemas/BundleTar"
    );
    assert_eq!(
        post["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/Report"
    );
    assert_eq!(
        post["responses"]["409"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/Report"
    );
    let names: Vec<&str> = post["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["dry_run", "replace", "config_only"]);
    assert!(doc["paths"].get("/v1/test/seed").is_none());
    assert!(!vigie_api::openapi::text().contains("test/seed"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bundle_past_axums_default_body_limit_streams_in_whole() {
    let server = Imports::new();
    let mut bundle = Fixture::default().bundle();
    bundle.edit_db(|c| {
        c.execute(
            "INSERT INTO source_icons (workspace, source, mime, bytes, sha, set_ts) VALUES (?1, 'big', 'image/png', randomblob(6000000), 'x', 1)",
            [HOME],
        )
        .unwrap();
    });
    assert!(bundle.tar().len() > 6_000_000);
    let answer = server.post("?dry_run=1", &bundle).await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    let icons = answer.json()["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["table"] == "source_icons")
        .unwrap()
        .clone();
    assert_eq!(icons["imported"], 2);
}
