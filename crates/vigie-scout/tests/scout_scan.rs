//! The stateless scan and the `scout.scan` action that starts it: the TS scan suite, every case, over a scout per
//! source and the model a loopback fake Mimic, and the TS jobs suite's `ScoutScan` block (3 cases) on the scheduler,
//! plus the pause cases and the three-hour stuck-scan guard of spec §1.6.
//!
//! The live scan also reads saved non-Mimic models through the OMP transport. An invalid model ref written past the
//! settings check fails the scan and names its setting.
//! What the scan told the main session is the events of the recording [`ScanReporter`]; a notice's `[tag] subject` is
//! the one line the main session reads from them (`[scout] <source>: <text>`).
//! `startScan`'s case asserts the scan resolves when its connection will not open; its stderr line is `tracing`'s, so
//! the line itself is not read.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Value, json};
use support::Mimic;
use tempfile::TempDir;
use vigie_channels::BoxFuture;
use vigie_channels::channels::gmail_mcp;
use vigie_channels::channels::slack_mcp::{SEARCH, SEARCH_PAGE};
use vigie_channels::exec::FakeExec;
use vigie_core::{Clock, Error, FakeClock};
use vigie_db::{Db, testdb};
use vigie_model::ModelClient;
use vigie_scout::batch::{Batch, Message};
use vigie_scout::fetch::{FetchDeps, FetchOptions, Fetched, fetch_source};
use vigie_scout::handlers::{ScanTasks, ScoutScan, ScoutScanSeams, StartScan, scout_scan};
use vigie_scout::pauses;
use vigie_scout::probe::{Probe, ScanProbe, probe};
use vigie_scout::reporter::{RecordingReporter, ScanReport, ScanReporter};
use vigie_scout::row::{ScheduleRow, get_row};
use vigie_scout::scan::{
    LiveScan, OpenDb, ScanDeps, ScanFetch, ScanOutcome, ScanPrefilter, own_db, scan_source,
    start_scan,
};
use vigie_scout::scheduler::{Action, ActionCtx, Actions, Scheduler};
use vigie_scout::seed::{ScheduleSeed, ensure_row};
use vigie_scout::switch::enable_source;
use vigie_scout::tracker::{Push, SOURCES, Source, claim_scan, cursors, read_scout, unseen};
use vigie_store::store::list_todos;
use vigie_store::stored::store_value;
use vigie_testkit::channels::AutoClock;
use vigie_testkit::fake_mcp::{FakeMcpServer, ToolAnswer};
use vigie_testkit::mimic::Turn;
use vigie_testkit::omp;
use vigie_testkit::slack::{FakeSlack, Hit, Opened, search_answer};

/// `Date.parse("2026-11-20T12:00:00+01:00") / 1000`: noon in Paris is 11:00 UTC in November.
const T0: f64 = 1_795_172_400.0;

fn lock(db: &Mutex<Db>) -> MutexGuard<'_, Db> {
    db.lock().unwrap()
}

/// What a fake model call answers: its text, or Mimic's failure of that text.
type Answer = Result<String, String>;

#[allow(clippy::unnecessary_wraps)] // an answer, as `failed_run`'s
fn ok_run(stdout: &str) -> Answer {
    Ok(stdout.to_owned())
}

fn failed_run(error: &str) -> Answer {
    Err(error.to_owned())
}

/// `fixture()`: a scout per source, in a throwaway state dir, the scouts running; the model a fake Mimic.
struct Fx {
    db: Arc<Mutex<Db>>,
    clock: FakeClock,
    reporter: Arc<RecordingReporter>,
    mimic: Mimic,
    state: TempDir,
    /// A case scripted its own model: `deps` leaves it be.
    scripted: AtomicBool,
}

/// One notice's `[tag] subject` line and its body.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sent {
    head: String,
    body: String,
}

impl Fx {
    fn new() -> Fx {
        let db = testdb();
        for source in SOURCES {
            db.conn()
                .execute(
                    "INSERT INTO scout_scans (source, created_ts) VALUES (?1, ?2)",
                    rusqlite::params![source, T0],
                )
                .unwrap();
        }
        Fx {
            db: Arc::new(Mutex::new(db)),
            clock: FakeClock::new(T0),
            reporter: RecordingReporter::new(),
            mimic: Mimic::start(T0),
            state: TempDir::new().unwrap(),
            scripted: AtomicBool::new(false),
        }
    }

    fn state_dir(&self) -> PathBuf {
        self.state.path().to_path_buf()
    }

    /// What the scan told the main session, as the lines the main session reads: the reports.
    fn sent(&self) -> Vec<Sent> {
        self.reporter
            .all()
            .into_iter()
            .map(|r| {
                let (first, rest) = r.text.split_once('\n').unwrap_or((&r.text, ""));
                Sent {
                    head: format!("[scout] {}: {first}", r.source),
                    body: rest.to_owned(),
                }
            })
            .collect()
    }

    fn prompts(&self) -> Vec<String> {
        self.mimic.prompts()
    }

    fn unseen(&self, ids: &[&str]) -> Vec<String> {
        let ids: Vec<String> = ids.iter().map(|s| (*s).to_owned()).collect();
        unseen(&lock(&self.db), Source::Slack, &ids).unwrap()
    }

    fn scan_end_ts(&self, source: &str) -> Option<f64> {
        read_scout(&lock(&self.db), source).unwrap().scan_end_ts
    }

    /// The model answers what `answer` makes of each prompt, a failure as Mimic's 402.
    fn respond(&self, answer: impl Fn(&str) -> Answer + Send + Sync + 'static) {
        self.scripted.store(true, Ordering::SeqCst);
        self.mimic.fake.respond(move |body| {
            let prompt = body["messages"][0]["content"].as_str().unwrap_or_default();
            Some(match answer(prompt) {
                Ok(text) => Turn::Text(text),
                Err(why) => Turn::error(402, "billing_error", &why),
            })
        });
    }

    /// `deps(pages, answers)`: a fetch handing out `pages` in turn, a model answering `answers` in turn (none: a call
    /// that fails with Mimic's `402`).
    fn deps(&self, pages: Vec<Batch>, answers: Vec<Option<String>>) -> ScanDeps {
        let pages = Arc::new(Mutex::new(VecDeque::from(pages)));
        let fetch: ScanFetch = Arc::new(move |_db, _source, _o| {
            let got = pages
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| page(&[], false));
            Box::pin(async move { Ok(Fetched::Batch(got)) })
        });
        if !self.scripted.load(Ordering::SeqCst) {
            let answers = Arc::new(Mutex::new(VecDeque::from(answers)));
            self.mimic.fake.respond(move |_body| {
                Some(match answers.lock().unwrap().pop_front().flatten() {
                    Some(stdout) => Turn::Text(stdout),
                    None => Turn::error(402, "billing_error", "Payment Required"),
                })
            });
        }
        let push: Push = Arc::new(|_, _| Box::pin(async { Ok(None) }));
        ScanDeps {
            fetch,
            model: self.mimic.client.clone(),
            reporter: self.reporter.clone(),
            push,
            state_dir: self.state_dir(),
            prefilter: None,
        }
    }

    async fn scan(&self, source: Source, deps: &ScanDeps) -> ScanOutcome {
        scan_source(&self.db, source, &self.clock, deps)
            .await
            .unwrap()
    }
}

fn message(id: &str, text: &str) -> Message {
    Message {
        chat: None,
        epoch: T0,
        from_me: false,
        id: id.to_owned(),
        kind: None,
        permalink: Some(format!("https://x.slack.com/p{id}")),
        scope: "C1".to_owned(),
        sender: Some("Nadine".to_owned()),
        text: text.to_owned(),
        ts: None,
        mentions: None,
        mentions_me: None,
        replies: None,
    }
}

fn page(messages: &[Message], more: bool) -> Batch {
    Batch {
        cursors: BTreeMap::from([("C1".to_owned(), "1795172400".to_owned())]),
        first: false,
        ids: messages.iter().map(|m| m.id.clone()).collect(),
        messages: messages.to_vec(),
        more,
        source: Source::Slack,
        capped: None,
    }
}

fn finding(id: &str, title: &str, level: &str) -> Value {
    json!({ "evidence": format!("{title}, asked by Nadine"), "level": level, "message": id, "title": title })
}

