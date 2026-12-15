//! Seeds: to-dos, sources, links, scans and schedules written for a test. To-dos written
//! through the store, the messages they cite, and ticket links written as the host's events leave them. Also:
//! [`Fixture`], a host-shaped `state.db` (built from `fixtures/host-v37.sql`) with the rows every import
//! rule needs, and the import bundle of it ([`Bundle`]) with the `expected.json` its 12 reads give.
#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::missing_panics_doc,
    reason = "test seeds: a failure here is a broken fixture, reported where it happens"
)]

use std::path::Path;

use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use vigie_core::http::encode_uri_component;
use vigie_core::ids::encode;
use vigie_db::{Db, testdb};
use vigie_store::query::{self, Band, DEFAULT_PAGE, DEFAULT_SORT, Filters, parse_sort};
use vigie_store::store::{NewTodo, Todo, TodoSource, add_todo};

use crate::db::T0;

/// A finding the user typed in the panel (`panel` is the one writer that cites no message).
pub fn panel(text: &str, title: &str) -> NewTodo {
    NewTodo {
        title: title.to_owned(),
        text: text.to_owned(),
        source: Some("panel".to_owned()),
        ..NewTodo::default()
    }
}

/// A panel finding of `text`, titled `Title of <text>`, written at `now`.
pub fn add(db: &Db, text: &str, now: f64) -> Todo {
    add_todo(db, &panel(text, &format!("Title of {text}")), now).expect("the todo is written")
}

/// The message `msg_id` of `channel`, with nothing else known of it.
pub fn message(channel: &str, msg_id: &str) -> TodoSource {
    TodoSource {
        channel: channel.to_owned(),
        msg_id: msg_id.to_owned(),
        permalink: None,
        sender: None,
        msg_ts: None,
        chat: None,
    }
}

/// A finding resting on `sources`.
pub fn cited(text: &str, title: &str, sources: Vec<TodoSource>) -> NewTodo {
    NewTodo {
        title: title.to_owned(),
        text: text.to_owned(),
        sources,
        ..NewTodo::default()
    }
}

/// A link row of `todo_id` to ticket `slug` of `workspace`, as an import or a lost event leaves it: no sync runs.
pub fn link(db: &Db, todo_id: &str, workspace: &str, slug: &str, closed_ts: Option<f64>, now: f64) {
    db.conn()
        .execute(
            "INSERT INTO todo_tickets (todo_id, workspace, slug, created_ts, closed_ts) VALUES (?,?,?,?,?)",
            rusqlite::params![todo_id, workspace, slug, now, closed_ts],
        )
        .expect("the link is written");
}

// ---------------------------------------------------------------------------------------------------------------
// A host snapshot and the import bundle of it.

/// The home workspace of the fixture (`vigie.home`).
pub const HOME: &str = "/work/api";
/// Another workspace the snapshot knows, with no to-do or scout row.
pub const OTHER: &str = "/work/web";
/// When the fixture's snapshot was taken: the `now` of the 12 reads.
pub const TAKEN: f64 = T0 + 40.0 * 86_400.0;

/// The `CREATE TABLE`s of the host tables the import reads at `user_version` 37.
pub const HOST_DDL: &str = include_str!("../fixtures/host-v37.sql");

const DAY: f64 = 86_400.0;

/// One row of the host's `todos` (every column but `workspace`).
#[derive(Clone, Debug)]
pub struct FxTodo {
    pub id: String,
    pub title: String,
    pub text: String,
    pub source: String,
    pub state: String,
    pub level: String,
    pub postponed_until: Option<f64>,
    pub note: String,
    pub created_ts: f64,
    pub updated_ts: f64,
    pub recorded_by: Option<String>,
    pub old_id: Option<String>,
    pub seen_ts: Option<f64>,
    pub state_ts: Option<f64>,
    pub channel: Option<String>,
    pub cited_ts: Option<f64>,
    pub commitment: i64,
    pub due_ts: Option<f64>,
}

