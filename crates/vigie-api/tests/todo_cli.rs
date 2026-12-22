//! `vigie todo`'s verbs through `POST /v1/verb`, the runner both binaries share, each as the caller its case names: the
//! main session (`main@<workspace>`), another session (`session:<name>@<workspace>`) and the user.
//!
//! The todo verbs' role gates, `add`'s citations,
//! `list --json`'s shape, `undo`, `set-title`, `reset` and the follow-up verbs. A leaf names no workspace
//! and no session's own name: a session is a caller header, and a refusal's words say `the main session`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::too_many_lines
)]

mod support;

use support::reqwest;

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use support::{NOW, SERVICE, answer, serve, tokens};
use tempfile::TempDir;
use vigie_actions::followup_order::OrderTasks;
use vigie_actions::live::ActionDeps;
use vigie_api::{ApiDeps, Shared, app_with_actions};
use vigie_channels::exec::{Exec, FakeExec};
use vigie_core::{Clock, Env, FixedClock};
use vigie_db::Db;
use vigie_model::ModelClient;
use vigie_scout::scheduler::{Actions, Scheduler};
use vigie_store::followups::{
    Calendar, CalendarSpec, EventFields, Match, Op, Spec, State, insert, of_todo, parse, read,
};
use vigie_store::store::{TodoSource, list_todos};

const MESSAGE_SOURCES: [&str; 5] = ["gmail-work", "gmail-perso", "slack", "whatsapp", "imessage"];
const BARE_SOURCES: [&str; 1] = ["panel"];
const VOICE: &str = "Speak plainly.";
const MAIN: &str = "main@/test/todo-cli";
const ANN: &str = "session:ann@/test/todo-cli";

struct Ran {
    code: i64,
    out: String,
    err: String,
}

impl Ran {
    fn json(&self) -> Value {
        serde_json::from_str(&self.out).unwrap_or_else(|e| panic!("{e}: {}{}", self.out, self.err))
    }

    fn error(&self) -> String {
        self.json()["error"].as_str().unwrap_or_default().to_owned()
    }

    fn both(&self) -> String {
        format!("{}{}", self.err, self.out)
    }
}

struct Suite {
    base: String,
    deps: Shared,
    _dir: TempDir,
}

impl Suite {
    fn new() -> Suite {
        vigie_api::verb::sink::capture_logs();
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::new(NOW));
        std::fs::write(state.join("mimic-key"), "mimic-key-of-the-tests\n").unwrap();
        let env = Env::empty()
            .with("HOME", dir.path().to_str().unwrap())
            .with("VIGIE_UNDER_TEST", "1")
            .with("VIGIE_STATE_DIR", state.to_str().unwrap())
            .with(
                "VIGIE_CONFIG_DIR",
                dir.path().join("config").to_str().unwrap(),
            );
        let db = Db::open(&state.join("vigie.db"), &env).unwrap();
        let deps: Shared = Arc::new(ApiDeps {
            db: Arc::new(Mutex::new(db)),
            clock: Arc::clone(&clock),
            env: env.clone(),
            tokens: tokens(),
        });
        let exec: Arc<dyn Exec> = Arc::new(FakeExec::new());
        let model_client = ModelClient::from_env(&env, Arc::clone(&clock)).unwrap();
        let actions = ActionDeps::live(
            Arc::clone(&deps.db),
            &env,
            Arc::clone(&clock),
            model_client,
            exec,
            OrderTasks::default(),
        );
        let scheduler = Scheduler::new(
            Arc::clone(&deps.db),
            Arc::clone(&clock),
            env,
            Actions::default(),
        );
        let base = serve(app_with_actions(
            Arc::clone(&deps),
            vigie_api::settings::Providers::default(),
            scheduler,
            Some(actions),
        ));
        Suite {
            base,
            deps,
            _dir: dir,
        }
    }

    /// `vigie <argv>` as `caller`, in the request shape Overlord forwards: the voice rides in the body.
    async fn verb(&self, caller: &str, argv: &[&str]) -> Ran {
        self.verb_with_voice(caller, argv, Some(VOICE)).await
    }

    async fn verb_with_voice(&self, caller: &str, argv: &[&str], voice: Option<&str>) -> Ran {
        let mut body = json!({ "argv": argv });
        if let Some(voice) = voice {
            body["voice"] = json!(voice);
        }
        let reply = answer(
            reqwest::Client::new()
                .post(format!("{}/v1/verb", self.base))
                .header("authorization", format!("Bearer {SERVICE}"))
                .header("vigie-caller", caller)
                .json(&body),
        )
        .await;
        assert_eq!(reply.status, 200, "{}", reply.text());
        let body = reply.json();
        Ran {
            code: body["code"].as_i64().unwrap(),
            out: body["stdout"].as_str().unwrap().to_owned(),
            err: body["stderr"].as_str().unwrap().to_owned(),
        }
    }

    /// As the main session.
    async fn run(&self, argv: &[&str]) -> Ran {
        self.verb(MAIN, argv).await
    }

    /// As the user's shell.
    async fn user(&self, argv: &[&str]) -> Ran {
        self.verb("user", argv).await
    }

    async fn listed(&self, all: bool) -> Vec<Value> {
        let mut args = vec!["todo", "list", "--json"];
        if all {
            args.push("--all");
        }
        self.user(&args).await.json().as_array().unwrap().clone()
    }

    /// A finding the main session adds from a Slack message: its id.
    async fn add_cited(&self, title: &str) -> String {
        let ran = self
            .run(&[
                "todo",
                "add",
                "--from",
                "channel=slack;id=1795353808.320649",
                "--title",
                title,
                "--text",
                title,
            ])
            .await;
        assert_eq!(ran.code, 0, "{}", ran.both());
        ran.out.trim().to_owned()
    }

    /// A finding the panel adds: its id.
    async fn add_panel(&self, title: &str) -> String {
        let ran = self
            .user(&[
                "todo", "add", "--title", title, "--text", title, "--source", "panel",
            ])
            .await;
        assert_eq!(ran.code, 0, "{}", ran.both());
        ran.out.trim().to_owned()
    }
}

