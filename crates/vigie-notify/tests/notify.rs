//! The ntfy publisher, the `notify.sync` collector and the verbs' logic `notify` and `notify-sync`
//! (`vigie_notify`): the TS daemon cases (`notify.sync collector` through the scheduler's registry, `notify.sync
//! in-process`), the TS verb cases (all four, against an in-process ntfy and the secret store as `vigie-channels`'
//! `secrets` suite sets it up) and the `notify` half of the TS isolation case 6.
//!
//! The ntfy is an in-process host (`vigie_core::http::mount_host`): no socket. TS's `registerHandler("notify.sync", p =>
//! notifySync(p, { endpoint }))` is `collect_verdicts` with the endpoint injected. Vigie fires the schedule row through the scheduler's registry and reads
//! the row's `last_status`: a failure is `error: …`, and the next slot is the retry.
//!
//! Left out here: the verb leaves (`vigie notify`, `vigie notify-sync`, their exit codes and the once-per-process
//! warning printed through the built binary), which no unit test reaches. Also: the push's body and buttons,
//! `answer_action`'s shape, a push with no `actions`, the scan-end push's exact body and the firing of `notify-sync`
//! through the registry.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};
use vigie_channels::exec::{FakeExec, Ran};
use vigie_channels::secrets::{Scope, SecretStore};
use vigie_core::http::{HostFuture, HostRequest, HttpClient, InProcessHost, RawReply};
use vigie_core::{Clock, Env, FakeClock};
use vigie_db::Db;
use vigie_notify::ntfy::{
    Ntfy, Push, answer_action, answer_topic, notify, ntfy_endpoint, publish_ntfy, scan_push,
    verdict_actions,
};
use vigie_notify::sync::{NotifySync, collect_verdicts, notify_cursor, notify_log, notify_sync};
use vigie_scout::schedule::ensure_schedules;
use vigie_scout::scheduler::{Actions, Scheduler};
use vigie_scout::tracker::{claim_scan, scan_end};
use vigie_store::store::{NewTodo, TodoSource, add_todo};
use vigie_testkit::channels::Keys;

const T0: f64 = 1_800_000_000.0;

// ── an in-process ntfy ──────────────────────────────────────────────────────────────────────────────────────────────

/// One request the fake saw.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    query: String,
    auth: Option<String>,
    body: String,
}

#[derive(Debug)]
struct Behaviour {
    status: u16,
    feed: String,
    /// The `Authorization` the topic wants, else 403.
    token: Option<String>,
}

type Shared = Arc<Mutex<(Behaviour, Vec<Seen>)>>;

struct NtfyHost(Shared);

impl InProcessHost for NtfyHost {
    fn handle(&self, request: HostRequest) -> HostFuture {
        let auth = request.header("authorization").map(str::to_owned);
        let mut shared = self.0.lock().unwrap();
        shared.1.push(Seen {
            method: request.method.clone(),
            path: request.url.path().to_owned(),
            query: request.url.query().unwrap_or_default().to_owned(),
            auth: auth.clone(),
            body: String::from_utf8_lossy(&request.body).into_owned(),
        });
        let (status, body) = if let Some(token) = &shared.0.token
            && auth.as_deref() != Some(&format!("Bearer {token}"))
        {
            (403, "forbidden".to_owned())
        } else {
            (shared.0.status, shared.0.feed.clone())
        };
        Box::pin(std::future::ready(Ok(RawReply {
            status,
            headers: Vec::new(),
            body,
        })))
    }
}

/// An ntfy mounted in the process.
struct Fake {
    url: String,
    shared: Shared,
}

impl Fake {
    fn start() -> Fake {
        let shared: Shared = Arc::new(Mutex::new((
            Behaviour {
                status: 200,
                feed: String::new(),
                token: None,
            },
            Vec::new(),
        )));
        let url = vigie_testkit::mount_unique("ntfy", Arc::new(NtfyHost(Arc::clone(&shared))));
        Fake { url, shared }
    }

    fn url(&self) -> String {
        self.url.clone()
    }

    fn set(&self, status: u16, feed: &str, token: Option<&str>) {
        let mut shared = self.shared.lock().unwrap();
        shared.0 = Behaviour {
            status,
            feed: feed.to_owned(),
            token: token.map(str::to_owned),
        };
    }

