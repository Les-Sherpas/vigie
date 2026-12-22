//! A todo's follow-ups (`vigie_store::followups`, `vigie_actions::followup_run`): what the scan's model may propose and
//! what is refused, how they are stored, the calendar orders Vigie's own task runs (the calendar tool loop over a fake
//! Mimic and a fake MCP server), and the commitment flag a commitment's Accept sets, which undo takes back and the
//! Inbox filters and counts. Drafting and sending an answer (the model run and the channels) are in `todo_replies.rs`,
//! beside the reply drafts' harness.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use support::{StepClock, state};
use vigie_actions::followup_order::{OrderDeps, OrderRun, OrderTasks};
use vigie_actions::followup_run::{
    Order, STALL_SECONDS, apply, dismiss, is_stalled, look_up, marker, run_order,
};
use vigie_channels::mcp::{McpFuture, McpOpener, McpSession};
use vigie_core::Clock;
use vigie_core::iso::due_ts;
use vigie_core::levels::Level;
use vigie_db::Db;
use vigie_model::ModelClient;
use vigie_store::followups::{
    Calendar, CalendarSpec, Change, CommitmentSpec, DecisionSpec, EventFields, Match, Op, Origin,
    Spec, State, delete_for, insert, of_todo, of_todos, open_commitments, parse, read, transition,
};
use vigie_store::query::{self, Filters, commitment_values};
use vigie_store::store::{
    COMMIT_NOTE, FindingTodo, NewTodo, Todo, TodoSource, add_finding_todo, add_todo,
    attach_citation, commit_todo, resolve_todo_id, set_todo_state, undo_todo,
};
use vigie_store::stored::{forget_value, store_value};
use vigie_testkit::db::base_db as testdb;
use vigie_testkit::fake_mcp::FakeMcp;
use vigie_testkit::mimic::{FakeMimic, Turn};
use vigie_testkit::omp::{FakeOmp, text as omp_text};

const T0: f64 = 1_800_000_000.0;

fn base_db() -> Db {
    let db = testdb();
    store_value(&db, "scout.model", "mimic/auto", T0).unwrap();
    db
}

fn message(channel: &str) -> TodoSource {
    TodoSource {
        channel: channel.to_owned(),
        msg_id: "M1".to_owned(),
        permalink: Some("https://example.test/m1".to_owned()),
        sender: Some("Guillaume".to_owned()),
        msg_ts: Some(T0 - 60.0),
        chat: None,
    }
}

fn todo(db: &Db, text: &str) -> Todo {
    add_todo(
        db,
        &NewTodo {
            title: text.to_owned(),
            text: text.to_owned(),
            sources: vec![message("slack")],
            ..NewTodo::default()
        },
        T0,
    )
    .unwrap()
}

// ── parse ───────────────────────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn parses_a_decision_and_a_commitment_with_its_language_and_optional_deadline() {
    assert_eq!(
        parse(
            &json!({"kind": "decision", "question": " Ship Friday? ", "yes": "Ship it", "no": "Wait", "extra": 1}),
            "slack"
        ),
        Ok(Spec::Decision(DecisionSpec {
            question: "Ship Friday?".to_owned(),
            yes: "Ship it".to_owned(),
            no: "Wait".to_owned(),
        }))
    );
    assert_eq!(
        parse(
            &json!({"kind": "commitment", "ask": "Review PR #123", "deadline": "vendredi", "language": "FR"}),
            "slack"
        ),
        Ok(Spec::Commitment(CommitmentSpec {
            ask: "Review PR #123".to_owned(),
            deadline: Some("vendredi".to_owned()),
            language: "fr".to_owned(),
            origin: Origin::Asked,
            to: None,
            due: None,
        }))
    );
    assert_eq!(
        parse(
            &json!({"kind": "commitment", "ask": "Take the deck", "language": "en"}),
            "slack"
        ),
        Ok(Spec::Commitment(CommitmentSpec {
            ask: "Take the deck".to_owned(),
            deadline: None,
            language: "en".to_owned(),
            origin: Origin::Asked,
            to: None,
            due: None,
        }))
    );
}

#[test]
fn parses_each_calendar_change_its_calendar_from_the_channel_unless_named() {
    let create = parse(
        &json!({"kind": "calendar", "op": "create", "event": {
            "title": "Lyon offsite", "start": "2026-12-03T14:00:00+01:00", "end": "2026-12-03T15:00:00+01:00",
            "timezone": "Europe/Paris", "attendees": ["Nadine@X.fr"]}}),
        "whatsapp",
    )
    .unwrap();
    let Spec::Calendar(create) = create else {
        panic!("{create:?}")
    };
    assert_eq!((create.op, create.calendar), (Op::Create, Calendar::Perso));
    assert_eq!(create.event.attendees, ["nadine@x.fr"]);

    let update = parse(
        &json!({"kind": "calendar", "op": "update", "calendar": "work",
                "event": {"start": "2026-12-04T10:00:00+01:00"},
                "match": {"title": "1:1", "start": "2026-12-03T10:00:00+01:00"}}),
        "gmail-perso",
    )
    .unwrap();
    let Spec::Calendar(update) = update else {
        panic!("{update:?}")
    };
    assert_eq!((update.op, update.calendar), (Op::Update, Calendar::Work));
    assert_eq!(update.matches.unwrap().title.as_deref(), Some("1:1"));

    let delete = parse(
        &json!({"kind": "calendar", "op": "delete", "event": {"title": "ignored"}, "match": {"title": "Standup"}}),
        "slack",
    )
    .unwrap();
    let Spec::Calendar(delete) = delete else {
        panic!("{delete:?}")
    };
    assert_eq!((delete.op, delete.calendar), (Op::Delete, Calendar::Work));
    assert_eq!(
        delete.event,
        EventFields::default(),
        "a delete keeps no fields"
    );
}

