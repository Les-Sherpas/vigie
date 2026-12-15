//! The verdict collector: the user's 👍/👎 answers on the ntfy topic, folded into the notification log. It runs in
//! `vigied` (the `notify.sync` schedule, every five minutes, [`NotifySync`]) and as `vigie notify-sync`;
//! `VIGIE_NOTIFY_SYNC` names an external collector to run instead.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use vigie_channels::BoxFuture;
use vigie_channels::exec::{Call, Exec, RealExec};
use vigie_core::http::{HttpClient, encode_uri_component};
use vigie_core::iso::iso;
use vigie_core::json::{js_number, js_trim, slice_utf16, stringify};
use vigie_core::state::FILE_MODE;
use vigie_core::{Env, Error, StateDir};
use vigie_scout::row::ScheduleRow;
use vigie_scout::scheduler::{Action, ActionCtx};

use crate::ntfy::{NTFY_TIMEOUT, Ntfy, answer_topic, bearer, ntfy_endpoint_async};

pub const NOTIFY_TIMEOUT: Duration = Duration::from_secs(120);

/// The notification log: one JSON object a line, every push sent or skipped and every verdict folded in.
pub fn notify_log(dir: &Path) -> PathBuf {
    dir.join("ntfy-log.jsonl")
}

/// The publish time (epoch seconds) of the last topic message read.
pub fn notify_cursor(dir: &Path) -> PathBuf {
    dir.join("ntfy-cursor")
}

/// The file's text, `None` when it does not exist.
fn read_text(path: &Path) -> Result<Option<String>, Error> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(path, &e)),
    }
}

/// `verdict:(up|down) :: ` at the start of a message: the verdict.
fn verdict_of(message: &str) -> Option<&'static str> {
    let rest = message.strip_prefix("verdict:")?;
    if rest.strip_prefix("up :: ").is_some() {
        Some("up")
    } else if rest.strip_prefix("down :: ").is_some() {
        Some("down")
    } else {
        None
    }
}

/// The answer topic's messages since `since`, as ntfy's JSON lines; an unreachable or failing topic is an error.
async fn fetch_topic(http: &HttpClient, ep: &Ntfy, since: &str) -> Result<String, Error> {
    let topic = answer_topic(ep);
    let url = format!(
        "{}/{}/json?poll=1&since={since}",
        ep.base,
        encode_uri_component(&topic)
    );
    let auth = bearer(ep);
    let headers: Vec<(&str, &str)> = auth
        .as_deref()
        .map_or_else(Vec::new, |auth| vec![("Authorization", auth)]);
    let why = match http
        .send("GET", &url, &headers, None, Some(NTFY_TIMEOUT))
        .await
    {
        Ok(reply) if reply.status == 200 => return Ok(reply.body),
        Ok(reply) => format!("http {}", reply.status),
        Err(e) => e.to_string(),
    };
    Err(Error::internal(format!(
        "notify.sync: ntfy unreachable at {}/{topic}: {why}",
        ep.base
    )))
}

/// The ntfy ids of the verdicts the log already holds.
fn logged_ids(dir: &Path) -> Result<BTreeSet<String>, Error> {
    let mut ids = BTreeSet::new();
    for line in read_text(&notify_log(dir))?.unwrap_or_default().split('\n') {
        if js_trim(line).is_empty() {
            continue;
        }
        // A torn or hand-edited line names no verdict; it must not stop the fold.
        let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let (Some("answer"), Some(id)) = (
            entry.get("decision").and_then(Value::as_str),
            entry.get("id").and_then(Value::as_str),
        ) {
            ids.insert(id.to_owned());
        }
    }
    Ok(ids)
}

