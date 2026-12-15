//! The to-do routes (spec §3.2) over a real router and a fresh db: reads, filters and the viewer, the triage
//! mutations, the bulk action, links, `Vigie-Caller` and the status table of §3.1. Every 2xx body is checked against
//! its schema in the generated document, which `tests/schema.rs` pins.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::many_single_char_names
)]

mod support;

use support::reqwest;

use serde_json::{Value, json};
use support::{CLI, SERVICE, answer, assert_fits, server};
use vigie_store::links::link_todo;

const W1: &str = "/work/api";
const W2: &str = "/work/other";

#[tokio::test]
async fn the_list_reads_a_page_with_its_totals_counts_and_summary() {
    let api = server();
    api.todo("first");
    api.todo("second");
    let res = api.get("/v1/todos").await;
    assert_eq!(res.status, 200, "{}", res.text());
    let page = res.json();
    assert_fits("TodosPage", &page);
    assert_eq!(page["total"], 2);
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["summary"]["bands"]["needs"], 2);
    assert_eq!(page["items"][0]["followups"], json!([]));
    assert_eq!(page["counts"]["source"]["panel"], 2);
    let none = api.get("/v1/todos?limit=0").await.json();
    assert_eq!(none["items"], json!([]));
    assert_eq!(none["total"], 2);
    let paged = api
        .get("/v1/todos?limit=1&offset=1&sort=title")
        .await
        .json();
    assert_eq!(paged["items"].as_array().unwrap().len(), 1);
    assert_eq!(paged["total"], 2);
}

#[tokio::test]
async fn a_filter_it_does_not_know_is_400_in_the_error_body() {
    let api = server();
    api.todo("one");
    for (query, words) in [
        ("band=sideways", "band"),
        ("sort=nothing", "nothing"),
        ("age=eons", "age"),
        ("level=URGENT", "URGENT"),
        ("state=vanished", "state"),
        ("commitment=maybe", "commitment"),
        ("limit=201", "out of range"),
        ("limit=-1", "out of range"),
        ("offset=x", "does not fit"),
    ] {
        let res = api.get(&format!("/v1/todos?{query}")).await;
        assert_eq!(res.status, 400, "{query}: {}", res.text());
        assert!(res.error().contains(words), "{query}: {}", res.error());
        let ids = api.get(&format!("/v1/todos/ids?{query}")).await;
        if !query.starts_with("limit") && !query.starts_with("offset") && !query.starts_with("sort")
        {
            assert_eq!(ids.status, 400, "{query}");
        }
    }
}

#[tokio::test]
async fn the_viewer_names_the_workspace_whose_tickets_fill_subjects() {
    let api = server();
    let todo = api.todo("linked");
    link_todo(&api.deps.db(), &todo.id, W1, "fix-it", None, support::NOW).unwrap();
    link_todo(
        &api.deps.db(),
        &todo.id,
        W2,
        "elsewhere",
        Some(5.0),
        support::NOW,
    )
    .unwrap();

    let none = api.get(&format!("/v1/todos/{}", todo.id)).await.json();
    assert_eq!(none["subjects"], json!([]));
    assert_eq!(none["tickets"].as_array().unwrap().len(), 2);

    let seen = api
        .get(&format!(
            "/v1/todos/{}?viewer={}",
            todo.id,
            W1.replace('/', "%2F")
        ))
        .await
        .json();
    assert_fits("TodoListed", &seen);
    assert_eq!(seen["subjects"], json!(["fix-it"]));
    assert_eq!(
        seen["tickets"],
        json!([
            {"workspace": W1, "slug": "fix-it", "closed": false},
            {"workspace": W2, "slug": "elsewhere", "closed": true},
        ])
    );
    let page = api
        .get(&format!("/v1/todos?viewer={}", W2.replace('/', "%2F")))
        .await
        .json();
    assert_fits("TodosPage", &page);
    assert_eq!(page["items"][0]["subjects"], json!(["elsewhere"]));
}

