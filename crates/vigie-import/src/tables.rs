//! The table-by-table rules of spec §6.1, run on the connection of the import's one transaction: each source table's
//! rows of the home workspace W copied into Vigie's table of the same name without `workspace` (ids kept, so the journal
//! order and every reference hold), the rows that become another table, and the rows the rule picks out of a table
//! Vigie shares with other keys (`settings`, `schedules`).

use std::collections::HashSet;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension as _, params_from_iter};
use vigie_core::Error;
use vigie_core::iso::TZ;
use vigie_db::waiting::{WaitingProposal, record_waiting_proposal};
use vigie_hooks::events::IMPORTED_TS;
use vigie_store::prompts;

use crate::report::TableCount;
use crate::shape::copied;

/// The `meta` keys the import writes: what it left of itself (spec §6.1 "Ends by writing `meta`").
pub const WORKSPACE_KEY: &str = "import_workspace";
pub const SHA256_KEY: &str = "import_source_sha256";
pub const USER_VERSION_KEY: &str = "import_user_version";
pub const COUNTS_KEY: &str = "import_counts";

/// The `meta` keys a replace clears: the import's.
pub const META_KEYS: [&str; 5] = [
    IMPORTED_TS,
    WORKSPACE_KEY,
    SHA256_KEY,
    USER_VERSION_KEY,
    COUNTS_KEY,
];

/// The tables whose rows "empty" is about (spec §6.1), in the order a refusal lists them.
pub const IMPORTED: [&str; 12] = [
    "todos",
    "todo_events",
    "todo_sources",
    "todo_tickets",
    "todo_followups",
    "reply_drafts",
    "scout_scans",
    "scout_cursors",
    "scout_seen",
    "source_icons",
    "prompt_overrides",
    "secrets",
];

/// The settings of W that carry over (the model ones come from `workspaces`).
const SETTINGS_PICK: &str = "id LIKE 'scout.%' OR id LIKE 'vocab.%'";

fn plain_select(table: &str, cols: &[&str], order: &str) -> String {
    let picked = if matches!(table, "todos" | "todo_events") {
        cols.iter()
            .map(|c| match *c {
                "state" => STATE_IMPORTED.to_owned(),
                "recorded_by" => RECORDED_BY_IMPORTED.to_owned(),
                _ => format!("\"{c}\""),
            })
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        quoted(cols)
    };
    format!("SELECT {picked} FROM {table} WHERE workspace = ?1 ORDER BY {order}")
}

/// A snapshot's state as Vigie stores it: `delegating` is no state of Vigie's (migration 3), so a to-do or a journal
/// line in it arrives `in_progress`, as migration 3 moves a stored one.
const STATE_IMPORTED: &str =
    "CASE \"state\" WHEN 'delegating' THEN 'in_progress' ELSE \"state\" END AS \"state\"";

/// A snapshot's recorder as Vigie stores it: the user's caller is `user`, no longer `loup` (migration 8), so a to-do
/// the user recorded arrives recorded by `user`, as migration 8 renames a stored one.
const RECORDED_BY_IMPORTED: &str =
    "CASE \"recorded_by\" WHEN 'loup' THEN 'user' ELSE \"recorded_by\" END AS \"recorded_by\"";

fn quoted(cols: &[&str]) -> String {
    cols.iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What one copy saw and wrote.
struct Copied {
    total: i64,
    written: i64,
    /// The first column of each row written, when the caller asked for the keys.
    keys: Vec<String>,
}

/// One copy: `select` (its parameters bound in order) on the snapshot answers rows whose columns are `cols`, each
/// inserted into `table` of Vigie's db with `verb` (`INSERT` or `INSERT OR REPLACE`). A row `keep` refuses is counted
/// and left out.
struct Job<'a> {
    select: &'a str,
    params: &'a [Value],
    verb: &'a str,
    table: &'a str,
    cols: &'a [&'a str],
    keep: &'a dyn Fn(&[Value]) -> bool,
}