#[test]
fn refuses_what_the_message_does_not_state_or_the_shapes_do_not_allow() {
    let refused = |raw: Value| parse(&raw, "slack").unwrap_err();
    assert_eq!(refused(json!("x")), "not an object");
    assert_eq!(
        refused(json!({"kind": "todo"})),
        "kind is not decision, calendar or commitment"
    );
    assert_eq!(
        refused(json!({"kind": "decision", "question": "Q?", "yes": "y"})),
        "no is missing"
    );
    assert_eq!(
        refused(json!({"kind": "decision", "question": "a\nb", "yes": "y", "no": "n"})),
        "question is not one line"
    );
    assert_eq!(
        refused(json!({"kind": "commitment", "ask": "x", "language": "de"})),
        "language de is not one of fr, en"
    );
    assert_eq!(
        refused(json!({"kind": "commitment", "language": "fr"})),
        "ask is missing"
    );
    assert_eq!(
        refused(json!({"kind": "calendar", "op": "move"})),
        "op is not create, update or delete"
    );
    assert_eq!(
        refused(
            json!({"kind": "calendar", "op": "create", "event": {"title": "x", "start": "2026-12-03T14:00:00Z"}})
        ),
        "a new event needs its title, start and end"
    );
    assert_eq!(
        refused(json!({"kind": "calendar", "op": "create", "event": {
            "title": "x", "start": "2026-12-03T14:00:00Z", "end": "2026-12-03T13:00:00Z"}})),
        "the event ends before it starts"
    );
    assert_eq!(
        refused(json!({"kind": "calendar", "op": "update", "event": {"title": "y"}})),
        "an update names the event it changes (match)"
    );
    assert_eq!(
        refused(json!({"kind": "calendar", "op": "update", "match": {"title": "y"}})),
        "an update changes at least one field"
    );
    assert_eq!(
        refused(json!({"kind": "calendar", "op": "delete"})),
        "a delete names the event it cancels (match)"
    );
    assert_eq!(
        refused(json!({"kind": "calendar", "op": "create", "event": {
            "title": "x", "start": "2026-12-03T14:00:00Z", "end": "2026-12-03T15:00:00Z", "attendees": ["Nadine"]}})),
        "attendee \"Nadine\" is not an e-mail address"
    );
    assert_eq!(
        refused(json!({"kind": "calendar", "op": "create", "calendar": "home", "event": {}})),
        "calendar home is not work or perso"
    );
    let create =
        |event: Value| refused(json!({"kind": "calendar", "op": "create", "event": event}));
    assert_eq!(create(json!("x")), "event is not an object");
    assert_eq!(
        create(json!({"title": "x", "attendees": "a@b.fr"})),
        "attendees is not a list"
    );
    let crowd: Vec<String> = (0..51).map(|i| format!("p{i}@example.fr")).collect();
    assert_eq!(
        create(json!({"title": "x", "attendees": crowd})),
        "more than 50 attendees"
    );
    assert_eq!(
        create(json!({"title": "x", "timezone": "Mars/Base"})),
        "timezone Mars/Base is not an IANA zone"
    );
}

// ── store ───────────────────────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn stores_each_kind_with_its_message_and_reads_it_back_by_todo() {
    let db = base_db();
    let a = todo(&db, "Answer Guillaume");
    let b = todo(&db, "Lyon offsite");
    let decision = insert(
        &db,
        &a.id,
        &message("slack"),
        &parse(
            &json!({"kind": "decision", "question": "Q?", "yes": "y", "no": "n"}),
            "slack",
        )
        .unwrap(),
        T0,
    )
    .unwrap();
    let commitment = insert(
        &db,
        &a.id,
        &message("slack"),
        &parse(
            &json!({"kind": "commitment", "ask": "Review it", "language": "en"}),
            "slack",
        )
        .unwrap(),
        T0,
    )
    .unwrap();
    insert(
        &db,
        &b.id,
        &message("gmail-work"),
        &Spec::Calendar(CalendarSpec {
            op: Op::Delete,
            calendar: Calendar::Work,
            event: EventFields::default(),
            matches: Some(Match {
                title: Some("Offsite".to_owned()),
                start: None,
            }),
        }),
        T0,
    )
    .unwrap();
    let held = of_todo(&db, &a.id).unwrap();
    assert_eq!(
        held.iter().map(|f| f.id).collect::<Vec<_>>(),
        [decision, commitment]
    );
    assert_eq!(held[0].kind, "decision");
    assert_eq!(held[0].target, message("slack"));
    assert_eq!(held[1].kind, "commitment");
    assert_eq!(held[1].commitment.as_ref().unwrap().ask, "Review it");
    assert_eq!(
        (held[1].state, held[1].answer.as_deref()),
        (State::Open, None)
    );
    let page = of_todos(&db, &[a.id.as_str(), b.id.as_str(), "nope"]).unwrap();
    assert_eq!((page[&a.id].len(), page[&b.id].len()), (2, 1));
    assert_eq!(page[&b.id][0].calendar.as_ref().unwrap().op, Op::Delete);
    assert!(!page.contains_key("nope"));
    delete_for(&db, &a.id).unwrap();
    assert_eq!(of_todo(&db, &a.id).unwrap().len(), 0);
    assert_eq!(
        read(&db, decision).unwrap_err().message(),
        format!("no follow-up {decision}")
    );
}

// ── calendar orders ─────────────────────────────────────────────────────────────────────────────────────────────────

/// An opener that records each server a session was opened on, over a [`FakeMcp`].
#[derive(Debug, Clone)]
struct Opened {
    inner: FakeMcp,
    servers: Arc<Mutex<Vec<String>>>,
}

