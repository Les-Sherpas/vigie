//! `config/channels.json`, Vigie's out-of-repo channel configuration:
//! the channel allowlists and the ntfy endpoint. A leftover ntfy `token` there is never read.
//!
//! The allowlists name private contacts, so they live outside the repository; nothing here writes to a channel. The
//! settings edit the file through [`edit_config`], one change at a time, every key it does not touch kept.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Map, Value};
use vigie_core::json::{dumps, js_trim};
use vigie_core::state::FILE_MODE;
use vigie_core::{ConfigDir, Env, Error};

/// `config/channels.json` of the config dir `env` names; read at each call.
pub fn config_path(env: &Env) -> Result<PathBuf, Error> {
    Ok(ConfigDir::resolve(env)?.channels_json())
}

/// One fetch batch when the workspace stores no `scout.fetch-limit`: one Gmail list page's worth, so a scan stays
/// under the per-minute query budget.
pub const FETCH_LIMIT: i64 = 50;
pub const TEXT_MAX: usize = 2000;

/// A chat allowlist: chat id → label.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Chats {
    pub chats: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Ntfy {
    pub url: Option<String>,
    pub topic: Option<String>,
}

/// The Slack pre-filter's allowlist: channel names or ids whose every message is kept.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Slack {
    pub channels: Option<Vec<String>>,
}

/// channels.json as read; keys it does not name are ignored here and kept by [`edit_config`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ScoutConfig {
    pub whatsapp: Option<Chats>,
    pub imessage: Option<Chats>,
    pub ntfy: Option<Ntfy>,
    pub slack: Option<Slack>,
}

fn malformed(path: &Path, why: impl std::fmt::Display) -> Error {
    Error::refused(format!("{} is malformed: {why}", path.display()))
}

/// The file's text, none when it does not exist.
fn read_text(path: &Path) -> Result<Option<String>, Error> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(path, &e)),
    }
}

/// channels.json, `{}` when absent; one not of its shape is refused, naming it.
pub fn config(env: &Env) -> Result<ScoutConfig, Error> {
    let path = config_path(env)?;
    match read_text(&path)? {
        None => Ok(ScoutConfig::default()),
        Some(text) => serde_json::from_str(&text).map_err(|e| malformed(&path, e)),
    }
}

/// The file as JSON, every key kept (a leftover `token` too), `{}` when absent; checked against the shape first.
fn raw_config(path: &Path) -> Result<Map<String, Value>, Error> {
    let Some(text) = read_text(path)? else {
        return Ok(Map::new());
    };
    serde_json::from_str::<ScoutConfig>(&text).map_err(|e| malformed(path, e))?;
    match serde_json::from_str(&text) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(malformed(path, "expected an object")),
        Err(e) => Err(malformed(path, e)),
    }
}

/// The settings' channels.json fields: the two chat allowlists, Slack's channel list, and the ntfy endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigField {
    Whatsapp,
    Imessage,
    Slack,
    NtfyUrl,
    NtfyTopic,
}

impl ConfigField {
    pub const fn name(self) -> &'static str {
        match self {
            ConfigField::Whatsapp => "whatsapp",
            ConfigField::Imessage => "imessage",
            ConfigField::Slack => "slack",
            ConfigField::NtfyUrl => "ntfy.url",
            ConfigField::NtfyTopic => "ntfy.topic",
        }
    }
}

/// `+<id> <label>` / `-<id>`: the sign, the id, and the label when one follows.
fn parse_edit(op: &str) -> Option<(char, &str, Option<&str>)> {
    let op = js_trim(op);
    let sign = op.chars().next().filter(|c| matches!(c, '+' | '-'))?;
    let rest = op.get(1..)?.trim_start();
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let id = rest.get(..end)?;
    if id.is_empty() {
        return None;
    }
    let label = rest
        .get(end..)
        .map(str::trim_start)
        .filter(|l| !l.is_empty());
    Some((sign, id, label))
}

fn object(value: Option<&Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    }
}

