//! The live clients of `reply-draft` and `reply-decide` (`reply_deps`, `live`): every MCP server (Slack's included)
//! opened once per run from `config/mcp.json`, and what a broken config does. The servers are served in-process.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::sync::{Arc, Mutex};

use serde_json::json;
use support::{StepClock, state};
use vigie_actions::live::ActionDeps;
use vigie_actions::reply_deps::{LiveDeps, live_deps};
use vigie_actions::reply_fetch::{Line, read_conversation};
use vigie_actions::reply_send::{SendResult, SendTarget, send};
use vigie_channels::channels::slack_mcp::{READ_THREAD, SEND};
use vigie_channels::exec::FakeExec;
use vigie_core::{Clock, Error, StateDir};
use vigie_model::ModelClient;
use vigie_store::store::TodoSource;
use vigie_testkit::channels::Keys;
use vigie_testkit::fake_mcp::{FakeMcpServer, ToolAnswer};
use vigie_testkit::slack::thread_answer;

const T0: f64 = 1_800_000_000.0;

struct World {
    keys: Keys,
    _mimic_dir: tempfile::TempDir,
    deps: LiveDeps,
}

fn world() -> World {
    let keys = Keys::new();
    let (mimic_dir, mimic_state) = state();
    let clock: Arc<dyn Clock> = Arc::new(StepClock::at(T0));
    let mimic = ModelClient::new(keys.env(), "http://mimic.fake", mimic_state, clock).unwrap();
    let deps = live_deps(keys.env(), Arc::new(FakeExec::new()), mimic).unwrap();
    World {
        keys,
        _mimic_dir: mimic_dir,
        deps,
    }
}

fn write_mcp_json(world: &World, servers: &serde_json::Value) {
    std::fs::write(
        world.keys.config_dir().join("mcp.json"),
        json!({ "mcpServers": servers }).to_string(),
    )
    .unwrap();
}

fn cited() -> TodoSource {
    TodoSource {
        channel: "slack".to_owned(),
        msg_id: "C1:100.2".to_owned(),
        permalink: None,
        sender: Some("Claire".to_owned()),
        msg_ts: Some(T0 - 60.0),
        chat: None,
    }
}

#[tokio::test]
async fn a_slack_reply_reads_and_posts_through_the_slack_server_of_mcp_json() {
    let world = world();
    let server = FakeMcpServer::start(|tool, _| {
        let answer = if tool == READ_THREAD {
            thread_answer(&[
                ("100.1", "U1", "Marie", "ça marche ?"),
                ("100.2", "U2", "Claire", "oui"),
            ])
        } else {
            json!({"message_context": {"message_ts": "100.3"}})
        };
        ToolAnswer::Texts(vec![answer.to_string()])
    });
    write_mcp_json(&world, &json!({"slack": {"url": server.url}}));

    let read = read_conversation(&cited(), None, &world.deps.draft.fetch)
        .await
        .unwrap();
    assert_eq!(
        read.lines,
        [
            Line {
                sender: "Marie".to_owned(),
                text: "ça marche ?".to_owned()
            },
            Line {
                sender: "Claire".to_owned(),
                text: "oui".to_owned()
            },
        ]
    );
    let target = SendTarget {
        source: &cited(),
        chat: None,
        conversation: Some(&read),
        read_error: None,
    };
    assert_eq!(
        send(&target, "super", &world.deps.decide.send)
            .await
            .unwrap(),
        SendResult::Sent("C1:100.3".to_owned())
    );
    let calls: Vec<(String, serde_json::Value)> = server
        .seen()
        .iter()
        .filter(|s| s.body["method"] == "tools/call")
        .map(|s| {
            (
                s.body["params"]["name"].as_str().unwrap().to_owned(),
                s.body["params"]["arguments"].clone(),
            )
        })
        .collect();
    assert_eq!(
        calls,
        [
            (
                READ_THREAD.to_owned(),
                json!({"channel_id": "C1", "message_ts": "100.2", "limit": 100, "response_format": "detailed"})
            ),
            (
                SEND.to_owned(),
                json!({"channel_id": "C1", "message": "super", "thread_ts": "100.2"})
            ),
        ]
    );
    let initializes = server
        .seen()
        .iter()
        .filter(|s| s.body["method"] == "initialize")
        .count();
    assert_eq!(initializes, 1, "the read and the send share one session");
}

#[tokio::test]
async fn a_slack_reply_without_a_slack_entry_in_mcp_json_names_the_missing_server() {
    let world = world();
    write_mcp_json(&world, &json!({}));
    let err = read_conversation(&cited(), None, &world.deps.draft.fetch)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Internal(_)), "{err:?}");
    assert!(
        err.message()
            .starts_with("no 'slack' server with a url in "),
        "{}",
        err.message()
    );
}

#[tokio::test]
async fn a_slack_reply_before_the_login_is_refused_with_the_login_command() {
    let world = world();
    let server = FakeMcpServer::start(|_, _| ToolAnswer::Texts(vec!["\"ok\"".to_owned()]));
    write_mcp_json(&world, &json!({"slack": {"url": server.url, "oauth": {}}}));
    let err = read_conversation(&cited(), None, &world.deps.draft.fetch)
        .await
        .unwrap_err();
    assert_eq!(
        err.message(),
        "MCP server slack needs a login: run `vigie mcp-auth login <server>`"
    );
    assert!(
        server.seen().is_empty(),
        "no request goes out without a login"
    );
}

#[tokio::test]
async fn each_mcp_server_is_initialized_once_per_run_however_often_it_is_opened() {
    let world = world();
    let server = FakeMcpServer::start(|_, _| ToolAnswer::Texts(vec!["\"ok\"".to_owned()]));
    std::fs::write(
        world.keys.config_dir().join("mcp.json"),
        json!({"mcpServers": {"whatsapp": {"url": server.url}}}).to_string(),
    )
    .unwrap();
    let mcp = &world.deps.draft.fetch.mcp;
    let first = mcp.open("whatsapp").await.unwrap();
    let second = world.deps.decide.send.mcp.open("whatsapp").await.unwrap();
    first.call("t", &serde_json::Map::new()).await.unwrap();
    second.call("t", &serde_json::Map::new()).await.unwrap();
    let initializes = server
        .seen()
        .iter()
        .filter(|s| s.body["method"] == "initialize")
        .count();
    assert_eq!(initializes, 1);
    let Err(failure) = mcp.open("imessage").await else {
        panic!("opened a server mcp.json lacks");
    };
    assert!(
        failure
            .message()
            .starts_with("no 'imessage' server with a url in "),
        "{}",
        failure.message()
    );
}

#[test]
fn the_actions_clients_are_built_per_call_and_a_broken_channels_json_refuses_them() {
    let keys = Keys::new();
    let (_mimic_dir, mimic_state) = state();
    let clock: Arc<dyn Clock> = Arc::new(StepClock::at(T0));
    let mimic = ModelClient::new(
        keys.env(),
        "http://mimic.fake",
        StateDir::at(mimic_state.path()),
        clock.clone(),
    )
    .unwrap();
    let db = Arc::new(Mutex::new(keys.state_db()));
    let deps = ActionDeps::live(
        db,
        keys.env(),
        clock,
        mimic,
        Arc::new(FakeExec::new()),
        vigie_actions::followup_order::OrderTasks::default(),
    );
    deps.clients().unwrap();
    std::fs::write(keys.config_dir().join("channels.json"), "{ nope").unwrap();
    let err = deps.clients().unwrap_err();
    assert!(err.message().contains("is malformed"), "{}", err.message());
}
