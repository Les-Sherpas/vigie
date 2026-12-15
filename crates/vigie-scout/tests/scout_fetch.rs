//! The scout's fetchers: the TS fetch test's describe("fetch"), every case, over a scout per
//! source; Gmail over a fake of the Google MCP server's prose answers: oldest first under the limit, a two-page search
//! paused between pages, a failed read that moves no cursor. Every client is a fake behind [`FetchDeps`]; the clock is
//! one whose sleeps advance it (TS's `fakeClock`).
//!
//! Slack is read through its MCP server: [`FakeSlack`] answers the tools in the Markdown shapes the real server writes
//! (`vigie_testkit::slack`), the scout paces it in a throwaway state dir.
//!
//! Differences from TS, none in what is asserted: TS's `pause` option is the deps clock's `sleep` here, so the page
//! pause is read off the clock's sleeps; a spent Slack budget is an `Error::Skipped` with the one text the paced
//! session writes (`channels::budget`), so its message is that text instead of "slack: budget"; `baseDb`'s sessions
//! Ann and Bob are left out, as no fetcher reads them.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Map, Value, json};
use tempfile::TempDir;
use vigie_channels::channels::budget::is_slack_capped;
use vigie_channels::channels::config::{Chats, ScoutConfig};
use vigie_channels::channels::gmail_mcp::{READ, SEARCH};
use vigie_channels::channels::slack_mcp::SEARCH as SLACK_SEARCH;
use vigie_channels::channels::slack_mcp::{
    READ_PROFILE, READ_THREAD, SEARCH_PAGE, SLACK_MAX_CALLS,
};
use vigie_channels::channels::time::{cursor_of, utc_iso};
use vigie_channels::mcp::{McpFailure, McpFuture, McpOpener, McpSession};
use vigie_core::{Env, Error};
use vigie_db::{Db, testdb};
use vigie_scout::batch::Mention;
use vigie_scout::chats::{fetch_imessage, fetch_whatsapp};
use vigie_scout::fetch::{FetchDeps, FetchOptions, Fetched, fetch_source};
use vigie_scout::gmail::{PAGE_PAUSE, PAGE_SIZE, fetch_gmail};
use vigie_scout::probe::{Probe, probe};
use vigie_scout::slack::fetch_slack;
use vigie_scout::tracker::{ack, backfill_seconds};
use vigie_scout::{SOURCES, Source};
use vigie_store::reset::{ResetPlan, reset_todos};
use vigie_testkit::channels::{AutoClock, T0 as BASE_T0};
use vigie_testkit::db::disk_db;
use vigie_testkit::slack::{FakeSlack, Hit, Opened, search_answer, thread_answer};

/// `Date.parse("2026-11-20T12:00:00+01:00") / 1000`.
const T0: f64 = 1_795_172_400.0;
/// The one text a spent Slack budget carries.
const CAPPED: &str = "slack: 1 calls this scan, the rest waits for the next scan";

type SharedDb = Arc<Mutex<Db>>;

fn lock(db: &SharedDb) -> MutexGuard<'_, Db> {
    db.lock().unwrap()
}

/// A scout per source.
fn fixture() -> SharedDb {
    let db = testdb();
    for source in SOURCES {
        db.conn()
            .execute(
                "INSERT INTO scout_scans (source, created_ts) VALUES (?1, ?2)",
                rusqlite::params![source, T0],
            )
            .unwrap();
    }
    Arc::new(Mutex::new(db))
}

/// A db with no scout.
fn base_db() -> SharedDb {
    Arc::new(Mutex::new(testdb()))
}

// ── Fakes ──────────────────────────────────────────────────────────────────────────────────────────────────────────

type ChatReply = dyn Fn(&str, &Map<String, Value>) -> Vec<Value> + Send + Sync;

/// An MCP session over canned answers, each call's tool and arguments recorded.
struct FakeChats {
    reply: Box<ChatReply>,
    calls: Mutex<Vec<(String, Map<String, Value>)>>,
    /// The servers opened on it, in order.
    servers: Mutex<Vec<String>>,
}

impl std::fmt::Debug for FakeChats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeChats").finish_non_exhaustive()
    }
}

fn chats(
    reply: impl Fn(&str, &Map<String, Value>) -> Vec<Value> + Send + Sync + 'static,
) -> Arc<FakeChats> {
    Arc::new(FakeChats {
        reply: Box::new(reply),
        calls: Mutex::new(Vec::new()),
        servers: Mutex::new(Vec::new()),
    })
}

impl FakeChats {
    fn calls(&self) -> Vec<(String, Map<String, Value>)> {
        self.calls.lock().unwrap().clone()
    }

    fn servers(&self) -> Vec<String> {
        self.servers.lock().unwrap().clone()
    }
}

impl McpSession for FakeChats {
    fn call<'a>(
        &'a self,
        tool: &'a str,
        args: &'a Map<String, Value>,
    ) -> McpFuture<'a, Vec<Value>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push((tool.to_owned(), args.clone()));
            Ok((self.reply)(tool, args))
        })
    }
}

/// Opens the one fake session for any server; none: every server is unreachable.
#[derive(Debug)]
struct Opener(Option<Arc<FakeChats>>);

impl McpOpener for Opener {
    fn open<'a>(&'a self, server: &'a str) -> McpFuture<'a, Arc<dyn McpSession>> {
        Box::pin(async move {
            match &self.0 {
                Some(session) => {
                    session.servers.lock().unwrap().push(server.to_owned());
                    let session: Arc<FakeChats> = Arc::clone(session);
                    let session: Arc<dyn McpSession> = session;
                    Ok(session)
                }
                None => Err(McpFailure::Unreachable(format!("no fake {server}"))),
            }
        })
    }
}

/// The fakes a fetch reads through; an absent one fails its source.
#[derive(Default)]
struct Fakes {
    slack: Option<Arc<FakeSlack>>,
    /// Opening `slack` fails with this, as a server not logged in does.
    slack_open: Option<McpFailure>,
    chats: Option<Arc<FakeChats>>,
}

/// Routes `slack` to its fake and every other server to the chat fake; owns the state dir the Slack pace file lives in.
#[derive(Debug)]
struct Route {
    slack: Option<Opened>,
    slack_open: Option<McpFailure>,
    others: Opener,
    _state: TempDir,
}

impl McpOpener for Route {
    fn open<'a>(&'a self, server: &'a str) -> McpFuture<'a, Arc<dyn McpSession>> {
        if server != "slack" {
            return self.others.open(server);
        }
        match (&self.slack_open, &self.slack) {
            (Some(failure), _) => {
                let failure = failure.clone();
                Box::pin(std::future::ready(Err(failure)))
            }
            (None, Some(opened)) => opened.open(server),
            (None, None) => Box::pin(std::future::ready(Err(McpFailure::Unreachable(
                "no fake slack".to_owned(),
            )))),
        }
    }
}

fn deps(fakes: Fakes, clock: &AutoClock) -> FetchDeps {
    let Fakes {
        slack,
        slack_open,
        chats,
    } = fakes;
    let state = TempDir::new().unwrap();
    let env = Env::empty().with("HOME", "/nonexistent-home").with(
        "VIGIE_STATE_DIR",
        state.path().to_string_lossy().into_owned(),
    );
    FetchDeps {
        env,
        clock: Arc::new(clock.clone()),
        mcp: Arc::new(Route {
            slack: slack.map(Opened),
            slack_open,
            others: Opener(chats),
            _state: state,
        }),
    }
}

fn options(now: f64) -> FetchOptions {
    FetchOptions {
        now,
        ..FetchOptions::default()
    }
}

