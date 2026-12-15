//! The ntfy publisher: one push, its 👍/👎 verdict buttons and the answer topic every reader polls. The endpoint (url,
//! topic) comes from `channels.json`, the token from the secret store (`perso/NTFY_TOKEN`); a `channels.json` `token`
//! is not read.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use vigie_channels::channels::config::config;
use vigie_channels::secrets::{VIGIE_SECRETS, read_secret};
use vigie_core::digest::{hex, random_bytes};
use vigie_core::http::{HttpClient, JSON_HEADERS};
use vigie_core::json::stringify;
use vigie_core::{Clock, Env, Error};
use vigie_scout::tracker::Push as ScanPush;

/// A push's and a topic read's timeout.
pub const NTFY_TIMEOUT: Duration = Duration::from_secs(20);

/// The ntfy endpoint the config names, its token from the store.
#[derive(Clone, PartialEq, Eq)]
pub struct Ntfy {
    pub base: String,
    pub token: String,
    pub topic: String,
}

impl std::fmt::Debug for Ntfy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The token never reaches a log line, a panic or a test failure.
        f.debug_struct("Ntfy")
            .field("base", &self.base)
            .field("topic", &self.topic)
            .finish_non_exhaustive()
    }
}

/// The configured endpoint; `None` when no url is configured. The token is optional, as a self-hosted ntfy without
/// auth needs none: not set pushes with no `Authorization`; a stored value that cannot be opened is `Skipped`.
pub fn ntfy_endpoint(env: &Env, now: f64) -> Result<Option<Ntfy>, Error> {
    let ntfy = config(env)?.ntfy.unwrap_or_default();
    let Some(url) = ntfy.url.filter(|url| !url.is_empty()) else {
        return Ok(None);
    };
    Ok(Some(Ntfy {
        base: url.trim_end_matches('/').to_owned(),
        token: read_secret(env, &VIGIE_SECRETS.ntfy_token, now)?.unwrap_or_default(),
        topic: ntfy.topic.unwrap_or_else(|| "answers".to_owned()),
    }))
}

/// [`ntfy_endpoint`] from async code: the secret store opens the db, decrypts and may run a `!cmd`, so it runs off
/// the async workers.
pub async fn ntfy_endpoint_async(env: &Env, now: f64) -> Result<Option<Ntfy>, Error> {
    let env = env.clone();
    tokio::task::spawn_blocking(move || ntfy_endpoint(&env, now))
        .await
        .map_err(Error::internal)?
}

/// Answers land on a sibling of the push topic, so a tap never reaches the user's phone as one more notification.
pub const ANSWER_TOPIC_SUFFIX: &str = "-actions";

/// The one topic every answer button publishes to and every answer reader polls: a push's 👍/👎 verdicts, each reader
/// keeping only the lines it knows.
pub fn answer_topic(ep: &Ntfy) -> String {
    format!("{}{ANSWER_TOPIC_SUFFIX}", ep.topic)
}

/// `Authorization: Bearer <token>`'s value, when there is a token.
pub fn bearer(ep: &Ntfy) -> Option<String> {
    (!ep.token.is_empty()).then(|| format!("Bearer {}", ep.token))
}

/// An ntfy `http` action that publishes `message` on the answer topic, carrying the publish token.
pub fn answer_action(ep: &Ntfy, label: &str, message: &str) -> Value {
    let mut headers = Map::new();
    for (name, value) in JSON_HEADERS {
        headers.insert(name.to_owned(), Value::from(value));
    }
    if let Some(auth) = bearer(ep) {
        headers.insert("Authorization".to_owned(), Value::from(auth));
    }
    json!({
        "action": "http",
        "body": stringify(&json!({ "message": message, "topic": answer_topic(ep) })),
        "clear": true,
        "headers": headers,
        "label": label,
        "method": "POST",
        "url": format!("{}/", ep.base),
    })
}

/// A push's verdict buttons: `verdict:up|down :: <title> :: <handle>` on the answer topic, which the `notify.sync`
/// collector folds into the notification log. The handle tells two pushes with one title apart.
pub fn verdict_actions(ep: &Ntfy, title: &str, handle: &str) -> Vec<Value> {
    vec![
        answer_action(
            ep,
            "👍 useful",
            &format!("verdict:up :: {title} :: {handle}"),
        ),
        answer_action(
            ep,
            "👎 noise",
            &format!("verdict:down :: {title} :: {handle}"),
        ),
    ]
}

/// One ntfy push.
#[derive(Debug, Clone)]
pub struct Push<'a> {
    pub actions: Option<Vec<Value>>,
    pub message: &'a str,
    pub priority: i64,
    pub tags: &'a [&'a str],
    pub title: &'a str,
}

/// One push on the configured topic. `sent`, `off` (nothing configured) or `failed: …`.
pub async fn publish_ntfy(
    http: &HttpClient,
    env: &Env,
    now: f64,
    push: &Push<'_>,
) -> Result<String, Error> {
    let Some(ep) = ntfy_endpoint_async(env, now).await? else {
        return Ok("off".to_owned());
    };
    let auth = bearer(&ep);
    let mut headers: Vec<(&str, &str)> = JSON_HEADERS.to_vec();
    if let Some(auth) = auth.as_deref() {
        headers.push(("Authorization", auth));
    }
    let mut body = Map::new();
    if let Some(actions) = &push.actions {
        body.insert("actions".to_owned(), Value::Array(actions.clone()));
    }
    body.insert("message".to_owned(), Value::from(push.message));
    body.insert("priority".to_owned(), Value::from(push.priority));
    body.insert("tags".to_owned(), json!(push.tags));
    body.insert("title".to_owned(), Value::from(push.title));
    body.insert("topic".to_owned(), Value::from(ep.topic.as_str()));
    let reply = http
        .send(
            "POST",
            &format!("{}/", ep.base),
            &headers,
            Some(stringify(&Value::Object(body))),
            Some(NTFY_TIMEOUT),
        )
        .await;
    match reply {
        Ok(reply) if reply.status == 200 => Ok("sent".to_owned()),
        Ok(reply) => Ok(format!("failed: http {}", reply.status)),
        Err(e) => {
            let why = e.to_string();
            tracing::info!("ntfy: push failed: {why}");
            Ok(format!("failed: {why}"))
        }
    }
}

/// One push to the user with 👍/👎 buttons: every push asks them whether it was worth sending.
pub async fn notify(
    http: &HttpClient,
    env: &Env,
    now: f64,
    title: &str,
    message: &str,
) -> Result<String, Error> {
    let Some(ep) = ntfy_endpoint_async(env, now).await? else {
        return Ok("off".to_owned());
    };
    let push = Push {
        actions: Some(verdict_actions(&ep, title, &hex(&random_bytes(8)?))),
        message,
        priority: 3,
        tags: &["telescope"],
        title,
    };
    publish_ntfy(http, env, now, &push).await
}

/// The push a scan ends with (`scout: N finding(s)`, one `T<id> <title>` line per finding): what `vigied` hands the
/// scans as their [`LiveScan::push`](vigie_scout::scan::LiveScan), through [`notify`].
pub fn scan_push(env: Env, clock: Arc<dyn Clock>) -> ScanPush {
    Arc::new(move |title, message| {
        let (env, clock) = (env.clone(), Arc::clone(&clock));
        Box::pin(async move {
            let http = HttpClient::new(&env)?;
            notify(&http, &env, clock.now(), &title, &message)
                .await
                .map(Some)
        })
    })
}
