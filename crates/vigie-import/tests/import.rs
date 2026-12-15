//! The import of a fixture bundle (spec §6.1, §6.2): every table by its rule, the counts and the 12 reads equal to the
//! snapshot's, the files written, the refusals (non-empty, schema, other workspaces, a failed check) with their
//! reports, the malformed bundles, and that nothing printed carries a row's content.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::os::unix::fs::PermissionsExt as _;

use rusqlite::Connection;
use serde_json::{Value, json};
use support::{NOW, World};
use vigie_import::{ImportError, Report, config_only, dry_run, import};
use vigie_testkit::seeds::{Bundle, Fixture, HOME, OTHER, TAKEN};

/// `action, arg, schedule, tz, enabled, next_run, last_fire_ts, last_result`
type ScheduleRow = (
    String,
    Option<String>,
    String,
    String,
    i64,
    Option<f64>,
    Option<f64>,
    Option<String>,
);

/// The fixture, its `mcp.json` holding Slack's server too: a Slack app's own client (the only kind the server takes).
fn fixture_bundle() -> Bundle {
    let mut bundle = Fixture::default().bundle();
    let mut mcp: Value = serde_json::from_slice(bundle.get("mcp.json").unwrap()).unwrap();
    mcp["mcpServers"]["slack"] = json!({
        "type": "http",
        "url": "https://mcp.slack.com/mcp",
        "oauth": {
            "clientId": "1234.5678",
            "clientSecret": "!sops -d slack-secret.json",
            "scopes": ["search:read.public", "chat:write"],
            "callbackPort": 3118,
        },
        "headers": {"Authorization": "!\"${HOST_EXE}\" mcp-auth token slack"},
    });
    bundle.put("mcp.json", serde_json::to_vec_pretty(&mcp).unwrap());
    bundle.refresh();
    bundle
}

fn snapshot_of(bundle: &Bundle) -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("state.db");
    std::fs::write(&file, bundle.get("state.db").unwrap()).unwrap();
    let conn = Connection::open(&file).unwrap();
    (dir, conn)
}

fn imported(world: &World, bundle: &Bundle, replace: bool) -> Report {
    let tar = world.tar(bundle);
    import(&world.db, &tar, replace, world.target(), NOW).unwrap()
}

fn refused(result: Result<Report, ImportError>) -> Report {
    match result {
        Err(ImportError::Refused(report)) => *report,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn bad(result: Result<Report, ImportError>) -> String {
    match result {
        Err(ImportError::Bad(why)) => why,
        other => panic!("expected a bad bundle, got {other:?}"),
    }
}

fn table<'a>(report: &'a Report, name: &str) -> &'a vigie_import::report::TableCount {
    report
        .tables
        .iter()
        .find(|t| t.table == name)
        .unwrap_or_else(|| panic!("no count for {name}"))
}

#[test]
fn a_fixture_bundle_imports_with_equal_per_table_counts_and_equal_reads() {
    let world = World::new();
    let bundle = fixture_bundle();
    let (_keep, snap) = snapshot_of(&bundle);
    let report = imported(&world, &bundle, false);
    assert!(report.ok, "{report:?}");
    assert_eq!(report.workspace, HOME);
    assert_eq!(report.source.user_version, 37);
    assert_eq!(report.source.taken_ts, TAKEN);

    let w = |sql: &str| -> i64 { snap.query_row(sql, [HOME], |r| r.get(0)).unwrap() };
    for (vigie, sql) in [
        ("todos", "SELECT count(*) FROM todos WHERE workspace=?"),
        (
            "todo_events",
            "SELECT count(*) FROM todo_events WHERE workspace=?",
        ),
        (
            "todo_sources",
            "SELECT count(*) FROM todo_sources WHERE workspace=?",
        ),
        (
            "todo_tickets",
            "SELECT count(*) FROM todo_subjects WHERE workspace=?",
        ),
        (
            "todo_followups",
            "SELECT count(*) FROM todo_followups WHERE workspace=?",
        ),
        (
            "reply_drafts",
            "SELECT count(*) FROM reply_drafts WHERE workspace=?",
        ),
        ("todos_fts", "SELECT count(*) FROM todos WHERE workspace=?"),
        (
            "scout_scans",
            "SELECT count(*) FROM scout_scans WHERE workspace=?",
        ),
        (
            "scout_cursors",
            "SELECT count(*) FROM scout_cursors WHERE workspace=?",
        ),
        (
            "scout_seen",
            "SELECT count(*) FROM scout_seen WHERE workspace=?",
        ),
        (
            "source_icons",
            "SELECT count(*) FROM source_icons WHERE workspace=?",
        ),
        (
            "schedules",
            "SELECT count(*) FROM crons WHERE workspace=? AND (name LIKE 'scout-scan:%' OR name='notify-sync')",
        ),
    ] {
        let count = table(&report, vigie);
        assert_eq!(count.source, w(sql), "{vigie}");
        assert_eq!(count.imported, count.source, "{vigie}");
        assert_eq!(count.skipped, 0, "{vigie}");
        assert!(count.ok, "{vigie}");
        if ![
            "schedules",
            "todos",
            "todos_fts",
            "todo_tickets",
            "todo_events",
        ]
        .contains(&vigie)
        {
            assert_eq!(world.count(vigie), count.imported, "{vigie}");
        }
    }
    // The host's two waiting proposals carry the same evidence: the first is recorded, the second is held by it.
    let proposals = table(&report, "todo_proposals");
    assert_eq!(
        (
            proposals.source,
            proposals.imported,
            proposals.skipped,
            proposals.ok
        ),
        (2, 1, 1, true)
    );
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.starts_with("todo_proposals: 1 row(s) not recorded")),
        "{:?}",
        report.notes
    );
    assert_eq!(table(&report, "todos").imported, 15);
    assert_eq!(world.count("todos"), 16);
    assert_eq!(world.count("todos_fts"), 16);
    assert_eq!(world.count("todo_events"), 25);
    assert_eq!(world.count("todo_tickets"), 3);
    assert_eq!(table(&report, "prompt_overrides").imported, 1);
    assert_eq!(table(&report, "secrets").imported, 2);
    assert_eq!(table(&report, "settings").imported, 5);
    assert_eq!(table(&report, "id_seq").imported, 1);

    assert_eq!(report.behaviour.len(), 12);
    assert!(
        report.behaviour.iter().all(|r| r.ok),
        "{:?}",
        report.behaviour
    );
    assert!(
        report.integrity.iter().all(|c| c.ok),
        "{:?}",
        report.integrity
    );
}

