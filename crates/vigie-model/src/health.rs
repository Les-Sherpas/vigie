//! `GET /v1/health`'s `mimic` field: `ok`, or why not. The probe is `GET {mimic.url}/v1/models` with the key, and its
//! answer is kept for 60 s.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use vigie_core::config::Config;
use vigie_core::http::HttpClient;
use vigie_core::{Clock, ConfigDir, Env, StateDir};

use crate::client::CONNECT_TIMEOUT;
use crate::config;
use crate::error::MimicError;

/// How long an answer stands.
pub const CACHE_SECONDS: Duration = Duration::from_secs(60);
/// The probe's own deadline.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

type Kept = HashMap<(String, String), (Duration, String)>;

static KEPT: std::sync::LazyLock<Mutex<Kept>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// `ok` when Mimic answers `/v1/models` to the configured key, else the reason, in Mimic's error texts.
pub async fn mimic_status(env: &Env, clock: &dyn Clock) -> String {
    let (url, state) = match settings(env) {
        Ok(found) => found,
        Err(why) => return why,
    };
    let mimic = match config::load(&url, &state) {
        Ok(mimic) => mimic,
        Err(e) => return e.report(),
    };
    let at = (mimic.url.clone(), mimic.key.clone());
    let now = clock.monotonic();
    if let Some((since, answer)) = KEPT.lock().unwrap_or_else(PoisonError::into_inner).get(&at)
        && now.saturating_sub(*since) < CACHE_SECONDS
        && now >= *since
    {
        return answer.clone();
    }
    let answer = match probe(env, &mimic.url, &mimic.key).await {
        Ok(()) => "ok".to_owned(),
        Err(e) => e.report(),
    };
    KEPT.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(at, (now, answer.clone()));
    answer
}

fn settings(env: &Env) -> Result<(String, StateDir), String> {
    let cannot = |e: vigie_core::Error| e.message().to_owned();
    let dir = ConfigDir::resolve(env).map_err(cannot)?;
    let config = Config::load(&dir, env).map_err(cannot)?;
    let state = StateDir::resolve(env).map_err(cannot)?;
    Ok((config.mimic.url, state))
}

async fn probe(env: &Env, url: &str, key: &str) -> Result<(), MimicError> {
    let unreachable = |why: String| MimicError::Unreachable {
        url: url.to_owned(),
        why,
    };
    let http = HttpClient::with_connect_timeout(env, CONNECT_TIMEOUT)
        .map_err(|e| unreachable(e.message().to_owned()))?;
    let authorization = format!("Bearer {key}");
    let reply = http
        .send(
            "GET",
            &format!("{url}/v1/models"),
            &[
                ("authorization", authorization.as_str()),
                ("anthropic-version", crate::client::ANTHROPIC_VERSION),
            ],
            None,
            Some(PROBE_TIMEOUT),
        )
        .await
        .map_err(|e| unreachable(e.to_string()))?;
    if reply.ok() {
        return Ok(());
    }
    Err(MimicError::Status {
        url: url.to_owned(),
        status: reply.status,
        text: crate::client::http_error(reply.status, &reply.body),
    })
}
