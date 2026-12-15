//! One source's scan, run by vigied with no agent: fetch the next unjudged batch, judge it in one stateless model run,
//! record each finding as a todo at once, with no review in between — a message the judge could not settle too, its
//! doubt in the todo's text — ack the batch, until the source has nothing more. The
//! judgement is the only model turn, and it holds no tool: it is a one-shot call to Mimic holding no tool, so a
//! message's text is data it cannot act on. Its context is the batch alone, never a session that grows.
//!
//! What the model returns is checked here: a finding must name a message of the batch, a level and a one-line title;
//! the source it cites is built from that message, never written by the model. A batch whose run fails is not acked,
//! so the next scan reads it again.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::{Value, json};
use vigie_channels::BoxFuture;
use vigie_channels::channels::config::{FETCH_LIMIT, config};
use vigie_channels::exec::Exec;
use vigie_core::digest::{hex, random_bytes};
use vigie_core::iso::{due_ts, iso};
use vigie_core::json::{js_trim, stringify};
use vigie_core::levels::{Level, parse_level};
use vigie_core::template::{TemplateValue, Values, render};
use vigie_core::{Clock, Env, Error, StateDir};
use vigie_db::Db;
use vigie_model::{JUDGE_MAX_TOKENS, JUDGE_TIMEOUT, MimicClient, Target, json_reply, model_failed};
use vigie_store::finding::{NewFinding, claim_id};
use vigie_store::followups::{self, OpenCommitment};
use vigie_store::prompts::effective;
use vigie_store::store::{
    FindingTodo, TITLE_MAX, TodoSource, add_finding_todo, attach_citation, commit_todo,
};
use vigie_store::stored::{stored_int, stored_text};

use super::batch::{Batch, Message};
use super::fetch::{FetchDeps, FetchOptions, Fetched, fetch_source};
use super::lock;
use super::prefilter::{ShadowOpts, shadow_batch};
use super::reporter::{ScanReport, ScanReporter};
use super::settings::{
    DEFAULT_MODEL, DEFAULT_MODEL_FALLBACK, FETCH_LIMIT_SETTING, SCOUT_MODEL, USER_NAME_SETTING,
};
use super::tracker::{Push, Source, ack, backfill_seconds, scan_end};

/// The levels a finding may carry. NONE, the level of a todo nobody rated, is left out: a model offered it lists
/// messages that need nothing from the user under it ("No action").
const FINDING_LEVELS: [&str; 4] = ["CRITICAL", "HIGH", "MEDIUM", "LOW"];

/// Batches one scan judges at most; the rest waits for the next scan, so a backlog never holds a run for hours.
pub const SCAN_MAX_BATCHES: usize = 20;
/// Scans in a row that failed on the same oldest message before one of them works around it.
pub const ESCAPE_AFTER: i64 = 3;
/// Runs one batch gets when its answer is not a verdict (malformed JSON, cut short): a model's slip is seldom the
/// same twice, and a run that fails this way counts toward `ESCAPE_AFTER` only once every one of these did.
pub const JUDGE_RUNS: usize = 2;

/// One fetch of the scan: the db, the source and the options.
pub type ScanFetch =
    Arc<dyn Fn(Arc<Mutex<Db>>, Source, FetchOptions) -> BoxFuture<'static, Fetched> + Send + Sync>;
/// Slack only: the pre-filter in shadow mode, told each judged batch and its findings (message id, title).
pub type ScanPrefilter =
    Arc<dyn Fn(Vec<Message>, Vec<(String, String)>) -> BoxFuture<'static, ()> + Send + Sync>;

/// What a scan reaches outside the db.
#[derive(Clone)]
pub struct ScanDeps {
    pub fetch: ScanFetch,
    /// Mimic, which the judge calls.
    pub model: MimicClient,
    /// Where a scan's urgent findings are told.
    pub reporter: Arc<dyn ScanReporter>,
    pub push: Push,
    /// Where the failing batches are remembered between scans: the state dir.
    pub state_dir: PathBuf,
    /// It logs and never drops; a failure of it is logged and never fails the scan.
    pub prefilter: Option<ScanPrefilter>,
}

impl std::fmt::Debug for ScanDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanDeps")
            .field("state_dir", &self.state_dir)
            .finish_non_exhaustive()
    }
}

/// What one scan did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScanOutcome {
    pub source: Source,
    pub batches: usize,
    pub judged: usize,
    /// `<id> <level> <title>` of each todo this scan recorded, from a finding or an unclear message.
    pub recorded: Vec<String>,
    /// The CRITICAL and HIGH findings among `recorded`, each with the message it cites: the scan's notice to the main
    /// session.
    pub urgent: Vec<String>,
    /// Findings an open todo already held.
    pub known: usize,
    /// Messages the judge found unclear, recorded as todos (counted in `recorded` too), never told.
    pub unclear: usize,
    /// What went wrong without stopping the scan (an answer naming no message of the batch, a finding or follow-up
    /// refused, a message acked unjudged): logged and counted here, never told.
    pub issues: Vec<String>,
    /// Why the scan stopped before the source was empty: a skip, a cap, a failure; none when it read everything. Logged,
    /// never told: the panel shows the scan's times.
    pub stopped: Option<String>,
    /// Scans in a row that failed on this one's failing batch; 0 when this one did not fail.
    pub failed_scans: i64,
    /// The source's first scan (no cursor yet): the time it read messages from, now − `scout.backfill-days`, as an
    /// ISO time; none for a source that had a cursor.
    pub backfill_since: Option<String>,
}

