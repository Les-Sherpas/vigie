//! The scout's settings provider (spec §1.5): `scout.source.<s>` switches a source on and off through
//! `scout enable/disable`'s store effects; the five channel rows (`scout.whatsapp`, `scout.imessage`, `scout.slack`,
//! `scout.ntfy-url`, `scout.ntfy-topic`) read and write `config/channels.json`; and the health's `scheduler` field
//! names the pauses that hold the scans.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use support::reqwest;

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use support::{Server, server_with};
use vigie_api::settings::row::config_set;
use vigie_api::settings::scout::ScoutSettings;
use vigie_api::settings::{Providers, SettingsProvider as _};
use vigie_api::{ApiDeps, app_with};
use vigie_core::{Env, FixedClock};
use vigie_db::testdb;
use vigie_scout::pauses;
use vigie_scout::row::find_row;
use vigie_scout::tracker::find_scout;

#[tokio::test]
async fn the_source_switch_turns_a_scout_and_its_schedule_row_on_and_off() {
    let s = server_with(Providers::default().with(Arc::new(ScoutSettings)));
    let on = s
        .put("/v1/settings/scout.source.slack", &json!({"value": "on"}))
        .await;
    assert_eq!(on.status, 200, "{}", on.text());
    assert!(find_scout(&s.deps.db(), "slack").unwrap().is_some());
    assert!(
        find_row(&s.deps.db(), "scout-scan:slack")
            .unwrap()
            .is_some()
    );
    let listed: Vec<Value> = s.get("/v1/scouts").await.json().as_array().unwrap().clone();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["source"], json!("slack"));

    let off = s
        .put("/v1/settings/scout.source.slack", &json!({"value": "off"}))
        .await;
    assert_eq!(off.status, 200, "{}", off.text());
    assert!(find_scout(&s.deps.db(), "slack").unwrap().is_none());
    assert!(
        find_row(&s.deps.db(), "scout-scan:slack")
            .unwrap()
            .is_none()
    );
    assert_eq!(s.get("/v1/scouts").await.json(), json!([]));

    let bad = s
        .put(
            "/v1/settings/scout.source.slack",
            &json!({"value": "maybe"}),
        )
        .await;
    assert_eq!(bad.status, 409, "{}", bad.text());
}

#[tokio::test]
async fn health_says_the_scheduler_is_paused_while_a_pause_is_held_and_running_once_none_is() {
    let s = server_with(Providers::default());
    let health = || async {
        reqwest::get(format!("{}/v1/health", s.base))
            .await
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    // A fresh Vigie scans from first boot.
    assert_eq!(health().await["scheduler"], json!("running"));
    pauses::insert(&s.deps.db(), "stopped", s.deps.now()).unwrap();
    assert_eq!(health().await["scheduler"], json!("paused: stopped"));
    pauses::delete(&s.deps.db(), "stopped").unwrap();
    assert_eq!(health().await["scheduler"], json!("running"));
}

// ── the five channel rows, over `config/channels.json` ──────────────────────────────────────────────────────────────

const CHANNEL_IDS: [&str; 5] = [
    "scout.whatsapp",
    "scout.imessage",
    "scout.slack",
    "scout.ntfy-url",
    "scout.ntfy-topic",
];

/// The API with the scout provider, its config dir a temp one holding `channels.json` (when `file` is given).
struct Channels {
    s: Server,
    dir: tempfile::TempDir,
}

fn channels(file: Option<&str>) -> Channels {
    let dir = tempfile::tempdir().unwrap();
    if let Some(text) = file {
        std::fs::write(dir.path().join("channels.json"), text).unwrap();
    }
    let deps = Arc::new(ApiDeps {
        db: Arc::new(Mutex::new(testdb())),
        clock: Arc::new(FixedClock::new(support::NOW)),
        env: Env::empty()
            .with("VIGIE_UNDER_TEST", "1")
            .with("VIGIE_CONFIG_DIR", dir.path().to_string_lossy()),
        tokens: support::tokens(),
    });
    let providers = Providers::default().with(Arc::new(ScoutSettings));
    let base = support::serve(app_with(Arc::clone(&deps), providers));
    Channels {
        s: Server { base, deps },
        dir,
    }
}

impl Channels {
    fn file(&self) -> PathBuf {
        self.dir.path().join("channels.json")
    }

    /// `channels.json` as JSON.
    fn config(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.file()).unwrap()).unwrap()
    }

    async fn rows(&self) -> Vec<Value> {
        let res = self.s.get("/v1/settings").await;
        assert_eq!(res.status, 200, "{}", res.text());
        res.json().as_array().unwrap().clone()
    }

    async fn row(&self, id: &str) -> Value {
        self.rows()
            .await
            .into_iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("no row {id}"))
    }

    async fn put(&self, id: &str, value: &str) -> support::Answer {
        self.s
            .put(&format!("/v1/settings/{id}"), &json!({"value": value}))
            .await
    }

    /// List `source`, as `vigie scout add --source` does.
    async fn list(&self, sources: &[&str]) {
        for source in sources {
            let res = self.put("scout.add", source).await;
            assert_eq!(res.status, 200, "{}", res.text());
        }
    }
}

