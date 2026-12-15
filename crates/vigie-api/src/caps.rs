//! The body caps of spec §3.1: icons 512 KiB, prompts their length, every other body 64 KiB. A body over its cap is
//! 413 in the error body, whatever its `content-length` says: the stream is counted as it is read.

use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use futures_util::StreamExt as _;
use vigie_store::prompts::TEXT_MAX;

use crate::error::ApiError;

/// Every body but an icon's and a prompt's.
pub const BODY_MAX: usize = 64 * 1024;

/// An icon: PNG, JPEG or WebP bytes.
pub use vigie_scout::icons::ICON_MAX;

/// A prompt's replacement text: as long as the longest override.
pub const PROMPT_MAX: usize = TEXT_MAX;

/// A setting's value body: a prompt row's (`prompt.<id>`) may be as long as a prompt, in JSON's escapes, any other
/// setting's is held to [`BODY_MAX`].
pub fn setting_max(id: &str) -> usize {
    if id.starts_with("prompt.") {
        8 * PROMPT_MAX
    } else {
        BODY_MAX
    }
}

/// `body`'s bytes, at most `cap`: over it, 413 in `what`'s words.
pub async fn read(body: Body, cap: usize, what: &str) -> Result<Bytes, ApiError> {
    let too_large = || {
        ApiError::http(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("{what} is larger than {cap} bytes"),
        )
    };
    let mut stream = body.into_data_stream();
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| ApiError::invalid(format!("the body could not be read: {e}")))?;
        if bytes.len().saturating_add(chunk.len()) > cap {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(bytes))
}