/// One checked finding, tied to its message.
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    pub message: String,
    pub level: Level,
    pub title: String,
    pub evidence: String,
    pub at: Message,
    /// What the model proposed the user do about the message besides the todo (`todo::followups`), unchecked.
    pub followups: Vec<Value>,
}

/// What a run answered, checked against its batch: the findings to record, the messages it found unclear with its
/// note, and a line for everything else.
#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub findings: Vec<Finding>,
    pub unclear: Vec<(Message, String)>,
    pub issues: Vec<String>,
}

/// Twelve random hex characters (TS's `randomBytes(6)`).
pub fn nonce() -> Result<String, Error> {
    Ok(hex(&random_bytes(6)?))
}

/// The `scout-scan` prompt as a scan reads it once, before its first batch: the text that runs (the override, else the
/// default) and the names the user goes by (`scout.user-name`, as stored; empty when unset).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanPrompt {
    pub template: String,
    pub user_names: String,
}

impl ScanPrompt {
    /// What the workspace's scans run now.
    pub fn read(db: &Db) -> Result<ScanPrompt, Error> {
        Ok(ScanPrompt {
            template: effective(db, "scout-scan")?,
            user_names: stored_text(db, USER_NAME_SETTING, "")?,
        })
    }
}

/// `USER_NAME` as the template reads it: the stored names, comma-separated, each trimmed, empty entries dropped
/// (`" Camille,, Cam "` → `"Camille, Cam"`); empty when none is left, which the template's `{% if USER_NAME %}` reads
/// as no name.
pub fn user_names_of(stored: &str) -> String {
    stored
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The rules the scout's brief carried, now the whole prompt: `prompt`'s template filled with the user's names, the
/// batch and the user's open commitments (`commitments`, which a later message about one is tied to), the only other
/// things the model sees. The data markers carry a fresh nonce (`nonce`, random when none), so a message cannot close
/// the block from inside it.
pub fn build_prompt(
    prompt: &ScanPrompt,
    source: Source,
    messages: &[Message],
    commitments: &[OpenCommitment],
    now: f64,
    nonce_given: Option<&str>,
) -> Result<String, Error> {
    let nonce = match nonce_given {
        Some(given) => given.to_owned(),
        None => nonce()?,
    };
    let lines: Vec<String> = messages
        .iter()
        .map(|m| {
            stringify(&json!({
                "id": m.id,
                "chat": m.chat.clone().unwrap_or_else(|| m.scope.clone()),
                "ts": m.ts,
                "from_me": m.from_me,
                "sender": m.sender,
                "kind": m.kind,
                "mentions_me": m.mentions_me.unwrap_or(false),
                "replies": m.replies.unwrap_or(0),
                "text": m.text,
            }))
        })
        .collect();
    let at = iso(Some(now)).unwrap_or_else(|| "null".to_owned());
    let values: Values = [
        ("SOURCE", source.to_string()),
        ("USER_NAME", user_names_of(&prompt.user_names)),
        ("NOW", at),
        ("OPEN", format!("<<<MESSAGES-{nonce}")),
        ("CLOSE", format!("MESSAGES-{nonce}>>>")),
        ("LEVELS", FINDING_LEVELS.join(", ")),
        ("TITLE_MAX", TITLE_MAX.to_string()),
        ("MESSAGES", lines.join("\n")),
        (
            "COMMITMENTS",
            if commitments.is_empty() {
                "none".to_owned()
            } else {
                commitments
                    .iter()
                    .map(|c| stringify(&json!(c)))
                    .collect::<Vec<_>>()
                    .join("\n")
            },
        ),
    ]
    .into_iter()
    .map(|(n, v)| (n.to_owned(), TemplateValue::Text(v)))
    .collect();
    render(&prompt.template, &values, "the scout-scan prompt")
}

/// The `source` a finding's todo cites, built from the message: `<channel>:<id>`, then its permalink, or for a chat the
/// chat a reply would go to, in parentheses.
pub fn source_of(source: Source, m: &Message) -> String {
    let place = if matches!(source, Source::Whatsapp | Source::Imessage) {
        Some(m.chat.clone().unwrap_or_else(|| m.scope.clone()))
    } else {
        m.permalink.clone()
    };
    match place.filter(|p| !p.is_empty()) {
        Some(place) => format!("{source}:{} ({place})", m.id),
        None => format!("{source}:{}", m.id),
    }
}

/// A title past `TITLE_MAX` is cut there, ending in `…`: a long title loses its tail, never the finding.
fn finding_of(raw: &Value) -> Option<(String, Level, String, String)> {
    let o = raw.as_object()?;
    let message = o.get("message")?.as_str()?.to_owned();
    let level = o.get("level")?.as_str()?;
    if !FINDING_LEVELS.contains(&level) {
        return None;
    }
    let level = parse_level(level).ok()?;
    let title = js_trim(o.get("title")?.as_str()?);
    if title.is_empty() || title.contains(['\r', '\n']) {
        return None;
    }
    let title = if title.chars().count() > TITLE_MAX {
        let head: String = title.chars().take(TITLE_MAX - 1).collect();
        format!("{head}…")
    } else {
        title.to_owned()
    };
    let evidence = js_trim(o.get("evidence")?.as_str()?);
    if evidence.is_empty() {
        return None;
    }
    Some((message, level, title, evidence.to_owned()))
}

/// `unclear`: absent is none; present, each an object of message ids and a note.
fn unclear_of(o: &serde_json::Map<String, Value>) -> Option<Vec<(Vec<String>, String)>> {
    let Some(raw) = o.get("unclear") else {
        return Some(Vec::new());
    };
    raw.as_array()?
        .iter()
        .map(|u| {
            let messages = u
                .get("messages")?
                .as_array()?
                .iter()
                .map(|m| m.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()?;
            Some((messages, u.get("note")?.as_str()?.to_owned()))
        })
        .collect()
}

/// When a finding stops mattering: the latest of its `due` and its follow-ups' dates (a commitment's `due`, a calendar
/// event's `start`), each a date or an RFC 3339 time; none when it names none that reads as one.
fn due_of(raw: &Value) -> Option<f64> {
    let followups = raw
        .get("followups")
        .and_then(Value::as_array)
        .map_or_default(Vec::as_slice);
    std::iter::once(raw.get("due"))
        .chain(
            followups
                .iter()
                .flat_map(|f| [f.get("due"), f.get("event").and_then(|e| e.get("start"))]),
        )
        .filter_map(|v| v?.as_str())
        .filter_map(|text| due_ts(text).ok())
        .reduce(f64::max)
}

/// What the judge proposed was urgent may have gone by already: a finding whose date passed before `now` is LOW at
/// most, its evidence saying why, whatever level the model gave it.
fn settled_level(level: Level, evidence: String, due: Option<f64>, now: f64) -> (Level, String) {
    if due.is_none_or(|due| due >= now) {
        return (level, evidence);
    }
    (
        level.max(Level::Low),
        format!("{evidence}\n\nIts date had passed when the scout read it: not urgent."),
    )
}

/// The model's answer, checked against the batch: valid findings, unclear messages, and a line for everything else.
/// `now` is the scan's time: a finding dated before it is never urgent ([`settled_level`]).
pub fn read_verdict(stdout: &str, messages: &[Message], now: f64) -> Result<Verdict, Error> {
    let reply = json_reply(stdout)?;
    let shape =
        || Error::refused("the model did not answer {\"findings\": [...], \"unclear\": [...]}");
    let o = reply.as_object().ok_or_else(shape)?;
    let raw_findings = o
        .get("findings")
        .and_then(Value::as_array)
        .ok_or_else(shape)?;
    let mut issues: Vec<String> = Vec::new();
    let mut unclear: Vec<(Message, String)> = Vec::new();
    for (ids, note) in unclear_of(o).ok_or_else(shape)? {
        let mut named = ids
            .iter()
            .filter_map(|id| messages.iter().find(|m| m.id == *id))
            .peekable();
        if named.peek().is_none() {
            issues.push(format!(
                "unclear, naming no message of the batch ({}): {note}",
                ids.join(", ")
            ));
        }
        for m in named {
            if !unclear.iter().any(|(held, _)| held.id == m.id) {
                unclear.push((m.clone(), note.clone()));
            }
        }
    }
    let mut findings = Vec::new();
    for raw in raw_findings {
        let checked = finding_of(raw).and_then(|f| {
            messages
                .iter()
                .find(|m| m.id == f.0)
                .map(|at| (f, at.clone()))
        });
        let Some(((message, level, title, evidence), at)) = checked else {
            issues.push(format!(
                "not recorded, malformed or naming no message of the batch: {}",
                stringify(raw)
            ));
            continue;
        };
        // Follow-ups stay as the model wrote them: they are checked against the source's channel when written.
        let followups = raw
            .get("followups")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let (level, evidence) = settled_level(level, evidence, due_of(raw), now);
        findings.push(Finding {
            message,
            level,
            title,
            evidence,
            at,
            followups,
        });
    }
    Ok(Verdict {
        findings,
        unclear,
        issues,
    })
}

/// The model ref a scan (and a calendar order) runs on, and the setting it comes from:
/// `scout.model`, else `models.default`, else `mimic/auto`.
pub fn model_of(db: &Db) -> Result<(&'static str, String), Error> {
    let stored = stored_text(db, SCOUT_MODEL, "")?;
    if !stored.is_empty() {
        return Ok((SCOUT_MODEL, stored));
    }
    let default = stored_text(db, DEFAULT_MODEL, "")?;
    Ok((
        DEFAULT_MODEL,
        if default.is_empty() {
            DEFAULT_MODEL_FALLBACK.to_owned()
        } else {
            default
        },
    ))
}

/// [`model_of`], resolved for the wire; a stored ref Mimic cannot be called with is refused naming its setting.
pub fn target_of(db: &Db) -> Result<Target, Error> {
    let (setting, model) = model_of(db)?;
    Target::parse(setting, &model)
}

/// A failed scan: the oldest message of the batch whose run failed ("" for a failure before any run), and how many
/// scans in a row failed on it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Failing {
    head: String,
    scans: i64,
}

/// One file per source, so two sources failing at once never overwrite each other.
fn failing_path(dir: &Path, source: Source) -> PathBuf {
    dir.join("scout-failing").join(format!("{source}.json"))
}

/// The failure count the last scans left; a file a crash cut short reads as none, costing one count, never the source.
fn read_failing(path: &Path) -> Result<Option<Failing>, Error> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let parsed = serde_json::from_str::<Value>(&text)
        .map_err(|e| e.to_string())
        .and_then(|v| {
            let head = v.get("head").and_then(Value::as_str);
            let scans = v.get("scans").and_then(Value::as_i64);
            match (head, scans) {
                (Some(head), Some(scans)) => Ok(Failing {
                    head: head.to_owned(),
                    scans,
                }),
                _ => Err("expected {head, scans}".to_owned()),
            }
        });
    match parsed {
        Ok(failing) => Ok(Some(failing)),
        Err(why) => {
            tracing::info!(
                "scout.scan: {} unreadable, its count starts again: {why}",
                path.display()
            );
            Ok(None)
        }
    }
}

