//! The rows Vigie builds itself: the Scout section's source switches and Add row, and the Prompts section.

use vigie_core::Error;
use vigie_db::Db;
use vigie_store::prompts::{self, Kind};
use vigie_store::sources::{SCOUT_SOURCES, listed_sources, running_sources};

use super::row::{
    Applies, Control, PromptInfo, PromptPlaceholder, Section, Setting, SettingOption, Toggle, VALUE,
};
use super::stored::{
    BACKFILL_DAYS_SETTING, FETCH_LIMIT_SETTING, SLACK_MAX_CALLS_SETTING, USER_NAME_SETTING,
    stored_row, stored_spec,
};
use super::words::Words;

/// The row of switch `scout.source.<s>`.
pub const SOURCE_ROW: &str = "scout.source.";
/// The row that lists another source.
pub const ADD_ROW: &str = "scout.add";
/// The prefix of a prompt's row.
pub const PROMPT_ROW: &str = "prompt.";

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| (*p).to_owned()).collect()
}

/// Each source as a person names it.
pub fn source_name(source: &str) -> &str {
    match source {
        "gmail-perso" => "Gmail (personal)",
        "gmail-work" => "Gmail (work)",
        "imessage" => "iMessage",
        "slack" => "Slack",
        "whatsapp" => "WhatsApp",
        other => other,
    }
}

/// The Scout section's own rows: one switch per listed source, the Add row offering the sources not listed, then the
/// stored limits (Slack's while Slack is listed).
pub fn scout_rows(db: &Db, w: &Words) -> Result<Vec<Setting>, Error> {
    let section = Section::Scout;
    let running = running_sources(db)?;
    let listed = listed_sources(db)?;
    let scans = &w.scan.many;
    let mut rows = Vec::new();
    for source in &listed {
        let on = running.contains(*source);
        rows.push(Setting {
            channel: Some((*source).to_owned()),
            note: format!(
                "On: scans this source on its schedule. Off: stops its {scans} and drops the schedule; what it already read is kept."
            ),
            remove: Some(argv(&["scout", "remove", "--source", source])),
            source: "scout_scans table".to_owned(),
            toggle: Some(Toggle {
                enabled: on,
                off: argv(&["scout", "disable", "--source", source]),
                on: argv(&["scout", "enable", "--source", source]),
            }),
            value: Some(if on { "on" } else { "off" }.to_owned()),
            ..Setting::new(
                &format!("{SOURCE_ROW}{source}"),
                section,
                &format!("{} for {}", w.scout_sentence(), source_name(source)),
                Applies::Live,
                Control::Switch,
            )
        });
    }
    let unlisted: Vec<&str> = SCOUT_SOURCES
        .into_iter()
        .filter(|s| !listed.contains(s))
        .collect();
    if !unlisted.is_empty() {
        // "" is the closed state: the trigger reads "Choose a source…", and only a source writes.
        let options = std::iter::once(SettingOption {
            description: None,
            label: "Choose a source…".to_owned(),
            value: String::new(),
        })
        .chain(unlisted.iter().map(|s| SettingOption {
            description: None,
            label: source_name(s).to_owned(),
            value: (*s).to_owned(),
        }))
        .collect();
        rows.push(Setting {
            note: "Lists the source with its switch off; turn it on to scan it.".to_owned(),
            set: Some(argv(&["scout", "add", "--source", VALUE])),
            source: "settings scout.sources".to_owned(),
            value: Some(String::new()),
            ..Setting::new(
                ADD_ROW,
                section,
                &format!("Add a {}", w.scout.one),
                Applies::Live,
                Control::Submenu { options },
            )
        });
    }
    let mut stored = |id: &str| -> Result<(), Error> {
        if let Some(spec) = stored_spec(id) {
            rows.push(stored_row(db, spec, w)?);
        }
        Ok(())
    };
    stored(USER_NAME_SETTING)?;
    if listed.contains(&"slack") {
        stored(SLACK_MAX_CALLS_SETTING)?;
    }
    stored(FETCH_LIMIT_SETTING)?;
    stored(BACKFILL_DAYS_SETTING)?;
    Ok(rows)
}

/// The row id of a prompt.
pub fn prompt_row_id(id: &str) -> String {
    format!("{PROMPT_ROW}{id}")
}

/// The Prompts section: one row per prompt. The row's `value` is the text that runs, its `default` the shipped text,
/// so the page's changed dot and reset work as on any row; an edit is written by `prompt set`, its reset by `prompt
/// unset`.
pub fn prompt_rows(db: &Db) -> Result<Vec<Setting>, Error> {
    prompts::list(db)?
        .into_iter()
        .map(|p| {
            let template = if p.kind == Kind::Template {
                " A template: keep its required placeholders."
            } else {
                ""
            };
            let overridden = p.state == prompts::State::Overridden;
            Ok(Setting {
                default: Some(p.default.clone()),
                note: format!(
                    "{}{template} Read at each use: the next one runs it.",
                    p.summary
                ),
                warning: p.default_changed.then(|| {
                    "the shipped default changed since this override was written: compare them, then save again or revert"
                        .to_owned()
                }),
                prompt: Some(PromptInfo {
                    overridden,
                    default_changed: p.default_changed,
                    kind: if p.kind == Kind::Template {
                        "template"
                    } else {
                        "text"
                    }
                    .to_owned(),
                    placeholders: p
                        .placeholders
                        .iter()
                        .map(|h| PromptPlaceholder {
                            name: h.name.clone(),
                            what: h.what.clone(),
                        })
                        .collect(),
                    words: Vec::new(),
                    required: p.required.clone(),
                    set_ts: p.set_ts,
                }),
                set: Some(argv(&["prompt", "set", "--id", &p.id, &format!("--text={VALUE}")])),
                source: "vigie.db (prompt_overrides); the default ships in the binary".to_owned(),
                unset: Some(argv(&["prompt", "unset", "--id", &p.id])),
                value: Some(p.text),
                ..Setting::new(
                    &prompt_row_id(&p.id),
                    Section::Prompts,
                    &p.title,
                    Applies::Live,
                    Control::Prompt,
                )
            })
        })
        .collect()
}
