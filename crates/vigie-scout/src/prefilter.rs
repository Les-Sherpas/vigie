//! The Slack pre-filter, in shadow mode: for each judged batch it says which messages it
//! would keep, and why, and logs that beside what the model found; it never drops anything. A week of the log answers
//! whether it can be turned on: how much of Slack it would spare the model, and which findings it would have lost
//! ([`report`]).
//!
//! A message is kept when the user wrote it, when it is a direct or group DM, when it mentions them (or a usergroup
//! they are in), when it is in a thread they posted in, or when its channel is on the allowlist (`slack.channels` in
//! scout.json). The threads they posted in are remembered for [`THREAD_DAYS`] in the state dir, in one file: Vigie runs
//! one Slack scan at a time (`claim_scan`), so the file has one writer, and each write is a rename.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value};
use vigie_channels::channels::slack_mcp::thread_root;
use vigie_channels::channels::time::date_parse;
use vigie_core::Error;
use vigie_core::iso::iso_millis;
use vigie_core::json::stringify;
use vigie_db::Db;

use super::batch::Message;

/// Why the filter keeps a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum KeepReason {
    Mine,
    Dm,
    Mention,
    Thread,
    Channel,
}

impl KeepReason {
    const ALL: [KeepReason; 5] = [
        KeepReason::Mine,
        KeepReason::Dm,
        KeepReason::Mention,
        KeepReason::Thread,
        KeepReason::Channel,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            KeepReason::Mine => "mine",
            KeepReason::Dm => "dm",
            KeepReason::Mention => "mention",
            KeepReason::Thread => "thread",
            KeepReason::Channel => "channel",
        }
    }

    fn parse(value: &str) -> Option<KeepReason> {
        KeepReason::ALL.into_iter().find(|r| r.name() == value)
    }
}

/// How long a thread the user posted in keeps its messages.
pub const THREAD_DAYS: f64 = 30.0;

/// The log the shadow verdicts append to.
pub fn log_path(dir: &Path) -> PathBuf {
    dir.join("slack-prefilter.jsonl")
}

/// The file that remembers the threads the user posted in.
fn threads_path(dir: &Path) -> PathBuf {
    dir.join("slack-threads").join("inbox.json")
}

fn channel_of(m: &Message) -> &str {
    m.id.find(':').and_then(|at| m.id.get(..at)).unwrap_or("")
}

/// `<channel>:<root ts>`: one key per thread, a top-level message being its own root.
pub fn thread_key(m: &Message) -> String {
    format!(
        "{}:{}",
        channel_of(m),
        thread_root(m.permalink.as_deref(), &m.id)
    )
}

/// Why the filter keeps `m`, or none when it would drop it.
pub fn keep_reason<S: std::hash::BuildHasher>(
    m: &Message,
    threads: &HashSet<String, S>,
    channels: &HashSet<String, S>,
) -> Option<KeepReason> {
    let channel = channel_of(m);
    if m.from_me {
        return Some(KeepReason::Mine);
    }
    if channel.starts_with('D') || m.chat.as_deref().unwrap_or("").starts_with("mpdm-") {
        return Some(KeepReason::Dm);
    }
    if m.mentions_me == Some(true) {
        return Some(KeepReason::Mention);
    }
    if threads.contains(&thread_key(m)) {
        return Some(KeepReason::Thread);
    }
    if channels.contains(channel) || m.chat.as_ref().is_some_and(|c| channels.contains(c)) {
        return Some(KeepReason::Channel);
    }
    None
}

