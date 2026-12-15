//! The refusals a verb reports instead of crashing, and their exit codes.

use std::path::Path;

use serde_json::{Map, Value};

/// The most of an error's text a db column keeps.
pub const ERROR_TEXT_MAX: usize = 2000;

/// What went wrong. Every variant but [`Error::Internal`] is a refusal: the CLI prints it as JSON on stdout
/// (`{"error": …}`, or `{"needs": …, …detail}`) and exits with its code; nothing was done past that point.
#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// A request refused as stated: exit 1, or the code a narrower refusal names (2 or 3).
    Refused { message: String, exit_code: i32 },
    /// Stopped before acting because a person must choose: `{"needs": …, …detail}`, exit 2.
    NeedsHuman {
        message: String,
        detail: Map<String, Value>,
    },
    /// A source that cannot be read now (missing key, auth refused): reported, never a crash.
    Skipped(String),
    /// What the request names does not exist: the API answers it 404.
    NotFound(String),
    /// A service it needs is not configured or not reachable: the API answers it 503.
    Unavailable(String),
    /// Not a refusal: a bug or a failed syscall, which TS lets crash the process (exit 1).
    Internal(String),
}

impl Error {
    /// A plain refusal, exit 1.
    pub fn refused(message: impl Into<String>) -> Error {
        Error::Refused {
            message: message.into(),
            exit_code: 1,
        }
    }

    /// A refusal with its own exit code (TS subclasses of `Refused` with `exitCode` 2 or 3).
    pub fn refused_with(message: impl Into<String>, exit_code: i32) -> Error {
        Error::Refused {
            message: message.into(),
            exit_code,
        }
    }

    pub fn needs_human(message: impl Into<String>, detail: Map<String, Value>) -> Error {
        Error::NeedsHuman {
            message: message.into(),
            detail,
        }
    }

    /// Anything that is not a refusal, by its text.
    pub fn internal(e: impl std::fmt::Display) -> Error {
        Error::Internal(e.to_string())
    }

    /// An io failure on `path`, naming it (the OS message does not): `<path>: <message>`.
    pub fn io(path: &Path, e: &std::io::Error) -> Error {
        Error::internal(format!("{}: {e}", path.display()))
    }

    pub fn message(&self) -> &str {
        match self {
            Error::Refused { message, .. }
            | Error::NeedsHuman { message, .. }
            | Error::Skipped(message)
            | Error::NotFound(message)
            | Error::Unavailable(message)
            | Error::Internal(message) => message,
        }
    }

    /// The process exit code a verb ends with on this error.
    pub fn exit_code(&self) -> i32 {
        match self {
            Error::Refused { exit_code, .. } => *exit_code,
            Error::NeedsHuman { .. } => 2,
            Error::Skipped(_) | Error::NotFound(_) | Error::Unavailable(_) | Error::Internal(_) => {
                1
            }
        }
    }

    /// Whether the CLI reports it as JSON on stdout (all but `Internal`).
    pub fn is_refusal(&self) -> bool {
        !matches!(self, Error::Internal(_))
    }