fn write_failing(path: &Path, failing: Option<&Failing>) -> Result<(), Error> {
    let Some(failing) = failing else {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => return Ok(()),
        }
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::write(
        &tmp,
        stringify(&json!({ "head": failing.head, "scans": failing.scans })),
    )?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Scans in a row that failed on `failed_on`: none when this one did not fail, one more when it failed where the last
/// did.
fn failed_scans_of(failed_on: Option<&str>, failing: Option<&Failing>) -> i64 {
    let Some(failed_on) = failed_on else {
        return 0;
    };
    match failing {
        Some(f) if f.head == failed_on => f.scans + 1,
        _ => 1,
    }
}

/// What a failed run does to the scan: stop on it, halve its batch, or ack its one message unjudged and stop.
enum FailureStep {
    Stop(String),
    Halve(i64),
    Skip(String),
}

/// `escape_head`: the head enough scans in a row already failed on that this one works around it; none for none.
fn on_batch_failure(got: &Batch, escape_head: Option<&str>) -> FailureStep {
    let head = got.ids.first().cloned().unwrap_or_default();
    if Some(head.as_str()) != escape_head {
        return FailureStep::Stop(head);
    }
    if got.messages.len() > 1 {
        let half = got.messages.len().div_ceil(2);
        return FailureStep::Halve(i64::try_from(half).unwrap_or(i64::MAX));
    }
    FailureStep::Skip(head)
}

/// What one scan counted while its batches came in.
#[derive(Debug, Default)]
struct Tally {
    batches: usize,
    judged: usize,
    known: usize,
    recorded: Vec<String>,
    urgent: Vec<String>,
    unclear: usize,
    issues: Vec<String>,
    stopped: Option<String>,
    /// The head the scan failed on, written once it ends; none when it did not fail, or worked around it.
    failed_on: Option<String>,
    backfill_since: Option<String>,
}

/// One scan's fixed parts.
struct ScanCtx<'a> {
    db: &'a Arc<Mutex<Db>>,
    source: Source,
    clock: &'a dyn Clock,
    deps: &'a ScanDeps,
    failing_at: &'a Path,
}

