//! What waited for a review before Vigie dropped the review step (migration 7) becomes a to-do: a proposal of the
//! `todo_proposals` queue ([`record_waiting_proposal`], which the host import runs too) and a message of the Inbox's To
//! check list `scout_unclear` ([`record_unclear_message`]). Each is written as the store wrote it when it landed: one
//! `todos` row, one journal line, and for a message its citation. Nothing is lost silently: one whose id or text a
//! to-do already holds is counted as held, never written twice.

use rusqlite::{Connection, OptionalExtension as _, params};
use vigie_core::citation::provenance;
use vigie_core::ids::{encode, next_seq};
use vigie_core::iso::due_ts;
use vigie_core::json::js_trim;

/// A to-do's title: one line of at most this many characters (`vigie_store::store::TITLE_MAX`).
const TITLE_MAX: usize = 60;
/// A to-do the user committed to themselves starts in progress with this note (`vigie_store::store::COMMIT_NOTE`).
const COMMIT_NOTE: &str = "committed";
/// `todos.commitment` of a commitment the user made themselves (`vigie_store::followups::Origin::Made`).
const MADE: i64 = 2;
/// How long a To check row stayed listed (`vigie_store::unclear`'s three days): an older one had expired.
pub const UNCLEAR_TTL_SECONDS: f64 = 3.0 * 86_400.0;

/// A proposal that waited in `todo_proposals`.
#[derive(Debug, Clone, PartialEq)]
pub struct WaitingProposal {
    pub id: String,
    pub level: String,
    pub title: String,
    pub source: String,
    pub evidence: String,
    pub proposer: Option<String>,
    pub ts: f64,
    pub msg_ts: Option<f64>,
}

/// A message that waited in `scout_unclear`.
#[derive(Debug, Clone, PartialEq)]
pub struct UnclearMessage {
    pub channel: String,
    pub msg_id: String,
    pub permalink: Option<String>,
    pub sender: Option<String>,
    pub msg_ts: Option<f64>,
    pub chat: Option<String>,
    pub excerpt: String,
    pub reason: String,
    pub ts: f64,
}

/// One line of at most [`TITLE_MAX`] characters, ending in `…` when it was cut; `fallback` when `text` has none.
fn title_of(text: &str, fallback: &str) -> String {
    let line = text
        .lines()
        .map(js_trim)
        .find(|l| !l.is_empty())
        .unwrap_or(fallback);
    if line.chars().count() <= TITLE_MAX {
        return line.to_owned();
    }
    let head: String = line.chars().take(TITLE_MAX - 1).collect();
    format!("{head}…")
}

fn todo_with(conn: &Connection, column: &str, value: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM todos WHERE {column} = ?1)"),
        [value],
        |r| r.get(0),
    )
}

/// The to-do as the store's INSERT writes it, then its journal line.
struct Row<'a> {
    id: &'a str,
    title: &'a str,
    text: &'a str,
    source: &'a str,
    state: &'a str,
    level: &'a str,
    note: &'a str,
    recorded_by: &'a str,
    created_ts: f64,
    channel: &'a str,
    cited_ts: Option<f64>,
    commitment: i64,
    due_ts: Option<f64>,
}

fn insert(conn: &Connection, row: &Row<'_>, now: f64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO todos (id, title, text, source, state, level, note, recorded_by, created_ts, updated_ts, state_ts,
                            channel, cited_ts, commitment, due_ts)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11, ?12, ?13, ?14)",
        params![
            row.id,
            row.title,
            row.text,
            row.source,
            row.state,
            row.level,
            row.note,
            row.recorded_by,
            row.created_ts,
            now,
            row.channel,
            row.cited_ts,
            row.commitment,
            row.due_ts
        ],
    )?;
    conn.execute(
        "INSERT INTO todo_events (todo_id, ts, state, postponed_until, note, source, level)
         VALUES (?1, ?2, ?3, NULL, ?4, 'main', ?5)",
        params![row.id, now, row.state, row.note, row.level],
    )?;
    Ok(())
}

