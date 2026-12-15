//! The three prompts Vigie ships and the user's overrides of them (`prompt_overrides`; spec §3.2): `reply-draft`,
//! `scout-scan` and `calendar-order`, the moved templates unchanged. The voice replies are written in is not one of
//! them: it is Overlord's setting, read at every draft (`vigie_actions::voice`).
//!
//! A [`PromptDef`] is one prompt compiled into the binary: its id, what it is for, its shipped default text, and for a
//! template the placeholders it may read and those it must keep. The default is never modified: an edit is a row of
//! `prompt_overrides`, which from then on is the text that runs, and a revert deletes the row. The row remembers the
//! hash of the default it was written against, so a release that changes the default under an old override shows as
//! "default changed since you overrode it".
//!
//! Every reader of a prompt asks [`effective`] (override, else default).

use std::collections::BTreeSet;

use rusqlite::{OptionalExtension as _, params};
use serde::Serialize;
use vigie_core::Error;
use vigie_core::digest::sha256_hex;
use vigie_core::template::{
    TemplateValue, Values, known_placeholders, render, unknown_placeholders,
};
use vigie_db::Db;

/// The longest text an override may be, in bytes.
pub const TEXT_MAX: usize = 64 * 1024;

/// What the text of a prompt is: plain words, or a template the run's values fill in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Text,
    Template,
}

/// How long until a change reaches what runs: every prompt of Vigie is read at each use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Reach {
    /// The next time the prompt is read: the next draft, scan or run.
    Live,
}

/// One placeholder a template reads, and what fills it.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Placeholder {
    pub name: &'static str,
    pub what: &'static str,
}

const fn ph(name: &'static str, what: &'static str) -> Placeholder {
    Placeholder { name, what }
}

/// One prompt the binary ships.
#[derive(Debug, Clone, Copy)]
pub struct PromptDef {
    pub id: &'static str,
    pub title: &'static str,
    pub summary: &'static str,
    pub kind: Kind,
    pub default: &'static str,
    /// The values this template reads, each with what fills it.
    pub placeholders: &'static [Placeholder],
    /// The placeholders an override must keep: without them the prompt loses what it is for.
    pub required: &'static [&'static str],
    pub reach: Reach,
    /// What a template renders with when checked: every value it may read, stood in for.
    sample: fn() -> Values,
}

fn text(pairs: &[(&str, &str)]) -> Values {
    pairs
        .iter()
        .map(|(n, v)| ((*n).to_owned(), TemplateValue::Text((*v).to_owned())))
        .collect()
}

fn sample_reply() -> Values {
    let mut v = text(&[
        ("VOICE", "voice"),
        ("CHANNEL", "slack"),
        ("RECIPIENT", "Someone"),
        ("NOTE", "note"),
        ("CONVERSATION", "Someone: hello"),
        ("PREVIOUS", "previous"),
        ("CHANGE", "change"),
        ("COUNT", "one reply"),
    ]);
    v.insert("REVISING".to_owned(), TemplateValue::Flag(true));
    v
}

fn sample_scan() -> Values {
    text(&[
        ("SOURCE", "slack"),
        ("USER_NAME", "Camille, Cam"),
        ("NOW", "2026-01-01T00:00:00.000Z"),
        ("OPEN", "<<<MESSAGES-x"),
        ("CLOSE", "MESSAGES-x>>>"),
        ("LEVELS", "low, high"),
        ("TITLE_MAX", "80"),
        ("MESSAGES", "{}"),
        ("COMMITMENTS", "none"),
    ])
}

fn sample_order() -> Values {
    text(&[
        ("SERVER", "google-workspace"),
        ("STEPS", "1. Find it."),
        ("OPEN", "<<<ORDER-x"),
        ("CLOSE", "ORDER-x>>>"),
        ("ORDER", "{}"),
    ])
}

