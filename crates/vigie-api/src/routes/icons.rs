//! A scout source's own icon (`/v1/sources/…`): the picture Settings → Scout shows in place of the logo the web app
//! ships. Listed with its content hash in its URL, so a URL names one picture for good; served with that hash as its
//! `ETag`. Only a PNG, JPEG or WebP of at most 512 KiB is stored, so nothing stored can carry script.
//! Bodies are raw bytes.

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;
use utoipa::IntoParams;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vigie_core::Error;
use vigie_scout::Source;
use vigie_scout::icons::{reset, set, stored};

use crate::caps::ICON_MAX;
use crate::error::{ApiError, ApiResult, ok};
use crate::extract::{Path, Query, RawBody};
use crate::{Caller, Shared, schema};

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new()
        .routes(routes!(icons_list))
        .routes(routes!(icon_read, icon_set, icon_reset))
}

/// The PNG, JPEG or WebP type a picture's first bytes name.
fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    let starts = |sig: &[u8], at: usize| bytes.get(at..).is_some_and(|b| b.starts_with(sig));
    if starts(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a], 0) {
        Some("image/png")
    } else if starts(&[0xff, 0xd8, 0xff], 0) {
        Some("image/jpeg")
    } else if starts(b"RIFF", 0) && starts(b"WEBP", 8) {
        Some("image/webp")
    } else {
        None
    }
}

/// The `{source}` parameter: a scout source.
fn source_of(name: &str) -> Result<Source, ApiError> {
    Source::parse(name).ok_or_else(|| ApiError::invalid(format!("no scout source {name}")))
}

#[derive(Debug, Deserialize)]
struct SourcePath {
    source: String,
}

/// An icon read's query: the content hash the URL names, when it has one.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct IconQuery {
    #[param(nullable = false)]
    v: Option<String>,
}

fn header_value(value: &str) -> Result<HeaderValue, ApiError> {
    HeaderValue::from_str(value).map_err(|e| ApiError::from(Error::internal(e)))
}

/// Every source with an uploaded icon, in the scouts' order; a source not listed shows its logo.
#[utoipa::path(
    get,
    path = "/sources/icons",
    tag = "sources",
    responses(
        (status = 200, description = "Every source with an uploaded icon, in the scouts' order; a source not listed shows its logo", body = schema::SourceIcons),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem)
    )
)]
async fn icons_list(State(deps): State<Shared>) -> ApiResult {
    let db = deps.db();
    let listed: Vec<_> = vigie_scout::icons::list(&db)?
        .into_iter()
        .map(|icon| json!({"source": icon.source, "url": icon.url}))
        .collect();
    ok(json!({ "icons": listed }))
}

/// The icon's bytes, or a 304 when the client holds this version. A URL carrying the stored hash (`v`) is cached for
/// good: a new upload is a new URL.
#[utoipa::path(
    get,
    path = "/sources/{source}/icon",
    tag = "sources",
    params(("source" = inline(schema::IconSource), Path), IconQuery),
    responses(
        (status = 200, description = "The icon's bytes. With `v` its content hash, cached for good (`immutable`); without, revalidated by its etag", content((schema::Binary = "image/jpeg"), (schema::Binary = "image/png"), (schema::Binary = "image/webp"))),
        (status = 304, description = "Unchanged since the `If-None-Match` etag"),
        (status = 400, description = "Not a scout source", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No icon uploaded for this source", body = crate::Problem)
    )
)]
async fn icon_read(
    State(deps): State<Shared>,
    headers: HeaderMap,
    Path(SourcePath { source }): Path<SourcePath>,
    Query(IconQuery { v }): Query<IconQuery>,
) -> ApiResult {
    let source = source_of(&source)?;
    let icon = stored(&deps.db(), source)?
        .ok_or_else(|| Error::NotFound(format!("no icon stored for {source}")))?;
    let etag = format!("\"{}\"", icon.sha);
    let not_modified = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        == Some(etag.as_str());
    let mut response = if not_modified {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        response
    } else {
        let mut response = Response::new(Body::from(icon.bytes));
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, header_value(&icon.mime)?);
        response
    };
    let cache = if v.as_deref() == Some(icon.sha.as_str()) {
        "private, max-age=31536000, immutable"
    } else {
        "private, no-cache"
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    headers.insert(header::ETAG, header_value(&etag)?);
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // Opened on its own, it still runs nothing in the panel's origin.
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    Ok(response)
}

/// The upload's bytes once they are what they claim: a PNG, JPEG or WebP by their first bytes, of the declared type
/// when it declares one.
fn checked_upload(headers: &HeaderMap, bytes: &[u8]) -> Result<&'static str, ApiError> {
    let declared = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|value| value.starts_with("image/"));
    match sniff_image(bytes) {
        Some(mime) if declared.as_deref().is_none_or(|declared| declared == mime) => Ok(mime),
        _ => Err(ApiError::invalid(format!(
            "the icon is not {}: a PNG, JPEG or WebP picture only",
            declared.as_deref().unwrap_or("a picture")
        ))),
    }
}

/// Store a source's icon in place of any before it: PNG, JPEG or WebP bytes, at most 512 KiB.
#[utoipa::path(
    put,
    path = "/sources/{source}/icon",
    tag = "sources",
    params(("source" = inline(schema::IconSource), Path)),
    request_body(content((schema::ImageBytes = "image/png"), (schema::ImageBytes = "image/jpeg"), (schema::ImageBytes = "image/webp"))),
    responses(
        (status = 200, description = "The icon stored in place of any before it", body = schema::SourceIcon),
        (status = 400, description = "Not a scout source, not a PNG, JPEG or WebP picture of the declared type (an SVG is refused), or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 413, description = "Over 512 KiB", body = crate::Problem)
    )
)]
async fn icon_set(
    State(deps): State<Shared>,
    _caller: Caller,
    headers: HeaderMap,
    Path(SourcePath { source }): Path<SourcePath>,
    RawBody(bytes): RawBody<ICON_MAX>,
) -> ApiResult {
    let source = source_of(&source)?;
    let mime = checked_upload(&headers, &bytes)?;
    let stored = set(&deps.db(), source, mime, &bytes, deps.now())?;
    ok(json!({"source": source, "url": stored.url}))
}

/// Drop a source's icon, so its logo shows again.
#[utoipa::path(
    delete,
    path = "/sources/{source}/icon",
    tag = "sources",
    params(("source" = inline(schema::IconSource), Path)),
    responses(
        (status = 200, description = "The uploaded icon gone, the logo back", body = schema::SourceIconReset),
        (status = 400, description = "Not a scout source, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No icon uploaded for this source", body = crate::Problem)
    )
)]
async fn icon_reset(
    State(deps): State<Shared>,
    _caller: Caller,
    Path(SourcePath { source }): Path<SourcePath>,
) -> ApiResult {
    let source = source_of(&source)?;
    if !reset(&deps.db(), source)? {
        return Err(Error::NotFound(format!("no icon stored for {source}")).into());
    }
    ok(json!({"source": source, "url": null}))
}