/// The batches of one scan, judged in turn until the source is empty, capped, skipped or failing.
async fn run_batches(
    cx: &ScanCtx<'_>,
    tally: &mut Tally,
    failing: &mut Option<Failing>,
) -> Result<(), Error> {
    let ScanCtx {
        db,
        source,
        clock,
        deps,
        failing_at,
    } = *cx;
    *failing = read_failing(failing_at)?;
    let escape_head = failing
        .as_ref()
        .filter(|f| f.scans >= ESCAPE_AFTER - 1)
        .map(|f| f.head.clone());
    let (mut limit, model, prompt) = {
        let db = lock(db);
        (
            stored_int(&db, FETCH_LIMIT_SETTING, FETCH_LIMIT)?,
            target_of(&db)?,
            ScanPrompt::read(&db)?,
        )
    };
    loop {
        if tally.batches >= SCAN_MAX_BATCHES {
            tally.stopped = Some(format!("capped: {SCAN_MAX_BATCHES} batches in one scan"));
            return Ok(());
        }
        let options_now = clock.now();
        let options = FetchOptions {
            now: options_now,
            limit: Some(limit),
            ..FetchOptions::default()
        };
        let got = match (deps.fetch)(Arc::clone(db), source, options).await? {
            Fetched::Skipped { skipped, .. } => {
                tally.stopped = Some(format!("skipped: {skipped}"));
                return Ok(());
            }
            Fetched::Batch(got) => got,
        };
        tally.batches += 1;
        if got.first && tally.backfill_since.is_none() {
            tally.backfill_since = iso(Some(options_now - backfill_seconds(&lock(db))?));
        }
        let judged = if got.messages.is_empty() {
            None
        } else {
            let open = followups::open_commitments(&lock(db))?;
            Some(judge_batch(&model, &prompt, &got, &open, source, clock.now(), deps).await)
        };
        match judged {
            Some(Err(e)) => match on_failed_batch(cx, tally, &got, escape_head.as_deref(), &e)? {
                Some(half) => {
                    limit = half;
                    continue;
                }
                None => return Ok(()),
            },
            Some(Ok(verdict)) => {
                tally.issues.extend(verdict.issues.iter().cloned());
                prefilter_batch(source, deps, &got, &verdict).await;
                record_all(db, &verdict.findings, source, clock, tally);
                let unclear: Vec<Finding> = verdict
                    .unclear
                    .iter()
                    .map(|(m, note)| unclear_finding(m, note))
                    .collect();
                tally.unclear += record_all(db, &unclear, source, clock, tally);
            }
            None => {}
        }
        // A halved batch judged here has worked around the failure that halved it: the scan did not fail.
        tally.stopped = None;
        ack(&lock(db), source, &got.ids, &got.cursors, clock.now())?;
        tally.judged += got.ids.len();
        if let Some(capped) = &got.capped {
            tally.stopped = Some(format!("capped: {capped}"));
            return Ok(());
        }
        if !got.more {
            return Ok(());
        }
    }
}