// ── the todo verbs' role gates ──────────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn only_the_main_session_sets_a_todo_level() {
    let s = Suite::new();
    let id = s.add_panel("Renew the passport").await;

    let refused = s
        .verb(ANN, &["todo", "set-level", "--id", &id, "--level", "LOW"])
        .await;
    assert_eq!(refused.code, 1, "{}", refused.both());
    assert!(
        refused
            .both()
            .contains("only the main session sets todo levels (you are ann): "),
        "{}",
        refused.both()
    );
    assert_eq!(
        s.run(&["todo", "set-level", "--id", &id, "--level", "HIGH"])
            .await
            .code,
        0
    );
    let level = list_todos(&s.deps.db(), true, NOW)
        .unwrap()
        .into_iter()
        .find(|t| t.id == id)
        .unwrap()
        .level;
    assert_eq!(level, "HIGH");
}

// ── the todo cases of the db verbs ──────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn todo_set_state_names_the_old_id_it_was_given() {
    let s = Suite::new();
    let todo = s
        .user(&[
            "todo", "add", "--title", "T", "--text", "x", "--source", "panel",
        ])
        .await;
    assert_eq!((todo.code, todo.out.as_str()), (0, "B\n"));
    s.deps
        .db()
        .conn()
        .execute("UPDATE todos SET old_id='3a0f'", [])
        .unwrap();
    let moved = s
        .user(&["todo", "set-state", "--id", "3a0f", "--state", "done"])
        .await;
    assert_eq!(moved.code, 0, "{}", moved.both());
    assert!(
        moved.err.contains("3a0f is the old id of todo B"),
        "{}",
        moved.err
    );
}

#[tokio::test]
async fn todo_add_records_the_main_who_ran_it_and_refuses_anyone_else_bound_or_not() {
    let s = Suite::new();
    let by_main = s
        .run(&[
            "todo",
            "add",
            "--from",
            "channel=gmail-work;id=m1",
            "--title",
            "Bound",
            "--text",
            "Bound finding",
        ])
        .await;
    assert_eq!(by_main.code, 0, "{}", by_main.both());
    assert_eq!(s.listed(false).await[0]["recorded_by"], json!(MAIN));

    let by_session = s
        .verb(
            ANN,
            &[
                "todo",
                "add",
                "--from",
                "channel=whatsapp;id=m2",
                "--title",
                "Agent",
                "--text",
                "Agent finding",
            ],
        )
        .await;
    assert_eq!(by_session.code, 1);
    assert!(
        by_session
            .both()
            .contains("only the main session or the user runs `vigie todo add` (you are ann)"),
        "{}",
        by_session.both()
    );

    let shell = s
        .user(&[
            "todo",
            "add",
            "--from",
            "channel=whatsapp;id=m3",
            "--title",
            "Shell",
            "--text",
            "Shell finding",
        ])
        .await;
    assert_eq!(shell.code, 1, "{}", shell.both());
    assert!(
        shell.both().contains("goes to the main session"),
        "{}",
        shell.both()
    );
    assert_eq!(s.listed(true).await.len(), 1);
}