    /// The HTTP status a route answers it with, as a core error maps: not found 404,
    /// unavailable 503, a crash 500, any other refusal 409.
    pub fn status(&self) -> u16 {
        match self {
            Error::NotFound(_) => 404,
            Error::Unavailable(_) => 503,
            Error::Internal(_) => 500,
            Error::Refused { .. } | Error::NeedsHuman { .. } | Error::Skipped(_) => 409,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::internal(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Error {
        Error::internal(e)
    }
}

#[cfg(feature = "sqlite")]
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Error {
        Error::internal(e)
    }
}

#[cfg(feature = "axum")]
pub use response::{json_response, problem};

/// The answer every route writes: JSON as the CLI prints it, a failure as `{"error": <text>}`.
#[cfg(feature = "axum")]
mod response {
    use axum::body::Body;
    use axum::http::{HeaderValue, StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use serde_json::{Value, json};

    use super::Error;
    use crate::json::dumps;

    /// A JSON answer: `JSON.stringify(value, undefined, 2)` and a newline, `content-type: application/json`.
    pub fn json_response(status: StatusCode, value: &Value) -> Response {
        let mut response = Response::new(Body::from(format!("{}\n", dumps(value))));
        *response.status_mut() = status;
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        response
    }

    /// A failure: the status, and `{"error": <text>}`.
    pub fn problem(status: StatusCode, error: &str) -> Response {
        json_response(status, &json!({ "error": error }))
    }

    impl IntoResponse for Error {
        fn into_response(self) -> Response {
            let status =
                StatusCode::from_u16(self.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            problem(status, self.message())
        }
    }
}

/// One value out of a fixed list, or the refusal every caller was writing by hand: `<field> <value>: one of a, b, c`.
/// `shown` is the value as the caller wants it printed; `None` prints it JSON-quoted (`JSON.stringify`).
pub fn one_of<'a>(
    value: &str,
    allowed: &[&'a str],
    field: &str,
    shown: Option<&str>,
) -> Result<&'a str, Error> {
    if let Some(found) = allowed.iter().find(|candidate| **candidate == value) {
        return Ok(found);
    }
    let shown = shown.map_or_else(|| Value::from(value).to_string(), str::to_owned);
    Err(Error::refused(format!(
        "{field} {shown}: one of {}",
        allowed.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    use super::{Error, one_of};
    use serde_json::{Map, Value};

    #[test]
    fn one_of_gives_the_allowed_value_or_names_the_list() {
        assert_eq!(one_of("b", &["a", "b"], "--x", None), Ok("b"));
        assert_eq!(
            one_of("c\"", &["a", "b"], "--x", None),
            Err(Error::refused(r#"--x "c\"": one of a, b"#))
        );
        assert_eq!(
            one_of("c", &["a", "b"], "--x", Some("'c'")),
            Err(Error::refused("--x 'c': one of a, b"))
        );
    }

    #[test]
    fn exit_codes_follow_the_refusal_kind() {
        let mut detail = Map::new();
        detail.insert("candidates".into(), Value::from(vec!["A", "B"]));
        let needs = Error::needs_human("pick one", detail.clone());
        assert_eq!((needs.exit_code(), needs.message()), (2, "pick one"));
        assert_eq!(
            needs,
            Error::NeedsHuman {
                message: "pick one".into(),
                detail
            }
        );
        assert_eq!(Error::refused("no").exit_code(), 1);
        assert_eq!(Error::refused_with("busy", 3).exit_code(), 3);
        for e in [
            Error::Skipped("s".into()),
            Error::NotFound("n".into()),
            Error::Unavailable("u".into()),
        ] {
            assert_eq!((e.exit_code(), e.is_refusal()), (1, true));
        }
        let bug = Error::internal("bug");
        assert_eq!(
            (bug.exit_code(), bug.is_refusal(), bug.to_string()),
            (1, false, "bug".to_owned())
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod http_tests {
    use super::Error;
    use serde_json::Map;

    #[test]
    fn each_kind_maps_to_its_http_status() {
        let cases = [
            (Error::refused("no"), 409),
            (Error::refused_with("busy", 3), 409),
            (Error::needs_human("pick", Map::new()), 409),
            (Error::Skipped("s".into()), 409),
            (Error::NotFound("n".into()), 404),
            (Error::Unavailable("u".into()), 503),
            (Error::internal("bug"), 500),
        ];
        for (error, status) in cases {
            assert_eq!(error.status(), status, "{error:?}");
        }
    }

    #[cfg(feature = "axum")]
    #[test]
    fn an_error_answers_its_status_and_the_error_body() {
        use axum::response::IntoResponse as _;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        for (error, status, body) in [
            (
                Error::Unavailable("Mimic unreachable at http://m: refused".into()),
                503,
                "{\n  \"error\": \"Mimic unreachable at http://m: refused\"\n}\n",
            ),
            (
                Error::NotFound("no todo 'x'".into()),
                404,
                "{\n  \"error\": \"no todo 'x'\"\n}\n",
            ),
            (
                Error::refused("todo B is done"),
                409,
                "{\n  \"error\": \"todo B is done\"\n}\n",
            ),
        ] {
            let response = error.into_response();
            assert_eq!(response.status().as_u16(), status);
            assert_eq!(
                response.headers().get("content-type").unwrap(),
                "application/json"
            );
            let bytes = runtime
                .block_on(axum::body::to_bytes(response.into_body(), 1 << 16))
                .unwrap();
            assert_eq!(std::str::from_utf8(&bytes).unwrap(), body);
        }
    }
}