impl McpOpener for Opened {
    fn open<'a>(&'a self, server: &'a str) -> McpFuture<'a, Arc<dyn McpSession>> {
        self.servers.lock().unwrap().push(server.to_owned());
        self.inner.open(server)
    }
}

fn calendar_tools() -> Vec<Value> {
    ["get_events", "manage_event"]
        .into_iter()
        .map(|name| {
            json!({
                "name": name,
                "description": format!("{name} of the calendar server"),
                "inputSchema": {"type": "object", "properties": {"calendar_id": {"type": "string"}}},
            })
        })
        .collect()
}

/// What an order runs against: the follow-ups' db, a fake Mimic, a fake calendar MCP server, and the orders as they
/// were recorded (the launcher holds them: a test runs each by hand, as the task would).
struct World {
    db: Arc<Mutex<Db>>,
    mimic: FakeMimic,
    mcp: FakeMcp,
    opened: Arc<Mutex<Vec<String>>>,
    clock: Arc<StepClock>,
    deps: OrderDeps,
    launched: Arc<Mutex<Vec<OrderRun>>>,
    _state: tempfile::TempDir,
}

impl World {
    /// `hold`: the orders are only recorded, to be run by hand; else each runs as the task of its follow-up.
    fn new(db: Db, hold: bool) -> World {
        let mimic = FakeMimic::start();
        let mcp = FakeMcp::default();
        mcp.offering("google-workspace", calendar_tools())
            .offering("google-perso", calendar_tools());
        let opened = Arc::new(Mutex::new(Vec::new()));
        let clock = Arc::new(StepClock::at(T0));
        let dyn_clock: Arc<dyn Clock> = clock.clone();
        let (dir, state) = state();
        let db = Arc::new(Mutex::new(db));
        let launched = Arc::new(Mutex::new(Vec::new()));
        let mut deps = OrderDeps::new(
            Arc::clone(&db),
            ModelClient::new(
                &vigie_core::Env::empty().with("VIGIE_UNDER_TEST", "1"),
                &mimic.url,
                state,
                Arc::clone(&dyn_clock),
            )
            .unwrap(),
            Arc::new(Opened {
                inner: mcp.clone(),
                servers: Arc::clone(&opened),
            }),
            Arc::clone(&dyn_clock),
            OrderTasks::default(),
        );
        if hold {
            let launched = Arc::clone(&launched);
            deps.launcher = Some(Arc::new(move |_, run| launched.lock().unwrap().push(run)));
        }
        World {
            db,
            mimic,
            mcp,
            opened,
            clock,
            deps,
            launched,
            _state: dir,
        }
    }

    /// The model reports `reply`.
    fn answering(&self, reply: &str) {
        self.mimic.push(Turn::Text(reply.to_owned()));
    }

    fn launched(&self) -> Vec<OrderRun> {
        self.launched.lock().unwrap().clone()
    }

    fn read(&self, id: i64) -> vigie_store::followups::Held {
        read(&self.db.lock().unwrap(), id).unwrap()
    }

    fn servers(&self) -> Vec<String> {
        self.opened.lock().unwrap().clone()
    }

    async fn run(
        &self,
        run: &OrderRun,
    ) -> Result<vigie_store::followups::Followup, vigie_core::Error> {
        run_order(&self.deps, run.id, &run.token, run.order).await
    }
}

fn calendar_todo(db: &Db, spec: CalendarSpec) -> (Todo, i64) {
    let t = todo(db, "Offsite");
    let id = insert(db, &t.id, &message("slack"), &Spec::Calendar(spec), T0).unwrap();
    (t, id)
}

fn moved() -> CalendarSpec {
    CalendarSpec {
        op: Op::Update,
        calendar: Calendar::Work,
        event: EventFields {
            start: Some("2026-12-04T10:00:00+01:00".to_owned()),
            end: Some("2026-12-04T11:00:00+01:00".to_owned()),
            ..EventFields::default()
        },
        matches: Some(Match {
            title: Some("Offsite".to_owned()),
            start: Some("2026-12-03T10:00:00+01:00".to_owned()),
        }),
    }
}

fn dinner() -> CalendarSpec {
    CalendarSpec {
        op: Op::Create,
        calendar: Calendar::Perso,
        event: EventFields {
            title: Some("Dîner".to_owned()),
            start: Some("2026-12-05T20:00:00+01:00".to_owned()),
            end: Some("2026-12-05T22:00:00+01:00".to_owned()),
            description: Some("chez Nadine".to_owned()),
            ..EventFields::default()
        },
        matches: None,
    }
}