#[tokio::test]
async fn todo_undo_puts_a_misclicked_done_back_and_says_when_there_is_nothing_to_undo() {
    let s = Suite::new();
    let id = s.add_panel("misclicked").await;
    let done = s
        .user(&["todo", "set-state", "--id", &id, "--state", "done"])
        .await;
    assert_eq!(done.code, 0);
    let undone = s.user(&["todo", "undo", "--id", &id]).await;
    assert_eq!(
        (undone.code, undone.json()["state"].clone()),
        (0, json!("new"))
    );
    let again = s.user(&["todo", "undo", "--id", &id]).await;
    assert_eq!(again.json()["state"], json!("done"));
    let fresh = s.add_panel("untouched").await;
    let nothing = s.user(&["todo", "undo", "--id", &fresh]).await;
    assert_eq!(nothing.code, 1);
    assert!(nothing.error().contains("no change to undo"));
}

#[tokio::test]
async fn todo_add_refuses_a_finding_that_cites_no_message_and_rejects_a_channel_outside_the_five() {
    let s = Suite::new();
    let missing = s
        .run(&[
            "todo",
            "add",
            "--title",
            "No channel",
            "--text",
            "A finding with no channel",
        ])
        .await;
    assert_eq!(missing.code, 2);
    assert!(
        missing
            .err
            .contains("the following arguments are required: --from"),
        "{}",
        missing.err
    );
    for source in MESSAGE_SOURCES {
        assert!(missing.err.contains(source));
    }
    for (bad, text) in [
        ("telegram", "A finding from nowhere"),
        (
            "github",
            "A GitHub notification read in a mailbox is that mailbox's finding",
        ),
    ] {
        let ran = s
            .run(&[
                "todo",
                "add",
                "--source",
                bad,
                "--title",
                "Bad channel",
                "--text",
                text,
            ])
            .await;
        assert_eq!(ran.code, 2);
        assert!(
            ran.err
                .contains(&format!("invalid value '{bad}' for '--source <SOURCE>'")),
            "{}",
            ran.err
        );
    }
    let message = s
        .run(&[
            "todo",
            "add",
            "--source",
            "gmail-work",
            "--title",
            "Bare message channel",
            "--text",
            "A channel finding with no message cited",
        ])
        .await;
    assert_eq!(message.code, 1);
    assert!(message.out.contains("needs --from"), "{}", message.both());
    let malformed = s
        .run(&[
            "todo",
            "add",
            "--from",
            "channel=gmail-work",
            "--title",
            "No id",
            "--text",
            "A finding whose citation has no id",
        ])
        .await;
    assert_eq!(malformed.code, 2);
    assert!(malformed.err.contains("channel= and id= are required"));
    assert_eq!(s.listed(true).await, Vec::<Value>::new());
}

#[tokio::test]
async fn todo_every_channel_stores_its_cited_message_the_bare_writers_store_without_one() {
    let s = Suite::new();
    for source in MESSAGE_SOURCES {
        let from =
            format!("channel={source};id={source}-1;sender=Someone;date=2026-11-22T10:00:00Z");
        let title = format!("From {source}");
        let text = format!("A finding from {source}");
        let added = s
            .run(&[
                "todo", "add", "--from", &from, "--title", &title, "--text", &text,
            ])
            .await;
        assert_eq!(added.code, 0, "{}", added.both());
    }
    for source in BARE_SOURCES {
        let title = format!("From {source}");
        let text = format!("A finding from {source}");
        let added = s
            .user(&[
                "todo", "add", "--source", source, "--title", &title, "--text", &text,
            ])
            .await;
        assert_eq!(added.code, 0, "{}", added.both());
    }
    let rows = s.listed(true).await;
    let mut sources: Vec<&str> = rows.iter().map(|r| r["source"].as_str().unwrap()).collect();
    sources.sort_unstable();
    let mut all: Vec<&str> = MESSAGE_SOURCES
        .iter()
        .chain(&BARE_SOURCES)
        .copied()
        .collect();
    all.sort_unstable();
    assert_eq!(sources, all);
    for row in &rows {
        let source = row["source"].as_str().unwrap();
        if BARE_SOURCES.contains(&source) {
            assert_eq!(row["sources"], json!([]));
            continue;
        }
        let cited = row["sources"].as_array().unwrap();
        assert_eq!(cited.len(), 1);
        assert_eq!(cited[0]["channel"], json!(source));
        assert_eq!(cited[0]["msg_id"], json!(format!("{source}-1")));
        assert_eq!(cited[0]["sender"], json!("Someone"));
        assert_eq!(cited[0]["msg_ts"].as_f64(), Some(1_795_341_600.0));
    }
}

