//! The scout allowlist, now `vigie_channels::allowlist` (its only reader): the TS allowlist test, the allowlist rows'
//! named chats, each source's own list as its MCP server answers it, and channels.json's.
//!
//! Slack's channels are read through the `slack` MCP server's `slack_list_user_channels` (`slack_chats`); the
//! allowlist's Slack matching (by id or by name) is covered below through `allowlist`. channels.json is a file here
//! (`$VIGIE_CONFIG_DIR`), where TS handed the parsed config in.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::fmt::Write as _;
use std::sync::Mutex;

use serde_json::{Map, Value, json};
use vigie_channels::allowlist::{
    Allowlist, AllowlistSource, Chat, allowlist, imessage_chats, imessage_chats_dated, slack_chats,
    whatsapp_chats,
};
use vigie_channels::channels::slack_mcp::{LIST_CHANNELS, Slack};
use vigie_channels::mcp::{McpFailure, McpFuture, McpSession};
use vigie_core::Env;
use vigie_testkit::slack::FakeSlack;

/// An MCP server answering `tool` with `pages` in turn, recording each call's arguments.
#[derive(Debug)]
struct Server {
    tool: &'static str,
    pages: Vec<Vec<Value>>,
    args: Mutex<Vec<Value>>,
}

fn server(tool: &'static str, pages: Vec<Vec<Value>>) -> Server {
    Server {
        tool,
        pages,
        args: Mutex::default(),
    }
}

impl McpSession for Server {
    fn call<'a>(
        &'a self,
        tool: &'a str,
        args: &'a Map<String, Value>,
    ) -> McpFuture<'a, Vec<Value>> {
        assert_eq!(tool, self.tool);
        let mut seen = self.args.lock().unwrap();
        seen.push(Value::Object(args.clone()));
        let page = self.pages.get(seen.len() - 1).cloned().unwrap_or_default();
        Box::pin(async move { Ok(page) })
    }
}

fn chat(id: &str, label: &str) -> Chat {
    Chat {
        id: id.to_owned(),
        label: label.to_owned(),
    }
}

#[tokio::test]
async fn whatsapp_every_page_its_cursor_passed_on_a_chat_with_no_name_reads_by_its_id() {
    let mcp = server(
        "whatsapp_chats_list",
        vec![
            vec![
                json!({ "items": [{ "id": "1@s.whatsapp.net", "name": "Mum" }], "next_cursor": "p2" }),
            ],
            vec![json!({ "items": [{ "id": "2@g.us", "name": " " }], "next_cursor": null })],
        ],
    );
    assert_eq!(
        whatsapp_chats(&mcp).await.unwrap(),
        vec![chat("1@s.whatsapp.net", "Mum"), chat("2@g.us", "2@g.us")]
    );
    assert_eq!(
        *mcp.args.lock().unwrap(),
        vec![
            json!({ "limit": 200 }),
            json!({ "cursor": "p2", "limit": 200 })
        ]
    );
}

#[tokio::test]
async fn imessage_one_chat_per_content_or_all_in_one_named_by_display_name_then_name_then_handle() {
    let mcp = server(
        "imessage_list_chats",
        vec![vec![
            json!({ "display_name": "", "id": 7, "identifier": "+33600000001", "name": null }),
            json!([{ "display_name": "Family", "id": 8, "identifier": "chat8", "name": "x" }]),
        ]],
    );
    assert_eq!(
        imessage_chats(&mcp).await.unwrap(),
        vec![chat("7", "+33600000001"), chat("8", "Family")]
    );
}

#[tokio::test]
async fn imessage_each_chat_with_its_last_message_when_the_server_gives_one() {
    let mcp = server(
        "imessage_list_chats",
        vec![vec![
            json!({ "id": 7, "identifier": "+33600000001", "last_message_at": "2026-12-05T10:00:00Z" }),
            json!({ "id": "8", "display_name": "Family" }),
        ]],
    );
    assert_eq!(
        imessage_chats_dated(&mcp).await.unwrap(),
        vec![
            (
                chat("7", "+33600000001"),
                Some("2026-12-05T10:00:00Z".to_owned())
            ),
            (chat("8", "Family"), None),
        ]
    );
    assert_eq!(*mcp.args.lock().unwrap(), vec![json!({ "limit": 1000 })]);
}

#[tokio::test]
async fn imessage_the_servers_error_is_a_failed_read_not_an_empty_list() {
    let mcp = server(
        "imessage_list_chats",
        vec![vec![
            json!({ "code": "denied", "error": "no Full Disk Access" }),
        ]],
    );
    let err = imessage_chats(&mcp).await.unwrap_err();
    assert!(err.contains("no Full Disk Access"), "{err}");
}

/// An env whose channels.json is `config`.
fn with_config(dir: &tempfile::TempDir, config: &Value) -> Env {
    std::fs::write(dir.path().join("channels.json"), config.to_string()).unwrap();
    Env::empty().with("VIGIE_CONFIG_DIR", dir.path().to_string_lossy())
}

#[test]
fn channels_jsons_chats_first_by_their_stored_label_an_unknown_one_by_its_id_the_sources_others_after()
 {
    let dir = tempfile::tempdir().unwrap();
    let env = with_config(
        &dir,
        &json!({ "whatsapp": { "chats": { "1@s.whatsapp.net": "Mum", "9@s.whatsapp.net": "" } } }),
    );
    let listed = vec![
        chat("1@s.whatsapp.net", "Mum (store)"),
        chat("3@s.whatsapp.net", "Dad"),
    ];
    assert_eq!(
        allowlist(&env, AllowlistSource::Whatsapp, Ok(listed)).unwrap(),
        Allowlist {
            available: vec![chat("3@s.whatsapp.net", "Dad")],
            error: None,
            selected: vec![
                chat("1@s.whatsapp.net", "Mum"),
                chat("9@s.whatsapp.net", "9@s.whatsapp.net"),
            ],
        }
    );
}

