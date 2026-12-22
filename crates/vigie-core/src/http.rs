//! HTTP for every source Vigie reads: one JSON client, one error that carries the status, the
//! body's reason and the `Retry-After` header, and the two encodings the sources share (a query string, an SSE reply's
//! JSON). No config, no secrets, no retry policy: those belong to the caller.
//!
//! The pure helpers are always built; [`HttpClient`] is under `rt`. The client also carries the tests' fetch guard:
//! under `VIGIE_UNDER_TEST` it refuses unmounted Unix sockets and POST or PUT to unmounted hosts off loopback.
//! [`JSON_HEADERS`] is the one `content-type` pair a JSON request or reply carries.

use crate::json::{js_trim, slice_utf16};
use serde_json::Value;

/// The one JSON content type: header names and values are compared case-insensitively, so one spelling serves all.
pub const JSON_CONTENT_TYPE: &str = "application/json";

/// A JSON request's headers, to pass as they are or extend (`ntfy`'s `Authorization`).
pub const JSON_HEADERS: [(&str, &str); 1] = [("content-type", JSON_CONTENT_TYPE)];

/// Whether a method only reads: GET and HEAD. OPTIONS is not one.
pub fn is_safe_method(method: &str) -> bool {
    method == "GET" || method == "HEAD"
}

/// What an error body says: its message, and the machine reason when it names one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiErrorBody {
    pub message: String,
    pub reason: Option<String>,
}

/// The most of a body an error message quotes, in UTF-16 units (`text.slice(0, 300)`).
const BODY_QUOTE_MAX: usize = 300;