#[tokio::test]
async fn todo_the_panels_own_add_stays_allowed_as_the_users_hand_not_a_sessions() {
    let s = Suite::new();
    let out = s
        .user(&[
            "todo",
            "add",
            "--source",
            "panel",
            "--title",
            "From the panel",
            "--text",
            "The user pressed s",
        ])
        .await;
    assert_eq!(out.code, 0, "{}", out.both());
    let rows = s.listed(false).await;
    assert_eq!(
        (rows[0]["recorded_by"].clone(), rows[0]["source"].clone()),
        (Value::Null, json!("panel"))
    );
    let by_session = s
        .verb(
            ANN,
            &[
                "todo", "add", "--source", "panel", "--title", "x", "--text", "y",
            ],
        )
        .await;
    assert_eq!(by_session.code, 1, "{}", by_session.both());
}

#[tokio::test]
async fn todo_add_prints_the_id_list_json_carries_the_panels_fields_error_needs_a_note() {
    let s = Suite::new();
    assert_eq!(s.run(&["todo", "add", "--text", "No title"]).await.code, 2);
    let id = s.add_cited("Slack finding").await;
    assert_eq!(id, "B");
    let rows = s.listed(false).await;
    assert_eq!(rows.len(), 1);
    let keys: Vec<&str> = rows[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "id",
            "title",
            "text",
            "source",
            "sources",
            "subjects",
            "state",
            "level",
            "postponed_until",
            "note",
            "recorded_by",
            "created_ts",
            "state_ts",
            "seen_ts",
            "channel",
            "cited_ts",
            "band",
            "unseen",
            "commitment",
            "due_ts",
        ]
    );
    for (field, value) in [
        ("id", json!(id)),
        ("level", json!("NONE")),
        ("channel", json!("slack")),
        ("cited_ts", json!(1_795_353_808.320_649)),
        ("note", json!("")),
        ("postponed_until", Value::Null),
        ("recorded_by", json!(MAIN)),
        ("source", json!("slack")),
        ("state", json!("new")),
        ("text", json!("Slack finding")),
        ("title", json!("Slack finding")),
    ] {
        assert_eq!(rows[0][field], value, "{field}");
    }
    let cited = &rows[0]["sources"][0];
    for (field, value) in [
        ("channel", json!("slack")),
        ("msg_id", json!("1795353808.320649")),
        ("permalink", Value::Null),
        ("sender", Value::Null),
        ("msg_ts", Value::Null),
    ] {
        assert_eq!(cited[field], value, "{field}");
    }
    assert!(rows[0]["created_ts"].is_number());
    let postponed = s
        .user(&["todo", "postpone", "--id", &id, "--for", "1h"])
        .await;
    assert_eq!(postponed.code, 0);
    assert_eq!(postponed.json()["state"], json!("postponed"));
    assert_eq!(s.user(&["todo", "list"]).await.out.trim(), "No todos.");
    assert!(s.user(&["todo", "list", "--all"]).await.out.contains(&id));
    let refused = s
        .user(&["todo", "set-state", "--id", &id, "--state", "error"])
        .await;
    assert_eq!(refused.code, 1);
    assert!(refused.error().contains("--note"));
    let errored = s
        .user(&[
            "todo",
            "set-state",
            "--id",
            &id,
            "--state",
            "error",
            "--note",
            "mail 530",
        ])
        .await;
    assert_eq!(errored.code, 0);
    assert_eq!(errored.json()["note"], json!("mail 530"));
}

