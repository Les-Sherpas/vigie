//! The routes' typed extractors: a JSON body, the query and the path decoded into the types the document declares
//! ([`super::schema`]), every misfit a 400 `{error}` in serde's words, a body over its cap a 413. The checks serde has
//! no attribute for (a length, a count, a range) are the `deserialize_with` functions below, named beside the
//! `#[schema]` bound they enforce.

use axum::body::Bytes;
use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};

use crate::caps::{BODY_MAX, read};
use crate::error::ApiError;

/// A JSON body decoded into `T`, at most [`BODY_MAX`]. An empty body reads as `{}`; unknown keys are dropped unless
/// `T` denies them.
#[derive(Debug, Clone)]
pub struct Json<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Json<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, _: &S) -> Result<Json<T>, ApiError> {
        let body = read(req.into_body(), BODY_MAX, "the body").await?;
        decode(&body).map(Json)
    }
}

/// A JSON body as [`Json`] decodes it.
pub fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    let text: &[u8] = if body.iter().all(u8::is_ascii_whitespace) {
        b"{}"
    } else {
        body
    };
    let mut json = serde_json::Deserializer::from_slice(text);
    serde_path_to_error::deserialize(&mut json).map_err(|e| {
        let at = e.path().to_string();
        let e = e.into_inner();
        if e.is_syntax() || e.is_eof() {
            ApiError::invalid("Malformed JSON in request body")
        } else if at == "." {
            ApiError::invalid(e.to_string())
        } else {
            ApiError::invalid(format!("{at}: {e}"))
        }
    })
}

/// A body as sent, at most `CAP` bytes: a route that reads it in its own words (a prompt's text, an icon's bytes).
#[derive(Debug, Clone)]
pub struct RawBody<const CAP: usize>(pub Bytes);

impl<S: Send + Sync, const CAP: usize> FromRequest<S> for RawBody<CAP> {
    type Rejection = ApiError;

    async fn from_request(req: Request, _: &S) -> Result<RawBody<CAP>, ApiError> {
        read(req.into_body(), CAP, "the body").await.map(RawBody)
    }
}

/// A query's pairs, decoded, each key's first value alone (as `URLSearchParams.get` reads it).
pub fn first_pairs(query: Option<&str>) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> =
        serde_urlencoded::from_str(query.unwrap_or_default()).unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    pairs.retain(|(k, _)| seen.insert(k.clone()));
    pairs
}

/// The query decoded into `T`, a repeated key read as its first value.
#[derive(Debug, Clone)]
pub struct Query<T>(pub T);

impl<T: DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for Query<T> {
    type Rejection = ApiError;

    fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> impl Future<Output = Result<Query<T>, ApiError>> + Send {
        let pairs = first_pairs(parts.uri.query());
        std::future::ready(
            serde_urlencoded::to_string(&pairs)
                .map_err(|e| ApiError::invalid(e.to_string()))
                .and_then(|query| {
                    serde_urlencoded::from_str(&query)
                        .map(Query)
                        .map_err(|e| ApiError::invalid(format!("the query does not fit: {e}")))
                }),
        )
    }
}

/// The path parameters decoded into `T`.
#[derive(Debug, Clone)]
pub struct Path<T>(pub T);

impl<T: DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for Path<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Path<T>, ApiError> {
        axum::extract::Path::<T>::from_request_parts(parts, state)
            .await
            .map(|p| Path(p.0))
            .map_err(|e| ApiError::invalid(e.body_text()))
    }
}

/// `text`'s length as JavaScript's `.length` counts it, in UTF-16 units: the web's own checks (zod) count the same
/// way, so a text one side takes the other never refuses.
fn length<E: serde::de::Error>(text: &str, min: usize, max: usize) -> Result<(), E> {
    let n = text.encode_utf16().count();
    if n < min {
        return Err(E::custom(format!(
            "too short: expected at least {min} character(s), got {n}"
        )));
    }
    if n > max {
        return Err(E::custom(format!(
            "too long: expected at most {max} character(s), got {n}"
        )));
    }
    Ok(())
}

/// A string of `MIN..=MAX` UTF-16 units (`minLength`, `maxLength`).
pub fn text<'de, D: Deserializer<'de>, const MIN: usize, const MAX: usize>(
    d: D,
) -> Result<String, D::Error> {
    let text = String::deserialize(d)?;
    length(&text, MIN, MAX)?;
    Ok(text)
}

/// An optional field that is not nullable: absent reads `None` (with `#[serde(default)]`, which skips this), present
/// must be a `T`, so an explicit `null` is refused as the document says.
pub fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// An absent string, or one of `MIN..=MAX` UTF-16 units; `null` is refused.
pub fn opt_text<'de, D: Deserializer<'de>, const MIN: usize, const MAX: usize>(
    d: D,
) -> Result<Option<String>, D::Error> {
    let text = String::deserialize(d)?;
    length(&text, MIN, MAX)?;
    Ok(Some(text))
}

/// A list of `MIN..=MAX` strings, each of `LEN_MIN..=LEN_MAX` characters.
pub fn texts<
    'de,
    D: Deserializer<'de>,
    const MIN: usize,
    const MAX: usize,
    const LEN_MIN: usize,
    const LEN_MAX: usize,
>(
    d: D,
) -> Result<Vec<String>, D::Error> {
    use serde::de::Error as _;
    let items = Vec::<String>::deserialize(d)?;
    if items.len() < MIN || items.len() > MAX {
        let most = if MAX == usize::MAX {
            String::new()
        } else {
            format!(" and at most {MAX}")
        };
        return Err(D::Error::custom(format!(
            "expected at least {MIN}{most} item(s), got {}",
            items.len()
        )));
    }
    for item in &items {
        length(item, LEN_MIN, LEN_MAX)?;
    }
    Ok(items)
}

/// A JSON number that is an integer, as JavaScript's `Number.isInteger` reads one (`5.0` is `5`), within
/// `MIN..=MAX`.
pub fn int<'de, D: Deserializer<'de>, const MIN: i64, const MAX: i64>(
    d: D,
) -> Result<i64, D::Error> {
    use serde::de::Error as _;
    let n = f64::deserialize(d)?;
    if !n.is_finite() || n.fract() != 0.0 {
        return Err(D::Error::custom(format!("expected an integer, got {n}")));
    }
    // An integer value within `i64`'s range reads exactly as its decimal digits.
    let int = format!("{n:.0}")
        .parse::<i64>()
        .map_err(|_| D::Error::custom(format!("out of range: expected {MIN} to {MAX}, got {n}")))?;
    if !(MIN..=MAX).contains(&int) {
        return Err(D::Error::custom(format!(
            "out of range: expected {MIN} to {MAX}, got {int}"
        )));
    }
    Ok(int)
}

/// No upper bound on a length or a count.
pub const ANY: usize = usize::MAX;
/// No upper bound on an integer.
pub const INT_MAX: i64 = i64::MAX;
