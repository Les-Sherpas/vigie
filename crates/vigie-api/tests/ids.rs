//! `GET /v1/ids/{id}`: what an id names in Vigie (spec §5), each line led by its kind.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use serde_json::json;
use support::{assert_fits, server};

#[tokio::test]
async fn an_id_names_the_todo_it_is_or_was() {
    let api = server();
    let todo = api.todo("a todo");
    api.deps
        .db()
        .conn()
        .execute("UPDATE todos SET old_id='OLD1' WHERE id=?", [&todo.id])
        .unwrap();

    let res = api.get(&format!("/v1/ids/{}", todo.id)).await;
    assert_eq!(res.status, 200, "{}", res.text());
    assert_fits("Ids", &res.json());
    assert_eq!(
        res.json(),
        json!([{"kind": "todo", "id": todo.id, "old_id": "OLD1", "title": "Title of a todo"}])
    );
    let old = api.get("/v1/ids/OLD1").await.json();
    assert_eq!(old[0]["id"], todo.id);
}

#[tokio::test]
async fn an_id_is_case_sensitive_and_one_that_names_nothing_is_404() {
    let api = server();
    let todo = api.todo("case");
    let lower = todo.id.to_lowercase();
    if lower != todo.id {
        assert_eq!(api.get(&format!("/v1/ids/{lower}")).await.status, 404);
    }
    let res = api.get("/v1/ids/nothing").await;
    assert_eq!(res.status, 404);
    assert_eq!(res.error(), "no to-do 'nothing'");
}