#[tokio::test]
async fn todo_reset_counts_on_a_dry_run_then_backs_up_and_starts_over_with_yes() {
    let s = Suite::new();
    for (channel, id) in [("gmail-work", "m1"), ("slack", "m2")] {
        let from = format!("channel={channel};id={id}");
        let title = format!("From {channel}");
        let text = format!("A finding from {channel}");
        let added = s
            .run(&[
                "todo", "add", "--from", &from, "--title", &title, "--text", &text,
            ])
            .await;
        assert_eq!(added.code, 0, "{}", added.both());
    }
    let reset = async |extra: &[&str]| {
        let mut args = vec![
            "todo",
            "reset",
            "--since",
            "2026-11-12T00:00:00Z",
            "--channels",
        ];
        args.extend_from_slice(extra);
        s.user(&args).await
    };
    let dry = reset(&["gmail-work,whatsapp"]).await;
    assert_eq!(dry.code, 0, "{}", dry.both());
    let plan = dry.json();
    assert_eq!(plan["backup"], Value::Null);
    assert_eq!(plan["counts"]["todos"], json!(2));
    assert_eq!(
        plan["counts"]["cursors"]["gmail-work"],
        json!({ "all": "1794441600.0" })
    );
    assert_eq!(s.listed(true).await.len(), 2);
    let done = reset(&["gmail-work,whatsapp", "--yes"]).await;
    assert_eq!(done.code, 0, "{}", done.both());
    let backup = done.json()["backup"].as_str().unwrap().to_owned();
    assert_eq!(backup, format!("{}.backup", s.deps.db().path().display()));
    assert!(std::fs::metadata(&backup).unwrap().len() > 0);
    assert_eq!(s.listed(true).await, Vec::<Value>::new());
    let rejected = reset(&["github"]).await;
    assert_eq!(rejected.code, 1);
    assert!(
        rejected.out.contains("is not one of"),
        "{}",
        rejected.both()
    );
    assert_eq!(
        s.run(&[
            "todo",
            "reset",
            "--since",
            "2026-11-12T00:00:00Z",
            "--channels",
            "slack"
        ])
        .await
        .code,
        1
    );
}

#[tokio::test]
async fn todo_set_title_renames_a_row_refuses_a_bad_title_and_leaves_state_ts_where_it_was() {
    let s = Suite::new();
    let added = s
        .run(&[
            "todo",
            "add",
            "--from",
            "channel=slack;id=1795353808.320649",
            "--title",
            "[claude-code-hive: CI failed on 4 PRs (P-10",
            "--text",
            "CI failed on four PRs of claude-code-hive",
        ])
        .await;
    assert_eq!(added.code, 0, "{}", added.both());
    let id = added.out.trim().to_owned();
    let before = s.listed(false).await[0]["state_ts"].clone();

    let renamed = s
        .user(&[
            "todo",
            "set-title",
            "--id",
            &id,
            "--title",
            "claude-code-hive: four PRs failing CI",
        ])
        .await;
    assert_eq!(renamed.code, 0);
    assert_eq!(
        renamed.json()["title"],
        json!("claude-code-hive: four PRs failing CI")
    );
    let after = s.listed(false).await;
    assert_eq!(
        (after[0]["state"].clone(), after[0]["state_ts"].clone()),
        (json!("new"), before)
    );
    for bad in ["x".repeat(61), "two\nlines".to_owned(), "   ".to_owned()] {
        let refused = s
            .user(&["todo", "set-title", "--id", &id, "--title", &bad])
            .await;
        assert_eq!(refused.code, 1);
        assert!(refused.error().contains("--title"), "{}", refused.both());
    }
    assert_eq!(
        s.listed(false).await[0]["title"],
        json!("claude-code-hive: four PRs failing CI")
    );
}

// ── the follow-up verbs ─────────────────────────────────────────────────────────────────────────────────────────────

/// A todo with a decision, a commitment and a calendar delete: their follow-up ids, and the todo's.
struct Followups {
    suite: Suite,
    todo: String,
    decision: i64,
    commitment: i64,
    calendar: i64,
}