fn ids_of(rows: &[Value]) -> Vec<&str> {
    rows.iter().map(|r| r["id"].as_str().unwrap()).collect()
}

const WHATSAPP_JID: &str = "33611112222@s.whatsapp.net";

#[tokio::test]
async fn the_five_rows_list_after_the_scout_limits_with_the_values_channels_json_holds() {
    let c = channels(Some(
        &json!({
            "whatsapp": {"chats": {WHATSAPP_JID: "Auntie Zelda", "44@s.whatsapp.net": "Mum"}},
            "imessage": {"chats": {"77": "Sis"}},
            "slack": {"channels": ["general", "C0123"]},
            "ntfy": {"url": "https://ntfy.example", "topic": "tp-secret", "token": "tk-left"},
        })
        .to_string(),
    ));
    c.list(&["whatsapp", "imessage"]).await;
    // A chat row shows only while its scout is on: WhatsApp's and Slack's are, iMessage's is listed and off.
    for source in ["whatsapp", "slack"] {
        let on = c.put(&format!("scout.source.{source}"), "on").await;
        assert_eq!(on.status, 200, "{}", on.text());
    }
    let rows = c.rows().await;
    let ids = ids_of(&rows);
    let from = ids
        .iter()
        .position(|i| *i == "scout.backfill-days")
        .unwrap();
    assert_eq!(ids[from + 1..from + 6], CHANNEL_IDS);
    assert_eq!(ids[from + 6], "prompt.reply-draft");
    let file = c.file().display().to_string();
    let by = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap();
    for (id, value) in [
        ("scout.whatsapp", "2 chats"),
        ("scout.imessage", "1 chats"),
        ("scout.slack", "2 channels"),
        ("scout.ntfy-url", "https://ntfy.example"),
    ] {
        let row = by(id);
        assert_eq!(row["value"], json!(value), "{id}");
        assert_eq!(row["source"], json!(file), "{id}");
        assert_eq!(row["section"], json!("Scout"), "{id}");
        assert_eq!(row["applies"], json!("live"), "{id}");
        assert_eq!(row["visible"], json!(id != "scout.imessage"), "{id}");
        assert_eq!(row["set"], json!(config_set(id)), "{id}");
        assert!(row.get("default").is_none(), "{id}");
    }
    assert_eq!(
        by("scout.whatsapp")["control"],
        json!({"k": "allowlist", "source": "whatsapp"})
    );
    assert_eq!(
        by("scout.imessage")["control"],
        json!({"k": "allowlist", "source": "imessage"})
    );
    assert_eq!(
        by("scout.slack")["control"],
        json!({"k": "allowlist", "source": "slack"})
    );
    assert_eq!(
        by("scout.whatsapp")["when"],
        json!({"id": "scout.source.whatsapp", "is": "on"})
    );
    assert_eq!(
        by("scout.slack")["when"],
        json!({"id": "scout.source.slack", "is": "on"})
    );
    assert_eq!(
        by("scout.ntfy-url")["control"],
        json!({"k": "text", "mono": true})
    );
    assert!(by("scout.ntfy-url").get("when").is_none());
    // The topic is a secret: never shown, set on stdin, shown while a server is set.
    let topic = by("scout.ntfy-topic");
    assert_eq!(topic["secret"], json!(true));
    assert_eq!(topic["value"], json!(null));
    assert_eq!(topic["visible"], json!(true));
    assert_eq!(
        topic["stdinSet"],
        json!(["config", "set", "--id", "scout.ntfy-topic", "--stdin"])
    );
    assert!(topic.get("set").is_none());
    assert_eq!(topic["source"], json!(file));
    // Private contacts and the topic stay out of every row.
    let all = Value::Array(rows.clone()).to_string();
    for private in [
        "Zelda",
        "33611112222",
        "Mum",
        "Sis",
        "C0123",
        "tp-secret",
        "tk-left",
    ] {
        assert!(!all.contains(private), "{private}");
    }
}