#[test]
fn the_tables_follow_their_rules() {
    let world = World::new();
    // rows the boot wrote: one is replaced by key, the other stays
    world.db.conn().execute_batch(
        "INSERT INTO schedules (name, action, schedule) VALUES ('notify-sync', 'notify.sync', '*/1 * * * *'), ('vigie-backup', 'vigie.backup', '30 3 * * *');
         INSERT INTO settings (id, value, updated_ts) VALUES ('scout.model', 'mimic/boot', 0), ('replies.model', 'mimic/boot', 0);",
    ).unwrap();
    imported(&world, &fixture_bundle(), false);
    let db = world.db.conn();
    let one = |sql: &str| -> Value {
        db.query_row(sql, [], |r| r.get::<_, rusqlite::types::Value>(0))
            .map(|v| match v {
                rusqlite::types::Value::Null => Value::Null,
                rusqlite::types::Value::Integer(i) => json!(i),
                rusqlite::types::Value::Real(f) => json!(f),
                rusqlite::types::Value::Text(t) => json!(t),
                rusqlite::types::Value::Blob(b) => json!(b.len()),
            })
            .unwrap()
    };
    // ids are kept, so the journal order holds
    assert_eq!(one("SELECT min(id) FROM todo_events"), json!(1));
    // links: the ticket's own close time, open when open, the import's time for a ticket the snapshot lacks
    assert_eq!(
        one("SELECT closed_ts FROM todo_tickets WHERE slug='fix-x'"),
        Value::Null
    );
    assert_eq!(
        one("SELECT closed_ts FROM todo_tickets WHERE slug='fix-y'"),
        json!(TAKEN - 2.0 * 86_400.0)
    );
    assert_eq!(
        one("SELECT closed_ts FROM todo_tickets WHERE slug='gone'"),
        json!(NOW)
    );
    assert_eq!(
        one("SELECT count(*) FROM todo_tickets WHERE workspace='/work/api'"),
        json!(3)
    );
    // a waiting proposal arrives as a to-do under its own id, recorded by its proposer, created when it was proposed
    assert_eq!(
        one(
            "SELECT title || '|' || level || '|' || state || '|' || recorded_by || '|' || text || '|' || source || '|' || channel FROM todos WHERE id = 'B0'"
        ),
        json!("Proposal five|HIGH|new|scout|quoted evidence|slack|slack")
    );
    assert_eq!(
        one("SELECT created_ts FROM todos WHERE id = 'B0'"),
        json!(TAKEN - 86_400.0)
    );
    assert_eq!(
        one("SELECT count(*) FROM todo_events WHERE todo_id = 'B0'"),
        json!(1)
    );
    // id_seq is W's, not the other workspace's
    assert_eq!(one("SELECT last FROM id_seq WHERE one=1"), json!(120));
    // only the prompts Vigie ships (the host's `todo-triage` and the retired `voice` are not), only W's picked settings, the model from the workspace row
    assert_eq!(
        one("SELECT group_concat(id) FROM (SELECT id FROM prompt_overrides ORDER BY id)"),
        json!("reply-draft")
    );
    assert_eq!(
        one("SELECT group_concat(id) FROM (SELECT id FROM settings ORDER BY id)"),
        json!("models.default,replies.model,scout.fetch-limit,scout.model,vocab.state.todo.new")
    );
    assert_eq!(
        one("SELECT value FROM settings WHERE id='scout.model'"),
        json!("mimic/auto")
    );
    assert_eq!(
        one("SELECT value FROM settings WHERE id='models.default'"),
        json!("mimic/auto")
    );
    // secrets: the sealed bytes as they were, nothing opened; the unrelated one and Slack's user token (Slack is read
    // through its MCP server now) stay behind
    assert_eq!(
        one(
            "SELECT group_concat(scope || '/' || name) FROM (SELECT scope, name FROM secrets ORDER BY scope, name)"
        ),
        json!("perso/NTFY_TOKEN,work/SCOUT_GMAIL_WORK_CLIENT")
    );
    assert_eq!(
        db.query_row(
            "SELECT sealed FROM secrets WHERE name='NTFY_TOKEN'",
            [],
            |r| r.get::<_, Vec<u8>>(0)
        )
        .unwrap(),
        b"-----sealed NTFY_TOKEN-----".to_vec()
    );
    // schedules: action and argument from the name, Paris, the expression as it is, next_run from cron_schedule
    let row = |name: &str| -> ScheduleRow {
        db.query_row(
            "SELECT action, arg, schedule, tz, enabled, next_run, last_fire_ts, last_result FROM schedules WHERE name=?",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
        )
        .unwrap()
    };
    assert_eq!(
        row("scout-scan:slack"),
        (
            "scout.scan".into(),
            Some("slack".into()),
            "*/10 * * * *".into(),
            "Europe/Paris".into(),
            1,
            Some(TAKEN + 120.0),
            Some(TAKEN - 300.0),
            Some("ok".into())
        )
    );
    assert_eq!(row("scout-scan:gmail-work").4, 0);
    assert_eq!(row("scout-scan:gmail-work").5, None);
    assert_eq!(row("notify-sync").0, "notify.sync");
    assert_eq!(row("notify-sync").1, None);
    assert_eq!(row("notify-sync").5, Some(TAKEN + 60.0));
    assert_eq!(
        one("SELECT count(*) FROM schedules WHERE name='daily-digest'"),
        json!(0)
    );
    // the boot's own row survives beside them, and the one the import wrote replaced the boot's by key
    assert_eq!(one("SELECT count(*) FROM schedules"), json!(4));
    assert_eq!(
        one("SELECT schedule FROM schedules WHERE name='vigie-backup'"),
        json!("30 3 * * *")
    );
    // FTS is rebuilt: a word of a title finds its to-do, a sender finds the to-do it wrote
    assert_eq!(
        one("SELECT count(*) FROM todos_fts WHERE todos_fts MATCH 'stripe'"),
        json!(1)
    );
    assert_eq!(
        one(
            "SELECT count(*) FROM todos_fts WHERE todos_fts MATCH 'senders:landlord OR senders:maman'"
        ),
        json!(1)
    );
    // meta, written last
    assert_eq!(
        one("SELECT value FROM meta WHERE key='import_workspace'"),
        json!(HOME)
    );
    assert_eq!(
        one("SELECT value FROM meta WHERE key='import_user_version'"),
        json!("37")
    );
    assert_eq!(
        one("SELECT length(value) FROM meta WHERE key='import_source_sha256'"),
        json!(64)
    );
    assert_eq!(
        one("SELECT value FROM meta WHERE key='imported_ts'"),
        json!(vigie_core::json::js_number(NOW))
    );
    let counts: Value = serde_json::from_str(
        one("SELECT value FROM meta WHERE key='import_counts'")
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(counts["todos"], 15);
    assert_eq!(counts["scout_seen"], 50);
    // the import adds no pause: the scouts run
    assert_eq!(one("SELECT count(*) FROM scout_pauses"), json!(0));
    // the write counted as a change for the Inbox's stream
    assert_eq!(one("SELECT n FROM generation WHERE one=1"), json!(1));
}

#[test]
fn the_files_are_written_0600_by_their_rules() {
    let world = World::new();
    let report = imported(&world, &fixture_bundle(), false);
    let mode = |file: &str| {
        std::fs::metadata(world.dir.path().join(file))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    for file in [
        "config/mcp.json",
        "config/channels.json",
        "state/mimic-key",
        "state/slack-pace.json",
        "state/slack-prefilter.jsonl",
        "state/ntfy-log.jsonl",
        "state/ntfy-cursor",
        "state/slack-threads/inbox.json",
        "state/scout-failing/slack.json",
    ] {
        assert_eq!(mode(file), 0o600, "{file}");
        assert!(
            report
                .files
                .iter()
                .any(|f| f.path == file && f.action == "write"),
            "{file} not in {:?}",
            report.files
        );
    }
    // the other workspace's files do not come
    assert!(
        !world
            .dir
            .path()
            .join("state/scout-failing/%2Fwork%2Fapi~slack.json")
            .exists()
    );
    assert_eq!(
        std::fs::read_dir(world.dir.path().join("state/slack-threads"))
            .unwrap()
            .count(),
        1
    );
    assert_eq!(
        std::fs::read_dir(world.dir.path().join("state/scout-failing"))
            .unwrap()
            .count(),
        1
    );
    assert_eq!(
        world.read("state/scout-failing/slack.json"),
        b"{\"head\":\"m1\",\"scans\":2}\n"
    );
    assert_eq!(
        world.read("state/slack-threads/inbox.json"),
        b"{\"C1:1.1\":1799000000}\n"
    );
    assert_eq!(world.read("state/ntfy-cursor"), b"1799999000\n");
    assert_eq!(world.read("state/mimic-key"), b"mimic-key-of-the-fixture\n");
    // channels.json is scout.json as it was
    assert_eq!(
        world.read("config/channels.json"),
        fixture_bundle().get("scout.json").unwrap()
    );
    for f in report.files.iter().filter(|f| f.action == "write") {
        let size = std::fs::metadata(world.dir.path().join(&f.path))
            .unwrap()
            .len();
        assert_eq!(f.bytes, size, "{}", f.path);
    }
}

#[test]
fn mcp_json_keeps_the_five_servers_and_drops_what_is_the_hosts() {
    let world = World::new();
    let report = imported(&world, &fixture_bundle(), false);
    let mcp: Value = serde_json::from_slice(&world.read("config/mcp.json")).unwrap();
    let servers = mcp["mcpServers"].as_object().unwrap();
    assert_eq!(
        servers.keys().cloned().collect::<Vec<_>>(),
        [
            "google-workspace",
            "google-perso",
            "whatsapp",
            "imessage",
            "slack"
        ]
    );
    // the managed Authorization is gone (and `headers` with it when it was the only one); `oauth` stays as a marker
    assert_eq!(
        servers["google-workspace"],
        json!({"type": "http", "url": "https://gw.example/mcp", "oauth": {}})
    );
    assert_eq!(
        servers["google-perso"],
        json!({"type": "http", "url": "https://gp.example/mcp", "oauth": {}})
    );
    // a header a person wrote stays
    assert_eq!(
        servers["whatsapp"]["headers"],
        json!({"Authorization": "!sops -d wa.json", "CF-Access-Client-Id": "!sops -d cf.json"})
    );
    assert_eq!(
        servers["imessage"]["headers"],
        json!({"CF-Access-Client-Id": "!sops -d cf.json"})
    );
    // Slack's app is the only client its server takes: its oauth stays whole but for the host's callback port, and the
    // managed Authorization goes
    assert_eq!(
        servers["slack"],
        json!({"type": "http", "url": "https://mcp.slack.com/mcp", "oauth": {
            "clientId": "1234.5678",
            "clientSecret": "!sops -d slack-secret.json",
            "scopes": ["search:read.public", "chat:write"],
        }})
    );
    // the other client ids are the host's registration: dropped, and the report says for which server
    let dropped = report
        .notes
        .iter()
        .find(|n| n.contains("oauth.clientId dropped for "))
        .unwrap();
    assert!(
        dropped.contains("oauth.clientId dropped for google-workspace:"),
        "{dropped}"
    );
    assert!(!dropped.contains("slack"), "{dropped}");
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("1 server(s) not carried over"))
    );
}

