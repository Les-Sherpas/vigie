//! `GET /v1/verbs` and `POST /v1/verb` (spec §3.2): the leaves `vigie` serves, pinned; the runner's answers for a verb
//! it does not have, a usage error, a refusal and a help text. `VIGIE_VERBS_OUT=<file>` writes the listing there
//! (`just verbs`, the release's `verbs.json`).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use serde_json::{Value, json};
use support::{CLI, SERVICE, Server, answer, server};
use vigie_core::Env;

/// Every leaf, in the tree's order, with the class of who may run it.
const LEAVES: [(&str, &str); 27] = [
    ("todo add", "main"),
    ("todo list", "any"),
    ("todo postpone", "user"),
    ("todo set-title", "user"),
    ("todo set-state", "user"),
    ("todo undo", "user"),
    ("todo reply-draft", "user"),
    ("todo reply-decide", "user"),
    ("todo followups", "user"),
    ("todo followup-draft", "user"),
    ("todo followup-send", "user"),
    ("todo followup-accept", "user"),
    ("todo followup-lookup", "user"),
    ("todo followup-apply", "user"),
    ("todo followup-dismiss", "user"),
    ("todo resolve-chats", "user"),
    ("todo set-level", "any"),
    ("todo reset", "user"),
    ("scout enable", "main"),
    ("scout disable", "main"),
    ("scout sources", "main"),
    ("scout add", "main"),
    ("scout remove", "main"),
    ("scout show", "main"),
    ("scout prefilter-report", "main"),
    ("notify", "main"),
    ("notify-sync", "local"),
];

async fn verb(s: &Server, caller: &str, argv: &[&str]) -> support::Answer {
    answer(
        s.with("POST", "/v1/verb", SERVICE, Some(caller))
            .json(&json!({ "argv": argv })),
    )
    .await
}