/// A commitment the user made themselves, with its deadline when its follow-up states one.
struct MadeCommitment {
    due_ts: Option<f64>,
}

/// The commitment the user made themselves that the proposal's first commitment follow-up holds: the to-do starts in
/// progress, as the store's accept did. `None` when its follow-up is no such commitment.
fn made_commitment(conn: &Connection, id: &str) -> rusqlite::Result<Option<MadeCommitment>> {
    let first: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT json_extract(spec, '$.origin'), json_extract(spec, '$.due') FROM todo_followups
             WHERE todo_id = ?1 AND kind = 'commitment' ORDER BY id LIMIT 1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match first {
        Some((Some(origin), due)) if origin == "made" => Some(MadeCommitment {
            due_ts: due.as_deref().and_then(|d| due_ts(d).ok()),
        }),
        _ => None,
    })
}

/// The proposal as a to-do under its own id, recorded by its proposer (else `scout`), created when it was proposed.
/// Answers whether it was written: `false` when a to-do already holds its id, or its evidence (then the follow-ups
/// written under its id go, as they would have with a rejected proposal).
pub fn record_waiting_proposal(
    conn: &Connection,
    p: &WaitingProposal,
    now: f64,
) -> rusqlite::Result<bool> {
    if todo_with(conn, "id", &p.id)? {
        return Ok(false);
    }
    if todo_with(conn, "text", &p.evidence)? {
        conn.execute("DELETE FROM todo_followups WHERE todo_id = ?1", [&p.id])?;
        return Ok(false);
    }
    let (channel, cited) = provenance(&p.source, std::iter::empty::<(&str, &str, Option<f64>)>());
    let (state, note, commitment, due) = match made_commitment(conn, &p.id)? {
        Some(made) => ("in_progress", COMMIT_NOTE, MADE, made.due_ts),
        None => ("new", "", 0, None),
    };
    insert(
        conn,
        &Row {
            id: &p.id,
            title: &title_of(&p.title, &p.id),
            text: &p.evidence,
            source: &p.source,
            state,
            level: &p.level,
            note,
            recorded_by: p.proposer.as_deref().unwrap_or("scout"),
            created_ts: p.ts,
            channel: &channel,
            cited_ts: cited.or(p.msg_ts),
            commitment,
            due_ts: due,
        },
        now,
    )?;
    Ok(true)
}

/// The next id of `id_seq`, on the step's own connection (`crate::ids::next_id` needs a `Db`).
fn next_id(conn: &Connection) -> rusqlite::Result<String> {
    let conversion = |e: vigie_core::Error| {
        rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(e.message())))
    };
    conn.execute("INSERT OR IGNORE INTO id_seq (one, last) VALUES (1, 0)", [])?;
    let last: i64 = conn.query_row("SELECT last FROM id_seq WHERE one = 1", [], |r| r.get(0))?;
    let n = next_seq(u64::try_from(last).unwrap_or(0));
    let id = encode(n).map_err(conversion)?;
    conn.execute(
        "UPDATE id_seq SET last = ?1 WHERE one = 1",
        [i64::try_from(n).unwrap_or(i64::MAX)],
    )?;
    Ok(id)
}

