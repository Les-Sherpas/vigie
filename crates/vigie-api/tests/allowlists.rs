//! `GET /v1/allowlists/{source}`: the chats `channels.json` lists, named, and the ones their source holds besides, the
//! source read through its MCP server (here a loopback one).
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
use support::{CLI, NOW, serve, tokens};
use vigie_api::{ApiDeps, app};
use vigie_core::FixedClock;
use vigie_db::testdb;
use vigie_testkit::channels::Keys;
use vigie_testkit::fake_mcp::{FakeMcpServer, ToolAnswer};

struct World {
    base: String,
    keys: Keys,
    whatsapp: FakeMcpServer,
}

fn world() -> World {
    let whatsapp = FakeMcpServer::start(|tool, _| match tool {
        "whatsapp_chats_list" => ToolAnswer::Texts(vec![
            json!({"items": [
                {"id": "1@s.whatsapp.net", "name": "Mum (store)"},
                {"id": "3@s.whatsapp.net", "name": "Dad"},
            ], "next_cursor": null})
            .to_string(),
        ]),
        _ => ToolAnswer::Refused("no such tool".to_owned()),
    });
    let keys = Keys::new();
    std::fs::write(
        keys.config_dir().join("mcp.json"),
        json!({"mcpServers": {"whatsapp": {"type": "http", "url": whatsapp.url, "headers": {"X-Key": "k"}}}})
            .to_string(),
    )
    .unwrap();
    std::fs::write(
        keys.config_dir().join("channels.json"),
        json!({
            "whatsapp": {"chats": {"1@s.whatsapp.net": "Mum", "9@s.whatsapp.net": ""}},
            "imessage": {"chats": {"7": "Sis"}},
            "slack": {"channels": ["eng-alerts"]},
        })
        .to_string(),
    )
    .unwrap();
    let deps = Arc::new(ApiDeps {
        db: Arc::new(Mutex::new(testdb())),
        clock: Arc::new(FixedClock::new(NOW)),
        env: keys.env().clone(),
        tokens: tokens(),
    });
    let base = serve(app(deps));
    World {
        base,
        keys,
        whatsapp,
    }
}

async fn allowlist(w: &World, source: &str) -> (u16, Value) {
    let answer = reqwest::Client::new()
        .get(format!("{}/v1/allowlists/{source}", w.base))
        .bearer_auth(CLI)
        .send()
        .await
        .unwrap();
    (answer.status().as_u16(), answer.json().unwrap())
}

#[tokio::test]
async fn whatsapp_lists_the_stored_chats_first_by_their_label_and_the_sources_others_after() {
    let w = world();
    let (status, body) = allowlist(&w, "whatsapp").await;
    assert_eq!(status, 200);
    assert_eq!(
        body,
        json!({
            "available": [{"id": "3@s.whatsapp.net", "label": "Dad"}],
            "error": null,
            "selected": [
                {"id": "1@s.whatsapp.net", "label": "Mum"},
                {"id": "9@s.whatsapp.net", "label": "9@s.whatsapp.net"},
            ],
        })
    );
    assert_eq!(
        w.whatsapp.seen()[2].body["params"]["name"],
        "whatsapp_chats_list"
    );
}

#[test]
fn the_answer_always_carries_error_null_when_the_source_read() {
    let doc = vigie_api::openapi::document();
    let required = doc["components"]["schemas"]["AllowlistBody"]["required"]
        .as_array()
        .unwrap();
    assert!(required.contains(&json!("error")), "{required:?}");
    assert_ne!(
        support::misfits("AllowlistBody", &json!({"available": [], "selected": []})),
        Vec::<String>::new()
    );
    support::assert_fits(
        "AllowlistBody",
        &json!({"available": [], "error": null, "selected": []}),
    );
}

#[tokio::test]
async fn a_source_that_cannot_be_read_still_answers_the_listed_chats_and_says_why() {
    let w = world();
    // No imessage server in mcp.json.
    let (status, body) = allowlist(&w, "imessage").await;
    assert_eq!(status, 200);
    assert_eq!(body["selected"], json!([{"id": "7", "label": "Sis"}]));
    assert_eq!(body["available"], json!([]));
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("no 'imessage' server"),
        "{body}"
    );

    // No slack server in mcp.json.
    let (status, body) = allowlist(&w, "slack").await;
    assert_eq!(status, 200);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("no 'slack' server"),
        "{body}"
    );
    assert_eq!(
        body["selected"],
        json!([{"id": "eng-alerts", "label": "eng-alerts"}])
    );
}