async fn followups() -> Followups {
    let suite = Suite::new();
    let todo = suite.add_cited("Answer Guillaume").await;
    let target = TodoSource {
        channel: "slack".to_owned(),
        msg_id: "1795353808.320649".to_owned(),
        permalink: None,
        sender: Some("Guillaume".to_owned()),
        msg_ts: Some(NOW - 60.0),
        chat: None,
    };
    let db = suite.deps.db();
    let seed = |spec: &Spec| insert(&db, &todo, &target, spec, NOW).unwrap();
    let decision = seed(
        &parse(
            &json!({"kind": "decision", "question": "Ship Friday?", "yes": "Ship it", "no": "Wait"}),
            "slack",
        )
        .unwrap(),
    );
    let commitment = seed(
        &parse(
            &json!({"kind": "commitment", "ask": "Review it", "language": "en"}),
            "slack",
        )
        .unwrap(),
    );
    let calendar = seed(&Spec::Calendar(CalendarSpec {
        op: Op::Delete,
        calendar: Calendar::Work,
        event: EventFields::default(),
        matches: Some(Match {
            title: Some("Offsite".to_owned()),
            start: None,
        }),
    }));
    drop(db);
    Followups {
        suite,
        todo,
        decision,
        commitment,
        calendar,
    }
}

impl Followups {
    /// `todo <verb> <rest>` as the user's shell.
    async fn user(&self, verb: &str, rest: &[&str]) -> Ran {
        let mut args = vec!["todo", verb];
        args.extend_from_slice(rest);
        self.suite.user(&args).await
    }

    fn state_of(&self, id: i64) -> State {
        read(&self.suite.deps.db(), id).unwrap().followup.state
    }
}

#[tokio::test]
async fn every_followup_verb_is_refused_to_a_session_the_main_one_included() {
    let f = followups().await;
    let (decision, todo) = (f.decision.to_string(), f.todo.clone());
    let verbs: [(&str, Vec<&str>); 7] = [
        ("followups", vec!["--id", &todo]),
        ("followup-draft", vec!["--id", &decision, "--answer", "yes"]),
        (
            "followup-send",
            vec!["--id", &decision, "--answer", "yes", "--body", "hi"],
        ),
        ("followup-accept", vec!["--id", &decision]),
        ("followup-lookup", vec!["--id", &decision]),
        ("followup-apply", vec!["--id", &decision]),
        ("followup-dismiss", vec!["--id", &decision]),
    ];
    for session in [MAIN, ANN] {
        for (verb, rest) in &verbs {
            let mut args = vec!["todo", verb];
            args.extend_from_slice(rest);
            let ran = f.suite.verb(session, &args).await;
            assert_eq!(ran.code, 1, "{session} {verb}: {}", ran.both());
            assert!(
                ran.both()
                    .contains("only the user runs `vigie todo followup"),
                "{session} {verb}: {}",
                ran.both()
            );
        }
    }
    assert_eq!(f.state_of(f.decision), State::Open);
}

#[tokio::test]
async fn followups_lists_a_todos_and_dismiss_closes_one() {
    let f = followups().await;
    let listed = f.user("followups", &["--id", &f.todo]).await.json();
    let kinds: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["decision", "commitment", "calendar"]);
    let ran = f
        .user("followup-dismiss", &["--id", &f.decision.to_string()])
        .await;
    assert_eq!(ran.code, 0, "{}", ran.both());
    assert_eq!(f.state_of(f.decision), State::Dismissed);
    assert_eq!(of_todo(&f.suite.deps.db(), &f.todo).unwrap().len(), 3);
}

#[tokio::test]
async fn a_draft_is_refused_for_a_comment_off_a_commitment_refusal_and_for_a_commitments_yes() {
    let f = followups().await;
    let draft = async |id: i64, rest: &[&str]| {
        let id = id.to_string();
        let mut args = vec!["--id", id.as_str()];
        args.extend_from_slice(rest);
        f.user("followup-draft", &args).await
    };
    let reason = "--comment is a commitment refusal's reason";
    for rest in [
        &["--answer", "yes", "--comment", "why"][..],
        &["--answer", "no", "--comment", "why"][..],
        &["--answer", "done", "--comment", "why"][..],
    ] {
        let ran = draft(f.decision, rest).await;
        assert_eq!(ran.code, 1, "{rest:?}: {}", ran.both());
        assert_eq!(ran.error(), reason, "{rest:?}");
    }
    let ran = draft(f.commitment, &["--answer", "yes"]).await;
    assert_eq!(ran.code, 1, "{}", ran.both());
    assert_eq!(
        ran.error(),
        format!(
            "follow-up {}: Accept sends its own acknowledgement (followup-accept)",
            f.commitment
        )
    );
    assert_eq!(f.state_of(f.commitment), State::Open);
}