impl FxTodo {
    /// A new, unseen to-do of `source`, written `age_days` before the snapshot.
    pub fn new(n: u64, title: &str, source: &str, age_days: f64) -> FxTodo {
        let at = TAKEN - age_days * DAY;
        FxTodo {
            id: encode(n).expect("an id"),
            title: title.to_owned(),
            text: format!("Text of {title}: what the message asked, with enough words to search."),
            source: source.to_owned(),
            state: "new".to_owned(),
            level: "NONE".to_owned(),
            postponed_until: None,
            note: String::new(),
            created_ts: at,
            updated_ts: at,
            recorded_by: Some("main@/work/api".to_owned()),
            old_id: None,
            seen_ts: None,
            state_ts: Some(at),
            channel: Some(source.to_owned()),
            cited_ts: Some(at - 120.0),
            commitment: 0,
            due_ts: None,
        }
    }

    #[must_use]
    pub fn state(mut self, state: &str) -> FxTodo {
        state.clone_into(&mut self.state);
        self.state_ts = Some(self.created_ts + 30.0);
        self.updated_ts = self.created_ts + 30.0;
        self
    }

    #[must_use]
    pub fn level(mut self, level: &str) -> FxTodo {
        level.clone_into(&mut self.level);
        self
    }

    #[must_use]
    pub fn note(mut self, note: &str) -> FxTodo {
        note.clone_into(&mut self.note);
        self
    }

    #[must_use]
    pub fn seen(mut self) -> FxTodo {
        self.seen_ts = Some(self.created_ts + 50.0);
        self
    }

    #[must_use]
    pub fn commitment(mut self, who: i64, due: Option<f64>) -> FxTodo {
        self.commitment = who;
        self.due_ts = due;
        self
    }
}

/// A message a to-do cites (`todo_sources`).
#[derive(Clone, Debug)]
pub struct FxSource {
    pub todo_id: String,
    pub channel: String,
    pub msg_id: String,
    pub sender: Option<String>,
    pub msg_ts: f64,
}

/// Everything an import bundle is built from: the rows of the snapshot and the files beside it.
#[derive(Clone, Debug)]
pub struct Fixture {
    pub workspace: String,
    pub taken_ts: f64,
    pub todos: Vec<FxTodo>,
    pub sources: Vec<FxSource>,
    /// `(slug, closed_ts)` of the host's tickets of the home workspace.
    pub subjects: Vec<(String, Option<f64>)>,
    /// `(todo id, ticket slug)`: `todo_subjects` rows.
    pub tickets: Vec<(String, String)>,
    /// The three words the `q-*` reads search, taken from the titles.
    pub words: [String; 3],
}

fn id(n: u64) -> String {
    encode(n).expect("an id")
}