/// A fetch over `pending`: the unjudged ones, `limit` at a time (50 when none).
fn pending_fetch(db: &Arc<Mutex<Db>>, pending: Vec<Message>) -> ScanFetch {
    let db = Arc::clone(db);
    Arc::new(move |_db, _source, o: FetchOptions| {
        let ids: Vec<String> = pending.iter().map(|m| m.id.clone()).collect();
        let left = unseen(&lock(&db), Source::Slack, &ids).unwrap();
        let next: Vec<Message> = pending
            .iter()
            .filter(|m| left.contains(&m.id))
            .cloned()
            .collect();
        let limit = usize::try_from(o.limit.unwrap_or(50)).unwrap();
        let got = page(&next[..limit.min(next.len())], next.len() > limit);
        Box::pin(async move { Ok(Fetched::Batch(got)) })
    })
}

/// The live call judges a batch through Mimic: the scout's model ref on the wire, the batch in the prompt, the judge's
/// token cap.
#[tokio::test]
async fn the_live_call_judges_a_batch_through_mimic() {
    let fx = Fx::new();
    let answer =
        json!({ "findings": [finding("1700.1", "Send Nadine the deck", "HIGH")], "unclear": [] })
            .to_string();
    store_value(&lock(&fx.db), "scout.model", "mimic/auto:low", T0).unwrap();
    let deps = fx.deps(
        vec![page(
            &[message("1700.1", "Can you send the deck by Friday?")],
            false,
        )],
        vec![Some(answer)],
    );
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!(
        (out.batches, out.judged, out.recorded.len()),
        (1, 1, 1),
        "{out:?}"
    );
    let runs = fx.mimic.fake.requests();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].body["model"], json!("auto"));
    assert_eq!(runs[0].body["output_config"]["effort"], json!("low"));
    assert_eq!(
        runs[0].body["max_tokens"],
        json!(vigie_model::JUDGE_MAX_TOKENS)
    );
    assert_eq!(
        runs[0].authorization.as_deref(),
        Some(format!("Bearer {}", support::KEY).as_str())
    );
    assert!(fx.prompts()[0].contains("Can you send the deck by Friday?"));
}

#[tokio::test]
async fn the_live_scan_uses_the_saved_scout_model_or_the_saved_default_through_omp() {
    const DEFAULT: &str = "openai-codex/gpt-6.1-terra:high";
    const OVERRIDE: &str = "openai-codex/gpt-6.1-terra:xhigh";
    const MAIL_ID: &str = "deck-request";
    const MAIL_BODY: &str = "Can you send the deck by Friday?";
    const TITLE: &str = "Send Nadine the deck";
    let source = Source::GmailWork;
    let gmail = FakeMcpServer::start(|tool, args| {
        let reply = match tool {
            gmail_mcp::SEARCH if args["query"].as_str().unwrap().ends_with(" in:sent") => {
                "No messages found".to_owned()
            }
            gmail_mcp::SEARCH => format!("1. Message ID: {MAIL_ID}"),
            gmail_mcp::READ => format!(
                "Retrieved 1 messages:\n\nMessage ID: {MAIL_ID}\nFrom: Nadine\n\
                 Date: Thu, 19 Nov 2026 12:00:00 +0000\n\n--- BODY ---\n{MAIL_BODY}"
            ),
            _ => return ToolAnswer::Refused(format!("unexpected Gmail tool: {tool}")),
        };
        ToolAnswer::Texts(vec![reply])
    });

    for (saved_scout, expected) in [(Some(OVERRIDE), OVERRIDE), (None, DEFAULT)] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().to_str().unwrap();
        let fake = omp::FakeOmp::start();
        let env = support::env()
            .with("VIGIE_STATE_DIR", path)
            .with("VIGIE_CONFIG_DIR", path)
            .with("VIGIE_OMP_SOCKET", fake.socket.as_str());
        std::fs::write(
            dir.path().join("mcp.json"),
            json!({"mcpServers": {"google-workspace": {"url": gmail.url}}}).to_string(),
        )
        .unwrap();
        let open = own_db(&env);
        {
            let db = open().unwrap();
            enable_source(&db, source.name(), T0).unwrap();
            assert!(claim_scan(&db, source.name(), T0, T0 - 10_800.0).unwrap());
            store_value(&db, "models.default", DEFAULT, T0).unwrap();
            if let Some(model) = saved_scout {
                store_value(&db, "scout.model", model, T0).unwrap();
            }
        }
        let verdict = json!({"findings": [finding(MAIL_ID, TITLE, "MEDIUM")], "unclear": []});
        fake.push(omp::text(&verdict.to_string()));
        let clock: Arc<dyn Clock> = Arc::new(AutoClock::new(T0));
        let live = LiveScan {
            model: ModelClient::from_env(&env, Arc::clone(&clock)).unwrap(),
            reporter: RecordingReporter::new(),
            push: Arc::new(|_, _| Box::pin(async { Ok(None) })),
            exec: Arc::new(FakeExec::new()),
        };
        start_scan(source, live, Arc::clone(&open), env, clock).await;

        let requests = fake.requests();
        let [request] = requests.as_slice() else {
            panic!("expected one OMP request for {expected}, got {requests:?}");
        };
        assert_eq!(request["model"], expected);
        let db = open().unwrap();
        let todos = list_todos(&db, true, T0).unwrap();
        let [todo] = todos.as_slice() else {
            panic!("expected the OMP finding to create one todo for {expected}");
        };
        assert_eq!(
            (todo.title.as_str(), todo.level.as_str()),
            (TITLE, "MEDIUM")
        );
        let unjudged = unseen(&db, source, &[MAIL_ID.to_owned()]).unwrap();
        assert!(unjudged.is_empty(), "unacknowledged sources: {unjudged:?}");
        assert_eq!(
            read_scout(&db, source.name()).unwrap().scan_end_ts,
            Some(T0)
        );
    }
}

/// A judge that reads its prompt as a model does: a group message calling someone "Camille" in plain text, with no
/// mention, is the user's only when the prompt says the user goes by that name.
#[tokio::test]
async fn with_the_users_names_stored_a_plain_text_address_in_a_group_becomes_their_todo() {
    for (stored, recorded) in [(Some("Camille, Cam"), 1), (None, 0)] {
        let fx = Fx::new();
        if let Some(names) = stored {
            store_value(&lock(&fx.db), "scout.user-name", names, T0).unwrap();
        }
        fx.respond(|prompt| {
            let findings = if prompt.contains("The user goes by Camille, Cam.") {
                vec![finding("1700.1", "Review the PR before tomorrow", "MEDIUM")]
            } else {
                vec![]
            };
            ok_run(&json!({ "findings": findings, "unclear": [] }).to_string())
        });
        let mut group = message("1700.1", "Camille, tu peux relire la PR avant demain ?");
        group.chat = Some("team".to_owned());
        let deps = fx.deps(vec![page(&[group], false)], vec![]);
        let out = fx.scan(Source::Slack, &deps).await;
        assert_eq!(
            (out.judged, out.recorded.len()),
            (1, recorded),
            "{stored:?}: {out:?}"
        );
        assert_eq!(
            fx.prompts()[0].contains("Camille, Cam"),
            stored.is_some(),
            "{stored:?}"
        );
    }
}