#[tokio::test]
async fn an_update_is_looked_up_then_applied_only_once_found_each_order_its_own_task_and_token() {
    let db = base_db();
    let (_, id) = calendar_todo(&db, moved());
    let w = World::new(db, true);
    assert_eq!(
        apply(&w.deps, id, false).unwrap_err().message(),
        format!("follow-up {id}: find the event first (followup-lookup)")
    );
    let looking = look_up(&w.deps, id).unwrap();
    assert_eq!(
        (looking.state, looking.scout.as_deref()),
        (State::Looking, Some("vigie"))
    );
    let queued = w.launched();
    assert_eq!(queued.len(), 1);
    assert_eq!((queued[0].id, queued[0].order), (id, Order::Lookup));
    let token = queued[0].token.clone();
    assert_eq!(w.read(id).token.as_deref(), Some(token.as_str()));

    w.answering(
        r#"{"status":"done","event_id":"EV1","event":{"title":"Offsite","start":"2026-12-03T10:00:00+01:00"},"detail":"found"}"#,
    );
    let ready = w.run(&queued[0]).await.unwrap();
    assert_eq!(
        (ready.state, ready.event_id.as_deref()),
        (State::Ready, Some("EV1"))
    );
    assert_eq!(ready.current.unwrap()["title"], "Offsite");
    assert_eq!(
        w.servers(),
        ["google-workspace"],
        "the work calendar's server"
    );
    let prompt = w.mimic.prompts().remove(0);
    assert!(prompt.contains("\"order\": \"lookup\""), "{prompt}");
    assert!(prompt.contains("`google-workspace`"), "{prompt}");

    w.clock.set(T0 + 5.0);
    let sending = apply(&w.deps, id, true).unwrap();
    assert_eq!(sending.state, State::Sending);
    let second = w.launched()[1].clone();
    assert_eq!(second.order, Order::Apply { notify: true });
    assert_ne!(second.token, token);
    let stale = w.run(&queued[0]).await;
    assert!(
        stale
            .unwrap_err()
            .message()
            .contains("no open order with that token")
    );
    w.answering(
        r#"{"status":"done","event_id":"EV1","link":"https://calendar.test/EV1","detail":"moved"}"#,
    );
    let applied = w.run(&second).await.unwrap();
    assert_eq!(applied.state, State::Done);
    assert_eq!(
        applied.result,
        Some(json!({"event_id": "EV1", "link": "https://calendar.test/EV1"}))
    );
    assert!(w.mimic.prompts()[1].contains("\"send_updates\": \"all\""));
}

#[tokio::test]
async fn saved_omp_models_find_and_apply_a_calendar_update_with_the_scout_override_then_default() {
    const SCOUT: &str = "openai-codex/gpt-6.1-terra:xhigh";
    const DEFAULT: &str = "openai-codex/gpt-6.1-terra:low";
    let db = testdb();
    store_value(&db, "models.default", DEFAULT, T0).unwrap();
    store_value(&db, "scout.model", SCOUT, T0).unwrap();
    let (_, id) = calendar_todo(&db, moved());
    let fake = FakeOmp::start();
    let state = tempfile::tempdir().unwrap();
    let clock: Arc<dyn Clock> = Arc::new(StepClock::at(T0));
    let mcp = FakeMcp::default();
    mcp.offering("google-workspace", calendar_tools())
        .answer(
            "get_events",
            vec![json!("Offsite (EV1), December 3 at 10:00")],
        )
        .answer(
            "manage_event",
            vec![json!("Offsite (EV1) moved to December 4 at 10:00")],
        );
    let db = Arc::new(Mutex::new(db));
    let mut deps = OrderDeps::new(
        Arc::clone(&db),
        support::omp_client(&fake, &state, Arc::clone(&clock)),
        Arc::new(mcp.clone()),
        clock,
        OrderTasks::default(),
    );
    let queued = Arc::new(Mutex::new(Vec::new()));
    deps.launcher = Some({
        let queued = Arc::clone(&queued);
        Arc::new(move |_, run| queued.lock().unwrap().push(run))
    });
    let args_lookup = json!({"calendar_id": "primary", "query": "Offsite"});
    let args_apply = json!({
        "calendar_id": "primary",
        "action": "update",
        "event_id": "EV1",
        "start": "2026-12-04T10:00:00+01:00",
        "end": "2026-12-04T11:00:00+01:00",
        "send_updates": "all"
    });
    let call = |name: &str, args: &Value| {
        json!({
            "status": "completed",
            "output": [{
                "type": "function_call",
                "id": format!("fc_{name}"),
                "call_id": format!("call_{name}"),
                "name": name,
                "arguments": args.to_string(),
                "status": "completed"
            }]
        })
    };
    fake.push(call("get_events", &args_lookup));
    fake.push(omp_text(
        r#"{"status":"done","event_id":"EV1","event":{"title":"Offsite","start":"2026-12-03T10:00:00+01:00"}}"#,
    ));
    assert_eq!(look_up(&deps, id).unwrap().state, State::Looking);
    let lookup = queued.lock().unwrap().pop().unwrap();
    let found = run_order(&deps, lookup.id, &lookup.token, lookup.order)
        .await
        .unwrap();
    assert_eq!(found.state, State::Ready);
    assert_eq!(found.event_id.as_deref(), Some("EV1"));
    assert_eq!(found.current.unwrap()["title"], "Offsite");
    assert_eq!(mcp.args_of("get_events"), [args_lookup]);
    assert!(
        mcp.args_of("manage_event").is_empty(),
        "lookup cannot change the event"
    );

    forget_value(&db.lock().unwrap(), "scout.model").unwrap();
    fake.push(call("manage_event", &args_apply));
    fake.push(omp_text(
        r#"{"status":"done","event_id":"EV1","link":"https://calendar.test/EV1"}"#,
    ));
    assert_eq!(apply(&deps, id, true).unwrap().state, State::Sending);
    let update = queued.lock().unwrap().pop().unwrap();
    let done = run_order(&deps, update.id, &update.token, update.order)
        .await
        .unwrap();
    assert_eq!(done.state, State::Done);
    assert_eq!(
        done.result,
        Some(json!({"event_id": "EV1", "link": "https://calendar.test/EV1"}))
    );
    assert_eq!(mcp.args_of("manage_event"), [args_apply]);

    let requests = fake.requests();
    let targets: Vec<_> = requests
        .iter()
        .map(|request| request["model"].as_str().unwrap())
        .collect();
    assert_eq!(targets, [SCOUT, SCOUT, DEFAULT, DEFAULT]);
    let lookup_prompt = requests[0]["input"][0]["content"].as_str().unwrap();
    assert!(
        lookup_prompt.contains("\"order\": \"lookup\""),
        "{lookup_prompt}"
    );
    let update_prompt = requests[2]["input"][0]["content"].as_str().unwrap();
    assert!(
        update_prompt.contains("\"event_id\": \"EV1\""),
        "{update_prompt}"
    );
    assert!(
        update_prompt.contains("\"send_updates\": \"all\""),
        "{update_prompt}"
    );
}