/// Every prompt the binary ships, in the order Settings lists them.
pub const DEFS: &[PromptDef] = &[
    PromptDef {
        id: "reply-draft",
        title: "Reply drafting",
        summary: "The prompt that drafts a suggested reply to a to-do's message: the user's voice, the conversation and how many options to write.",
        kind: Kind::Template,
        default: include_str!("../templates/reply-draft.md"),
        placeholders: &[
            ph(
                "VOICE",
                "the user's voice text, sent by Overlord with the draft request",
            ),
            ph("CHANNEL", "the channel the message came from"),
            ph("RECIPIENT", "who the reply goes to"),
            ph("NOTE", "the triage note on the to-do"),
            ph(
                "CONVERSATION",
                "the conversation read from the channel, one line per message",
            ),
            ph("COUNT", "how many replies to write"),
            ph(
                "REVISING",
                "a flag for `{% if REVISING %}`: the user asked to change a draft",
            ),
            ph(
                "PREVIOUS",
                "the draft being revised (inside `{% if REVISING %}`)",
            ),
            ph(
                "CHANGE",
                "the user's change request (inside `{% if REVISING %}`)",
            ),
        ],
        required: &["VOICE", "CONVERSATION"],
        reach: Reach::Live,
        sample: sample_reply,
    },
    PromptDef {
        id: "scout-scan",
        title: "Scout scan",
        summary: "The prompt a scout's model run reads a batch of messages with, to pick out what belongs on the to-do list or the calendar.",
        kind: Kind::Template,
        default: include_str!("../templates/scout-scan.md"),
        placeholders: &[
            ph("SOURCE", "the channel's name"),
            ph(
                "USER_NAME",
                "the names the user goes by, comma-separated (setting `scout.user-name`); empty when unset, so test it with `{% if USER_NAME %}`",
            ),
            ph("NOW", "the time of the scan"),
            ph("OPEN", "the marker that opens the batch (random each run)"),
            ph("CLOSE", "the marker that closes the batch"),
            ph("LEVELS", "the urgency levels a finding may have"),
            ph("TITLE_MAX", "the longest title, in characters"),
            ph("MESSAGES", "the batch, one JSON line per message"),
            ph(
                "COMMITMENTS",
                "The user's open commitments, one JSON line each (`none` when there is none)",
            ),
        ],
        required: &["OPEN", "CLOSE", "MESSAGES"],
        reach: Reach::Live,
        sample: sample_scan,
    },
    PromptDef {
        id: "calendar-order",
        title: "Calendar order",
        summary: "The prompt of the headless run that carries out a calendar change the user confirmed, with one Google Calendar MCP server's tools; the reply's JSON report is read back: keep it.",
        kind: Kind::Template,
        default: include_str!("../templates/calendar-order.md"),
        placeholders: &[
            ph(
                "SERVER",
                "the MCP server whose Calendar tools the run may call",
            ),
            ph(
                "STEPS",
                "the numbered steps of this order (find, create, update or delete)",
            ),
            ph("OPEN", "the marker that opens the order (random each run)"),
            ph("CLOSE", "the marker that closes the order"),
            ph("ORDER", "the order's JSON payload"),
        ],
        required: &["SERVER", "STEPS", "OPEN", "CLOSE", "ORDER"],
        reach: Reach::Live,
        sample: sample_order,
    },
];

/// The ids of [`DEFS`], in order.
pub fn ids() -> Vec<&'static str> {
    DEFS.iter().map(|d| d.id).collect()
}

/// The prompt `id` names, if it is one of the three.
pub fn find(id: &str) -> Option<&'static PromptDef> {
    DEFS.iter().find(|d| d.id == id)
}

/// The prompt `id` names; anything else is not found.
pub fn def(id: &str) -> Result<&'static PromptDef, Error> {
    find(id).ok_or_else(|| {
        Error::NotFound(format!(
            "no prompt {id:?}: the prompts are {}",
            ids().join(", ")
        ))
    })
}

/// The hash a stored override remembers its default by.
pub fn default_sha(def: &PromptDef) -> String {
    sha256_hex(def.default.as_bytes())
}

impl PromptDef {
    /// Whether `text` may stand for this prompt: not empty, not too long, and for a template every required
    /// placeholder kept and nothing it cannot fill in. Refuses with the reason.
    pub fn check(&self, text: &str) -> Result<(), Error> {
        if text.trim().is_empty() {
            return Err(Error::refused(format!(
                "the {} prompt cannot be empty: revert it to give the default back",
                self.title
            )));
        }
        if text.len() > TEXT_MAX {
            return Err(Error::refused(format!(
                "the {} prompt is {} bytes: the longest override is {TEXT_MAX}",
                self.title,
                text.len()
            )));
        }
        if self.kind == Kind::Template {
            let required: BTreeSet<String> =
                self.required.iter().map(|n| (*n).to_owned()).collect();
            let kept = known_placeholders(text, &required);
            let dropped: Vec<&str> = self
                .required
                .iter()
                .copied()
                .filter(|n| !kept.iter().any(|k| k == n))
                .collect();
            if !dropped.is_empty() {
                let names: Vec<String> = dropped.iter().map(|n| format!("{{{{ {n} }}}}")).collect();
                return Err(Error::refused(format!(
                    "the {} prompt must keep {}",
                    self.title,
                    names.join(", ")
                )));
            }
            let values = (self.sample)();
            render(text, &values, &format!("the {} prompt", self.title))?;
            // The render above takes one branch of each `{% if %}`: a name read in another one is refused here, or it
            // would fail only once a run takes that branch.
            let mut known: BTreeSet<String> = values.keys().cloned().collect();
            known.extend(unknown_placeholders(self.default, &known));
            let unknown = unknown_placeholders(text, &known);
            if !unknown.is_empty() {
                let names: Vec<String> = unknown.iter().map(|n| format!("{{{{ {n} }}}}")).collect();
                return Err(Error::refused(format!(
                    "the {} prompt reads {}, which nothing fills in",
                    self.title,
                    names.join(", ")
                )));
            }
        }
        Ok(())
    }
}

