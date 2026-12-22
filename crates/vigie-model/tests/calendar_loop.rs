//! The calendar tool loop over the fake Mimic and the fake MCP: allowed tools only, the 12-turn cap, the report, out of
//! turns and out of time.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use support::{StepClock, client, state};
use vigie_channels::mcp::{McpFailure, McpFuture, McpOpener, McpSession};
use vigie_core::{Clock, SystemClock};
use vigie_model::{
    ALLOWED_TOOLS, CalendarOrder, MAX_TURNS, ModelClient, Report, TOOL_RESULT_MAX, Target,
    parse_report,
};
use vigie_testkit::fake_mcp::FakeMcp;
use vigie_testkit::mimic::{FakeMimic, ToolUse, Turn};
use vigie_testkit::omp::{self, FakeOmp};

const SERVER: &str = "google-perso";
const PROMPT: &str = "Look the event up.";

fn listing() -> Vec<Value> {
    [
        "get_events",
        "manage_event",
        "delete_calendar",
        "send_email",
    ]
    .into_iter()
    .map(|name| {
        json!({
            "name": name,
            "description": format!("{name} of the fake server"),
            "inputSchema": {"type": "object", "properties": {"calendar_id": {"type": "string"}}},
        })
    })
    .collect()
}

fn fake_mcp() -> FakeMcp {
    let mcp = FakeMcp::default();
    mcp.offering(SERVER, listing())
        .answer("get_events", vec![json!("Meeting at 10:00")])
        .answer("manage_event", vec![json!({"id": "ev1"})]);
    mcp
}

fn done(event_id: &str) -> String {
    json!({"status": "done", "event_id": event_id, "link": "https://cal/ev1", "event": {"id": event_id}}).to_string()
}

fn call(id: &str, name: &str) -> Turn {
    Turn::Tools(vec![ToolUse::new(
        id,
        name,
        json!({"calendar_id": "primary"}),
    )])
}

fn target() -> Target {
    Target::parse("scout.model", "mimic/auto").unwrap()
}

async fn run(
    mimic: &FakeMimic,
    mcp: &dyn McpOpener,
    clock: Arc<dyn Clock>,
    timeout: Option<Duration>,
) -> Report {
    let (_dir, state) = state();
    let client = client(&mimic.url, &state, clock);
    let target = target();
    let order = CalendarOrder::new(&client, mcp, &target, SERVER, PROMPT);
    match timeout {
        Some(timeout) => order.within(timeout).run().await,
        None => order.run().await,
    }
}

#[tokio::test]
async fn the_model_is_offered_the_two_tools_only_with_their_schemas_and_the_prompt() {
    let mimic = FakeMimic::start();
    mimic.push(Turn::Text(done("ev1")));
    let report = run(&mimic, &fake_mcp(), Arc::new(StepClock::default()), None).await;
    assert_eq!(
        report,
        Report::Done {
            event_id: Some("ev1".to_owned()),
            link: Some("https://cal/ev1".to_owned()),
            event: Some(json!({"id": "ev1"})),
        }
    );
    let body = &mimic.requests()[0].body;
    assert_eq!(body["model"], "auto");
    assert_eq!(body["max_tokens"], 8000);
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": PROMPT}])
    );
    assert_eq!(body["tool_choice"], json!({"type": "auto"}));
    let tools = body["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ALLOWED_TOOLS);
    assert_eq!(
        tools[0],
        json!({
            "name": "get_events",
            "description": "get_events of the fake server",
            "input_schema": {"type": "object", "properties": {"calendar_id": {"type": "string"}}},
        })
    );
    assert!(tools.iter().all(|t| t.get("strict").is_none()));
}

#[tokio::test]
async fn a_tool_call_runs_on_the_server_and_its_result_goes_back_as_a_tool_result() {
    let mimic = FakeMimic::start();
    mimic
        .push(call("toolu_1", "get_events"))
        .push(Turn::Text(done("ev1")));
    let mcp = fake_mcp();
    let report = run(&mimic, &mcp, Arc::new(StepClock::default()), None).await;
    assert!(matches!(report, Report::Done { .. }), "{report:?}");
    assert_eq!(
        mcp.calls(),
        [(
            SERVER.to_owned(),
            "get_events".to_owned(),
            json!({"calendar_id": "primary"})
        )]
    );
    let second = &mimic.requests()[1].body;
    let messages = second["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"][1]["type"], "tool_use");
    assert_eq!(
        messages[2],
        json!({
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "Meeting at 10:00"}],
        })
    );
}