#[tokio::test]
async fn with_no_channels_json_the_rows_are_empty_a_source_not_listed_draws_none_and_the_topic_waits_for_a_server()
 {
    let c = channels(None);
    let rows = c.rows().await;
    let ids = ids_of(&rows);
    // Slack is listed by default; WhatsApp and iMessage are not.
    assert!(ids.contains(&"scout.slack"));
    assert!(!ids.contains(&"scout.whatsapp") && !ids.contains(&"scout.imessage"));
    assert_eq!(c.row("scout.slack").await["value"], json!("0 channels"));
    assert_eq!(c.row("scout.ntfy-url").await["value"], json!(""));
    assert_eq!(c.row("scout.ntfy-topic").await["visible"], json!(false));
    c.list(&["whatsapp", "imessage"]).await;
    assert_eq!(c.row("scout.whatsapp").await["value"], json!("0 chats"));
    assert_eq!(c.row("scout.imessage").await["value"], json!("0 chats"));
    assert!(!c.file().exists());

    assert_eq!(
        c.put("scout.ntfy-url", "https://ntfy.example").await.status,
        200
    );
    assert_eq!(c.row("scout.ntfy-topic").await["visible"], json!(true));
}

#[tokio::test]
async fn a_chat_row_is_written_only_while_its_source_is_listed_and_no_file_is_made_without() {
    let c = channels(None);
    let res = c
        .put("scout.whatsapp", &format!("+{WHATSAPP_JID} Mum"))
        .await;
    assert_eq!(res.status, 404, "{}", res.text());
    assert!(!c.file().exists());
    // The provider itself refuses, naming the verb that lists the source, should a write reach it.
    let e = ScoutSettings
        .set(
            &c.s.deps.db(),
            &c.s.deps.env,
            "scout.imessage",
            "+77 Sis",
            support::NOW,
        )
        .unwrap_err();
    assert_eq!(
        e.message(),
        "scout.imessage belongs to the imessage scout, which is not listed: vigie scout add --source imessage"
    );
    assert!(!c.file().exists());
}