    fn seen(&self) -> Vec<Seen> {
        self.shared.lock().unwrap().1.clone()
    }

    fn endpoint(&self, token: &str) -> Ntfy {
        Ntfy {
            base: self.url(),
            token: token.to_owned(),
            topic: "answers".to_owned(),
        }
    }
}

/// A host nothing answers: every request fails to connect.
fn dead_url() -> String {
    vigie_testkit::dead_url()
}

// ── the world ───────────────────────────────────────────────────────────────────────────────────────────────────────

/// A world with a throwaway age key the secret store seals to, a `channels.json` path, and the state dir made.
struct Suite {
    keys: Keys,
    clock: Arc<dyn Clock>,
}

impl Suite {
    fn new() -> Suite {
        Suite {
            keys: Keys::new(),
            clock: Arc::new(FakeClock::new(T0)),
        }
    }

    fn env(&self) -> &Env {
        self.keys.env()
    }

    fn state(&self) -> PathBuf {
        self.keys.state_dir()
    }

    /// channels.json: `{"ntfy": …}`, or `{}`.
    fn configure(&self, ntfy: Option<Value>) {
        let config = ntfy.map_or_else(|| json!({}), |ntfy| json!({ "ntfy": ntfy }));
        std::fs::write(
            self.keys.config_dir().join("channels.json"),
            config.to_string(),
        )
        .unwrap();
    }

    /// `vigie secret set perso/NTFY_TOKEN`.
    fn store_token(&self, value: &str) {
        let db = self.keys.state_db();
        SecretStore::new(&db, self.env())
            .put(Scope::Perso, "NTFY_TOKEN", value, T0)
            .unwrap();
    }

    fn http(&self) -> HttpClient {
        HttpClient::new(self.env()).unwrap()
    }

    /// The scheduler as `vigied` registers `notify.sync`, over the state dir's db with its default rows, running in
    /// `env`.
    fn scheduler(&self, env: &Env) -> (Scheduler, Arc<Mutex<Db>>) {
        let db = self.keys.state_db();
        ensure_schedules(&db, T0).unwrap();
        let db = Arc::new(Mutex::new(db));
        let scheduler = Scheduler::new(
            Arc::clone(&db),
            Arc::clone(&self.clock),
            env.clone(),
            Actions::default().with("notify.sync", Arc::new(NotifySync::live(env))),
        );
        (scheduler, db)
    }

    /// `notify-sync` fired now: what the row records.
    async fn fire(&self, scheduler: &Scheduler) -> String {
        let row = scheduler.run_now("notify-sync").await.unwrap();
        row["last_status"].as_str().unwrap().to_owned()
    }