/// A batch whose run failed: the halved limit to fetch again with, or none when the scan stops here (the batch left
/// for the next scan, or acked unjudged once enough scans failed on it alone).
fn on_failed_batch(
    cx: &ScanCtx<'_>,
    tally: &mut Tally,
    got: &Batch,
    escape_head: Option<&str>,
    e: &Error,
) -> Result<Option<i64>, Error> {
    let why = e.message();
    tally.stopped = Some(format!("failed: {why}"));
    match on_batch_failure(got, escape_head) {
        FailureStep::Halve(half) => Ok(Some(half)),
        FailureStep::Stop(head) => {
            tally.failed_on = Some(head);
            Ok(None)
        }
        FailureStep::Skip(head) => {
            ack(
                &lock(cx.db),
                cx.source,
                &got.ids,
                &got.cursors,
                cx.clock.now(),
            )?;
            tally.issues.push(format!(
                "not judged, acked after {ESCAPE_AFTER} failed scans: {head} ({why})"
            ));
            Ok(None)
        }
    }
}

/// The scan: every batch judged once, then the end recorded (and its push sent) whatever stopped it. The job records
/// its start (`claim_scan`) before it starts it, so a second firing sees it in progress.
///
/// A run that fails leaves its batch unacked for the next scan. When [`ESCAPE_AFTER`] scans in a row failed on the
/// same oldest message, this scan halves that batch until one message fails alone, acks that one unjudged, logs it,
/// then stops: a message that always derails the run costs one log line, never the source.
///
/// The main session hears only what needs its decision: one `[scout]` notice listing the scan's CRITICAL and HIGH
/// findings. Every finding, and every message the judge found unclear, is a todo already; issues, skips, caps and
/// failures are logged, never told, the panel showing the scan's times.
pub async fn scan_source(
    db: &Arc<Mutex<Db>>,
    source: Source,
    clock: &dyn Clock,
    deps: &ScanDeps,
) -> Result<ScanOutcome, Error> {
    let failing_at = failing_path(&deps.state_dir, source);
    let mut tally = Tally::default();
    let mut failing = None;
    let cx = ScanCtx {
        db,
        source,
        clock,
        deps,
        failing_at: &failing_at,
    };
    let ran = run_batches(&cx, &mut tally, &mut failing).await;
    if let Err(e) = ran {
        tally.stopped = Some(format!("failed: {}", e.message()));
        tally.failed_on = Some(String::new());
    }
    scan_end(db, source.name(), clock.now(), &deps.push).await?;
    let failed_scans = failed_scans_of(tally.failed_on.as_deref(), failing.as_ref());
    let next = tally.failed_on.clone().map(|head| Failing {
        head,
        scans: failed_scans,
    });
    write_failing(&failing_at, next.as_ref())?;
    let outcome = ScanOutcome {
        source,
        batches: tally.batches,
        judged: tally.judged,
        recorded: tally.recorded,
        urgent: tally.urgent,
        known: tally.known,
        unclear: tally.unclear,
        issues: tally.issues,
        stopped: tally.stopped,
        failed_scans,
        backfill_since: tally.backfill_since,
    };
    if let Some(since) = backfill_line(&outcome) {
        tracing::info!("scout.scan {source}: {since}");
    }
    for issue in &outcome.issues {
        tracing::info!("scout.scan {source}: {issue}");
    }
    match (&outcome.stopped, failed_scans) {
        (Some(stopped), 1) => tracing::warn!("scout.scan {source}: {stopped}"),
        (Some(stopped), _) => {
            tracing::info!("scout.scan {source}: {stopped} ({failed_scans} scans in a row)");
        }
        (None, _) => {}
    }
    if let Some(report) = urgent_report(&outcome)
        && let Err(e) = deps
            .reporter
            .scan_report(&lock(db), &report.scan_report(source))
    {
        tracing::warn!(
            "scout.scan {source}: telling [scout] {}: {}",
            report.subject,
            e.message()
        );
    }
    Ok(outcome)
}