fn allowlist(chats: &[(&str, &str)]) -> Chats {
    Chats {
        chats: Some(
            chats
                .iter()
                .map(|(id, label)| ((*id).to_owned(), (*label).to_owned()))
                .collect(),
        ),
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn cursors(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(scope, cursor)| ((*scope).to_owned(), (*cursor).to_owned()))
        .collect()
}

/// Slack's cursor at 1000, as each Slack case starts.
fn slack_at_1000(db: &SharedDb) {
    ack(
        &lock(db),
        Source::Slack,
        &[],
        &cursors(&[("all", "1000")]),
        T0,
    )
    .unwrap();
}

// ── fetch.test.ts: fetch ───────────────────────────────────────────────────────────────────────────────────────────

/// An MCP client over canned `WhatsApp` items: rows at or after `after`, one page.
fn whatsapp_client(items: BTreeMap<&'static str, Vec<Value>>) -> Arc<FakeChats> {
    chats(move |_tool, args| {
        let after = args["after"].as_f64().unwrap();
        let chat = args["chat"].as_str().unwrap();
        let rows: Vec<Value> = items
            .get(chat)
            .into_iter()
            .flatten()
            .filter(|m| m["ts"].as_f64().unwrap() >= after)
            .cloned()
            .collect();
        vec![json!({"items": rows, "next_cursor": null})]
    })
}

fn whatsapp_items() -> BTreeMap<&'static str, Vec<Value>> {
    BTreeMap::from([
        (
            "c1@s",
            (0..3)
                .map(|i| json!({"from_me": false, "id": format!("a{i}"), "text": "x", "ts": 1000 + 2 * i}))
                .collect(),
        ),
        (
            "c2@s",
            (0..3)
                .map(|i| json!({"from_me": true, "id": format!("b{i}"), "text": "y", "ts": 1001 + 2 * i}))
                .collect(),
        ),
    ])
}

fn whatsapp_allowlists() -> ScoutConfig {
    ScoutConfig {
        whatsapp: Some(allowlist(&[("c1@s", "Ann"), ("c2@s", "Bea")])),
        ..ScoutConfig::default()
    }
}

#[tokio::test]
async fn limits_to_the_oldest_n_and_the_cursor_stops_at_the_newest_returned() {
    let db = fixture();
    let clock = AutoClock::new(BASE_T0);
    let o = FetchOptions {
        allowlists: Some(whatsapp_allowlists()),
        limit: Some(4),
        ..options(2000.0)
    };
    let fetch = |o: FetchOptions| {
        let deps = deps(
            Fakes {
                chats: Some(whatsapp_client(whatsapp_items())),
                ..Fakes::default()
            },
            &clock,
        );
        let db = Arc::clone(&db);
        async move { fetch_whatsapp(&db, &o, &deps).await.unwrap() }
    };
    let first = fetch(o.clone()).await;
    assert!(first.more);
    assert_eq!(first.ids, strings(&["a0", "b0", "a1", "b1"]));
    assert_eq!(
        first.cursors,
        cursors(&[("c1@s", "1002.0"), ("c2@s", "1003.0")])
    );
    ack(
        &lock(&db),
        Source::Whatsapp,
        &first.ids,
        &first.cursors,
        2000.0,
    )
    .unwrap();
    let second = fetch(o).await;
    assert!(!second.more);
    assert_eq!(second.ids, strings(&["a2", "b2"]));
}

#[tokio::test]
async fn a_first_fetch_backfills_the_configured_window() {
    let db = fixture();
    let client = whatsapp_client(BTreeMap::from([("c1@s", Vec::new()), ("c2@s", Vec::new())]));
    let deps = deps(
        Fakes {
            chats: Some(Arc::clone(&client)),
            ..Fakes::default()
        },
        &AutoClock::new(BASE_T0),
    );
    let o = FetchOptions {
        allowlists: Some(whatsapp_allowlists()),
        ..options(T0)
    };
    fetch_whatsapp(&db, &o, &deps).await.unwrap();
    let calls = client.calls();
    assert_eq!(calls.len(), 2);
    let window = backfill_seconds(&lock(&db)).unwrap();
    for (_, args) in calls {
        assert_eq!(args["after"].as_f64(), Some((T0 - window).trunc()));
    }
}

#[tokio::test]
async fn an_unreadable_source_is_skipped_not_failed() {
    let db = fixture();
    let deps = deps(Fakes::default(), &AutoClock::new(BASE_T0));
    let o = FetchOptions {
        allowlists: Some(ScoutConfig::default()),
        ..options(T0)
    };
    let out = fetch_source(&db, Source::Whatsapp, o, &deps).await.unwrap();
    let Fetched::Skipped { skipped, source } = out else {
        panic!("expected a skipped source, got {out:?}");
    };
    assert_eq!(source, Source::Whatsapp);
    assert!(skipped.contains("allowlisted"), "{skipped}");
}

fn slack_deps(api: &Arc<FakeSlack>) -> FetchDeps {
    deps(
        Fakes {
            slack: Some(Arc::clone(api)),
            ..Fakes::default()
        },
        &AutoClock::new(BASE_T0),
    )
}

async fn run_slack_on(
    db: &SharedDb,
    api: &Arc<FakeSlack>,
    max_calls: i64,
) -> Result<vigie_scout::batch::Batch, Error> {
    fetch_slack(db, &options(T0), max_calls, &slack_deps(api)).await
}

async fn run_slack(db: &SharedDb, api: &Arc<FakeSlack>) -> vigie_scout::batch::Batch {
    run_slack_on(db, api, SLACK_MAX_CALLS).await.unwrap()
}

/// A Slack index over `items` as the search tool serves it: those at or after the `after` argument, oldest first (newest
/// first for `desc`), a page at a time with the next offset as the cursor. Any other tool is refused.
fn index_of(
    items: Vec<Hit>,
) -> impl Fn(&str, &Map<String, Value>) -> Result<Value, McpFailure> + Send + Sync + 'static {
    move |tool, args| {
        if tool != SLACK_SEARCH {
            return Err(McpFailure::Mcp(format!("no fake answer for {tool}")));
        }
        let after: f64 = args["after"].as_str().unwrap().parse().unwrap();
        let mut ordered: Vec<&Hit> = items
            .iter()
            .filter(|hit| hit.ts.parse::<f64>().unwrap() >= after)
            .collect();
        ordered.sort_by(|a, b| {
            a.ts.parse::<f64>()
                .unwrap()
                .total_cmp(&b.ts.parse().unwrap())
        });
        if args["sort_dir"] == "desc" {
            ordered.reverse();
        }
        let start: usize = args
            .get("cursor")
            .and_then(Value::as_str)
            .map_or(0, |cursor| cursor.parse().unwrap());
        let page: Vec<Hit> = ordered
            .iter()
            .skip(start)
            .take(SEARCH_PAGE)
            .map(|hit| (*hit).clone())
            .collect();
        let next = (start + SEARCH_PAGE < ordered.len()).then(|| (start + SEARCH_PAGE).to_string());
        Ok(search_answer(&page, next.as_deref()))
    }
}

/// One page of `hits`, whatever is asked.
fn one_page(
    hits: Vec<Hit>,
) -> impl Fn(&str, &Map<String, Value>) -> Result<Value, McpFailure> + Send + Sync + 'static {
    move |_tool, _args| Ok(search_answer(&hits, None))
}

fn profile_of(id: &str, name: &str) -> Value {
    json!({"result": format!("User ID: {id}\nUsername: {name}\n")})
}

