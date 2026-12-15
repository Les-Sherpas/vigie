//! The settings Vigie stores in its `settings` table (spec §1.5), each read where its code default is, as one typed
//! table: a whole number at or above its floor, or free text (empty clears it back to its default; `check` refuses a
//! value its reader could not use).

use vigie_core::Error;
use vigie_core::json::{js_integer, js_trim, repr};
use vigie_db::Db;
use vigie_model::check_model;
use vigie_store::stored::{forget_value, is_stored, store_value, stored_int, stored_text};

use super::row::{Applies, Control, Section, Setting, When, config_set, config_unset};
use super::words::Words;

/// A text setting's check: refuses a value its reader could not use.
pub type Check = fn(&str) -> Result<(), Error>;

/// What a stored setting holds.
#[derive(Debug, Clone, Copy)]
pub enum StoredKind {
    /// A whole number at or above `min`.
    Int { fallback: i64, min: i64 },
    /// Free text; `check` refuses what its reader could not use.
    Text {
        fallback: &'static str,
        check: Option<Check>,
    },
}

/// One stored setting.
#[derive(Debug, Clone, Copy)]
pub struct StoredSpec {
    pub id: &'static str,
    pub section: Section,
    pub label: fn(&Words) -> String,
    pub note: fn(&Words) -> String,
    pub kind: StoredKind,
    /// Shown only while row `.0` reads `.1`.
    pub when: Option<(&'static str, &'static str)>,
}

impl StoredSpec {
    /// Its code default, as the row's `default` shows it.
    pub fn fallback(&self) -> String {
        match self.kind {
            StoredKind::Int { fallback, .. } => fallback.to_string(),
            StoredKind::Text { fallback, .. } => fallback.to_owned(),
        }
    }
}

pub use vigie_scout::settings::{
    BACKFILL_DAYS, BACKFILL_DAYS_SETTING, DEFAULT_MODEL, DEFAULT_MODEL_FALLBACK,
    FETCH_LIMIT_SETTING, SCOUT_MODEL, SLACK_MAX_CALLS_SETTING, USER_NAME_SETTING,
};

pub use vigie_actions::replies::REPLIES_MODEL;

pub use vigie_channels::channels::config::FETCH_LIMIT;
pub use vigie_channels::channels::slack_mcp::SLACK_MAX_CALLS;

/// A model setting's check (spec §1.7): `mimic/<id>` with an optional `:low|medium|high|xhigh|max`, as Mimic's client
/// resolves it; another provider is refused, as Vigie calls its models through Mimic only.
fn check_scout_model(model: &str) -> Result<(), Error> {
    check_model(SCOUT_MODEL, model)
}

fn check_default_model(model: &str) -> Result<(), Error> {
    check_model(DEFAULT_MODEL, model)
}

fn check_replies_model(model: &str) -> Result<(), Error> {
    check_model(REPLIES_MODEL, model)
}

/// The longest `scout.user-name`, in characters: a few names, never a paragraph of the prompt.
const USER_NAME_MAX: usize = 200;

/// `scout.user-name` goes into the scan prompt as one line: no line break nor other control character, and short.
fn check_user_name(names: &str) -> Result<(), Error> {
    if names.chars().any(char::is_control) {
        return Err(Error::refused(format!(
            "{USER_NAME_SETTING} takes names on one line, comma-separated (\"Camille, Cam\"), not {}",
            repr(names)
        )));
    }
    let count = names.chars().count();
    if count > USER_NAME_MAX {
        return Err(Error::refused(format!(
            "{USER_NAME_SETTING} is {count} characters: the longest is {USER_NAME_MAX}"
        )));
    }
    Ok(())
}