impl Default for Fixture {
    fn default() -> Fixture {
        let mut todos = vec![
            FxTodo::new(101, "Stripe webhooks retry on every 5xx", "slack", 3.0).level("HIGH"),
            FxTodo::new(102, "Calendar shows UTC to Paris users", "gmail-work", 2.0)
                .level("MEDIUM"),
            FxTodo::new(103, "Invoice export times out", "gmail-perso", 4.0)
                .state("ask")
                .note("Which repo owns the export job?")
                .seen(),
            FxTodo::new(104, "Read the review of pull request 412", "panel", 1.0)
                .state("error")
                .note("gh: HTTP 502"),
            FxTodo::new(105, "Inbox search is slow", "whatsapp", 5.0)
                .state("in_progress")
                .note("sent to the main session")
                .seen(),
            FxTodo::new(106, "Onboarding copy review", "slack", 6.0)
                .state("in_progress")
                .seen(),
            FxTodo::new(107, "Rename the cats atlas", "panel", 20.0)
                .level("LOW")
                .seen(),
            FxTodo::new(108, "Linear sync idea", "panel", 30.0)
                .state("stale")
                .seen(),
            FxTodo::new(109, "Look at the new test runner", "panel", 7.0)
                .state("postponed")
                .seen(),
            FxTodo::new(110, "Dark theme contrast fixed", "panel", 9.0)
                .state("done")
                .seen(),
            FxTodo::new(111, "Drop the Python CLI", "panel", 12.0)
                .state("cancelled")
                .seen(),
            FxTodo::new(112, "Pay the electricity bill", "gmail-perso", 2.0)
                .commitment(2, Some(TAKEN + 5.0 * DAY)),
            FxTodo::new(113, "Answer the landlord about the boiler", "imessage", 1.0)
                .commitment(1, None),
            FxTodo::new(114, "Newsletter that was never a to-do", "slack", 8.0)
                .state("noise")
                .seen(),
            FxTodo::new(115, "Archive the quarterly statements", "panel", 15.0),
        ];
        todos[8].postponed_until = Some(TAKEN + 7.0 * DAY);
        todos[2].old_id = Some("old3".to_owned());
        let sources = [
            (101, "slack", "C1:1.1", "Marie"),
            (101, "slack", "C1:1.2", "Thomas"),
            (102, "gmail-work", "g-102", "Claire Dubois"),
            (103, "gmail-perso", "g-103", "Banque"),
            (105, "whatsapp", "w-105", "Léa"),
            (106, "slack", "C2:2.1", "Marie"),
            (112, "gmail-perso", "g-112", "EDF"),
            (113, "imessage", "i-113", "Maman"),
            (114, "slack", "C3:3.1", "Bot"),
        ]
        .into_iter()
        .map(|(n, channel, msg_id, sender)| FxSource {
            todo_id: id(n),
            channel: channel.to_owned(),
            msg_id: msg_id.to_owned(),
            sender: Some(sender.to_owned()),
            msg_ts: TAKEN - 3.0 * DAY,
        })
        .collect();
        Fixture {
            workspace: HOME.to_owned(),
            taken_ts: TAKEN,
            todos,
            sources,
            subjects: vec![
                ("fix-x".to_owned(), None),
                ("fix-y".to_owned(), Some(TAKEN - 2.0 * DAY)),
            ],
            tickets: vec![
                (id(106), "fix-x".to_owned()),
                (id(110), "fix-y".to_owned()),
                (id(115), "gone".to_owned()),
            ],
            words: [
                "stripe".to_owned(),
                "calendar".to_owned(),
                "invoice".to_owned(),
            ],
        }
    }
}

fn todo_row(conn: &Connection, workspace: Option<&str>, t: &FxTodo) {
    let mut cols = String::new();
    let mut marks = String::new();
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(w) = workspace {
        cols.push_str("workspace, ");
        marks.push_str("?,");
        values.push(w.to_owned().into());
    }
    cols.push_str(
        "id, text, source, state, postponed_until, note, created_ts, updated_ts, recorded_by, title, level, old_id, \
         seen_ts, state_ts, channel, cited_ts, commitment, due_ts",
    );
    marks.push_str(&vec!["?"; 18].join(","));
    values.extend([
        t.id.clone().into(),
        t.text.clone().into(),
        t.source.clone().into(),
        t.state.clone().into(),
        t.postponed_until.into(),
        t.note.clone().into(),
        t.created_ts.into(),
        t.updated_ts.into(),
        t.recorded_by.clone().into(),
        t.title.clone().into(),
        t.level.clone().into(),
        t.old_id.clone().into(),
        t.seen_ts.into(),
        t.state_ts.into(),
        t.channel.clone().into(),
        t.cited_ts.into(),
        t.commitment.into(),
        t.due_ts.into(),
    ]);
    conn.execute(
        &format!("INSERT INTO todos ({cols}) VALUES ({marks})"),
        rusqlite::params_from_iter(values),
    )
    .expect("the todo is written");
}