/// Google's `{error:{message, errors:[{reason}]}}`, or the OAuth endpoint's `{error, error_description}`; a body in
/// neither shape is quoted (300 UTF-16 units); an empty body is `None`.
pub fn api_error_body(raw: &str) -> Option<ApiErrorBody> {
    let text = js_trim(raw);
    if text.is_empty() {
        return None;
    }
    let quoted = || slice_utf16(text, BODY_QUOTE_MAX).to_owned();
    let parsed: Option<Value> = serde_json::from_str(text).ok();
    match parsed.as_ref().and_then(|parsed| parsed.get("error")) {
        Some(Value::String(error)) => {
            let message = match parsed.as_ref().and_then(|p| p.get("error_description")) {
                Some(Value::String(described)) => described.clone(),
                _ => error.clone(),
            };
            Some(ApiErrorBody {
                message,
                reason: Some(error.clone()),
            })
        }
        Some(held @ (Value::Object(_) | Value::Array(_))) => {
            let message = match held.get("message") {
                Some(Value::String(message)) => message.clone(),
                _ => quoted(),
            };
            let reason = match held.get("errors") {
                Some(Value::Array(errors)) => errors
                    .first()
                    .and_then(|first| first.get("reason"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                _ => None,
            };
            Some(ApiErrorBody { message, reason })
        }
        // Not JSON, or no `error`: the body is still the best diagnosis available.
        _ => Some(ApiErrorBody {
            message: quoted(),
            reason: None,
        }),
    }
}

/// A non-2xx reply from an HTTP source; `retry_after` is the header, when the source sent one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpError {
    pub status: u16,
    pub retry_after: Option<String>,
    /// Google's machine reason (`rateLimitExceeded`, `accessNotConfigured`, …), when the body named one.
    pub reason: Option<String>,
    pub message: String,
}

impl HttpError {
    /// `HTTP Error <status>`, then `: <message>` and ` (<reason>)` when the body gave them.
    pub fn new(status: u16, retry_after: Option<String>, body: Option<ApiErrorBody>) -> HttpError {
        match body {
            Some(body) => HttpError {
                status,
                retry_after,
                message: match &body.reason {
                    Some(reason) if !reason.is_empty() => {
                        format!("HTTP Error {status}: {} ({reason})", body.message)
                    }
                    _ => format!("HTTP Error {status}: {}", body.message),
                },
                reason: body.reason,
            },
            None => HttpError {
                status,
                retry_after,
                reason: None,
                message: format!("HTTP Error {status}"),
            },
        }
    }
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HttpError {}

/// `encodeURIComponent`: what it keeps, every other byte of the UTF-8 percent-encoded in uppercase hex.
pub fn encode_uri_component(text: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            // Writing to a String cannot fail.
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// `urllib.parse.urlencode` for a query string, each side `encodeURIComponent`-encoded.
pub fn urlencode(params: &[(&str, &str)]) -> String {
    params
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                encode_uri_component(key),
                encode_uri_component(value)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Python's `_sse_json`: a JSON body, or the last `data:` line of an SSE reply.
pub fn sse_json(raw: &str) -> Result<Value, serde_json::Error> {
    let trimmed = raw.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let text = if trimmed.starts_with("event:") || trimmed.starts_with("data:") {
        raw.split('\n')
            .filter_map(|line| line.strip_prefix("data:"))
            .next_back()
            .unwrap_or("")
    } else {
        raw
    };
    serde_json::from_str(text)
}

#[cfg(feature = "rt")]
pub use client::{
    HostFuture, HostRequest, HttpClient, HttpFailure, InProcessHost, RawReply, Reply, mount_host,
};

#[cfg(feature = "rt")]
mod client {
    use super::{HttpError, api_error_body};
    use crate::{Env, Error};
    use serde_json::Value;
    use std::time::Duration;

    /// Why a request gave no JSON.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum HttpFailure {
        /// A non-2xx reply.
        Status(HttpError),
        /// No reply (DNS, connect, TLS, timeout), an unparseable URL, or a 2xx body that is not JSON.
        Transport(String),
        /// The test guard stopped the request before any connection.
        Refused(String),
    }

    impl std::fmt::Display for HttpFailure {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                HttpFailure::Status(error) => error.fmt(f),
                HttpFailure::Transport(text) | HttpFailure::Refused(text) => f.write_str(text),
            }
        }
    }

    impl std::error::Error for HttpFailure {}

    /// A request that got no reply, its causes joined (`error sending request for url (…): client error (Connect):
    /// tcp connect error: Connection refused …`): reqwest's own text stops at the first, the same for DNS, connect
    /// and TLS failures.
    fn transport(e: &reqwest::Error) -> HttpFailure {
        let mut text = e.to_string();
        let mut cause = std::error::Error::source(e);
        while let Some(c) = cause {
            let shown = c.to_string();
            if !text.ends_with(&shown) {
                text = format!("{text}: {shown}");
            }
            cause = c.source();
        }
        HttpFailure::Transport(text)
    }

    /// A reply of any status, unparsed: what [`HttpClient::raw`] answers.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct RawReply {
        pub status: u16,
        /// Every header, its name lower-cased (as reqwest gives it), in the order received.
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    /// A reply as it came, whatever its status: what a caller reads that must never quote the whole body.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Reply {
        pub status: u16,
        /// The `Retry-After` header, when the source sent one.
        pub retry_after: Option<String>,
        /// The body, lossy UTF-8.
        pub body: String,
    }

    impl Reply {
        /// A 2xx status (`Response.ok`).
        pub fn ok(&self) -> bool {
            (200..300).contains(&self.status)
        }
    }

    /// Whether a test may still POST or PUT to `url`: `localhost`, `127.0.0.1` or `[::1]`.
    pub(super) fn on_loopback(url: &url::Url) -> bool {
        match url.host() {
            Some(url::Host::Domain(name)) => name == "localhost",
            Some(url::Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
            Some(url::Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
            None => false,
        }
    }

    /// One request as an in-process host sees it: the headers' names lower-cased, the body's bytes.
    #[derive(Clone, Debug)]
    pub struct HostRequest {
        pub method: String,
        pub url: url::Url,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }

    impl HostRequest {
        /// The first header called `name` (lower-case).
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find_map(|(key, value)| (key == name).then_some(value.as_str()))
        }
    }

    /// What an in-process host answers.
    pub type HostFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<RawReply, HttpFailure>> + Send>>;

    /// A server that lives in the process: a unit test mounts one under a host name or socket path ([`mount_host`])
    /// and [`HttpClient`] sends matching requests to it without a connection.
    pub trait InProcessHost: Send + Sync {
        fn handle(&self, request: HostRequest) -> HostFuture;
    }

    type Hosts =
        std::sync::Mutex<std::collections::BTreeMap<String, std::sync::Arc<dyn InProcessHost>>>;

    /// The mounted hosts by name: empty outside unit tests, which are the only callers of [`mount_host`].
    fn hosts() -> &'static Hosts {
        static HOSTS: std::sync::OnceLock<Hosts> = std::sync::OnceLock::new();
        HOSTS.get_or_init(Hosts::default)
    }

    /// Serve `host` for requests whose host name or configured Unix socket path equals `key`. A test picks a key no
    /// other test uses.
    pub fn mount_host(key: &str, host: std::sync::Arc<dyn InProcessHost>) {
        hosts()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.to_owned(), host);
    }

    fn mounted(key: &str) -> Option<std::sync::Arc<dyn InProcessHost>> {
        hosts()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    /// A request checked and ready: what [`HttpClient::dispatch`] sends.
    struct Prepared {
        method: String,
        url: url::Url,
        headers: Vec<(String, String)>,
        body: Option<Vec<u8>>,
    }

    /// `httpJson`'s client: Vigie's own User-Agent, a 60 s timeout, the test guard.
    #[derive(Debug, Clone)]
    pub struct HttpClient {
        client: reqwest::Client,
        /// The in-process key for a socket client, independent of the request URL's host.
        socket: Option<std::sync::Arc<str>>,
        guarded: bool,
    }

    impl HttpClient {
        pub fn new(env: &Env) -> Result<HttpClient, Error> {
            HttpClient::build(env, None, true)
        }

        /// [`HttpClient::new`] whose connections give up after `connect`.
        pub fn with_connect_timeout(env: &Env, connect: Duration) -> Result<HttpClient, Error> {
            HttpClient::build(env, Some(connect), true)
        }

        /// [`HttpClient::new`] that never follows a redirect: a 3xx is the answer. A signed delivery must reach the
        /// URL it was configured with, never a GET without its body nor another host.
        pub fn without_redirects(env: &Env) -> Result<HttpClient, Error> {
            HttpClient::build(env, None, false)
        }

        /// A client that connects only to the given Unix socket, without proxies or redirects. Under
        /// `VIGIE_UNDER_TEST` the socket path must be mounted with [`mount_host`]; the URL host is not used as a key.
        pub fn with_unix_socket(
            env: &Env,
            path: &str,
            connect: Duration,
        ) -> Result<HttpClient, Error> {
            let builder = Self::builder()
                .unix_socket(path)
                .connect_timeout(connect)
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none());
            Self::from_builder(env, builder, Some(path.into()))
        }

        fn builder() -> reqwest::ClientBuilder {
            reqwest::Client::builder()
                .user_agent("vigie/1")
                .timeout(Duration::from_secs(60))
        }

        fn build(
            env: &Env,
            connect: Option<Duration>,
            follow_redirects: bool,
        ) -> Result<HttpClient, Error> {
            let mut builder = Self::builder();
            if !follow_redirects {
                builder = builder.redirect(reqwest::redirect::Policy::none());
            }
            if let Some(connect) = connect {
                builder = builder.connect_timeout(connect);
            }
            Self::from_builder(env, builder, None)
        }

        fn from_builder(
            env: &Env,
            builder: reqwest::ClientBuilder,
            socket: Option<std::sync::Arc<str>>,
        ) -> Result<HttpClient, Error> {
            Ok(HttpClient {
                client: builder.build().map_err(Error::internal)?,
                socket,
                guarded: env.get("VIGIE_UNDER_TEST").is_some(),
            })
        }

        /// `httpJson`: GET without a body, POST with one; a non-2xx answer is [`HttpFailure::Status`].
        pub async fn json(
            &self,
            url: &str,
            headers: &[(&str, &str)],
            body: Option<String>,
        ) -> Result<Value, HttpFailure> {
            let method = if body.is_some() { "POST" } else { "GET" };
            self.request(method, url, headers, body).await
        }

        /// [`HttpClient::json`] with any method; `headers` override the User-Agent.
        pub async fn request(
            &self,
            method: &str,
            url: &str,
            headers: &[(&str, &str)],
            body: Option<String>,
        ) -> Result<Value, HttpFailure> {
            let prepared = Self::prepare(method, url, headers, body.map(String::into_bytes))?;
            let reply = self.dispatch(prepared, None).await?;
            if !(200..300).contains(&reply.status) {
                let retry_after = reply
                    .headers
                    .iter()
                    .find_map(|(name, value)| (name == "retry-after").then(|| value.clone()));
                return Err(HttpFailure::Status(HttpError::new(
                    reply.status,
                    retry_after,
                    api_error_body(&reply.body),
                )));
            }
            serde_json::from_str(&reply.body).map_err(|e| HttpFailure::Transport(e.to_string()))
        }

        /// One request whose reply, of any status, comes back unparsed with its headers: for a client that reads its
        /// own error envelope or a header. The test guard applies; `timeout` replaces the client's 60 s for this one.
        pub async fn raw(
            &self,
            method: &str,
            url: &str,
            headers: &[(&str, &str)],
            body: Option<String>,
            timeout: Option<Duration>,
        ) -> Result<RawReply, HttpFailure> {
            let prepared = Self::prepare(method, url, headers, body.map(String::into_bytes))?;
            self.dispatch(prepared, timeout).await
        }

        /// [`HttpClient::raw`] with a binary body: what a tar is posted as. The test guard applies.
        pub async fn raw_bytes(
            &self,
            method: &str,
            url: &str,
            headers: &[(&str, &str)],
            body: Vec<u8>,
            timeout: Option<Duration>,
        ) -> Result<RawReply, HttpFailure> {
            let prepared = Self::prepare(method, url, headers, Some(body))?;
            self.dispatch(prepared, timeout).await
        }

        /// One request, its reply whatever the status (`fetch`), with only its `Retry-After` header kept;
        /// `timeout` replaces the client's 60 s for this call. Only the test guard and the transport fail it.
        pub async fn send(
            &self,
            method: &str,
            url: &str,
            headers: &[(&str, &str)],
            body: Option<String>,
            timeout: Option<Duration>,
        ) -> Result<Reply, HttpFailure> {
            let raw = self.raw(method, url, headers, body, timeout).await?;
            let retry_after = raw
                .headers
                .into_iter()
                .find_map(|(name, value)| (name == "retry-after").then_some(value));
            Ok(Reply {
                status: raw.status,
                retry_after,
                body: raw.body,
            })
        }

        /// The request for `method` on `url`, before the transport and test guard are applied.
        fn prepare(
            method: &str,
            url: &str,
            headers: &[(&str, &str)],
            body: Option<Vec<u8>>,
        ) -> Result<Prepared, HttpFailure> {
            let method = method.to_ascii_uppercase();
            let parsed =
                url::Url::parse(url).map_err(|e| HttpFailure::Transport(format!("{url}: {e}")))?;
            Ok(Prepared {
                method,
                url: parsed,
                headers: headers
                    .iter()
                    .map(|(name, value)| (name.to_ascii_lowercase(), (*value).to_owned()))
                    .collect(),
                body,
            })
        }

        /// Send to a mounted host when present, else use the configured transport if the test guard allows it.
        async fn dispatch(
            &self,
            prepared: Prepared,
            timeout: Option<Duration>,
        ) -> Result<RawReply, HttpFailure> {
            let key = self.socket.as_deref().or_else(|| prepared.url.host_str());
            if let Some(host) = key.and_then(mounted) {
                let request = HostRequest {
                    method: prepared.method,
                    url: prepared.url,
                    headers: prepared.headers,
                    body: prepared.body.unwrap_or_default(),
                };
                let limit = timeout.unwrap_or(Duration::from_secs(60));
                return tokio::time::timeout(limit, host.handle(request))
                    .await
                    .unwrap_or_else(|_| {
                        Err(HttpFailure::Transport("operation timed out".to_owned()))
                    });
            }
            if self.guarded {
                if let Some(path) = self.socket.as_deref() {
                    return Err(HttpFailure::Refused(format!(
                        "a test must not connect to an unmounted Unix socket: {path}"
                    )));
                }
                let method = &prepared.method;
                if (method == "POST" || method == "PUT") && !on_loopback(&prepared.url) {
                    return Err(HttpFailure::Refused(format!(
                        "a test must not {method} to {}: serve a fake on 127.0.0.1 and point the config at it",
                        prepared.url.origin().ascii_serialization()
                    )));
                }
            }
            let method = reqwest::Method::from_bytes(prepared.method.as_bytes())
                .map_err(|e| HttpFailure::Transport(e.to_string()))?;
            let mut request = self.client.request(method, prepared.url);
            for (name, value) in &prepared.headers {
                request = request.header(name.as_str(), value.as_str());
            }
            if let Some(body) = prepared.body {
                request = request.body(body);
            }
            if let Some(timeout) = timeout {
                request = request.timeout(timeout);
            }
            let res = request.send().await.map_err(|e| transport(&e))?;
            let status = res.status().as_u16();
            let headers = res
                .headers()
                .iter()
                .map(|(name, value)| {
                    (
                        name.as_str().to_owned(),
                        String::from_utf8_lossy(value.as_bytes()).into_owned(),
                    )
                })
                .collect();
            let body = res.text().await.map_err(|e| transport(&e))?;
            Ok(RawReply {
                status,
                headers,
                body,
            })
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    //! New tests for the helpers (the TS module had no test of its own), plus the TS isolation test's "refuses a POST
    //! or PUT to any host but loopback" case, its `fetch` half: the guard now lives in [`HttpClient`]. Its `notify()`
    //! half is `tests/notify.rs`'s (`failed: a test must not POST to …`).

    use super::{ApiErrorBody, HttpError, api_error_body, is_safe_method, sse_json, urlencode};
    use serde_json::json;

    #[test]
    fn only_get_and_head_are_safe() {
        assert!(is_safe_method("GET"));
        assert!(is_safe_method("HEAD"));
        assert!(!is_safe_method("OPTIONS"));
        assert!(!is_safe_method("get"));
    }

    #[test]
    fn urlencode_keeps_what_encode_uri_component_keeps() {
        assert_eq!(
            urlencode(&[("q", "a b&c=d"), ("x", "-_.!~*'()"), ("é", "👍/?#+")]),
            "q=a%20b%26c%3Dd&x=-_.!~*'()&%C3%A9=%F0%9F%91%8D%2F%3F%23%2B"
        );
        assert_eq!(urlencode(&[]), "");
    }

    #[test]
    fn sse_json_reads_plain_json_or_the_last_data_line() {
        assert_eq!(sse_json(r#"{"a": 1}"#).unwrap(), json!({"a": 1}));
        assert_eq!(
            sse_json("data: {\"a\": 1}\n\ndata: {\"a\": 2}\n").unwrap(),
            json!({"a": 2})
        );
        assert_eq!(
            sse_json("  event: message\ndata: [1, 2]\n\n").unwrap(),
            json!([1, 2])
        );
        assert!(sse_json("event: ping\n\n").is_err());
        assert!(sse_json("not json").is_err());
    }

    #[test]
    fn api_error_body_reads_googles_shape() {
        let raw = r#"{"error": {"code": 403, "message": "Daily Limit Exceeded", "errors": [{"reason": "dailyLimitExceeded"}]}}"#;
        assert_eq!(
            api_error_body(raw),
            Some(ApiErrorBody {
                message: "Daily Limit Exceeded".to_owned(),
                reason: Some("dailyLimitExceeded".to_owned()),
            })
        );
        // An error object without a message quotes the body; without `errors`, no reason.
        let bare = r#"{"error": {"code": 500}}"#;
        assert_eq!(
            api_error_body(bare),
            Some(ApiErrorBody {
                message: bare.to_owned(),
                reason: None,
            })
        );
    }

    #[test]
    fn api_error_body_reads_the_oauth_shape() {
        assert_eq!(
            api_error_body(
                r#"{"error": "invalid_grant", "error_description": "Token has been expired or revoked."}"#
            ),
            Some(ApiErrorBody {
                message: "Token has been expired or revoked.".to_owned(),
                reason: Some("invalid_grant".to_owned()),
            })
        );
        assert_eq!(
            api_error_body(r#"{"error": "invalid_client"}"#),
            Some(ApiErrorBody {
                message: "invalid_client".to_owned(),
                reason: Some("invalid_client".to_owned()),
            })
        );
    }

    #[test]
    fn api_error_body_quotes_a_body_that_is_not_json() {
        assert_eq!(api_error_body("  \n "), None);
        assert_eq!(
            api_error_body(" <html>Bad Gateway</html>\n"),
            Some(ApiErrorBody {
                message: "<html>Bad Gateway</html>".to_owned(),
                reason: None,
            })
        );
        let long = "é".repeat(400);
        let quoted = api_error_body(&long).unwrap().message;
        assert_eq!(quoted.chars().count(), 300);
        // Astral characters count two UTF-16 units each.
        let astral = api_error_body(&"👍".repeat(200)).unwrap().message;
        assert_eq!(astral.chars().count(), 150);
        // JS `trim` keeps U+0085 (not JS whitespace), so `JSON.parse` fails and the body is quoted.
        let nel = "\u{85}{\"error\":\"x\"}";
        assert_eq!(
            api_error_body(nel),
            Some(ApiErrorBody {
                message: nel.to_owned(),
                reason: None,
            })
        );
    }

    #[test]
    fn http_error_message_forms() {
        let bare = HttpError::new(502, None, None);
        assert_eq!(bare.to_string(), "HTTP Error 502");
        assert_eq!(bare.reason, None);
        let plain = HttpError::new(
            500,
            None,
            Some(ApiErrorBody {
                message: "boom".to_owned(),
                reason: None,
            }),
        );
        assert_eq!(plain.message, "HTTP Error 500: boom");
        let reasoned = HttpError::new(
            429,
            Some("30".to_owned()),
            Some(ApiErrorBody {
                message: "slow down".to_owned(),
                reason: Some("rateLimitExceeded".to_owned()),
            }),
        );
        assert_eq!(
            reasoned.message,
            "HTTP Error 429: slow down (rateLimitExceeded)"
        );
        assert_eq!(reasoned.reason.as_deref(), Some("rateLimitExceeded"));
        assert_eq!(reasoned.retry_after.as_deref(), Some("30"));
    }

    #[cfg(feature = "rt")]
    mod client {
        use super::super::client::{RawReply, on_loopback};
        use super::super::{
            HostFuture, HostRequest, HttpClient, HttpFailure, InProcessHost, mount_host,
        };
        use crate::Env;
        use serde_json::json;
        use std::sync::{Arc, Mutex};

        fn runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        }

        #[test]
        fn loopback_is_localhost_and_the_two_loopback_addresses() {
            for (url, loopback) in [
                ("http://127.0.0.1:1/", true),
                ("http://localhost:1/", true),
                ("http://[::1]:1/", true),
                ("http://[::2]:1/", false),
                ("http://127.0.0.2:1/", false),
                ("https://ntfy.invalid/", false),
            ] {
                let parsed = url::Url::parse(url).unwrap();
                assert_eq!(on_loopback(&parsed), loopback, "{url}");
            }
        }

        #[test]
        fn a_test_may_not_post_or_put_off_loopback() {
            let client = HttpClient::new(&Env::empty().with("VIGIE_UNDER_TEST", "1")).unwrap();
            runtime().block_on(async {
                // `.invalid` never resolves: had the guard let it through, the failure would be DNS, not the guard's.
                let posted = client
                    .json("https://ntfy.invalid/", &[], Some("{}".to_owned()))
                    .await;
                match posted {
                    Err(HttpFailure::Refused(text)) => {
                        assert!(
                            text.starts_with("a test must not POST to https://ntfy.invalid"),
                            "{text}"
                        );
                    }
                    other => panic!("{other:?}"),
                }
                let put = client
                    .request("PUT", "https://ntfy.invalid/t", &[], None)
                    .await;
                match put {
                    Err(HttpFailure::Refused(text)) => {
                        assert!(text.starts_with("a test must not PUT"), "{text}");
                    }
                    other => panic!("{other:?}"),
                }
            });
        }

        /// An in-process host that answers every request `answer` and keeps the last one it saw.
        struct Once {
            answer: RawReply,
            seen: Arc<Mutex<Option<HostRequest>>>,
        }

        impl InProcessHost for Once {
            fn handle(&self, request: HostRequest) -> HostFuture {
                *self.seen.lock().unwrap() = Some(request);
                Box::pin(std::future::ready(Ok(self.answer.clone())))
            }
        }

        /// A host that never answers.
        struct Hangs;

        impl InProcessHost for Hangs {
            fn handle(&self, _: HostRequest) -> HostFuture {
                Box::pin(std::future::pending())
            }
        }

        fn reply(status: u16, headers: &[(&str, &str)], body: &str) -> RawReply {
            RawReply {
                status,
                headers: headers
                    .iter()
                    .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                    .collect(),
                body: body.to_owned(),
            }
        }

        /// Mount `answer` under `name`: its URL and the request it will have seen.
        fn serve_once(name: &str, answer: RawReply) -> (String, Arc<Mutex<Option<HostRequest>>>) {
            let seen = Arc::new(Mutex::new(None));
            mount_host(
                name,
                Arc::new(Once {
                    answer,
                    seen: Arc::clone(&seen),
                }),
            );
            (format!("http://{name}/path?q=1"), seen)
        }

        #[test]
        fn a_mounted_host_gets_the_request_with_lower_cased_headers_and_posts_are_let_through_under_test()
         {
            let (url, seen) = serve_once(
                "json-ok.fake",
                reply(200, &[("content-type", "application/json")], r#"{"a": 1}"#),
            );
            let client = HttpClient::new(&Env::empty().with("VIGIE_UNDER_TEST", "1")).unwrap();
            let got =
                runtime().block_on(client.json(&url, &[("X-Test", "yes")], Some("{}".to_owned())));
            assert_eq!(got, Ok(json!({"a": 1})));
            let request = seen.lock().unwrap().take().unwrap();
            assert_eq!(request.method, "POST");
            assert_eq!(request.url.path(), "/path");
            assert_eq!(request.url.query(), Some("q=1"));
            assert_eq!(request.header("x-test"), Some("yes"));
            assert_eq!(request.body, b"{}");
        }

        #[test]
        fn a_guarded_socket_client_does_not_use_a_mount_for_the_url_host() {
            let (url, _) = serve_once("unmounted-socket-origin.fake", reply(200, &[], "{}"));
            let client = HttpClient::with_unix_socket(
                &Env::empty().with("VIGIE_UNDER_TEST", "1"),
                "/never-mounted.socket",
                std::time::Duration::from_secs(5),
            )
            .unwrap();
            let got = runtime().block_on(client.json(&url, &[], None));
            assert!(matches!(got, Err(HttpFailure::Refused(_))), "{got:?}");
        }

        #[test]
        fn a_2xx_body_that_is_not_json_is_a_transport_failure() {
            let (url, _) = serve_once("not-json.fake", reply(200, &[], "<html>"));
            let client = HttpClient::new(&Env::empty()).unwrap();
            let got = runtime().block_on(client.json(&url, &[], None));
            assert!(matches!(got, Err(HttpFailure::Transport(_))), "{got:?}");
        }

        #[test]
        fn a_non_2xx_reply_is_an_http_error_with_reason_and_retry_after() {
            let (url, _) = serve_once(
                "slow.fake",
                reply(
                    429,
                    &[("retry-after", "30")],
                    "{\"error\": {\"message\": \"slow\", \"errors\": [{\"reason\": \"rate\"}]}}  ",
                ),
            );
            let client = HttpClient::new(&Env::empty()).unwrap();
            let got = runtime().block_on(client.json(&url, &[], None));
            match got {
                Err(HttpFailure::Status(error)) => {
                    assert_eq!(error.status, 429);
                    assert_eq!(error.retry_after.as_deref(), Some("30"));
                    assert_eq!(error.reason.as_deref(), Some("rate"));
                    assert_eq!(error.message, "HTTP Error 429: slow (rate)");
                }
                other => panic!("{other:?}"),
            }
        }

        #[test]
        fn send_answers_a_refusal_as_it_came() {
            let (url, seen) = serve_once(
                "refusal.fake",
                reply(
                    401,
                    &[("content-type", "application/json"), ("retry-after", "7")],
                    r#"{"error": "unauthorized_client"}"#,
                ),
            );
            let client = HttpClient::new(&Env::empty().with("VIGIE_UNDER_TEST", "1")).unwrap();
            let got = runtime().block_on(client.send(
                "post",
                &url,
                &[],
                Some("a=b".to_owned()),
                Some(std::time::Duration::from_secs(5)),
            ));
            let reply = got.unwrap();
            assert_eq!(
                (
                    reply.status,
                    reply.ok(),
                    reply.retry_after.as_deref(),
                    reply.body.as_str()
                ),
                (401, false, Some("7"), r#"{"error": "unauthorized_client"}"#)
            );
            assert_eq!(seen.lock().unwrap().take().unwrap().method, "POST");
            let off = runtime().block_on(client.send(
                "POST",
                "https://oauth2.invalid/token",
                &[],
                None,
                None,
            ));
            assert!(matches!(off, Err(HttpFailure::Refused(_))), "{off:?}");
        }

        #[test]
        fn raw_answers_any_status_with_its_headers_and_body_and_keeps_the_guard() {
            let (url, _) = serve_once(
                "raw.fake",
                reply(
                    404,
                    &[("mcp-session-id", "abc")],
                    r#"{"error": {"code": "unknown_agent", "message": "no agent Ann"}}"#,
                ),
            );
            let client = HttpClient::new(&Env::empty().with("VIGIE_UNDER_TEST", "1")).unwrap();
            let got = runtime()
                .block_on(client.raw(
                    "post",
                    &url,
                    &[],
                    Some("{}".to_owned()),
                    Some(std::time::Duration::from_secs(5)),
                ))
                .unwrap();
            let RawReply {
                status,
                headers,
                body,
            } = got;
            assert_eq!(status, 404);
            assert!(
                headers.contains(&("mcp-session-id".to_owned(), "abc".to_owned())),
                "{headers:?}"
            );
            assert_eq!(
                body,
                r#"{"error": {"code": "unknown_agent", "message": "no agent Ann"}}"#
            );
            let refused =
                runtime().block_on(client.raw("PUT", "https://raven.invalid/", &[], None, None));
            assert!(
                matches!(&refused, Err(HttpFailure::Refused(text)) if text.starts_with("a test must not PUT")),
                "{refused:?}"
            );
        }

        #[test]
        fn raw_bytes_carries_a_binary_body() {
            let (url, seen) = serve_once("bytes.fake", reply(200, &[], "ok"));
            let client = HttpClient::new(&Env::empty()).unwrap();
            runtime()
                .block_on(client.raw_bytes("PUT", &url, &[], vec![0, 255, 7], None))
                .unwrap();
            assert_eq!(seen.lock().unwrap().take().unwrap().body, [0, 255, 7]);
        }

        #[test]
        fn a_host_that_outlasts_the_timeout_is_a_transport_failure() {
            mount_host("hangs.fake", Arc::new(Hangs));
            let client = HttpClient::new(&Env::empty()).unwrap();
            let got = runtime().block_on(client.raw(
                "GET",
                "http://hangs.fake/",
                &[],
                None,
                Some(std::time::Duration::from_millis(20)),
            ));
            assert!(matches!(got, Err(HttpFailure::Transport(_))), "{got:?}");
        }

        #[test]
        fn a_url_that_does_not_parse_is_a_transport_failure() {
            let client = HttpClient::new(&Env::empty()).unwrap();
            let got = runtime().block_on(client.raw("GET", "not a url", &[], None, None));
            assert!(matches!(got, Err(HttpFailure::Transport(_))), "{got:?}");
        }
    }
}
