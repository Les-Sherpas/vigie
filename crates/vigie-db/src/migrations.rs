//! The forward migrations: `MIGRATIONS[n]` takes a db from `user_version` n to n + 1 (`crate::migrate`).
//!
//! - Append only. A shipped step never changes: a db that ran it never runs it again, so an edit reaches fresh dbs
//!   and no live one. `schema.sql` is step 1.
//! - One entry per step, opened by its number comment (`// 2: what it does`): the number is the step's position, and
//!   the `user_version` a db reaches by running it.
//! - Each step runs in its own `BEGIN IMMEDIATE` with foreign keys off, so a step may rebuild a table others
//!   reference; on a connection that enforces foreign keys the runner then refuses a step that leaves a dangling
//!   reference (`PRAGMA foreign_key_check`). So foreign-key actions (`ON DELETE CASCADE`, `SET NULL`) do not fire
//!   inside a step: delete or update child rows explicitly. Rebuild a table as SQLite's 12-step `ALTER TABLE`
//!   procedure does: create `new_x`, copy the rows, `DROP TABLE x`, `ALTER TABLE new_x RENAME TO x`. Never rename `x`
//!   away first: since SQLite 3.26 a rename rewrites other tables' `REFERENCES` even with foreign keys off.

use rusqlite::Connection;

use crate::{SCHEMA, Step};

/// Every step, in order. `SCHEMA_VERSION` is their count.
pub const MIGRATIONS: &[Step<'static>] = &[
    // 1: the whole schema of spec §1.5, and the `scout_pauses` row `backend`.
    &|c: &Connection| c.execute_batch(SCHEMA),
    // 2: what a scan's judge could not tie to the user waits in the Inbox's To check list (`SCOUT_UNCLEAR_TABLE`),
    // one row per message, instead of a notice to the main session.
    &|c: &Connection| c.execute_batch(SCOUT_UNCLEAR_TABLE),
    // 3: the `delegating` state is gone: `todos` is rebuilt without it in its CHECK, the todos and journal lines in it
    // become `in_progress`, and the counts are recorded in `meta.migration_3_report`.
    &|c: &Connection| c.execute_batch(TODOS_WITHOUT_DELEGATING),
    // 4: the scouts run from first boot: `scout_pauses` is rebuilt without the reasons `backend` and `cutover`, the
    // `meta` keys `cutover_ts` and `rollback_ts` go, and what was dropped is recorded in `meta.migration_4_report`.
    &|c: &Connection| c.execute_batch(SCOUT_PAUSES_WITHOUT_BACKEND),
    // 5: an outbox event the webhook channel gave up on carries `failed_ts` (out of retries, or rejected for good);
    // an event a receiver had rejected for good before this step is marked failed at its creation time.
    &|c: &Connection| c.execute_batch(OUTBOX_FAILED_TS),
    // 6: an outbox event carries `published_ts` once the queue channels (AMQP, SQS, Redis) were given it, so a webhook
    // retry never publishes it twice.
    &|c: &Connection| c.execute_batch(OUTBOX_PUBLISHED_TS),
    // 7: nothing waits for a review: every proposal of `todo_proposals` and every message of the Inbox's To check list
    // (`scout_unclear`) not yet expired becomes a to-do, and the review's setting, prompt, webhooks and tables go
    // (`crate::waiting`).
    &crate::waiting::migrate_review_away,
    // 8: the user's caller is named `user`, no longer `loup`: the to-dos the user recorded say so
    // (`RECORDED_BY_USER`).
    &|c: &Connection| c.execute_batch(RECORDED_BY_USER),
];

/// The `scout_unclear` table (step 2): a message a scan's judge found unclear, cited as a todo cites one, with an
/// excerpt of its text and the judge's reason; the user makes it a todo or dismisses it, else it expires.
pub const SCOUT_UNCLEAR_TABLE: &str = "CREATE TABLE scout_unclear (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        channel TEXT NOT NULL,
        msg_id TEXT NOT NULL,
        permalink TEXT,
        sender TEXT,
        msg_ts REAL,
        chat TEXT,
        excerpt TEXT NOT NULL,
        reason TEXT NOT NULL,
        ts REAL NOT NULL,
        UNIQUE (channel, msg_id)
    )";