#[tokio::test]
async fn ids_lists_every_match_by_id_with_what_a_bulk_action_reads() {
    let api = server();
    let a = api.todo("alpha");
    let b = api.todo("beta");
    assert_eq!(
        api.post(
            &format!("/v1/todos/{}/level", b.id),
            &json!({"level": "HIGH"})
        )
        .await
        .status,
        200
    );
    let all = api.get("/v1/todos/ids").await;
    assert_eq!(all.status, 200);
    assert_fits("TodoMatches", &all.json());
    assert_eq!(all.json().as_array().unwrap().len(), 2);
    let high = api.get("/v1/todos/ids?level=HIGH").await.json();
    assert_eq!(
        high,
        json!([{"id": b.id, "state": "new", "postponed_until": null, "level": "HIGH"}])
    );
    let none = api.get("/v1/todos/ids?state=done").await.json();
    assert_eq!(none, json!([]));
    let _ = a;
}

#[tokio::test]
async fn a_todo_is_read_by_its_id_or_an_old_one_and_an_unknown_id_is_404() {
    let api = server();
    let todo = api.todo("named");
    api.deps
        .db()
        .conn()
        .execute("UPDATE todos SET old_id='OLD' WHERE id=?", [&todo.id])
        .unwrap();
    for given in [todo.id.as_str(), "OLD"] {
        let res = api.get(&format!("/v1/todos/{given}")).await;
        assert_eq!(res.status, 200, "{given}");
        assert_eq!(res.json()["id"], todo.id);
        assert_fits("TodoListed", &res.json());
    }
    let res = api.get("/v1/todos/ZZZ").await;
    assert_eq!(res.status, 404);
    assert!(res.error().contains("no todo 'ZZZ'"), "{}", res.error());
    for path in ["state", "level", "postpone", "undo"] {
        let body = json!({"state": "done", "level": "LOW", "window": "1d"});
        let res = api.post(&format!("/v1/todos/ZZZ/{path}"), &body).await;
        assert_eq!(res.status, 404, "{path}");
    }
}

#[tokio::test]
async fn the_generation_moves_with_every_write() {
    let api = server();
    assert_eq!(
        api.get("/v1/todos/generation").await.json(),
        json!({"generation": 0})
    );
    let todo = api.todo("moves");
    let first = api.get("/v1/todos/generation").await.json()["generation"]
        .as_i64()
        .unwrap();
    assert!(first > 0);
    api.post(
        &format!("/v1/todos/{}/level", todo.id),
        &json!({"level": "LOW"}),
    )
    .await;
    let second = api.get("/v1/todos/generation").await.json()["generation"]
        .as_i64()
        .unwrap();
    assert!(second > first);
    assert_fits("Generation", &api.get("/v1/todos/generation").await.json());
}

#[tokio::test]
async fn a_todo_is_recorded_by_the_caller_or_by_whom_the_body_names() {
    let api = server();
    let made = api
        .post(
            "/v1/todos",
            &json!({"title": "From the panel", "text": "typed text"}),
        )
        .await;
    assert_eq!(made.status, 200, "{}", made.text());
    let todo = made.json();
    assert_fits("Todo", &todo);
    assert_eq!(
        (todo["source"].as_str(), todo["recorded_by"].as_str()),
        (Some("panel"), Some("user"))
    );

    let named = answer(
        api.with("POST", "/v1/todos", SERVICE, Some("service"))
            .json(&json!({"title": "Named", "text": "other text", "source": "panel", "recorded_by": "panel"})),
    )
    .await;
    assert_eq!(named.json()["recorded_by"], "panel");
    let main = answer(
        api.with("POST", "/v1/todos", SERVICE, Some("main@/work/api"))
            .json(&json!({"title": "By main", "text": "third text"})),
    )
    .await;
    assert_eq!(main.json()["recorded_by"], "main@/work/api");

    for (body, words) in [
        (
            json!({"title": "two\nlines", "text": "x1"}),
            "one non-empty line",
        ),
        (json!({"title": "", "text": "x2"}), "one non-empty line"),
        (json!({"title": "a".repeat(61), "text": "x3"}), "at most 60"),
        (
            json!({"title": "T", "text": "x4", "source": "slack"}),
            "needs the messages",
        ),
        (json!({"title": "T"}), "text"),
        (
            json!({"title": "T", "text": "x5", "recorded_by": null}),
            "recorded_by",
        ),
    ] {
        let res = api.post("/v1/todos", &body).await;
        assert_eq!(res.status, 400, "{body}: {}", res.text());
        assert!(res.error().contains(words), "{body}: {}", res.error());
    }
    let again = api
        .post("/v1/todos", &json!({"title": "Dup", "text": "typed text"}))
        .await;
    assert_eq!(again.status, 409);
    assert!(
        again.error().contains("already exists"),
        "{}",
        again.error()
    );
}