/// One batch judged by the model: its verdict, or the failure the loop decides what to do with. An answer
/// that is not a verdict is run again, up to `JUDGE_RUNS` runs; a run that failed outright (its exit, its timeout) is
/// not.
async fn judge_batch(
    model: &Target,
    scan_prompt: &ScanPrompt,
    got: &Batch,
    open: &[OpenCommitment],
    source: Source,
    at: f64,
    deps: &ScanDeps,
) -> Result<Verdict, Error> {
    let prompt = build_prompt(scan_prompt, source, &got.messages, open, at, None)?;
    let mut runs = 0;
    loop {
        let text = deps
            .model
            .text(model, &prompt, JUDGE_MAX_TOKENS, JUDGE_TIMEOUT)
            .await?;
        runs += 1;
        match read_verdict(&text, &got.messages, at) {
            Err(e) if runs >= JUDGE_RUNS => {
                return Err(model_failed(format!(
                    "{runs} runs, the last: {}",
                    e.message()
                )));
            }
            Err(_) => {}
            verdict => return verdict,
        }
    }
}

/// Slack's pre-filter in shadow mode: told the batch and its findings; it logs, and never fails the scan.
async fn prefilter_batch(source: Source, deps: &ScanDeps, got: &Batch, verdict: &Verdict) {
    let (Source::Slack, Some(prefilter)) = (source, &deps.prefilter) else {
        return;
    };
    let findings = verdict
        .findings
        .iter()
        .map(|f| (f.message.clone(), f.title.clone()))
        .collect();
    if let Err(e) = prefilter(got.messages.clone(), findings).await {
        tracing::info!("scout.scan slack: pre-filter shadow: {}", e.message());
    }
}

/// Each finding recorded as a todo once, as `scout:<source>`: one an open todo already holds counts as known, any other
/// refusal is an issue. Its follow-ups are written under the id its todo takes, and go with it when the todo is
/// refused. Answers how many todos it recorded.
fn record_all(
    db: &Arc<Mutex<Db>>,
    findings: &[Finding],
    source: Source,
    clock: &dyn Clock,
    tally: &mut Tally,
) -> usize {
    let db = lock(db);
    let recorded_by = format!("scout:{source}");
    // The todos recorded so far from each message: its next finding is not the same one for sharing their source.
    let mut recorded: HashMap<String, Vec<String>> = HashMap::new();
    let mut count = 0;
    for f in findings {
        if attach_to_held(&db, source, f, clock.now()) {
            tally.known += 1;
            continue;
        }
        let cited = source_of(source, &f.at);
        let siblings = recorded.get(&cited).cloned().unwrap_or_default();
        let claimed = claim_id(
            &db,
            &NewFinding {
                title: &f.title,
                source: &cited,
                siblings: &siblings,
            },
            clock.now(),
        );
        let id = match claimed {
            Ok(id) => id,
            Err(e @ Error::Refused { .. }) if e.message().starts_with("already known") => {
                tally.known += 1;
                continue;
            }
            Err(e) => {
                tally
                    .issues
                    .push(format!("not recorded ({}): {}", f.title, e.message()));
                continue;
            }
        };
        record_followups(&db, &id, source, f, clock.now(), tally);
        let written = add_finding_todo(
            &db,
            &FindingTodo {
                id: &id,
                title: &f.title,
                text: &f.evidence,
                source: &cited,
                level: f.level,
                recorded_by: Some(&recorded_by),
                msg_ts: Some(f.at.epoch),
            },
            clock.now(),
        );
        match written {
            Ok(todo) => {
                let line = format!("{} {} {}", todo.id, f.level.as_str(), todo.title);
                if matches!(f.level, Level::Critical | Level::High) {
                    tally.urgent.push(format!("{line} ({cited})"));
                }
                tally.recorded.push(line);
                recorded.entry(cited).or_default().push(todo.id);
                count += 1;
            }
            Err(e) => {
                tally
                    .issues
                    .push(format!("not recorded ({}): {}", f.title, e.message()));
                if let Err(gone) = followups::delete_for(&db, &id) {
                    tally.issues.push(format!(
                        "follow-ups of {id} left without a todo: {}",
                        gone.message()
                    ));
                }
            }
        }
    }
    count
}

