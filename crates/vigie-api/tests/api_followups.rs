//! A to-do's follow-ups as API routes: listed with their todo on `/v1/todos` and `/v1/todos/{id}`, the commitment filter
//! and its count, each action (`/v1/followups/{id}/draft|send|accept|lookup|apply|dismiss`) over a fake Mimic, a fake
//! MCP server and the webhook recorder, from the user's call only; and the investigate route.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::too_many_lines,
    clippy::many_single_char_names
)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use support::{SERVICE, Server, assert_fits, deps, serve};
use tempfile::TempDir;
use vigie_actions::chat::ChatDeps;
use vigie_actions::followup_order::{OrderDeps, OrderTasks};
use vigie_actions::live::ActionDeps;
use vigie_actions::replies::{DecideDeps, DraftDeps};
use vigie_actions::reply_deps::LiveDeps;
use vigie_actions::reply_fetch::FetchDeps;
use vigie_actions::reply_send::SendDeps;
use vigie_channels::channels::config::ScoutConfig;
use vigie_core::{Clock, Env, StateDir};
use vigie_model::ModelClient;
use vigie_scout::scheduler::{Actions, Scheduler};
use vigie_store::followups::{
    Calendar, CalendarSpec, CommitmentSpec, DecisionSpec, EventFields, Match, Op, Origin, Spec,
    insert, of_todo,
};
use vigie_store::store::{NewTodo, Todo, TodoSource, add_todo, commit_todo};
use vigie_testkit::fake_mcp::FakeMcp;
use vigie_testkit::mimic::{FakeMimic, Turn};
use vigie_testkit::omp::{self, FakeOmp};

const NOW: f64 = support::NOW;
const SESSION: &str = "session:ann@/work/api";
const VOICE: &str = "Speak plainly. No emoji.";

/// The clock Mimic's retries run on: its sleeps return at once.
#[derive(Debug)]
struct NoSleep;

impl Clock for NoSleep {
    fn now(&self) -> f64 {
        NOW
    }

    fn monotonic(&self) -> Duration {
        Duration::ZERO
    }

    fn sleep(&self, _: Duration) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        Box::pin(std::future::ready(()))
    }
}

struct World {
    api: Server,
    mimic: FakeMimic,
    mcp: FakeMcp,
    tasks: OrderTasks,
    _dir: TempDir,
}

/// The API with its actions wired to in-process gateways and MCP servers. `mimic_url` overrides the fake Mimic URL.
fn world_with(mimic_url: Option<&str>, omp: Option<&FakeOmp>) -> World {
    let mimic = FakeMimic::start();
    let mcp = FakeMcp::default();
    for server in ["google-workspace", "google-perso"] {
        mcp.offering(
            server,
            ["get_events", "manage_event"]
                .into_iter()
                .map(|name| json!({"name": name, "description": name, "inputSchema": {"type": "object"}}))
                .collect(),
        );
    }
    mcp.answer(
        "whatsapp_messages_list",
        vec![json!({"items": [
            {"from_me": false, "id": "WA1", "sender": {"name": "Claire"}, "text": "On se voit demain ?"},
        ]})],
    )
    .answer("whatsapp_send_text", vec![json!({"id": "SENT1"})]);
    let clock: Arc<dyn Clock> = Arc::new(vigie_core::FixedClock::new(NOW));
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("mimic-key"), "mimic-key-of-the-tests\n").unwrap();
    let env = Env::empty()
        .with("HOME", dir.path().to_str().unwrap())
        .with("VIGIE_UNDER_TEST", "1")
        .with("VIGIE_STATE_DIR", state.to_str().unwrap())
        .with(
            "VIGIE_CONFIG_DIR",
            dir.path().join("config").to_str().unwrap(),
        );
    let env = match omp {
        Some(omp) => env.with("VIGIE_OMP_SOCKET", &omp.socket),
        None => env,
    };
    let mut shared = deps();
    Arc::get_mut(&mut shared).unwrap().env = env.clone();
    let client = ModelClient::new(
        &env,
        mimic_url.unwrap_or(&mimic.url),
        StateDir::at(&state),
        Arc::new(NoSleep),
    )
    .unwrap();
    let tasks = OrderTasks::default();
    let orders = OrderDeps::new(
        Arc::clone(&shared.db),
        client.clone(),
        Arc::new(mcp.clone()),
        Arc::clone(&clock),
        tasks.clone(),
    );
    let opener = mcp.clone();
    let actions = ActionDeps::new(orders, move || {
        let fetch = FetchDeps {
            mcp: Arc::new(opener.clone()),
        };
        let chats = ChatDeps {
            allowlists: ScoutConfig::default(),
            client: Arc::new(opener.clone()),
        };
        Ok(LiveDeps {
            draft: DraftDeps {
                model_client: client.clone(),
                fetch: fetch.clone(),
                chats: chats.clone(),
            },
            decide: DecideDeps {
                fetch,
                send: SendDeps {
                    mcp: Arc::new(opener.clone()),
                },
                chats,
            },
        })
    });
    let scheduler = Scheduler::new(
        Arc::clone(&shared.db),
        Arc::clone(&clock),
        env,
        Actions::default(),
    );
    let base = serve(vigie_api::app_with_actions(
        Arc::clone(&shared),
        vigie_api::settings::Providers::default(),
        scheduler,
        Some(actions),
    ));
    World {
        api: Server { base, deps: shared },
        mimic,
        mcp,
        tasks,
        _dir: dir,
    }
}

