//! What is checked of the snapshot before anything is written (spec §6.1 "Source checks"): it is a database at the
//! shape the importer reads, and no workspace but W holds rows in a to-do or scout table.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use crate::report::{Foreign, ImportError};

/// The tables whose rows belong to a workspace and that the import copies: a row of another workspace refuses.
pub const WORKSPACE_TABLES: [&str; 11] = [
    "todos",
    "todo_events",
    "todo_proposals",
    "todo_sources",
    "todo_subjects",
    "todo_followups",
    "reply_drafts",
    "scout_scans",
    "scout_cursors",
    "scout_seen",
    "source_icons",
];

/// The snapshot at `path`, opened for reading only and never written, and its `user_version`.
pub fn open(path: &Path) -> Result<(Connection, i64), ImportError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| ImportError::Bad(format!("state.db cannot be opened: {e}")))?;
    conn.pragma_update(None, "query_only", true)?;
    let version = conn
        .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
        .map_err(|e| ImportError::Bad(format!("state.db is not a SQLite database: {e}")))?;
    Ok((conn, version))
}

/// The rows of every workspace but `w` in the to-do and scout tables, per workspace and table.
pub fn foreign_rows(conn: &Connection, w: &str) -> Result<Vec<Foreign>, ImportError> {
    let mut out = Vec::new();
    for table in WORKSPACE_TABLES {
        let mut stmt = conn.prepare(&format!(
            "SELECT workspace, count(*) FROM {table} WHERE workspace <> ?1 GROUP BY workspace ORDER BY workspace"
        ))?;
        let rows = stmt
            .query_map([w], |row| {
                Ok(Foreign {
                    workspace: row.get(0)?,
                    table: table.to_owned(),
                    rows: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        out.extend(rows);
    }
    Ok(out)
}
