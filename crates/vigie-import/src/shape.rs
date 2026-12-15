//! The source schema, checked by shape and not by number (spec §6.1): the host's `user_version` moves with
//! migrations that touch nothing here, so every source table the import reads is compared, by `PRAGMA table_info`,
//! with the columns the importer expects (the shapes at `user_version` 37). A table the importer copies whole must
//! match column for column; a table it only looks things up in (`subjects`, `workspaces`, `crons`, `cron_schedule`)
//! must hold the columns it reads, whatever else the host keeps there. A later host migration that changes one
//! of these tables updates this list in the same release.

use rusqlite::Connection;
use vigie_core::Error;

use crate::report::Mismatch;

/// One column: its name and declared type, as `PRAGMA table_info` spells them.
pub type Column = (&'static str, &'static str);

/// One source table and the columns expected of it.
#[derive(Debug)]
pub struct Shape {
    pub table: &'static str,
    pub columns: &'static [Column],
    /// Every column of the table is listed: an extra one is a mismatch too.
    pub exact: bool,
}

const WS: Column = ("workspace", "TEXT");

pub const SHAPES: &[Shape] = &[
    Shape {
        table: "todos",
        exact: true,
        columns: &[
            WS,
            ("id", "TEXT"),
            ("text", "TEXT"),
            ("source", "TEXT"),
            ("state", "TEXT"),
            ("postponed_until", "REAL"),
            ("note", "TEXT"),
            ("created_ts", "REAL"),
            ("updated_ts", "REAL"),
            ("recorded_by", "TEXT"),
            ("title", "TEXT"),
            ("level", "TEXT"),
            ("old_id", "TEXT"),
            ("seen_ts", "REAL"),
            ("state_ts", "REAL"),
            ("channel", "TEXT"),
            ("cited_ts", "REAL"),
            ("commitment", "INTEGER"),
            ("due_ts", "REAL"),
        ],
    },
    Shape {
        table: "todo_events",
        exact: true,
        columns: &[
            ("id", "INTEGER"),
            WS,
            ("todo_id", "TEXT"),
            ("ts", "REAL"),
            ("state", "TEXT"),
            ("postponed_until", "REAL"),
            ("note", "TEXT"),
            ("source", "TEXT"),
            ("level", "TEXT"),
        ],
    },
    Shape {
        table: "todo_proposals",
        exact: true,
        columns: &[
            ("seq", "INTEGER"),
            WS,
            ("id", "TEXT"),
            ("level", "TEXT"),
            ("title", "TEXT"),
            ("source", "TEXT"),
            ("evidence", "TEXT"),
            ("proposer", "TEXT"),
            ("ts", "REAL"),
            ("msg_ts", "REAL"),
            ("unsure_ts", "REAL"),
        ],
    },
    Shape {
        table: "todo_sources",
        exact: true,
        columns: &[
            WS,
            ("todo_id", "TEXT"),
            ("channel", "TEXT"),
            ("msg_id", "TEXT"),
            ("permalink", "TEXT"),
            ("sender", "TEXT"),
            ("msg_ts", "REAL"),
            ("chat", "TEXT"),
        ],
    },
    Shape {
        table: "todo_subjects",
        exact: true,
        columns: &[
            WS,
            ("todo_id", "TEXT"),
            ("subject_slug", "TEXT"),
            ("created_ts", "REAL"),
        ],
    },
    Shape {
        table: "todo_followups",
        exact: true,
        columns: &[
            ("id", "INTEGER"),
            WS,
            ("todo_id", "TEXT"),
            ("channel", "TEXT"),
            ("msg_id", "TEXT"),
            ("permalink", "TEXT"),
            ("sender", "TEXT"),
            ("msg_ts", "REAL"),
            ("chat", "TEXT"),
            ("kind", "TEXT"),
            ("op", "TEXT"),
            ("spec", "TEXT"),
            ("state", "TEXT"),
            ("answer", "TEXT"),
            ("draft", "TEXT"),
            ("comment", "TEXT"),
            ("event_id", "TEXT"),
            ("current", "TEXT"),
            ("scout", "TEXT"),
            ("token", "TEXT"),
            ("dispatched_ts", "REAL"),
            ("result", "TEXT"),
            ("error", "TEXT"),
            ("created_ts", "REAL"),
            ("updated_ts", "REAL"),
        ],
    },
    Shape {
        table: "reply_drafts",
        exact: true,
        columns: &[
            ("id", "INTEGER"),
            WS,
            ("todo_id", "TEXT"),
            ("channel", "TEXT"),
            ("msg_id", "TEXT"),
            ("recipient", "TEXT"),
            ("version", "INTEGER"),
            ("option", "INTEGER"),
            ("parent_id", "INTEGER"),
            ("instruction", "TEXT"),
            ("body", "TEXT"),
            ("model", "TEXT"),
            ("created_ts", "REAL"),
            ("decision", "TEXT"),
            ("decided_ts", "REAL"),
            ("sent_id", "TEXT"),
            ("error", "TEXT"),
        ],
    },
    Shape {
        table: "todos_fts",
        exact: true,
        columns: &[
            ("title", ""),
            ("text", ""),
            ("ident", ""),
            ("senders", ""),
            ("channels", ""),
        ],
    },
    Shape {
        table: "scout_scans",
        exact: true,
        columns: &[
            WS,
            ("source", "TEXT"),
            ("created_ts", "REAL"),
            ("scan_start_ts", "REAL"),
            ("scan_end_ts", "REAL"),
        ],
    },
    Shape {
        table: "scout_cursors",
        exact: true,
        columns: &[
            WS,
            ("source", "TEXT"),
            ("scope", "TEXT"),
            ("cursor", "TEXT"),
            ("updated_ts", "REAL"),
        ],
    },
    Shape {
        table: "scout_seen",
        exact: true,
        columns: &[
            WS,
            ("source", "TEXT"),
            ("msg_id", "TEXT"),
            ("seen_ts", "REAL"),
        ],
    },
    Shape {
        table: "source_icons",
        exact: true,
        columns: &[
            WS,
            ("source", "TEXT"),
            ("mime", "TEXT"),
            ("bytes", "BLOB"),
            ("sha", "TEXT"),
            ("set_ts", "REAL"),
        ],
    },
    Shape {
        table: "prompt_overrides",
        exact: true,
        columns: &[
            ("id", "TEXT"),
            ("text", "TEXT"),
            ("default_sha", "TEXT"),
            ("set_ts", "REAL"),
        ],
    },
    Shape {
        table: "settings",
        exact: true,
        columns: &[
            WS,
            ("id", "TEXT"),
            ("value", "TEXT"),
            ("updated_ts", "REAL"),
        ],
    },
    Shape {
        table: "id_seq",
        exact: true,
        columns: &[WS, ("last", "INTEGER")],
    },
    Shape {
        table: "secrets",
        exact: true,
        columns: &[
            ("scope", "TEXT"),
            ("name", "TEXT"),
            ("sealed", "BLOB"),
            ("hint", "TEXT"),
            ("set_ts", "INTEGER"),
            ("rotated_ts", "INTEGER"),
            ("last_read_ts", "INTEGER"),
        ],
    },
    Shape {
        table: "crons",
        exact: false,
        columns: &[
            WS,
            ("name", "TEXT"),
            ("schedule", "TEXT"),
            ("action", "TEXT"),
            ("enabled", "INTEGER"),
            ("last_run_ts", "REAL"),
            ("last_result", "TEXT"),
        ],
    },
    Shape {
        table: "cron_schedule",
        exact: false,
        columns: &[("job_id", "TEXT"), ("next_run", "REAL")],
    },
    Shape {
        table: "subjects",
        exact: false,
        columns: &[WS, ("slug", "TEXT"), ("closed_ts", "REAL")],
    },
    Shape {
        table: "workspaces",
        exact: false,
        columns: &[("key", "TEXT"), ("model", "TEXT")],
    },
];