    fn log_lines(&self) -> Vec<Value> {
        std::fs::read_to_string(notify_log(&self.state()))
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn cursor(&self) -> String {
        std::fs::read_to_string(notify_cursor(&self.state()))
            .unwrap()
            .trim()
            .to_owned()
    }
}

// ── notify.sync collector ───────────────────────────────────────────────────────────────────────────────────────────

/// The path `VIGIE_NOTIFY_SYNC` names: the file only has to exist (the collector runs through the injected exec).
fn collector_path(suite: &Suite) -> String {
    let path = suite.keys.root().join("vigie-notify-sync");
    std::fs::write(
        &path,
        "a stub: the collector runs through the injected exec\n",
    )
    .unwrap();
    path.to_string_lossy().into_owned()
}

/// An exec that answers `path` (the collector) with `ran`.
fn collector(path: &str, ran: Ran) -> Arc<FakeExec> {
    Arc::new(FakeExec::new().on(path, ran))
}

#[tokio::test]
async fn the_override_collectors_json_is_the_jobs_result() {
    let s = Suite::new();
    let path = collector_path(&s);
    let env = s.env().clone().with("VIGIE_NOTIFY_SYNC", &path);
    let exec = collector(
        &path,
        Ran::ok(r#"{"new_answers": 2, "answers": [], "sends": []}"#),
    );
    let out = notify_sync(&env, exec.clone(), &s.http(), T0)
        .await
        .unwrap();
    assert_eq!(out, json!({ "new_answers": 2, "answers": [], "sends": [] }));
    assert_eq!(exec.calls()[0].argv, [path]);
}

#[tokio::test]
async fn a_failing_collector_fails_the_job_so_it_is_retried() {
    let s = Suite::new();
    let path = collector_path(&s);
    let env = s.env().clone().with("VIGIE_NOTIFY_SYNC", &path);
    let exec = collector(&path, Ran::code(3).with_err("ntfy down"));
    let error = notify_sync(&env, exec, &s.http(), T0).await.unwrap_err();
    assert_eq!(
        error.message(),
        format!("Command '{path}' returned non-zero exit status 3: ntfy down")
    );
}

#[tokio::test]
async fn an_override_that_is_not_installed_is_a_skipped_firing_never_an_error() {
    let s = Suite::new();
    let absent = s.keys.root().join("absent");
    let env = s
        .env()
        .clone()
        .with("VIGIE_NOTIFY_SYNC", absent.to_string_lossy());
    let exec = collector(&absent.to_string_lossy(), Ran::ok("{}"));
    let out = notify_sync(&env, exec.clone(), &s.http(), T0)
        .await
        .unwrap();
    assert_eq!(
        out,
        json!({ "skipped": format!("{} not installed", absent.display()) })
    );
    assert!(exec.calls().is_empty(), "nothing ran");
    // The registry's firing says the same, and the row stays on.
    let (scheduler, _) = s.scheduler(&env);
    assert_eq!(
        s.fire(&scheduler).await,
        format!("skipped: {} not installed", absent.display())
    );
}

#[tokio::test]
async fn output_that_is_not_json_fails_the_job() {
    let s = Suite::new();
    let path = collector_path(&s);
    let env = s.env().clone().with("VIGIE_NOTIFY_SYNC", &path);
    let exec = collector(&path, Ran::ok("partial output"));
    let error = notify_sync(&env, exec, &s.http(), T0).await.unwrap_err();
    assert!(error.message().contains("expected value"), "{error:?}");
}

// ── notify.sync in-process ──────────────────────────────────────────────────────────────────────────────────────────

fn message(id: &str, time: i64, text: &str) -> String {
    json!({ "event": "message", "id": id, "message": text, "time": time, "topic": "answers" })
        .to_string()
}

/// TS's `registerHandler("notify.sync", (p) => notifySync(p, { endpoint }))`: the collector on a given endpoint. A
/// failure is the error the firing would record.
async fn collect(s: &Suite, endpoint: Ntfy) -> Result<Value, vigie_core::Error> {
    collect_verdicts(s.env(), &s.http(), Some(endpoint)).await
}

#[tokio::test]
async fn folds_a_thumb_up_and_a_thumb_down_into_the_log_once_each_then_a_rerun_adds_nothing() {
    let s = Suite::new();
    let ntfy = Fake::start();
    ntfy.set(
        200,
        &[
            json!({ "event": "open", "id": "o1", "time": 1_800_000_000, "topic": "answers" })
                .to_string(),
            message(
                "v1",
                1_800_000_001,
                "verdict:up :: Ship it :: 8be666a90f216227",
            ),
            message("x1", 1_800_000_002, "an unrelated push body"),
            message("v2", 1_800_000_003, "verdict:down :: Ship it"),
            message(
                "v1",
                1_800_000_001,
                "verdict:up :: Ship it :: 8be666a90f216227",
            ),
            String::new(),
        ]
        .join("\n"),
        Some("tok"),
    );
    std::fs::write(
        notify_log(&s.state()),
        format!(
            "{}\n",
            json!({ "decision": "send", "id": "s1", "title": "Ship it" })
        ),
    )
    .unwrap();

    let out = collect(&s, ntfy.endpoint("tok")).await.unwrap();
    assert_eq!(out["new_answers"], 2);
    let lines = s.log_lines();
    assert_eq!(lines.len(), 3);
    assert_eq!(
        lines[1..],
        [
            json!({ "decision": "answer", "id": "v1", "ts": "2027-01-15T08:00:01Z", "verdict": "up",
                    "what": "verdict:up :: Ship it :: 8be666a90f216227" }),
            json!({ "decision": "answer", "id": "v2", "ts": "2027-01-15T08:00:03Z", "verdict": "down",
                    "what": "verdict:down :: Ship it" }),
        ]
    );
    // The log line is written as TS's `JSON.stringify` does, keys in its order.
    let text = std::fs::read_to_string(notify_log(&s.state())).unwrap();
    assert!(text.contains(
        r#"{"decision":"answer","id":"v1","ts":"2027-01-15T08:00:01Z","verdict":"up","what":"verdict:up :: Ship it :: 8be666a90f216227"}"#
    ));
    // The cursor is the last message's publish time, not an id: ntfy forgets ids, a timestamp never goes blind.
    assert_eq!(s.cursor(), "1800000003");
    assert_eq!(
        std::fs::metadata(notify_cursor(&s.state()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    assert_eq!(
        collect(&s, ntfy.endpoint("tok")).await.unwrap()["new_answers"],
        0
    );
    assert_eq!(s.log_lines().len(), 3);
    // No cursor on the first run reads all the topic holds; the second starts at the last time read.
    let since: Vec<String> = ntfy.seen().into_iter().map(|r| r.query).collect();
    assert_eq!(
        since,
        ["poll=1&since=all", "poll=1&since=1800000003"].map(str::to_owned)
    );
}

#[tokio::test]
async fn a_pushs_thumb_up_button_publishes_on_the_very_topic_the_collector_reads_and_its_tap_is_logged()
 {
    let s = Suite::new();
    let ntfy = Fake::start();
    let endpoint = ntfy.endpoint("tok");
    let button = &verdict_actions(&endpoint, "Ship it", "8be666a90f216227")[0];
    let tapped: Value = serde_json::from_str(button["body"].as_str().unwrap()).unwrap();
    // Played back as ntfy would store the tap: the button's own message, on the button's own topic.
    ntfy.set(
        200,
        &format!(
            "{}\n",
            json!({ "event": "message", "id": "tap1", "message": tapped["message"], "time": 1_800_000_000,
                    "topic": tapped["topic"] })
        ),
        Some("tok"),
    );
    collect(&s, endpoint.clone()).await.unwrap();
    let paths: Vec<String> = ntfy.seen().into_iter().map(|r| r.path).collect();
    assert_eq!(
        paths,
        [format!("/{}/json", tapped["topic"].as_str().unwrap())]
    );
    assert_eq!(tapped["topic"], answer_topic(&endpoint));
    let logged: Vec<Value> = s
        .log_lines()
        .iter()
        .map(|l| json!([l["id"], l["verdict"], l["what"]]))
        .collect();
    assert_eq!(
        logged,
        [json!([
            "tap1",
            "up",
            "verdict:up :: Ship it :: 8be666a90f216227"
        ])]
    );
}

#[tokio::test]
async fn a_cursor_that_is_not_a_time_like_the_message_id_an_earlier_build_wrote_reads_the_whole_topic_again()
 {
    let s = Suite::new();
    let ntfy = Fake::start();
    std::fs::write(notify_cursor(&s.state()), "ilchefWhFSct\n").unwrap();
    ntfy.set(
        200,
        &format!("{}\n", message("v9", 1_800_000_009, "verdict:up :: late")),
        Some("tok"),
    );
    collect(&s, ntfy.endpoint("tok")).await.unwrap();
    let since: Vec<String> = ntfy.seen().into_iter().map(|r| r.query).collect();
    assert_eq!(since, ["poll=1&since=all"]);
    let ids: Vec<Value> = s.log_lines().iter().map(|l| l["id"].clone()).collect();
    assert_eq!(ids, [json!("v9")]);
    assert_eq!(s.cursor(), "1800000009");
}

#[tokio::test]
async fn an_unreachable_topic_fails_the_job_with_the_endpoint_named_and_the_cursor_and_log_stay() {
    let s = Suite::new();
    std::fs::write(notify_cursor(&s.state()), "1795247486\n").unwrap();
    let endpoint = Ntfy {
        base: dead_url(),
        token: "tok".to_owned(),
        topic: "answers".to_owned(),
    };
    let error = collect(&s, endpoint).await.unwrap_err();
    assert!(
        error
            .message()
            .contains("notify.sync: ntfy unreachable at http://dead-"),
        "{error}"
    );
    assert_eq!(s.cursor(), "1795247486");
    assert_eq!(s.log_lines(), Vec::<Value>::new());
}

#[tokio::test]
async fn a_topic_that_answers_non_200_fails_the_job_too_never_passing_as_empty() {
    let s = Suite::new();
    let ntfy = Fake::start();
    ntfy.set(200, "", Some("tok"));
    let error = collect(&s, ntfy.endpoint("wrong")).await.unwrap_err();
    assert!(error.message().contains("http 403"), "{error}");
}

#[tokio::test]
async fn no_endpoint_is_skipped_and_the_real_handler_reads_the_config_and_the_store() {
    let s = Suite::new();
    // Nothing configured: skipped, as `vigie notify-sync` prints it.
    let out = notify_sync(s.env(), Arc::new(FakeExec::new()), &s.http(), T0)
        .await
        .unwrap();
    assert_eq!(out, json!({ "skipped": "ntfy not configured" }));
    let (scheduler, _) = s.scheduler(s.env());
    assert_eq!(s.fire(&scheduler).await, "skipped: ntfy not configured");

    // Configured: the action the registry runs reads channels.json, the store's token and the state dir.
    let ntfy = Fake::start();
    ntfy.set(
        200,
        &format!("{}\n", message("v1", 1_800_000_001, "verdict:down :: t")),
        Some("stored"),
    );
    s.configure(Some(
        json!({ "url": format!("{}/", ntfy.url()), "topic": "answers" }),
    ));
    s.store_token("stored");
    assert_eq!(s.fire(&scheduler).await, "1 new answer(s)");
    assert_eq!(s.log_lines().len(), 1);
    // The trailing `/` of the url is trimmed, the topic is the answer topic, the token the store's.
    let seen = ntfy.seen();
    assert_eq!(seen[0].path, "/answers-actions/json");
    assert_eq!(seen[0].auth.as_deref(), Some("Bearer stored"));
}

#[tokio::test]
async fn notify_sync_fires_on_its_slot_through_the_registry_and_folds_the_verdicts() {
    let s = Suite::new();
    let ntfy = Fake::start();
    ntfy.set(
        200,
        &format!("{}\n", message("v1", 1_800_000_001, "verdict:up :: t :: h")),
        None,
    );
    s.configure(Some(json!({ "url": ntfy.url() })));
    let (scheduler, db) = s.scheduler(s.env());
    // Every five minutes: the row's slot is at most 300 s from T0; a tick before it fires nothing, a tick at it fires once.
    let due = db
        .lock()
        .unwrap()
        .conn()
        .query_row(
            "SELECT next_run FROM schedules WHERE name='notify-sync'",
            [],
            |r| r.get::<_, f64>(0),
        )
        .unwrap();
    assert!((T0..=T0 + 300.0).contains(&due), "{due}");
    scheduler.tick(due - 1.0).await;
    assert_eq!(s.log_lines().len(), 0);
    scheduler.tick(due).await;
    let (last, result): (f64, String) = db
        .lock()
        .unwrap()
        .conn()
        .query_row(
            "SELECT last_fire_ts, last_result FROM schedules WHERE name='notify-sync'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(result, "1 new answer(s)");
    assert_eq!(last, T0);
    assert_eq!(s.log_lines().len(), 1);
}

// ── the publisher ───────────────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn the_endpoint_trims_the_url_defaults_the_topic_and_reads_the_token_from_the_store() {
    let s = Suite::new();
    assert_eq!(ntfy_endpoint(s.env(), T0).unwrap(), None);
    s.configure(Some(json!({ "url": "http://h:1//" })));
    assert_eq!(
        ntfy_endpoint(s.env(), T0).unwrap(),
        Some(Ntfy {
            base: "http://h:1".to_owned(),
            token: String::new(),
            topic: "answers".to_owned(),
        })
    );
    s.store_token("secret");
    s.configure(Some(
        json!({ "url": "http://h:1", "topic": "t", "token": "leftover" }),
    ));
    let ep = ntfy_endpoint(s.env(), T0).unwrap().unwrap();
    assert_eq!((ep.token.as_str(), ep.topic.as_str()), ("secret", "t"));
    s.configure(Some(json!({ "topic": "t" })));
    assert_eq!(ntfy_endpoint(s.env(), T0).unwrap(), None);
}

#[test]
fn an_answer_action_carries_the_publish_token_and_the_answer_topic() {
    let ep = Ntfy {
        base: "http://h:1".to_owned(),
        token: "tok".to_owned(),
        topic: "answers".to_owned(),
    };
    assert_eq!(
        answer_action(&ep, "👍 useful", "m"),
        json!({
            "action": "http",
            "body": "{\"message\":\"m\",\"topic\":\"answers-actions\"}",
            "clear": true,
            "headers": { "content-type": "application/json", "Authorization": "Bearer tok" },
            "label": "👍 useful",
            "method": "POST",
            "url": "http://h:1/",
        })
    );
    let open = Ntfy {
        token: String::new(),
        ..ep.clone()
    };
    assert_eq!(
        answer_action(&open, "l", "m")["headers"],
        json!({ "content-type": "application/json" })
    );
    let labels: Vec<Value> = verdict_actions(&ep, "t", "h")
        .iter()
        .map(|a| a["label"].clone())
        .collect();
    assert_eq!(labels, [json!("👍 useful"), json!("👎 noise")]);
}

#[tokio::test]
async fn a_push_without_actions_is_the_five_keys_in_order() {
    let s = Suite::new();
    let ntfy = Fake::start();
    ntfy.set(200, "{}", None);
    s.configure(Some(json!({ "url": ntfy.url() })));
    let push = Push {
        actions: None,
        message: "m",
        priority: 3,
        tags: &["telescope"],
        title: "t",
    };
    let sent = publish_ntfy(&s.http(), s.env(), T0, &push).await.unwrap();
    assert_eq!(sent, "sent");
    let seen = ntfy.seen();
    assert_eq!(
        (seen[0].method.as_str(), seen[0].path.as_str()),
        ("POST", "/")
    );
    assert_eq!(
        seen[0].body,
        r#"{"message":"m","priority":3,"tags":["telescope"],"title":"t","topic":"answers"}"#
    );
    assert_eq!(seen[0].auth, None);
}

// ── vigie notify ────────────────────────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn posts_title_and_message_to_the_configured_topic_with_the_stores_token_and_prints_sent() {
    let s = Suite::new();
    let ntfy = Fake::start();
    ntfy.set(200, "{}", None);
    s.store_token("stored-token");
    // A token left in channels.json from before the store is never the one sent.
    s.configure(Some(
        json!({ "token": "leftover-token", "topic": "answers", "url": ntfy.url() }),
    ));
    let sent = notify(&s.http(), s.env(), T0, "lead: done", "X is verified")
        .await
        .unwrap();
    assert_eq!(sent, "sent");
    let seen = ntfy.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].auth.as_deref(), Some("Bearer stored-token"));
    let mut body: Map<String, Value> = serde_json::from_str(&seen[0].body).unwrap();
    let actions = body.remove("actions").unwrap();
    assert_eq!(
        Value::Object(body),
        json!({ "message": "X is verified", "priority": 3, "tags": ["telescope"], "title": "lead: done",
                "topic": "answers" })
    );
    // Two verdict buttons, each publishing its verdict on the answer topic the collector reads.
    let buttons = actions.as_array().unwrap();
    let labels: Vec<&str> = buttons
        .iter()
        .map(|b| b["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["👍 useful", "👎 noise"]);
    let bodies: Vec<Value> = buttons
        .iter()
        .map(|b| serde_json::from_str(b["body"].as_str().unwrap()).unwrap())
        .collect();
    assert!(bodies.iter().all(|b| b["topic"] == "answers-actions"));
    let up = bodies[0]["message"].as_str().unwrap();
    let down = bodies[1]["message"].as_str().unwrap();
    let handle = |m: &str, prefix: &str| {
        let h = m.strip_prefix(prefix).unwrap().to_owned();
        assert!(
            h.len() == 16
                && h.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "{m}"
        );
        h
    };
    let up = handle(up, "verdict:up :: lead: done :: ");
    let down = handle(down, "verdict:down :: lead: done :: ");
    // One handle per push.
    assert_eq!(up, down);
    assert!(
        buttons
            .iter()
            .all(|b| b["url"] == format!("{}/", ntfy.url()))
    );
}

#[tokio::test]
async fn with_no_token_in_the_store_pushes_without_authorization() {
    let s = Suite::new();
    let ntfy = Fake::start();
    ntfy.set(200, "{}", None);
    s.configure(Some(json!({ "topic": "answers", "url": ntfy.url() })));
    let sent = notify(&s.http(), s.env(), T0, "lead: done", "X is verified")
        .await
        .unwrap();
    assert_eq!(sent, "sent");
    assert_eq!(ntfy.seen()[0].auth, None);
}

#[tokio::test]
async fn answers_with_the_status_when_the_server_refuses() {
    let s = Suite::new();
    let ntfy = Fake::start();
    ntfy.set(500, "{}", None);
    s.configure(Some(json!({ "url": ntfy.url() })));
    let sent = notify(&s.http(), s.env(), T0, "lead: done", "X is verified")
        .await
        .unwrap();
    assert_eq!(sent, "failed: http 500");
}

#[tokio::test]
async fn answers_off_when_no_ntfy_endpoint_is_configured() {
    let s = Suite::new();
    s.configure(None);
    let sent = notify(&s.http(), s.env(), T0, "lead: done", "X is verified")
        .await
        .unwrap();
    assert_eq!(sent, "off");
}

// ── the scan's end ──────────────────────────────────────────────────────────────────────────────────────────────────

fn finding(title: &str, msg_id: &str, now: f64, db: &Db) -> String {
    add_todo(
        db,
        &NewTodo {
            title: title.to_owned(),
            text: format!("{title}: Nadine asked twice"),
            sources: vec![TodoSource {
                channel: "gmail-work".to_owned(),
                msg_id: msg_id.to_owned(),
                permalink: None,
                sender: None,
                msg_ts: None,
                chat: None,
            }],
            source: None,
            recorded_by: None,
            level: None,
        },
        now,
    )
    .unwrap()
    .id
}

#[tokio::test]
async fn the_scan_end_push_is_one_t_id_title_line_per_finding_under_scout_n_findings() {
    let s = Suite::new();
    let ntfy = Fake::start();
    ntfy.set(200, "{}", None);
    s.configure(Some(json!({ "topic": "answers", "url": ntfy.url() })));
    let db = Arc::new(Mutex::new(s.keys.state_db()));
    {
        let db = db.lock().unwrap();
        db.conn().execute("DELETE FROM scout_pauses", []).unwrap();
        db.conn()
            .execute(
                "INSERT INTO scout_scans (source, created_ts) VALUES ('gmail-work', ?1)",
                [T0],
            )
            .unwrap();
        assert!(claim_scan(&db, "gmail-work", T0, T0 - 3.0 * 3600.0).unwrap());
    }
    let (first, second) = {
        let db = db.lock().unwrap();
        (
            finding("Send the deck", "m1", T0 + 1.0, &db),
            finding("Book the room", "m2", T0 + 2.0, &db),
        )
    };
    let push = scan_push(s.env().clone(), Arc::clone(&s.clock));
    let out = scan_end(&db, "gmail-work", T0 + 3.0, &push).await.unwrap();
    assert_eq!(out.pushed.as_deref(), Some("sent"));
    assert_eq!(out.todos, vec![first.clone(), second.clone()]);

    let seen = ntfy.seen();
    assert_eq!(seen.len(), 1);
    let body: Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(body["title"], "scout: 2 finding(s)");
    // The exact body: `T<id> <title>`, one per line, the todo's own id.
    assert_eq!(
        body["message"],
        format!("T{first} Send the deck\nT{second} Book the room")
    );
    assert_eq!(body["topic"], "answers");
    // Every push asks the user for a verdict.
    assert_eq!(body["actions"].as_array().unwrap().len(), 2);
}

// ── isolation, the notify half ──────────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_push_with_a_live_config_never_sends_a_test_must_not_post_off_loopback() {
    let s = Suite::new();
    s.configure(Some(
        json!({ "token": "t", "topic": "Wellm", "url": "https://ntfy.invalid" }),
    ));
    let sent = notify(&s.http(), s.env(), T0, "t", "m").await.unwrap();
    assert!(
        sent.starts_with("failed: a test must not POST to https://ntfy.invalid"),
        "{sent}"
    );
}