fn pace_file_of(deps: &FetchDeps) -> Value {
    let dir = deps.env.get("VIGIE_STATE_DIR").unwrap().to_string();
    let text = std::fs::read_to_string(std::path::Path::new(&dir).join("slack-pace.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

const LOGIN_NEEDED: &str = "MCP server slack needs a login: run `vigie mcp-auth login <server>`";

#[tokio::test]
async fn asks_the_search_for_everything_from_the_day_before_the_cursor_oldest_first_bots_included()
{
    let db = fixture();
    ack(
        &lock(&db),
        Source::Slack,
        &[],
        &cursors(&[("all", "1795172000.5")]),
        T0,
    )
    .unwrap();
    let api = FakeSlack::new("U_ME", one_page(vec![]));
    run_slack(&db, &api).await;
    let calls = api.calls();
    assert_eq!(
        calls
            .iter()
            .map(|(tool, _)| tool.as_str())
            .collect::<Vec<_>>(),
        [READ_PROFILE, SLACK_SEARCH],
        "the logged-in user, then one search"
    );
    let args = &calls[1].1;
    assert_eq!(args["filters"], "after:2026-11-19");
    assert_eq!(args["after"], "1795172000");
    assert_eq!(args["sort"], "timestamp");
    assert_eq!(args["sort_dir"], "asc");
    assert_eq!(args["include_bots"], true);
    assert_eq!(args["include_context"], false);
    assert_eq!(args["limit"], 20);
    assert!(!args.contains_key("cursor"));
}

#[tokio::test]
async fn drops_bots_and_pre_cursor_messages_and_pages_through_the_search_by_cursor() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("UME", |_tool, args| {
        Ok(match args.get("cursor").and_then(Value::as_str) {
            None => search_answer(
                &[
                    Hit::new("C1", "999.0", "before the cursor"),
                    Hit::new("C1", "1001.0", "hi"),
                    Hit::new("C1", "1002.0", "an app").bot(),
                ],
                Some("page-2"),
            ),
            Some("page-2") => {
                search_answer(&[Hit::new("C2", "1003.0", "yo").from("UME", "me")], None)
            }
            Some(other) => panic!("an unknown cursor {other}"),
        })
    });
    let out = run_slack(&db, &api).await;
    assert_eq!(out.ids, strings(&["C1:1001.0", "C2:1003.0"]));
    assert_eq!(out.cursors, cursors(&[("all", "1003.0")]));
    assert!(!out.more);
    let from_me: Vec<bool> = out.messages.iter().map(|m| m.from_me).collect();
    assert_eq!(from_me, vec![false, true]);
    let searches = api.args_of(SLACK_SEARCH);
    let sent: Vec<Option<&str>> = searches
        .iter()
        .map(|args| args.get("cursor").and_then(Value::as_str))
        .collect();
    assert_eq!(sent, vec![None, Some("page-2")]);
    assert_eq!(
        api.args_of(READ_PROFILE).len(),
        1,
        "the logged-in user is read once per fetch"
    );
}

#[tokio::test]
async fn reads_the_channel_the_sender_and_the_text_of_a_message() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new(
        "U_ME",
        one_page(vec![
            Hit::new("C1", "1001.0", "first line\nsecond line")
                .named("random")
                .from("U7", "Ann"),
        ]),
    );
    let out = run_slack(&db, &api).await;
    let m = &out.messages[0];
    assert_eq!(
        (m.chat.as_deref(), m.sender.as_deref(), m.text.as_str()),
        (Some("random"), Some("Ann"), "first line\nsecond line")
    );
    assert_eq!(
        m.permalink.as_deref(),
        Some("https://x.slack.com/archives/C1/p1001.0")
    );
}

#[tokio::test]
async fn a_page_of_bots_alone_moves_the_cursor_and_yields_nothing() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new(
        "U_ME",
        one_page(vec![
            Hit::new("C1", "1001.0", "deploy").bot(),
            Hit::new("C1", "1002.0", "deploy").bot(),
        ]),
    );
    let out = run_slack(&db, &api).await;
    assert_eq!(out.ids, Vec::<String>::new());
    assert_eq!(out.cursors, cursors(&[("all", "1002.0")]));
}

#[tokio::test]
async fn the_message_at_the_cursor_is_read_again_and_dropped_as_judged() {
    let db = fixture();
    ack(
        &lock(&db),
        Source::Slack,
        &strings(&["C1:1000.0"]),
        &cursors(&[("all", "1000.0")]),
        T0,
    )
    .unwrap();
    let api = FakeSlack::new(
        "U_ME",
        one_page(vec![
            Hit::new("C1", "1000.0", "judged"),
            Hit::new("C1", "1001.0", "new"),
        ]),
    );
    let out = run_slack(&db, &api).await;
    assert_eq!(out.ids, strings(&["C1:1001.0"]));
}

#[tokio::test]
async fn stops_paging_at_the_limit_and_says_there_is_more() {
    let db = fixture();
    slack_at_1000(&db);
    let hits: Vec<Hit> = (1..=45)
        .map(|i| Hit::new("C1", &format!("{}.0", 1000 + i), "hi"))
        .collect();
    let api = FakeSlack::new("U_ME", index_of(hits));
    let deps = slack_deps(&api);
    let o = FetchOptions {
        limit: Some(5),
        ..options(T0)
    };
    let out = fetch_slack(&db, &o, SLACK_MAX_CALLS, &deps).await.unwrap();
    assert_eq!(out.ids.len(), 5);
    assert_eq!(out.ids[0], "C1:1001.0");
    assert!(out.more);
    assert_eq!(
        api.args_of(SLACK_SEARCH).len(),
        1,
        "one page covers the limit"
    );
}

fn mention(kind: &'static str, id: &str, is_me: bool, name: &str) -> Mention {
    Mention {
        kind,
        id: id.to_owned(),
        is_me,
        name: Some(name.to_owned()),
    }
}

#[tokio::test]
async fn names_mentions_from_the_text_looks_up_a_bare_one_once_and_never_puts_the_user_in_a_group()
{
    let db = fixture();
    slack_at_1000(&db);
    let hits = vec![
        Hit::new("C2", "1795280042.998359", "cc <@U4>"),
        Hit::new("C1", "1001.0", "<@UME|alex> and <!subteam^S1|@team>"),
        Hit::new(
            "C1",
            "1002.0",
            "<!subteam^S2|@others> twice <!subteam^S2|@others> and <@U4>",
        ),
    ];
    let api = FakeSlack::new("UME", move |tool, args| match tool {
        SLACK_SEARCH => Ok(search_answer(&hits, None)),
        READ_PROFILE => {
            assert_eq!(args["user_id"], "U4");
            Ok(profile_of("U4", "ann"))
        }
        other => Err(McpFailure::Mcp(format!("no fake answer for {other}"))),
    });
    let out = run_slack(&db, &api).await;
    let got: Vec<(String, Option<Vec<Mention>>, Option<bool>)> = out
        .messages
        .iter()
        .map(|m| (m.id.clone(), m.mentions.clone(), m.mentions_me))
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "C1:1001.0".to_owned(),
                Some(vec![
                    mention("user", "UME", true, "alex"),
                    mention("group", "S1", false, "team"),
                ]),
                Some(true),
            ),
            (
                "C1:1002.0".to_owned(),
                Some(vec![
                    mention("group", "S2", false, "others"),
                    mention("user", "U4", false, "ann"),
                ]),
                Some(false),
            ),
            (
                "C2:1795280042.998359".to_owned(),
                Some(vec![mention("user", "U4", false, "ann")]),
                Some(false),
            ),
        ]
    );
    let looked_up: Vec<String> = api
        .args_of(READ_PROFILE)
        .iter()
        .filter_map(|args| {
            args.get("user_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(
        looked_up,
        ["U4"],
        "a bare id costs one lookup however often it recurs"
    );
}

#[tokio::test]
async fn a_group_mention_never_says_the_user_is_in_the_group() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new(
        "UME",
        one_page(vec![Hit::new(
            "C1",
            "1001.0",
            "<!subteam^S1|@team> standup",
        )]),
    );
    let out = run_slack(&db, &api).await;
    assert_eq!(out.messages[0].mentions_me, Some(false));
    assert_eq!(
        out.messages[0].mentions,
        Some(vec![mention("group", "S1", false, "team")])
    );
}

#[tokio::test]
async fn a_refused_profile_lookup_costs_the_name_not_the_message() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("UME", |tool, args| match tool {
        SLACK_SEARCH => Ok(search_answer(&[Hit::new("C1", "1001.0", "cc <@U4>")], None)),
        READ_PROFILE if args.contains_key("user_id") => {
            Err(McpFailure::Mcp("user_not_found".to_owned()))
        }
        other => Err(McpFailure::Mcp(format!("no fake answer for {other}"))),
    });
    let out = run_slack(&db, &api).await;
    assert_eq!(out.ids, strings(&["C1:1001.0"]));
    assert_eq!(
        out.messages[0].mentions,
        Some(vec![Mention {
            kind: "user",
            id: "U4".to_owned(),
            is_me: false,
            name: None,
        }])
    );
}

fn thread_of(replies: usize) -> Value {
    let mut messages = vec![("1000.5", "U2", "Ann", "the root")];
    messages.extend(std::iter::repeat_n(
        ("1000.9", "U3", "Bob", "a reply"),
        replies,
    ));
    thread_answer(&messages)
}

