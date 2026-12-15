//! The subset of reqwest's client these tests use, answered by the router in-process: no socket, no server. A
//! `serve`d router gets a made-up host (`http://api-N.local`), and a request to it runs `Router::oneshot`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::unused_self,
    dead_code
)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use tower::ServiceExt as _;

pub use axum::http::Method;

fn routers() -> &'static Mutex<BTreeMap<String, Router>> {
    static ROUTERS: OnceLock<Mutex<BTreeMap<String, Router>>> = OnceLock::new();
    ROUTERS.get_or_init(Mutex::default)
}

/// Mount `router`: the base URL requests to it use.
pub fn mount(router: Router) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let host = format!("api-{}.local", NEXT.fetch_add(1, Ordering::Relaxed));
    routers().lock().unwrap().insert(host.clone(), router);
    format!("http://{host}")
}

#[derive(Debug)]
pub struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Default)]
pub struct Client;

impl Client {
    pub fn new() -> Client {
        Client
    }

    pub fn request(&self, method: Method, url: impl AsRef<str>) -> RequestBuilder {
        RequestBuilder {
            method,
            url: url.as_ref().to_owned(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn get(&self, url: impl AsRef<str>) -> RequestBuilder {
        self.request(Method::GET, url)
    }

    pub fn post(&self, url: impl AsRef<str>) -> RequestBuilder {
        self.request(Method::POST, url)
    }

    pub fn put(&self, url: impl AsRef<str>) -> RequestBuilder {
        self.request(Method::PUT, url)
    }

    pub fn delete(&self, url: impl AsRef<str>) -> RequestBuilder {
        self.request(Method::DELETE, url)
    }
}

pub async fn get(url: impl AsRef<str>) -> Result<Response, Error> {
    Client::new().get(url).send().await
}

#[derive(Debug)]
pub struct RequestBuilder {
    method: Method,
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RequestBuilder {
    #[must_use]
    pub fn header(mut self, name: impl AsRef<str>, value: impl AsRef<str>) -> RequestBuilder {
        self.headers
            .push((name.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    #[must_use]
    pub fn bearer_auth(self, token: impl std::fmt::Display) -> RequestBuilder {
        self.header("authorization", format!("Bearer {token}"))
    }

    #[must_use]
    pub fn body(mut self, body: impl Into<Vec<u8>>) -> RequestBuilder {
        self.body = body.into();
        self
    }

    #[must_use]
    pub fn json(self, value: &impl serde::Serialize) -> RequestBuilder {
        let bytes = serde_json::to_vec(value).unwrap();
        self.header("content-type", "application/json").body(bytes)
    }

    pub async fn send(self) -> Result<Response, Error> {
        let url = url::Url::parse(&self.url).map_err(|e| Error(e.to_string()))?;
        let router = routers()
            .lock()
            .unwrap()
            .get(url.host_str().unwrap_or_default())
            .cloned()
            .ok_or_else(|| Error(format!("no router is mounted at {}", self.url)))?;
        let target = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_owned(),
        };
        let mut request = Request::builder().method(self.method).uri(target);
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        let request = request.body(Body::from(self.body)).unwrap();
        let answer = router.oneshot(request).await.unwrap();
        let (parts, body) = answer.into_parts();
        let bytes = to_bytes(body, usize::MAX)
            .await
            .map_err(|e| Error(e.to_string()))?;
        Ok(Response {
            status: parts.status,
            headers: parts.headers,
            bytes: bytes.to_vec(),
        })
    }
}

#[derive(Debug)]
pub struct Response {
    status: StatusCode,
    headers: HeaderMap,
    bytes: Vec<u8>,
}

impl Response {
    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub fn bytes(self) -> Vec<u8> {
        self.bytes
    }

    pub fn text(self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    pub fn json<T: serde::de::DeserializeOwned>(self) -> Result<T, Error> {
        serde_json::from_slice(&self.bytes).map_err(|e| Error(e.to_string()))
    }
}