fn world() -> World {
    world_with(None, None)
}

fn claire() -> TodoSource {
    TodoSource {
        channel: "whatsapp".to_owned(),
        msg_id: "WA1".to_owned(),
        permalink: None,
        sender: Some("Claire".to_owned()),
        msg_ts: Some(NOW - 60.0),
        chat: Some("336@s.whatsapp.net".to_owned()),
    }
}

impl World {
    fn todo(&self, text: &str) -> Todo {
        add_todo(
            &self.api.deps.db(),
            &NewTodo {
                title: text.to_owned(),
                text: text.to_owned(),
                sources: vec![claire()],
                ..NewTodo::default()
            },
            NOW,
        )
        .unwrap()
    }

    /// A todo with a commitment follow-up asked of the user, in English.
    fn commitment(&self) -> (Todo, i64) {
        let todo = self.todo("Review PR #123");
        let id = insert(
            &self.api.deps.db(),
            &todo.id,
            &claire(),
            &Spec::Commitment(CommitmentSpec {
                ask: "Review PR #123".to_owned(),
                deadline: None,
                language: "en".to_owned(),
                origin: Origin::Asked,
                to: None,
                due: Some("2026-12-04".to_owned()),
            }),
            NOW,
        )
        .unwrap();
        (todo, id)
    }

    fn decision(&self) -> (Todo, i64) {
        let todo = self.todo("Answer Claire about tomorrow");
        let id = insert(
            &self.api.deps.db(),
            &todo.id,
            &claire(),
            &Spec::Decision(DecisionSpec {
                question: "See Claire tomorrow?".to_owned(),
                yes: "Yes, tomorrow works".to_owned(),
                no: "No, next week".to_owned(),
            }),
            NOW,
        )
        .unwrap();
        (todo, id)
    }

    fn calendar(&self, op: Op) -> (Todo, i64) {
        let todo = self.todo(&format!("Offsite {}", op.as_str()));
        let id = insert(
            &self.api.deps.db(),
            &todo.id,
            &claire(),
            &Spec::Calendar(CalendarSpec {
                op,
                calendar: Calendar::Work,
                event: EventFields {
                    title: Some("Offsite".to_owned()),
                    start: Some("2026-12-04T10:00:00+01:00".to_owned()),
                    end: Some("2026-12-04T11:00:00+01:00".to_owned()),
                    ..EventFields::default()
                },
                matches: (op != Op::Create).then(|| Match {
                    title: Some("Offsite".to_owned()),
                    start: Some("2026-12-03T10:00:00+01:00".to_owned()),
                }),
            }),
            NOW,
        )
        .unwrap();
        (todo, id)
    }

    /// The caller is a session: not the user's call.
    async fn as_session(&self, path: &str, body: &Value) -> support::Answer {
        support::answer(
            self.api
                .with("POST", path, SERVICE, Some(SESSION))
                .json(body),
        )
        .await
    }

    async fn idle(&self) {
        self.tasks.wait(Duration::from_secs(20)).await;
        assert_eq!(self.tasks.running(), 0, "the order's task ended");
    }

    fn model_says(&self, text: &str) {
        self.mimic.push(Turn::Text(text.to_owned()));
    }
}