#[tokio::test]
async fn counts_replies_from_a_parents_own_result_and_one_thread_read_per_thread_for_a_reply() {
    let db = fixture();
    slack_at_1000(&db);
    let hits = vec![
        Hit::new("C1", "1001.0", "a parent").replies(3),
        Hit::new("C1", "1002.0", "reply in a thread").in_thread("1000.5"),
        Hit::new("C1", "1003.0", "another reply there").in_thread("1000.5"),
        Hit::new("C1", "1004.0", "top level"),
        Hit::new("C1", "1005.0", "reply to a lone message").in_thread("900.0"),
    ];
    let api = FakeSlack::new("UME", move |tool, args| match tool {
        SLACK_SEARCH => Ok(search_answer(&hits, None)),
        READ_THREAD => Ok(match args["message_ts"].as_str().unwrap() {
            "1000.5" => thread_of(4),
            _ => thread_of(0),
        }),
        other => Err(McpFailure::Mcp(format!("no fake answer for {other}"))),
    });
    let out = run_slack(&db, &api).await;
    let replies: Vec<Option<i64>> = out.messages.iter().map(|m| m.replies).collect();
    assert_eq!(replies, vec![Some(3), Some(4), Some(4), Some(0), Some(0)]);
    let asked: Vec<(String, String, Value)> = api
        .args_of(READ_THREAD)
        .iter()
        .map(|args| {
            (
                args["channel_id"].as_str().unwrap().to_owned(),
                args["message_ts"].as_str().unwrap().to_owned(),
                args["limit"].clone(),
            )
        })
        .collect();
    assert_eq!(
        asked,
        vec![
            ("C1".to_owned(), "1000.5".to_owned(), json!(1)),
            ("C1".to_owned(), "900.0".to_owned(), json!(1)),
        ]
    );
}

#[tokio::test]
async fn reads_at_most_twenty_threads_for_reply_counts() {
    let db = fixture();
    slack_at_1000(&db);
    let hits: Vec<Hit> = (1..=25)
        .map(|i| {
            Hit::new("C1", &format!("{}.0", 1000 + i), "a reply")
                .in_thread(&format!("{}.5", 500 + i))
        })
        .collect();
    let api = FakeSlack::new("UME", {
        let index = index_of(hits);
        move |tool, args| match tool {
            READ_THREAD => Ok(thread_of(2)),
            _ => index(tool, args),
        }
    });
    let out = run_slack(&db, &api).await;
    assert_eq!(out.messages.len(), 25);
    assert_eq!(api.args_of(READ_THREAD).len(), 20);
    let counted = out.messages.iter().filter(|m| m.replies == Some(2)).count();
    assert_eq!(counted, 20, "the five past the bound keep no count");
}

#[tokio::test]
async fn a_refused_thread_read_costs_the_reply_count_not_the_message() {
    let db = fixture();
    slack_at_1000(&db);
    let hits = vec![Hit::new("C1", "1001.0", "a reply").in_thread("1000.5")];
    let api = FakeSlack::new("UME", move |tool, _args| match tool {
        SLACK_SEARCH => Ok(search_answer(&hits, None)),
        _ => Err(McpFailure::Mcp("thread_not_found".to_owned())),
    });
    let out = run_slack(&db, &api).await;
    assert_eq!(out.ids, strings(&["C1:1001.0"]));
    assert_eq!(out.messages[0].replies, None);
}

#[tokio::test]
async fn a_spent_budget_after_the_search_costs_the_reply_count_not_the_message() {
    let db = fixture();
    slack_at_1000(&db);
    let hits = vec![Hit::new("C1", "1001.0", "a reply").in_thread("1000.5")];
    let api = FakeSlack::new("UME", move |tool, _args| match tool {
        SLACK_SEARCH => Ok(search_answer(&hits, None)),
        other => Err(McpFailure::Mcp(format!("no fake answer for {other}"))),
    });
    // The profile and the search spend the two calls; the thread read is refused by the budget, not sent.
    let out = run_slack_on(&db, &api, 2).await.unwrap();
    assert_eq!(out.ids, strings(&["C1:1001.0"]));
    assert_eq!(out.messages[0].replies, None);
    assert_eq!(api.args_of(READ_THREAD), Vec::new());
}

#[tokio::test]
async fn a_spent_budget_mid_fetch_keeps_what_was_read() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("U", |_tool, args| {
        assert!(
            !args.contains_key("cursor"),
            "the second page is never sent"
        );
        Ok(search_answer(
            &[Hit::new("C1", "1001.0", "hi")],
            Some("page-2"),
        ))
    });
    let out = run_slack_on(&db, &api, 2).await.unwrap();
    assert_eq!(out.ids, strings(&["C1:1001.0"]));
    assert_eq!(out.cursors, cursors(&[("all", "1001.0")]));
    assert!(!out.more);
    assert_eq!(
        out.capped.as_deref(),
        Some("slack: 2 calls this scan, the rest waits for the next scan")
    );
}

#[tokio::test]
async fn a_budget_spent_before_any_page_is_read_skips_the_source_with_the_capped_text() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("U", one_page(vec![Hit::new("C1", "1001.0", "hi")]));
    let err = run_slack_on(&db, &api, 1).await.unwrap_err();
    assert!(is_slack_capped(&err), "{err:?}");
    assert_eq!(err.message(), CAPPED);
    assert_eq!(api.args_of(SLACK_SEARCH), Vec::new());
}

#[tokio::test]
async fn counts_each_call_against_the_scan_in_the_pace_file_and_restarts_the_count_for_a_new_scan()
{
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("U_ME", one_page(vec![Hit::new("C1", "1001.0", "hi")]));
    let deps = slack_deps(&api);
    db_scan_started(&db, 5000.0);
    fetch_slack(&db, &options(T0), SLACK_MAX_CALLS, &deps)
        .await
        .unwrap();
    let pace = pace_file_of(&deps);
    assert_eq!(
        (pace["scan"].as_str(), pace["calls"].as_i64()),
        (Some("5000.0"), Some(2))
    );
    fetch_slack(&db, &options(T0), SLACK_MAX_CALLS, &deps)
        .await
        .unwrap();
    assert_eq!(
        pace_file_of(&deps)["calls"],
        4,
        "the same scan keeps counting"
    );
    db_scan_started(&db, 6000.0);
    fetch_slack(&db, &options(T0), SLACK_MAX_CALLS, &deps)
        .await
        .unwrap();
    let pace = pace_file_of(&deps);
    assert_eq!(
        (pace["scan"].as_str(), pace["calls"].as_i64()),
        (Some("6000.0"), Some(2))
    );
}

fn db_scan_started(db: &SharedDb, at: f64) {
    lock(db)
        .conn()
        .execute(
            "UPDATE scout_scans SET scan_start_ts=?1 WHERE source='slack'",
            [at],
        )
        .unwrap();
}

#[tokio::test]
async fn a_server_that_needs_a_login_skips_slack_with_the_login_command() {
    let db = fixture();
    slack_at_1000(&db);
    let deps = deps(
        Fakes {
            slack_open: Some(McpFailure::Mcp(LOGIN_NEEDED.to_owned())),
            ..Fakes::default()
        },
        &AutoClock::new(BASE_T0),
    );
    let out = fetch_source(&db, Source::Slack, options(T0), &deps)
        .await
        .unwrap();
    assert_eq!(
        out,
        Fetched::Skipped {
            skipped: format!("slack: {LOGIN_NEEDED}"),
            source: Source::Slack,
        }
    );
}

#[tokio::test]
async fn a_login_that_lapses_mid_scan_skips_slack_too() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("U", |_tool, _args| {
        Err(McpFailure::Mcp(LOGIN_NEEDED.to_owned()))
    });
    let out = fetch_source(&db, Source::Slack, options(T0), &slack_deps(&api))
        .await
        .unwrap();
    let Fetched::Skipped { skipped, .. } = out else {
        panic!("expected a skipped source, got {out:?}");
    };
    assert!(skipped.contains("vigie mcp-auth login"), "{skipped}");
}

#[tokio::test]
async fn a_rate_limited_search_skips_slack_until_the_next_scan() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("U", |_tool, _args| {
        Err(McpFailure::Mcp(
            "HTTP Error 429: Too Many Requests".to_owned(),
        ))
    });
    let out = fetch_source(&db, Source::Slack, options(T0), &slack_deps(&api))
        .await
        .unwrap();
    let Fetched::Skipped { skipped, source } = out else {
        panic!("expected a skipped source, got {out:?}");
    };
    assert_eq!(source, Source::Slack);
    assert!(skipped.starts_with("slack: rate limited, "), "{skipped}");
    assert_eq!(
        api.args_of(SLACK_SEARCH).len(),
        1,
        "no retry within the scan"
    );
}

#[tokio::test]
async fn an_unreachable_server_is_unavailable_and_a_refused_tool_fails_naming_the_tool() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("U", |_tool, _args| {
        Err(McpFailure::Unreachable("connection refused".to_owned()))
    });
    let err = run_slack_on(&db, &api, SLACK_MAX_CALLS).await.unwrap_err();
    assert!(matches!(err, Error::Unavailable(_)), "{err:?}");

    let api = FakeSlack::new("U", |_tool, _args| {
        Err(McpFailure::Mcp("invalid_auth".to_owned()))
    });
    let err = run_slack_on(&db, &api, SLACK_MAX_CALLS).await.unwrap_err();
    assert_eq!(
        err.message(),
        "slack_search_public_and_private: invalid_auth"
    );
}