#[tokio::test]
async fn state_level_postpone_and_undo_answer_the_todo_as_it_is_now() {
    let api = server();
    let todo = api.todo("moves");
    let path = |verb: &str| format!("/v1/todos/{}/{verb}", todo.id);

    let done = api.post(&path("state"), &json!({"state": "done"})).await;
    assert_eq!(done.status, 200, "{}", done.text());
    assert_fits("Todo", &done.json());
    assert_eq!(
        (done.json()["state"].as_str(), done.json()["band"].as_str()),
        (Some("done"), Some("closed"))
    );

    let undone = api.post(&path("undo"), &json!({})).await;
    assert_eq!(undone.json()["state"], "new");
    let nothing = api.post(&path("undo"), &json!({})).await;
    assert_eq!(nothing.json()["state"], "done", "a second undo redoes");

    let level = api
        .post(&path("level"), &json!({"level": "CRITICAL"}))
        .await;
    assert_eq!(level.json()["level"], "CRITICAL");
    let postponed = api.post(&path("postpone"), &json!({"window": "1d"})).await;
    assert_eq!(postponed.json()["state"], "postponed");
    assert_eq!(postponed.json()["postponed_until"], support::NOW + 86_400.0);
    assert_fits("Todo", &postponed.json());

    let fresh = api.todo("fresh");
    let ask = api
        .post(
            &format!("/v1/todos/{}/state", fresh.id),
            &json!({"state": "ask"}),
        )
        .await;
    assert_eq!(ask.status, 409);
    assert!(ask.error().contains("needs --note"), "{}", ask.error());
    let with_note = api
        .post(
            &format!("/v1/todos/{}/state", fresh.id),
            &json!({"state": "ask", "note": "which one?"}),
        )
        .await;
    assert_eq!(with_note.json()["note"], "which one?");
    let virgin = api.todo("virgin");
    let none = api
        .post(&format!("/v1/todos/{}/undo", virgin.id), &json!({}))
        .await;
    assert_eq!(none.status, 409);
    assert!(
        none.error().contains("no change to undo"),
        "{}",
        none.error()
    );

    for (verb, body) in [
        ("state", json!({"state": "delegating"})),
        ("state", json!({"state": "postponed"})),
        ("state", json!({})),
        ("level", json!({"level": "URGENT"})),
        ("postpone", json!({"window": "2d"})),
    ] {
        let res = api.post(&path(verb), &body).await;
        assert_eq!(res.status, 400, "{verb} {body}: {}", res.text());
    }
}

#[tokio::test]
async fn a_mutation_names_its_caller_and_a_read_does_not() {
    let api = server();
    let todo = api.todo("who");
    let url = format!("/v1/todos/{}/level", todo.id);
    let body = json!({"level": "LOW"});

    let none = answer(api.with("POST", &url, SERVICE, None).json(&body)).await;
    assert_eq!(none.status, 400);
    assert!(none.error().contains("Vigie-Caller"), "{}", none.error());
    for wrong in ["root", "main@", "session:x", "Loup", "User"] {
        let res = answer(api.with("POST", &url, SERVICE, Some(wrong)).json(&body)).await;
        assert_eq!(res.status, 400, "{wrong}");
    }
    // `loup` is the former value, still accepted for one release.
    for caller in [
        "user",
        "loup",
        "service",
        "main@/work/api",
        "session:ann@/work/api",
    ] {
        let res = answer(api.with("POST", &url, SERVICE, Some(caller)).json(&body)).await;
        assert_eq!(res.status, 200, "{caller}: {}", res.text());
    }
    let legacy = answer(
        api.with("POST", "/v1/todos", SERVICE, Some("loup"))
            .json(&json!({"title": "Legacy", "text": "legacy caller"})),
    )
    .await;
    assert_eq!(legacy.status, 200, "{}", legacy.text());
    assert_eq!(legacy.json()["recorded_by"], "user");
    let read = answer(api.with("GET", "/v1/todos", SERVICE, None)).await;
    assert_eq!(read.status, 200);
}