fn copy(src: &Connection, dst: &Connection, job: &Job<'_>) -> Result<Copied, Error> {
    let Job {
        select,
        params,
        verb,
        table,
        cols,
        keep,
    } = job;
    let marks = vec!["?"; cols.len()].join(",");
    let mut insert = dst.prepare_cached(&format!(
        "{verb} INTO {table} ({}) VALUES ({marks})",
        quoted(cols)
    ))?;
    let mut stmt = src.prepare(select)?;
    let mut rows = stmt.query(params_from_iter(params.iter()))?;
    let mut out = Copied {
        total: 0,
        written: 0,
        keys: Vec::new(),
    };
    while let Some(row) = rows.next()? {
        let values = (0..cols.len())
            .map(|i| row.get::<_, Value>(i))
            .collect::<rusqlite::Result<Vec<Value>>>()?;
        out.total += 1;
        if !keep(&values) {
            continue;
        }
        insert.execute(params_from_iter(values.iter()))?;
        out.written += 1;
        if let Some(Value::Text(key)) = values.first() {
            out.keys.push(key.clone());
        }
    }
    Ok(out)
}

fn count(conn: &Connection, sql: &str) -> Result<i64, Error> {
    Ok(conn.query_row(sql, [], |r| r.get(0))?)
}

fn count_keys(conn: &Connection, table: &str, column: &str, keys: &[String]) -> Result<i64, Error> {
    let mut stmt = conn.prepare(&format!("SELECT count(*) FROM {table} WHERE {column} = ?1"))?;
    let mut n = 0;
    for key in keys {
        n += stmt.query_row([key], |r| r.get::<_, i64>(0))?;
    }
    Ok(n)
}