#[tokio::test]
async fn a_server_not_in_the_config_skips_slack() {
    let db = fixture();
    let deps = deps(Fakes::default(), &AutoClock::new(BASE_T0));
    let out = fetch_source(&db, Source::Slack, options(T0), &deps)
        .await
        .unwrap();
    let Fetched::Skipped { skipped, .. } = out else {
        panic!("expected a skipped source, got {out:?}");
    };
    assert!(skipped.starts_with("slack: "), "{skipped}");
}

// ── Gmail over the Google MCP server ───────────────────────────────────────────────────────────────────────────────

/// The id Gmail gives a message received at `secs`: its epoch milliseconds above the low 20 bits, `n` below.
fn gmail_id(secs: u64, n: u64) -> String {
    format!("{:016x}", ((secs * 1000) << 20) | n)
}

/// `search_gmail_messages`'s answer: `ids` newest first, and the next page's token.
fn search_text(query: &str, ids: &[String], next: Option<&str>) -> Value {
    if ids.is_empty() {
        return json!(format!("No messages found for query: '{query}'"));
    }
    let mut listed = String::new();
    for (at, id) in ids.iter().enumerate() {
        write!(
            listed,
            "  {}. Message ID: {id}\n     Web Link: https://mail.google.com/mail/u/0/#all/{id}\n     \
             Thread ID: t{id}\n     Thread Link: https://mail.google.com/mail/u/0/#all/t{id}\n\n",
            at + 1
        )
        .unwrap();
    }
    let more = next.map_or_else(String::new, |next| {
        format!(
            "\n📄 PAGINATION: To get the next page, call search_gmail_messages again with page_token='{next}'"
        )
    });
    json!(format!(
        "Found {} messages matching '{query}':\n\n📧 MESSAGES:\n{listed}💡 USAGE:\n  • Pass the Message IDs **as a \
         list** to get_gmail_messages_content_batch()\n{more}",
        ids.len()
    ))
}

/// `get_gmail_messages_content_batch`'s answer: a block per id asked, `(subject, body)` from `mails`; one it does not
/// hold is a message the server could not read.
fn read_text(ids: &[String], mails: &BTreeMap<String, (&str, &str)>) -> Value {
    let blocks: Vec<String> = ids
        .iter()
        .map(|id| match mails.get(id) {
            Some((subject, body)) => format!(
                "Message ID: {id}\nSubject: {subject}\nFrom: Ann <ann@x.fr>\nDate: Fri, 20 Nov 2026 11:00:00 +0000\n\
                 To: me@x.fr\nCc: [not present in Gmail response]\nWeb Link: https://mail.google.com/mail/u/0/#all/{id}\n\n\
                 --- BODY ---\n{body}\n"
            ),
            None => format!("⚠️ Message {id}: <HttpError 429 \"Too many concurrent requests\">\n"),
        })
        .collect();
    json!(format!(
        "Retrieved {} messages:\n\n{}",
        ids.len(),
        blocks.join("\n---\n\n")
    ))
}

/// A Google server: the inbox search's pages by token (none: the first) as `(token, ids, next)`, `sent` for the
/// `in:sent` search, and the mails a read returns.
fn google(
    pages: Vec<(Option<&'static str>, Vec<String>, Option<&'static str>)>,
    sent: Vec<String>,
    mails: BTreeMap<String, (&'static str, &'static str)>,
) -> Arc<FakeChats> {
    chats(move |tool, args| {
        let text = |name: &str| args.get(name).and_then(Value::as_str);
        let answer = if tool == SEARCH {
            let query = text("query").unwrap();
            if query.ends_with(" in:sent") {
                search_text(query, &sent, None)
            } else {
                let (_, ids, next) = pages
                    .iter()
                    .find(|(token, ..)| *token == text("page_token"))
                    .unwrap();
                search_text(query, ids, *next)
            }
        } else {
            assert_eq!(tool, READ);
            let ids: Vec<String> = args["message_ids"]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| id.as_str().unwrap().to_owned())
                .collect();
            read_text(&ids, &mails)
        };
        vec![answer]
    })
}

#[tokio::test]
async fn gmail_reads_oldest_first_honours_the_limit_and_marks_what_user_sent() {
    let db = fixture();
    let base = 1_795_172_000;
    let ids: Vec<String> = (0..3).map(|n| gmail_id(base + n * 100, n)).collect();
    let newest_first: Vec<String> = ids.iter().rev().cloned().collect();
    let server = google(
        vec![(None, newest_first, None)],
        vec![ids[1].clone()],
        BTreeMap::from([
            (ids[0].clone(), ("s0", "body 0")),
            (
                ids[1].clone(),
                ("(no subject)", "[No readable content found]"),
            ),
            (ids[2].clone(), ("s2", "body 2")),
        ]),
    );
    let deps = deps(
        Fakes {
            chats: Some(Arc::clone(&server)),
            ..Fakes::default()
        },
        &AutoClock::new(BASE_T0),
    );
    let o = FetchOptions {
        limit: Some(2),
        ..options(T0)
    };
    let out = fetch_gmail(&db, "perso", &o, &deps).await.unwrap();
    assert_eq!(server.servers(), ["google-perso"]);
    assert_eq!(out.source, Source::GmailPerso);
    assert_eq!(out.ids, ids[..2]);
    assert!(out.more);
    assert_eq!(out.cursors, cursors(&[("all", "1795172100.0")]));
    let first = &out.messages[0];
    assert_eq!(
        (
            first.text.as_str(),
            first.chat.as_deref(),
            first.sender.as_deref()
        ),
        ("body 0", Some("s0"), Some("Ann <ann@x.fr>"))
    );
    assert_eq!(first.epoch, 1_795_172_000.0);
    assert_eq!(
        first.permalink.as_deref(),
        Some(format!("https://mail.google.com/mail/u/0/#all/{}", ids[0]).as_str())
    );
    assert!(!first.from_me);
    let second = &out.messages[1];
    assert!(second.from_me);
    assert_eq!((second.text.as_str(), second.chat.as_deref()), ("", None));

    let calls = server.calls();
    let window = backfill_seconds(&lock(&db)).unwrap();
    let after = format!("after:{}", (T0 - window).trunc());
    assert_eq!(
        calls[0],
        (
            SEARCH.to_owned(),
            json!({"query": format!("{after} -category:promotions -category:social"), "page_size": PAGE_SIZE})
                .as_object()
                .unwrap()
                .clone()
        )
    );
    // The sent window ends past the newest message read: the sent list never pages through mail not read yet.
    assert_eq!(
        calls[1].1["query"],
        json!(format!("{after} before:1795172201 in:sent"))
    );
    assert_eq!(
        calls[2].1,
        *json!({"message_ids": ids, "format": "full", "body_format": "text"})
            .as_object()
            .unwrap()
    );
}

#[tokio::test]
async fn imessage_asks_from_the_cursor_and_keeps_each_chats_newest() {
    let db = fixture();
    let client = chats(|_tool, _args| {
        vec![
            json!({"created_at": "2026-11-20T11:30:00Z", "guid": "g1", "is_from_me": false, "text": "hi"}),
            json!("not a message"),
        ]
    });
    let deps = deps(
        Fakes {
            chats: Some(client),
            ..Fakes::default()
        },
        &AutoClock::new(BASE_T0),
    );
    let o = FetchOptions {
        allowlists: Some(ScoutConfig {
            imessage: Some(allowlist(&[("7", "Ann")])),
            ..ScoutConfig::default()
        }),
        ..options(T0)
    };
    let out = fetch_imessage(&db, &o, &deps).await.unwrap();
    assert_eq!(out.ids, strings(&["g1"]));
    assert!(!out.messages[0].from_me);
    // `Date.parse("2026-11-20T11:30:00Z") / 1000`: half an hour after T0.
    assert_eq!(out.cursors["7"], "1795174200.0");
}