fn source_row(conn: &Connection, workspace: Option<&str>, s: &FxSource) {
    let (cols, marks) = if workspace.is_some() {
        (
            "workspace, todo_id, channel, msg_id, sender, msg_ts",
            "?,?,?,?,?,?",
        )
    } else {
        ("todo_id, channel, msg_id, sender, msg_ts", "?,?,?,?,?")
    };
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(w) = workspace {
        values.push(w.to_owned().into());
    }
    values.extend([
        s.todo_id.clone().into(),
        s.channel.clone().into(),
        s.msg_id.clone().into(),
        s.sender.clone().into(),
        s.msg_ts.into(),
    ]);
    conn.execute(
        &format!("INSERT INTO todo_sources ({cols}) VALUES ({marks})"),
        rusqlite::params_from_iter(values),
    )
    .expect("the source is written");
}

impl Fixture {
    /// The snapshot: the host's tables at their shape, `user_version` 37, the fixture's rows for the home workspace
    /// and the rows around them an import must pass over (another workspace's tickets, ids, settings and crons; rows
    /// no rule picks).
    pub fn snapshot(&self, path: &Path) {
        let conn = Connection::open(path).expect("the snapshot opens");
        // The host's foreign keys are declared, and a snapshot may hold a link to a ticket it lacks.
        conn.pragma_update(None, "foreign_keys", false)
            .expect("foreign keys off");
        conn.execute_batch(HOST_DDL).expect("the host's tables");
        let w = self.workspace.as_str();
        let at = TAKEN - 60.0 * DAY;
        for (key, model) in [(w, Some("mimic/auto")), (OTHER, None)] {
            conn.execute(
                "INSERT INTO workspaces (key, created_ts, updated_ts, model) VALUES (?,?,?,?)",
                params![key, at, at, model],
            )
            .expect("workspace");
        }
        for t in &self.todos {
            todo_row(&conn, Some(w), t);
            // The journal: the creation, then the move to the state it stands in, then its level.
            conn.execute(
                "INSERT INTO todo_events (workspace, todo_id, ts, state, postponed_until, note, source, level)
                 VALUES (?, ?, ?, 'new', NULL, '', 'main', ?)",
                params![w, t.id, t.created_ts, t.level],
            )
            .expect("event");
            if t.state != "new" {
                conn.execute(
                    "INSERT INTO todo_events (workspace, todo_id, ts, state, postponed_until, note, source, level)
                     VALUES (?, ?, ?, ?, ?, ?, 'main', ?)",
                    params![w, t.id, t.state_ts, t.state, t.postponed_until, t.note, t.level],
                )
                .expect("event");
            }
        }
        for s in &self.sources {
            source_row(&conn, Some(w), s);
        }
        for (slug, closed) in &self.subjects {
            conn.execute(
                "INSERT INTO subjects (workspace, slug, title, created_ts, closed_ts) VALUES (?,?,?,?,?)",
                params![w, slug, format!("Ticket {slug}"), at, closed],
            )
            .expect("subject");
        }
        for (todo, slug) in &self.tickets {
            // A link to a ticket the snapshot lacks: The host's foreign keys are off in this fixture.
            conn.execute(
                "INSERT INTO todo_subjects (workspace, todo_id, subject_slug, created_ts) VALUES (?,?,?,?)",
                params![w, todo, slug, TAKEN - DAY],
            )
            .expect("link");
        }
        for (seq, n, level, title) in [
            (5_i64, 116_u64, "HIGH", "Proposal five"),
            (9, 120, "LOW", "Proposal nine"),
        ] {
            conn.execute(
                "INSERT INTO todo_proposals (seq, workspace, id, level, title, source, evidence, proposer, ts, msg_ts, unsure_ts)
                 VALUES (?, ?, ?, ?, ?, 'slack', 'quoted evidence', 'scout', ?, ?, NULL)",
                params![seq, w, id(n), level, title, TAKEN - DAY, TAKEN - 2.0 * DAY],
            )
            .expect("proposal");
        }
        for (n, todo, kind, op, state, token) in [
            (1_i64, id(101), "decision", None, "open", None),
            (2, id(102), "calendar", Some("create"), "ready", None),
            (3, id(116), "commitment", None, "looking", Some("tok")),
            (4, id(112), "done", None, "open", None),
        ] {
            conn.execute(
                "INSERT INTO todo_followups (id, workspace, todo_id, channel, msg_id, kind, op, spec, state, token, created_ts, updated_ts)
                 VALUES (?, ?, ?, 'slack', 'C1:1.1', ?, ?, '{}', ?, ?, ?, ?)",
                params![n, w, todo, kind, op, state, token, TAKEN - DAY, TAKEN - DAY],
            )
            .expect("followup");
        }
        for (n, parent, version) in [(1_i64, None, 1_i64), (2, Some(1_i64), 2)] {
            conn.execute(
                "INSERT INTO reply_drafts (id, workspace, todo_id, channel, msg_id, recipient, version, option, parent_id, body, model, created_ts)
                 VALUES (?, ?, ?, 'slack', 'C1:1.1', 'Marie', ?, 1, ?, 'a draft', 'mimic/auto', ?)",
                params![n, w, id(101), version, parent, TAKEN - DAY],
            )
            .expect("draft");
        }
        for source in ["slack", "gmail-work"] {
            conn.execute(
                "INSERT INTO scout_scans (workspace, source, created_ts, scan_start_ts, scan_end_ts) VALUES (?,?,?,?,?)",
                params![w, source, at, TAKEN - 600.0, TAKEN - 590.0],
            )
            .expect("scan");
            conn.execute(
                "INSERT INTO scout_cursors (workspace, source, scope, cursor, updated_ts) VALUES (?,?,'all','1799999000',?)",
                params![w, source, TAKEN - 590.0],
            )
            .expect("cursor");
            for n in 0..25 {
                conn.execute(
                    "INSERT INTO scout_seen (workspace, source, msg_id, seen_ts) VALUES (?,?,?,?)",
                    params![w, source, format!("m{n}"), TAKEN - 590.0],
                )
                .expect("seen");
            }
        }
        conn.execute(
            "INSERT INTO source_icons (workspace, source, mime, bytes, sha, set_ts) VALUES (?, 'slack', 'image/png', x'89504e47', 'abc', ?)",
            params![w, at],
        )
        .expect("icon");
        for (name, text) in [
            ("voice", "Speak plainly."),
            ("reply-draft", "Draft {{ VOICE }} {{ CONVERSATION }}"),
            ("todo-triage", "Triage."),
            ("not-a-prompt", "junk"),
        ] {
            conn.execute(
                "INSERT INTO prompt_overrides (id, text, default_sha, set_ts) VALUES (?, ?, 'sha', ?)",
                params![name, text, at],
            )
            .expect("override");
        }
        for (workspace, name, value) in [
            (w, "todos.triage", "mimic/auto"),
            (w, "scout.model", "mimic/auto"),
            (w, "scout.fetch-limit", "40"),
            (w, "vocab.state.todo.new", "new"),
            (w, "panel.section.todos", "on"),
            (w, "dispatch.do-skill", "off"),
            (OTHER, "scout.model", "mimic/other"),
        ] {
            conn.execute(
                "INSERT INTO settings (workspace, id, value, updated_ts) VALUES (?,?,?,?)",
                params![workspace, name, value, at],
            )
            .expect("setting");
        }
        for (workspace, last) in [(w, 120_i64), (OTHER, 7)] {
            conn.execute(
                "INSERT INTO id_seq (workspace, last) VALUES (?, ?)",
                params![workspace, last],
            )
            .expect("id_seq");
        }
        for (workspace, name, schedule, action) in [
            (w, "scout-scan:slack", "*/10 * * * *", "scout.scan"),
            (w, "scout-scan:gmail-work", "0 */2 * * *", "scout.scan"),
            (w, "notify-sync", "*/5 * * * *", "notify.sync"),
            (w, "daily-digest", "0 7 * * *", "digest"),
            (OTHER, "notify-sync", "*/5 * * * *", "notify.sync"),
        ] {
            conn.execute(
                "INSERT INTO crons (workspace, name, schedule, action, enabled, created_ts, updated_ts, last_run_ts, last_result)
                 VALUES (?,?,?,?,?,?,?,?,?)",
                params![workspace, name, schedule, action, i64::from(name != "scout-scan:gmail-work"), at, at, TAKEN - 300.0, "ok"],
            )
            .expect("cron");
        }
        for (job, schedule, next) in [
            (
                format!("{w}#scout-scan:slack"),
                "*/10 * * * *",
                TAKEN + 120.0,
            ),
            (format!("{w}#notify-sync"), "*/5 * * * *", TAKEN + 60.0),
        ] {
            conn.execute(
                "INSERT INTO cron_schedule (job_id, schedule, next_run) VALUES (?,?,?)",
                params![job, schedule, next],
            )
            .expect("cron_schedule");
        }
        for (scope, name) in [
            ("perso", "SCOUT_SLACK_USER_TOKEN"),
            ("perso", "NTFY_TOKEN"),
            ("work", "SCOUT_GMAIL_WORK_CLIENT"),
            ("perso", "UNRELATED"),
        ] {
            conn.execute(
                "INSERT INTO secrets (scope, name, sealed, hint, set_ts, rotated_ts, last_read_ts) VALUES (?,?,?,?,?,?,?)",
                params![
                    scope,
                    name,
                    format!("-----sealed {name}-----").into_bytes(),
                    "abcd",
                    1_700_000_000_i64,
                    1_700_000_100_i64,
                    1_700_000_200_i64
                ],
            )
            .expect("secret");
        }
        conn.pragma_update(None, "user_version", 37)
            .expect("user_version");
    }

