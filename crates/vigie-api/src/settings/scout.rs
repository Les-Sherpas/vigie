//! The scout's settings provider (spec §1.5): the rows `channels.json` holds (the `WhatsApp` and `iMessage` allowlists,
//! Slack's channels kept whole, the ntfy server and topic), which `config set` writes through
//! `vigie_channels::channels::config::edit_config`, and each source's switch (`scout.source.<s>`), which turns its scout
//! on or off through `vigie_scout::switch`. Its other rows are [`super::rows::scout_rows`].

use vigie_channels::channels::config::{
    Chats, ConfigField, ScoutConfig, config, config_path, edit_config,
};
use vigie_core::json::{js_trim, repr};
use vigie_core::{Env, Error};
use vigie_db::Db;
use vigie_scout::switch::{disable_source, enable_source};
use vigie_store::sources::{SCOUT_SOURCES, listed_sources};

use super::SettingsProvider;
use super::row::{AllowlistSource, Applies, Control, Section, Setting, When, WhenTest, config_set};
use super::rows::SOURCE_ROW;
use super::words::Words;

/// The channels.json rows' ids, by the field `edit_config` writes, and the source a row belongs to (written only while
/// it is listed, as it is drawn).
const CHANNEL_ROWS: [(&str, ConfigField, Option<&str>); 5] = [
    ("scout.imessage", ConfigField::Imessage, Some("imessage")),
    ("scout.ntfy-topic", ConfigField::NtfyTopic, None),
    ("scout.ntfy-url", ConfigField::NtfyUrl, None),
    ("scout.slack", ConfigField::Slack, Some("slack")),
    ("scout.whatsapp", ConfigField::Whatsapp, Some("whatsapp")),
];

/// The rows and writes of the channels and of the sources' switches.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScoutSettings;

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| (*p).to_owned()).collect()
}

fn chats(held: Option<&Chats>) -> String {
    format!(
        "{} chats",
        held.and_then(|h| h.chats.as_ref())
            .map_or(0, std::collections::BTreeMap::len)
    )
}

/// What the rows show of channels.json, or why it cannot be read.
fn shown(env: &Env) -> ([String; 4], Option<String>) {
    match config(env) {
        Ok(ScoutConfig {
            whatsapp,
            imessage,
            ntfy,
            slack,
        }) => (
            [
                chats(whatsapp.as_ref()),
                chats(imessage.as_ref()),
                format!(
                    "{} channels",
                    slack
                        .as_ref()
                        .and_then(|s| s.channels.as_ref())
                        .map_or(0, Vec::len)
                ),
                ntfy.and_then(|n| n.url).unwrap_or_default(),
            ],
            None,
        ),
        Err(e) => {
            let why = format!("channels.json can't be read ({})", e.message());
            (
                [why.clone(), why.clone(), why.clone(), String::new()],
                Some(why),
            )
        }
    }
}

impl SettingsProvider for ScoutSettings {
    fn rows(&self, db: &Db, env: &Env, w: &Words) -> Result<Vec<Setting>, Error> {
        let section = Section::Scout;
        let file = config_path(env).map_or_else(
            |e| e.message().to_owned(),
            |path| path.display().to_string(),
        );
        let listed = listed_sources(db)?;
        let scout = &w.scout.one;
        // An unreadable channels.json leaves the ntfy server empty, the reason in its note: an editor prefilled with the
        // error would write it back as the URL, and the topic's condition would read it as set.
        let ([whatsapp, imessage, slack, ntfy], unreadable) = shown(env);
        let names = "Their names show only in your signed-in browser: they are private contacts.";
        let chats_note = format!("The chats its {scout} reads. {names}");
        let every_chat =
            format!("The chats its {scout} reads; none listed, it reads every chat. {names}");
        let mut rows = Vec::new();
        // A source's own rows show only while it is listed: unlisted, its switch is not drawn, so nothing names it.
        let mut list = |id: &str,
                        label: &str,
                        value: String,
                        note: String,
                        source: &str,
                        picks: AllowlistSource| {
            if listed.contains(&source) {
                rows.push(Setting {
                    note,
                    set: Some(config_set(id)),
                    source: file.clone(),
                    value: Some(value),
                    when: Some(When::is(&format!("{SOURCE_ROW}{source}"), "on")),
                    ..Setting::new(
                        id,
                        section,
                        label,
                        Applies::Live,
                        Control::Allowlist { source: picks },
                    )
                });
            }
        };
        list(
            "scout.whatsapp",
            "WhatsApp allowlist",
            whatsapp,
            chats_note,
            "whatsapp",
            AllowlistSource::Whatsapp,
        );
        list(
            "scout.imessage",
            "iMessage allowlist",
            imessage,
            every_chat,
            "imessage",
            AllowlistSource::Imessage,
        );
        list(
            "scout.slack",
            "Slack channels kept whole",
            slack,
            format!(
                "Channels whose every message its {scout} keeps, not only those that mention or concern you."
            ),
            "slack",
            AllowlistSource::Slack,
        );
        rows.push(Setting {
            draft: unreadable.as_ref().map(|_| String::new()),
            note: format!(
                "{}The ntfy server phone pushes go through. Empty turns pushes off.",
                unreadable
                    .as_ref()
                    .map_or_else(String::new, |why| format!("{why}. "))
            ),
            set: Some(config_set("scout.ntfy-url")),
            source: file.clone(),
            value: Some(ntfy),
            ..Setting::new(
                "scout.ntfy-url",
                section,
                "Push server (ntfy)",
                Applies::Live,
                Control::Text {
                    secret: false,
                    mono: true,
                },
            )
        });
        rows.push(Setting {
            note: "The topic pushes go to; answers come back on <topic>-actions. Never shown once saved."
                .to_owned(),
            secret: true,
            source: file,
            stdin_set: Some(argv(&["config", "set", "--id", "scout.ntfy-topic", "--stdin"])),
            value: None,
            when: Some(When {
                id: "scout.ntfy-url".to_owned(),
                test: WhenTest::IsNot(String::new()),
            }),
            ..Setting::new(
                "scout.ntfy-topic",
                section,
                "Push topic (ntfy)",
                Applies::Live,
                Control::Text {
                    secret: true,
                    mono: false,
                },
            )
        });
        Ok(rows)
    }

    fn set(&self, db: &Db, env: &Env, id: &str, value: &str, now: f64) -> Result<bool, Error> {
        if let Some(source) = id
            .strip_prefix(SOURCE_ROW)
            .filter(|s| SCOUT_SOURCES.contains(s))
        {
            match js_trim(value) {
                "on" => enable_source(db, source, now).map(drop)?,
                "off" => disable_source(db, source, now).map(drop)?,
                _ => {
                    return Err(Error::refused(format!(
                        "{id} takes on or off, not {}",
                        repr(value)
                    )));
                }
            }
            return Ok(true);
        }
        let Some((_, field, source)) = CHANNEL_ROWS.iter().find(|(row, _, _)| *row == id) else {
            return Ok(false);
        };
        if let Some(source) = source
            && !listed_sources(db)?.contains(source)
        {
            return Err(Error::refused(format!(
                "{id} belongs to the {source} scout, which is not listed: vigie scout add --source {source}"
            )));
        }
        edit_config(env, *field, value)?;
        Ok(true)
    }
}