/// Adds a `slack` entry to the world's mcp.json.
fn add_slack(w: &World, entry: &Value) {
    let path = w.keys.config_dir().join("mcp.json");
    let mut file: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    file["mcpServers"]["slack"] = entry.clone();
    std::fs::write(path, file.to_string()).unwrap();
}

const SLACK_PAGE_1: &str = "## My Channels (showing 2, more results available)\n\n### #eng-alerts\n- **ID:** C1\n- **Type:** Public Channel\n- **Archived:** No\n\n### #old\n- **ID:** C3\n- **Archived:** Yes\n\n---\nPagination: More results available. Use cursor: \"P2\"\n";
const SLACK_PAGE_2: &str = "## My Channels\n\n### #random\n- **ID:** C2\n- **Archived:** No\n\n### #private\n- **ID:** G1\n- **Archived:** No\n";

fn slack_server() -> FakeMcpServer {
    FakeMcpServer::start(|tool, args| match tool {
        "slack_list_user_channels" => {
            let page = if args.get("cursor").is_some() {
                SLACK_PAGE_2
            } else {
                SLACK_PAGE_1
            };
            ToolAnswer::Texts(vec![json!({"result": page}).to_string()])
        }
        _ => ToolAnswer::Refused("no such tool".to_owned()),
    })
}

#[tokio::test]
async fn slack_lists_the_users_channels_by_hash_name_and_leaves_archived_ones_out() {
    let w = world();
    let slack = slack_server();
    add_slack(&w, &json!({"url": slack.url}));
    std::fs::write(
        w.keys.config_dir().join("channels.json"),
        json!({"slack": {"channels": ["eng-alerts", "C2", "G9"]}}).to_string(),
    )
    .unwrap();
    let (status, body) = allowlist(&w, "slack").await;
    assert_eq!(status, 200);
    assert_eq!(
        body,
        json!({
            "available": [{"id": "G1", "label": "#private"}],
            "error": null,
            "selected": [
                {"id": "eng-alerts", "label": "#eng-alerts"},
                {"id": "C2", "label": "#random"},
                {"id": "G9", "label": "G9"},
            ],
        })
    );
    let asked: Vec<Value> = slack
        .seen()
        .iter()
        .filter(|s| s.body["method"] == "tools/call")
        .map(|s| s.body["params"].clone())
        .collect();
    assert_eq!(
        asked,
        [
            json!({"name": "slack_list_user_channels", "arguments": {"types": "public_channel,private_channel", "limit": 200}}),
            json!({"name": "slack_list_user_channels", "arguments": {"types": "public_channel,private_channel", "limit": 200, "cursor": "P2"}}),
        ]
    );
}

#[tokio::test]
async fn slack_before_its_login_says_to_log_in_and_still_lists_the_selected_channels() {
    let w = world();
    let slack = slack_server();
    add_slack(&w, &json!({"url": slack.url, "oauth": {}}));
    let (status, body) = allowlist(&w, "slack").await;
    assert_eq!(status, 200);
    assert_eq!(
        body["error"],
        "MCP server slack needs a login: run `vigie mcp-auth login <server>`"
    );
    assert_eq!(body["available"], json!([]));
    assert_eq!(
        body["selected"],
        json!([{"id": "eng-alerts", "label": "eng-alerts"}])
    );
    assert!(slack.seen().is_empty());
}

#[tokio::test]
async fn a_slack_tool_refusal_is_the_sources_error() {
    let w = world();
    let slack =
        FakeMcpServer::start(|_, _| ToolAnswer::Refused("missing_scope: channels:read".to_owned()));
    add_slack(&w, &json!({"url": slack.url}));
    let (status, body) = allowlist(&w, "slack").await;
    assert_eq!(status, 200);
    assert_eq!(
        body["error"],
        "slack_list_user_channels: missing_scope: channels:read"
    );
    assert_eq!(body["available"], json!([]));
}

#[tokio::test]
async fn an_unknown_source_is_404_an_unreadable_channels_json_409_and_no_token_401() {
    let w = world();
    let (status, body) = allowlist(&w, "telegram").await;
    assert_eq!(status, 404);
    assert!(body["error"].as_str().unwrap().contains("telegram"));

    std::fs::write(w.keys.config_dir().join("channels.json"), "{").unwrap();
    let (status, body) = allowlist(&w, "whatsapp").await;
    assert_eq!(status, 409);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("channels.json can't be read"),
        "{body}"
    );

    let anonymous = reqwest::get(format!("{}/v1/allowlists/whatsapp", w.base))
        .await
        .unwrap();
    assert_eq!(anonymous.status().as_u16(), 401);
}