/// No iMessage chat listed: every chat whose last message came after its cursor is read, a quiet one never asked.
#[tokio::test]
async fn imessage_with_none_listed_reads_every_chat_active_since_its_cursor() {
    let db = fixture();
    let client = chats(|tool, args| {
        if tool == "imessage_list_chats" {
            return vec![json!([
                {"id": 7, "display_name": "Ann", "last_message_at": "2026-11-20T11:30:00Z"},
                {"id": 8, "display_name": "Old", "last_message_at": "2020-01-01T00:00:00Z"},
            ])];
        }
        assert_eq!(args["chat_id"], json!(7));
        vec![
            json!({"created_at": "2026-11-20T11:30:00Z", "guid": "g1", "is_from_me": false, "text": "hi"}),
        ]
    });
    let deps = deps(
        Fakes {
            chats: Some(Arc::clone(&client)),
            ..Fakes::default()
        },
        &AutoClock::new(BASE_T0),
    );
    let o = FetchOptions {
        allowlists: Some(ScoutConfig::default()),
        ..options(T0)
    };
    let out = fetch_imessage(&db, &o, &deps).await.unwrap();
    assert_eq!(out.ids, strings(&["g1"]));
    assert_eq!(out.messages[0].chat.as_deref(), Some("Ann"));
    assert_eq!(out.cursors.keys().collect::<Vec<_>>(), ["7"]);
    assert_eq!(client.calls().len(), 2);
}

/// More messages than one call holds arrived after the cursor: every one is read, and the cursor is the newest.
#[tokio::test]
async fn imessage_pages_back_through_a_chat_with_more_than_one_calls_worth_since_the_cursor() {
    const ROWS: usize = 1001;
    let db = fixture();
    let client = chats(|_tool, args| {
        let bound = |name: &str| {
            args.get(name)
                .and_then(Value::as_str)
                .map(|at| vigie_core::iso::parse_ts(at).unwrap())
        };
        let (start, end) = (bound("start").unwrap(), bound("end"));
        let limit = usize::try_from(args["limit"].as_u64().unwrap()).unwrap();
        (0..ROWS)
            .rev()
            .map(|i| (T0 + 60.0 + f64::from(u32::try_from(i).unwrap()), i))
            .filter(|(at, _)| *at >= start && end.is_none_or(|end| *at <= end))
            .take(limit)
            .map(|(at, i)| json!({"created_at": utc_iso(at), "guid": format!("g{i}"), "is_from_me": false, "text": "hi"}))
            .collect()
    });
    let deps = deps(
        Fakes {
            chats: Some(client),
            ..Fakes::default()
        },
        &AutoClock::new(BASE_T0),
    );
    let o = FetchOptions {
        allowlists: Some(ScoutConfig {
            imessage: Some(allowlist(&[("7", "Ann")])),
            ..ScoutConfig::default()
        }),
        ..options(T0)
    };
    let out = fetch_imessage(&db, &o, &deps).await.unwrap();
    let mut ids = out.ids.clone();
    ids.sort();
    let mut every: Vec<String> = (0..ROWS).map(|i| format!("g{i}")).collect();
    every.sort();
    assert_eq!(ids, every);
    assert_eq!(out.cursors["7"], cursor_of(T0 + 60.0 + 1000.0));
}

/// `whatsapp_messages_list` pages until it names no next page: each call carries the cursor the last one gave.
#[tokio::test]
async fn whatsapp_reads_every_page_a_chat_has_and_a_ts_may_be_a_string() {
    let db = fixture();
    let client = chats(
        |_tool, args| match args.get("cursor").and_then(Value::as_str) {
            None => vec![json!({"items": [
            {"from_me": false, "id": "a0", "text": "x", "ts": 1000},
            {"from_me": false, "id": "a1", "text": "x", "ts": "1001"}
        ], "next_cursor": "p2"})],
            Some("p2") => vec![json!({"items": [
            {"from_me": false, "id": "a2", "text": "x", "ts": 1002}
        ], "next_cursor": ""})],
            Some(_) => Vec::new(),
        },
    );
    let deps = deps(
        Fakes {
            chats: Some(Arc::clone(&client)),
            ..Fakes::default()
        },
        &AutoClock::new(BASE_T0),
    );
    let o = FetchOptions {
        allowlists: Some(ScoutConfig {
            whatsapp: Some(allowlist(&[("c1@s", "Ann")])),
            ..ScoutConfig::default()
        }),
        ..options(2000.0)
    };
    let out = fetch_whatsapp(&db, &o, &deps).await.unwrap();
    assert_eq!(out.ids, strings(&["a0", "a1", "a2"]));
    assert_eq!(out.cursors["c1@s"], "1002.0");
    let cursors: Vec<Option<String>> = client
        .calls()
        .iter()
        .map(|(_, args)| {
            args.get("cursor")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(cursors, [None, Some("p2".to_owned())]);
}

#[tokio::test]
async fn a_two_page_fetch_pauses_between_pages_and_returns_both() {
    let db = base_db();
    let clock = AutoClock::new(BASE_T0);
    let id = |n| gmail_id(1_799_990_000 + n * 10, n);
    let server = google(
        vec![
            (None, vec![id(2), id(1)], Some("p2")),
            (Some("p2"), vec![id(0)], None),
        ],
        Vec::new(),
        (0..3).map(|n| (id(n), ("s", "hello"))).collect(),
    );
    let deps = deps(
        Fakes {
            chats: Some(Arc::clone(&server)),
            ..Fakes::default()
        },
        &clock,
    );
    let out = fetch_gmail(&db, "work", &options(BASE_T0), &deps)
        .await
        .unwrap();
    assert_eq!(server.servers(), ["google-workspace"]);
    let got: Vec<&str> = out.messages.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(got, [id(0), id(1), id(2)]);
    let calls = server.calls();
    assert_eq!(calls[0].1.get("page_token"), None);
    assert_eq!(calls[1].1["page_token"], json!("p2"));
    assert_eq!(clock.sleeps_ms(), vec![PAGE_PAUSE.as_millis()]);
}

#[tokio::test]
async fn a_failed_fetch_moves_no_cursor() {
    let db = base_db();
    lock(&db)
        .conn()
        .execute(
            "INSERT INTO scout_cursors (source, scope, cursor, updated_ts) VALUES (?,?,?,?)",
            rusqlite::params!["gmail-work", "all", "1795300000.0", BASE_T0],
        )
        .unwrap();
    let id = gmail_id(1_795_400_000, 0);
    let server = google(
        vec![(None, vec![id.clone()], None)],
        Vec::new(),
        BTreeMap::new(),
    );
    let deps = deps(
        Fakes {
            chats: Some(server),
            ..Fakes::default()
        },
        &AutoClock::new(BASE_T0),
    );
    let e = fetch_gmail(&db, "work", &options(BASE_T0), &deps)
        .await
        .unwrap_err();
    assert_eq!(
        e,
        Error::internal(format!(
            "{READ}: ⚠️ Message {id}: <HttpError 429 \"Too many concurrent requests\">"
        ))
    );
    let cursor: String = lock(&db)
        .conn()
        .query_row(
            "SELECT cursor FROM scout_cursors WHERE source=?",
            ["gmail-work"],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cursor, "1795300000.0");
}

#[tokio::test]
async fn an_unreachable_google_server_skips_the_gmail_source() {
    let db = base_db();
    let deps = deps(Fakes::default(), &AutoClock::new(BASE_T0));
    let out = fetch_source(&db, Source::GmailPerso, options(BASE_T0), &deps)
        .await
        .unwrap();
    assert_eq!(
        out,
        Fetched::Skipped {
            skipped: "gmail-perso: no fake google-perso".to_owned(),
            source: Source::GmailPerso
        }
    );
}

#[tokio::test]
async fn an_unreachable_chat_server_skips_its_source() {
    let db = base_db();
    let deps = deps(Fakes::default(), &AutoClock::new(BASE_T0));
    for (source, allowlists) in [
        (Source::Whatsapp, whatsapp_allowlists()),
        (Source::Imessage, ScoutConfig::default()),
    ] {
        let o = FetchOptions {
            allowlists: Some(allowlists),
            ..options(BASE_T0)
        };
        let out = fetch_source(&db, source, o, &deps).await.unwrap();
        assert_eq!(
            out,
            Fetched::Skipped {
                skipped: format!("{source}: no fake {source}"),
                source
            }
        );
    }
}

/// The transcript is read only when there is no text: a text beside a transcript of another type still reads.
#[tokio::test]
async fn a_whatsapp_transcript_stands_in_only_for_a_missing_text() {
    let db = fixture();
    let client = chats(|_tool, _args| {
        vec![json!({"items": [
            {"from_me": false, "id": "a0", "text": "typed", "transcript": 5, "ts": 1000},
            {"from_me": false, "id": "a1", "transcript": "spoken", "ts": 1001}
        ], "next_cursor": null})]
    });
    let deps = deps(
        Fakes {
            chats: Some(client),
            ..Fakes::default()
        },
        &AutoClock::new(BASE_T0),
    );
    let o = FetchOptions {
        allowlists: Some(ScoutConfig {
            whatsapp: Some(allowlist(&[("c1@s", "Ann")])),
            ..ScoutConfig::default()
        }),
        ..options(2000.0)
    };
    let out = fetch_whatsapp(&db, &o, &deps).await.unwrap();
    let texts: Vec<&str> = out.messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["typed", "spoken"]);
}

// ── Rust-only: the probe before a scan ─────────────────────────────────────────────────────────────────────────────

async fn probe_slack(db: &SharedDb, api: &Arc<FakeSlack>) -> Probe {
    probe(db, "slack", T0, &slack_deps(api)).await.unwrap()
}

fn nothing_new() -> Probe {
    Probe {
        news: false,
        why: "nothing new".to_owned(),
    }
}

fn unjudged() -> Probe {
    Probe {
        news: true,
        why: "unjudged messages".to_owned(),
    }
}

#[tokio::test]
async fn the_probe_finds_news_in_one_unjudged_message() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("U_ME", one_page(vec![Hit::new("C1", "1001.0", "hi")]));
    assert_eq!(probe_slack(&db, &api).await, unjudged());
}

