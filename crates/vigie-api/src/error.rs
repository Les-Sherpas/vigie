//! What a route fails with, in the one error body (`{"error": <text>}`, [`problem`]) and the statuses of spec
//! §3.1: 400 invalid input, 404 not found, 409 refused in the CLI's own words, 413 a body over its cap, 500 internal,
//! 503 unavailable. A core [`Error`] maps as `Error::status` maps it.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use vigie_core::Error;
use vigie_core::errors::{json_response, problem};

/// What a route answers: its response, or the failure the error body writes.
pub type ApiResult = Result<Response, ApiError>;

/// The 200 every read and action answers with: the value as JSON, as the CLI prints it.
pub fn ok(value: impl Serialize) -> ApiResult {
    let value = serde_json::to_value(value).map_err(Error::internal)?;
    Ok(json_response(StatusCode::OK, &value))
}

/// A route's failure.
#[derive(Debug, Clone, PartialEq)]
pub enum ApiError {
    /// The input does not fit its type: 400.
    Invalid(String),
    /// Any other status with its words (413, 400 with a fixed text).
    Http(StatusCode, String),
    /// A core error: not found 404, unavailable 503, a crash 500, any other refusal 409.
    Core(Error),
}

impl From<Error> for ApiError {
    fn from(e: Error) -> ApiError {
        ApiError::Core(e)
    }
}

impl ApiError {
    /// A failure of `status` in these words.
    pub fn http(status: StatusCode, message: impl Into<String>) -> ApiError {
        ApiError::Http(status, message.into())
    }

    /// 400.
    pub fn invalid(message: impl Into<String>) -> ApiError {
        ApiError::Invalid(message.into())
    }

    /// The answer's status.
    pub fn status(&self) -> StatusCode {
        match self {
            ApiError::Invalid(_) => StatusCode::BAD_REQUEST,
            ApiError::Http(status, _) => *status,
            ApiError::Core(e) => {
                StatusCode::from_u16(e.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
            }
        }
    }

    /// The words of the answer.
    pub fn message(&self) -> &str {
        match self {
            ApiError::Invalid(message) | ApiError::Http(_, message) => message,
            ApiError::Core(e) => e.message(),
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        problem(self.status(), self.message())
    }
}

/// A store's refusal of an id or a name it does not hold is a 404 on a route: `Refused` becomes `NotFound`.
pub fn not_found(e: Error) -> Error {
    match e {
        Error::Refused { message, .. } => Error::NotFound(message),
        other => other,
    }
}
