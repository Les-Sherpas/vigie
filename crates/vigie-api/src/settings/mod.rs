//! Settings (spec §1.5): the rows Vigie owns, in the page's `Setting` shape and slot order, and the writes `config set`
//! and `config unset` make on them. The integrator may merge these rows into its own page and forward the writes of
//! their ids; the main-only check and the `direct` flag stay with it.
//!
//! The rows come in this order: the model rows (`scout.model`, `models.default`, `replies.model`), the Scout section
//! (switches, Add, limits), what the [`SettingsProvider`]s add after them, then the three prompt rows. A later feature
//! that owns more rows (the channel allowlists and ntfy, a scout's own
//! switch) registers a provider: [`Providers`] is handed to [`crate::app_with`].

pub mod row;
pub mod rows;
pub mod scout;
pub mod stored;
pub mod words;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::{Value, json};
use vigie_core::json::js_trim;
use vigie_core::{Env, Error};
use vigie_db::Db;
use vigie_store::prompts;
use vigie_store::sources::{SCOUT_SOURCES, add_source, unlist_source};

use row::{Control, Setting, is_changed, tab_of, visible_rows};
use rows::{ADD_ROW, PROMPT_ROW, SOURCE_ROW, prompt_rows, scout_rows};
use stored::{forget_stored, stored_row, stored_spec, write_stored};
use words::Words;

/// Rows and writes a later feature owns, beside Vigie's own.
pub trait SettingsProvider: std::fmt::Debug + Send + Sync {
    /// The rows it adds to the Scout section, after the limits, in order.
    fn rows(&self, db: &Db, env: &Env, words: &Words) -> Result<Vec<Setting>, Error>;

    /// Write `value` to `id` when the row is its own: whether it was.
    fn set(&self, _db: &Db, _env: &Env, _id: &str, _value: &str, _now: f64) -> Result<bool, Error> {
        Ok(false)
    }

    /// Give `row` its default back when it is its own: whether it was.
    fn unset(&self, _db: &Db, _env: &Env, _row: &Setting, _now: f64) -> Result<bool, Error> {
        Ok(false)
    }
}

/// The registered providers, in registration order.
#[derive(Debug, Clone, Default)]
pub struct Providers(Vec<Arc<dyn SettingsProvider>>);

impl Providers {
    /// These and the ones before them.
    #[must_use]
    pub fn with(mut self, provider: Arc<dyn SettingsProvider>) -> Providers {
        self.0.push(provider);
        self
    }