#[tokio::test]
async fn a_tool_outside_the_two_is_answered_not_allowed_and_never_reaches_the_server() {
    let mimic = FakeMimic::start();
    mimic
        .push(Turn::Tools(vec![
            ToolUse::new("t1", "delete_calendar", json!({"calendar_id": "primary"})),
            ToolUse::new("t2", "manage_event", json!({"calendar_id": "primary"})),
        ]))
        .push(Turn::Text(done("ev1")));
    let mcp = fake_mcp();
    run(&mimic, &mcp, Arc::new(StepClock::default()), None).await;
    let called: Vec<String> = mcp.calls().into_iter().map(|(_, tool, _)| tool).collect();
    assert_eq!(called, ["manage_event"]);
    let results = mimic.requests()[1].body["messages"][2]["content"].clone();
    assert_eq!(
        results,
        json!([
            {"type": "tool_result", "tool_use_id": "t1", "content": "tool not allowed", "is_error": true},
            {"type": "tool_result", "tool_use_id": "t2", "content": "{\"id\":\"ev1\"}"},
        ])
    );
}

fn responses_function(call_id: &str, name: &str, arguments: &str) -> Value {
    json!({
        "type": "function_call",
        "id": format!("provider-signature-{call_id}"),
        "call_id": call_id,
        "name": name,
        "arguments": arguments,
        "status": "completed",
    })
}

async fn run_omp(omp: &FakeOmp, mcp: &FakeMcp) -> Report {
    let dir = tempfile::tempdir().unwrap();
    let env = support::env().with("VIGIE_OMP_SOCKET", &omp.socket);
    let client = ModelClient::new(
        &env,
        "",
        vigie_core::StateDir::at(dir.path()),
        Arc::new(StepClock::default()),
    )
    .unwrap();
    let target = Target::parse("scout.model", "openai-codex/gpt-6.1-terra:xhigh").unwrap();
    CalendarOrder::new(&client, mcp, &target, SERVER, PROMPT)
        .run()
        .await
}