/// The remembered threads (key → when the user last posted in it), in the file's order. A file that is not an object of
/// numbers is no remembered thread, logged: the batch rewrites it.
fn read_threads(path: &Path) -> Result<Vec<(String, f64)>, Error> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let parsed = serde_json::from_str::<Value>(&text)
        .map_err(|e| e.to_string())
        .and_then(|value| match value {
            Value::Object(raw) => raw
                .into_iter()
                .map(|(k, v)| v.as_f64().map(|n| (k, n)).ok_or("expected a number"))
                .collect::<Result<Vec<_>, _>>()
                .map_err(str::to_owned),
            _ => Err("expected an object".to_owned()),
        });
    match parsed {
        Ok(threads) => Ok(threads),
        Err(why) => {
            tracing::info!(
                "scout.prefilter: {} unreadable, its threads start again: {why}",
                path.display()
            );
            Ok(Vec::new())
        }
    }
}

/// One finding the model made, with the reason the filter would have kept its message; none: it would drop it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShadowFinding {
    pub message: String,
    pub title: String,
    pub kept: Option<KeepReason>,
}

/// One judged batch, as the log records it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShadowRecord {
    pub ts: String,
    pub messages: usize,
    pub dropped: usize,
    pub kept: BTreeMap<KeepReason, usize>,
    pub findings: Vec<ShadowFinding>,
}

/// What one shadow run needs besides the batch.
#[derive(Debug, Clone)]
pub struct ShadowOpts<'a> {
    pub channels: &'a [String],
    pub dir: &'a Path,
}

fn write_atomic(path: &Path, text: &str) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The kept counts in the reasons' order, as JS would key them on first sight.
fn kept_json(kept: &BTreeMap<KeepReason, usize>, order: &[KeepReason]) -> Value {
    let mut out = Map::new();
    for reason in order {
        if let Some(n) = kept.get(reason) {
            out.insert(reason.name().to_owned(), Value::from(*n));
        }
    }
    Value::Object(out)
}

/// Judge one batch in shadow: remember the threads the user posted in (this batch's first, so a reply of theirs makes
/// the whole thread kept), then log the verdict per message against the model's findings. Nothing is dropped.
pub fn shadow_batch(
    messages: &[Message],
    findings: &[(String, String)],
    now: f64,
    opts: &ShadowOpts<'_>,
) -> Result<ShadowRecord, Error> {
    let path = threads_path(opts.dir);
    let mut threads = read_threads(&path)?;
    for m in messages.iter().filter(|m| m.from_me) {
        let key = thread_key(m);
        match threads.iter_mut().find(|(k, _)| *k == key) {
            Some((_, at)) => *at = at.max(m.epoch),
            None => threads.push((key, m.epoch.max(0.0))),
        }
    }
    let fresh: Vec<(String, f64)> = threads
        .into_iter()
        .filter(|(_, at)| now - at < THREAD_DAYS * 86_400.0)
        .collect();
    let mut file = Map::new();
    for (k, at) in &fresh {
        file.insert(
            k.clone(),
            serde_json::Number::from_f64(*at).map_or(Value::Null, Value::Number),
        );
    }
    // A rename, so a reader never sees a half-written file.
    write_atomic(&path, &stringify(&Value::Object(file)))?;
    let known: HashSet<String> = fresh.into_iter().map(|(k, _)| k).collect();
    let channels: HashSet<String> = opts.channels.iter().cloned().collect();
    let reasons: HashMap<&str, Option<KeepReason>> = messages
        .iter()
        .map(|m| (m.id.as_str(), keep_reason(m, &known, &channels)))
        .collect();
    let mut kept = BTreeMap::new();
    let mut order = Vec::new();
    let mut dropped = 0;
    for m in messages {
        match reasons.get(m.id.as_str()).copied().flatten() {
            Some(reason) => {
                if !order.contains(&reason) {
                    order.push(reason);
                }
                *kept.entry(reason).or_insert(0) += 1;
            }
            None => dropped += 1,
        }
    }
    let record = ShadowRecord {
        dropped,
        findings: findings
            .iter()
            .map(|(message, title)| ShadowFinding {
                kept: reasons.get(message.as_str()).copied().flatten(),
                message: message.clone(),
                title: title.clone(),
            })
            .collect(),
        kept,
        messages: messages.len(),
        ts: iso_millis(now)?,
    };
    let line = serde_json::json!({
        "dropped": record.dropped,
        "findings": record.findings.iter().map(|f| serde_json::json!({
            "kept": f.kept.map(KeepReason::name),
            "message": f.message,
            "title": f.title,
        })).collect::<Vec<_>>(),
        "kept": kept_json(&record.kept, &order),
        "messages": record.messages,
        "ts": record.ts,
    });
    let log = log_path(opts.dir);
    if let Some(parent) = log.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)?;
    out.write_all(format!("{}\n", stringify(&line)).as_bytes())?;
    Ok(record)
}

