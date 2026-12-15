//! `/v1/mcp-auth/*` over a `config/mcp.json` of servers answered in-process: the status list, a logout and what it
//! forgets, the redirect page, and the refusals of a body or a server that does not fit.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use support::{Server, serve};
use vigie_api::{ApiDeps, app};
use vigie_channels::mcp_auth::{AuthRecord, AuthStore};
use vigie_core::http::{HostFuture, HostRequest, InProcessHost, RawReply};
use vigie_core::{Env, FixedClock};
use vigie_db::testdb;

struct Answers(u16);

impl InProcessHost for Answers {
    fn handle(&self, _: HostRequest) -> HostFuture {
        Box::pin(std::future::ready(Ok(RawReply {
            status: self.0,
            headers: Vec::new(),
            body: String::new(),
        })))
    }
}

struct World {
    dir: tempfile::TempDir,
    server: Server,
}

fn world(mcp_json: impl FnOnce(&dyn Fn(u16) -> String) -> Value) -> World {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::empty()
        .with("HOME", dir.path().to_string_lossy())
        .with("VIGIE_UNDER_TEST", "1")
        .with(
            "VIGIE_STATE_DIR",
            dir.path().join("state").to_string_lossy(),
        )
        .with(
            "VIGIE_CONFIG_DIR",
            dir.path().join("config").to_string_lossy(),
        );
    let host = |status: u16| {
        format!(
            "{}/mcp",
            vigie_testkit::mount_unique("api-mcp", Arc::new(Answers(status)))
        )
    };
    std::fs::create_dir_all(dir.path().join("config")).unwrap();
    std::fs::write(
        dir.path().join("config").join("mcp.json"),
        mcp_json(&host).to_string(),
    )
    .unwrap();
    let deps = Arc::new(ApiDeps {
        db: Arc::new(Mutex::new(testdb())),
        clock: Arc::new(FixedClock::new(support::NOW)),
        env,
        tokens: support::tokens(),
    });
    let base = serve(app(Arc::clone(&deps)));
    World {
        dir,
        server: Server { base, deps },
    }
}

#[tokio::test]
async fn the_servers_list_gives_each_http_server_in_mcp_jsons_order_with_where_it_stands() {
    let world = world(|host| {
        json!({"mcpServers": {
            "up": {"url": host(200)},
            "stdio": {"command": "npx"},
            "needs": {"url": host(401)},
            "down": {"url": host(502)},
        }})
    });
    let answer = world.server.get("/v1/mcp-auth/servers").await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    assert_eq!(
        answer.json(),
        json!([
            {"server": "up", "status": "ok"},
            {"server": "needs", "status": "login needed"},
            {"server": "down", "status": "unreachable", "detail": "HTTP 502"},
        ])
    );
    support::assert_fits("McpServerStatus", &answer.json()[0]);
}

#[tokio::test]
async fn a_logout_and_a_login_refuse_a_body_that_is_not_a_server_name() {
    let world = world(|host| json!({"mcpServers": {"s": {"url": host(200)}}}));
    for path in ["/v1/mcp-auth/login", "/v1/mcp-auth/logout"] {
        for body in [json!({}), json!({"server": 3}), json!([])] {
            let answer = world.server.post(path, &body).await;
            assert_eq!(answer.status, 400, "{path} {body}");
            assert!(
                answer
                    .error()
                    .starts_with("the body is not {\"server\": <name>}: "),
                "{}",
                answer.text()
            );
        }
    }
}

#[tokio::test]
async fn a_login_or_logout_of_a_server_mcp_json_does_not_hold_is_a_404_naming_it() {
    let world = world(|host| json!({"mcpServers": {"s": {"url": host(200)}}}));
    for path in ["/v1/mcp-auth/login", "/v1/mcp-auth/logout"] {
        let answer = world.server.post(path, &json!({"server": "nope"})).await;
        assert_eq!(answer.status, 404, "{path}");
        assert_eq!(answer.error(), "mcp.json has no HTTP server named \"nope\"");
    }
}

#[tokio::test]
async fn a_logout_forgets_the_login_and_answers_where_the_server_stands_now() {
    let world = world(|host| {
        json!({"mcpServers": {
            "a": {"url": host(401)},
            "b": {"url": host(200)},
        }})
    });
    let store = AuthStore::of(&world.dir.path().join("state"));
    let record = |access: &str| AuthRecord {
        access: access.to_owned(),
        ..AuthRecord::default()
    };

    let config: Value = serde_json::from_str(
        &std::fs::read_to_string(world.dir.path().join("config").join("mcp.json")).unwrap(),
    )
    .unwrap();
    let url_of = |name: &str| {
        config["mcpServers"][name]["url"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    store
        .update(|records| {
            records.insert(url_of("a"), record("ta"));
            records.insert(url_of("b"), record("tb"));
        })
        .unwrap();
    let answer = world
        .server
        .post("/v1/mcp-auth/logout", &json!({"server": "a"}))
        .await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    assert_eq!(
        answer.json(),
        json!([{"server": "a", "status": "login needed"}])
    );
    let left = store.read().unwrap();
    assert!(!left.contains_key(&url_of("a")));
    assert!(left.contains_key(&url_of("b")));
}

#[tokio::test]
async fn the_callback_answers_an_html_page_naming_why_a_redirect_finished_nothing() {
    let world = world(|host| json!({"mcpServers": {"s": {"url": host(200)}}}));
    let answer = world.server.get("/v1/mcp-auth/callback").await;
    assert_eq!(answer.status, 400);
    assert_eq!(
        answer.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert!(
        answer
            .text()
            .contains("<p>The login failed: the redirect carries no state</p>"),
        "{}",
        answer.text()
    );

    let answer = world
        .server
        .get("/v1/mcp-auth/callback?state=gone&code=c")
        .await;
    assert_eq!(answer.status, 400);
    assert!(
        answer.text().contains(
            "The login failed: no login waits for this redirect: start it again with `vigie mcp-auth login &lt;server&gt;`"
        ),
        "{}",
        answer.text()
    );
}
