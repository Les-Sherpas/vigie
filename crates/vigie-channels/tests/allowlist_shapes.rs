//! The allowlist's readers against sources that answer wrongly, `read_chats` through the servers `mcp.json` names,
//! and a `channels.json` that is missing or broken.

#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

mod support;

use serde_json::{Value, json};
use support::{env_in, write_mcp_json};
use vigie_channels::allowlist::{
    AllowlistSource, Chat, allowlist, imessage_chats, read_chats, source_name, source_of,
    whatsapp_chats,
};
use vigie_channels::mcp::McpOpener as _;
use vigie_core::Env;
use vigie_testkit::fake_mcp::{FakeMcp, FakeMcpServer, ToolAnswer};

fn chat(id: &str, label: &str) -> Chat {
    Chat {
        id: id.to_owned(),
        label: label.to_owned(),
    }
}

#[test]
fn a_source_is_named_by_its_path_segment_and_back() {
    for name in ["whatsapp", "imessage", "slack"] {
        assert_eq!(source_name(source_of(name).unwrap()), name);
    }
    assert_eq!(source_of("Slack"), None);
    assert_eq!(source_of(""), None);
}

async fn whatsapp_error(answer: Value) -> String {
    let fake = FakeMcp::default();
    fake.answer("whatsapp_chats_list", vec![answer]);
    let session = fake.open("whatsapp").await.unwrap();
    whatsapp_chats(session.as_ref()).await.unwrap_err()
}

#[tokio::test]
async fn whatsapp_names_the_field_of_an_item_the_server_got_wrong() {
    assert_eq!(
        whatsapp_error(json!("down")).await,
        "whatsapp_chats_list: expected an object"
    );
    assert_eq!(
        whatsapp_error(json!({"items": "x"})).await,
        "items: expected array"
    );
    assert_eq!(
        whatsapp_error(json!({"items": [1]})).await,
        "items: expected object"
    );
    assert_eq!(
        whatsapp_error(json!({"items": [{"name": "n"}]})).await,
        "items: id: expected string"
    );
    assert_eq!(
        whatsapp_error(json!({"items": [{"id": "a", "name": 3}]})).await,
        "name: expected string"
    );
}

#[tokio::test]
async fn whatsapp_a_server_that_fails_is_the_reads_error_and_a_page_without_items_is_empty() {
    let fake = FakeMcp::default();
    fake.fail("whatsapp_chats_list", "not paired");
    let session = fake.open("whatsapp").await.unwrap();
    assert_eq!(
        whatsapp_chats(session.as_ref()).await.unwrap_err(),
        "not paired"
    );
    fake.answer("whatsapp_chats_list", vec![json!({"items": null})]);
    assert_eq!(
        whatsapp_chats(session.as_ref()).await.unwrap(),
        Vec::<Chat>::new()
    );
}

#[tokio::test]
async fn imessage_a_numeric_id_reads_as_its_text_and_other_ids_are_refused() {
    let fake = FakeMcp::default();
    fake.answer(
        "imessage_list_chats",
        vec![json!([{"id": 42, "identifier": "+3361"}, {"id": "c1", "display_name": "  "}])],
    );
    let session = fake.open("imessage").await.unwrap();
    assert_eq!(
        imessage_chats(session.as_ref()).await.unwrap(),
        [chat("42", "+3361"), chat("c1", "c1")]
    );
    fake.answer("imessage_list_chats", vec![json!({"id": true})]);
    assert_eq!(
        imessage_chats(session.as_ref()).await.unwrap_err(),
        "id: expected number or string"
    );
    fake.answer("imessage_list_chats", vec![json!([5])]);
    assert_eq!(
        imessage_chats(session.as_ref()).await.unwrap_err(),
        "expected object"
    );
    fake.fail("imessage_list_chats", "no access to chat.db");
    assert_eq!(
        imessage_chats(session.as_ref()).await.unwrap_err(),
        "no access to chat.db"
    );
}

#[tokio::test]
async fn read_chats_asks_the_server_mcp_json_names_and_says_when_it_names_none() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeMcpServer::start(|tool, args| {
        assert_eq!(tool, "whatsapp_chats_list");
        assert_eq!(args["limit"], 200);
        ToolAnswer::Texts(vec![
            json!({"items": [{"id": "g1", "name": "Family"}]}).to_string(),
        ])
    });
    write_mcp_json(
        dir.path(),
        &json!({"mcpServers": {"whatsapp": {"url": server.url}}}),
    );
    let env = env_in(dir.path());
    assert_eq!(
        read_chats(env.clone(), AllowlistSource::Whatsapp)
            .await
            .unwrap(),
        [chat("g1", "Family")]
    );
    let missing = read_chats(env, AllowlistSource::Imessage)
        .await
        .unwrap_err();
    assert!(
        missing.starts_with("no 'imessage' server with a url in "),
        "{missing}"
    );
}

#[tokio::test]
async fn read_chats_lists_slack_channels_through_the_slack_server_of_mcp_json() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeMcpServer::start(|tool, args| {
        assert_eq!(tool, "slack_list_user_channels");
        assert_eq!(args["types"], "public_channel,private_channel");
        ToolAnswer::Texts(vec![
            json!({"result": "## My Channels\n\n### #general\n- **ID:** C15\n- **Archived:** No\n"})
                .to_string(),
        ])
    });
    let env = env_in(dir.path());
    write_mcp_json(
        dir.path(),
        &json!({"mcpServers": {"whatsapp": {"url": server.url}}}),
    );
    let missing = read_chats(env.clone(), AllowlistSource::Slack)
        .await
        .unwrap_err();
    assert!(
        missing.starts_with("no 'slack' server with a url in "),
        "{missing}"
    );
    write_mcp_json(
        dir.path(),
        &json!({"mcpServers": {"slack": {"url": server.url}}}),
    );
    assert_eq!(
        read_chats(env, AllowlistSource::Slack).await.unwrap(),
        [chat("C15", "#general")]
    );
}

#[test]
fn without_a_channels_json_every_chat_of_the_source_is_available_and_none_selected() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::empty().with("VIGIE_CONFIG_DIR", dir.path().to_string_lossy());
    let got = allowlist(&env, AllowlistSource::Whatsapp, Ok(vec![chat("a", "A")])).unwrap();
    assert_eq!(
        (got.available, got.selected),
        (vec![chat("a", "A")], vec![])
    );
    assert_eq!(got.error, None);
}

#[test]
fn a_channels_json_that_is_not_json_is_refused_naming_why() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("channels.json"), "{ nope").unwrap();
    let env = Env::empty().with("VIGIE_CONFIG_DIR", dir.path().to_string_lossy());
    let Err(refused) = allowlist(&env, AllowlistSource::Slack, Ok(Vec::new())) else {
        panic!("a broken channels.json was read");
    };
    assert!(
        refused
            .message()
            .starts_with("channels.json can't be read ("),
        "{}",
        refused.message()
    );
}