#[tokio::test]
async fn the_probe_finds_nothing_new_in_an_empty_fetch() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("U_ME", one_page(vec![]));
    assert_eq!(probe_slack(&db, &api).await, nothing_new());
}

#[tokio::test]
async fn the_probe_asks_for_the_newest_page_alone_without_reading_the_profile() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("U_ME", one_page(vec![]));
    probe_slack(&db, &api).await;
    let calls = api.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let (tool, args) = &calls[0];
    assert_eq!(tool, SLACK_SEARCH);
    assert_eq!(args["sort_dir"], "desc");
    assert_eq!(args["limit"], 20);
    assert_eq!(args["include_context"], false);
    assert!(!args.contains_key("cursor"));
}

#[tokio::test]
async fn the_probe_counts_its_one_call_against_a_pace_identity_of_its_own() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("U_ME", one_page(vec![]));
    let deps = slack_deps(&api);
    probe(&db, "slack", T0, &deps).await.unwrap();
    let pace = pace_file_of(&deps);
    assert_eq!(
        (pace["scan"].as_str(), pace["calls"].as_i64()),
        (Some("probe 1795172400.0"), Some(1))
    );
}

#[tokio::test]
async fn the_probe_of_a_skipped_source_has_no_news_and_says_why() {
    let db = fixture();
    let deps = deps(Fakes::default(), &AutoClock::new(BASE_T0));
    let got = probe(&db, "whatsapp", T0, &deps).await.unwrap();
    assert!(!got.news);
    assert!(got.why.starts_with("skipped: "), "{}", got.why);
}

#[tokio::test]
async fn the_probe_of_a_server_that_needs_a_login_has_no_news_and_names_the_login() {
    let db = fixture();
    slack_at_1000(&db);
    let deps = deps(
        Fakes {
            slack_open: Some(McpFailure::Mcp(LOGIN_NEEDED.to_owned())),
            ..Fakes::default()
        },
        &AutoClock::new(BASE_T0),
    );
    let got = probe(&db, "slack", T0, &deps).await.unwrap();
    assert_eq!(
        got,
        Probe {
            news: false,
            why: format!("skipped: slack: {LOGIN_NEEDED}"),
        }
    );
}

#[tokio::test]
async fn the_probe_of_a_rate_limited_search_has_no_news_and_says_so() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("U_ME", |_tool, _args| {
        Err(McpFailure::Mcp("ratelimited".to_owned()))
    });
    let got = probe_slack(&db, &api).await;
    assert!(!got.news);
    assert!(
        got.why.starts_with("skipped: slack: rate limited"),
        "{}",
        got.why
    );
}

#[tokio::test]
async fn the_probe_of_a_refused_search_fails() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("U_ME", |_tool, _args| {
        Err(McpFailure::Mcp("invalid_auth".to_owned()))
    });
    let err = probe(&db, "slack", T0, &slack_deps(&api))
        .await
        .unwrap_err();
    assert_eq!(
        err.message(),
        "slack_search_public_and_private: invalid_auth"
    );
}

/// A budget already spent is not an empty source: a probe that could look must start the scan, never gate it, or
/// the scan that resets the budget never runs.
#[tokio::test]
async fn a_probe_refused_by_a_spent_budget_still_starts_the_scan() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("U_ME", one_page(vec![]));
    let deps = slack_deps(&api);
    let dir = deps.env.get("VIGIE_STATE_DIR").unwrap().to_string();
    std::fs::write(
        std::path::Path::new(&dir).join("slack-pace.json"),
        r#"{"calls":3,"scan":"probe 1795172400.0"}"#,
    )
    .unwrap();
    let got = probe(&db, "slack", T0, &deps).await.unwrap();
    assert!(got.news, "{got:?}");
    assert!(
        got.why
            .contains("slack: 3 calls this scan, the rest waits for the next scan"),
        "{}",
        got.why
    );
    assert_eq!(api.calls(), Vec::new());
}

/// A fetch pages forward from the day before the cursor; on a busy day the pages a probe can afford hold only messages
/// already judged. The probe asks for the newest page instead, so a message past the cursor is news however many judged
/// ones come before it.
#[tokio::test]
async fn the_probe_finds_news_past_more_judged_pages_than_it_can_read() {
    let db = fixture();
    ack(
        &lock(&db),
        Source::Slack,
        &strings(&["C1:1000.0"]),
        &cursors(&[("all", "1000.0")]),
        T0,
    )
    .unwrap();
    let mut hits: Vec<Hit> = (0..60)
        .map(|i| Hit::new("C1", &format!("{}.0", 940 + i), "judged"))
        .collect();
    hits.push(Hit::new("C1", "1005.0", "new"));
    let api = FakeSlack::new("U_ME", index_of(hits));
    assert_eq!(probe_slack(&db, &api).await, unjudged());
}

/// Bots past the cursor fill the newest page: news, as the probe cannot see past them. The scan that reads them drops
/// every one, yet its cursor moves past them, so the next probe has nothing new rather than firing scans for ever.
#[tokio::test]
async fn bots_past_the_cursor_are_read_once_then_nothing_new() {
    let db = fixture();
    slack_at_1000(&db);
    let bots: Vec<Hit> = (1..=100)
        .map(|i| Hit::new("C1", &format!("{}.0", 1000 + i), "deploy").bot())
        .collect();
    let api = FakeSlack::new("U_ME", index_of(bots));
    assert!(probe_slack(&db, &api).await.news);
    let read = run_slack(&db, &api).await;
    assert_eq!(read.ids, Vec::<String>::new());
    ack(&lock(&db), Source::Slack, &read.ids, &read.cursors, T0).unwrap();
    assert_eq!(probe_slack(&db, &api).await, nothing_new());
}

#[tokio::test]
async fn a_full_page_all_newer_than_the_cursor_is_news_even_when_none_can_be_judged() {
    let db = fixture();
    slack_at_1000(&db);
    let page = |oldest: &str| -> Vec<Hit> {
        let mut hits: Vec<Hit> = (1..SEARCH_PAGE)
            .map(|i| Hit::new("C1", &format!("{}.0", 1000 + i), "deploy").bot())
            .collect();
        hits.push(Hit::new("C1", oldest, "deploy").bot());
        hits
    };
    let api = FakeSlack::new("U_ME", one_page(page("1100.0")));
    assert!(
        probe_slack(&db, &api).await.news,
        "20 bots, all past the cursor"
    );
    let api = FakeSlack::new("U_ME", one_page(page("1000.0")));
    assert_eq!(
        probe_slack(&db, &api).await,
        nothing_new(),
        "the page reaches the cursor: nothing past it was left out"
    );
    let api = FakeSlack::new("U_ME", one_page(page("1100.0")[..SEARCH_PAGE - 1].to_vec()));
    assert_eq!(
        probe_slack(&db, &api).await,
        nothing_new(),
        "19 bots do not fill a page"
    );
}