#[tokio::test]
async fn the_draft_verbs_refuse_a_request_that_carries_no_voice() {
    let f = followups().await;
    let (decision, commitment) = (f.decision.to_string(), f.commitment.to_string());
    for argv in [
        vec![
            "todo",
            "followup-draft",
            "--id",
            &decision,
            "--answer",
            "yes",
        ],
        vec!["todo", "followup-accept", "--id", &commitment],
        vec!["todo", "reply-draft", "--id", &f.todo],
    ] {
        for voice in [None, Some(" ")] {
            let ran = f.suite.verb_with_voice("user", &argv, voice).await;
            assert_eq!(ran.code, 1, "{argv:?}: {}", ran.both());
            assert!(
                ran.error().contains("no voice was sent"),
                "{argv:?}: {}",
                ran.both()
            );
        }
    }
    assert_eq!(f.state_of(f.decision), State::Open);
}

#[tokio::test]
async fn send_accept_apply_and_dismiss_act_on_the_follow_up_they_name() {
    let f = followups().await;
    let id = |n: i64| n.to_string();
    let sent = f
        .user(
            "followup-send",
            &["--id", &id(f.calendar), "--answer", "yes", "--body", "ok"],
        )
        .await;
    assert_eq!(
        sent.error(),
        format!(
            "follow-up {} is a calendar change: confirm it (followup-apply)",
            f.calendar
        )
    );
    let sent = f
        .user(
            "followup-send",
            &["--id", &id(f.commitment), "--answer", "yes", "--body", "ok"],
        )
        .await;
    assert_eq!(
        sent.error(),
        format!(
            "follow-up {}: Accept sends its own acknowledgement (followup-accept)",
            f.commitment
        )
    );
    let accepted = f.user("followup-accept", &["--id", &id(f.decision)]).await;
    assert_eq!(
        accepted.error(),
        format!("follow-up {} is not a commitment", f.decision)
    );
    let applied = f.user("followup-apply", &["--id", &id(f.calendar)]).await;
    assert_eq!(
        applied.error(),
        format!(
            "follow-up {}: find the event first (followup-lookup)",
            f.calendar
        )
    );
    let gone = f.user("followup-dismiss", &["--id", "9999"]).await;
    assert_eq!(gone.code, 1, "{}", gone.both());
}

// ── set-state refusals ──────────────────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn todo_add_names_the_part_of_a_from_that_does_not_parse_and_writes_nothing() {
    let s = Suite::new();
    for (from, usage) in [
        (
            "channel=gmail-work;oops",
            r#"--from "channel=gmail-work;oops": "oops" is not key=value"#,
        ),
        (
            "channel=slack;id=1;colour=red",
            r#"--from: unknown key "colour" ("#,
        ),
        (
            "channel=slack;id=1;date=yesterday",
            r#"--from: date "yesterday" is not an ISO 8601 instant"#,
        ),
    ] {
        let ran = s
            .run(&[
                "todo",
                "add",
                "--from",
                from,
                "--title",
                "T",
                "--text",
                "A finding",
            ])
            .await;
        assert_eq!(ran.code, 2, "{from}");
        assert!(ran.err.contains(usage), "{from}: {}", ran.err);
    }
    assert_eq!(s.listed(true).await, Vec::<Value>::new());
}

#[tokio::test]
async fn todo_add_skips_empty_parts_and_an_empty_chat_and_the_list_shows_a_notes_after_a_dash() {
    let s = Suite::new();
    let added = s
        .run(&[
            "todo",
            "add",
            "--from",
            "channel=whatsapp;;id=m1;chat=;date=2026-05-01T10:00:00Z",
            "--title",
            "Empty parts",
            "--text",
            "A finding",
        ])
        .await;
    assert_eq!(added.code, 0, "{}", added.both());
    let id = added.out.trim().to_owned();
    let rows = s.listed(true).await;
    assert_eq!(rows[0]["sources"][0]["chat"], Value::Null);
    assert_eq!(
        rows[0]["sources"][0]["msg_ts"].as_f64(),
        Some(1_777_629_600.0)
    );
    let errored = s
        .user(&[
            "todo",
            "set-state",
            "--id",
            &id,
            "--state",
            "error",
            "--note",
            "Mimic was down",
        ])
        .await;
    assert_eq!(errored.code, 0, "{}", errored.both());
    let listed = s.user(&["todo", "list", "--all"]).await;
    assert!(
        listed
            .out
            .trim_end()
            .ends_with("Empty parts — Mimic was down"),
        "{}",
        listed.out
    );
}