#[test]
fn a_source_that_cannot_be_read_still_answers_the_listed_chats_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let env = with_config(&dir, &json!({ "imessage": { "chats": { "7": "Sis" } } }));
    assert_eq!(
        allowlist(
            &env,
            AllowlistSource::Imessage,
            Err("imessage down".to_owned())
        )
        .unwrap(),
        Allowlist {
            available: vec![],
            error: Some("imessage down".to_owned()),
            selected: vec![chat("7", "Sis")],
        }
    );
}

#[test]
fn slack_an_entry_matches_its_channel_by_id_or_by_name_and_leaves_the_others_available() {
    let dir = tempfile::tempdir().unwrap();
    let env = with_config(
        &dir,
        &json!({ "slack": { "channels": ["eng-alerts", "C3", "gone"] } }),
    );
    let channels = vec![
        chat("C1", "#eng-alerts"),
        chat("C2", "#random"),
        chat("C3", "#ops"),
    ];
    assert_eq!(
        allowlist(&env, AllowlistSource::Slack, Ok(channels)).unwrap(),
        Allowlist {
            available: vec![chat("C2", "#random")],
            error: None,
            selected: vec![
                chat("eng-alerts", "#eng-alerts"),
                chat("C3", "#ops"),
                chat("gone", "gone"),
            ],
        }
    );
}

// ── Slack: the user's channels ──

/// `slack_list_user_channels` answering `channels` (each `(name, id, archived)`), with `next` as the cursor to the next
/// page.
fn channels_page(channels: &[(&str, &str, bool)], next: Option<&str>) -> Value {
    let mut text = format!("## My Channels (showing {})\n\n", channels.len());
    for (name, id, archived) in channels {
        let _ = write!(
            text,
            "### {name}\n- **ID:** {id}\n- **Type:** Public Channel\n- **Archived:** {}\n\n",
            if *archived { "Yes" } else { "No" }
        );
    }
    text.push_str("---\n");
    if let Some(cursor) = next {
        let _ = writeln!(
            text,
            "Pagination: More results available. Use cursor: \"{cursor}\""
        );
    }
    json!({ "result": text })
}

fn listing(
    reply: impl Fn(&Map<String, Value>) -> Result<Value, McpFailure> + Send + Sync + 'static,
) -> (std::sync::Arc<FakeSlack>, Slack) {
    let fake = FakeSlack::new("U0", move |tool, args| {
        assert_eq!(tool, LIST_CHANNELS);
        reply(args)
    });
    let slack = Slack::unpaced(fake.clone());
    (fake, slack)
}

#[tokio::test]
async fn slack_the_users_channels_page_after_page_without_the_archived_ones() {
    let (fake, slack) = listing(|args| {
        Ok(match args.get("cursor").and_then(Value::as_str) {
            None => channels_page(
                &[("#eng", "C1", false), ("#old", "C0", true)],
                Some("next-1"),
            ),
            Some(_) => channels_page(&[("#ops", "G3", false)], None),
        })
    });
    assert_eq!(
        slack_chats(&slack).await.unwrap(),
        [chat("C1", "#eng"), chat("G3", "#ops")]
    );
    let asked = fake.args_of(LIST_CHANNELS);
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0]["types"], "public_channel,private_channel");
    assert_eq!(asked[0]["limit"], 200);
    assert!(!asked[0].contains_key("cursor"));
    assert_eq!(asked[1]["cursor"], "next-1");
}

#[tokio::test]
async fn slack_refuses_a_channel_without_an_id() {
    let (_, slack) =
        listing(|_| Ok(json!({ "result": "## My Channels\n\n### #anon\n- **Archived:** No\n" })));
    assert_eq!(
        slack_chats(&slack).await.unwrap_err(),
        "slack_list_user_channels: #anon names no ID"
    );
}

#[tokio::test]
async fn slack_stops_at_a_thousand_channels() {
    let ids: Vec<String> = (0..999).map(|i| format!("C{i}")).collect();
    let first: Vec<(&str, &str, bool)> = ids.iter().map(|id| ("#c", id.as_str(), false)).collect();
    let first = channels_page(&first, Some("more"));
    let (fake, slack) = listing(move |args| {
        Ok(if args.contains_key("cursor") {
            channels_page(
                &[("#d", "D1", false), ("#d", "D2", false)],
                Some("still-more"),
            )
        } else {
            first.clone()
        })
    });
    let chats = slack_chats(&slack).await.unwrap();
    assert_eq!(chats.len(), 1000);
    assert_eq!(chats[999], chat("D1", "#d"));
    // The cursor past a thousand is never followed.
    assert_eq!(fake.args_of(LIST_CHANNELS).len(), 2);
}

#[tokio::test]
async fn slack_says_what_the_tool_refused_and_that_a_login_is_needed() {
    let (_, slack) = listing(|_| Err(McpFailure::Mcp("channel_not_found".to_owned())));
    assert_eq!(
        slack_chats(&slack).await.unwrap_err(),
        "slack_list_user_channels: channel_not_found"
    );
    let (_, slack) = listing(|_| {
        Err(McpFailure::Mcp(
            "MCP server slack needs a login: run `vigie mcp-auth login <server>`".to_owned(),
        ))
    });
    let said = slack_chats(&slack).await.unwrap_err();
    assert!(
        said.contains("MCP server slack needs a login: run `vigie mcp-auth login <server>`"),
        "{said}"
    );
}