/// The settings Vigie stores, in the order of their rows.
pub const STORED: &[StoredSpec] = &[
    StoredSpec {
        id: SCOUT_MODEL,
        section: Section::Models,
        label: |w| format!("{} model", w.scout_sentence()),
        note: |w| {
            format!(
                "The model each {} judges its messages with, and the calendar orders too; empty uses the default model (models.default).",
                w.scan.one
            )
        },
        kind: StoredKind::Text {
            fallback: "",
            check: Some(check_scout_model),
        },
        when: None,
    },
    StoredSpec {
        id: DEFAULT_MODEL,
        section: Section::Models,
        label: |_| "Default model".to_owned(),
        note: |_| {
            "The model every call falls back to when the setting of its own is empty. Vigie calls Mimic (mimic/…) over HTTP, so only mimic/ models are taken."
                .to_owned()
        },
        kind: StoredKind::Text {
            fallback: DEFAULT_MODEL_FALLBACK,
            check: Some(check_default_model),
        },
        when: None,
    },
    StoredSpec {
        id: REPLIES_MODEL,
        section: Section::Models,
        label: |_| "Replies model".to_owned(),
        note: |_| {
            "The model that writes reply drafts, decision and refusal drafts, done notes and commitment acknowledgements; empty uses the default model (models.default)."
                .to_owned()
        },
        kind: StoredKind::Text {
            fallback: "",
            check: Some(check_replies_model),
        },
        when: None,
    },
    StoredSpec {
        id: USER_NAME_SETTING,
        section: Section::Scout,
        label: |_| "Your names".to_owned(),
        note: |w| {
            format!(
                "The name and nicknames people call you by in messages, comma-separated (\"Camille, Cam\"). Each {} reads a message calling you by one of them, with no mention, as addressed to you. Empty: its prompt names no one.",
                w.scan.one
            )
        },
        kind: StoredKind::Text {
            fallback: "",
            check: Some(check_user_name),
        },
        when: None,
    },
    StoredSpec {
        id: SLACK_MAX_CALLS_SETTING,
        section: Section::Scout,
        label: |w| format!("Slack calls per {}", w.scan.one),
        note: |w| {
            format!(
                "Caps the Slack fetches of each {}; one started by hand with its own limit overrides it.",
                w.scan.one
            )
        },
        kind: StoredKind::Int {
            fallback: SLACK_MAX_CALLS,
            min: 1,
        },
        when: Some(("scout.source.slack", "on")),
    },
    StoredSpec {
        id: FETCH_LIMIT_SETTING,
        section: Section::Scout,
        label: |_| "Messages per fetch".to_owned(),
        note: |_| {
            "How many messages each fetch reads; a fetch started by hand with its own limit overrides it."
                .to_owned()
        },
        kind: StoredKind::Int {
            fallback: FETCH_LIMIT,
            min: 1,
        },
        when: None,
    },
    StoredSpec {
        id: BACKFILL_DAYS_SETTING,
        section: Section::Scout,
        label: |_| "Days of history the first scan reads".to_owned(),
        note: |w| {
            format!(
                "A source never scanned starts this far back. One that has a place of its own keeps it, and every later {} reads from there.",
                w.scan.one
            )
        },
        kind: StoredKind::Int {
            fallback: BACKFILL_DAYS,
            min: 1,
        },
        when: None,
    },
];

/// The stored setting `id`.
pub fn stored_spec(id: &str) -> Option<&'static StoredSpec> {
    STORED.iter().find(|spec| spec.id == id)
}

/// The value of stored setting `spec` as its row shows it: its default when nothing valid is stored.
pub fn stored_value(db: &Db, spec: &StoredSpec) -> Result<String, Error> {
    match spec.kind {
        StoredKind::Int { fallback, .. } => Ok(stored_int(db, spec.id, fallback)?.to_string()),
        StoredKind::Text { fallback, .. } => stored_text(db, spec.id, fallback),
    }
}

/// The control a stored setting edits with: numbers and text type, models pick.
fn stored_control(spec: &StoredSpec) -> Control {
    match (spec.id, spec.kind) {
        (SCOUT_MODEL | DEFAULT_MODEL | REPLIES_MODEL, _) => Control::Model {
            off: None,
            enforce: None,
        },
        (_, StoredKind::Int { min, .. }) => Control::Number { min },
        (id, StoredKind::Text { .. }) => Control::text_for(id),
    }
}

/// A stored setting's row, as `config get` shows it.
pub fn stored_row(db: &Db, spec: &StoredSpec, w: &Words) -> Result<Setting, Error> {
    let fallback = spec.fallback();
    let source = if is_stored(db, spec.id)? {
        "settings table".to_owned()
    } else if fallback.is_empty() {
        "settings table (unset: none)".to_owned()
    } else {
        format!("settings table (unset: default {fallback})")
    };
    Ok(Setting {
        default: Some(fallback),
        note: (spec.note)(w),
        set: Some(config_set(spec.id)),
        source,
        unset: Some(config_unset(spec.id)),
        value: Some(stored_value(db, spec)?),
        when: spec.when.map(|(other, is)| When::is(other, is)),
        ..Setting::new(
            spec.id,
            spec.section,
            &(spec.label)(w),
            Applies::Live,
            stored_control(spec),
        )
    })
}

/// `config set` on a stored setting: text is checked and stored (empty forgets it), a number whole and at or above its
/// floor.
pub fn write_stored(
    db: &Db,
    spec: &StoredSpec,
    value: &str,
    w: &Words,
    now: f64,
) -> Result<(), Error> {
    let trimmed = js_trim(value);
    let stored = match spec.kind {
        StoredKind::Text { check, .. } => {
            if trimmed.is_empty() {
                return forget_value(db, spec.id);
            }
            if let Some(check) = check {
                check(trimmed)?;
            }
            trimmed.to_owned()
        }
        StoredKind::Int { min, .. } => {
            let n = (!trimmed.is_empty())
                .then(|| js_integer(trimmed))
                .flatten()
                .filter(|n| *n >= min);
            let Some(n) = n else {
                return Err(Error::refused(format!(
                    "{} takes a whole number of at least {min}, not {}",
                    repr(&(spec.label)(w)),
                    repr(value)
                )));
            };
            n.to_string()
        }
    };
    store_value(db, spec.id, &stored, now)
}

/// Give stored setting `spec` its default back.
pub fn forget_stored(db: &Db, spec: &StoredSpec) -> Result<(), Error> {
    forget_value(db, spec.id)
}