#[tokio::test]
async fn the_cli_token_runs_as_the_user_whatever_the_header_says() {
    let api = server();
    let created = |token: &'static str, caller: Option<&'static str>, text: &'static str| {
        answer(
            api.with("POST", "/v1/todos", token, caller)
                .json(&json!({"title": "T", "text": text})),
        )
    };
    for (caller, text) in [
        (Some("session:ann@/work/api"), "a"),
        (Some("service"), "b"),
        (Some("garbage"), "c"),
        (None, "d"),
    ] {
        let res = created(CLI, caller, text).await;
        assert_eq!(res.status, 200, "{caller:?}: {}", res.text());
        assert_eq!(res.json()["recorded_by"], "user", "{caller:?}");
    }
    let service = created(SERVICE, Some("session:ann@/work/api"), "e").await;
    assert_eq!(service.json()["recorded_by"], "session:ann@/work/api");
}

#[tokio::test]
async fn seen_marks_todos_for_the_user_alone_and_a_session_is_refused_on_the_leaf() {
    let api = server();
    let (a, b) = (api.todo("a"), api.todo("b"));
    let seen = api.post("/v1/todos/seen", &json!({"ids": [a.id]})).await;
    assert_eq!(seen.status, 200, "{}", seen.text());
    assert_eq!(seen.json(), json!({"seen": 1}));
    assert_fits("Seen", &seen.json());
    let read = api.get(&format!("/v1/todos/{}", a.id)).await.json();
    assert_eq!(read["seen_ts"], support::NOW);
    assert_eq!(read["unseen"], false);
    assert_eq!(
        api.get(&format!("/v1/todos/{}", b.id)).await.json()["unseen"],
        true
    );

    let empty = api.post("/v1/todos/seen", &json!({"ids": []})).await;
    assert_eq!(empty.json(), json!({"seen": 0}));
    for caller in ["session:ann@/work/api", "main@/work/api", "service"] {
        let res = answer(
            api.with("POST", "/v1/todos/seen", SERVICE, Some(caller))
                .json(&json!({"ids": [b.id]})),
        )
        .await;
        assert_eq!(res.status, 409, "{caller}");
        assert!(
            res.error()
                .contains("only the user's panel marks a todo seen"),
            "{}",
            res.error()
        );
    }
    // The CLI token is always the user, so the same leaf passes whatever header it carries.
    let cli = answer(
        api.with("POST", "/v1/todos/seen", CLI, Some("session:ann@/work/api"))
            .json(&json!({"ids": [b.id]})),
    )
    .await;
    assert_eq!((cli.status, cli.json()), (200, json!({"seen": 1})));
    for body in [json!({}), json!({"ids": [""]}), json!({"ids": "x"})] {
        assert_eq!(
            api.post("/v1/todos/seen", &body).await.status,
            400,
            "{body}"
        );
    }
}

fn bulk(action: &str, ids: &[&str], extra: &Value) -> Value {
    let mut body = json!({"action": action, "ids": ids});
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    body
}