    /// `expected.json`: the 12 reads, computed with Vigie's query code on the fixture's to-dos written straight into a
    /// db of the rows the reads see (to-dos, cited messages, ticket links), not through the import.
    pub fn expected(&self) -> Value {
        let db = testdb();
        for t in &self.todos {
            todo_row(db.conn(), None, t);
        }
        for s in &self.sources {
            source_row(db.conn(), None, s);
        }
        for (todo, slug) in &self.tickets {
            db.conn()
                .execute(
                    "INSERT INTO todo_tickets (todo_id, workspace, slug, created_ts) VALUES (?,?,?,?)",
                    params![todo, self.workspace, slug, TAKEN - DAY],
                )
                .expect("ticket");
        }
        let reads: Vec<Value> = [
            ("default", None),
            ("band-needs", None),
            ("band-hand", None),
            ("band-later", None),
            ("band-closed", None),
            ("sort-title", None),
            ("q-1", Some(self.words[0].clone())),
            ("q-2", Some(self.words[1].clone())),
            ("q-3", Some(self.words[2].clone())),
            ("q-all", Some(self.words.join(" "))),
            ("commitment-made", None),
            ("source-slack", None),
        ]
        .into_iter()
        .map(|(name, words)| {
            let mut filters = Filters::default();
            let mut sort = DEFAULT_SORT.to_vec();
            match name {
                "sort-title" => sort = parse_sort("title", &DEFAULT_SORT).expect("a sort"),
                "commitment-made" => filters.commitment = vec!["made".to_owned()],
                "source-slack" => filters.sources = vec!["slack".to_owned()],
                n if n.starts_with("band-") => {
                    filters.bands = vec![Band::parse(n.trim_start_matches("band-")).expect("a band")];
                }
                n if n.starts_with("q-") => filters.q = words.clone().unwrap_or_default(),
                _ => {}
            }
            let ids: Vec<String> = query::page(&db, &filters, &sort, Some(DEFAULT_PAGE), 0, self.taken_ts)
                .expect("a page")
                .into_iter()
                .map(|t| t.id)
                .collect();
            let query = words.map_or_else(|| json!({}), |q| json!({"q": q}));
            json!({
                "name": name,
                "query": query,
                "total": query::total(&db, &filters, self.taken_ts).expect("a total"),
                "counts": serde_json::to_value(query::counts(&db, &filters, self.taken_ts).expect("counts")).expect("json"),
                "summary": serde_json::to_value(query::summary(&db, self.taken_ts).expect("summary")).expect("json"),
                "ids": ids,
            })
        })
        .collect();
        json!({ "reads": reads })
    }