/// One allowlist change: `+<id> <label>` adds or relabels a chat (a `WhatsApp` jid, an `iMessage` chat id), `-<id>`
/// drops one; for Slack, `+<channel>` and `-<channel>`.
fn edit_list(field: ConfigField, section: Option<&Value>, op: &str) -> Result<Value, Error> {
    let name = field.name();
    let Some((sign, id, label)) = parse_edit(op) else {
        return Err(Error::refused(if field == ConfigField::Slack {
            "scout.slack takes +<channel> or -<channel>".to_owned()
        } else {
            format!("scout.{name} takes +<chat id> <label> or -<chat id>")
        }));
    };
    let mut base = object(section);
    if field == ConfigField::Slack {
        if label.is_some() {
            // The refusal never repeats the entry: the audit row keeps a refusal's words.
            return Err(Error::refused(
                "a Slack channel is one word, its name or its id",
            ));
        }
        let mut channels: Vec<Value> = match base.get("channels") {
            Some(Value::Array(items)) => items
                .iter()
                .filter(|c| c.as_str() != Some(id))
                .cloned()
                .collect(),
            _ => Vec::new(),
        };
        if sign == '+' {
            channels.push(Value::from(id));
        }
        base.insert("channels".to_owned(), Value::Array(channels));
        return Ok(Value::Object(base));
    }
    let mut chats = object(base.get("chats"));
    if sign == '+' {
        let Some(label) = label else {
            return Err(Error::refused(format!(
                "scout.{name} needs a label after the chat id: +{id} <label>"
            )));
        };
        chats.insert(id.to_owned(), Value::from(js_trim(label)));
    } else if chats.shift_remove(id).is_none() {
        // The refusal never repeats the id: it names a private contact.
        return Err(Error::refused(format!("scout.{name} has no such chat")));
    }
    base.insert("chats".to_owned(), Value::Object(chats));
    Ok(Value::Object(base))
}

fn is_http_url(v: &str) -> bool {
    let rest = v
        .strip_prefix("https://")
        .or_else(|| v.strip_prefix("http://"));
    rest.is_some_and(|r| !r.is_empty()) && !v.chars().any(char::is_whitespace)
}

/// Apply one settings change to channels.json, keeping every key it does not touch; `0600`, as it names contacts.
pub fn edit_config(env: &Env, field: ConfigField, value: &str) -> Result<(), Error> {
    let path = config_path(env)?;
    let mut next = raw_config(&path)?;
    let v = js_trim(value);
    match field {
        ConfigField::NtfyUrl | ConfigField::NtfyTopic => {
            let url = field == ConfigField::NtfyUrl;
            let ok = if url {
                is_http_url(v)
            } else {
                !v.chars().any(char::is_whitespace)
            };
            if !v.is_empty() && !ok {
                return Err(Error::refused(if url {
                    "scout.ntfy-url takes an http(s) URL, or empty to turn ntfy off"
                } else {
                    "the ntfy topic is one word"
                }));
            }
            let key = if url { "url" } else { "topic" };
            let mut ntfy = object(next.get("ntfy"));
            if v.is_empty() {
                ntfy.shift_remove(key);
            } else {
                ntfy.insert(key.to_owned(), Value::from(v));
            }
            next.insert("ntfy".to_owned(), Value::Object(ntfy));
        }
        ConfigField::Whatsapp | ConfigField::Imessage | ConfigField::Slack => {
            let edited = edit_list(field, next.get(field.name()), v)?;
            next.insert(field.name().to_owned(), edited);
        }
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, &e))?;
    }
    let tmp = PathBuf::from(format!("{}.{}.tmp", path.display(), std::process::id()));
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(FILE_MODE)
            .open(&tmp)
            .map_err(|e| Error::io(&tmp, &e))?;
        file.write_all(format!("{}\n", dumps(&Value::Object(next))).as_bytes())
            .map_err(|e| Error::io(&tmp, &e))?;
    }
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(FILE_MODE))
        .map_err(|e| Error::io(&tmp, &e))?;
    std::fs::rename(&tmp, &path).map_err(|e| Error::io(&path, &e))?;
    Ok(())
}