fn followup_of(world: &World, todo: &Todo) -> Value {
    serde_json::to_value(of_todo(&world.api.deps.db(), &todo.id).unwrap().remove(0)).unwrap()
}

#[tokio::test]
async fn todos_carry_their_follow_ups_and_filter_and_count_on_the_commitment_flag() {
    let w = world();
    let (todo, id) = w.commitment();
    w.todo("Lunch");
    let page = w.api.get("/v1/todos").await;
    assert_eq!(page.status, 200, "{}", page.text());
    let page = page.json();
    assert_fits("TodosPage", &page);
    let items = page["items"].as_array().unwrap();
    let with = items.iter().find(|t| t["id"] == todo.id.as_str()).unwrap();
    assert_eq!(with["commitment"], Value::Null);
    assert_eq!(with["due_ts"], Value::Null);
    assert_eq!(with["followups"][0]["id"], id);
    assert_eq!(with["followups"][0]["kind"], "commitment");
    assert_eq!(with["followups"][0]["commitment"]["ask"], "Review PR #123");
    assert_eq!(with["followups"][0]["target"]["sender"], "Claire");
    let without = items.iter().find(|t| t["id"] != todo.id.as_str()).unwrap();
    assert_eq!(without["followups"], json!([]));
    assert_eq!(
        page["counts"]["commitment"],
        json!({"asked": 0, "made": 0, "no": 2})
    );

    commit_todo(&w.api.deps.db(), &todo.id, Some(NOW + 3600.0), NOW + 1.0).unwrap();
    let committed = w.api.get("/v1/todos?commitment=asked,made").await.json();
    let ids: Vec<&str> = committed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [todo.id.as_str()]);
    assert_eq!(committed["items"][0]["commitment"], "asked");
    assert_eq!(committed["items"][0]["due_ts"], NOW + 3600.0);
    assert_eq!(
        committed["counts"]["commitment"],
        json!({"asked": 1, "made": 0, "no": 1})
    );
    let bad = w.api.get("/v1/todos?commitment=maybe").await;
    assert_eq!(bad.status, 400);
    assert_eq!(
        bad.error(),
        "commitment 'maybe' is not one of asked, made, no"
    );

    let one = w.api.get(&format!("/v1/todos/{}", todo.id)).await;
    assert_eq!(one.status, 200, "{}", one.text());
    assert_fits("TodoListed", &one.json());
    assert_eq!(one.json()["followups"][0]["id"], id);
    assert_eq!(w.api.get("/v1/todos/ZZZ").await.status, 404);
}

#[tokio::test]
async fn each_action_is_the_users_alone_and_a_session_runs_nothing() {
    let w = world();
    let (_, id) = w.commitment();
    for (path, body) in [
        (
            format!("/v1/followups/{id}/accept"),
            json!({"voice": VOICE}),
        ),
        (
            format!("/v1/followups/{id}/draft"),
            json!({"answer": "no", "voice": VOICE}),
        ),
        (
            format!("/v1/followups/{id}/send"),
            json!({"answer": "no", "body": "Sorry"}),
        ),
        (format!("/v1/followups/{id}/lookup"), json!({})),
        (format!("/v1/followups/{id}/apply"), json!({})),
        (format!("/v1/followups/{id}/dismiss"), json!({})),
    ] {
        let refused = w.as_session(&path, &body).await;
        assert_eq!(refused.status, 409, "{path}: {}", refused.text());
        assert_eq!(
            refused.error(),
            "only the user's panel carries out a todo's follow-up",
            "{path}"
        );
    }
    assert_eq!(w.mimic.requests().len(), 0, "no model run for a session");
    assert_eq!(w.mcp.calls().len(), 0, "nothing sent");
    // The CLI token is the user's whatever the header says.
    let cli = support::answer(
        w.api
            .with(
                "POST",
                &format!("/v1/followups/{id}/dismiss"),
                support::CLI,
                Some(SESSION),
            )
            .json(&json!({})),
    )
    .await;
    assert_eq!(cli.status, 200, "{}", cli.text());
    assert_eq!(cli.json()["state"], "dismissed");
}