#[tokio::test]
async fn judges_each_batch_once_records_each_finding_as_a_todo_with_a_source_built_from_its_message_and_acks()
 {
    let fx = Fx::new();
    let first = [
        message("1700.1", "Can you send the deck by Friday?"),
        message("1700.2", "lol"),
    ];
    let second = [message("1700.3", "Thursday 10:00 works for the bank?")];
    let shadowed: Arc<Mutex<Vec<Shadowed>>> = Arc::default();
    let prefilter: ScanPrefilter = {
        let shadowed = Arc::clone(&shadowed);
        Arc::new(move |messages, findings| {
            shadowed.lock().unwrap().push((
                findings.into_iter().map(|(m, _)| m).collect(),
                messages.into_iter().map(|m| m.id).collect(),
            ));
            Box::pin(async { Err(Error::internal("disk full")) })
        })
    };
    let deps = ScanDeps {
        prefilter: Some(prefilter),
        ..fx.deps(
            vec![page(&first, true), page(&second, false)],
            vec![
                Some(
                    json!({ "findings": [finding("1700.1", "Send Nadine the deck", "HIGH")], "unclear": [] })
                        .to_string(),
                ),
                Some(format!(
                    "```json\n{}\n```",
                    json!({ "findings": [finding("1700.3", "Answer the bank about Thursday 10:00", "MEDIUM")] })
                )),
            ],
        )
    };
    let out = fx.scan(Source::Slack, &deps).await;
    // The shadow pre-filter saw each judged batch and its findings; its failure cost the scan nothing.
    let ids = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        *shadowed.lock().unwrap(),
        vec![
            (ids(&["1700.1"]), ids(&["1700.1", "1700.2"])),
            (ids(&["1700.3"]), ids(&["1700.3"])),
        ]
    );
    assert_eq!(
        (
            out.batches,
            out.judged,
            out.known,
            out.issues.len(),
            out.stopped
        ),
        (2, 3, 0, 0, None)
    );
    let todos = list_todos(&lock(&fx.db), true, T0).unwrap();
    assert_eq!(
        todos
            .iter()
            .map(|t| (t.title.as_str(), t.source.as_str(), t.level.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (
                "Send Nadine the deck",
                "slack:1700.1 (https://x.slack.com/p1700.1)",
                "HIGH"
            ),
            (
                "Answer the bank about Thursday 10:00",
                "slack:1700.3 (https://x.slack.com/p1700.3)",
                "MEDIUM"
            ),
        ]
    );
    // Each run saw its own batch only, between the data markers: never a session that grows.
    let prompts = fx.prompts();
    assert_eq!(prompts.len(), 2);
    assert!(prompts[0].contains("Can you send the deck by Friday?"));
    assert!(!prompts[1].contains("deck"));
    assert!(prompts[1].contains("<<<MESSAGES"));
    assert_eq!(
        fx.unseen(&["1700.1", "1700.2", "1700.3"]),
        Vec::<String>::new()
    );
    assert_eq!(fx.scan_end_ts("slack"), Some(T0));
    // Only the HIGH finding is told.
    let sent = fx.sent();
    assert_eq!(
        sent.iter().map(|m| m.head.as_str()).collect::<Vec<_>>(),
        ["[scout] slack: 1 urgent"]
    );
    assert!(
        sent[0].body.contains("Send Nadine the deck"),
        "{}",
        sent[0].body
    );
    assert!(sent[0].body.contains("slack:1700.1"), "{}", sent[0].body);
}

/// A finding is a todo at once, as `scout:<source>` and with its own level.
#[tokio::test]
async fn a_scan_records_its_findings_as_todos_at_once() {
    let fx = Fx::new();
    let deps = fx.deps(
        vec![page(
            &[message("1700.1", "Can you send the deck by Friday?")],
            false,
        )],
        vec![Some(
            json!({ "findings": [finding("1700.1", "Send Nadine the deck", "HIGH")], "unclear": [] })
                .to_string(),
        )],
    );
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!(out.recorded.len(), 1);
    assert_eq!(out.issues, Vec::<String>::new());
    let todos: Vec<(String, String, Option<String>)> = list_todos(&lock(&fx.db), true, T0)
        .unwrap()
        .into_iter()
        .map(|t| (t.title, t.level, t.recorded_by))
        .collect();
    assert_eq!(
        todos,
        [(
            "Send Nadine the deck".to_owned(),
            "HIGH".to_owned(),
            Some("scout:slack".to_owned())
        )]
    );
    let sent = fx.sent();
    assert_eq!(
        sent.iter().map(|m| m.head.as_str()).collect::<Vec<_>>(),
        ["[scout] slack: 1 urgent"]
    );
    assert!(
        sent[0].body.ends_with("Recorded as todos."),
        "{}",
        sent[0].body
    );
}

/// A finding asks something of the user. NONE, the level of a todo nobody rated, is what a model reaches for to list a
/// message that needs nothing ("No action", "Marketing email."): the prompt does not offer it, and a finding that uses
/// it anyway is an issue, never a todo.
#[tokio::test]
async fn a_finding_without_an_urgency_is_reported_never_recorded() {
    let fx = Fx::new();
    let deps = fx.deps(
        vec![page(
            &[
                message("1700.1", "Can you send the deck by Friday?"),
                message("1700.2", "Black Friday: 25% off everything"),
            ],
            false,
        )],
        vec![Some(
            json!({ "findings": [
                finding("1700.1", "Send Nadine the deck", "HIGH"),
                finding("1700.2", "No action", "NONE"),
            ], "unclear": [] })
            .to_string(),
        )],
    );
    let out = fx.scan(Source::Slack, &deps).await;
    let titles: Vec<String> = list_todos(&lock(&fx.db), true, T0)
        .unwrap()
        .into_iter()
        .map(|t| t.title)
        .collect();
    assert_eq!(titles, ["Send Nadine the deck"]);
    assert_eq!(out.issues.len(), 1, "{:?}", out.issues);
    assert!(out.issues[0].contains("No action"), "{}", out.issues[0]);
    let prompt = fx.prompts().concat();
    assert!(prompt.contains("CRITICAL, HIGH, MEDIUM, LOW"), "{prompt}");
    assert!(!prompt.contains("NONE"), "{prompt}");
}

/// The todos a scan records reach the phone at its end, one `T<id> <title>` line each.
#[tokio::test]
async fn the_todos_a_scan_records_are_pushed_at_its_end() {
    let fx = Fx::new();
    let pushes: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let mut deps = fx.deps(
        vec![page(
            &[message("1700.1", "Can you send the deck by Friday?")],
            false,
        )],
        vec![Some(
            json!({ "findings": [finding("1700.1", "Send Nadine the deck", "HIGH")], "unclear": [] })
                .to_string(),
        )],
    );
    deps.push = {
        let pushes = Arc::clone(&pushes);
        Arc::new(move |title, body| {
            pushes.lock().unwrap().push((title, body));
            Box::pin(async { Ok(Some("sent".to_owned())) })
        })
    };
    fx.scan(Source::Slack, &deps).await;
    let todos = list_todos(&lock(&fx.db), true, T0).unwrap();
    assert_eq!(todos.len(), 1);
    assert_eq!(
        *pushes.lock().unwrap(),
        vec![(
            "scout: 1 finding(s)".to_owned(),
            format!("T{} Send Nadine the deck", todos[0].id)
        )]
    );
}

/// A fetch that answers `got` every time, counting its calls.
fn counted_fetch(got: Batch, calls: &Arc<Mutex<usize>>) -> ScanFetch {
    let calls = Arc::clone(calls);
    Arc::new(move |_db, _source, _o| {
        *calls.lock().unwrap() += 1;
        let got = got.clone();
        Box::pin(async move { Ok(Fetched::Batch(got)) })
    })
}

/// A source that always has more stops the scan after its batch cap: the next scan reads on.
#[tokio::test]
async fn a_source_that_always_has_more_stops_the_scan_at_its_batch_cap() {
    let fx = Fx::new();
    let calls = Arc::new(Mutex::new(0));
    let mut deps = fx.deps(vec![], vec![]);
    deps.fetch = counted_fetch(page(&[], true), &calls);
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!(*calls.lock().unwrap(), 20);
    assert_eq!(out.batches, 20);
    assert_eq!(
        out.stopped.as_deref(),
        Some("capped: 20 batches in one scan")
    );
}

/// A batch its fetch capped (the Slack call budget spent) is judged and acked, then ends the scan though more waits.
#[tokio::test]
async fn a_capped_batch_is_judged_and_acked_then_ends_the_scan() {
    let fx = Fx::new();
    let calls = Arc::new(Mutex::new(0));
    let mut deps = fx.deps(
        vec![],
        vec![Some(json!({ "findings": [], "unclear": [] }).to_string())],
    );
    let mut got = page(&[message("1700.5", "Lunch?")], true);
    got.capped = Some("slack budget".to_owned());
    deps.fetch = counted_fetch(got, &calls);
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!(*calls.lock().unwrap(), 1);
    assert_eq!(out.judged, 1);
    assert_eq!(out.stopped.as_deref(), Some("capped: slack budget"));
    assert_eq!(fx.unseen(&["1700.5"]), Vec::<String>::new());
}

#[tokio::test]
async fn a_run_that_fails_leaves_its_batch_unjudged_for_the_next_scan_still_ends_the_scan_and_tells_nobody()
 {
    let fx = Fx::new();
    let deps = fx.deps(
        vec![page(&[message("1700.9", "Pay the URSSAF bill")], false)],
        vec![None],
    );
    let out = fx.scan(Source::Slack, &deps).await;
    assert!(
        out.stopped
            .as_deref()
            .unwrap()
            .contains("402 billing_error: Payment Required"),
        "{:?}",
        out.stopped
    );
    assert_eq!(fx.unseen(&["1700.9"]), vec!["1700.9".to_owned()]);
    assert_eq!(fx.scan_end_ts("slack"), Some(T0));
    assert_eq!(fx.sent(), []);
}