#[test]
fn mimic_key_and_address_are_written_unless_vigie_json_sets_its_own() {
    // the config a fresh `vigie init` leaves: its default address is no choice of its own
    let world = World::new();
    let mut bundle = fixture_bundle();
    bundle.edit_manifest(|m| m["mimic"] = json!({"url": "http://mimic.example:9000"}));
    std::fs::write(
        world.config.vigie_json(),
        vigie_core::config::Config::default().to_text().unwrap(),
    )
    .unwrap();
    let report = imported(&world, &bundle, false);
    let config: Value = serde_json::from_slice(&world.read("config/vigie.json")).unwrap();
    assert_eq!(config["mimic"]["url"], "http://mimic.example:9000");
    assert_eq!(config["listen"], "127.0.0.1:8790");
    assert_eq!(world.read("state/mimic-key"), b"mimic-key-of-the-fixture\n");
    assert!(
        report
            .files
            .iter()
            .any(|f| f.path == "config/vigie.json" && f.action == "write")
    );

    // the server case: vigie.json names another address, which is kept with the key, and said
    let world = World::new();
    let mut config = vigie_core::config::Config::default();
    config.mimic.url = "http://tailnet-mimic:8787".to_owned();
    std::fs::write(world.config.vigie_json(), config.to_text().unwrap()).unwrap();
    std::fs::write(world.state.mimic_key_file(), b"the server's key").unwrap();
    let report = imported(&world, &bundle, false);
    let kept: Value = serde_json::from_slice(&world.read("config/vigie.json")).unwrap();
    assert_eq!(kept["mimic"]["url"], "http://tailnet-mimic:8787");
    assert_eq!(world.read("state/mimic-key"), b"the server's key");
    assert!(
        report
            .files
            .iter()
            .any(|f| f.path == "state/mimic-key" && f.action == "keep")
    );
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("sets its own mimic.url")),
        "{:?}",
        report.notes
    );
}

