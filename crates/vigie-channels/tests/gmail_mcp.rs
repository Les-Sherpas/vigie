//! Gmail through an MCP session (`channels::gmail_mcp`): the arguments a search and a read send, and the errors a
//! reply of the wrong shape gives.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use serde_json::json;
use vigie_channels::channels::gmail_mcp::{Listed, Mail, gmail_server, read, search};
use vigie_channels::mcp::McpOpener as _;
use vigie_testkit::fake_mcp::FakeMcp;

#[test]
fn the_work_account_is_google_workspace_and_every_other_is_google_perso() {
    assert_eq!(gmail_server("work"), "google-workspace");
    assert_eq!(gmail_server("perso"), "google-perso");
    assert_eq!(gmail_server("anything"), "google-perso");
}

#[tokio::test]
async fn a_search_sends_its_query_page_size_and_token_only_when_it_has_one() {
    let fake = FakeMcp::default();
    fake.search(
        "from:a",
        json!("1. Message ID: m1\n   Thread ID: t1\npage_token='nx'"),
    );
    let session = fake.open("google-perso").await.unwrap();
    let page = search(session.as_ref(), "from:a", 25, None).await.unwrap();
    assert_eq!(
        page.messages,
        [Listed {
            id: "m1".to_owned(),
            thread_id: Some("t1".to_owned())
        }]
    );
    assert_eq!(page.next.as_deref(), Some("nx"));
    search(session.as_ref(), "from:a", 25, Some("tok"))
        .await
        .unwrap();
    assert_eq!(
        fake.args_of("search_gmail_messages"),
        [
            json!({"query": "from:a", "page_size": 25}),
            json!({"query": "from:a", "page_size": 25, "page_token": "tok"}),
        ]
    );
}

#[tokio::test]
async fn a_search_answered_with_something_but_text_or_failing_is_an_internal_error_naming_the_tool()
{
    let fake = FakeMcp::default();
    fake.search("q", json!({"not": "text"}));
    let session = fake.open("s").await.unwrap();
    let err = search(session.as_ref(), "q", 10, None).await.unwrap_err();
    assert_eq!(
        err.message(),
        "search_gmail_messages: the answer is not a text"
    );

    let fake = FakeMcp::default();
    fake.unreachable("search_gmail_messages", "quota exceeded");
    let session = fake.open("s").await.unwrap();
    let err = search(session.as_ref(), "q", 10, None).await.unwrap_err();
    assert_eq!(err.message(), "quota exceeded");
}

#[tokio::test]
async fn reading_no_ids_asks_nothing_and_reading_some_asks_for_full_text_bodies() {
    let fake = FakeMcp::default();
    let session = fake.open("s").await.unwrap();
    assert_eq!(
        read(session.as_ref(), &[]).await.unwrap(),
        Vec::<Mail>::new()
    );
    assert_eq!(fake.calls(), Vec::new());

    fake.answer(
        "get_gmail_messages_content_batch",
        vec![json!(
            "Retrieved 1 messages:\n\nMessage ID: a\nSubject: Hi\nWeb Link: x\n\n--- BODY ---\nhello\n"
        )],
    );
    let ids = vec!["a".to_owned()];
    let mails = read(session.as_ref(), &ids).await.unwrap();
    assert_eq!(mails[0].header("subject"), Some("Hi"));
    assert_eq!(mails[0].body.as_deref(), Some("hello"));
    assert_eq!(
        fake.args_of("get_gmail_messages_content_batch"),
        [json!({"message_ids": ["a"], "format": "full", "body_format": "text"})]
    );
}

#[tokio::test]
async fn a_batch_that_misses_its_count_or_a_block_fails_the_read_naming_the_message() {
    let fake = FakeMcp::default();
    let session = fake.open("s").await.unwrap();
    let ids = vec!["a".to_owned(), "b".to_owned()];

    fake.answer(
        "get_gmail_messages_content_batch",
        vec![json!("Message ID: a\n")],
    );
    assert_eq!(
        read(session.as_ref(), &ids).await.unwrap_err().message(),
        "get_gmail_messages_content_batch: the answer does not open with its count"
    );

    fake.answer(
        "get_gmail_messages_content_batch",
        vec![json!(
            "Retrieved 2 messages:\n\nMessage ID: a\nSubject: s\n"
        )],
    );
    assert_eq!(
        read(session.as_ref(), &ids).await.unwrap_err().message(),
        "get_gmail_messages_content_batch: no block for message b"
    );

    fake.answer(
        "get_gmail_messages_content_batch",
        vec![json!("Retrieved 2 messages:\n\nMessage ID: z\n")],
    );
    assert_eq!(
        read(session.as_ref(), &ids).await.unwrap_err().message(),
        "get_gmail_messages_content_batch: no block for message a"
    );
}

#[tokio::test]
async fn a_message_the_server_could_not_read_fails_the_whole_read() {
    let fake = FakeMcp::default();
    fake.answer(
        "get_gmail_messages_content_batch",
        vec![json!(
            "Retrieved 2 messages:\n\nMessage ID: a\nSubject: s\n\n---\n\n⚠️ Message b: not found"
        )],
    );
    let session = fake.open("s").await.unwrap();
    let ids = vec!["a".to_owned(), "b".to_owned()];
    assert_eq!(
        read(session.as_ref(), &ids).await.unwrap_err().message(),
        "get_gmail_messages_content_batch: ⚠️ Message b: not found"
    );
}