#[tokio::test]
async fn a_finding_naming_no_message_of_the_batch_is_reported_never_recorded_a_long_title_is_cut_not_lost()
 {
    let fx = Fx::new();
    let deps = fx.deps(
        vec![page(&[message("1700.4", "the thing for next week")], false)],
        vec![Some(
            json!({
                "findings": [finding("nope", "Invented", "HIGH"), finding("1700.4", &"x".repeat(70), "HIGH")],
                "unclear": [{ "messages": ["1700.4"], "note": "which week?" }],
            })
            .to_string(),
        )],
    );
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!(
        list_todos(&lock(&fx.db), true, T0)
            .unwrap()
            .iter()
            .map(|t| t.title.clone())
            .collect::<Vec<_>>(),
        vec![format!("{}…", "x".repeat(59))]
    );
    assert_eq!(out.issues.len(), 1, "{:?}", out.issues);
    assert!(
        out.issues[0].starts_with("not recorded"),
        "{}",
        out.issues[0]
    );
    // The unclear message is cited by the finding's todo already: known, not a second todo.
    assert_eq!((out.unclear, out.known), (0, 1), "{out:?}");
    assert_eq!(fx.unseen(&["1700.4"]), Vec::<String>::new());
}

/// The prompt asks for one finding each when a message carries several: they are all recorded, while a later scan's
/// finding on that message is still known by its source.
#[tokio::test]
async fn several_findings_of_one_message_are_each_recorded_and_a_later_scan_of_it_is_known() {
    let fx = Fx::new();
    let both = json!({
        "findings": [
            finding("1700.1", "Send Nadine the deck", "MEDIUM"),
            finding("1700.1", "Answer Nadine about Thursday 10:00", "HIGH"),
        ],
        "unclear": [],
    });
    let again = json!({"findings": [finding("1700.1", "Book the room", "LOW")], "unclear": []});
    let one = || {
        page(
            &[message("1700.1", "Deck by Friday? And Thursday 10:00?")],
            false,
        )
    };
    let deps = fx.deps(
        vec![one(), one()],
        vec![Some(both.to_string()), Some(again.to_string())],
    );
    let first = fx.scan(Source::Slack, &deps).await;
    assert_eq!((first.recorded.len(), first.known), (2, 0), "{first:?}");
    assert_eq!(first.issues, Vec::<String>::new());
    let mut titles: Vec<String> = list_todos(&lock(&fx.db), true, T0)
        .unwrap()
        .into_iter()
        .map(|t| t.title)
        .collect();
    titles.sort();
    assert_eq!(
        titles,
        ["Answer Nadine about Thursday 10:00", "Send Nadine the deck"]
    );
    let second = fx.scan(Source::Slack, &deps).await;
    assert_eq!((second.recorded.len(), second.known), (0, 1), "{second:?}");
}

/// A third failing scan that halves its batch and judges each half has worked around the failure: it did not fail.
#[tokio::test]
async fn a_halved_batch_judged_whole_leaves_the_scan_unfailed() {
    let fx = Fx::new();
    let pending = vec![message("1700.5", "AAA"), message("1700.6", "BBB")];
    fx.respond(|prompt| {
        if prompt.contains("\"AAA\"") && prompt.contains("\"BBB\"") {
            ok_run("not json")
        } else {
            ok_run(r#"{"findings":[],"unclear":[]}"#)
        }
    });
    let failing = ScanDeps {
        fetch: pending_fetch(&fx.db, pending),
        ..fx.deps(vec![], vec![])
    };
    assert_eq!(fx.scan(Source::Slack, &failing).await.failed_scans, 1);
    assert_eq!(fx.scan(Source::Slack, &failing).await.failed_scans, 2);
    let third = fx.scan(Source::Slack, &failing).await;
    assert_eq!(
        (third.stopped.as_deref(), third.failed_scans),
        (None, 0),
        "{third:?}"
    );
    assert_eq!(fx.unseen(&["1700.5", "1700.6"]), Vec::<String>::new());
}

#[tokio::test]
async fn a_message_that_fails_every_run_is_acked_unjudged_on_the_third_failed_scan_logged_the_source_then_moves_on()
 {
    let fx = Fx::new();
    let pending = vec![message("1700.5", "BAD"), message("1700.6", "fine")];
    fx.respond(|prompt| {
        if prompt.contains("\"BAD\"") {
            ok_run("not json")
        } else {
            ok_run(r#"{"findings":[],"unclear":[]}"#)
        }
    });
    let failing = ScanDeps {
        fetch: pending_fetch(&fx.db, pending),
        ..fx.deps(vec![], vec![])
    };
    assert_eq!(fx.scan(Source::Slack, &failing).await.failed_scans, 1);
    assert_eq!(fx.scan(Source::Slack, &failing).await.failed_scans, 2);
    // Failures are logged, never told.
    assert_eq!(fx.sent(), []);
    let third = fx.scan(Source::Slack, &failing).await;
    assert_eq!(
        third.issues,
        vec![
            "not judged, acked after 3 failed scans: 1700.5 (2 runs, the last: the model did not answer JSON (8 characters, expected ident at line 1 column 2): not json)"
        ]
    );
    assert_eq!(fx.unseen(&["1700.5", "1700.6"]), vec!["1700.6".to_owned()]);
    assert_eq!(fx.sent(), []);
    assert_eq!(fx.scan(Source::Slack, &failing).await.stopped, None);
    assert_eq!(fx.unseen(&["1700.6"]), Vec::<String>::new());
}

#[tokio::test]
async fn an_answer_that_is_not_a_verdict_is_run_again_and_the_second_run_judges_the_batch() {
    let fx = Fx::new();
    // A real slip of the model: a stray `"` before the finding's closing brace.
    let malformed = r#"{"findings":[{"message":"1700.4","level":"HIGH","title":"Sign the lease","evidence":"By Monday.","}],"unclear":[]}"#;
    let deps = fx.deps(
        vec![page(
            &[message("1700.4", "Can you sign the lease by Monday?")],
            false,
        )],
        vec![
            Some(malformed.to_owned()),
            Some(json!({ "findings": [finding("1700.4", "Sign the lease", "HIGH")] }).to_string()),
        ],
    );
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!((out.stopped, out.failed_scans), (None, 0));
    assert_eq!(out.recorded.len(), 1, "{:?}", out.recorded);
    assert_eq!(fx.prompts().len(), 2);
    assert_eq!(fx.unseen(&["1700.4"]), Vec::<String>::new());
}

#[tokio::test]
async fn an_empty_source_still_acks_its_cursors_and_a_scan_with_no_model_fails_and_both_send_nothing()
 {
    let fx = Fx::new();
    fx.scan(Source::Slack, &fx.deps(vec![page(&[], false)], vec![]))
        .await;
    assert_eq!(fx.prompts(), Vec::<String>::new());
    assert_eq!(fx.sent(), vec![]);
    // A malformed `scout.model` written past the settings check fails the scan, named once.
    store_value(
        &lock(&fx.db),
        "scout.model",
        "mimic/auto:invalid-effort",
        T0,
    )
    .unwrap();
    let again = || async {
        scan_source(
            &fx.db,
            Source::GmailWork,
            &fx.clock,
            &fx.deps(vec![], vec![]),
        )
        .await
        .unwrap()
    };
    let out = again().await;
    let stopped = out.stopped.clone().unwrap();
    assert!(
        stopped.contains("scout.model") && stopped.contains("mimic/auto:invalid-effort"),
        "{stopped}"
    );
    assert_eq!(again().await.failed_scans, 2);
    assert_eq!(fx.sent(), []);
}

#[tokio::test]
async fn the_work_around_acks_only_the_head_that_earned_it_a_new_failing_head_starts_its_own_count()
{
    let fx = Fx::new();
    let pending = vec![
        message("1700.7", "BAD"),
        message("1700.8", "fine"),
        message("1700.9", "WORSE"),
    ];
    let worse = Arc::new(std::sync::atomic::AtomicBool::new(false));
    fx.respond({
        let worse = Arc::clone(&worse);
        move |prompt| {
            if prompt.contains("\"BAD\"")
                || (worse.load(std::sync::atomic::Ordering::SeqCst) && prompt.contains("\"WORSE\""))
            {
                failed_run("timeout")
            } else {
                ok_run(r#"{"findings":[],"unclear":[]}"#)
            }
        }
    });
    let failing = ScanDeps {
        fetch: pending_fetch(&fx.db, pending),
        ..fx.deps(vec![], vec![])
    };
    fx.scan(Source::Slack, &failing).await;
    fx.scan(Source::Slack, &failing).await;
    worse.store(true, std::sync::atomic::Ordering::SeqCst);
    let third = fx.scan(Source::Slack, &failing).await;
    // BAD was the head that earned the work-around: acked; WORSE fails for the first time: left for the next scan.
    assert_eq!(
        third.issues,
        vec![format!(
            "not judged, acked after 3 failed scans: 1700.7 (Mimic at {} answered 402 billing_error: timeout)",
            fx.mimic.fake.url.trim_end_matches('/')
        )]
    );
    assert_eq!(
        fx.unseen(&["1700.7", "1700.8", "1700.9"]),
        vec!["1700.8".to_owned(), "1700.9".to_owned()]
    );
    let fourth = fx.scan(Source::Slack, &failing).await;
    assert_eq!(fourth.failed_scans, 1);
    assert_eq!(
        fx.unseen(&["1700.8", "1700.9"]),
        vec!["1700.8".to_owned(), "1700.9".to_owned()]
    );
}

#[tokio::test]
async fn a_failure_file_a_crash_cut_short_reads_as_none_the_scan_runs_ends_and_writes_the_count_back_whole()
 {
    let fx = Fx::new();
    let dir = fx.state_dir().join("scout-failing");
    std::fs::create_dir_all(&dir).unwrap();
    let name = "slack.json";
    std::fs::write(dir.join(name), r#"{"head":"1700.1","sc"#).unwrap();
    let out = fx
        .scan(
            Source::Slack,
            &fx.deps(vec![page(&[message("1700.1", "hi")], false)], vec![None]),
        )
        .await;
    assert_eq!(out.failed_scans, 1);
    assert_eq!(fx.scan_end_ts("slack"), Some(T0));
    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec![name.to_owned()]);
    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join(name)).unwrap()).unwrap();
    assert_eq!(written, json!({ "head": "1700.1", "scans": 1 }));
}

#[tokio::test]
async fn start_scan_on_a_connection_that_will_not_open_resolves_rather_than_failing() {
    let fx = Fx::new();
    let open: OpenDb = Arc::new(|| Err(Error::internal("database is locked")));
    let live = LiveScan {
        model: fx.mimic.client.clone(),
        reporter: fx.reporter.clone(),
        push: Arc::new(|_, _| Box::pin(async { Ok(None) })),
        exec: Arc::new(FakeExec::new()),
    };
    // It returns `()`: what escaped it was logged, never raised.
    start_scan(
        Source::Slack,
        live,
        open,
        support::env(),
        Arc::new(fx.clock.clone()),
    )
    .await;
    assert_eq!(fx.reporter.all(), vec![]);
}

// ── the scout-scan action ──

/// A probe that finds what it was made with.
#[derive(Debug)]
struct Canned(Result<Probe, String>);

impl ScanProbe for Canned {
    fn probe<'a>(
        &'a self,
        _db: &'a Arc<Mutex<Db>>,
        _source: &'a str,
        _now: f64,
    ) -> BoxFuture<'a, Probe> {
        let got = self.0.clone().map_err(Error::internal);
        Box::pin(async move { got })
    }
}