#[tokio::test]
async fn bulk_mixed_results() {
    let api = server();
    let (a, b, c) = (api.todo("a"), api.todo("b"), api.todo("c"));
    let res = api
        .post(
            "/v1/todos/bulk",
            &bulk(
                "postpone",
                &[&a.id, "ZZZ", &b.id, &c.id],
                &json!({"window": "1d"}),
            ),
        )
        .await;
    assert_eq!(res.status, 200, "{}", res.text());
    let body = res.json();
    assert_fits("BulkResults", &body);
    let results = body["results"].as_array().unwrap();
    let ids: Vec<&str> = results.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        [a.id.as_str(), "ZZZ", b.id.as_str(), c.id.as_str()],
        "in ids order"
    );
    let oks: Vec<bool> = results.iter().map(|r| r["ok"].as_bool().unwrap()).collect();
    assert_eq!(oks, [true, false, true, true]);
    assert_eq!(results[1]["status"], 404);
    assert!(
        results[1]["error"]
            .as_str()
            .unwrap()
            .contains("no todo 'ZZZ'")
    );
    for done in [&results[0], &results[2], &results[3]] {
        assert_eq!(done["todo"]["state"], "postponed");
        assert_fits("Todo", &done["todo"]);
    }
    // The refused id did not stop the ones after it, and the ones before it stayed applied.
    assert_eq!(
        api.get(&format!("/v1/todos/{}", c.id)).await.json()["state"],
        "postponed"
    );

    // A refusal in the store's own words keeps its status: ask without a note is 409 per id.
    let (d, e) = (api.todo("d"), api.todo("e"));
    api.post(
        &format!("/v1/todos/{}/state", e.id),
        &json!({"state": "done"}),
    )
    .await;
    let asked = api
        .post(
            "/v1/todos/bulk",
            &bulk("state", &[&d.id, &e.id], &json!({"state": "ask"})),
        )
        .await;
    let results = asked.json()["results"].clone();
    assert_eq!(results[0]["status"], 409);
    assert!(
        results[0]["error"]
            .as_str()
            .unwrap()
            .contains("needs --note")
    );
    let noted = api
        .post(
            "/v1/todos/bulk",
            &bulk(
                "state",
                &[&d.id],
                &json!({"state": "ask", "note": "which?"}),
            ),
        )
        .await;
    assert_eq!(noted.json()["results"][0]["todo"]["note"], "which?");
}