/// `s[:TEXT_MAX] + "…"` when longer.
pub fn clip(text: Option<&str>) -> String {
    let value = text.unwrap_or("");
    let units: Vec<u16> = value.encode_utf16().collect();
    match units.get(..TEXT_MAX) {
        Some(head) if units.len() > TEXT_MAX => format!("{}…", String::from_utf16_lossy(head)),
        _ => value.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    use serde_json::{Value, json};
    use vigie_core::Env;

    use super::{ConfigField, clip, config, config_path, edit_config};

    fn world() -> (tempfile::TempDir, Env) {
        let dir = tempfile::tempdir().unwrap();
        let env = Env::empty().with("VIGIE_CONFIG_DIR", dir.path().to_string_lossy());
        (dir, env)
    }

    fn file(env: &Env) -> Value {
        serde_json::from_str(&std::fs::read_to_string(config_path(env).unwrap()).unwrap()).unwrap()
    }

    #[test]
    fn an_allowlist_takes_one_change_at_a_time_and_keeps_every_other_key() {
        let (_dir, env) = world();
        std::fs::write(
            config_path(&env).unwrap(),
            r#"{"ntfy":{"topic":"t","url":"https://ntfy.example","token":"old"},"extra":1}"#,
        )
        .unwrap();
        edit_config(
            &env,
            ConfigField::Whatsapp,
            "+33600000000@s.whatsapp.net Mum",
        )
        .unwrap();
        edit_config(&env, ConfigField::Slack, "+eng-alerts").unwrap();
        let read = config(&env).unwrap();
        assert_eq!(read.whatsapp.unwrap().chats.unwrap().len(), 1);
        let e = edit_config(&env, ConfigField::Whatsapp, "-nobody").unwrap_err();
        assert!(e.message().contains("has no such chat"));
        assert!(!e.message().contains("nobody"));
        edit_config(&env, ConfigField::Whatsapp, "-33600000000@s.whatsapp.net").unwrap();
        let after = file(&env);
        assert_eq!(after["whatsapp"], json!({"chats": {}}));
        assert_eq!(after["slack"], json!({"channels": ["eng-alerts"]}));
        assert_eq!(
            after["ntfy"],
            json!({"topic": "t", "url": "https://ntfy.example", "token": "old"})
        );
        assert_eq!(after["extra"], json!(1));
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(config_path(&env).unwrap())
                .unwrap()
                .permissions(),
        );
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn the_ntfy_fields_are_checked_and_emptied_away() {
        let (_dir, env) = world();
        assert!(edit_config(&env, ConfigField::NtfyUrl, "ftp://x").is_err());
        assert!(edit_config(&env, ConfigField::NtfyTopic, "two words").is_err());
        edit_config(&env, ConfigField::NtfyUrl, " https://ntfy.example ").unwrap();
        edit_config(&env, ConfigField::NtfyTopic, "fresh-T0PIC").unwrap();
        assert_eq!(
            config(&env).unwrap().ntfy.unwrap().topic.as_deref(),
            Some("fresh-T0PIC")
        );
        edit_config(&env, ConfigField::NtfyUrl, "").unwrap();
        assert_eq!(file(&env)["ntfy"], json!({"topic": "fresh-T0PIC"}));
        assert!(edit_config(&env, ConfigField::Slack, "+a b").is_err());
        assert!(edit_config(&env, ConfigField::Imessage, "+chat").is_err());
    }

    #[test]
    fn an_absent_file_reads_empty_and_a_malformed_one_is_refused_and_kept() {
        let (_dir, env) = world();
        assert_eq!(config(&env).unwrap(), super::ScoutConfig::default());
        std::fs::write(config_path(&env).unwrap(), "{").unwrap();
        assert!(config(&env).unwrap_err().message().contains("is malformed"));
        assert!(edit_config(&env, ConfigField::NtfyTopic, "t").is_err());
        assert_eq!(
            std::fs::read_to_string(config_path(&env).unwrap()).unwrap(),
            "{"
        );
    }

    #[test]
    fn a_change_that_does_not_fit_the_list_says_what_the_field_takes() {
        let (_dir, env) = world();
        for (field, op, takes) in [
            (
                ConfigField::Slack,
                "eng-alerts",
                "scout.slack takes +<channel> or -<channel>",
            ),
            (
                ConfigField::Whatsapp,
                "+",
                "scout.whatsapp takes +<chat id> <label> or -<chat id>",
            ),
            (
                ConfigField::Imessage,
                "chat1",
                "scout.imessage takes +<chat id> <label> or -<chat id>",
            ),
        ] {
            let e = edit_config(&env, field, op).unwrap_err();
            assert_eq!(e.message(), takes);
        }
        assert!(!config_path(&env).unwrap().exists());
    }

    #[test]
    fn adding_a_slack_channel_twice_lists_it_once_and_moves_it_last() {
        let (_dir, env) = world();
        edit_config(&env, ConfigField::Slack, "+eng").unwrap();
        edit_config(&env, ConfigField::Slack, "+ops").unwrap();
        edit_config(&env, ConfigField::Slack, "+eng").unwrap();
        assert_eq!(file(&env)["slack"], json!({"channels": ["ops", "eng"]}));
    }

    #[test]
    fn a_channels_json_that_is_not_a_config_or_cannot_be_read_is_refused() {
        let (_dir, env) = world();
        std::fs::write(config_path(&env).unwrap(), "[]").unwrap();
        let e = config(&env).unwrap_err();
        assert!(e.message().contains("is malformed: "), "{}", e.message());
        std::fs::remove_file(config_path(&env).unwrap()).unwrap();
        std::fs::create_dir(config_path(&env).unwrap()).unwrap();
        assert!(config(&env).is_err());
    }

    #[test]
    fn clip_cuts_past_text_max() {
        assert_eq!(clip(None), "");
        assert_eq!(clip(Some("short")), "short");
        let long = "x".repeat(2001);
        assert_eq!(clip(Some(&long)), format!("{}…", "x".repeat(2000)));
    }
}