#[tokio::test]
async fn responses_calendar_replays_signed_items_and_only_executes_allowed_functions() {
    let fake = FakeOmp::start();
    let output = json!([
        {"type": "reasoning", "id": "rs_test", "summary": [], "encrypted_content": "provider-data"},
        {"type": "message", "id": "msg_test", "role": "assistant", "phase": "commentary",
            "content": [{"type": "output_text", "text": "Let me check the calendar."}]},
        responses_function("call_1", "delete_calendar", "{}"),
        responses_function("call_2", "get_events", r#"{"calendar_id":"primary"}"#),
    ]);
    fake.push(json!({"status": "completed", "output": output}));
    fake.push(omp::text(&done("ev1")));
    let mcp = fake_mcp();
    assert!(matches!(run_omp(&fake, &mcp).await, Report::Done { .. }));
    assert_eq!(
        mcp.calls(),
        [(
            SERVER.to_owned(),
            "get_events".to_owned(),
            json!({"calendar_id": "primary"})
        )]
    );
    let requests = fake.requests();
    let tools = requests[0]["tools"].as_array().unwrap();
    assert_eq!(
        tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ALLOWED_TOOLS
    );
    assert_eq!(tools[0]["type"], "function");
    assert_eq!(tools[0]["strict"], false);
    assert_eq!(tools[0]["parameters"], listing()[0]["inputSchema"]);
    for request in &requests {
        assert_eq!(request["model"], "openai-codex/gpt-6.1-terra:xhigh");
        assert_eq!(request["tool_choice"], "auto");
        assert_eq!(request["max_output_tokens"], 8000);
    }
    let history = requests[1]["input"].as_array().unwrap();
    assert_eq!(history[0], json!({"role": "user", "content": PROMPT}));
    assert_eq!(&history[1..5], output.as_array().unwrap());
    assert_eq!(
        history[5],
        json!({"type": "function_call_output", "call_id": "call_1", "output": "Tool error: tool not allowed"})
    );
    assert_eq!(
        history[6],
        json!({"type": "function_call_output", "call_id": "call_2", "output": "Meeting at 10:00"})
    );
}

#[tokio::test]
async fn a_malformed_responses_function_turn_does_not_execute_any_tool() {
    let fake = FakeOmp::start();
    fake.push(json!({
        "status": "completed",
        "output": [
            responses_function("call_1", "manage_event", "{}"),
            responses_function("call_2", "get_events", "[]"),
        ]
    }));
    let mcp = fake_mcp();
    assert_eq!(
        run_omp(&fake, &mcp).await,
        Report::Failed("OMP returned a malformed function call".to_owned())
    );
    let calls = mcp.calls();
    assert!(calls.is_empty(), "unexpected calendar calls: {calls:?}");
}

#[tokio::test]
async fn a_tool_that_fails_is_an_error_result_and_a_long_result_is_clipped() {
    let mimic = FakeMimic::start();
    mimic
        .push(call("t1", "get_events"))
        .push(call("t2", "manage_event"))
        .push(Turn::Text(done("ev1")));
    let mcp = fake_mcp();
    mcp.fail("get_events", "calendar not found");
    mcp.answer(
        "manage_event",
        vec![json!("é".repeat(TOOL_RESULT_MAX + 50))],
    );
    run(&mimic, &mcp, Arc::new(StepClock::default()), None).await;
    let seen = mimic.requests();
    assert_eq!(
        seen[1].body["messages"][2]["content"][0],
        json!({"type": "tool_result", "tool_use_id": "t1", "content": "calendar not found", "is_error": true})
    );
    let clipped = seen[2].body["messages"][4]["content"][0]["content"]
        .as_str()
        .unwrap();
    assert_eq!(clipped.chars().count(), TOOL_RESULT_MAX);
}

#[tokio::test]
async fn twelve_tool_turns_are_the_cap() {
    let mimic = FakeMimic::start();
    for n in 0..20 {
        mimic.push(call(&format!("t{n}"), "get_events"));
    }
    let mcp = fake_mcp();
    let report = run(&mimic, &mcp, Arc::new(StepClock::default()), None).await;
    assert_eq!(
        report,
        Report::Failed("the order ran out of turns".to_owned())
    );
    assert_eq!(mimic.requests().len(), MAX_TURNS);
    assert_eq!(mcp.calls().len(), MAX_TURNS - 1);
}

#[tokio::test]
async fn the_answer_of_the_twelfth_turn_is_still_read() {
    let mimic = FakeMimic::start();
    for n in 0..MAX_TURNS - 1 {
        mimic.push(call(&format!("t{n}"), "get_events"));
    }
    mimic.push(Turn::Text(done("ev9")));
    let report = run(&mimic, &fake_mcp(), Arc::new(StepClock::default()), None).await;
    assert!(
        matches!(report, Report::Done { event_id: Some(ref id), .. } if id == "ev9"),
        "{report:?}"
    );
    assert_eq!(mimic.requests().len(), MAX_TURNS);
}

#[test]
fn the_report_is_read_from_the_final_text() {
    assert_eq!(
        parse_report("```json\n{\"status\": \"done\", \"event_id\": \"e\", \"link\": \"l\"}\n```"),
        Report::Done {
            event_id: Some("e".to_owned()),
            link: Some("l".to_owned()),
            event: None
        }
    );
    assert_eq!(
        parse_report(r#"{"status": "error", "detail": "no such event"}"#),
        Report::Failed("no such event".to_owned())
    );
    assert_eq!(
        parse_report(r#"{"status": "error"}"#),
        Report::Failed("the run reported an error".to_owned())
    );
    assert_eq!(
        parse_report(r#"{"event_id": "e"}"#),
        Report::Failed("the run answered no report: no status in {\"event_id\": \"e\"}".to_owned())
    );
    let Report::Failed(why) = parse_report("All done!") else {
        panic!("a prose answer is no report");
    };
    assert!(
        why.starts_with("the run answered no report: the model did not answer JSON ("),
        "{why}"
    );
}

#[tokio::test]
async fn a_final_answer_that_is_no_report_fails_the_order() {
    let mimic = FakeMimic::start();
    mimic.push(Turn::Text("I booked it.".into()));
    let Report::Failed(why) = run(&mimic, &fake_mcp(), Arc::new(StepClock::default()), None).await
    else {
        panic!("no report");
    };
    assert!(why.starts_with("the run answered no report: "), "{why}");
}

#[tokio::test]
async fn a_server_missing_a_tool_fails_the_order_before_any_model_call() {
    let mimic = FakeMimic::start();
    let mcp = FakeMcp::default();
    mcp.offering(SERVER, vec![listing().remove(0)]);
    let report = run(&mimic, &mcp, Arc::new(StepClock::default()), None).await;
    assert_eq!(
        report,
        Report::Failed("google-perso offers no manage_event".to_owned())
    );
    assert!(mimic.requests().is_empty());
}

#[tokio::test]
async fn mimics_failures_and_stop_reasons_fail_the_order_with_their_text() {
    let mimic = FakeMimic::start();
    mimic.push(Turn::error(400, "invalid_request_error", "bad tool"));
    let report = run(&mimic, &fake_mcp(), Arc::new(StepClock::default()), None).await;
    assert_eq!(
        report,
        Report::Failed(format!(
            "Mimic at {} answered 400 invalid_request_error: bad tool",
            mimic.url
        ))
    );
    let mimic = FakeMimic::start();
    mimic.push(Turn::Stop {
        reason: "max_tokens".into(),
        text: "{".into(),
    });
    let report = run(&mimic, &fake_mcp(), Arc::new(StepClock::default()), None).await;
    assert_eq!(
        report,
        Report::Failed("Mimic's model ran out of tokens (max_tokens 8000)".to_owned())
    );
}

/// A session whose tool calls take `by` of the clock's time.
#[derive(Debug)]
struct Slow {
    inner: Arc<dyn McpSession>,
    clock: Arc<StepClock>,
    by: Duration,
}

impl McpSession for Slow {
    fn tools(&self) -> McpFuture<'_, Vec<Value>> {
        self.inner.tools()
    }

    fn call<'a>(
        &'a self,
        tool: &'a str,
        args: &'a Map<String, Value>,
    ) -> McpFuture<'a, Vec<Value>> {
        self.clock.advance(self.by);
        self.inner.call(tool, args)
    }
}

#[derive(Debug)]
struct SlowOpener {
    fake: FakeMcp,
    clock: Arc<StepClock>,
    by: Duration,
}

impl McpOpener for SlowOpener {
    fn open<'a>(&'a self, server: &'a str) -> McpFuture<'a, Arc<dyn McpSession>> {
        Box::pin(async move {
            let inner = self.fake.open(server).await?;
            let session: Arc<dyn McpSession> = Arc::new(Slow {
                inner,
                clock: Arc::clone(&self.clock),
                by: self.by,
            });
            Ok::<_, McpFailure>(session)
        })
    }
}

#[tokio::test]
async fn an_order_past_its_deadline_between_turns_ran_out_of_time() {
    let mimic = FakeMimic::start();
    mimic
        .push(call("t1", "get_events"))
        .push(Turn::Text(done("ev1")));
    let clock = Arc::new(StepClock::default());
    let opener = SlowOpener {
        fake: fake_mcp(),
        clock: Arc::clone(&clock),
        by: Duration::from_secs(301),
    };
    let report = run(&mimic, &opener, clock, None).await;
    assert_eq!(
        report,
        Report::Failed("the order ran out of time".to_owned())
    );
    assert_eq!(mimic.requests().len(), 1);
}

#[tokio::test]
async fn a_model_that_never_answers_ran_out_of_time() {
    let mimic = FakeMimic::start();
    mimic.push(Turn::After(
        Duration::from_secs(10),
        Box::new(Turn::Text(done("ev1"))),
    ));
    let report = run(
        &mimic,
        &fake_mcp(),
        Arc::new(SystemClock),
        Some(Duration::from_millis(300)),
    )
    .await;
    assert_eq!(
        report,
        Report::Failed("the order ran out of time".to_owned())
    );
}