#[tokio::test]
async fn a_failed_or_unreadable_run_fails_the_order_and_a_stalled_one_goes_again() {
    let db = base_db();
    let (_, id) = calendar_todo(&db, dinner());
    let w = World::new(db, true);
    assert_eq!(
        look_up(&w.deps, id).unwrap_err().message(),
        format!("follow-up {id} creates an event: there is none to find")
    );
    let sending = apply(&w.deps, id, false).unwrap();
    let first = w.launched()[0].clone();
    w.mimic
        .push(Turn::error(402, "billing_error", "402 from the calendar"));
    let failed = w.run(&first).await.unwrap();
    assert_eq!(failed.state, State::Failed);
    assert!(
        failed
            .error
            .as_deref()
            .unwrap()
            .contains("402 from the calendar"),
        "{failed:?}"
    );
    assert_eq!(w.servers(), ["google-perso"]);
    let prompt = w.mimic.prompts().remove(0);
    assert!(
        prompt.contains(&format!("chez Nadine\\n\\n{}", marker(&sending))),
        "{prompt}"
    );

    apply(&w.deps, id, false).unwrap();
    let second = w.launched()[1].clone();
    w.answering("I created it, all good!");
    let unread = w.run(&second).await.unwrap();
    assert_eq!(unread.state, State::Failed);
    assert!(
        unread
            .error
            .unwrap()
            .starts_with("the run answered no report:")
    );

    apply(&w.deps, id, false).unwrap();
    assert_eq!(
        apply(&w.deps, id, false).unwrap_err().message(),
        format!("follow-up {id} is sending"),
        "an order out is not sent twice"
    );
    w.clock.set(T0 + STALL_SECONDS + 1.0);
    assert_eq!(
        apply(&w.deps, id, false).unwrap().state,
        State::Sending,
        "a stalled order may go again"
    );
    assert_eq!(w.launched().len(), 4);
    assert_eq!(
        dismiss(&w.db.lock().unwrap(), id, T0 + STALL_SECONDS + 2.0)
            .unwrap_err()
            .message(),
        format!("follow-up {id} is sending")
    );
}

/// A `vigied` restart drops the running orders: the follow-up stays `looking` or `sending`, shows stalled once
/// [`STALL_SECONDS`] passed, can be sent again and, for a send, set aside.
#[tokio::test]
async fn a_restart_leaves_the_order_out_and_the_follow_up_stalled_after_600_seconds() {
    let db = base_db();
    let (_, id) = calendar_todo(&db, dinner());
    let w = World::new(db, true);
    let sending = apply(&w.deps, id, false).unwrap();
    // The order's run never reports: the process that held its task is gone.
    assert_eq!(sending.dispatched_ts, Some(T0));
    assert!(!is_stalled(&sending, T0 + STALL_SECONDS));
    assert!(is_stalled(&sending, T0 + STALL_SECONDS + 1.0));
    let held = w.read(id).followup;
    assert_eq!(held.state, State::Sending);
    let again = {
        w.clock.set(T0 + STALL_SECONDS + 1.0);
        apply(&w.deps, id, false).unwrap()
    };
    assert_eq!(
        (again.state, again.dispatched_ts),
        (State::Sending, Some(T0 + STALL_SECONDS + 1.0))
    );
    assert!(!is_stalled(&again, T0 + STALL_SECONDS + 2.0));
    assert_eq!(w.launched().len(), 2);
}

/// A create whose first run made its event but never reported: the retry carries the same marker, in the prompt and in
/// the event's description, so the run that finds the marked event reports it and makes no second one.
#[tokio::test]
async fn a_retried_create_carries_the_same_marker_and_makes_no_second_event() {
    let db = base_db();
    let (_, id) = calendar_todo(&db, dinner());
    let w = World::new(db, true);
    w.mcp
        .answer("manage_event", vec![json!("Event created! ID: EV7")])
        .answer("get_events", vec![json!("No events found")]);
    let sending = apply(&w.deps, id, false).unwrap();
    let mark = marker(&sending);
    let first = w.launched()[0].clone();
    // The first run creates the event, then the run dies before it reports (the model has no turn left to answer).
    w.mimic
        .push(Turn::Tools(vec![vigie_testkit::mimic::ToolUse::new(
            "t1",
            "manage_event",
            json!({"action": "create", "calendar_id": "primary", "summary": "Dîner"}),
        )]));
    w.mimic.push(Turn::error(500, "api_error", "the run died"));
    let failed = w.run(&first).await.unwrap();
    assert_eq!(failed.state, State::Failed);
    assert_eq!(w.mcp.args_of("manage_event").len(), 1);

    apply(&w.deps, id, false).unwrap();
    let retry = w.launched()[1].clone();
    assert_ne!(retry.token, first.token);
    // The model of the retry does what the prompt orders: look the marker up first, report what carries it.
    w.mcp.answer(
        "get_events",
        vec![json!(format!(
            "Dîner (EV7)\nDescription: chez Nadine\n\n{mark}"
        ))],
    );
    w.mimic.respond(move |body| {
        let last = body["messages"].as_array().unwrap().last().unwrap().clone();
        let prompt = body["messages"][0]["content"].as_str().unwrap_or_default();
        assert!(prompt.contains(&mark), "the retry's prompt names the marker");
        if last["role"] == "user" && last["content"].is_array() {
            Some(Turn::Text(
                r#"{"status":"done","event_id":"EV7","link":"https://calendar.test/EV7","detail":"already made"}"#
                    .to_owned(),
            ))
        } else {
            Some(Turn::Tools(vec![vigie_testkit::mimic::ToolUse::new(
                "t2",
                "get_events",
                json!({"query": mark, "calendar_id": "primary"}),
            )]))
        }
    });
    let done = w.run(&retry).await.unwrap();
    assert_eq!(done.state, State::Done);
    assert_eq!(
        done.result,
        Some(json!({"event_id": "EV7", "link": "https://calendar.test/EV7"}))
    );
    assert_eq!(
        w.mcp.args_of("manage_event").len(),
        1,
        "no second event was made"
    );
    assert_eq!(w.mcp.args_of("get_events").len(), 1);
}