#[tokio::test]
async fn accept_draft_and_send_answer_as_their_verbs_print_them() {
    let w = world();
    let (todo, id) = w.commitment();
    // Accept: the shortest acknowledgement, sent at once.
    w.model_says(r#"{"options": ["Will do"]}"#);
    let accepted = w
        .api
        .post(
            &format!("/v1/followups/{id}/accept"),
            &json!({"voice": VOICE}),
        )
        .await;
    assert_eq!(accepted.status, 200, "{}", accepted.text());
    assert_fits("FollowupAnswered", &accepted.json());
    assert_eq!(accepted.json()["todo_state"], "in_progress");
    assert_eq!(accepted.json()["followup"]["state"], "done");
    assert_eq!(accepted.json()["followup"]["id"], id);
    let sends = w.mcp.args_of("whatsapp_send_text");
    assert_eq!(sends.len(), 1, "{sends:?}");
    assert_eq!(
        (sends[0]["chat"].as_str(), sends[0]["text"].as_str()),
        (Some("336@s.whatsapp.net"), Some("Will do")),
        "the acknowledgement went out on the message's channel"
    );
    assert_eq!(
        w.mimic.requests()[0].body["max_tokens"],
        2_000,
        "an acknowledgement's own room"
    );
    assert_eq!(
        w.api.get(&format!("/v1/todos/{}", todo.id)).await.json()["commitment"],
        "asked"
    );

    // Draft and send on a decision.
    let (todo, id) = w.decision();
    w.model_says(r#"{"options": ["oui demain", "en trop"]}"#);
    let drafted = w
        .api
        .post(
            &format!("/v1/followups/{id}/draft"),
            &json!({"answer": "yes", "voice": VOICE}),
        )
        .await;
    assert_eq!(drafted.status, 200, "{}", drafted.text());
    assert_fits("FollowupDraft", &drafted.json());
    assert_eq!(
        drafted.json()["target"],
        json!({"channel": "whatsapp", "msg_id": "WA1", "recipient": "Claire"})
    );
    assert_eq!(drafted.json()["followup"]["draft"], "oui demain");
    assert_eq!(drafted.json()["followup"]["answer"], "yes");
    let sent = w
        .api
        .post(
            &format!("/v1/followups/{id}/send"),
            &json!({"answer": "yes", "body": "Oui, demain !"}),
        )
        .await;
    assert_eq!(sent.status, 200, "{}", sent.text());
    assert_fits("FollowupAnswered", &sent.json());
    assert_eq!(sent.json()["todo_state"], "done");
    assert_eq!(
        sent.json()["followup"]["result"],
        json!({"sent_id": "SENT1"})
    );
    assert_eq!(
        w.api.get(&format!("/v1/todos/{}", todo.id)).await.json()["state"],
        "done"
    );
    // A second send of the same answer is refused, in the CLI's words.
    let again = w
        .api
        .post(
            &format!("/v1/followups/{id}/send"),
            &json!({"answer": "yes", "body": "Oui, demain !"}),
        )
        .await;
    assert_eq!(again.status, 409);
    assert!(again.error().contains("is done"), "{}", again.error());
}

#[tokio::test]
async fn an_unknown_follow_up_is_404_a_bad_id_or_body_400_and_a_vigied_without_actions_503() {
    let w = world();
    let missing = w.api.post("/v1/followups/999/dismiss", &json!({})).await;
    assert_eq!(missing.status, 404, "{}", missing.text());
    assert_eq!(missing.error(), "no follow-up 999");
    let bad = w.api.post("/v1/followups/abc/dismiss", &json!({})).await;
    assert_eq!(bad.status, 400);
    let (_, id) = w.decision();
    let body = w
        .api
        .post(
            &format!("/v1/followups/{id}/send"),
            &json!({"answer": "maybe", "body": "x"}),
        )
        .await;
    assert_eq!(body.status, 400, "{}", body.text());
    let empty = w
        .api
        .post(
            &format!("/v1/followups/{id}/send"),
            &json!({"answer": "yes", "body": ""}),
        )
        .await;
    assert_eq!(empty.status, 400);
    let long = w
        .api
        .post(
            &format!("/v1/followups/{id}/draft"),
            &json!({"answer": "no", "comment": "x".repeat(1001), "voice": VOICE}),
        )
        .await;
    assert_eq!(long.status, 400);

    let bare = support::server();
    let unserved = bare.post("/v1/followups/1/lookup", &json!({})).await;
    assert_eq!(unserved.status, 503);
    assert_eq!(unserved.error(), "follow-ups are not served by this vigied");
}

#[tokio::test]
async fn a_draft_and_an_acknowledgement_are_written_in_the_voice_their_request_carries() {
    let w = world();
    let (_, accept) = w.commitment();
    w.model_says(r#"{"options": ["Will do"]}"#);
    let accepted = w
        .api
        .post(
            &format!("/v1/followups/{accept}/accept"),
            &json!({"voice": "Terse. Lowercase."}),
        )
        .await;
    assert_eq!(accepted.status, 200, "{}", accepted.text());
    let (_, draft) = w.decision();
    w.model_says(r#"{"options": ["oui"]}"#);
    let drafted = w
        .api
        .post(
            &format!("/v1/followups/{draft}/draft"),
            &json!({"answer": "yes", "voice": "Warm. Full sentences."}),
        )
        .await;
    assert_eq!(drafted.status, 200, "{}", drafted.text());
    let prompts: Vec<String> = w
        .mimic
        .requests()
        .iter()
        .map(|r| r.body["messages"].to_string())
        .collect();
    assert!(prompts[0].contains("Terse. Lowercase."), "{}", prompts[0]);
    assert!(
        prompts[1].contains("Warm. Full sentences."),
        "{}",
        prompts[1]
    );
}

#[tokio::test]
async fn the_model_saved_through_settings_writes_the_next_decision_draft() {
    let omp = FakeOmp::start();
    let w = world_with(None, Some(&omp));
    let model = "openai-codex/gpt-6.1-terra:xhigh";
    let saved = w
        .api
        .put("/v1/settings/replies.model", &json!({"value": model}))
        .await;
    assert_eq!(saved.status, 200, "{}", saved.text());
    let (_, id) = w.decision();
    omp.push(omp::text(r#"{"options":["Oui, demain me convient."]}"#));
    let draft = w
        .api
        .post(
            &format!("/v1/followups/{id}/draft"),
            &json!({"answer": "yes", "voice": VOICE}),
        )
        .await;
    assert_eq!(draft.status, 200, "{}", draft.text());
    assert_eq!(
        draft.json()["followup"]["draft"],
        "Oui, demain me convient."
    );
    assert_eq!(
        omp.requests().first().and_then(|r| r["model"].as_str()),
        Some(model)
    );
    assert!(w.mimic.requests().is_empty());
}

#[tokio::test]
async fn a_draft_request_without_a_voice_is_refused_before_any_model_run() {
    let w = world();
    let (_, accept) = w.commitment();
    let (_, draft) = w.decision();
    for (path, body) in [
        (format!("/v1/followups/{accept}/accept"), json!({})),
        (
            format!("/v1/followups/{accept}/accept"),
            json!({"voice": "  \n"}),
        ),
        (
            format!("/v1/followups/{draft}/draft"),
            json!({"answer": "yes"}),
        ),
    ] {
        let refused = w.api.post(&path, &body).await;
        assert_eq!(refused.status, 409, "{path}: {}", refused.text());
        assert!(
            refused.error().contains("no voice was sent"),
            "{}",
            refused.error()
        );
    }
    assert_eq!(w.mimic.requests().len(), 0, "no model run");
    assert_eq!(w.mcp.calls().len(), 0, "nothing sent");
}

#[tokio::test]
async fn a_mimic_that_cannot_be_reached_is_503_and_the_followup_stays_open() {
    let w = world_with(Some("http://127.0.0.1:9"), None);
    let (_, id) = w.decision();
    let drafted = w
        .api
        .post(
            &format!("/v1/followups/{id}/draft"),
            &json!({"answer": "yes", "voice": VOICE}),
        )
        .await;
    assert_eq!(drafted.status, 503, "{}", drafted.text());
    assert!(
        drafted
            .error()
            .starts_with("Mimic unreachable at http://127.0.0.1:9"),
        "{}",
        drafted.error()
    );
    let listed = w.api.get("/v1/todos").await.json();
    assert_eq!(listed["items"][0]["followups"][0]["state"], "open");
}

/// Lookup and apply record the order and answer at once; the order runs as a task and records its report, which the
/// to-do read then shows.
#[tokio::test]
async fn lookup_and_apply_order_the_change_as_tasks_and_dismiss_sets_a_follow_up_aside() {
    let w = world();
    let (todo, id) = w.calendar(Op::Update);
    w.model_says(
        r#"{"status":"done","event_id":"EV1","event":{"title":"Offsite","start":"2026-12-03T10:00:00+01:00"}}"#,
    );
    let looking = w
        .api
        .post(&format!("/v1/followups/{id}/lookup"), &json!({}))
        .await;
    assert_eq!(looking.status, 200, "{}", looking.text());
    assert_fits("Followup", &looking.json());
    assert_eq!(looking.json()["state"], "looking");
    w.idle().await;
    let ready = followup_of(&w, &todo);
    assert_eq!(
        (ready["state"].as_str(), ready["event_id"].as_str()),
        (Some("ready"), Some("EV1"))
    );
    assert_eq!(ready["current"]["title"], "Offsite");

    w.model_says(r#"{"status":"done","event_id":"EV1","link":"https://calendar.test/EV1"}"#);
    let sending = w
        .api
        .post(
            &format!("/v1/followups/{id}/apply"),
            &json!({"notify": true}),
        )
        .await;
    assert_eq!(sending.status, 200, "{}", sending.text());
    assert_eq!(sending.json()["state"], "sending");
    w.idle().await;
    let done = followup_of(&w, &todo);
    assert_eq!(done["state"], "done");
    assert_eq!(
        done["result"],
        json!({"event_id": "EV1", "link": "https://calendar.test/EV1"})
    );
    assert!(w.mimic.prompts()[1].contains("\"send_updates\": \"all\""));

    // An apply with no body at all is the default.
    let (_, create) = w.calendar(Op::Create);
    w.model_says(r#"{"status":"done","event_id":"EV2","link":"https://calendar.test/EV2"}"#);
    let sending = w
        .api
        .post(&format!("/v1/followups/{create}/apply"), &json!({}))
        .await;
    assert_eq!(sending.json()["state"], "sending");
    w.idle().await;
    assert!(w.mimic.prompts()[2].contains("\"send_updates\": \"none\""));
    // A lookup of a create is refused; a lookup of a decision too.
    let refused = w
        .api
        .post(&format!("/v1/followups/{create}/lookup"), &json!({}))
        .await;
    assert_eq!(refused.status, 409);
    assert_eq!(
        refused.error(),
        format!("follow-up {create} creates an event: there is none to find")
    );
    let (_, open) = w.calendar(Op::Delete);
    let dismissed = w
        .api
        .post(&format!("/v1/followups/{open}/dismiss"), &json!({}))
        .await;
    assert_eq!(dismissed.status, 200);
    assert_fits("Followup", &dismissed.json());
    assert_eq!(dismissed.json()["state"], "dismissed");
}

// ── investigate ─────────────────────────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn investigate_sets_the_todo_in_progress_and_answers_the_ticket_slug() {
    let w = world();
    let todo = w.todo("Answer Claire about the vet");
    support_link(&w, &todo, "/work/api", "fix-it");
    let res = w
        .api
        .post(
            &format!("/v1/todos/{}/investigate", todo.id),
            &json!({"workspace": "/work/api", "slug": format!("investigate-{}", todo.id)}),
        )
        .await;
    assert_eq!(res.status, 200, "{}", res.text());
    assert_fits("Investigating", &res.json());
    assert_eq!(res.json()["slug"], format!("investigate-{}", todo.id));
    assert_eq!(res.json()["todo"]["state"], "in_progress");
    assert_eq!(
        res.json()["todo"]["subjects"],
        json!(["fix-it"]),
        "the slugs linked in the ticket's workspace"
    );
    let missing = w
        .api
        .post(
            "/v1/todos/ZZZ/investigate",
            &json!({"workspace": "/w", "slug": "s"}),
        )
        .await;
    assert_eq!(missing.status, 404);
    let bad = w
        .api
        .post(
            &format!("/v1/todos/{}/investigate", todo.id),
            &json!({"workspace": "", "slug": "s"}),
        )
        .await;
    assert_eq!(bad.status, 400);
    let no_caller = support::answer(
        w.api
            .with(
                "POST",
                &format!("/v1/todos/{}/investigate", todo.id),
                SERVICE,
                None,
            )
            .json(&json!({"workspace": "/w", "slug": "s"})),
    )
    .await;
    assert_eq!(no_caller.status, 400);
    assert!(
        no_caller.error().contains("Vigie-Caller"),
        "{}",
        no_caller.error()
    );
}

fn support_link(w: &World, todo: &Todo, workspace: &str, slug: &str) {
    vigie_testkit::seeds::link(&w.api.deps.db(), &todo.id, workspace, slug, None, NOW);
}