/// A finding the filter would have lost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Missed {
    pub message: String,
    pub title: String,
    pub ts: String,
}

/// The shadow log since `since`, summed.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShadowReport {
    pub batches: usize,
    pub dropped: usize,
    /// The share of messages the filter would spare the model, 0–1.
    pub dropped_share: f64,
    pub findings: usize,
    pub kept: Map<String, Value>,
    pub messages: usize,
    /// The findings whose message the filter would have dropped: the asks enabling it would lose.
    pub missed: Vec<Missed>,
    /// The todos marked noise since `since`, per source: what the scouts proposed that was never a todo.
    pub noise: BTreeMap<String, NoiseSource>,
    pub since: Option<String>,
}

/// `--since`: a date, or a date and time with an optional zone (`2026-11-24`, `2026-11-24T09:00:00Z`).
fn iso_re() -> Result<Regex, Error> {
    Regex::new(r"^\d{4}-\d{2}-\d{2}(?:T\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?(?:Z|[+-]\d{2}:\d{2})?)?$")
        .map_err(Error::internal)
}

/// One log line, checked as TS's `recordSchema` checks it.
struct LoggedRecord {
    ts: String,
    messages: f64,
    dropped: f64,
    kept: Vec<(KeepReason, f64)>,
    findings: Vec<(String, String, Option<KeepReason>)>,
}