#[tokio::test]
async fn an_order_needs_a_calendar_change() {
    let db = base_db();
    let t = todo(&db, "Offsite");
    let decision = insert(
        &db,
        &t.id,
        &message("slack"),
        &Spec::Decision(DecisionSpec {
            question: "Q?".to_owned(),
            yes: "y".to_owned(),
            no: "n".to_owned(),
        }),
        T0,
    )
    .unwrap();
    let w = World::new(db, true);
    assert_eq!(
        look_up(&w.deps, decision).unwrap_err().message(),
        format!("follow-up {decision} is not a calendar change")
    );
    assert_eq!(w.launched().len(), 0);
}

fn decision(db: &Db) -> i64 {
    let t = todo(db, "Ship Friday?");
    insert(
        db,
        &t.id,
        &message("slack"),
        &Spec::Decision(DecisionSpec {
            question: "Q?".to_owned(),
            yes: "y".to_owned(),
            no: "n".to_owned(),
        }),
        T0,
    )
    .unwrap()
}

/// A send that never finished (vigied restarted mid-send) leaves a follow-up `sending`: the user can still set it aside.
#[test]
fn a_send_that_never_finished_may_be_dismissed() {
    let db = base_db();
    let id = decision(&db);
    let sending = Change {
        answer: Some("yes"),
        ..Change::default()
    };
    transition(&db, id, &[State::Open], State::Sending, &sending, T0).unwrap();
    assert_eq!(dismiss(&db, id, T0 + 1.0).unwrap().state, State::Dismissed);
}

/// A move that names the token it expects is refused once the row holds another: a superseded order's run cannot
/// overwrite the order that replaced it.
#[test]
fn a_move_expecting_a_token_the_row_no_longer_holds_is_refused() {
    let db = base_db();
    let id = decision(&db);
    let order = Change {
        token: Some(Some("t2")),
        ..Change::default()
    };
    transition(&db, id, &[State::Open], State::Looking, &order, T0).unwrap();
    let stale = Change {
        token: Some(None),
        error: Some(Some("the old run failed")),
        held_token: Some("t1"),
        ..Change::default()
    };
    assert_eq!(
        transition(&db, id, &[State::Looking], State::Failed, &stale, T0 + 1.0)
            .unwrap_err()
            .message(),
        format!("follow-up {id} has no open order with that token: it was answered, or sent again")
    );
    let held = read(&db, id).unwrap();
    assert_eq!(
        (held.followup.state, held.token.as_deref()),
        (State::Looking, Some("t2"))
    );
}