/// The columns a table is expected to hold, `workspace` left out: what the import copies.
pub fn copied(table: &str) -> Vec<&'static str> {
    SHAPES
        .iter()
        .find(|shape| shape.table == table)
        .map_or_else(Vec::new, |shape| {
            shape
                .columns
                .iter()
                .map(|(name, _)| *name)
                .filter(|name| *name != "workspace")
                .collect()
        })
}

/// The columns `table` has in `conn`, in table order: `(name, declared type)`. Empty for a table that is not there.
fn found(conn: &Connection, table: &str) -> Result<Vec<(String, String)>, Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Every difference between the snapshot's tables and what the importer expects, in table order.
pub fn check(source: &Connection) -> Result<Vec<Mismatch>, Error> {
    let mut out = Vec::new();
    for shape in SHAPES {
        let have = found(source, shape.table)?;
        if have.is_empty() {
            out.push(Mismatch {
                table: shape.table.to_owned(),
                column: String::new(),
                problem: "table missing".to_owned(),
                expected: None,
                found: None,
            });
            continue;
        }
        for (name, kind) in shape.columns {
            match have.iter().find(|(n, _)| n == name) {
                None => out.push(Mismatch {
                    table: shape.table.to_owned(),
                    column: (*name).to_owned(),
                    problem: "missing".to_owned(),
                    expected: Some((*kind).to_owned()),
                    found: None,
                }),
                Some((_, actual)) if !actual.eq_ignore_ascii_case(kind) => out.push(Mismatch {
                    table: shape.table.to_owned(),
                    column: (*name).to_owned(),
                    problem: "type".to_owned(),
                    expected: Some((*kind).to_owned()),
                    found: Some(actual.clone()),
                }),
                Some(_) => {}
            }
        }
        if shape.exact {
            for (name, actual) in &have {
                if !shape.columns.iter().any(|(n, _)| n == name) {
                    out.push(Mismatch {
                        table: shape.table.to_owned(),
                        column: name.clone(),
                        problem: "unexpected".to_owned(),
                        expected: None,
                        found: Some(actual.clone()),
                    });
                }
            }
        }
    }
    Ok(out)
}

/// The refusal's one line: the first differing table and column, and how many more there are.
pub fn describe(mismatches: &[Mismatch]) -> String {
    let Some(first) = mismatches.first() else {
        return "the source schema matches".to_owned();
    };
    let what = if first.column.is_empty() {
        format!("{} {}", first.table, first.problem)
    } else {
        format!("{}.{} {}", first.table, first.column, first.problem)
    };
    let types = match (&first.expected, &first.found) {
        (Some(expected), Some(found)) => format!(" (expected {expected}, found {found})"),
        _ => String::new(),
    };
    let more = match mismatches.len() {
        1 => String::new(),
        n => format!(", and {} more", n - 1),
    };
    format!("the snapshot's schema is not the one this import reads: {what}{types}{more}")
}
