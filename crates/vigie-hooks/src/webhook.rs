//! The webhook channel (spec §3.3): `POST <delivery.webhook.url>`, one event per request, the [`envelope`] as body,
//! signed with the webhook key. Neither the sender nor anything else holds the key past one delivery, so a key written
//! after boot is read at the next one, and the config is read at each delivery, so an edit needs no restart.

use std::time::Duration;

use serde_json::{Value, json};
use vigie_core::config::{self, Backoff, Config};
use vigie_core::http::HttpClient;
use vigie_core::{ConfigDir, Env, Error, StateDir};

use crate::sign::{self, Key};

/// What the receiver answered one delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub status: u16,
    pub body: String,
}

impl Answer {
    /// A 2xx: the receiver took the event.
    pub fn taken(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The status and the start of the body, as `last_error` quotes them.
    pub fn why(&self) -> String {
        let body = vigie_core::json::slice_utf16(self.body.trim(), 500);
        if body.is_empty() {
            format!("HTTP {}", self.status)
        } else {
            format!("HTTP {}: {body}", self.status)
        }
    }
}

/// The channel as configured: where it posts, how long it waits, how it retries, and the key that signs.
#[derive(Debug, Clone)]
pub struct Webhook {
    pub url: String,
    pub timeout: Duration,
    pub retries: u32,
    pub backoff: Backoff,
    key: Key,
    http: HttpClient,
}

impl Webhook {
    /// A channel posting to `url` signing with `key`.
    pub fn new(
        env: &Env,
        url: impl Into<String>,
        key: Key,
        timeout: Duration,
        retries: u32,
        backoff: Backoff,
    ) -> Result<Webhook, Error> {
        Ok(Webhook {
            url: url.into(),
            timeout,
            retries,
            backoff,
            key,
            http: HttpClient::without_redirects(env)?,
        })
    }

    /// The channel `vigie.json` (and `VIGIE_WEBHOOK_URL`) configures, with `state/webhook-key`; `None` when no url is
    /// configured: nothing is delivered and nothing is wrong.
    pub fn from_env(env: &Env) -> Result<Option<Webhook>, Error> {
        let config = Config::load(&ConfigDir::resolve(env)?, env)?;
        Webhook::from_config(env, &config.delivery.webhook)
    }

    /// The channel `hook` configures, with `state/webhook-key`; `None` when it names no url.
    pub fn from_config(env: &Env, hook: &config::Webhook) -> Result<Option<Webhook>, Error> {
        let Some(url) = hook.url.as_deref().filter(|url| !url.trim().is_empty()) else {
            return Ok(None);
        };
        let key = Key::of_state(&StateDir::resolve(env)?)?;
        Webhook::new(
            env,
            url,
            key,
            Duration::from_secs(hook.timeout_seconds.max(1)),
            hook.retries,
            hook.backoff.clone(),
        )
        .map(Some)
    }

    /// Post event `id` of `kind` that happened at `ts` as delivery `attempt` (1-based), signed at `now`. A reply of any
    /// status is an [`Answer`]; no reply (connect, timeout) is its reason.
    pub async fn post(
        &self,
        id: &str,
        kind: &str,
        ts: f64,
        data: &Value,
        attempt: i64,
        now: f64,
    ) -> Result<Answer, String> {
        let body = envelope(id, kind, ts, data);
        let timestamp = sign::seconds(now).to_string();
        let signature = sign::signature(&self.key, &timestamp, id, body.as_bytes());
        let attempt = attempt.to_string();
        let headers = [
            ("content-type", "application/json"),
            (sign::EVENT_ID, id),
            (sign::TIMESTAMP, timestamp.as_str()),
            (sign::SIGNATURE, signature.as_str()),
            (sign::DELIVERY_ATTEMPT, attempt.as_str()),
        ];
        self.http
            .send("POST", &self.url, &headers, Some(body), Some(self.timeout))
            .await
            .map(|reply| Answer {
                status: reply.status,
                body: reply.body,
            })
            .map_err(|e| {
                format!(
                    "webhook unreachable at {}: {}",
                    redacted(&self.url),
                    e.to_string().replace(&self.url, &redacted(&self.url))
                )
            })
    }
}

/// The body of one event: `{"id", "type", "ts", "data"}`, the bytes the signature covers.
pub fn envelope(id: &str, kind: &str, ts: f64, data: &Value) -> String {
    json!({"id": id, "type": kind, "ts": ts, "data": data}).to_string()
}

/// `url` as a log or an error may show it: scheme, host, port and path, without credentials, query or fragment (a
/// receiver's token often rides in one of them).
pub fn redacted(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) => {
            let host = parsed.host_str().unwrap_or_default();
            let port = parsed.port().map_or_else(String::new, |p| format!(":{p}"));
            let hidden = if parsed.query().is_some() || !parsed.username().is_empty() {
                "?…"
            } else {
                ""
            };
            format!(
                "{}://{host}{port}{}{hidden}",
                parsed.scheme(),
                parsed.path()
            )
        }
        Err(_) => "<unparsable url>".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::redacted;

    #[test]
    fn a_shown_url_keeps_its_place_and_drops_its_secrets() {
        assert_eq!(
            redacted("http://127.0.0.1:7380/hooks/vigie"),
            "http://127.0.0.1:7380/hooks/vigie"
        );
        assert_eq!(
            redacted("https://u:p@h.example/in?token=abc"),
            "https://h.example/in?…"
        );
        assert_eq!(redacted("not a url"), "<unparsable url>");
    }
}