/// A probe that always finds news, so a scan starts.
fn news() -> Arc<dyn ScanProbe> {
    Arc::new(Canned(Ok(Probe {
        news: true,
        why: "unjudged messages".to_owned(),
    })))
}

/// The findings' message ids and the batch's ids the pre-filter was told of one batch.
type Shadowed = (Vec<String>, Vec<String>);

type Started = Arc<Mutex<Vec<Source>>>;

/// The `ScoutScan` block's `beforeEach`: a db with no scout, what the scans told, the scans started.
struct Jobs {
    db: Arc<Mutex<Db>>,
    clock: FakeClock,
    reporter: Arc<RecordingReporter>,
    started: Started,
}

/// An action that always fails, as a stub of `notify.sync` would.
#[derive(Debug)]
struct Failing;

impl Action for Failing {
    fn run<'a>(&'a self, _ctx: &'a ActionCtx, _row: &'a ScheduleRow) -> BoxFuture<'a, String> {
        Box::pin(async {
            Err(Error::internal(
                "ENOENT: no such file or directory, posix_spawn '/nowhere/vigie-notify-sync'",
            ))
        })
    }
}

impl Jobs {
    fn new() -> Jobs {
        let db = testdb();
        Jobs {
            db: Arc::new(Mutex::new(db)),
            clock: FakeClock::new(T0),
            reporter: RecordingReporter::new(),
            started: Arc::default(),
        }
    }

    fn ctx(&self) -> ActionCtx {
        ActionCtx {
            db: Arc::clone(&self.db),
            clock: Arc::new(self.clock.clone()),
            env: support::env(),
        }
    }

    fn action(&self, probe: Arc<dyn ScanProbe>) -> ScoutScan {
        let started = Arc::clone(&self.started);
        let scan: StartScan = Arc::new(move |source, _ctx| {
            started.lock().unwrap().push(source);
        });
        ScoutScan {
            seams: ScoutScanSeams {
                probe: Some(probe),
                scan: Some(scan),
            },
            ..ScoutScan::default()
        }
    }