/// The message as a to-do under the next id, citing it, as the panel's "Make it a todo" wrote it: titled by its first
/// line, its text the excerpt and the judge's reason. Answers whether it was written: `false` when a to-do already
/// holds that text.
pub fn record_unclear_message(
    conn: &Connection,
    m: &UnclearMessage,
    now: f64,
) -> rusqlite::Result<bool> {
    let text = format!("{}\n\nThe scout could not tell: {}", m.excerpt, m.reason);
    if todo_with(conn, "text", &text)? {
        return Ok(false);
    }
    let id = next_id(conn)?;
    let (channel, cited) = provenance(
        &m.channel,
        [(m.channel.as_str(), m.msg_id.as_str(), m.msg_ts)],
    );
    insert(
        conn,
        &Row {
            id: &id,
            title: &title_of(&m.excerpt, "Message to check"),
            text: &text,
            source: &m.channel,
            state: "new",
            level: "NONE",
            note: "",
            recorded_by: &format!("scout:{}", m.channel),
            created_ts: m.ts,
            channel: &channel,
            cited_ts: cited,
            commitment: 0,
            due_ts: None,
        },
        now,
    )?;
    conn.execute(
        "INSERT INTO todo_sources (todo_id, channel, msg_id, permalink, sender, msg_ts, chat)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            id,
            m.channel,
            m.msg_id,
            m.permalink,
            m.sender,
            m.msg_ts,
            m.chat
        ],
    )?;
    Ok(true)
}

/// Migration 7: every waiting proposal and every To check message not yet expired becomes a to-do; the review's
/// setting (`todos.triage`), its prompt override (`todo-triage`), its undelivered `proposal.unsure` webhooks and both
/// tables go. The counts land in `meta.migration_7_report`.
pub fn migrate_review_away(conn: &Connection) -> rusqlite::Result<()> {
    let now: f64 = conn.query_row("SELECT unixepoch('subsec')", [], |r| r.get(0))?;
    let proposals = {
        let mut stmt = conn.prepare(
            "SELECT id, level, title, source, evidence, proposer, ts, msg_ts FROM todo_proposals ORDER BY seq",
        )?;
        stmt.query_map([], |r| {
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
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let unclear = {
        let mut stmt = conn.prepare(
            "SELECT channel, msg_id, permalink, sender, msg_ts, chat, excerpt, reason, ts FROM scout_unclear
             ORDER BY id",
        )?;
        stmt.query_map([], |r| {
            Ok(UnclearMessage {
                channel: r.get(0)?,
                msg_id: r.get(1)?,
                permalink: r.get(2)?,
                sender: r.get(3)?,
                msg_ts: r.get(4)?,
                chat: r.get(5)?,
                excerpt: r.get(6)?,
                reason: r.get(7)?,
                ts: r.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let (mut proposals_recorded, mut proposals_held) = (0_i64, 0_i64);
    for p in &proposals {
        if record_waiting_proposal(conn, p, now)? {
            proposals_recorded += 1;
        } else {
            proposals_held += 1;
        }
    }
    let (mut unclear_recorded, mut unclear_held, mut unclear_expired) = (0_i64, 0_i64, 0_i64);
    for m in &unclear {
        if m.ts < now - UNCLEAR_TTL_SECONDS {
            unclear_expired += 1;
        } else if record_unclear_message(conn, m, now)? {
            unclear_recorded += 1;
        } else {
            unclear_held += 1;
        }
    }
    if proposals_recorded + unclear_recorded > 0 {
        conn.execute(
            "INSERT INTO generation (one, n) VALUES (1, 1) ON CONFLICT(one) DO UPDATE SET n = n + 1",
            [],
        )?;
    }
    let unsure_dropped = conn.execute("DELETE FROM outbox WHERE type = 'proposal.unsure'", [])?;
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('migration_7_report', json_object(
            'proposals_recorded', ?1, 'proposals_held', ?2,
            'unclear_recorded', ?3, 'unclear_held', ?4, 'unclear_expired', ?5,
            'proposal_unsure_webhooks_dropped', ?6))",
        params![
            proposals_recorded,
            proposals_held,
            unclear_recorded,
            unclear_held,
            unclear_expired,
            i64::try_from(unsure_dropped).unwrap_or(i64::MAX)
        ],
    )?;
    conn.execute_batch(
        "DELETE FROM settings WHERE id = 'todos.triage';
         DELETE FROM prompt_overrides WHERE id = 'todo-triage';
         DROP TABLE todo_proposals;
         DELETE FROM sqlite_sequence WHERE name IN ('todo_proposals', 'scout_unclear');
         DROP TABLE scout_unclear;",
    )
}