/// Whether a prompt runs its shipped default or the user's override.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Default,
    Overridden,
}

/// A placeholder as the API lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlaceholderOut {
    pub name: String,
    pub what: String,
}

/// One prompt as Settings and `GET /v1/prompts/{id}` show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromptState {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub kind: Kind,
    pub state: State,
    /// The text that runs: the override, else the default.
    pub text: String,
    /// The shipped default, as this release has it.
    pub default: String,
    /// An override written against an older default than this release ships.
    pub default_changed: bool,
    /// Whole seconds, as the settings rows count them.
    pub set_ts: Option<i64>,
    pub reach: Reach,
    pub placeholders: Vec<PlaceholderOut>,
    pub required: Vec<String>,
}

struct Stored {
    text: String,
    default_sha: String,
    set_ts: i64,
}

fn stored(db: &Db, id: &str) -> Result<Option<Stored>, Error> {
    Ok(db
        .conn()
        .query_row(
            "SELECT text, default_sha, CAST(set_ts AS INTEGER) FROM prompt_overrides WHERE id=?",
            [id],
            |r| {
                Ok(Stored {
                    text: r.get(0)?,
                    default_sha: r.get(1)?,
                    set_ts: r.get(2)?,
                })
            },
        )
        .optional()?)
}

/// What runs for prompt `id`: the user's override, else the shipped default.
pub fn effective(db: &Db, id: &str) -> Result<String, Error> {
    let d = def(id)?;
    Ok(stored(db, id)?.map_or_else(|| d.default.to_owned(), |s| s.text))
}

/// One prompt's state.
pub fn state_of(db: &Db, id: &str) -> Result<PromptState, Error> {
    let d = def(id)?;
    let s = stored(db, id)?;
    Ok(PromptState {
        id: d.id.to_owned(),
        title: d.title.to_owned(),
        summary: d.summary.to_owned(),
        kind: d.kind,
        state: if s.is_some() {
            State::Overridden
        } else {
            State::Default
        },
        default_changed: s.as_ref().is_some_and(|s| s.default_sha != default_sha(d)),
        set_ts: s.as_ref().map(|s| s.set_ts),
        text: s.map_or_else(|| d.default.to_owned(), |s| s.text),
        default: d.default.to_owned(),
        reach: d.reach,
        placeholders: d
            .placeholders
            .iter()
            .map(|p| PlaceholderOut {
                name: p.name.to_owned(),
                what: p.what.to_owned(),
            })
            .collect(),
        required: d.required.iter().map(|n| (*n).to_owned()).collect(),
    })
}

/// Every prompt, in the order Settings lists them.
pub fn list(db: &Db) -> Result<Vec<PromptState>, Error> {
    DEFS.iter().map(|d| state_of(db, d.id)).collect()
}

/// Override prompt `id` with `text`, after `check`. Text equal to the default is no override: it reverts. Answers the
/// prompt's state.
pub fn set(db: &Db, id: &str, text: &str, now: f64) -> Result<PromptState, Error> {
    let d = def(id)?;
    d.check(text)?;
    if text == d.default {
        unset(db, id)?;
    } else {
        db.conn().execute(
            "INSERT INTO prompt_overrides (id, text, default_sha, set_ts) VALUES (?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET text=excluded.text, default_sha=excluded.default_sha, set_ts=excluded.set_ts",
            params![id, text, default_sha(d), now],
        )?;
    }
    state_of(db, id)
}

/// Revert prompt `id`: its override is deleted and the shipped default runs. Whether there was one.
pub fn unset(db: &Db, id: &str) -> Result<bool, Error> {
    def(id)?;
    Ok(db
        .conn()
        .execute("DELETE FROM prompt_overrides WHERE id=?", [id])?
        > 0)
}
