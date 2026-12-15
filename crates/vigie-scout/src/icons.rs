//! A scout source's own icon (`source_icons`): the picture the user uploads in Settings → Scout in place of the
//! source's logo, which the web app ships. Only a PNG, JPEG or WebP of at most [`ICON_MAX`] bytes is stored, so nothing
//! stored can carry script; the web app redraws any picked file, SVG included, into a PNG before it uploads. A change
//! of an icon is a source write: it bumps `generation`.

use rusqlite::OptionalExtension as _;
use serde::Serialize;
use vigie_core::Error;
use vigie_core::digest::sha256_hex;
use vigie_db::Db;
use vigie_store::generation;

use super::Source;

/// The largest icon stored: 512 KiB.
pub const ICON_MAX: usize = 512 * 1024;

/// The types an icon may have.
pub const ICON_TYPES: [&str; 3] = ["image/png", "image/jpeg", "image/webp"];

/// One stored icon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Icon {
    pub mime: String,
    pub bytes: Vec<u8>,
    pub sha: String,
}

/// A source's icon as the API lists it: where to fetch it, its hash in the URL so a new upload is a new URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IconRef {
    pub source: Source,
    pub url: String,
}

/// The first 16 hex digits of the bytes' SHA-256: the icon's version in its URL and its `ETag`.
pub fn sha_of(bytes: &[u8]) -> String {
    let mut id = sha256_hex(bytes);
    id.truncate(16);
    id
}

/// The URL `GET /v1/sources/{source}/icon` answers at for this version.
pub fn url(source: Source, sha: &str) -> String {
    format!("/v1/sources/{source}/icon?v={sha}")
}

/// `source`'s stored icon, if any.
pub fn stored(db: &Db, source: Source) -> Result<Option<Icon>, Error> {
    Ok(db
        .conn()
        .query_row(
            "SELECT mime, bytes, sha FROM source_icons WHERE source=?",
            [source.name()],
            |row| {
                Ok(Icon {
                    mime: row.get(0)?,
                    bytes: row.get(1)?,
                    sha: row.get(2)?,
                })
            },
        )
        .optional()?)
}

/// Every stored icon, in [`Source::ALL`] order.
pub fn list(db: &Db) -> Result<Vec<IconRef>, Error> {
    let mut stmt = db.conn().prepare("SELECT source, sha FROM source_icons")?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut icons: Vec<IconRef> = rows
        .into_iter()
        .filter_map(|(name, sha)| {
            Source::parse(&name).map(|source| IconRef {
                url: url(source, &sha),
                source,
            })
        })
        .collect();
    icons.sort_by_key(|i| i.source);
    Ok(icons)
}

/// Store `bytes` as `source`'s icon, replacing any; the caller checked the type and size. Returns its reference.
pub fn set(db: &Db, source: Source, mime: &str, bytes: &[u8], now: f64) -> Result<IconRef, Error> {
    let sha = sha_of(bytes);
    db.tx(|conn| -> Result<(), Error> {
        conn.execute(
            "INSERT INTO source_icons (source, mime, bytes, sha, set_ts) VALUES (?,?,?,?,?)
             ON CONFLICT(source) DO UPDATE
             SET mime=excluded.mime, bytes=excluded.bytes, sha=excluded.sha, set_ts=excluded.set_ts",
            rusqlite::params![source.name(), mime, bytes, sha, now],
        )?;
        generation::bump(conn)?;
        Ok(())
    })?;
    Ok(IconRef {
        url: url(source, &sha),
        source,
    })
}

/// Drop `source`'s icon, so its logo shows again. Answers whether one was stored.
pub fn reset(db: &Db, source: Source) -> Result<bool, Error> {
    db.tx(|conn| -> Result<bool, Error> {
        let removed = conn.execute("DELETE FROM source_icons WHERE source=?", [source.name()])? > 0;
        if removed {
            generation::bump(conn)?;
        }
        Ok(removed)
    })
}