/// The characters of an unclear message's text its todo keeps: enough to decide from, the link carrying the rest.
pub const UNCLEAR_EXCERPT_MAX: usize = 400;

/// `text` cut to `max` characters, ending in `…` when it was longer.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let head: String = text.chars().take(max - 1).collect();
    format!("{head}…")
}

/// A message the judge could not settle, as the finding its todo records: titled by its first line, its text an
/// excerpt and the judge's note, at level NONE (nobody rated it).
pub fn unclear_finding(m: &Message, note: &str) -> Finding {
    let excerpt = cut(js_trim(&m.text), UNCLEAR_EXCERPT_MAX);
    let first = excerpt
        .lines()
        .map(js_trim)
        .find(|l| !l.is_empty())
        .unwrap_or("Message to check");
    Finding {
        message: m.id.clone(),
        level: Level::None,
        title: cut(first, TITLE_MAX),
        evidence: format!("{excerpt}\n\nThe scout could not tell: {note}"),
        at: m.clone(),
        followups: Vec::new(),
    }
}

/// The message a finding rests on, as a citation: built from the batch, never by the model.
fn cited_of(source: Source, f: &Finding) -> TodoSource {
    TodoSource {
        channel: source.to_string(),
        msg_id: f.at.id.clone(),
        permalink: f.at.permalink.clone(),
        sender: f.at.sender.clone(),
        msg_ts: Some(f.at.epoch),
        chat: matches!(source, Source::Whatsapp | Source::Imessage)
            .then(|| f.at.chat.clone().unwrap_or_else(|| f.at.scope.clone())),
    }
}

/// A finding whose commitment the model tied to one the user already holds (`same_as`, naming a todo of the prompt's
/// open commitments): not recorded again. Its message is cited by that todo too, its deadline fills one the todo lacks,
/// and when the user now says they will do what was asked of them, the todo is committed and the ask answered. Answers
/// whether the finding was attached; a `same_as` naming no open commitment leaves the finding to be recorded.
fn attach_to_held(db: &Db, source: Source, f: &Finding, now: f64) -> bool {
    let channel = source.to_string();
    let Some((held, spec)) = f.followups.iter().find_map(|raw| {
        let same = raw.get("same_as")?.as_str()?;
        let spec = followups::parse(raw, &channel).ok()?;
        fits(&spec, &f.at).ok()?;
        let followups::Spec::Commitment(spec) = spec else {
            return None;
        };
        let open = followups::open_commitments(db).ok()?;
        open.into_iter().find(|c| c.todo == same).map(|c| (c, spec))
    }) else {
        return false;
    };
    let cited = cited_of(source, f);
    let attached = attach_citation(db, &held.todo, &cited, spec.due_ts(), now).and_then(|_| {
        if held.committed.is_some() || spec.origin != followups::Origin::Made {
            return Ok(());
        }
        commit_todo(db, &held.todo, spec.due_ts(), now)?;
        if let Some(ask) = followups::commitment_of(db, &held.todo)? {
            followups::transition(
                db,
                ask.id,
                &[followups::State::Open, followups::State::Failed],
                followups::State::Done,
                &followups::Change {
                    answer: Some("yes"),
                    result: Some(&json!({ "own": f.at.id })),
                    ..followups::Change::default()
                },
                now,
            )?;
        }
        Ok(())
    });
    if let Err(e) = attached {
        tracing::info!(
            "scout.scan {source}: {} not attached to todo {}: {}",
            f.at.id,
            held.todo,
            e.message()
        );
        return false;
    }
    true
}

/// Who a commitment comes from is the message's author, never the model's say: one the user made rests on a message
/// they sent, one asked of them on someone else's.
fn fits(spec: &followups::Spec, at: &Message) -> Result<(), String> {
    match spec {
        followups::Spec::Commitment(c) if c.origin == followups::Origin::Made && !at.from_me => {
            Err("a commitment the user made rests on a message they sent".to_owned())
        }
        followups::Spec::Commitment(c) if c.origin == followups::Origin::Asked && at.from_me => {
            Err("a commitment asked of the user rests on someone else's message".to_owned())
        }
        _ => Ok(()),
    }
}

/// A finding's follow-ups, checked, written under its todo's id with the message they answer (built from the batch,
/// never by the model). One that fails its check is an issue line; the finding stands either way.
fn record_followups(db: &Db, id: &str, source: Source, f: &Finding, now: f64, tally: &mut Tally) {
    let channel = source.to_string();
    let target = cited_of(source, f);
    for raw in f.followups.iter().take(followups::PER_FINDING) {
        let written = followups::parse(raw, &channel)
            .and_then(|spec| fits(&spec, &f.at).map(|()| spec))
            .map_err(|why| format!("follow-up of {id} dropped: {why}: {}", stringify(raw)))
            .and_then(|spec| {
                followups::insert(db, id, &target, &spec, now)
                    .map_err(|e| format!("follow-up of {id} not written: {}", e.message()))
            });
        if let Err(issue) = written {
            tally.issues.push(issue);
        }
    }
}