    /// The bundle the service would post for this snapshot.
    pub fn bundle(&self) -> Bundle {
        let dir = tempfile::tempdir().expect("a temp dir");
        let file = dir.path().join("state.db");
        self.snapshot(&file);
        let home = encode_uri_component(&self.workspace);
        let other = encode_uri_component(OTHER);
        let mut bundle = Bundle {
            entries: Vec::new(),
        };
        bundle.put("state.db", std::fs::read(&file).expect("the snapshot"));
        bundle.put("expected.json", pretty(&self.expected()).into_bytes());
        bundle.put(
            "mcp.json",
            pretty(&json!({"mcpServers": {
                "google-workspace": {"type": "http", "url": "https://gw.example/mcp", "oauth": {"clientId": "client-gw", "callbackPort": 7391},
                    "headers": {"Authorization": "!\"${HOST_EXE}\" mcp-auth token google-workspace"}},
                "google-perso": {"type": "http", "url": "https://gp.example/mcp", "oauth": {},
                    "headers": {"Authorization": "!\"${HOST_EXE}\" mcp-auth token google-perso"}},
                "whatsapp": {"type": "http", "url": "https://wa.example/mcp",
                    "headers": {"Authorization": "!sops -d wa.json", "CF-Access-Client-Id": "!sops -d cf.json"}},
                "imessage": {"type": "http", "url": "https://im.example/mcp", "headers": {"CF-Access-Client-Id": "!sops -d cf.json"}},
                "host": {"type": "http", "url": "http://127.0.0.1:7380/mcp", "headers": {"Authorization": "Bearer session-token"}}
            }}))
            .into_bytes(),
        );
        bundle.put(
            "scout.json",
            pretty(
                &json!({"whatsapp": {"chats": ["Famille"]}, "slack": {"channels": ["#alerts"]},
                "ntfy": {"url": "https://ntfy.example/", "topic": "vigie-test"}}),
            )
            .into_bytes(),
        );
        bundle.put("mimic-key", b"mimic-key-of-the-fixture\n".to_vec());
        for (path, bytes) in [
            ("state/slack-pace.json", &b"{\"calls\":3}\n"[..]),
            ("state/slack-prefilter.jsonl", b"{\"keep\":1}\n"),
            ("state/ntfy-log.jsonl", b"{\"pushed\":1}\n"),
            ("state/ntfy-cursor", b"1799999000\n"),
        ] {
            bundle.put(path, bytes.to_vec());
        }
        bundle.put(
            &format!("state/slack-threads/{home}.json"),
            b"{\"C1:1.1\":1799000000}\n".to_vec(),
        );
        bundle.put(
            &format!("state/slack-threads/{other}.json"),
            b"{\"C9:9.9\":1}\n".to_vec(),
        );
        bundle.put(
            &format!("state/scout-failing/{home}~slack.json"),
            b"{\"head\":\"m1\",\"scans\":2}\n".to_vec(),
        );
        bundle.put(
            &format!("state/scout-failing/{other}~slack.json"),
            b"{\"head\":\"x\",\"scans\":9}\n".to_vec(),
        );
        bundle.put("manifest.json", b"{}".to_vec());
        bundle.refresh();
        bundle
    }
}