    fn set(&self, db: &Db, env: &Env, id: &str, value: &str, now: f64) -> Result<bool, Error> {
        for provider in &self.0 {
            if provider.set(db, env, id, value, now)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn unset(&self, db: &Db, env: &Env, row: &Setting, now: f64) -> Result<bool, Error> {
        for provider in &self.0 {
            if provider.unset(db, env, row, now)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Every row Vigie owns, in order.
pub fn settings(db: &Db, env: &Env, providers: &Providers) -> Result<Vec<Setting>, Error> {
    let w = Words::read(db)?;
    let mut out = Vec::new();
    for id in [
        stored::SCOUT_MODEL,
        stored::DEFAULT_MODEL,
        stored::REPLIES_MODEL,
    ] {
        if let Some(spec) = stored_spec(id) {
            out.push(stored_row(db, spec, &w)?);
        }
    }
    out.extend(scout_rows(db, &w)?);
    for provider in &providers.0 {
        out.extend(provider.rows(db, env, &w)?);
    }
    out.extend(prompt_rows(db)?);
    Ok(out)
}

/// A row as the API answers it: its tab, whether it differs from its default, and whether its `when` shows it (its
/// id among `shown`).
pub fn api_row(row: &Setting, shown: &BTreeSet<String>) -> Result<Value, Error> {
    let mut value = serde_json::to_value(row).map_err(Error::internal)?;
    let tab = tab_of(row.section)
        .ok_or_else(|| Error::internal(format!("section {} is on no tab", row.section.name())))?;
    if let Value::Object(fields) = &mut value {
        fields.insert("changed".into(), json!(is_changed(row)));
        fields.insert(
            "tab".into(),
            serde_json::to_value(tab).map_err(Error::internal)?,
        );
        fields.insert("visible".into(), json!(shown.contains(&row.id)));
    }
    Ok(value)
}

/// The ids `when` keeps among `rows`: the API holds no edit in flight.
pub fn shown_ids(rows: &[Setting]) -> BTreeSet<String> {
    visible_rows(rows, &BTreeMap::new())
        .into_iter()
        .map(|r| r.id.clone())
        .collect()
}

/// `GET /v1/settings`: every row, as the API answers it.
pub fn rows_json(db: &Db, env: &Env, providers: &Providers) -> Result<Vec<Value>, Error> {
    let rows = settings(db, env, providers)?;
    let shown = shown_ids(&rows);
    rows.iter().map(|row| api_row(row, &shown)).collect()
}

/// Whether `id` is one of Vigie's settings: a stored one, a prompt's, the Add row, a source's switch or a provider's.
fn owned(db: &Db, env: &Env, providers: &Providers, id: &str) -> Result<bool, Error> {
    if stored_spec(id).is_some()
        || id == ADD_ROW
        || id
            .strip_prefix(PROMPT_ROW)
            .is_some_and(|p| prompts::find(p).is_some())
        || id
            .strip_prefix(SOURCE_ROW)
            .is_some_and(|s| SCOUT_SOURCES.contains(&s))
    {
        return Ok(true);
    }
    Ok(settings(db, env, providers)?.iter().any(|row| row.id == id))
}

fn no_setting(id: &str) -> Error {
    Error::NotFound(format!(
        "no Vigie setting {id:?}: GET /v1/settings lists them"
    ))
}

/// One row by id, read back after a write. A stored setting whose row is not drawn (Slack's limit while Slack is not
/// listed) answers its row all the same.
fn reread(
    db: &Db,
    env: &Env,
    providers: &Providers,
    id: &str,
    reset: bool,
) -> Result<Value, Error> {
    let rows = settings(db, env, providers)?;
    let shown = shown_ids(&rows);
    if let Some(row) = rows.iter().find(|r| r.id == id) {
        return api_row(row, &shown);
    }
    if let Some(spec) = stored_spec(id) {
        let w = Words::read(db)?;
        return api_row(&stored_row(db, spec, &w)?, &shown);
    }
    let what = if reset { "reset" } else { "write" };
    Err(Error::refused(format!("{id} vanished after its {what}")))
}

/// `config set`: write one Vigie setting, then answer its row as `GET /v1/settings` would. An id that is not Vigie's
/// is not found; a switch whose scout Vigie turns on or off through its own verb is refused naming it, unless a
/// provider writes it.
pub fn set_setting(
    db: &Db,
    env: &Env,
    providers: &Providers,
    id: &str,
    value: &str,
    now: f64,
) -> Result<Value, Error> {
    if !owned(db, env, providers, id)? {
        return Err(no_setting(id));
    }
    if let Some(spec) = stored_spec(id) {
        let w = Words::read(db)?;
        write_stored(db, spec, value, &w, now)?;
    } else if let Some(prompt) = id
        .strip_prefix(PROMPT_ROW)
        .filter(|p| prompts::find(p).is_some())
    {
        prompts::set(db, prompt, value, now)?;
    } else if id == ADD_ROW {
        let before = settings(db, env, providers)?
            .into_iter()
            .find(|r| r.id == ADD_ROW);
        let source = js_trim(value);
        if source.is_empty() {
            return Err(Error::refused(format!(
                "{ADD_ROW} takes a source: {}",
                SCOUT_SOURCES.join(", ")
            )));
        }
        add_source(db, source, now)?;
        // The last source listed leaves nothing to add: the row is gone, as asked, and its last state says so.
        if !settings(db, env, providers)?
            .iter()
            .any(|r| r.id == ADD_ROW)
            && let Some(mut row) = before
        {
            if let Control::Submenu { options } = &mut row.control {
                options.truncate(1);
            }
            let shown = shown_ids(&[row.clone()]);
            return api_row(&row, &shown);
        }
    } else if !providers.set(db, env, id, value, now)? {
        let Some(source) = id.strip_prefix(SOURCE_ROW) else {
            return Err(Error::refused(format!("{id} is read-only here")));
        };
        let verb = match js_trim(value) {
            "on" => "enable",
            "off" => "disable",
            _ => {
                return Err(Error::refused(format!(
                    "{id} takes on or off, not {}",
                    vigie_core::json::repr(value)
                )));
            }
        };
        return Err(Error::refused(format!(
            "{id} has its own verb: vigie scout {verb} --source {source}"
        )));
    }
    reread(db, env, providers, id, false)
}

/// `config unset`: give a Vigie setting its default back, then answer its row as `GET /v1/settings` would.
pub fn unset_setting(
    db: &Db,
    env: &Env,
    providers: &Providers,
    id: &str,
    now: f64,
) -> Result<Value, Error> {
    if !owned(db, env, providers, id)? {
        return Err(no_setting(id));
    }
    let rows = settings(db, env, providers)?;
    let row = if let Some(row) = rows.into_iter().find(|r| r.id == id) {
        row
    } else {
        let spec = stored_spec(id).ok_or_else(|| no_setting(id))?;
        stored_row(db, spec, &Words::read(db)?)?
    };
    if row.default.is_none() {
        return Err(Error::refused(format!(
            "{id} has no default: config set --id {id} --value …"
        )));
    }
    if let Some(spec) = stored_spec(id) {
        forget_stored(db, spec)?;
    } else if let Some(prompt) = id
        .strip_prefix(PROMPT_ROW)
        .filter(|p| prompts::find(p).is_some())
    {
        prompts::unset(db, prompt)?;
    } else if !providers.unset(db, env, &row, now)? {
        return Err(Error::refused(format!(
            "{id} resets through its own verb: vigie {}",
            row.unset.unwrap_or_default().join(" ")
        )));
    }
    reread(db, env, providers, id, true)
}

/// `POST /v1/settings/{id}/remove`: take a listed scout off Settings → Scout. One that is on is turned off first, by
/// the provider that writes its switch; without one, it is refused naming the verb.
pub fn remove_listed(
    db: &Db,
    env: &Env,
    providers: &Providers,
    id: &str,
    now: f64,
) -> Result<(), Error> {
    let Some(source) = id.strip_prefix(SOURCE_ROW) else {
        return Err(Error::refused(format!(
            "{id} is not removed here: only a listed scout ({SOURCE_ROW}*) is"
        )));
    };
    let listed = vigie_store::sources::listed_sources(db)?;
    if !listed.contains(&source) {
        return Err(Error::refused(format!(
            "no listed scout {id}: vigie scout sources lists them"
        )));
    }
    if vigie_store::sources::running_sources(db)?.contains(source) {
        providers.set(db, env, id, "off", now)?;
    }
    unlist_source(db, source, now)?;
    Ok(())
}
