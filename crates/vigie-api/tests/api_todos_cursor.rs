//! `GET /v1/todos?cursor=`: the keyset page an integrator reads on with, its `next_cursor`, and the refusals of a
//! cursor read under another sort or filter, or with an offset.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

mod support;

use std::collections::HashSet;

use serde_json::Value;
use support::{assert_fits, server};

fn ids(page: &Value) -> Vec<String> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn next_cursor_walks_every_row_once_even_when_a_row_arrives_between_pages() {
    let api = server();
    for n in 0..7 {
        api.todo(&format!("todo {n}"));
    }
    let first = api.get("/v1/todos?limit=3&sort=title").await;
    assert_eq!(first.status, 200, "{}", first.text());
    let first = first.json();
    assert_fits("TodosPage", &first);
    let mut seen = ids(&first);
    let mut cursor = first["next_cursor"].as_str().unwrap().to_owned();
    api.todo("aaa arrives first in title order");
    loop {
        let page = api
            .get(&format!("/v1/todos?limit=3&sort=title&cursor={cursor}"))
            .await
            .json();
        assert_fits("TodosPage", &page);
        seen.extend(ids(&page));
        match page["next_cursor"].as_str() {
            Some(next) => cursor = next.to_owned(),
            None => break,
        }
    }
    let unique: HashSet<&String> = seen.iter().collect();
    assert_eq!(unique.len(), seen.len(), "{seen:?}");
    assert_eq!(
        seen.len(),
        7,
        "the row that arrived sorts before the cursor"
    );
}

#[tokio::test]
async fn the_last_page_and_a_count_only_page_have_no_cursor() {
    let api = server();
    api.todo("one");
    api.todo("two");
    let all = api.get("/v1/todos?limit=2").await.json();
    assert_eq!(all["next_cursor"], Value::Null);
    let none = api.get("/v1/todos?limit=0").await.json();
    assert_eq!(none["next_cursor"], Value::Null);
    let offset = api.get("/v1/todos?limit=1&offset=0").await.json();
    assert!(offset["next_cursor"].is_string());
    let jumped = api.get("/v1/todos?limit=1&offset=1").await.json();
    assert_eq!(jumped["next_cursor"], Value::Null);
}

#[tokio::test]
async fn a_cursor_under_another_sort_or_filter_or_with_an_offset_is_400() {
    let api = server();
    for n in 0..4 {
        api.todo(&format!("todo {n}"));
    }
    let page = api.get("/v1/todos?limit=2&sort=title").await.json();
    let cursor = page["next_cursor"].as_str().unwrap().to_owned();
    for (query, words) in [
        (format!("sort=-title&cursor={cursor}"), "another sort"),
        (
            format!("sort=title&q=todo&cursor={cursor}"),
            "other filters",
        ),
        (
            format!("sort=title&offset=2&cursor={cursor}"),
            "do not combine",
        ),
        ("sort=title&cursor=nonsense".to_owned(), "not a cursor"),
    ] {
        let res = api.get(&format!("/v1/todos?limit=2&{query}")).await;
        assert_eq!(res.status, 400, "{query}: {}", res.text());
        assert!(res.error().contains(words), "{query}: {}", res.error());
    }
}
