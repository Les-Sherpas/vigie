//! `POST /v1/test/seed` (spec §10.3): the e2e harness's seed, to-dos and what they rest on written straight into
//! `vigie.db` with the fields the harness's SQL seeds wrote into the host's. It is not in the `OpenAPI` document and
//! answers 404, as a path that is not served, unless `vigied` runs with `VIGIE_TEST_SEED=1`.

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};
use utoipa_axum::router::OpenApiRouter;
use vigie_core::Error;
use vigie_store::generation;

use crate::Shared;
use crate::caps::read;
use crate::error::{ApiError, ApiResult, ok};
use crate::extract::decode;

/// A seed is a volume of rows (the harness's `volume.ts`): far over the 64 KiB of other bodies.
pub const SEED_MAX: usize = 16 * 1024 * 1024;

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new().route("/test/seed", post(seed))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedTodo {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    text: String,
    #[serde(default = "from_panel")]
    source: String,
    #[serde(default = "state_new")]
    state: String,
    #[serde(default = "level_none")]
    level: String,
    postponed_until: Option<f64>,
    #[serde(default)]
    note: String,
    created_ts: Option<f64>,
    updated_ts: Option<f64>,
    recorded_by: Option<String>,
    old_id: Option<String>,
    seen_ts: Option<f64>,
    state_ts: Option<f64>,
    channel: Option<String>,
    cited_ts: Option<f64>,
    #[serde(default)]
    commitment: i64,
    due_ts: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedEvent {
    todo_id: String,
    ts: Option<f64>,
    #[serde(default = "state_new")]
    state: String,
    postponed_until: Option<f64>,
    #[serde(default)]
    note: String,
    #[serde(default = "by_main")]
    source: String,
    #[serde(default = "level_none")]
    level: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedSource {
    todo_id: String,
    channel: String,
    msg_id: String,
    permalink: Option<String>,
    sender: Option<String>,
    msg_ts: Option<f64>,
    chat: Option<String>,
}

/// A link of a to-do to a host ticket. `closed` is `true` (closed now), `false` or none (open), or the time it
/// closed; `closed_ts` says the time outright.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedLink {
    todo_id: String,
    workspace: String,
    slug: String,
    created_ts: Option<f64>,
    #[serde(default)]
    closed: Option<Value>,
    closed_ts: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedScan {
    source: String,
    created_ts: Option<f64>,
    scan_start_ts: Option<f64>,
    scan_end_ts: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedSchedule {
    name: String,
    action: String,
    arg: Option<String>,
    schedule: String,
    #[serde(default = "in_paris")]
    tz: String,
    #[serde(default = "on")]
    enabled: bool,
    next_run: Option<f64>,
    last_fire_ts: Option<f64>,
    last_result: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Seed {
    #[serde(default)]
    todos: Vec<SeedTodo>,
    #[serde(default)]
    events: Vec<SeedEvent>,
    #[serde(default)]
    sources: Vec<SeedSource>,
    #[serde(default)]
    links: Vec<SeedLink>,
    #[serde(default)]
    scans: Vec<SeedScan>,
    #[serde(default)]
    schedules: Vec<SeedSchedule>,
    id_seq: Option<i64>,
}

fn from_panel() -> String {
    "panel".to_owned()
}
fn state_new() -> String {
    "new".to_owned()
}
fn level_none() -> String {
    "NONE".to_owned()
}
fn by_main() -> String {
    "main".to_owned()
}
fn in_paris() -> String {
    vigie_core::iso::TZ.to_owned()
}
fn on() -> bool {
    true
}

/// What a link's `closed` says: the time it closed, or none while it is open.
fn closed_ts(link: &SeedLink, now: f64) -> Result<Option<f64>, ApiError> {
    if link.closed_ts.is_some() {
        return Ok(link.closed_ts);
    }
    match &link.closed {
        None | Some(Value::Null | Value::Bool(false)) => Ok(None),
        Some(Value::Bool(true)) => Ok(Some(now)),
        Some(Value::Number(n)) => Ok(n.as_f64()),
        Some(_) => Err(ApiError::invalid(
            "links: closed is true, false or the time it closed",
        )),
    }
}

fn write(conn: &Connection, seed: &Seed, now: f64) -> Result<Value, SeedFailure> {
    for t in &seed.todos {
        let created = t.created_ts.unwrap_or(now);
        conn.execute(
            "INSERT INTO todos (id, text, source, state, postponed_until, note, created_ts, updated_ts, recorded_by, title,
                                level, old_id, seen_ts, state_ts, channel, cited_ts, commitment, due_ts)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                t.id,
                t.text,
                t.source,
                t.state,
                t.postponed_until,
                t.note,
                created,
                t.updated_ts.unwrap_or(created),
                t.recorded_by,
                t.title,
                t.level,
                t.old_id,
                t.seen_ts,
                t.state_ts,
                t.channel,
                t.cited_ts,
                t.commitment,
                t.due_ts
            ],
        )?;
    }
    for e in &seed.events {
        conn.execute(
            "INSERT INTO todo_events (todo_id, ts, state, postponed_until, note, source, level) VALUES (?,?,?,?,?,?,?)",
            params![
                e.todo_id,
                e.ts.unwrap_or(now),
                e.state,
                e.postponed_until,
                e.note,
                e.source,
                e.level
            ],
        )?;
    }
    for s in &seed.sources {
        conn.execute(
            "INSERT INTO todo_sources (todo_id, channel, msg_id, permalink, sender, msg_ts, chat) VALUES (?,?,?,?,?,?,?)",
            params![s.todo_id, s.channel, s.msg_id, s.permalink, s.sender, s.msg_ts, s.chat],
        )?;
    }
    for l in &seed.links {
        conn.execute(
            "INSERT INTO todo_tickets (todo_id, workspace, slug, created_ts, closed_ts) VALUES (?,?,?,?,?)",
            params![
                l.todo_id,
                l.workspace,
                l.slug,
                l.created_ts.unwrap_or(now),
                closed_ts(l, now)?
            ],
        )?;
    }
    for s in &seed.scans {
        conn.execute(
            "INSERT INTO scout_scans (source, created_ts, scan_start_ts, scan_end_ts) VALUES (?,?,?,?)",
            params![s.source, s.created_ts.unwrap_or(now), s.scan_start_ts, s.scan_end_ts],
        )?;
    }
    for s in &seed.schedules {
        conn.execute(
            "INSERT OR REPLACE INTO schedules (name, action, arg, schedule, tz, enabled, next_run, last_fire_ts, last_result)
             VALUES (?,?,?,?,?,?,?,?,?)",
            params![
                s.name,
                s.action,
                s.arg,
                s.schedule,
                s.tz,
                i64::from(s.enabled),
                s.next_run,
                s.last_fire_ts,
                s.last_result
            ],
        )?;
    }
    if let Some(last) = seed.id_seq {
        conn.execute(
            "INSERT INTO id_seq (one, last) VALUES (1, ?1) ON CONFLICT(one) DO UPDATE SET last = ?1",
            [last],
        )?;
    }
    generation::bump(conn)?;
    Ok(json!({
        "todos": seed.todos.len(),
        "events": seed.events.len(),
        "sources": seed.sources.len(),
        "links": seed.links.len(),
        "scans": seed.scans.len(),
        "schedules": seed.schedules.len(),
        "id_seq": usize::from(seed.id_seq.is_some()),
    }))
}

/// A seed that breaks a constraint (an unknown state, a repeated id, a link to a to-do that is not there) is the
/// caller's input, not a crash.
impl From<rusqlite::Error> for SeedFailure {
    fn from(e: rusqlite::Error) -> SeedFailure {
        match e {
            rusqlite::Error::SqliteFailure(failure, _)
                if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                SeedFailure(ApiError::invalid(format!("the seed does not fit: {e}")))
            }
            other => SeedFailure(ApiError::Core(Error::from(other))),
        }
    }
}

struct SeedFailure(ApiError);

impl From<ApiError> for SeedFailure {
    fn from(e: ApiError) -> SeedFailure {
        SeedFailure(e)
    }
}

impl From<Error> for SeedFailure {
    fn from(e: Error) -> SeedFailure {
        SeedFailure(ApiError::Core(e))
    }
}

async fn seed(State(deps): State<Shared>, body: Body) -> ApiResult {
    if deps.env.get("VIGIE_TEST_SEED") != Some("1") {
        return Err(ApiError::http(
            StatusCode::NOT_FOUND,
            "no route POST /v1/test/seed",
        ));
    }
    let bytes = read(body, SEED_MAX, "the seed").await?;
    let seed: Seed = decode(&bytes)?;
    let now = deps.now();
    let seeded = deps
        .db()
        .tx(|conn| write(conn, &seed, now))
        .map_err(|e: SeedFailure| e.0)?;
    ok(json!({ "seeded": seeded }))
}
