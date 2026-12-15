//! The document lists the routes of spec §3.2, and its shared schemas match the pinned contract field for field
//! (`fixtures/host-schemas.json`), but for `tickets` on `Todo` and `TodoListed`, and the bodies Vigie widens or adds
//! (`TodoSendBody`, `FollowupDraftBody`, `FollowupAcceptBody`, the bulk, link and prompt bodies).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeSet;

use serde_json::{Value, json};
use vigie_api::openapi::document;

#[test]
fn the_document_lists_every_to_do_settings_prompts_ids_and_icon_route() {
    let doc = document();
    let mut routes: BTreeSet<String> = BTreeSet::new();
    for (path, methods) in doc["paths"].as_object().unwrap() {
        for method in methods.as_object().unwrap().keys() {
            routes.insert(format!("{} {path}", method.to_uppercase()));
        }
    }
    let expected: BTreeSet<String> = [
        "GET /v1/health",
        "GET /v1/todos",
        "POST /v1/todos",
        "GET /v1/todos/ids",
        "GET /v1/todos/generation",
        "GET /v1/todos/{id}",
        "POST /v1/todos/{id}/state",
        "POST /v1/todos/{id}/level",
        "POST /v1/todos/{id}/postpone",
        "POST /v1/todos/{id}/undo",
        "POST /v1/todos/seen",
        "POST /v1/todos/bulk",
        "POST /v1/todos/{id}/link",
        "POST /v1/todos/{id}/unlink",
        "GET /v1/links",
        "GET /v1/sources/icons",
        "GET /v1/sources/{source}/icon",
        "PUT /v1/sources/{source}/icon",
        "DELETE /v1/sources/{source}/icon",
        "GET /v1/settings",
        "PUT /v1/settings/{id}",
        "DELETE /v1/settings/{id}",
        "POST /v1/settings/{id}/remove",
        "GET /v1/prompts/{id}",
        "PUT /v1/prompts/{id}",
        "DELETE /v1/prompts/{id}",
        "GET /v1/ids/{id}",
        "POST /v1/todos/{id}/investigate",
        "POST /v1/followups/{id}/draft",
        "POST /v1/followups/{id}/send",
        "POST /v1/followups/{id}/accept",
        "POST /v1/followups/{id}/lookup",
        "POST /v1/followups/{id}/apply",
        "POST /v1/followups/{id}/dismiss",
    ]
    .map(str::to_owned)
    .into();
    let missing: Vec<&String> = expected.difference(&routes).collect();
    assert!(
        missing.is_empty(),
        "routes missing from the document: {missing:?}"
    );
}

#[test]
fn every_operation_answers_its_failures_in_the_error_body() {
    let doc = document();
    for (path, methods) in doc["paths"].as_object().unwrap() {
        // Health and the OAuth redirect take no token; the redirect answers an HTML page, not the error body.
        if path == "/v1/health" || path == "/v1/mcp-auth/callback" {
            continue;
        }
        for (method, op) in methods.as_object().unwrap() {
            for (status, response) in op["responses"].as_object().unwrap() {
                if status.starts_with('2') || status == "304" {
                    continue;
                }
                // An import's refusal answers its report, whose `error` is the error body's.
                if path == "/v1/import" && status == "409" {
                    assert_eq!(
                        response["content"]["application/json"]["schema"]["$ref"],
                        "#/components/schemas/Report"
                    );
                    assert_eq!(
                        doc["components"]["schemas"]["Report"]["properties"]["error"]["type"],
                        serde_json::json!(["string", "null"])
                    );
                    continue;
                }
                assert_eq!(
                    response["content"]["application/json"]["schema"]["$ref"],
                    "#/components/schemas/Problem",
                    "{method} {path} {status}"
                );
            }
            assert!(
                op["responses"]["401"].is_object(),
                "{method} {path} says what a bad token gets"
            );
        }
    }
}

#[test]
fn the_integrator_schemas_match_the_pinned_contract() {
    let baseline: Value = serde_json::from_str(include_str!("fixtures/host-schemas.json")).unwrap();
    let baseline = baseline["schemas"].as_object().unwrap();
    let ours = document()["components"]["schemas"].as_object().unwrap();
    for name in [
        "Todo",
        "TodoListed",
        "TodosPage",
        "Todos",
        "TodoCounts",
        "TodoSummary",
        "TodoTally",
        "TodoMatches",
        "TodoMatchesItem",
        "TodoStateBody",
        "TodoLevelBody",
        "PostponeBody",
        "PostponeWindow",
        "Seen",
        "SeenBody",
        "Followup",
        "FollowupTarget",
        "FollowupDecision",
        "FollowupCalendar",
        "FollowupCommitment",
        "EventFields",
        "SettingRow",
        "SettingControl",
        "ValueBody",
        "SettingRemoved",
        "SourceIcon",
        "SourceIcons",
        "SourceIconReset",
        "FollowupSendBody",
        "FollowupApplyBody",
        "FollowupDraft",
        "FollowupAnswered",
        "Investigating",
    ] {
        let theirs = baseline
            .get(name)
            .unwrap_or_else(|| panic!("the baseline has no {name}"));
        let mut mine = ours
            .get(name)
            .unwrap_or_else(|| panic!("the document has no {name}"))
            .clone();
        if name == "Todo" || name == "TodoListed" {
            let tickets = mine["properties"]
                .as_object_mut()
                .unwrap()
                .remove("tickets")
                .unwrap();
            assert_eq!(
                tickets["items"]["properties"],
                json!({"workspace": {"type": "string"}, "slug": {"type": "string"}, "closed": {"type": "boolean"}}),
                "{name}"
            );
            assert_eq!(
                tickets["items"]["required"],
                json!(["workspace", "slug", "closed"])
            );
            let required = mine["required"].as_array_mut().unwrap();
            let at = required
                .iter()
                .position(|r| r == "tickets")
                .expect("tickets is required");
            required.remove(at);
        }
        assert_eq!(&mine, theirs, "{name} differs from the pinned contract");
    }
    // The baseline's every schema that Vigie also names is the same one, so no shared name drifted unlisted.
    let mut compared = 0;
    for (name, mine) in ours {
        if let Some(theirs) = baseline.get(name) {
            compared += 1;
            if name != "Todo" && name != "TodoListed" {
                assert_eq!(mine, theirs, "{name}");
            }
        }
    }
    assert!(compared >= 33, "{compared}");
}

#[test]
fn the_todo_send_body_adds_its_source_and_its_recorder_to_the_contracts_two_fields() {
    let ours = &document()["components"]["schemas"]["TodoSendBody"];
    assert_eq!(ours["required"], json!(["title", "text"]));
    let names: BTreeSet<&str> = ours["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        names,
        BTreeSet::from(["title", "text", "source", "recorded_by"])
    );
}