    fn scheduler(&self, extra: Vec<(&'static str, Arc<dyn Action>)>) -> Scheduler {
        let mut actions = Actions::default().with("scout.scan", Arc::new(self.action(news())));
        for (name, action) in extra {
            actions = actions.with(name, action);
        }
        Scheduler::new(
            Arc::clone(&self.db),
            Arc::new(self.clock.clone()),
            support::env(),
            actions,
        )
    }

    fn started(&self) -> Vec<Source> {
        self.started.lock().unwrap().clone()
    }

    fn insert_scout(&self, start: Option<f64>, end: Option<f64>, source: &str) {
        lock(&self.db)
            .conn()
            .execute(
                "INSERT INTO scout_scans (source, created_ts, scan_start_ts, scan_end_ts) VALUES (?1, 0, ?2, ?3)",
                rusqlite::params![source, start, end],
            )
            .unwrap();
    }

    fn add_row(&self, name: &str, action: &str, arg: Option<&str>) {
        ensure_row(
            &lock(&self.db),
            &ScheduleSeed {
                name: name.to_owned(),
                schedule: "*/10 * * * *".to_owned(),
                action: action.to_owned(),
                arg: arg.map(str::to_owned),
            },
            T0,
        )
        .unwrap();
    }

    fn last_result(&self, name: &str) -> Option<String> {
        get_row(&lock(&self.db), name).unwrap().last_result
    }
}

#[tokio::test]
async fn a_scheduled_firing_starts_one_scan_of_that_source_and_is_done_at_once_and_tells_nobody() {
    let j = Jobs::new();
    j.insert_scout(None, None, "slack");
    j.add_row("scout-scan:slack", "scout.scan", Some("slack"));
    let scheduler = j.scheduler(vec![]);
    scheduler.tick(T0 + 600.0).await;
    assert_eq!(j.started(), vec![Source::Slack]);
    assert_eq!(
        j.last_result("scout-scan:slack").as_deref(),
        Some("woke: scan slack started (unjudged messages)")
    );
    assert_eq!(scheduler.running(), Vec::<String>::new());
    assert_eq!(j.reporter.all(), vec![]);
}

#[tokio::test]
async fn skips_an_off_source_a_pause_a_scan_in_progress_and_a_source_with_nothing_new() {
    let j = Jobs::new();
    let tasks = ScanTasks::default();
    let ctx = j.ctx();
    let run = |probe: Arc<dyn ScanProbe>| {
        let action = j.action(probe);
        let (tasks, ctx) = (tasks.clone(), ctx.clone());
        async move { scout_scan(&action.seams, None, &tasks, "slack", &ctx).await }
    };
    assert_eq!(run(news()).await.unwrap(), "skipped: source slack is off");
    let now = T0;
    j.insert_scout(Some(now - 60.0), Some(now - 3600.0), "slack");
    // A pause held starts nothing, whatever the scout's own state.
    pauses::insert(&lock(&j.db), "stopped", now).unwrap();
    assert_eq!(run(news()).await.unwrap(), "skipped: paused: stopped");
    pauses::delete(&lock(&j.db), "stopped").unwrap();
    assert!(run(news()).await.unwrap().contains("scan in progress"));
    lock(&j.db)
        .conn()
        .execute(
            "UPDATE scout_scans SET scan_start_ts=? WHERE source='slack'",
            rusqlite::params![now - 4.0 * 3600.0],
        )
        .unwrap();
    // Nothing unjudged: no scan, so no model run.
    let nothing: Arc<dyn ScanProbe> = Arc::new(Canned(Ok(Probe {
        news: false,
        why: "nothing new".to_owned(),
    })));
    assert_eq!(run(nothing).await.unwrap(), "skipped: nothing new");
    assert_eq!(j.started(), vec![]);
    assert_eq!(
        run(news()).await.unwrap(),
        "woke: scan slack started (unjudged messages)"
    );
    // The start is claimed before the firing returns: a second firing while it runs starts nothing.
    assert!(run(news()).await.unwrap().contains("scan in progress"));
    lock(&j.db)
        .conn()
        .execute(
            "UPDATE scout_scans SET scan_end_ts=? WHERE source='slack'",
            rusqlite::params![now + 1.0],
        )
        .unwrap();
    // A probe that fails outright still starts the scan, whose own fetch reports the failure.
    let failed = run(Arc::new(Canned(Err("token revoked".to_owned()))))
        .await
        .unwrap();
    assert!(failed.contains("probe failed: token revoked"), "{failed}");
    assert_eq!(j.started().len(), 2);
}

#[tokio::test]
async fn failing_or_unhandled_actions_are_recorded_and_never_keep_the_scan_row_from_firing() {
    let j = Jobs::new();
    j.insert_scout(None, None, "slack");
    j.add_row("scout-scan:slack", "scout.scan", Some("slack"));
    j.add_row("notify-sync", "notify.sync", None);
    j.add_row("vigie-backup", "vigie.backup", None);
    // `notify.sync` fails; `vigie.backup` has no handler here.
    let scheduler = j.scheduler(vec![("notify.sync", Arc::new(Failing))]);
    scheduler.tick(T0 + 600.0).await;
    assert_eq!(j.started(), vec![Source::Slack]);
    assert_eq!(
        j.last_result("notify-sync").as_deref(),
        Some("error: ENOENT: no such file or directory, posix_spawn '/nowhere/vigie-notify-sync'")
    );
    assert_eq!(j.last_result("vigie-backup").as_deref(), Some("no handler"));
    // They fire again at their next slot, as the scan row does once its scan ended: none of them is stuck running.
    lock(&j.db)
        .conn()
        .execute(
            "UPDATE scout_scans SET scan_end_ts=? WHERE source='slack'",
            [T0 + 700.0],
        )
        .unwrap();
    scheduler.tick(T0 + 1200.0).await;
    assert_eq!(j.started(), vec![Source::Slack, Source::Slack]);
    assert_eq!(scheduler.running(), Vec::<String>::new());
}

// ── Rust-only: a Slack backfill over more than one scan's budget ──────────────────────────────────────────────────

/// The ts of the corpus's `i`-th message: inside `scout.backfill-days` of `T0`, ascending.
fn corpus_ts(i: usize) -> String {
    format!("{}.0", 1_794_500_000 + i)
}

/// An in-process Slack MCP server over `corpus`: its search answers the messages at or after the `after` argument, oldest
/// first (newest first for `sort_dir` `desc`), 20 a page with the next offset as the cursor, as Slack's own index does.
fn slack_on(corpus: &[String]) -> Arc<FakeSlack> {
    let corpus = corpus.to_vec();
    FakeSlack::new("U_ME", move |tool, args| {
        assert_eq!(tool, SEARCH, "only the search is read for a plain message");
        let after: f64 = args["after"].as_str().unwrap().parse().unwrap();
        let mut ordered: Vec<&String> = corpus
            .iter()
            .filter(|ts| ts.parse::<f64>().unwrap() >= after)
            .collect();
        if args["sort_dir"] == "desc" {
            ordered.reverse();
        }
        let start: usize = args
            .get("cursor")
            .and_then(Value::as_str)
            .map_or(0, |c| c.parse().unwrap());
        let hits: Vec<Hit> = ordered
            .iter()
            .skip(start)
            .take(SEARCH_PAGE)
            .map(|ts| Hit::new("C1", ts, "hi"))
            .collect();
        let next = (start + SEARCH_PAGE < ordered.len()).then(|| (start + SEARCH_PAGE).to_string());
        Ok(search_answer(&hits, next.as_deref()))
    })
}

/// The fetches the probe and the scan read through: the fake Slack server, paced in the world's state dir.
fn slack_fetch_deps(fx: &Fx, clock: &AutoClock, slack: &Arc<FakeSlack>) -> FetchDeps {
    FetchDeps {
        env: support::env().with(
            "VIGIE_STATE_DIR",
            fx.state_dir().to_string_lossy().into_owned(),
        ),
        clock: Arc::new(clock.clone()),
        mcp: Arc::new(Opened(Arc::clone(slack))),
    }
}

/// The scan over those fetches, with a model that finds nothing.
fn slack_scan_deps(fx: &Fx, fetch_deps: &FetchDeps) -> ScanDeps {
    let fetch_deps = fetch_deps.clone();
    let fetch: ScanFetch = Arc::new(move |db, source, options| {
        let deps = fetch_deps.clone();
        Box::pin(async move { fetch_source(&db, source, options, &deps).await })
    });
    fx.respond(|_prompt| ok_run("{\"findings\": []}"));
    ScanDeps {
        fetch,
        model: fx.mimic.client.clone(),
        reporter: fx.reporter.clone(),
        push: Arc::new(|_, _| Box::pin(async { Ok(None) })),
        state_dir: fx.state_dir(),
        prefilter: None,
    }
}

/// The Slack cursor the tracker holds now, as an epoch; 0 before the first ack.
fn slack_cursor(fx: &Fx, now: f64) -> f64 {
    cursors(&lock(&fx.db), Source::Slack, now)
        .unwrap()
        .cursors
        .get("all")
        .and_then(|cursor| cursor.parse().ok())
        .unwrap_or(0.0)
}

/// A backfill bigger than one scan's budget converges: every firing the probe lets through reads more, and none waits
/// on a budget only a scan can reset.
#[tokio::test]
async fn a_slack_backfill_bigger_than_one_scans_budget_converges() {
    backfill_converges(1300).await;
}

/// The probe re-reads from the day before the cursor: once the judged messages fill the pages it can afford, it must
/// still let the scan read on to the newer ones.
#[tokio::test]
async fn a_slack_backfill_converges_past_more_judged_pages_than_the_probe_can_read() {
    backfill_converges(2500).await;
}

async fn backfill_converges(messages: usize) {
    let fx = Fx::new();
    let corpus: Vec<String> = (0..messages).map(corpus_ts).collect();
    let slack = slack_on(&corpus);
    let clock = AutoClock::new(T0);
    let fetch_deps = slack_fetch_deps(&fx, &clock, &slack);
    let deps = slack_scan_deps(&fx, &fetch_deps);
    let mut read = 0.0;
    let mut firings = 0;
    loop {
        firings += 1;
        assert!(firings <= 8, "8 firings, the cursor still at {read}");
        let now = clock.now();
        let got = probe(&fx.db, "slack", now, &fetch_deps).await.unwrap();
        if !got.news {
            break;
        }
        assert!(claim_scan(&lock(&fx.db), "slack", now, now - 10_800.0).unwrap());
        let out = scan_source(&fx.db, Source::Slack, &clock, &deps)
            .await
            .unwrap();
        let cursor = slack_cursor(&fx, now);
        assert!(
            cursor > read,
            "firing {firings}: the cursor stayed at {cursor}: {out:?}"
        );
        read = cursor;
    }
    assert_eq!(read, corpus_ts(messages - 1).parse::<f64>().unwrap());
    assert!(fx.sent().is_empty(), "{:?}", fx.sent());
}

/// A finding's follow-ups are stored on its todo with the message they answer, built from the batch; one that fails its
/// check is an issue line, its finding and the other follow-ups kept; past two, the rest are dropped.
#[tokio::test]
async fn a_findings_follow_ups_are_stored_on_its_todo_with_its_message_and_a_bad_one_is_an_issue() {
    let mut found = finding("1700.1", "Take the deck for Nadine", "HIGH");
    found["followups"] = json!([
        {"kind": "commitment", "ask": "Take the deck", "deadline": "Friday", "language": "en"},
        {"kind": "calendar", "op": "create", "event": {"title": "Deck review"}},
        {"kind": "decision", "question": "Third?", "yes": "y", "no": "n"},
    ]);
    let fx = Fx::new();
    let deps = fx.deps(
        vec![page(
            &[message("1700.1", "Can you take the deck by Friday?")],
            false,
        )],
        vec![Some(
            json!({ "findings": [found], "unclear": [] }).to_string(),
        )],
    );
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!(out.recorded.len(), 1);
    assert_eq!(out.issues.len(), 1, "{:?}", out.issues);
    assert!(
        out.issues[0].contains("dropped: a new event needs its title, start and end"),
        "{:?}",
        out.issues
    );
    let todo = &list_todos(&lock(&fx.db), true, T0).unwrap()[0];
    let followups = vigie_store::followups::of_todo(&lock(&fx.db), &todo.id).unwrap();
    assert_eq!(
        followups.len(),
        1,
        "the third is past the two a finding may carry"
    );
    assert_eq!(followups[0].kind, "commitment");
    assert_eq!(
        followups[0]
            .commitment
            .as_ref()
            .unwrap()
            .deadline
            .as_deref(),
        Some("Friday")
    );
    let target = &followups[0].target;
    assert_eq!(
        (
            target.channel.as_str(),
            target.msg_id.as_str(),
            target.sender.as_deref(),
            target.permalink.as_deref()
        ),
        (
            "slack",
            "1700.1",
            Some("Nadine"),
            Some("https://x.slack.com/p1700.1")
        )
    );
}

/// A message the user sent themselves.
fn mine(id: &str, text: &str) -> Message {
    Message {
        from_me: true,
        sender: Some("Alex".to_owned()),
        ..message(id, text)
    }
}

fn verdict(findings: &[Value]) -> String {
    json!({ "findings": findings, "unclear": [] }).to_string()
}

/// A commitment the user made in their own message is its todo in progress, flagged made, with its deadline resolved,
/// and its follow-up done: nothing for them to answer. The prompt told the model there was no open commitment yet.
#[tokio::test]
async fn a_commitment_user_makes_in_their_own_message_is_a_todo_in_progress_flagged_made_with_its_deadline()
 {
    let mut found = finding("1700.1", "Find the croquettes cheaper, in bulk", "LOW");
    found["followups"] = json!([{"kind": "commitment", "origin": "made",
        "ask": "Find the croquettes cheaper, in bulk", "to": "Nadine", "deadline": "demain",
        "due": "2026-11-29", "language": "fr"}]);
    let fx = Fx::new();
    let deps = fx.deps(
        vec![page(
            &[mine(
                "1700.1",
                "89,60€ les 4 kg c'est hyper cher, je cherche ailleurs en vrac moins cher",
            )],
            false,
        )],
        vec![Some(verdict(&[found]))],
    );
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!(out.issues, Vec::<String>::new());
    let todo = &list_todos(&lock(&fx.db), true, T0).unwrap()[0];
    assert_eq!(
        (
            todo.title.as_str(),
            todo.state.as_str(),
            todo.commitment.as_deref()
        ),
        (
            "Find the croquettes cheaper, in bulk",
            "in_progress",
            Some("made")
        )
    );
    assert_eq!(todo.due_ts, vigie_core::iso::due_ts("2026-11-29").ok());
    let f = &vigie_store::followups::of_todo(&lock(&fx.db), &todo.id).unwrap()[0];
    assert_eq!(f.state, vigie_store::followups::State::Done);
    let prompt = &fx.prompts()[0];
    assert!(
        prompt.contains("The user's open commitments") && prompt.contains("\nnone\n"),
        "{prompt}"
    );
}

/// Who a commitment comes from is the message's author: one "made" on someone else's message, or "asked" on the user's
/// own, is dropped as an issue and its finding stays a plain todo.
#[tokio::test]
async fn a_commitment_whose_origin_contradicts_the_messages_author_is_dropped_and_its_finding_kept()
{
    let mut theirs = finding("1700.1", "Send Nadine the deck", "HIGH");
    theirs["followups"] =
        json!([{"kind": "commitment", "origin": "made", "ask": "Send the deck", "language": "en"}]);
    let mut own = finding("1700.2", "Look at the invoice", "LOW");
    own["followups"] = json!([{"kind": "commitment", "origin": "asked", "ask": "Look at the invoice", "language": "en"}]);
    let fx = Fx::new();
    let deps = fx.deps(
        vec![page(
            &[
                message("1700.1", "I'll send the deck tomorrow"),
                mine("1700.2", "Could someone look at the invoice?"),
            ],
            false,
        )],
        vec![Some(verdict(&[theirs, own]))],
    );
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!(out.recorded.len(), 2);
    assert_eq!(out.issues.len(), 2, "{:?}", out.issues);
    assert!(
        out.issues[0].contains("dropped: a commitment the user made rests on a message they sent")
    );
    assert!(
        out.issues[1]
            .contains("dropped: a commitment asked of the user rests on someone else's message")
    );
    for todo in list_todos(&lock(&fx.db), true, T0).unwrap() {
        assert_eq!((todo.state.as_str(), todo.commitment), ("new", None));
    }
}

/// A commitment the model ties to one the user already holds (`same_as`) is not a second todo: the held one cites the
/// new message, takes the deadline it lacked, and when the user now says they will do what they were asked, it is
/// committed and the ask answered. A `same_as` naming no open commitment is ignored: the finding is recorded.
#[tokio::test]
async fn a_later_message_about_a_held_commitment_is_attached_to_it_not_recorded_again() {
    let mut ask = finding("1700.1", "Take the deck for Nadine", "HIGH");
    ask["followups"] = json!([{"kind": "commitment", "origin": "asked", "ask": "Take the deck", "language": "fr"}]);
    let fx = Fx::new();
    let deps = fx.deps(
        vec![page(
            &[message("1700.1", "Tu peux prendre le deck ?")],
            false,
        )],
        vec![Some(verdict(&[ask]))],
    );
    fx.scan(Source::Slack, &deps).await;
    let held = list_todos(&lock(&fx.db), true, T0).unwrap()[0].clone();
    assert_eq!(held.commitment, None, "an ask waits for the user's answer");

    let mut answer = finding("1700.2", "Take the deck", "HIGH");
    answer["followups"] = json!([{"kind": "commitment", "origin": "made", "ask": "Take the deck",
        "due": "2026-11-30", "language": "fr", "same_as": held.id}]);
    let mut stray = finding("1700.3", "Book the train", "LOW");
    stray["followups"] = json!([{"kind": "commitment", "origin": "made", "ask": "Book the train",
        "language": "fr", "same_as": "ZZZ"}]);
    let deps = fx.deps(
        vec![page(
            &[
                mine("1700.2", "Oui je m'en occupe, pour demain"),
                mine("1700.3", "Je réserve le train ce soir"),
            ],
            false,
        )],
        vec![Some(verdict(&[answer, stray]))],
    );
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!((out.known, out.recorded.len()), (1, 1), "{out:?}");
    let prompt = &fx.prompts()[1];
    assert!(
        prompt.contains(&format!(r#""todo":"{}""#, held.id))
            && prompt.contains(r#""ask":"Take the deck""#),
        "{prompt}"
    );
    let todos = list_todos(&lock(&fx.db), true, T0).unwrap();
    assert_eq!(todos.len(), 2);
    let now = todos.iter().find(|t| t.id == held.id).unwrap();
    assert_eq!(
        (now.state.as_str(), now.commitment.as_deref(), now.due_ts),
        (
            "in_progress",
            Some("asked"),
            vigie_core::iso::due_ts("2026-11-30").ok()
        )
    );
    assert_eq!(
        now.sources
            .iter()
            .map(|s| s.msg_id.as_str())
            .collect::<Vec<_>>(),
        ["1700.2"]
    );
    let f = &vigie_store::followups::of_todo(&lock(&fx.db), &held.id).unwrap()[0];
    assert_eq!(
        (f.state, f.answer.as_deref(), f.result.clone()),
        (
            vigie_store::followups::State::Done,
            Some("yes"),
            Some(json!({"own": "1700.2"}))
        )
    );
    let train = todos.iter().find(|t| t.id != held.id).unwrap();
    assert_eq!(
        (train.title.as_str(), train.commitment.as_deref()),
        ("Book the train", Some("made"))
    );
}

/// A todo's age is its message's: a finding's todo carries when its message was sent, whatever the channel's ids spell
/// (a `WhatsApp` id spells no time).
#[tokio::test]
async fn a_findings_todo_is_dated_by_its_message() {
    let sent = T0 - 3.0 * 86_400.0;
    let fx = Fx::new();
    let deps = fx.deps(
        vec![page(
            &[Message {
                epoch: sent,
                ..message("1700.1", "Can you sign the lease by Monday?")
            }],
            false,
        )],
        vec![Some(verdict(&[finding(
            "1700.1",
            "Sign the lease",
            "HIGH",
        )]))],
    );
    fx.scan(Source::Slack, &deps).await;
    let todo = list_todos(&lock(&fx.db), true, T0).unwrap().remove(0);
    assert_eq!(todo.cited_ts, Some(sent));
}

/// A scan whose judge found only unclear messages tells the main session nothing: each message is a todo at level
/// NONE, titled by its first line, its text the message and the judge's note; an unclear entry naming no message of
/// the batch is logged and counted.
#[tokio::test]
async fn a_scan_with_only_unclear_messages_sends_no_notice_and_records_each_as_a_todo() {
    let fx = Fx::new();
    let deps = fx.deps(
        vec![page(
            &[
                message("1700.1", "the thing for next week"),
                message("1700.2", "can someone look?\nIt is urgent"),
            ],
            false,
        )],
        vec![Some(
            json!({ "findings": [], "unclear": [
                { "messages": ["1700.1"], "note": "not addressed to the user" },
                { "messages": ["1700.2", "1700.1"], "note": "which thing?" },
                { "messages": ["9999.9"], "note": "invented" }
            ] })
            .to_string(),
        )],
    );
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!(fx.sent(), []);
    assert_eq!((out.unclear, out.recorded.len()), (2, 2), "{out:?}");
    assert_eq!(
        out.issues,
        vec!["unclear, naming no message of the batch (9999.9): invented".to_owned()]
    );
    let mut todos = list_todos(&lock(&fx.db), true, T0).unwrap();
    todos.sort_by(|a, b| a.title.cmp(&b.title));
    assert_eq!(
        todos
            .iter()
            .map(|t| (
                t.title.as_str(),
                t.text.as_str(),
                t.level.as_str(),
                t.source.as_str(),
                t.recorded_by.as_deref()
            ))
            .collect::<Vec<_>>(),
        vec![
            (
                "can someone look?",
                "can someone look?\nIt is urgent\n\nThe scout could not tell: which thing?",
                "NONE",
                "slack:1700.2 (https://x.slack.com/p1700.2)",
                Some("scout:slack")
            ),
            (
                "the thing for next week",
                "the thing for next week\n\nThe scout could not tell: not addressed to the user",
                "NONE",
                "slack:1700.1 (https://x.slack.com/p1700.1)",
                Some("scout:slack")
            ),
        ]
    );
    for line in &out.recorded {
        assert!(line.contains(" NONE "), "{line}");
    }
    assert_eq!(
        fx.unseen(&["1700.1", "1700.2"]),
        Vec::<String>::new(),
        "the batch is acked"
    );
}

/// An unclear message a finding of the same batch already made a todo of is known: nothing new is recorded for it.
#[tokio::test]
async fn an_unclear_message_cited_by_a_finding_of_its_batch_is_known_and_records_nothing() {
    let fx = Fx::new();
    let deps = fx.deps(
        vec![page(
            &[message("1700.1", "Can you send the deck by Friday?")],
            false,
        )],
        vec![Some(
            json!({
                "findings": [finding("1700.1", "Send Nadine the deck", "HIGH")],
                "unclear": [{ "messages": ["1700.1"], "note": "which deck?" }],
            })
            .to_string(),
        )],
    );
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!(
        (out.recorded.len(), out.unclear, out.known),
        (1, 0, 1),
        "{out:?}"
    );
    let titles: Vec<String> = list_todos(&lock(&fx.db), true, T0)
        .unwrap()
        .into_iter()
        .map(|t| t.title)
        .collect();
    assert_eq!(titles, ["Send Nadine the deck"]);
}

/// Several urgent findings make one notice, each with the message it cites; MEDIUM and LOW ones are not in it.
#[tokio::test]
async fn one_notice_lists_every_critical_and_high_finding_and_no_other() {
    let fx = Fx::new();
    let deps = fx.deps(
        vec![page(
            &[
                message("1700.1", "Pay the URSSAF bill"),
                message("1700.2", "Sign the lease"),
                message("1700.3", "Book the room"),
            ],
            false,
        )],
        vec![Some(
            json!({ "findings": [
                finding("1700.1", "Pay the URSSAF bill", "CRITICAL"),
                finding("1700.2", "Sign the lease", "HIGH"),
                finding("1700.3", "Book the room", "LOW")
            ], "unclear": [] })
            .to_string(),
        )],
    );
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!(out.recorded.len(), 3);
    assert_eq!(out.urgent.len(), 2, "{:?}", out.urgent);
    let sent = fx.sent();
    assert_eq!(
        sent.iter().map(|m| m.head.as_str()).collect::<Vec<_>>(),
        ["[scout] slack: 2 urgent"]
    );
    assert!(sent[0].body.contains("slack:1700.1"), "{}", sent[0].body);
    assert!(sent[0].body.contains("slack:1700.2"), "{}", sent[0].body);
    assert!(!sent[0].body.contains("Book the room"), "{}", sent[0].body);
}

/// A message sent days before the scan whose deadline had passed by the scan is recorded LOW, never told as urgent:
/// the first scans of a fresh install read back `scout.backfill-days`, and a deadline gone by is not news.
#[tokio::test]
async fn a_message_whose_deadline_passed_before_the_scan_is_recorded_low_and_never_told() {
    let fx = Fx::new();
    let sent = T0 - 5.0 * 86_400.0;
    let mut stale = finding("1700.1", "Draw a Secret Santa name", "HIGH");
    stale["due"] = json!("2026-11-18T18:00:00+01:00");
    let deps = fx.deps(
        vec![page(
            &[Message {
                epoch: sent,
                ..message("1700.1", "Draw your Secret Santa name before Wed 18 Nov")
            }],
            false,
        )],
        vec![Some(
            json!({ "findings": [stale], "unclear": [] }).to_string(),
        )],
    );
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!(out.urgent, Vec::<String>::new());
    assert_eq!(out.recorded.len(), 1, "{:?}", out.recorded);
    assert!(out.recorded[0].contains(" LOW "), "{:?}", out.recorded);
    assert_eq!(fx.sent(), Vec::<Sent>::new());
    let todo = list_todos(&lock(&fx.db), true, T0).unwrap().remove(0);
    assert_eq!(todo.level, "LOW");
}

/// A source's first scan reads from now − `scout.backfill-days` and says so, in its outcome and in its notice; a
/// later scan, which reads from its cursor, says nothing of it.
#[tokio::test]
async fn a_first_scan_names_the_window_it_read_from_and_a_later_one_does_not() {
    let fx = Fx::new();
    store_value(&lock(&fx.db), "scout.backfill-days", "3", T0).unwrap();
    let first = Batch {
        first: true,
        ..page(&[message("1700.1", "Pay the URSSAF bill")], false)
    };
    let deps = fx.deps(
        vec![first],
        vec![Some(
            json!({ "findings": [finding("1700.1", "Pay the URSSAF bill", "HIGH")], "unclear": [] })
                .to_string(),
        )],
    );
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!(out.backfill_since.as_deref(), Some("2026-11-17T11:00:00Z"));
    let sent = fx.sent();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].body.ends_with(
            "First scan of slack: messages since 2026-11-17T11:00:00Z (scout.backfill-days)."
        ),
        "{}",
        sent[0].body
    );

    let later = fx.deps(vec![page(&[], false)], Vec::new());
    assert_eq!(fx.scan(Source::Slack, &later).await.backfill_since, None);
}

/// A reporter that refuses every report, as a full outbox would.
#[derive(Debug)]
struct RefusingReporter;

impl ScanReporter for RefusingReporter {
    fn scan_report(&self, _db: &Db, _report: &ScanReport) -> Result<(), Error> {
        Err(Error::Unavailable("the outbox is full".to_owned()))
    }
}

/// A `[scout]` notice that cannot be told is logged: the scan still ends, acks its batch and keeps its findings.
#[tokio::test]
async fn a_refused_scout_notice_is_logged_and_does_not_fail_the_scan() {
    let fx = Fx::new();
    let deps = ScanDeps {
        reporter: Arc::new(RefusingReporter),
        ..fx.deps(
            vec![page(&[message("1700.1", "Pay the URSSAF bill")], false)],
            vec![Some(
                json!({ "findings": [finding("1700.1", "Pay the URSSAF bill", "CRITICAL")], "unclear": [] })
                    .to_string(),
            )],
        )
    };
    let out = fx.scan(Source::Slack, &deps).await;
    assert_eq!(out.urgent.len(), 1);
    assert_eq!(fx.unseen(&["1700.1"]), Vec::<String>::new());
    assert_eq!(fx.scan_end_ts("slack"), Some(T0));
    assert_eq!(list_todos(&lock(&fx.db), true, T0).unwrap().len(), 1);
}