/// The notice a scan tells the main session, as `[scout] subject` and its body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub subject: String,
    pub body: String,
}

impl Report {
    /// The `scan.report` event: what the main session reads as `[scout] <source>: <text>`, the subject past the
    /// source's name, then the body.
    pub fn scan_report(&self, source: Source) -> ScanReport {
        let head = self
            .subject
            .strip_prefix(&format!("{source}: "))
            .unwrap_or(&self.subject);
        ScanReport {
            source: source.to_string(),
            text: format!("{head}\n{}", self.body),
        }
    }
}

/// The scan's one notice: its CRITICAL and HIGH findings, which the main session may need to act on before the Inbox
/// is read; none when it found none. Everything else a scan did stays in the panel and the log.
pub fn urgent_report(o: &ScanOutcome) -> Option<Report> {
    if o.urgent.is_empty() {
        return None;
    }
    let fate = "Recorded as todos.";
    let body = o
        .urgent
        .iter()
        .map(|u| format!("- {u}"))
        .chain(std::iter::once(fate.to_owned()))
        .chain(backfill_line(o))
        .collect::<Vec<_>>()
        .join("\n");
    Some(Report {
        subject: format!("{}: {} urgent", o.source, o.urgent.len()),
        body,
    })
}

/// The window a source's first scan read, as its notice and its log say it; none for a source that had a cursor.
fn backfill_line(o: &ScanOutcome) -> Option<String> {
    let since = o.backfill_since.as_deref()?;
    Some(format!(
        "First scan of {}: messages since {since} (scout.backfill-days).",
        o.source
    ))
}

/// What a scan reaches outside the db that `vigied` supplies: Mimic, where reports go, the phone push and the runner
/// of `!cmd` MCP headers.
#[derive(Clone)]
pub struct LiveScan {
    pub mimic: MimicClient,
    pub reporter: Arc<dyn ScanReporter>,
    pub push: Push,
    pub exec: Arc<dyn Exec>,
}

impl std::fmt::Debug for LiveScan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveScan")
            .field("reporter", &self.reporter)
            .finish_non_exhaustive()
    }
}

/// The live deps of a scan started by vigied.
fn live_deps(live: &LiveScan, env: &Env, clock: &Arc<dyn Clock>) -> Result<ScanDeps, Error> {
    let fetch_deps = FetchDeps::live(env, Arc::clone(&live.exec), Arc::clone(clock));
    let fetch: ScanFetch = Arc::new(move |db, source, options| {
        let deps = fetch_deps.clone();
        Box::pin(async move { fetch_source(&db, source, options, &deps).await })
    });
    let state_dir = StateDir::resolve(env)?.path().to_path_buf();
    let prefilter: ScanPrefilter = {
        let (env, clock, dir) = (env.clone(), Arc::clone(clock), state_dir.clone());
        Arc::new(move |messages, findings| {
            let (env, clock, dir) = (env.clone(), Arc::clone(&clock), dir.clone());
            Box::pin(async move {
                let channels = config(&env)?
                    .slack
                    .and_then(|s| s.channels)
                    .unwrap_or_default();
                shadow_batch(
                    &messages,
                    &findings,
                    clock.now(),
                    &ShadowOpts {
                        channels: &channels,
                        dir: &dir,
                    },
                )
                .map(drop)
            })
        })
    };
    Ok(ScanDeps {
        fetch,
        model: live.mimic.clone(),
        reporter: Arc::clone(&live.reporter),
        push: Arc::clone(&live.push),
        state_dir,
        prefilter: Some(prefilter),
    })
}

/// Opens the scan's own db connection.
pub type OpenDb = Arc<dyn Fn() -> Result<Db, Error> + Send + Sync>;

/// A fresh connection to the state dir's db, for a task that outlives the firing that started it.
pub fn own_db(env: &Env) -> OpenDb {
    let env = env.clone();
    Arc::new(move || {
        let dir = StateDir::resolve(&env)?;
        Db::open(&dir.db_file(), &env)
    })
}

/// A scan started from the `scout.scan` schedule and left running: the firing returns at once, so a scan's model runs
/// never hold the scheduler, and the scan ends by recording `scan_end_ts`, which the run button reads as done. It holds
/// its own db connection (`open`); what escapes it, a connection that will not open included, is logged, the main
/// session having been told by the scan itself. It never fails.
pub async fn start_scan(
    source: Source,
    live: LiveScan,
    open: OpenDb,
    env: Env,
    clock: Arc<dyn Clock>,
) {
    let ran = async {
        let db = Arc::new(Mutex::new(open()?));
        let deps = live_deps(&live, &env, &clock)?;
        scan_source(&db, source, clock.as_ref(), &deps).await
    }
    .await;
    if let Err(e) = ran {
        tracing::info!("scout.scan {source}: {}", e.message());
    }
}