// ── Rust-only: a reset chat channel ────────────────────────────────────────────────────────────────────────────────

/// `todo reset --channels whatsapp --since …` on a channel never scanned: each chat's first fetch starts at `since`,
/// not a month back.
#[tokio::test]
async fn a_reset_chat_channel_with_no_cursor_resumes_each_chat_from_since() {
    let disk = disk_db();
    let file = disk.db;
    let since = T0 - 3.0 * 86_400.0;
    let plan = ResetPlan {
        since,
        channels: vec!["whatsapp".to_owned()],
    };
    reset_todos(&file, &plan, T0, true).unwrap();
    let db = Arc::new(Mutex::new(file));
    let client = whatsapp_client(BTreeMap::from([("c1@s", Vec::new()), ("c2@s", Vec::new())]));
    let deps = deps(
        Fakes {
            chats: Some(Arc::clone(&client)),
            ..Fakes::default()
        },
        &AutoClock::new(BASE_T0),
    );
    let o = FetchOptions {
        allowlists: Some(whatsapp_allowlists()),
        ..options(T0)
    };
    fetch_whatsapp(&db, &o, &deps).await.unwrap();
    let calls = client.calls();
    assert_eq!(calls.len(), 2);
    for (_, args) in calls {
        assert_eq!(args["after"].as_f64(), Some(since));
    }
}

fn whatsapp_options() -> FetchOptions {
    FetchOptions {
        allowlists: Some(ScoutConfig {
            whatsapp: Some(allowlist(&[("c1@s", "Ann")])),
            ..ScoutConfig::default()
        }),
        ..options(2000.0)
    }
}

fn imessage_options() -> FetchOptions {
    FetchOptions {
        allowlists: Some(ScoutConfig {
            imessage: Some(allowlist(&[("7", "Ann")])),
            ..ScoutConfig::default()
        }),
        ..options(T0)
    }
}

fn chat_deps(answer: Vec<Value>) -> FetchDeps {
    let client = chats(move |_tool, _args| answer.clone());
    deps(
        Fakes {
            chats: Some(client),
            ..Fakes::default()
        },
        &AutoClock::new(BASE_T0),
    )
}

#[tokio::test]
async fn a_whatsapp_answer_of_the_wrong_shape_fails_the_fetch_naming_the_field() {
    let item = || json!({"from_me": false, "id": "a0", "text": "x", "ts": 1000});
    let with = |key: &str, value: Value| {
        let mut m = item();
        m[key] = value;
        vec![json!({"items": [m], "next_cursor": null})]
    };
    let without = |key: &str| {
        let mut m = item();
        m.as_object_mut().unwrap().remove(key);
        vec![json!({"items": [m], "next_cursor": null})]
    };
    let cases: Vec<(Vec<Value>, &str)> = vec![
        (Vec::new(), "whatsapp: the page is not an object"),
        (vec![json!("page")], "whatsapp: the page is not an object"),
        (
            vec![json!({"items": "none"})],
            "whatsapp: items is not an array",
        ),
        (
            vec![json!({"items": ["text"]})],
            "whatsapp: item is not an object",
        ),
        (without("id"), "whatsapp: id is not a string"),
        (with("id", json!(5)), "whatsapp: id is not a string"),
        (without("ts"), "whatsapp: ts is not a number or a string"),
        (
            with("ts", json!(true)),
            "whatsapp: ts is not a number or a string",
        ),
        (without("from_me"), "whatsapp: from_me is not a boolean"),
        (
            with("from_me", json!("no")),
            "whatsapp: from_me is not a boolean",
        ),
        (
            with("sender", json!("Ann")),
            "whatsapp: sender is not an object",
        ),
        (
            with("sender", json!({"name": 4})),
            "whatsapp: name is not a string",
        ),
        (with("text", json!(4)), "whatsapp: text is not a string"),
        (with("kind", json!(4)), "whatsapp: kind is not a string"),
    ];
    for (answer, want) in cases {
        let db = fixture();
        let err = fetch_whatsapp(&db, &whatsapp_options(), &chat_deps(answer))
            .await
            .unwrap_err();
        assert_eq!(err.message(), want);
    }
}

#[tokio::test]
async fn a_whatsapp_sender_is_the_name_it_gives_and_a_null_text_falls_back_to_the_transcript() {
    let db = fixture();
    let answer = vec![json!({"items": [
        {"from_me": false, "id": "a0", "text": null, "transcript": "voice words", "ts": 1000,
         "sender": {"name": "Ann"}, "kind": "audio"},
        {"from_me": true, "id": "a1", "ts": "1001", "sender": null},
    ], "next_cursor": null})];
    let out = fetch_whatsapp(&db, &whatsapp_options(), &chat_deps(answer))
        .await
        .unwrap();
    assert_eq!(out.messages[0].text, "voice words");
    assert_eq!(
        (
            out.messages[0].sender.as_deref(),
            out.messages[0].kind.as_deref()
        ),
        (Some("Ann"), Some("audio"))
    );
    assert_eq!(out.messages[1].sender, None);
    assert_eq!(out.messages[1].text, "");
    assert_eq!(out.messages[1].chat.as_deref(), Some("Ann"));
    assert_eq!(out.messages[1].scope, "c1@s");
}

#[tokio::test]
async fn an_imessage_row_of_the_wrong_shape_fails_the_fetch_naming_the_field() {
    let row = || json!({"created_at": "2026-11-20T11:30:00Z", "guid": "g1", "is_from_me": false, "text": "hi"});
    let with = |key: &str, value: Value| {
        let mut m = row();
        m[key] = value;
        vec![m]
    };
    let without = |key: &str| {
        let mut m = row();
        m.as_object_mut().unwrap().remove(key);
        vec![m]
    };
    let cases = vec![
        (with("guid", json!(1)), "imessage: guid is not a string"),
        (
            without("created_at"),
            "imessage: created_at is not a string",
        ),
        (
            with("is_from_me", json!("yes")),
            "imessage: is_from_me is not a boolean",
        ),
        (with("text", json!(["a"])), "imessage: text is not a string"),
    ];
    for (answer, want) in cases {
        let db = fixture();
        let err = fetch_imessage(&db, &imessage_options(), &chat_deps(answer))
            .await
            .unwrap_err();
        assert_eq!(err.message(), want);
    }
}

#[tokio::test]
async fn an_imessage_message_from_me_is_signed_me_and_a_missing_flag_means_from_them() {
    let db = fixture();
    let answer = vec![
        json!({"created_at": "2026-11-20T11:30:00Z", "guid": "g1", "is_from_me": true, "text": "on my way"}),
        json!({"created_at": "2026-11-20T11:31:00Z", "guid": "g2"}),
    ];
    let out = fetch_imessage(&db, &imessage_options(), &chat_deps(answer))
        .await
        .unwrap();
    let who: Vec<(Option<&str>, bool, &str)> = out
        .messages
        .iter()
        .map(|m| (m.sender.as_deref(), m.from_me, m.text.as_str()))
        .collect();
    assert_eq!(
        who,
        [(Some("me"), true, "on my way"), (Some("Ann"), false, "")]
    );
}

#[tokio::test]
async fn a_slack_answer_of_the_wrong_shape_fails_the_fetch_naming_the_tool() {
    let cases = vec![
        (
            json!({"results": 5}),
            "slack_search_public_and_private: results is not a string",
        ),
        (
            json!({"results": "## Messages\n### Result 1 of 1\nText: \n> no ids\n"}),
            "slack_search_public_and_private: a result names no Message_ts or channel ID",
        ),
        (
            json!(7),
            "slack_search_public_and_private: the answer is not an object",
        ),
        (
            json!("no access to that workspace"),
            "slack_search_public_and_private: no access to that workspace",
        ),
    ];
    for (reply, want) in cases {
        let db = fixture();
        slack_at_1000(&db);
        let api = FakeSlack::new("U_ME", move |_tool, _args| Ok(reply.clone()));
        let err = run_slack_on(&db, &api, SLACK_MAX_CALLS).await.unwrap_err();
        assert_eq!(err.message(), want);
    }
}

#[tokio::test]
async fn a_slack_search_answering_nothing_is_an_empty_source() {
    let db = fixture();
    slack_at_1000(&db);
    let api = FakeSlack::new("U_ME", |_tool, _args| Ok(json!({})));
    let out = run_slack_on(&db, &api, SLACK_MAX_CALLS).await.unwrap();
    assert!(out.ids.is_empty() && !out.more);
}
