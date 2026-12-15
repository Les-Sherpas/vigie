//! A scout source's own icon: uploaded as PNG, JPEG or WebP bytes of at most 512 KiB (an SVG, which could carry
//! script, never), listed with its content hash in its URL, served with that hash as its `ETag` and cached for good
//! under it, and reset to the logo.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use serde_json::json;
use support::{Answer, Server, answer, assert_fits, server};

const PNG: &[u8] =
    b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89";
const JPEG: &[u8] = b"\xff\xd8\xff\xe0\0\x10JFIF\0";
const WEBP: &[u8] = b"RIFF\x1a\0\0\0WEBPVP8 ";

async fn upload(api: &Server, source: &str, bytes: &[u8], content_type: Option<&str>) -> Answer {
    let mut request = api
        .request("PUT", &format!("/v1/sources/{source}/icon"))
        .body(bytes.to_vec());
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    answer(request).await
}

async fn listed(api: &Server) -> serde_json::Value {
    let res = api.get("/v1/sources/icons").await;
    assert_eq!(res.status, 200, "{}", res.text());
    assert_fits("SourceIcons", &res.json());
    res.json()["icons"].clone()
}

#[tokio::test]
async fn an_uploaded_png_is_listed_by_its_hash_and_served_cached_for_good_under_it() {
    let api = server();
    assert_eq!(listed(&api).await, json!([]));
    let res = upload(&api, "gmail-work", PNG, Some("image/png")).await;
    assert_eq!(res.status, 200, "{}", res.text());
    assert_fits("SourceIcon", &res.json());
    let url = res.json()["url"].as_str().unwrap().to_owned();
    let sha = url.rsplit("v=").next().unwrap().to_owned();
    assert_eq!(sha.len(), 16);
    assert_eq!(url, format!("/v1/sources/gmail-work/icon?v={sha}"));
    assert_eq!(
        listed(&api).await,
        json!([{"source": "gmail-work", "url": url}])
    );

    let served = api.get(&url).await;
    assert_eq!(served.status, 200);
    assert_eq!(served.bytes, PNG);
    assert_eq!(served.header("content-type"), Some("image/png"));
    assert_eq!(served.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(served.header("content-security-policy"), Some("sandbox"));
    assert_eq!(
        served.header("cache-control"),
        Some("private, max-age=31536000, immutable")
    );
    let etag = format!("\"{sha}\"");
    assert_eq!(served.header("etag"), Some(etag.as_str()));

    // Without the hash, or with an old one, the client asks again; its etag answers 304.
    let bare = api.get("/v1/sources/gmail-work/icon").await;
    assert_eq!(bare.header("cache-control"), Some("private, no-cache"));
    let revalidated = answer(
        api.request("GET", "/v1/sources/gmail-work/icon")
            .header("if-none-match", &etag),
    )
    .await;
    assert_eq!(revalidated.status, 304);
    assert_eq!(revalidated.bytes.len(), 0);
    assert_eq!(revalidated.header("etag"), Some(etag.as_str()));
}

#[tokio::test]
async fn a_second_upload_replaces_the_first_under_a_new_url_and_is_listed_in_the_scouts_order() {
    let api = server();
    let first = upload(&api, "slack", PNG, None).await.json()["url"].clone();
    let second = upload(&api, "slack", JPEG, Some("image/jpeg; charset=binary")).await;
    assert_eq!(second.status, 200, "{}", second.text());
    assert_ne!(second.json()["url"], first);
    assert_eq!(
        api.get("/v1/sources/slack/icon")
            .await
            .header("content-type"),
        Some("image/jpeg")
    );
    upload(&api, "imessage", WEBP, Some("image/webp")).await;
    upload(&api, "gmail-perso", PNG, Some("image/png")).await;
    let sources: Vec<String> = listed(&api)
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["source"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(sources, ["slack", "gmail-perso", "imessage"]);
}

#[tokio::test]
async fn what_is_not_a_png_jpeg_or_webp_of_its_declared_type_is_refused_and_nothing_is_stored() {
    let api = server();
    for (what, bytes, declared) in [
        (
            "an svg",
            &b"<svg xmlns='http://www.w3.org/2000/svg'/>"[..],
            Some("image/svg+xml"),
        ),
        (
            "an svg sent as png",
            b"<svg xmlns='http://www.w3.org/2000/svg'/>",
            Some("image/png"),
        ),
        ("a gif", b"GIF89a\x01\0\x01\0", None),
        ("text", b"hello", Some("text/plain")),
        ("nothing", b"", None),
        ("a jpeg declared png", JPEG, Some("image/png")),
    ] {
        let res = upload(&api, "slack", bytes, declared).await;
        assert_eq!(res.status, 400, "{what}: {}", res.text());
        assert!(
            res.error().contains("PNG, JPEG or WebP"),
            "{what}: {}",
            res.error()
        );
    }
    assert_eq!(listed(&api).await, json!([]));
    let res = upload(&api, "telegram", PNG, None).await;
    assert_eq!(res.status, 400);
    assert_eq!(res.error(), "no scout source telegram");
}

#[tokio::test]
async fn an_icon_over_512_kib_is_413_and_one_of_exactly_that_size_is_kept() {
    let api = server();
    let mut big = PNG.to_vec();
    big.resize(512 * 1024, 0);
    assert_eq!(upload(&api, "slack", &big, None).await.status, 200);
    big.push(0);
    let res = upload(&api, "slack", &big, None).await;
    assert_eq!(res.status, 413);
    assert_eq!(
        res.json(),
        json!({"error": "the body is larger than 524288 bytes"})
    );
}

#[tokio::test]
async fn a_reset_drops_the_icon_and_one_never_uploaded_is_404() {
    let api = server();
    upload(&api, "whatsapp", PNG, None).await;
    let before = api.get("/v1/todos/generation").await.json()["generation"]
        .as_i64()
        .unwrap();
    let reset = api.delete("/v1/sources/whatsapp/icon").await;
    assert_eq!(reset.status, 200, "{}", reset.text());
    assert_eq!(reset.json(), json!({"source": "whatsapp", "url": null}));
    assert_fits("SourceIconReset", &reset.json());
    assert!(
        api.get("/v1/todos/generation").await.json()["generation"]
            .as_i64()
            .unwrap()
            > before
    );
    assert_eq!(listed(&api).await, json!([]));
    for res in [
        api.get("/v1/sources/whatsapp/icon").await,
        api.delete("/v1/sources/whatsapp/icon").await,
    ] {
        assert_eq!(res.status, 404);
        assert_eq!(res.error(), "no icon stored for whatsapp");
    }
    assert_eq!(api.get("/v1/sources/nowhere/icon").await.status, 400);
}

#[tokio::test]
async fn a_write_names_its_caller_and_the_cli_token_is_the_user() {
    let api = server();
    let bare = answer(
        api.with("PUT", "/v1/sources/slack/icon", support::SERVICE, None)
            .body(PNG.to_vec()),
    )
    .await;
    assert_eq!(bare.status, 400);
    let cli = answer(
        api.with("PUT", "/v1/sources/slack/icon", support::CLI, None)
            .body(PNG.to_vec()),
    )
    .await;
    assert_eq!(cli.status, 200);
    let delete = answer(api.with("DELETE", "/v1/sources/slack/icon", support::SERVICE, None)).await;
    assert_eq!(delete.status, 400);
}