/// The order a confirmation records is run as a tokio task of its own, which records the report: the request that
/// confirmed it has returned `looking` by then.
#[tokio::test]
async fn the_task_runs_the_order_it_was_spawned_for_and_records_the_report() {
    let db = base_db();
    let (_, id) = calendar_todo(&db, moved());
    let w = World::new(db, false);
    w.answering(r#"{"status":"done","event_id":"EV9","detail":"found"}"#);
    let looking = look_up(&w.deps, id).unwrap();
    assert_eq!(looking.state, State::Looking);
    w.deps.tasks.wait(Duration::from_secs(20)).await;
    assert_eq!(w.deps.tasks.running(), 0);
    let held = w.read(id);
    assert_eq!(
        (held.followup.state, held.followup.event_id.as_deref()),
        (State::Ready, Some("EV9"))
    );
    assert_eq!(held.token, None, "the order is spent");
}

/// A malformed stored model ref fails the background order and names the setting on the follow-up.
#[tokio::test]
async fn a_task_that_cannot_start_its_run_fails_the_follow_up_with_why() {
    let db = base_db();
    let (_, id) = calendar_todo(&db, moved());
    store_value(&db, "scout.model", "openrouter/", T0).unwrap();
    let w = World::new(db, false);
    look_up(&w.deps, id).unwrap();
    w.deps.tasks.wait(Duration::from_secs(20)).await;
    let held = w.read(id).followup;
    assert_eq!(held.state, State::Failed);
    assert!(
        held.error.as_deref().unwrap().contains("scout.model"),
        "{held:?}"
    );
}

// ── the commitment flag ─────────────────────────────────────────────────────────────────────────────────────────────

fn asked() -> String {
    "asked".to_owned()
}

fn made() -> String {
    "made".to_owned()
}

#[test]
fn committing_puts_the_todo_in_progress_flagged_undo_takes_both_back_and_redo_sets_them_again() {
    let db = base_db();
    let t = todo(&db, "Review PR #123");
    let committed = commit_todo(&db, &t.id, Some(T0 + 86_400.0), T0 + 1.0).unwrap();
    assert_eq!(
        (
            committed.state.as_str(),
            committed.note.as_str(),
            committed.commitment.clone(),
            committed.due_ts
        ),
        (
            "in_progress",
            COMMIT_NOTE,
            Some(asked()),
            Some(T0 + 86_400.0)
        )
    );
    let undone = undo_todo(&db, &t.id, T0 + 2.0).unwrap();
    assert_eq!((undone.state.as_str(), undone.commitment), ("new", None));
    let redone = undo_todo(&db, &t.id, T0 + 3.0).unwrap();
    assert_eq!(
        (redone.state.as_str(), redone.commitment),
        ("in_progress", Some(asked()))
    );
    let finished = set_todo_state(&db, &t.id, "done", Some("reviewed"), T0 + 4.0).unwrap();
    assert_eq!(
        finished.commitment,
        Some(asked()),
        "the flag stays whatever the state becomes"
    );
    let reopened = undo_todo(&db, &t.id, T0 + 5.0).unwrap();
    assert_eq!(
        (reopened.state.as_str(), reopened.commitment),
        ("in_progress", Some(asked()))
    );
    assert_eq!(
        resolve_todo_id(&db, &t.id, T0).unwrap().commitment,
        Some(asked())
    );
}

/// A proposal as the scan writes it: its follow-ups first, under its id, then its todo.
fn scouted(db: &Db, id: &str, title: &str, spec: &Spec) -> Todo {
    insert(db, id, &message("whatsapp"), spec, T0).unwrap();
    add_finding_todo(
        db,
        &FindingTodo {
            id,
            title,
            text: title,
            source: "whatsapp:M1 (chat)",
            level: Level::Low,
            recorded_by: Some("Scout"),
            msg_ts: None,
        },
        T0,
    )
    .unwrap()
}

fn own(ask: &str, due: Option<&str>) -> Spec {
    Spec::Commitment(CommitmentSpec {
        ask: ask.to_owned(),
        deadline: due.map(|_| "demain".to_owned()),
        language: "fr".to_owned(),
        origin: Origin::Made,
        to: Some("Nadine".to_owned()),
        due: due.map(str::to_owned),
    })
}

#[test]
fn parses_a_commitment_user_made_with_whom_and_its_deadline_and_refuses_a_bad_due_or_origin() {
    let spec = parse(
        &json!({"kind": "commitment", "origin": "made", "ask": "Find the croquettes cheaper, in bulk",
                "to": "Nadine", "deadline": "demain", "due": "2026-11-29", "language": "fr",
                "same_as": "T9"}),
        "whatsapp",
    )
    .unwrap();
    assert_eq!(
        spec,
        Spec::Commitment(CommitmentSpec {
            ask: "Find the croquettes cheaper, in bulk".to_owned(),
            deadline: Some("demain".to_owned()),
            language: "fr".to_owned(),
            origin: Origin::Made,
            to: Some("Nadine".to_owned()),
            due: Some("2026-11-29".to_owned()),
        })
    );
    assert!(
        parse(
            &json!({"kind": "commitment", "origin": "made", "ask": "x", "language": "fr", "due": "tomorrow"}),
            "whatsapp"
        )
        .unwrap_err()
        .starts_with("due tomorrow is not a date")
    );
    assert_eq!(
        parse(
            &json!({"kind": "commitment", "origin": "maybe", "ask": "x", "language": "fr"}),
            "whatsapp"
        ),
        Err("origin is not asked or made".to_owned())
    );
}

#[test]
fn a_due_date_is_due_by_the_end_of_that_day_and_a_time_at_that_time() {
    assert_eq!(due_ts("2026-12-03T14:00:00+01:00"), Ok(1_796_302_800.0));
    let end_of_day = due_ts("2026-12-03").unwrap();
    let start_of_next = due_ts("2026-12-04T00:00:00Z").unwrap();
    assert!(
        (start_of_next - end_of_day).abs() < 15.0 * 3600.0,
        "{end_of_day} is the last second of the 3rd in some zone"
    );
    assert!(due_ts("next week").is_err());
}

#[test]
fn a_commitment_user_made_is_its_todo_in_progress_flagged_made_with_its_deadline_and_nothing_to_answer()
 {
    let db = base_db();
    let due = "2026-12-03T18:00:00+01:00";
    let t = scouted(
        &db,
        "T1",
        "Find the croquettes cheaper, in bulk",
        &own("Find the croquettes cheaper", Some(due)),
    );
    assert_eq!(
        (
            t.state.as_str(),
            t.note.as_str(),
            t.commitment.clone(),
            t.due_ts
        ),
        ("in_progress", COMMIT_NOTE, Some(made()), due_ts(due).ok())
    );
    assert_eq!(t.band, "hand");
    let f = &of_todo(&db, "T1").unwrap()[0];
    assert_eq!((f.kind, f.state), ("commitment", State::Done));
    assert_eq!(
        undo_todo(&db, "T1", T0 + 1.0).unwrap_err().message(),
        "todo T1 has no change to undo",
        "it was never a move"
    );
    let done = set_todo_state(&db, "T1", "done", None, T0 + 2.0).unwrap();
    let back = undo_todo(&db, "T1", T0 + 3.0).unwrap();
    assert_eq!(
        (
            done.commitment.clone(),
            back.state.as_str(),
            back.commitment
        ),
        (Some(made()), "in_progress", Some(made())),
        "undo never takes a made flag back"
    );
}

#[test]
fn an_asked_commitment_stays_a_plain_new_todo_until_user_accepts_it() {
    let db = base_db();
    let ask = Spec::Commitment(CommitmentSpec {
        ask: "Review PR #123".to_owned(),
        deadline: None,
        language: "en".to_owned(),
        origin: Origin::Asked,
        to: None,
        due: None,
    });
    let t = scouted(&db, "T2", "Review PR #123", &ask);
    assert_eq!(
        (t.state.as_str(), t.commitment, t.due_ts),
        ("new", None, None)
    );
    assert_eq!(of_todo(&db, "T2").unwrap()[0].state, State::Open);
}

#[test]
fn a_later_message_about_a_held_commitment_is_cited_once_dates_it_and_fills_a_missing_deadline() {
    let db = base_db();
    let t = scouted(
        &db,
        "T3",
        "Find the croquettes cheaper",
        &own("Find the croquettes cheaper", None),
    );
    let later = TodoSource {
        msg_id: "M2".to_owned(),
        ..message("whatsapp")
    };
    let first = attach_citation(&db, &t.id, &later, Some(T0 + 10.0), T0 + 1.0).unwrap();
    let again = attach_citation(&db, &t.id, &later, Some(T0 + 99.0), T0 + 2.0).unwrap();
    assert_eq!(
        first
            .sources
            .iter()
            .map(|s| s.msg_id.as_str())
            .collect::<Vec<_>>(),
        ["M2"]
    );
    assert_eq!(again.sources.len(), 1, "the same message is cited once");
    assert_eq!(again.due_ts, Some(T0 + 10.0), "a deadline it holds stays");
    assert_eq!(again.state, "in_progress");
    assert_eq!(
        (t.cited_ts, first.cited_ts),
        (None, Some(T0 - 60.0)),
        "a todo that knew no message time takes the attached one's"
    );
    let newer = TodoSource {
        msg_id: "M3".to_owned(),
        msg_ts: Some(T0 + 500.0),
        ..message("whatsapp")
    };
    let last = attach_citation(&db, &t.id, &newer, None, T0 + 3.0).unwrap();
    assert_eq!(
        last.cited_ts,
        Some(T0 - 60.0),
        "its age stays its first request's"
    );
}

#[test]
fn the_open_commitments_are_those_committed_to_or_still_asked_never_closed_ones() {
    let db = base_db();
    scouted(
        &db,
        "T4",
        "Croquettes",
        &own("Find the croquettes cheaper", None),
    );
    let ask = Spec::Commitment(CommitmentSpec {
        ask: "Take the deck".to_owned(),
        deadline: None,
        language: "en".to_owned(),
        origin: Origin::Asked,
        to: None,
        due: None,
    });
    scouted(&db, "T5", "Deck", &ask);
    scouted(&db, "T6", "Closed", &own("Old thing", None));
    set_todo_state(&db, "T6", "done", None, T0 + 1.0).unwrap();
    let open = open_commitments(&db).unwrap();
    let seen: Vec<_> = open
        .iter()
        .map(|c| {
            (
                c.todo.as_str(),
                c.ask.as_str(),
                c.to.as_deref(),
                c.committed,
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            (
                "T4",
                "Find the croquettes cheaper",
                Some("Nadine"),
                Some("made")
            ),
            ("T5", "Take the deck", Some("Guillaume"), None),
        ]
    );
}

#[test]
fn a_committed_todo_with_a_deadline_comes_first_in_its_band_the_soonest_first() {
    let db = base_db();
    let plain = todo(&db, "Plain");
    let late = todo(&db, "Due late");
    let soon = todo(&db, "Due soon");
    let undated = todo(&db, "Committed, no deadline");
    for t in [&plain, &late, &soon, &undated] {
        set_todo_state(&db, &t.id, "in_progress", None, T0 + 1.0).unwrap();
    }
    commit_todo(&db, &late.id, Some(T0 + 9_000.0), T0 + 2.0).unwrap();
    commit_todo(&db, &soon.id, Some(T0 + 1_000.0), T0 + 2.0).unwrap();
    commit_todo(&db, &undated.id, None, T0 + 2.0).unwrap();
    let titles: Vec<String> = query::page(
        &db,
        &Filters::default(),
        &query::DEFAULT_SORT,
        None,
        0,
        T0 + 3.0,
    )
    .unwrap()
    .into_iter()
    .map(|t| t.title)
    .collect();
    assert_eq!(&titles[..2], ["Due soon", "Due late"]);
    set_todo_state(&db, &soon.id, "done", None, T0 + 4.0).unwrap();
    let closed_last = query::page(
        &db,
        &Filters::default(),
        &query::DEFAULT_SORT,
        None,
        0,
        T0 + 5.0,
    )
    .unwrap();
    assert_eq!(
        closed_last[0].title, "Due late",
        "a closed todo's deadline no longer counts"
    );
}

#[test]
fn the_inbox_filters_and_counts_commitments_asked_of_user_and_made_by_him() {
    let db = base_db();
    let a = todo(&db, "Review PR #123");
    todo(&db, "Lunch");
    scouted(
        &db,
        "T7",
        "Croquettes",
        &own("Find the croquettes cheaper", None),
    );
    commit_todo(&db, &a.id, None, T0 + 1.0).unwrap();
    let only = |values: &[&str]| Filters {
        commitment: commitment_values(&values.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>())
            .unwrap(),
        ..Filters::default()
    };
    let page = |f: &Filters| -> Vec<String> {
        let mut titles: Vec<String> = query::page(&db, f, &[], None, 0, T0 + 2.0)
            .unwrap()
            .into_iter()
            .map(|t| t.title)
            .collect();
        titles.sort();
        titles
    };
    assert_eq!(page(&only(&["asked"])), ["Review PR #123"]);
    assert_eq!(page(&only(&["made"])), ["Croquettes"]);
    assert_eq!(
        page(&only(&["asked", "made"])),
        ["Croquettes", "Review PR #123"]
    );
    assert_eq!(page(&only(&["no"])), ["Lunch"]);
    let counts = query::counts(&db, &only(&["made"]), T0 + 2.0).unwrap();
    assert_eq!(
        counts.commitment.into_iter().collect::<Vec<_>>(),
        [
            ("asked".to_owned(), 1),
            ("made".to_owned(), 1),
            ("no".to_owned(), 1)
        ],
        "a dimension's count leaves its own filter out"
    );
    assert_eq!(
        commitment_values(&["yes".to_owned()])
            .unwrap_err()
            .message(),
        "commitment 'yes' is not one of asked, made, no"
    );
}