/// The verdicts in a topic body that `logged` does not hold yet (added to it as they are found, so a message repeated
/// in one body logs once), and the latest publish time of any message read, verdict or not.
fn parse_verdicts(
    body: &str,
    logged: &mut BTreeSet<String>,
) -> Result<(Vec<Value>, Option<f64>), Error> {
    let mut answers = Vec::new();
    let mut last: Option<f64> = None;
    for line in body.split('\n') {
        if js_trim(line).is_empty() {
            continue;
        }
        let event: Value = serde_json::from_str(line)?;
        let id = event
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        if event.get("event").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(id) = id else { continue };
        let time = event.get("time").and_then(Value::as_f64);
        if let Some(time) = time {
            last = Some(last.unwrap_or(0.0).max(time));
        }
        let message = event
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(verdict) = verdict_of(message) else {
            continue;
        };
        if !logged.insert(id.to_owned()) {
            continue;
        }
        answers.push(json!({
            "decision": "answer",
            "id": id,
            "ts": iso(time),
            "verdict": verdict,
            "what": message,
        }));
    }
    Ok((answers, last))
}

/// The cursor, replaced atomically: a crash mid-write leaves the old one, never a torn one.
fn write_cursor(dir: &Path, last: f64) -> Result<(), Error> {
    let target = notify_cursor(dir);
    let tmp = target.with_file_name("ntfy-cursor.tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(FILE_MODE)
        .open(&tmp)
        .map_err(|e| Error::io(&tmp, &e))?;
    file.write_all(format!("{}\n", stringify(&json!(last))).as_bytes())
        .map_err(|e| Error::io(&tmp, &e))?;
    drop(file);
    std::fs::rename(&tmp, &target).map_err(|e| Error::io(&target, &e))
}

/// Read the answer topic ([`answer_topic`], where `verdict_actions` buttons publish) past the cursor and append each
/// new verdict to the log as `{decision: "answer", id, ts, verdict, what}`: `id` is the ntfy message id, `what` the
/// message as published, `ts` its publish time. Anything on the topic that is not a verdict (pushes, tests, chatter) is
/// read past and not logged. A message whose id the log already holds is skipped, so a rerun, ntfy's inclusive
/// `since`, or a cursor lost after a write never logs a verdict twice. The cursor is the last message's publish time,
/// written only after the log: a message id would go blind once ntfy's cache drops it (`since=<unknown id>` returns
/// nothing), and anything else in the file reads the whole cached topic again, which the dedup makes harmless. An
/// unreachable or failing topic is an error: the job fails and retries, it never passes as empty.
///
/// `endpoint` is the topic to read (`ntfy_endpoint`'s answer); `None`: nothing configured.
pub async fn collect_verdicts(
    env: &Env,
    http: &HttpClient,
    endpoint: Option<Ntfy>,
) -> Result<Value, Error> {
    let Some(ep) = endpoint else {
        return Ok(json!({ "skipped": "ntfy not configured" }));
    };
    let state = StateDir::resolve(env)?;
    let dir = state.path();
    let cursor = read_text(&notify_cursor(dir))?;
    let cursor = js_trim(cursor.as_deref().unwrap_or_default());
    let since = if !cursor.is_empty() && cursor.bytes().all(|b| b.is_ascii_digit()) {
        cursor
    } else {
        "all"
    };
    let body = fetch_topic(http, &ep, since).await?;
    let (answers, last) = parse_verdicts(&body, &mut logged_ids(dir)?)?;
    if !answers.is_empty() {
        let mut text = String::new();
        for answer in &answers {
            text.push_str(&stringify(answer));
            text.push('\n');
        }
        let log = notify_log(dir);
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(FILE_MODE)
            .open(&log)
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .map_err(|e| Error::io(&log, &e))?;
    }
    if let Some(last) = last
        && stringify(&json!(last)) != since
    {
        write_cursor(dir, last)?;
    }
    Ok(json!({ "answers": answers, "new_answers": answers.len() }))
}

/// Run the external collector `cmd` once; its JSON `{new_answers, answers, sends}`. A non-zero exit, timeout, or
/// non-JSON stdout is an error, so the job fails and the next slot retries.
async fn external_sync(exec: Arc<dyn Exec>, cmd: &str) -> Result<Value, Error> {
    let call = Call::new([cmd]).timeout(NOTIFY_TIMEOUT);
    let ran = tokio::task::spawn_blocking(move || exec.run(&call))
        .await
        .map_err(Error::internal)?;
    if ran.code != 0 {
        return Err(Error::internal(format!(
            "Command '{cmd}' returned non-zero exit status {}: {}",
            ran.code,
            slice_utf16(js_trim(&ran.err), 200)
        )));
    }
    Ok(serde_json::from_str(&ran.out)?)
}

/// Whether this process already said the override is missing: once is a warning, every five minutes is noise.
static WARNED_MISSING: AtomicBool = AtomicBool::new(false);

/// The `notify.sync` action's body, and `vigie notify-sync`'s: fold the topic's verdicts into the log in-process, or
/// run the external collector `VIGIE_NOTIFY_SYNC` names. An override that is not installed skips the run with one
/// warning per process.
pub async fn notify_sync(
    env: &Env,
    exec: Arc<dyn Exec>,
    http: &HttpClient,
    now: f64,
) -> Result<Value, Error> {
    if let Some(override_cmd) = env.get("VIGIE_NOTIFY_SYNC") {
        if !Path::new(override_cmd).exists() {
            if !WARNED_MISSING.swap(true, Ordering::SeqCst) {
                tracing::info!(
                    "notify: VIGIE_NOTIFY_SYNC {override_cmd} is not installed; notify.sync skips until it is"
                );
            }
            return Ok(json!({ "skipped": format!("{override_cmd} not installed") }));
        }
        WARNED_MISSING.store(false, Ordering::SeqCst);
        let out = external_sync(exec, override_cmd).await?;
        let new_answers = out
            .get("new_answers")
            .and_then(Value::as_f64)
            .map_or_else(|| "0".to_owned(), js_number);
        tracing::info!("notify: {new_answers} new answer(s) from {override_cmd}");
        return Ok(out);
    }
    let endpoint = ntfy_endpoint_async(env, now).await?;
    let out = collect_verdicts(env, http, endpoint).await?;
    let new_answers = out
        .get("new_answers")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    if new_answers > 0 {
        tracing::info!("notify: {new_answers} new verdict(s) logged");
    }
    Ok(out)
}

/// What a `notify.sync` firing records as its row's last result: `skipped: <why>`, else `<n> new answer(s)`.
fn summary(out: &Value) -> String {
    if let Some(why) = out.get("skipped").and_then(Value::as_str) {
        return format!("skipped: {why}");
    }
    let new_answers = out
        .get("new_answers")
        .and_then(Value::as_f64)
        .map_or_else(|| "0".to_owned(), js_number);
    format!("{new_answers} new answer(s)")
}

/// The `notify.sync` schedule action.
#[derive(Debug, Clone)]
pub struct NotifySync {
    exec: Arc<dyn Exec>,
}

impl NotifySync {
    /// `exec` runs the external collector `VIGIE_NOTIFY_SYNC` names.
    pub fn new(exec: Arc<dyn Exec>) -> NotifySync {
        NotifySync { exec }
    }

    /// The action as `vigied` runs it: the real runner over `env`.
    pub fn live(env: &Env) -> NotifySync {
        NotifySync::new(Arc::new(RealExec::new(env.clone())))
    }
}

impl Action for NotifySync {
    fn run<'a>(&'a self, ctx: &'a ActionCtx, _row: &'a ScheduleRow) -> BoxFuture<'a, String> {
        Box::pin(async move {
            let http = HttpClient::new(&ctx.env)?;
            let out = notify_sync(&ctx.env, Arc::clone(&self.exec), &http, ctx.clock.now()).await?;
            Ok(summary(&out))
        })
    }
}
