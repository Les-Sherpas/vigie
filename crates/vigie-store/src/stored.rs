//! Vigie's stored settings (the `settings` table, one row per id). Each reader passes its own code default, so this
//! module imports none of them and every module that reads a setting may import it without a cycle.

use rusqlite::OptionalExtension as _;
use vigie_core::Error;
use vigie_core::json::js_integer;
use vigie_db::Db;

fn value_of(db: &Db, id: &str) -> Result<Option<String>, Error> {
    Ok(db
        .conn()
        .query_row("SELECT value FROM settings WHERE id=?", [id], |row| {
            row.get(0)
        })
        .optional()?)
}

/// Whether `id` has a row: the inventory says "stored" or "default" beside the value.
pub fn is_stored(db: &Db, id: &str) -> Result<bool, Error> {
    Ok(value_of(db, id)?.is_some())
}

/// The stored text for `id`, else `fallback`; the reader owns validating it.
pub fn stored_text(db: &Db, id: &str, fallback: &str) -> Result<String, Error> {
    Ok(value_of(db, id)?.unwrap_or_else(|| fallback.to_owned()))
}

pub fn store_value(db: &Db, id: &str, value: &str, now: f64) -> Result<(), Error> {
    db.conn().execute(
        "INSERT INTO settings (id, value, updated_ts) VALUES (?,?,?)
         ON CONFLICT(id) DO UPDATE SET value=excluded.value, updated_ts=excluded.updated_ts",
        rusqlite::params![id, value, now],
    )?;
    Ok(())
}

/// The stored whole number for `id`, else `fallback`; a row that no longer parses reads as the default too.
pub fn stored_int(db: &Db, id: &str, fallback: i64) -> Result<i64, Error> {
    Ok(value_of(db, id)?
        .and_then(|v| js_integer(&v))
        .unwrap_or(fallback))
}

/// Drop `id`'s row, so its reader falls back to its code default.
pub fn forget_value(db: &Db, id: &str) -> Result<(), Error> {
    db.conn().execute("DELETE FROM settings WHERE id=?", [id])?;
    Ok(())
}