/// W's proposals still waiting in the snapshot's `todo_proposals`, in the order they were proposed.
fn waiting_proposals(src: &Connection, w: &str) -> Result<Vec<WaitingProposal>, Error> {
    let mut stmt = src.prepare(
        "SELECT id, level, title, source, evidence, proposer, ts, msg_ts FROM todo_proposals
         WHERE workspace = ?1 ORDER BY seq",
    )?;
    let rows = stmt
        .query_map([w], |r| {
            Ok(WaitingProposal {
                id: r.get(0)?,
                level: r.get(1)?,
                title: r.get(2)?,
                source: r.get(3)?,
                evidence: r.get(4)?,
                proposer: r.get(5)?,
                ts: r.get(6)?,
                msg_ts: r.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// W's proposals still waiting in the snapshot become to-dos, as migration 7 records them. Run once the rest is copied
/// and read (a proposal is no to-do of the host's inbox, which the dry run's reads compare) and before the integrity
/// checks: a held proposal's follow-ups go, a recorded one's now have their to-do. `imported` counts the to-dos
/// written, `skipped` the proposals a to-do already holds (by id or text).
pub fn record_proposals(
    src: &Connection,
    dst: &Connection,
    w: &str,
    now: f64,
) -> Result<TableCount, Error> {
    let proposals = waiting_proposals(src, w)?;
    let mut recorded = 0;
    for p in &proposals {
        if record_waiting_proposal(dst, p, now)? {
            recorded += 1;
        }
    }
    let total = i64::try_from(proposals.len()).unwrap_or(i64::MAX);
    Ok(tally("todo_proposals", total, recorded, total - recorded))
}

fn tally(table: &str, source: i64, imported: i64, skipped: i64) -> TableCount {
    TableCount {
        table: table.to_owned(),
        source,
        imported,
        skipped,
        ok: imported + skipped == source,
    }
}

/// Every row the import owns gone, with the outbox, the event inbox and `meta`'s import keys (what
/// `replace` clears); `scout_pauses`, the boot rows of `schedules` and `settings` and `generation` stay.
pub fn clear(conn: &Connection) -> Result<(), Error> {
    for sql in [
        "DELETE FROM todo_events",
        "DELETE FROM todo_sources",
        "DELETE FROM todo_tickets",
        "DELETE FROM todos_fts",
        "DELETE FROM todos",
        "DELETE FROM reply_drafts",
        "DELETE FROM todo_followups",
        "DELETE FROM scout_scans",
        "DELETE FROM scout_cursors",
        "DELETE FROM scout_seen",
        "DELETE FROM source_icons",
        "DELETE FROM prompt_overrides",
        "DELETE FROM secrets",
        "DELETE FROM id_seq",
        "DELETE FROM outbox",
        "DELETE FROM inbox_events",
    ] {
        conn.execute(sql, [])?;
    }
    let mut stmt = conn.prepare("DELETE FROM meta WHERE key = ?1")?;
    for key in META_KEYS {
        stmt.execute([key])?;
    }
    Ok(())
}

/// The tables of [`IMPORTED`] that hold rows, with their counts, and `meta.imported_ts` when it is set.
pub fn non_empty(conn: &Connection) -> Result<Vec<(String, i64)>, Error> {
    let mut out = Vec::new();
    for table in IMPORTED {
        let rows = count(conn, &format!("SELECT count(*) FROM {table}"))?;
        if rows > 0 {
            out.push((table.to_owned(), rows));
        }
    }
    let marked = count(
        conn,
        &format!("SELECT count(*) FROM meta WHERE key = '{IMPORTED_TS}'"),
    )?;
    if marked > 0 {
        out.push((format!("meta.{IMPORTED_TS}"), marked));
    }
    Ok(out)
}

/// What the import copies out of `src` for workspace `w`, into the (empty or cleared) tables of `dst`: every rule
/// of the table of spec §6.1, in an order that keeps every reference true. `now` is the import's time: the
/// `closed_ts` of a link whose ticket the snapshot lacks, and the `updated_ts` of the two model settings.
pub fn copy_all(
    src: &Connection,
    dst: &Connection,
    w: &str,
    now: f64,
) -> Result<Vec<TableCount>, Error> {
    let workspace = [Value::Text(w.to_owned())];
    let mut counts = Vec::new();
    let all = |_: &[Value]| true;

    let cols = copied("todos");
    let todos = copy(
        src,
        dst,
        &Job {
            select: &plain_select("todos", &cols, "rowid"),
            params: &workspace,
            verb: "INSERT",
            table: "todos",
            cols: &cols,
            keep: &all,
        },
    )?;
    let mut ids: HashSet<String> = HashSet::new();
    {
        let mut stmt = dst.prepare("SELECT id FROM todos")?;
        for id in stmt.query_map([], |r| r.get::<_, String>(0))? {
            ids.insert(id?);
        }
    }
    counts.push(tally(
        "todos",
        todos.total,
        count(dst, "SELECT count(*) FROM todos")?,
        todos.total - todos.written,
    ));

    // The rows that point at a to-do of the snapshot; one that points at none is skipped and counted (a journal
    // line, a cited message or a link the host never kept a foreign key for).
    let known = |at: usize| {
        let ids = &ids;
        move |row: &[Value]| matches!(row.get(at), Some(Value::Text(id)) if ids.contains(id))
    };
    for (table, order) in [("todo_events", "id"), ("todo_sources", "rowid")] {
        let cols = copied(table);
        let at = cols
            .iter()
            .position(|c| *c == "todo_id")
            .unwrap_or_default();
        let done = copy(
            src,
            dst,
            &Job {
                select: &plain_select(table, &cols, order),
                params: &workspace,
                verb: "INSERT",
                table,
                cols: &cols,
                keep: &known(at),
            },
        )?;
        counts.push(tally(
            table,
            done.total,
            count(dst, &format!("SELECT count(*) FROM {table}"))?,
            done.total - done.written,
        ));
    }

    let tickets = copy(
        src,
        dst,
        &Job {
            select: "SELECT s.todo_id, ?1, s.subject_slug, s.created_ts,
                CASE WHEN j.slug IS NULL THEN ?2 ELSE j.closed_ts END
         FROM todo_subjects s
         LEFT JOIN subjects j ON j.workspace = s.workspace AND j.slug = s.subject_slug
         WHERE s.workspace = ?1 ORDER BY s.rowid",
            params: &[Value::Text(w.to_owned()), Value::Real(now)],
            verb: "INSERT",
            table: "todo_tickets",
            cols: &["todo_id", "workspace", "slug", "created_ts", "closed_ts"],
            keep: &known(0),
        },
    )?;
    counts.push(tally(
        "todo_tickets",
        tickets.total,
        count(dst, "SELECT count(*) FROM todo_tickets")?,
        tickets.total - tickets.written,
    ));

    for (table, order) in [
        ("todo_followups", "id"),
        ("reply_drafts", "id"),
        ("scout_scans", "source"),
        ("scout_cursors", "source, scope"),
        ("scout_seen", "source, msg_id"),
        ("source_icons", "source"),
    ] {
        let cols = copied(table);
        let done = copy(
            src,
            dst,
            &Job {
                select: &plain_select(table, &cols, order),
                params: &workspace,
                verb: "INSERT",
                table,
                cols: &cols,
                keep: &all,
            },
        )?;
        counts.push(tally(
            table,
            done.total,
            count(dst, &format!("SELECT count(*) FROM {table}"))?,
            done.total - done.written,
        ));
    }
    // Not copied: refilled from the imported rows with migration 7's `INSERT … SELECT`, keyed by the new rowids.
    dst.execute("DELETE FROM todos_fts", [])?;
    dst.execute(
        "INSERT INTO todos_fts (rowid, title, text, ident, senders, channels)
         SELECT t.rowid, t.title, t.text, t.id,
                COALESCE((SELECT group_concat(s.sender, ' ') FROM todo_sources s WHERE s.todo_id = t.id), ''),
                COALESCE((SELECT group_concat(DISTINCT s.channel) FROM todo_sources s WHERE s.todo_id = t.id), t.source)
         FROM todos t",
        [],
    )?;
    counts.push(tally(
        "todos_fts",
        todos.total,
        count(dst, "SELECT count(*) FROM todos_fts")?,
        todos.total - todos.written,
    ));

    let wanted: Vec<Value> = prompts::ids()
        .into_iter()
        .map(|id| Value::Text(id.to_owned()))
        .collect();
    let marks = vec!["?"; wanted.len()].join(",");
    let cols = copied("prompt_overrides");
    let overrides = copy(
        src,
        dst,
        &Job {
            select: &format!(
                "SELECT {} FROM prompt_overrides WHERE id IN ({marks}) ORDER BY id",
                quoted(&cols)
            ),
            params: &wanted,
            verb: "INSERT",
            table: "prompt_overrides",
            cols: &cols,
            keep: &all,
        },
    )?;
    counts.push(tally(
        "prompt_overrides",
        overrides.total,
        count(dst, "SELECT count(*) FROM prompt_overrides")?,
        overrides.total - overrides.written,
    ));

    let cols = copied("secrets");
    let secrets = copy(
        src,
        dst,
        &Job {
            select: &format!(
                "SELECT {} FROM secrets
             WHERE (scope = 'perso' AND name = 'NTFY_TOKEN')
                OR (name LIKE 'SCOUT\\_%' ESCAPE '\\' AND name <> 'SCOUT_SLACK_USER_TOKEN')
             ORDER BY scope, name",
                quoted(&cols)
            ),
            params: &[],
            verb: "INSERT",
            table: "secrets",
            cols: &cols,
            keep: &all,
        },
    )?;
    counts.push(tally(
        "secrets",
        secrets.total,
        count(dst, "SELECT count(*) FROM secrets")?,
        secrets.total - secrets.written,
    ));

    counts.push(settings(src, dst, w, now)?);
    counts.push(id_seq(src, dst, w)?);
    counts.push(schedules(src, dst, w)?);
    Ok(counts)
}

/// `id_seq`: Vigie's one counter starts at W's, so new ids stay short and never repeat an imported one.
fn id_seq(src: &Connection, dst: &Connection, w: &str) -> Result<TableCount, Error> {
    let done = copy(
        src,
        dst,
        &Job {
            select: "SELECT 1, \"last\" FROM id_seq WHERE workspace = ?1",
            params: &[Value::Text(w.to_owned())],
            verb: "INSERT OR REPLACE",
            table: "id_seq",
            cols: &["one", "last"],
            keep: &|_| true,
        },
    )?;
    Ok(tally(
        "id_seq",
        done.total,
        count(dst, "SELECT count(*) FROM id_seq")?,
        done.total - done.written,
    ))
}

/// `settings`: W's `todos.triage`, `scout.*` and `vocab.*`, and `models.default` and `replies.model` from the model of
/// W's `workspaces` row. They replace the rows of the same id.
fn settings(src: &Connection, dst: &Connection, w: &str, now: f64) -> Result<TableCount, Error> {
    let picked = copy(
        src,
        dst,
        &Job {
            select: &format!(
                "SELECT id, value, updated_ts FROM settings WHERE workspace = ?1 AND ({SETTINGS_PICK}) ORDER BY id"
            ),
            params: &[Value::Text(w.to_owned())],
            verb: "INSERT OR REPLACE",
            table: "settings",
            cols: &["id", "value", "updated_ts"],
            keep: &|_| true,
        },
    )?;
    let model: Option<String> = src
        .query_row("SELECT model FROM workspaces WHERE key = ?1", [w], |r| {
            r.get::<_, Option<String>>(0)
        })
        .optional()?
        .flatten()
        .filter(|model| !model.is_empty());
    let mut keys = picked.keys;
    let mut total = picked.total;
    let mut written = picked.written;
    if let Some(model) = model {
        let mut insert = dst.prepare_cached(
            "INSERT OR REPLACE INTO settings (id, value, updated_ts) VALUES (?1, ?2, ?3)",
        )?;
        for id in ["models.default", "replies.model"] {
            insert.execute(rusqlite::params![id, model, now])?;
            keys.push(id.to_owned());
            total += 1;
            written += 1;
        }
    }
    Ok(tally(
        "settings",
        total,
        count_keys(dst, "settings", "id", &keys)?,
        total - written,
    ))
}

/// `schedules`: W's `scout-scan:*` and `notify-sync` rows of `crons`, with `next_run` from `cron_schedule`; the
/// action and its argument come from the name, the croner expression is copied as it is, and the zone is Paris.
fn schedules(src: &Connection, dst: &Connection, w: &str) -> Result<TableCount, Error> {
    let done = copy(
        src,
        dst,
        &Job {
            select: "SELECT c.name,
                CASE WHEN c.name = 'notify-sync' THEN 'notify.sync' ELSE 'scout.scan' END,
                CASE WHEN c.name LIKE 'scout-scan:%' THEN substr(c.name, 12) END,
                c.schedule, ?2, c.enabled, s.next_run, c.last_run_ts, c.last_result
         FROM crons c LEFT JOIN cron_schedule s ON s.job_id = ?1 || '#' || c.name
         WHERE c.workspace = ?1 AND (c.name LIKE 'scout-scan:%' OR c.name = 'notify-sync')
         ORDER BY c.name",
            params: &[Value::Text(w.to_owned()), Value::Text(TZ.to_owned())],
            verb: "INSERT OR REPLACE",
            table: "schedules",
            cols: &[
                "name",
                "action",
                "arg",
                "schedule",
                "tz",
                "enabled",
                "next_run",
                "last_fire_ts",
                "last_result",
            ],
            keep: &|row| !matches!(row.get(2), Some(Value::Text(arg)) if arg.is_empty()),
        },
    )?;
    Ok(tally(
        "schedules",
        done.total,
        count_keys(dst, "schedules", "name", &done.keys)?,
        done.total - done.written,
    ))
}