/// Step 3: the `delegating` state is removed. `todos` is rebuilt (SQLite cannot alter a CHECK) with every column, its
/// rowid (`todos_fts` is keyed by it), its indexes and the `todos_fts` triggers; todos and `todo_events` lines in
/// `delegating` become `in_progress`. The two triggers on `todo_sources` that read `todos` are dropped while it is
/// missing, and recreated as `schema.sql` has them. What was done is recorded as JSON in `meta.migration_3_report`;
/// a todo whose note starts with the old hand-off note (`sent to the lead`) keeps its note and is only counted.
pub const TODOS_WITHOUT_DELEGATING: &str = "
    INSERT OR REPLACE INTO meta (key, value) SELECT 'migration_3_report', json_object(
        'delegating_todos_to_in_progress', (SELECT count(*) FROM todos WHERE state = 'delegating'),
        'delegating_events_to_in_progress', (SELECT count(*) FROM todo_events WHERE state = 'delegating'),
        'handoff_todos_kept', (SELECT count(*) FROM todos WHERE substr(note, 1, 16) = 'sent to the lead'));
    UPDATE todo_events SET state = 'in_progress' WHERE state = 'delegating';
    DROP TRIGGER todo_sources_fts_ai;
    DROP TRIGGER todo_sources_fts_ad;
    CREATE TABLE new_todos (
      id TEXT NOT NULL PRIMARY KEY,
      text TEXT NOT NULL,
      source TEXT NOT NULL,
      state TEXT NOT NULL CHECK (state IN
        ('new','postponed','in_progress','done','stale','ask','error','cancelled','noise')),
      postponed_until REAL,
      note TEXT NOT NULL DEFAULT '',
      created_ts REAL NOT NULL,
      updated_ts REAL NOT NULL,
      recorded_by TEXT,
      title TEXT NOT NULL DEFAULT '',
      level TEXT NOT NULL DEFAULT 'NONE' CHECK (level IN ('CRITICAL','HIGH','MEDIUM','LOW','NONE')),
      old_id TEXT,
      seen_ts REAL,
      state_ts REAL,
      channel TEXT,
      cited_ts REAL,
      commitment INTEGER NOT NULL DEFAULT 0 CHECK (commitment IN (0,1,2)),
      due_ts REAL
    );
    INSERT INTO new_todos (rowid, id, text, source, state, postponed_until, note, created_ts, updated_ts, recorded_by,
        title, level, old_id, seen_ts, state_ts, channel, cited_ts, commitment, due_ts)
      SELECT rowid, id, text, source, CASE state WHEN 'delegating' THEN 'in_progress' ELSE state END,
        postponed_until, note, created_ts, updated_ts, recorded_by, title, level, old_id, seen_ts, state_ts, channel,
        cited_ts, commitment, due_ts
      FROM todos;
    DROP TABLE todos;
    ALTER TABLE new_todos RENAME TO todos;
    CREATE INDEX todos_by_state ON todos(state);
    CREATE INDEX todos_by_old_id ON todos(old_id);
    CREATE TRIGGER todos_fts_ai AFTER INSERT ON todos BEGIN
    INSERT INTO todos_fts(rowid,title,text,ident,senders,channels) VALUES (new.rowid,new.title,new.text,new.id,'',COALESCE((SELECT group_concat(DISTINCT s.channel) FROM todo_sources s WHERE s.todo_id=new.id),new.source));
    END;
    CREATE TRIGGER todos_fts_au AFTER UPDATE OF title,text,id ON todos BEGIN
    UPDATE todos_fts SET title=new.title,text=new.text,ident=new.id WHERE rowid=new.rowid;
    END;
    CREATE TRIGGER todos_fts_ad AFTER DELETE ON todos BEGIN
    DELETE FROM todos_fts WHERE rowid=old.rowid;
    END;
    CREATE TRIGGER todo_sources_fts_ai AFTER INSERT ON todo_sources BEGIN
    UPDATE todos_fts SET senders=(SELECT COALESCE(group_concat(s.sender,' '),'') FROM todo_sources s WHERE s.todo_id=new.todo_id),channels=(SELECT COALESCE(group_concat(DISTINCT s.channel),'') FROM todo_sources s WHERE s.todo_id=new.todo_id) WHERE rowid=(SELECT rowid FROM todos WHERE id=new.todo_id);
    END;
    CREATE TRIGGER todo_sources_fts_ad AFTER DELETE ON todo_sources BEGIN
    UPDATE todos_fts SET senders=(SELECT COALESCE(group_concat(s.sender,' '),'') FROM todo_sources s WHERE s.todo_id=old.todo_id),channels=COALESCE((SELECT group_concat(DISTINCT s.channel) FROM todo_sources s WHERE s.todo_id=old.todo_id),(SELECT COALESCE(source,'') FROM todos WHERE id=old.todo_id)) WHERE rowid=(SELECT rowid FROM todos WHERE id=old.todo_id);
    END;