#[tokio::test]
async fn the_listing_names_exactly_the_leaves_with_their_options_help_and_access() {
    let s = server();
    let listed = s.get("/v1/verbs").await;
    assert_eq!(listed.status, 200, "{}", listed.text());
    let body = listed.json();
    let rows = body.as_array().unwrap();
    let seen: Vec<(&str, &str)> = rows
        .iter()
        .map(|r| (r["path"].as_str().unwrap(), r["access"].as_str().unwrap()))
        .collect();
    assert_eq!(seen, LEAVES);
    for row in rows {
        let mut keys: Vec<&str> = row
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["access", "help", "options", "path"]);
        assert_ne!(row["help"], "");
        for option in row["options"].as_array().unwrap() {
            let mut keys: Vec<&str> = option
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(keys, ["choices", "flag", "help", "key", "kind", "required"]);
        }
    }
    let add = rows.iter().find(|r| r["path"] == "todo add").unwrap();
    let flags: Vec<(&str, &str, bool)> = add["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| {
            (
                o["flag"].as_str().unwrap(),
                o["kind"].as_str().unwrap(),
                o["required"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        flags,
        [
            ("--title", "string", true),
            ("--text", "string", true),
            ("--from", "strings", false),
            ("--source", "string", false),
        ]
    );
    assert_eq!(
        add["options"][3]["choices"],
        json!([
            "gmail-work",
            "gmail-perso",
            "slack",
            "whatsapp",
            "imessage",
            "panel"
        ])
    );
    for gone in ["scout adopt", "todo link", "todo unlink"] {
        assert!(rows.iter().all(|r| r["path"] != gone), "{gone}");
    }
    if let Some(out) = Env::process().get("VIGIE_VERBS_OUT") {
        let text = serde_json::to_string_pretty(&body).unwrap();
        std::fs::write(out, format!("{text}\n")).unwrap();
    }
}

#[tokio::test]
async fn a_verb_the_tree_does_not_have_is_a_400_naming_the_listing() {
    let s = server();
    for argv in [
        vec!["nope"],
        vec!["todo", "link", "--id", "B", "--slug", "m1"],
        vec!["todo", "unlink", "--id", "B", "--slug", "m1"],
        vec!["scout", "adopt", "--source", "slack"],
        vec!["todo", "frobnicate"],
    ] {
        let reply = verb(&s, "user", &argv).await;
        assert_eq!(reply.status, 400, "{argv:?}: {}", reply.text());
        assert!(reply.error().contains("GET /v1/verbs"), "{}", reply.text());
    }
}

#[tokio::test]
async fn a_usage_error_is_exit_2_on_stderr_and_help_is_exit_0_on_stdout() {
    let s = server();
    let usage = verb(&s, "user", &["todo", "set-title", "--id", "B"])
        .await
        .json();
    assert_eq!(usage["code"], 2);
    assert_eq!(usage["stdout"], "");
    assert_eq!(
        usage["stderr"],
        "error: the following required arguments were not provided:\n  --title <TITLE>\n\nUsage: vigie todo set-title --id <ID> --title <TITLE>\n\nFor more information, try '--help'.\n"
    );
    let bad = verb(&s, "user", &["scout", "add", "--source", "telegram"])
        .await
        .json();
    assert_eq!(bad["code"], 2);
    assert!(
        bad["stderr"]
            .as_str()
            .unwrap()
            .contains("invalid value 'telegram'")
    );
    let help = verb(&s, "user", &["notify", "-h"]).await.json();
    assert_eq!(help["code"], 0);
    assert_eq!(help["stderr"], "");
    assert!(
        help["stdout"]
            .as_str()
            .unwrap()
            .starts_with("send one ntfy push to the user")
    );
}

#[tokio::test]
async fn a_refusal_is_exit_1_with_the_hosts_text_on_stdout() {
    let s = server();
    for (caller, argv, error) in [
        (
            "session:ann@/w",
            vec!["todo", "undo", "--id", "B"],
            "only the user runs `vigie todo undo` (you are ann)",
        ),
        (
            "main@/w",
            vec!["todo", "undo", "--id", "B"],
            "only the user runs `vigie todo undo` (you are main@/w)",
        ),
        (
            "session:ann@/w",
            vec!["notify-sync"],
            "`vigie notify-sync` runs where it is typed, never for a session",
        ),
        (
            "session:ann@/w",
            vec!["scout", "sources"],
            "only the main session or the user runs `vigie scout sources` (you are ann)",
        ),
        ("user", vec!["todo", "undo", "--id", "B"], "no todo 'B'"),
    ] {
        let ran = verb(&s, caller, &argv).await.json();
        assert_eq!(ran["code"], 1, "{argv:?}");
        assert_eq!(ran["stderr"], "");
        let out: Value = serde_json::from_str(ran["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(out["error"], error, "{argv:?}");
    }
}

#[tokio::test]
async fn the_cli_token_runs_every_verb_as_the_user_and_a_service_call_names_its_caller() {
    let s = server();
    let as_cli = answer(
        s.with("POST", "/v1/verb", CLI, Some("session:ann@/w"))
            .json(&json!({ "argv": ["todo", "list"] })),
    )
    .await;
    assert_eq!(as_cli.json()["stdout"], "No todos.\n");
    let as_cli = answer(
        s.with("POST", "/v1/verb", CLI, Some("session:ann@/w"))
            .json(&json!({ "argv": ["todo", "undo", "--id", "B"] })),
    )
    .await;
    assert_eq!(as_cli.json()["code"], 1, "{}", as_cli.text());
    assert_eq!(
        as_cli.json()["stdout"],
        "{\n  \"error\": \"no todo 'B'\"\n}\n"
    );
    let as_cli = answer(
        s.with("POST", "/v1/verb", CLI, None)
            .json(&json!({ "argv": ["scout", "sources"] })),
    )
    .await;
    assert_eq!(as_cli.status, 200, "{}", as_cli.text());
    assert_eq!(as_cli.json()["code"], 0, "{}", as_cli.text());
    let nameless = answer(
        s.with("POST", "/v1/verb", SERVICE, None)
            .json(&json!({ "argv": ["todo", "list"] })),
    )
    .await;
    assert_eq!(nameless.status, 400, "{}", nameless.text());
    let unauthorised = answer(
        s.with("POST", "/v1/verb", "wrong", Some("user"))
            .json(&json!({ "argv": ["todo", "list"] })),
    )
    .await;
    assert_eq!(unauthorised.status, 401);
    let bad = answer(
        s.with("POST", "/v1/verb", SERVICE, Some("user"))
            .json(&json!({ "argv": ["todo", "list"], "stdin": "not base64!" })),
    )
    .await;
    assert_eq!(bad.status, 400, "{}", bad.text());
}