#[tokio::test]
async fn a_whatsapp_chat_is_added_relabelled_and_dropped_in_channels_json_and_its_name_shows_nowhere()
 {
    let c = channels(Some(
        r#"{"ntfy": {"token": "tk-left"}, "extra": [1], "whatsapp": {"chats": {"1@s.whatsapp.net": "Dad"}, "note": "kept"}}"#,
    ));
    c.list(&["whatsapp"]).await;
    let add = c
        .put("scout.whatsapp", &format!("+{WHATSAPP_JID} Auntie Zelda"))
        .await;
    assert_eq!(add.status, 200, "{}", add.text());
    assert_eq!(add.json()["value"], json!("2 chats"));
    assert_eq!(
        c.config(),
        json!({
            "ntfy": {"token": "tk-left"},
            "extra": [1],
            "whatsapp": {
                "chats": {"1@s.whatsapp.net": "Dad", WHATSAPP_JID: "Auntie Zelda"},
                "note": "kept",
            },
        })
    );
    let mode = std::fs::metadata(c.file()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    // The same chat under a new label is one chat still.
    let relabel = c
        .put("scout.whatsapp", &format!("+{WHATSAPP_JID}  Zelda  "))
        .await;
    assert_eq!(relabel.json()["value"], json!("2 chats"));
    assert_eq!(
        c.config()["whatsapp"]["chats"][WHATSAPP_JID],
        json!("Zelda")
    );

    let all = c.s.get("/v1/settings").await.text() + &add.text();
    assert!(
        !all.contains("Zelda") && !all.contains("33611112222"),
        "{all}"
    );

    let drop = c.put("scout.whatsapp", &format!("-{WHATSAPP_JID}")).await;
    assert_eq!(drop.status, 200, "{}", drop.text());
    assert_eq!(drop.json()["value"], json!("1 chats"));
    assert_eq!(
        c.config()["whatsapp"]["chats"],
        json!({"1@s.whatsapp.net": "Dad"})
    );
    assert_eq!(c.config()["ntfy"], json!({"token": "tk-left"}));
}

#[tokio::test]
async fn a_chat_edit_that_is_no_edit_is_refused_without_naming_the_chat_and_leaves_the_file() {
    let c = channels(Some(r#"{"imessage": {"chats": {"77": "Sis"}}}"#));
    c.list(&["whatsapp", "imessage"]).await;
    let before = std::fs::read_to_string(c.file()).unwrap();
    for (id, value, words) in [
        (
            "scout.whatsapp",
            "33611112222",
            "scout.whatsapp takes +<chat id> <label> or -<chat id>",
        ),
        (
            "scout.whatsapp",
            "",
            "scout.whatsapp takes +<chat id> <label> or -<chat id>",
        ),
        (
            "scout.imessage",
            "+88",
            "scout.imessage needs a label after the chat id: +88 <label>",
        ),
        (
            "scout.whatsapp",
            "-33611112222@s.whatsapp.net",
            "scout.whatsapp has no such chat",
        ),
        ("scout.imessage", "-88", "scout.imessage has no such chat"),
    ] {
        let res = c.put(id, value).await;
        assert_eq!(res.status, 409, "{id} {value}: {}", res.text());
        let said = res.error();
        if value.starts_with('-') {
            assert_eq!(said, words);
            assert!(!said.contains("33611112222"));
        } else {
            assert_eq!(said, words, "{id} {value}");
        }
    }
    assert_eq!(std::fs::read_to_string(c.file()).unwrap(), before);
}

#[tokio::test]
async fn an_imessage_chat_is_added_and_dropped_as_a_whatsapp_one_is() {
    let c = channels(None);
    c.list(&["imessage"]).await;
    let add = c.put("scout.imessage", "+chat123 Sis").await;
    assert_eq!(add.status, 200, "{}", add.text());
    assert_eq!(add.json()["value"], json!("1 chats"));
    assert_eq!(
        c.config(),
        json!({"imessage": {"chats": {"chat123": "Sis"}}})
    );
    let drop = c.put("scout.imessage", "-chat123").await;
    assert_eq!(drop.json()["value"], json!("0 chats"));
    assert_eq!(c.config(), json!({"imessage": {"chats": {}}}));
}

#[tokio::test]
async fn slack_channels_are_added_once_dropped_by_name_and_taken_one_word_at_a_time() {
    let c = channels(Some(r#"{"slack": {"channels": ["general"]}}"#));
    assert_eq!(c.row("scout.slack").await["value"], json!("1 channels"));
    let add = c.put("scout.slack", "+C0123").await;
    assert_eq!(add.status, 200, "{}", add.text());
    assert_eq!(add.json()["value"], json!("2 channels"));
    // Adding one already there keeps one, moved to the end.
    let again = c.put("scout.slack", "+general").await;
    assert_eq!(again.json()["value"], json!("2 channels"));
    assert_eq!(
        c.config(),
        json!({"slack": {"channels": ["C0123", "general"]}})
    );
    let drop = c.put("scout.slack", "-C0123").await;
    assert_eq!(drop.json()["value"], json!("1 channels"));
    // Dropping one that is not there is no error: the list is as asked.
    assert_eq!(c.put("scout.slack", "-nope").await.status, 200);
    assert_eq!(c.config(), json!({"slack": {"channels": ["general"]}}));

    let before = std::fs::read_to_string(c.file()).unwrap();
    let labelled = c.put("scout.slack", "+secret channel").await;
    assert_eq!(labelled.status, 409, "{}", labelled.text());
    assert_eq!(
        labelled.error(),
        "a Slack channel is one word, its name or its id"
    );
    let bare = c.put("scout.slack", "general").await;
    assert_eq!(bare.status, 409);
    assert_eq!(bare.error(), "scout.slack takes +<channel> or -<channel>");
    assert_eq!(std::fs::read_to_string(c.file()).unwrap(), before);
}

#[tokio::test]
async fn the_ntfy_server_and_topic_are_set_kept_apart_and_emptied_one_by_one() {
    let c = channels(Some(
        r#"{"ntfy": {"token": "tk-left"}, "slack": {"channels": ["a"]}}"#,
    ));
    let url = c.put("scout.ntfy-url", " https://ntfy.example/ ").await;
    assert_eq!(url.status, 200, "{}", url.text());
    assert_eq!(url.json()["value"], json!("https://ntfy.example/"));
    let topic = c.put("scout.ntfy-topic", "tp-secret").await;
    assert_eq!(topic.status, 200, "{}", topic.text());
    assert_eq!(topic.json()["value"], json!(null));
    assert!(!topic.text().contains("tp-secret"));
    assert!(!c.s.get("/v1/settings").await.text().contains("tp-secret"));
    assert_eq!(
        c.config(),
        json!({
            "ntfy": {"token": "tk-left", "url": "https://ntfy.example/", "topic": "tp-secret"},
            "slack": {"channels": ["a"]},
        })
    );

    // Each is refused when it is not what it is: the file stays as it was.
    let before = std::fs::read_to_string(c.file()).unwrap();
    for (id, value, words) in [
        (
            "scout.ntfy-url",
            "ntfy.example",
            "scout.ntfy-url takes an http(s) URL, or empty to turn ntfy off",
        ),
        (
            "scout.ntfy-url",
            "ftp://x",
            "scout.ntfy-url takes an http(s) URL, or empty to turn ntfy off",
        ),
        (
            "scout.ntfy-url",
            "https://",
            "scout.ntfy-url takes an http(s) URL, or empty to turn ntfy off",
        ),
        (
            "scout.ntfy-url",
            "https://a b",
            "scout.ntfy-url takes an http(s) URL, or empty to turn ntfy off",
        ),
        (
            "scout.ntfy-topic",
            "two words",
            "the ntfy topic is one word",
        ),
    ] {
        let res = c.put(id, value).await;
        assert_eq!(res.status, 409, "{id} {value}: {}", res.text());
        assert_eq!(res.error(), words);
    }
    assert_eq!(std::fs::read_to_string(c.file()).unwrap(), before);

    // Empty turns ntfy off: the server leaves the file, the topic stays until it is emptied too.
    let off = c.put("scout.ntfy-url", "").await;
    assert_eq!(off.status, 200, "{}", off.text());
    assert_eq!(off.json()["value"], json!(""));
    assert_eq!(c.row("scout.ntfy-topic").await["visible"], json!(false));
    assert_eq!(
        c.config()["ntfy"],
        json!({"token": "tk-left", "topic": "tp-secret"})
    );
    assert_eq!(c.put("scout.ntfy-topic", "").await.status, 200);
    assert_eq!(c.config()["ntfy"], json!({"token": "tk-left"}));
}

#[tokio::test]
async fn no_channel_row_has_a_default_to_come_back_to_so_delete_is_refused_and_empty_is_the_reset()
{
    let original = json!({
        "whatsapp": {"chats": {"1@s.whatsapp.net": "Dad"}},
        "imessage": {"chats": {"77": "Sis"}},
        "slack": {"channels": ["general"]},
        "ntfy": {"url": "https://ntfy.example", "topic": "tp"},
    });
    let c = channels(Some(&original.to_string()));
    c.list(&["whatsapp", "imessage"]).await;
    let before = std::fs::read_to_string(c.file()).unwrap();
    for id in CHANNEL_IDS {
        let res = c.s.delete(&format!("/v1/settings/{id}")).await;
        assert_eq!(res.status, 409, "{id}: {}", res.text());
        assert_eq!(
            res.error(),
            format!("{id} has no default: config set --id {id} --value …")
        );
    }
    assert_eq!(std::fs::read_to_string(c.file()).unwrap(), before);
    // Emptying the two ntfy rows is how they go back to nothing.
    for id in ["scout.ntfy-url", "scout.ntfy-topic"] {
        assert_eq!(c.put(id, "").await.status, 200);
    }
    assert_eq!(c.config()["ntfy"], json!({}));
    assert_eq!(c.row("scout.ntfy-url").await["value"], json!(""));
}

#[tokio::test]
async fn a_channels_json_that_cannot_be_read_is_said_in_the_rows_refuses_every_write_and_stays_as_it_was()
 {
    for text in ["{", "[]", r#"{"whatsapp": []}"#, r#"{"ntfy": {"url": 3}}"#] {
        let c = channels(Some(text));
        c.list(&["whatsapp", "imessage"]).await;
        let path = c.file().display().to_string();
        let rows = c.rows().await;
        let by = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap().clone();
        for id in ["scout.whatsapp", "scout.imessage", "scout.slack"] {
            let value = by(id)["value"].as_str().unwrap().to_owned();
            assert!(
                value.starts_with(&format!("channels.json can't be read ({path} is malformed")),
                "{text} {id}: {value}"
            );
        }
        // The server is empty, its editor too: the error is never written back as the URL.
        let url = by("scout.ntfy-url");
        assert_eq!(url["value"], json!(""), "{text}");
        assert_eq!(url["draft"], json!(""), "{text}");
        assert!(
            url["note"]
                .as_str()
                .unwrap()
                .starts_with(&format!("channels.json can't be read ({path} is malformed")),
            "{text}: {url}"
        );
        assert!(
            url["note"]
                .as_str()
                .unwrap()
                .ends_with("Empty turns pushes off.")
        );
        assert_eq!(by("scout.ntfy-topic")["visible"], json!(false), "{text}");

        for (id, value) in [
            ("scout.whatsapp", "+1@s.whatsapp.net Mum"),
            ("scout.imessage", "+77 Sis"),
            ("scout.slack", "+general"),
            ("scout.ntfy-url", "https://ntfy.example"),
            ("scout.ntfy-topic", "tp"),
            ("scout.ntfy-url", ""),
        ] {
            let res = c.put(id, value).await;
            assert_eq!(res.status, 409, "{text} {id}: {}", res.text());
            assert!(
                res.error().starts_with(&format!("{path} is malformed")),
                "{text} {id}: {}",
                res.error()
            );
        }
        assert_eq!(std::fs::read_to_string(c.file()).unwrap(), text);
    }
}

#[tokio::test]
async fn a_channels_json_that_is_a_directory_is_an_io_failure_naming_it_on_every_write() {
    let c = channels(None);
    std::fs::create_dir(c.file()).unwrap();
    let rows = c.rows().await;
    let slack = rows.iter().find(|r| r["id"] == "scout.slack").unwrap();
    assert!(
        slack["value"]
            .as_str()
            .unwrap()
            .starts_with("channels.json can't be read ("),
        "{slack}"
    );
    for (id, value) in [
        ("scout.slack", "+general"),
        ("scout.ntfy-url", "https://ntfy.example"),
    ] {
        let res = c.put(id, value).await;
        assert_eq!(res.status, 500, "{id}: {}", res.text());
        assert!(
            res.error()
                .starts_with(&format!("{}: ", c.file().display())),
            "{id}: {}",
            res.error()
        );
    }
    assert!(c.file().is_dir());
}