#[test]
fn a_dry_run_leaves_no_database_no_file_and_no_temp_dir_behind() {
    let world = World::new();
    let bundle = fixture_bundle();
    let tar = world.tar(&bundle);
    let report = dry_run(&tar, world.target(), NOW).unwrap();
    assert!(report.ok && report.dry_run, "{report:?}");
    assert_eq!(report.behaviour.len(), 12);
    assert!(report.tables.iter().all(|t| t.ok));
    assert_eq!(table(&report, "todos").imported, 15);
    // Vigie's own db and files are as they were
    assert_eq!(world.count("todos"), 0);
    assert_eq!(world.count("todo_events"), 0);
    let held: i64 = world
        .db
        .conn()
        .query_row(
            "SELECT count(*) FROM meta WHERE key NOT LIKE 'migration_%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(held, 0);
    assert!(!world.config.mcp_json().exists());
    assert!(!world.state.mimic_key_file().exists());
    assert!(world.leftovers().is_empty(), "{:?}", world.leftovers());
    let names: Vec<String> = std::fs::read_dir(world.state.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".db"))
        .collect();
    assert!(names.iter().all(|n| n.starts_with("vigie.db")), "{names:?}");
    // the files it lists are the ones a real import writes, with the sizes it writes them
    let real = World::new();
    let done = imported(&real, &bundle, false);
    let listed = |r: &Report| {
        r.files
            .iter()
            .map(|f| (f.path.clone(), f.bytes, f.action.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(listed(&report), listed(&done));
}

#[test]
fn config_only_writes_the_preflights_files_and_no_row_and_the_import_still_runs_after() {
    let world = World::new();
    let mut bundle = fixture_bundle();
    bundle.edit_manifest(|m| m["mimic"] = json!({"url": "http://mimic.example:9000"}));
    let tar = world.tar(&bundle);
    let report = config_only(&tar, world.target()).unwrap();
    assert!(
        report.ok && report.config_only && !report.dry_run,
        "{report:?}"
    );
    assert!(report.tables.is_empty() && report.behaviour.is_empty());
    let mut written: Vec<&str> = report.files.iter().map(|f| f.path.as_str()).collect();
    written.sort_unstable();
    assert_eq!(
        written,
        ["config/mcp.json", "config/vigie.json", "state/mimic-key"]
    );
    assert!(
        report.notes.iter().all(|n| !n.starts_with("state:")),
        "{:?}",
        report.notes
    );
    assert_eq!(world.read("state/mimic-key"), b"mimic-key-of-the-fixture\n");
    let mcp: Value = serde_json::from_slice(&world.read("config/mcp.json")).unwrap();
    assert_eq!(mcp["mcpServers"].as_object().unwrap().len(), 5);
    let config: Value = serde_json::from_slice(&world.read("config/vigie.json")).unwrap();
    assert_eq!(config["mimic"]["url"], "http://mimic.example:9000");
    // no row, no other file: the host's import later runs as on a fresh Vigie, the logins kept
    assert_eq!(world.count("todos"), 0);
    assert!(!world.config.channels_json().exists());
    assert!(!world.dir.path().join("state/ntfy-cursor").exists());
    std::fs::write(world.state.path().join("mcp-auth.json"), b"{\"tokens\":1}").unwrap();
    let done = imported(&world, &bundle, false);
    assert!(done.ok, "{done:?}");
    assert_eq!(table(&done, "todos").imported, 15);
    assert_eq!(world.read("state/mcp-auth.json"), b"{\"tokens\":1}");
}

#[test]
fn a_dry_run_works_on_a_database_that_is_not_empty() {
    let world = World::new();
    let bundle = fixture_bundle();
    imported(&world, &bundle, false);
    let report = dry_run(&world.tar(&bundle), world.target(), NOW).unwrap();
    assert!(report.ok, "{report:?}");
    assert_eq!(world.count("todos"), 16);
}

#[test]
fn a_database_that_is_not_empty_is_refused_unless_replace_is_asked() {
    let world = World::new();
    let bundle = fixture_bundle();
    imported(&world, &bundle, false);
    let report = refused(import(
        &world.db,
        &world.tar(&bundle),
        false,
        world.target(),
        NOW,
    ));
    assert!(!report.ok);
    let error = report.error.clone().unwrap();
    assert!(
        error.contains("not empty") && error.contains("replace"),
        "{error}"
    );
    let held: Vec<(&str, i64)> = report
        .non_empty
        .iter()
        .map(|n| (n.table.as_str(), n.rows))
        .collect();
    assert!(held.contains(&("todos", 16)), "{held:?}");
    assert!(held.contains(&("meta.imported_ts", 1)), "{held:?}");
    assert_eq!(world.count("todos"), 16);
    // a database whose only rows are the boot's is empty: pauses, the schedules and settings do not count
    let fresh = World::new();
    fresh
        .db
        .conn()
        .execute(
            "INSERT INTO settings (id, value, updated_ts) VALUES ('x','y',0)",
            [],
        )
        .unwrap();
    fresh
        .db
        .conn()
        .execute(
            "INSERT INTO inbox_events (id, type, received_ts) VALUES ('e','ping',0)",
            [],
        )
        .unwrap();
    imported(&fresh, &bundle, false);
}

#[test]
fn replace_backs_up_clears_what_the_import_owns_and_imports_again() {
    let world = World::new();
    let bundle = fixture_bundle();
    imported(&world, &bundle, false);
    // what Vigie did since: a to-do, an outbox row, an inbox event, a login file, a pause
    vigie_testkit::seeds::add(&world.db, "added after the first import", NOW);
    world
        .db
        .conn()
        .execute(
            "INSERT INTO inbox_events (id, type, received_ts) VALUES ('e1','ping',1)",
            [],
        )
        .unwrap();
    world
        .db
        .conn()
        .execute(
            "INSERT INTO scout_pauses (reason, since_ts) VALUES ('stopped', 1)",
            [],
        )
        .unwrap();
    std::fs::write(world.state.path().join("mcp-auth.json"), b"{\"tokens\":1}").unwrap();
    let moved = world.count("todos");
    assert_eq!(moved, 17);

    let report = imported(&world, &bundle, true);
    assert!(report.ok && report.replace, "{report:?}");
    assert_eq!(world.count("todos"), 16);
    assert_eq!(world.count("todos_fts"), 16);
    assert_eq!(world.count("inbox_events"), 0);
    // kept: the pauses, the login file; the outbox holds only the one change the import itself queued
    let pauses: i64 = world
        .db
        .conn()
        .query_row("SELECT count(*) FROM scout_pauses", [], |r| r.get(0))
        .unwrap();
    assert_eq!(pauses, 1);
    assert_eq!(world.read("state/mcp-auth.json"), b"{\"tokens\":1}");
    let outbox: Vec<String> = world
        .db
        .conn()
        .prepare("SELECT type FROM outbox")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(outbox, ["todos.changed"]);

    // the backup is the database as it stood, 0600, and a second replace writes a second one beside it
    let backup = world.state.path().join("vigie.db.backup");
    assert_eq!(
        std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let old = Connection::open(&backup).unwrap();
    assert_eq!(
        old.query_row("SELECT count(*) FROM todos", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        17
    );
    assert!(
        report
            .files
            .iter()
            .any(|f| f.path == "state/vigie.db.backup")
    );
    imported(&world, &bundle, true);
    assert!(world.state.path().join("vigie.db.backup-2").exists());
    assert_eq!(world.count("todos"), 16);
}

#[test]
fn a_schema_that_is_not_the_one_read_is_refused_naming_the_table_and_the_column() {
    let world = World::new();
    let mut bundle = fixture_bundle();
    bundle.edit_db(|c| {
        c.execute_batch(
            "ALTER TABLE todos DROP COLUMN due_ts; ALTER TABLE todo_events ADD COLUMN extra TEXT;",
        )
        .unwrap();
    });
    let report = refused(import(
        &world.db,
        &world.tar(&bundle),
        false,
        world.target(),
        NOW,
    ));
    let error = report.error.clone().unwrap();
    assert!(error.contains("todos.due_ts missing"), "{error}");
    assert!(error.contains("1 more"), "{error}");
    let found: Vec<(&str, &str, &str)> = report
        .schema
        .iter()
        .map(|m| (m.table.as_str(), m.column.as_str(), m.problem.as_str()))
        .collect();
    assert_eq!(
        found,
        [
            ("todos", "due_ts", "missing"),
            ("todo_events", "extra", "unexpected")
        ]
    );
    assert_eq!(world.count("todos"), 0);

    // a column of another type, and a table that is not there
    let mut bundle = fixture_bundle();
    bundle.edit_db(|c| {
        c.execute_batch("DROP TABLE scout_seen; ALTER TABLE secrets RENAME COLUMN hint TO note;")
            .unwrap();
    });
    let report = refused(import(
        &world.db,
        &world.tar(&bundle),
        false,
        world.target(),
        NOW,
    ));
    let found: Vec<(&str, &str, &str)> = report
        .schema
        .iter()
        .map(|m| (m.table.as_str(), m.column.as_str(), m.problem.as_str()))
        .collect();
    assert_eq!(
        found,
        [
            ("scout_seen", "", "table missing"),
            ("secrets", "hint", "missing"),
            ("secrets", "note", "unexpected")
        ]
    );

    // what the host adds elsewhere does not matter: a new column on a table the import only looks things up in
    let mut bundle = fixture_bundle();
    bundle.edit_db(|c| {
        c.execute_batch("ALTER TABLE subjects ADD COLUMN merged_ts REAL; ALTER TABLE workspaces ADD COLUMN pane TEXT; CREATE TABLE vigie_inbox (id TEXT);").unwrap();
    });
    assert!(imported(&world, &bundle, false).ok);
}

#[test]
fn another_workspaces_rows_are_refused_with_the_counts_per_workspace_and_table() {
    let world = World::new();
    let mut bundle = fixture_bundle();
    bundle.edit_db(|c| {
        c.execute_batch(&format!(
            "INSERT INTO todos (workspace, id, text, source, state, created_ts, updated_ts) VALUES ('{OTHER}', 'ZZ1', 't', 'panel', 'new', 1, 1), ('{OTHER}', 'ZZ2', 't', 'panel', 'new', 1, 1);
             INSERT INTO scout_seen (workspace, source, msg_id, seen_ts) VALUES ('{OTHER}', 'slack', 'm1', 1);
             INSERT INTO scout_cursors (workspace, source, scope, cursor, updated_ts) VALUES ('/third', 'slack', 'all', '1', 1);"
        ))
        .unwrap();
    });
    let report = refused(import(
        &world.db,
        &world.tar(&bundle),
        false,
        world.target(),
        NOW,
    ));
    let found: Vec<(String, String, i64)> = report
        .workspaces
        .iter()
        .map(|f| (f.workspace.clone(), f.table.clone(), f.rows))
        .collect();
    assert_eq!(
        found,
        [
            (OTHER.to_owned(), "todos".to_owned(), 2),
            ("/third".to_owned(), "scout_cursors".to_owned(), 1),
            (OTHER.to_owned(), "scout_seen".to_owned(), 1),
        ]
    );
    let error = report.error.unwrap();
    assert!(
        error.contains("workspaces other than /work/api") && error.contains("/work/web todos 2"),
        "{error}"
    );
    assert_eq!(world.count("todos"), 0);
}

#[test]
fn a_read_that_differs_from_the_snapshots_own_refuses_and_rolls_everything_back() {
    let world = World::new();
    let mut bundle = fixture_bundle();
    bundle.edit_expected(|v| {
        let ids = v["reads"][5]["ids"].as_array_mut().unwrap();
        ids.swap(0, 1);
        v["reads"][2]["total"] = json!(999);
    });
    let report = refused(import(
        &world.db,
        &world.tar(&bundle),
        false,
        world.target(),
        NOW,
    ));
    let differing: Vec<(&str, Vec<&str>)> = report
        .behaviour
        .iter()
        .filter(|r| !r.ok)
        .map(|r| {
            (
                r.read.as_str(),
                r.differs.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    assert_eq!(
        differing,
        [("band-hand", vec!["total"]), ("sort-title", vec!["ids"])]
    );
    assert!(
        report
            .error
            .unwrap()
            .contains("read band-hand differs in total")
    );
    assert!(report.tables.iter().all(|t| t.ok));
    // one transaction: nothing of it is left, and nothing was written beside it
    assert_eq!(world.count("todos"), 0);
    assert_eq!(world.count("secrets"), 0);
    assert!(!world.config.mcp_json().exists());
    let meta: i64 = world
        .db
        .conn()
        .query_row(
            "SELECT count(*) FROM meta WHERE key NOT LIKE 'migration_%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(meta, 0);
    // the dry run answers the same refusal
    let dry = refused(dry_run(&world.tar(&bundle), world.target(), NOW));
    assert!(dry.dry_run && !dry.ok);
    assert_eq!(world.leftovers(), Vec::<String>::new());
}

#[test]
fn the_reads_the_importer_runs_are_the_ones_expected_json_names_by_words() {
    let world = World::new();
    let mut bundle = fixture_bundle();
    // words that find nothing change a read's answer: the importer takes the words from expected.json
    bundle.edit_expected(|v| v["reads"][6]["query"]["q"] = json!("calendar"));
    let report = refused(import(
        &world.db,
        &world.tar(&bundle),
        false,
        world.target(),
        NOW,
    ));
    assert!(
        report.behaviour.iter().any(|r| r.read == "q-1" && !r.ok),
        "{:?}",
        report.behaviour
    );
}

#[test]
fn a_manifest_may_list_every_file_it_carries_and_a_file_it_lacks_is_bad() {
    let world = World::new();
    let mut bundle = fixture_bundle();
    let expected = bundle.get("expected.json").unwrap().len();
    bundle.put("notes/readme.txt", b"not read".to_vec());
    bundle.edit_manifest(|m| {
        m["files"]["expected.json"] = json!(expected);
        m["files"]["notes/readme.txt"] = json!(8);
        m["files"]["manifest.json"] = json!(1);
    });
    assert!(imported(&world, &bundle, false).ok);
    let mut lacking = fixture_bundle();
    lacking.edit_manifest(|m| m["files"]["state/slack-pace.json.bak"] = json!(3));
    assert!(
        bad(dry_run(&world.tar(&lacking), world.target(), NOW))
            .contains("state/slack-pace.json.bak is not the size")
    );
}

#[test]
fn integrity_checks_fail_the_import_and_name_their_counts_only() {
    let world = World::new();
    let mut bundle = fixture_bundle();
    bundle.edit_db(|c| {
        c.execute_batch(&format!(
            "INSERT INTO todo_followups (workspace, todo_id, channel, msg_id, kind, spec, created_ts, updated_ts) VALUES ('{HOME}', 'nope', 'slack', 'm', 'decision', '{{}}', 1, 1);
             UPDATE id_seq SET last = 5 WHERE workspace = '{HOME}';"
        ))
        .unwrap();
    });
    let report = refused(import(
        &world.db,
        &world.tar(&bundle),
        false,
        world.target(),
        NOW,
    ));
    let failed: Vec<(&str, &str)> = report
        .integrity
        .iter()
        .filter(|c| !c.ok)
        .map(|c| (c.check.as_str(), c.detail.as_str()))
        .collect();
    assert_eq!(
        failed,
        [
            ("followups_have_a_todo", "1 without a to-do"),
            ("id_seq", "last 5, largest id 116")
        ]
    );
    assert_eq!(world.count("todo_followups"), 0);
}

#[test]
fn journal_rows_of_a_missing_to_do_are_skipped_and_counted() {
    let world = World::new();
    let mut bundle = fixture_bundle();
    bundle.edit_db(|c| {
        c.execute_batch(&format!(
            "INSERT INTO todo_events (workspace, todo_id, ts, state) VALUES ('{HOME}', 'gone1', 1, 'new'), ('{HOME}', 'gone2', 2, 'new');
             INSERT INTO todo_sources (workspace, todo_id, channel, msg_id) VALUES ('{HOME}', 'gone1', 'slack', 'x');"
        ))
        .unwrap();
    });
    let report = imported(&world, &bundle, false);
    assert!(report.ok);
    let events = table(&report, "todo_events");
    assert_eq!((events.skipped, events.ok), (2, true));
    assert_eq!(events.imported + events.skipped, events.source);
    assert_eq!(table(&report, "todo_sources").skipped, 1);
    assert!(
        report.notes.contains(
            &"todo_events: 2 row(s) point at a to-do the snapshot does not hold: skipped"
                .to_owned()
        ),
        "{:?}",
        report.notes
    );
    assert_eq!(world.count("todo_events"), events.imported + 1);
}

/// The snapshot's to-dos the user recorded under the former caller name `loup` arrive recorded by `user`, as
/// migration 8 renames a stored one; every other recorder arrives as it was.
#[test]
fn a_to_do_recorded_by_the_former_loup_caller_arrives_recorded_by_user() {
    let world = World::new();
    let mut bundle = fixture_bundle();
    let fixture = Fixture::default();
    let renamed = fixture.todos[0].id.clone();
    let kept = fixture.todos[1].id.clone();
    bundle.edit_db(|c| {
        c.execute(
            "UPDATE todos SET recorded_by = 'loup' WHERE id = ?1",
            [&renamed],
        )
        .unwrap();
    });
    assert!(imported(&world, &bundle, false).ok);
    let recorded_by = |id: &str| -> Option<String> {
        world
            .db
            .conn()
            .query_row("SELECT recorded_by FROM todos WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
    };
    assert_eq!(recorded_by(&renamed).as_deref(), Some("user"));
    assert_eq!(recorded_by(&kept), fixture.todos[1].recorded_by);
}

#[test]
fn a_bundle_that_is_not_a_bundle_is_bad() {
    let world = World::new();
    let target = || world.target();
    let write = |bytes: Vec<u8>| {
        let path = world.dir.path().join("bad.tar");
        std::fs::write(&path, bytes).unwrap();
        path
    };
    assert!(
        bad(import(
            &world.db,
            &write(b"this is not a tar archive at all".repeat(40)),
            false,
            target(),
            NOW
        ))
        .contains("tar")
    );
    assert!(
        bad(import(&world.db, &write(Vec::new()), false, target(), NOW))
            .contains("manifest.json is not in the bundle")
    );

    let mut missing = fixture_bundle();
    missing.drop_entry("state.db");
    assert!(
        bad(import(
            &world.db,
            &world.tar(&missing),
            false,
            target(),
            NOW
        ))
        .contains("state.db is not in the bundle")
    );
    let mut missing = fixture_bundle();
    missing.drop_entry("expected.json");
    assert!(
        bad(import(
            &world.db,
            &world.tar(&missing),
            false,
            target(),
            NOW
        ))
        .contains("expected.json is not in the bundle")
    );

    let mut tampered = fixture_bundle();
    tampered.put("state.db", {
        let mut bytes = tampered.get("state.db").unwrap().to_vec();
        bytes.extend_from_slice(b"x");
        bytes
    });
    assert!(
        bad(import(
            &world.db,
            &world.tar(&tampered),
            false,
            target(),
            NOW
        ))
        .contains("not the snapshot manifest.json hashes")
    );

    let mut sized = fixture_bundle();
    sized.edit_manifest(|m| m["files"]["mcp.json"] = json!(3));
    assert!(
        bad(import(&world.db, &world.tar(&sized), false, target(), NOW))
            .contains("mcp.json is not the size")
    );

    let mut versioned = fixture_bundle();
    versioned.edit_manifest(|m| m["user_version"] = json!(12));
    assert!(
        bad(import(
            &world.db,
            &world.tar(&versioned),
            false,
            target(),
            NOW
        ))
        .contains("user_version")
    );

    let mut json = fixture_bundle();
    json.put("manifest.json", b"{not json".to_vec());
    assert!(
        bad(import(&world.db, &world.tar(&json), false, target(), NOW))
            .contains("manifest.json is not what it should be")
    );

    let mut reads = fixture_bundle();
    reads.edit_expected(|v| {
        v["reads"].as_array_mut().unwrap().pop();
    });
    assert!(
        bad(import(&world.db, &world.tar(&reads), false, target(), NOW))
            .contains("read source-slack is missing")
    );
    let mut reads = fixture_bundle();
    reads.edit_expected(|v| v["reads"][0]["name"] = json!("anything"));
    assert!(
        bad(import(&world.db, &world.tar(&reads), false, target(), NOW))
            .contains("not one of the reads")
    );

    let mut scout = fixture_bundle();
    scout.put("scout.json", b"{nope".to_vec());
    scout.refresh();
    assert!(
        bad(import(&world.db, &world.tar(&scout), false, target(), NOW))
            .contains("scout.json is not JSON")
    );

    let not_a_db = {
        let mut b = fixture_bundle();
        b.put(
            "state.db",
            b"definitely not sqlite, but long enough to try to be one".repeat(100),
        );
        b.refresh();
        b
    };
    assert!(
        bad(import(
            &world.db,
            &world.tar(&not_a_db),
            false,
            target(),
            NOW
        ))
        .contains("state.db")
    );
    assert_eq!(world.count("todos"), 0);
    assert!(world.leftovers().is_empty(), "{:?}", world.leftovers());
}

fn tar_with(entries: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    entries(&mut builder);
    builder.into_inner().unwrap()
}

#[test]
fn a_link_a_path_out_of_the_bundle_or_a_repeated_entry_is_bad() {
    let world = World::new();
    let base = fixture_bundle();
    let write = |bytes: Vec<u8>| {
        let path = world.dir.path().join("bad.tar");
        std::fs::write(&path, bytes).unwrap();
        path
    };
    let plain = |builder: &mut tar::Builder<Vec<u8>>| {
        for (name, bytes) in &base.entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(u64::try_from(bytes.len()).unwrap());
            header.set_mode(0o600);
            header.set_cksum();
            builder
                .append_data(&mut header, name, bytes.as_slice())
                .unwrap();
        }
    };
    let linked = tar_with(|b| {
        plain(b);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_cksum();
        b.append_link(&mut header, "state/ntfy-log.jsonl", "/etc/passwd")
            .unwrap();
    });
    assert!(
        bad(import(
            &world.db,
            &write(linked),
            false,
            world.target(),
            NOW
        ))
        .contains("not a plain file")
    );
    let twice = tar_with(|b| {
        plain(b);
        let mut header = tar::Header::new_gnu();
        header.set_size(2);
        header.set_cksum();
        b.append_data(&mut header, "mcp.json", &b"{}"[..]).unwrap();
    });
    assert!(
        bad(import(&world.db, &write(twice), false, world.target(), NOW))
            .contains("mcp.json is in the bundle twice")
    );
    // a name outside the bundle's is ignored; a path that climbs out of it is refused
    let outside = tar_with(|b| {
        plain(b);
        let mut header = tar::Header::new_gnu();
        header.set_size(1);
        header.set_cksum();
        b.append_data(&mut header, "elsewhere/readme", &b"x"[..])
            .unwrap();
    });
    assert!(
        import(&world.db, &write(outside), false, world.target(), NOW)
            .unwrap()
            .ok
    );
    let climbing = {
        let mut bytes = tar_with(|b| {
            let mut header = tar::Header::new_gnu();
            header.set_size(1);
            header.set_cksum();
            b.append_data(&mut header, "state/ok", &b"x"[..]).unwrap();
        });
        // the tar crate refuses to write `..`: put it in the header's bytes
        let at = bytes.windows(8).position(|w| w == b"state/ok").unwrap();
        bytes[at..at + 8].copy_from_slice(b"../x/ok\0");
        let mut header = tar::Header::new_old();
        header.as_mut_bytes().copy_from_slice(&bytes[..512]);
        header.set_cksum();
        bytes[..512].copy_from_slice(header.as_bytes());
        bytes
    };
    assert!(
        bad(import(
            &world.db,
            &write(climbing),
            false,
            world.target(),
            NOW
        ))
        .contains("unsafe path")
    );
}

#[test]
fn nothing_the_import_reports_carries_a_titles_or_a_messages_text() {
    let world = World::new();
    let fixture = Fixture::default();
    let report = imported(&world, &fixture.bundle(), false);
    let printed = serde_json::to_string_pretty(&report).unwrap();
    for t in &fixture.todos {
        assert!(!printed.contains(&t.title), "{}", t.title);
        assert!(!printed.contains(&t.text));
        assert!(!printed.contains(&t.note) || t.note.is_empty());
    }
    for s in &fixture.sources {
        assert!(!printed.contains(s.sender.as_deref().unwrap()));
    }
    // a refusal prints the same way
    let mut bundle = fixture.bundle();
    bundle.edit_expected(|v| v["reads"][0]["total"] = json!(1));
    let refusal = refused(import(
        &world.db,
        &world.tar(&bundle),
        true,
        world.target(),
        NOW,
    ));
    let printed = serde_json::to_string(&refusal).unwrap();
    for t in &fixture.todos {
        assert!(!printed.contains(&t.title), "{}", t.title);
    }
    for words in fixture.words {
        assert!(
            !printed.contains(&words),
            "the search words are not printed"
        );
    }
}

#[test]
#[ignore = "the live snapshot is the user's to run (C1): VIGIE_LIVE_BUNDLE=<a bundle built from a copy of it>"]
fn a_bundle_built_from_a_copy_of_the_live_snapshot_passes_the_dry_run() {
    let Ok(path) = std::env::var("VIGIE_LIVE_BUNDLE") else {
        panic!("set VIGIE_LIVE_BUNDLE to a bundle built from a copy of the live state.db");
    };
    let world = World::new();
    let report = dry_run(std::path::Path::new(&path), world.target(), NOW).unwrap();
    assert!(report.ok, "{report:?}");
    for count in &report.tables {
        assert!(count.ok, "{}", count.table);
    }
}