";

/// Step 4: the scouts run from first boot. `scout_pauses` is rebuilt without the reasons `backend` and `cutover`
/// (rows of both dropped), the `meta` keys `cutover_ts` and `rollback_ts` are deleted, and what was dropped is
/// recorded as JSON in `meta.migration_4_report`.
pub const SCOUT_PAUSES_WITHOUT_BACKEND: &str = "
    INSERT OR REPLACE INTO meta (key, value) SELECT 'migration_4_report', json_object(
        'backend_pause_removed', json(CASE WHEN EXISTS (SELECT 1 FROM scout_pauses WHERE reason = 'backend')
            THEN 'true' ELSE 'false' END),
        'cutover_pause_removed', json(CASE WHEN EXISTS (SELECT 1 FROM scout_pauses WHERE reason = 'cutover')
            THEN 'true' ELSE 'false' END),
        'cutover_ts_dropped', json(CASE WHEN EXISTS (SELECT 1 FROM meta WHERE key = 'cutover_ts')
            THEN 'true' ELSE 'false' END),
        'rollback_ts_dropped', json(CASE WHEN EXISTS (SELECT 1 FROM meta WHERE key = 'rollback_ts')
            THEN 'true' ELSE 'false' END));
    CREATE TABLE new_scout_pauses (reason TEXT PRIMARY KEY CHECK (reason IN ('section','stopped')),
        since_ts REAL NOT NULL);
    INSERT INTO new_scout_pauses (reason, since_ts)
        SELECT reason, since_ts FROM scout_pauses WHERE reason IN ('section','stopped');
    DROP TABLE scout_pauses;
    ALTER TABLE new_scout_pauses RENAME TO scout_pauses;
    DELETE FROM meta WHERE key IN ('cutover_ts', 'rollback_ts');
";

/// Step 5: `outbox.failed_ts`, set when delivery gives up on an event. Before it, "rejected for good" was read from
/// `last_status` (a 4xx other than 401, 408, 429): those undelivered rows are marked failed so none is retried silently.
pub const OUTBOX_FAILED_TS: &str = "ALTER TABLE outbox ADD COLUMN failed_ts REAL;
    UPDATE outbox SET failed_ts = created_ts
     WHERE delivered_ts IS NULL AND last_status BETWEEN 400 AND 499 AND last_status NOT IN (401, 408, 429);";

/// Step 6: `outbox.published_ts`, set when an event was handed to the queue channels (fire and forget, once). Rows
/// already delivered or failed before it are marked published, so turning a queue channel on never replays history.
pub const OUTBOX_PUBLISHED_TS: &str = "ALTER TABLE outbox ADD COLUMN published_ts REAL;
    UPDATE outbox SET published_ts = COALESCE(delivered_ts, failed_ts)
     WHERE delivered_ts IS NOT NULL OR failed_ts IS NOT NULL;";

/// Step 8: `todos.recorded_by` written by the user's caller under its former name `loup` becomes `user`, the name the
/// caller writes now (`vigie_api::Caller::label`).
pub const RECORDED_BY_USER: &str =
    "UPDATE todos SET recorded_by = 'user' WHERE recorded_by = 'loup';";