fn pretty(value: &Value) -> String {
    format!("{}\n", vigie_core::json::dumps(value))
}

/// The files of an import bundle, by their path in the tar.
#[derive(Clone, Debug)]
pub struct Bundle {
    pub entries: Vec<(String, Vec<u8>)>,
}

impl Bundle {
    /// An entry's bytes.
    pub fn get(&self, name: &str) -> Option<&[u8]> {
        self.entries
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, b)| b.as_slice())
    }

    /// Add or replace an entry, leaving `manifest.json` as it is.
    pub fn put(&mut self, name: &str, bytes: Vec<u8>) {
        match self.entries.iter_mut().find(|(n, _)| n == name) {
            Some((_, held)) => *held = bytes,
            None => self.entries.push((name.to_owned(), bytes)),
        }
    }

    /// Drop an entry, leaving `manifest.json` as it is.
    pub fn drop_entry(&mut self, name: &str) {
        self.entries.retain(|(n, _)| n != name);
    }

    /// `manifest.json` brought true: the snapshot's hash and `user_version`, every size. The workspace, the time and
    /// Mimic's address are kept if the manifest holds them, else the fixture's.
    pub fn refresh(&mut self) {
        let old: Value = self
            .get("manifest.json")
            .and_then(|b| serde_json::from_slice(b).ok())
            .unwrap_or_else(|| json!({}));
        let db = self.get("state.db").map_or_else(Vec::new, <[u8]>::to_vec);
        let sha = Sha256::digest(&db).iter().fold(String::new(), |mut s, b| {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
            s
        });
        let dir = tempfile::tempdir().expect("a temp dir");
        let file = dir.path().join("state.db");
        std::fs::write(&file, &db).expect("the snapshot");
        let version: i64 = Connection::open(&file)
            .and_then(|c| c.pragma_query_value(None, "user_version", |r| r.get(0)))
            .unwrap_or(0);
        let mut files = serde_json::Map::new();
        for (name, bytes) in &self.entries {
            if name != "manifest.json" && name != "expected.json" {
                files.insert(name.clone(), json!(bytes.len()));
            }
        }
        let manifest = json!({
            "workspace": old.get("workspace").cloned().unwrap_or_else(|| json!(HOME)),
            "user_version": version,
            "sha256": sha,
            "taken_ts": old.get("taken_ts").cloned().unwrap_or_else(|| json!(TAKEN)),
            "files": files,
            "mimic": old.get("mimic").cloned().unwrap_or_else(|| json!({"url": "http://localhost:8787"})),
        });
        self.put("manifest.json", pretty(&manifest).into_bytes());
    }

    /// Change the snapshot with `edit`, then refresh the manifest to it.
    pub fn edit_db(&mut self, edit: impl FnOnce(&Connection)) {
        let dir = tempfile::tempdir().expect("a temp dir");
        let file = dir.path().join("state.db");
        std::fs::write(&file, self.get("state.db").expect("a snapshot")).expect("the snapshot");
        {
            let conn = Connection::open(&file).expect("the snapshot opens");
            conn.pragma_update(None, "foreign_keys", false)
                .expect("foreign keys off");
            edit(&conn);
        }
        self.put("state.db", std::fs::read(&file).expect("the snapshot"));
        self.refresh();
    }

    /// Change `manifest.json`'s JSON with `edit`, written as it is.
    pub fn edit_manifest(&mut self, edit: impl FnOnce(&mut Value)) {
        let mut value: Value =
            serde_json::from_slice(self.get("manifest.json").expect("a manifest")).expect("JSON");
        edit(&mut value);
        self.put("manifest.json", pretty(&value).into_bytes());
    }

    /// Change `expected.json`'s JSON with `edit`.
    pub fn edit_expected(&mut self, edit: impl FnOnce(&mut Value)) {
        let mut value: Value =
            serde_json::from_slice(self.get("expected.json").expect("an expectation"))
                .expect("JSON");
        edit(&mut value);
        self.put("expected.json", pretty(&value).into_bytes());
    }

    /// The tar, its entries in order.
    pub fn tar(&self) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, bytes) in &self.entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(u64::try_from(bytes.len()).expect("a size"));
            header.set_mode(0o600);
            header.set_mtime(0);
            header.set_cksum();
            builder
                .append_data(&mut header, name, bytes.as_slice())
                .expect("an entry");
        }
        builder.into_inner().expect("the tar")
    }

    /// The tar written to `path`.
    pub fn write(&self, path: &Path) {
        std::fs::write(path, self.tar()).expect("the bundle is written");
    }
}