#[tokio::test]
async fn bulk_applies_level_state_and_undo_and_takes_its_ids_from_one_to_a_thousand() {
    let api = server();
    let (a, b) = (api.todo("a"), api.todo("b"));
    let level = api
        .post(
            "/v1/todos/bulk",
            &bulk("level", &[&a.id, &b.id], &json!({"level": "HIGH"})),
        )
        .await;
    assert!(
        level.json()["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["todo"]["level"] == "HIGH")
    );
    let state = api
        .post(
            "/v1/todos/bulk",
            &bulk("state", &[&a.id, &b.id], &json!({"state": "done"})),
        )
        .await;
    assert!(
        state.json()["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["todo"]["state"] == "done")
    );
    let undo = api
        .post("/v1/todos/bulk", &bulk("undo", &[&a.id, &b.id], &json!({})))
        .await;
    assert!(
        undo.json()["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["todo"]["state"] == "new")
    );

    let many: Vec<String> = (0..1000).map(|i| format!("n{i}")).collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let thousand = api
        .post("/v1/todos/bulk", &bulk("undo", &refs, &json!({})))
        .await;
    assert_eq!(thousand.status, 200);
    assert_eq!(thousand.json()["results"].as_array().unwrap().len(), 1000);
    let over: Vec<String> = (0..1001).map(|i| format!("n{i}")).collect();
    let refs: Vec<&str> = over.iter().map(String::as_str).collect();
    for (body, words) in [
        (bulk("undo", &refs, &json!({})), "at most 1000"),
        (bulk("undo", &[], &json!({})), "at least 1"),
        (bulk("bogus", &["a"], &json!({})), "action"),
        (
            bulk("state", &["a"], &json!({})),
            "action state needs state",
        ),
        (
            bulk("level", &["a"], &json!({})),
            "action level needs level",
        ),
        (
            bulk("postpone", &["a"], &json!({})),
            "action postpone needs window",
        ),
        (
            bulk("undo", &["a"], &json!({"level": "LOW"})),
            "level goes with action level only",
        ),
        (
            bulk("state", &["a"], &json!({"state": "done", "window": "1d"})),
            "window goes with action postpone only",
        ),
        (
            bulk("undo", &["a"], &json!({"note": "n"})),
            "note goes with action state only",
        ),
        (bulk("undo", &["a"], &json!({"extra": 1})), "extra"),
    ] {
        let refused = api.post("/v1/todos/bulk", &body).await;
        assert_eq!(refused.status, 400, "{words}: {}", refused.text());
        assert!(
            refused.error().contains(words),
            "{words}: {}",
            refused.error()
        );
    }
}

#[tokio::test]
async fn links_are_made_listed_and_unmade() {
    let api = server();
    let todo = api.todo("linked");
    let linked = api
        .post(
            &format!("/v1/todos/{}/link", todo.id),
            &json!({"workspace": W1, "slug": "fix", "closed_ts": null}),
        )
        .await;
    assert_eq!(linked.status, 200, "{}", linked.text());
    assert_fits("Todo", &linked.json());
    assert_eq!(
        linked.json()["tickets"],
        json!([{"workspace": W1, "slug": "fix", "closed": false}])
    );
    assert_eq!(
        linked.json()["state"],
        "in_progress",
        "the sync moves a linked todo the way its open ticket says"
    );

    // A second link, already closed: the sync moves the todo the way its tickets say.
    let other = api.todo("other");
    api.post(
        &format!("/v1/todos/{}/link", other.id),
        &json!({"workspace": W2, "slug": "gone", "closed_ts": 9.5}),
    )
    .await;
    let all = api.get("/v1/links").await;
    assert_fits("Links", &all.json());
    assert_eq!(all.json().as_array().unwrap().len(), 2);
    let open = api.get("/v1/links?open=1").await.json();
    assert_eq!(open.as_array().unwrap().len(), 1);
    assert_eq!(open[0]["slug"], "fix");
    assert_eq!(open[0]["closed_ts"], Value::Null);

    let gone = api
        .post(
            &format!("/v1/todos/{}/unlink", todo.id),
            &json!({"workspace": W1, "slug": "fix"}),
        )
        .await;
    assert_eq!(gone.status, 200, "{}", gone.text());
    assert_eq!(gone.json()["tickets"], json!([]));
    let again = api
        .post(
            &format!("/v1/todos/{}/unlink", todo.id),
            &json!({"workspace": W1, "slug": "fix"}),
        )
        .await;
    assert_eq!(again.status, 409);
    assert!(again.error().contains("is not linked"), "{}", again.error());
    let unknown = api
        .post("/v1/todos/ZZZ/link", &json!({"workspace": W1, "slug": "x"}))
        .await;
    assert_eq!(unknown.status, 404);
    for body in [
        json!({"workspace": "", "slug": "x"}),
        json!({"slug": "x"}),
        json!({"workspace": W1}),
    ] {
        assert_eq!(
            api.post(&format!("/v1/todos/{}/link", todo.id), &body)
                .await
                .status,
            400,
            "{body}"
        );
    }
}

#[tokio::test]
async fn a_body_over_its_cap_is_413_in_the_error_body() {
    let api = server();
    let big = "x".repeat(70 * 1024);
    let res = api
        .post("/v1/todos", &json!({"title": "T", "text": big}))
        .await;
    assert_eq!(res.status, 413);
    assert_eq!(
        res.json(),
        json!({"error": "the body is larger than 65536 bytes"})
    );
    let ok = api
        .post(
            "/v1/todos",
            &json!({"title": "T", "text": "x".repeat(60 * 1024)}),
        )
        .await;
    assert_eq!(ok.status, 200);
    let malformed = answer(api.request("POST", "/v1/todos").body("{")).await;
    assert_eq!(malformed.status, 400);
    assert_eq!(malformed.error(), "Malformed JSON in request body");
}

#[tokio::test]
async fn an_unknown_route_or_method_and_a_missing_token_answer_in_the_error_body() {
    let api = server();
    let res = api.get("/v1/todos/ZZZ/nothing").await;
    assert_eq!(res.status, 404);
    assert!(res.json()["error"].is_string());
    let res = answer(api.request("PATCH", "/v1/todos")).await;
    assert_eq!(res.status, 405);
    assert!(res.json()["error"].is_string());
    let res = reqwest::get(format!("{}/v1/todos", api.base))
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 401);
}