/// The record a line holds; none for a line that is not one (torn, hand-edited).
fn logged(line: &str) -> Option<LoggedRecord> {
    let Value::Object(o) = serde_json::from_str::<Value>(line).ok()? else {
        return None;
    };
    let text = |name: &str| o.get(name).and_then(Value::as_str).map(str::to_owned);
    let number = |name: &str| o.get(name).and_then(Value::as_f64);
    let kept = o
        .get("kept")
        .and_then(Value::as_object)?
        .iter()
        .map(|(k, v)| Some((KeepReason::parse(k)?, v.as_f64()?)))
        .collect::<Option<Vec<_>>>()?;
    let findings = o
        .get("findings")
        .and_then(Value::as_array)?
        .iter()
        .map(|f| {
            let kept = match f.get("kept")? {
                Value::Null => None,
                Value::String(r) => Some(KeepReason::parse(r)?),
                _ => return None,
            };
            Some((
                f.get("message")?.as_str()?.to_owned(),
                f.get("title")?.as_str()?.to_owned(),
                kept,
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(LoggedRecord {
        ts: text("ts")?,
        messages: number("messages")?,
        dropped: number("dropped")?,
        kept,
        findings,
    })
}

/// A count as JSON: whole numbers as integers.
fn count(n: f64) -> Value {
    super::js_number(n)
}

/// `vigie scout prefilter-report`: the shadow log since `since` (ISO), summed.
pub fn report(db: &Db, since: Option<&str>, dir: &Path) -> Result<ShadowReport, Error> {
    let text = match std::fs::read_to_string(log_path(dir)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let from = match since {
        None => 0.0,
        Some(since) => {
            // A value that is no ISO date would read as "nothing lost": it refuses instead.
            let parsed = date_parse(since).filter(|_| iso_re().is_ok_and(|re| re.is_match(since)));
            parsed.ok_or_else(|| {
                Error::refused(format!(
                    "--since {since}: not an ISO date or instant (2026-11-24 or 2026-11-24T09:00:00Z)"
                ))
            })?
        }
    };
    let mut records = Vec::new();
    for line in text.split('\n').filter(|l| !l.trim().is_empty()) {
        // A torn or hand-edited line names no batch; it must not stop the report.
        let Some(r) = logged(line) else {
            continue;
        };
        if date_parse(&r.ts).is_some_and(|ts| ts >= from) {
            records.push(r);
        }
    }
    let messages: f64 = records.iter().map(|r| r.messages).sum();
    let dropped: f64 = records.iter().map(|r| r.dropped).sum();
    let mut kept: Vec<(KeepReason, f64)> = Vec::new();
    for (reason, n) in records.iter().flat_map(|r| r.kept.iter()) {
        match kept.iter_mut().find(|(r, _)| r == reason) {
            Some((_, held)) => *held += n,
            None => kept.push((*reason, *n)),
        }
    }
    let share = if messages == 0.0 {
        0.0
    } else {
        (dropped / messages * 1000.0).round() / 1000.0
    };
    let to_usize =
        |n: f64| usize::try_from(vigie_channels::secrets::store::whole_seconds(n)).unwrap_or(0);
    Ok(ShadowReport {
        batches: records.len(),
        dropped: to_usize(dropped),
        dropped_share: share,
        findings: records.iter().map(|r| r.findings.len()).sum(),
        kept: kept
            .into_iter()
            .map(|(r, n)| (r.name().to_owned(), count(n)))
            .collect(),
        messages: to_usize(messages),
        missed: records
            .iter()
            .flat_map(|r| {
                r.findings.iter().filter(|(_, _, kept)| kept.is_none()).map(
                    |(message, title, _)| Missed {
                        message: message.clone(),
                        title: title.clone(),
                        ts: r.ts.clone(),
                    },
                )
            })
            .collect(),
        noise: noise(db, from)?,
        since: since.map(str::to_owned),
    })
}

/// How many of a source's noise todos the report names, the most recent first.
pub const NOISE_RECENT: usize = 5;

/// One todo the user marked noise: when they did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NoiseTodo {
    pub id: String,
    pub title: String,
    pub ts: String,
}

/// A source's todos marked noise: how many, and the [`NOISE_RECENT`] most recent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NoiseSource {
    pub count: usize,
    pub recent: Vec<NoiseTodo>,
}

/// The todos still `noise` that were marked so at `from` or later, by their channel (`none` for a todo no message
/// cites, added by hand): what each scout proposed that was never a todo. When it was marked is the todo's last state
/// change (`state_ts`), so a rename or a new level after the mark moves nothing; a todo marked noise then undone is not
/// counted.
pub fn noise(db: &Db, from: f64) -> Result<BTreeMap<String, NoiseSource>, Error> {
    let mut stmt = db.conn().prepare(
        "SELECT COALESCE(channel, 'none'), id, title, COALESCE(state_ts, updated_ts) AS marked
           FROM todos
          WHERE state = 'noise' AND COALESCE(state_ts, updated_ts) >= ?1
          ORDER BY marked DESC, id",
    )?;
    let rows = stmt
        .query_map(rusqlite::params![from], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get::<_, f64>(3)?,
            ))
        })?
        .collect::<Result<Vec<(String, String, String, f64)>, _>>()?;
    let mut by_source: BTreeMap<String, NoiseSource> = BTreeMap::new();
    for (channel, id, title, ts) in rows {
        let source = by_source.entry(channel).or_insert_with(|| NoiseSource {
            count: 0,
            recent: Vec::new(),
        });
        source.count += 1;
        if source.recent.len() < NOISE_RECENT {
            source.recent.push(NoiseTodo {
                id,
                title,
                ts: iso_millis(ts)?,
            });
        }
    }
    Ok(by_source)
}
