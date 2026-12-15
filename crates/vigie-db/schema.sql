-- Migration 1: the whole schema of spec §1.5. The `(workspace, …)` keys lose `workspace`: there is one inbox.
-- Columns, CHECKs and meanings are as documented. Append-only: a later change is migration 2, never an edit here.

CREATE TABLE todos (
  id TEXT NOT NULL PRIMARY KEY,
  text TEXT NOT NULL,
  source TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN
    ('new','postponed','in_progress','delegating','done','stale','ask','error','cancelled','noise')),
  postponed_until REAL,
  note TEXT NOT NULL DEFAULT '',
  created_ts REAL NOT NULL,
  updated_ts REAL NOT NULL,
  recorded_by TEXT,
  title TEXT NOT NULL DEFAULT '',
  level TEXT NOT NULL DEFAULT 'NONE' CHECK (level IN ('CRITICAL','HIGH','MEDIUM','LOW','NONE')),
  old_id TEXT,                       -- not unique: never enforced
  seen_ts REAL,
  state_ts REAL,
  channel TEXT,
  cited_ts REAL,
  commitment INTEGER NOT NULL DEFAULT 0 CHECK (commitment IN (0,1,2)),
  due_ts REAL
);                                   -- rowid kept: todos_fts is keyed by it
CREATE INDEX todos_by_state ON todos(state);
CREATE INDEX todos_by_old_id ON todos(old_id);

CREATE TABLE todo_events (           -- the journal Undo reads
  id INTEGER PRIMARY KEY,
  todo_id TEXT NOT NULL REFERENCES todos(id),
  ts REAL NOT NULL,
  state TEXT NOT NULL,
  postponed_until REAL,
  note TEXT NOT NULL DEFAULT '',
  source TEXT NOT NULL DEFAULT 'main' CHECK (source IN ('main','sync')),
  level TEXT NOT NULL DEFAULT 'NONE' CHECK (level IN ('CRITICAL','HIGH','MEDIUM','LOW','NONE'))
);
CREATE INDEX todo_events_by_todo ON todo_events(todo_id, ts);

CREATE TABLE todo_proposals (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  id TEXT NOT NULL UNIQUE,           -- from id_seq, like a to-do's
  level TEXT NOT NULL, title TEXT NOT NULL, source TEXT NOT NULL, evidence TEXT NOT NULL,
  proposer TEXT, ts REAL NOT NULL, msg_ts REAL, unsure_ts REAL
);

CREATE TABLE todo_sources (
  todo_id TEXT NOT NULL REFERENCES todos(id) ON DELETE CASCADE,
  channel TEXT NOT NULL, msg_id TEXT NOT NULL,
  permalink TEXT, sender TEXT, msg_ts REAL, chat TEXT,
  PRIMARY KEY (todo_id, channel, msg_id)
);

CREATE TABLE todo_tickets (          -- replaces todo_subjects: a link names a host ticket in any workspace
  todo_id TEXT NOT NULL REFERENCES todos(id) ON DELETE CASCADE,
  workspace TEXT NOT NULL,           -- host workspace key, e.g. /work/api
  slug TEXT NOT NULL,
  created_ts REAL NOT NULL,
  closed_ts REAL,                    -- as the host last told (ticket.closed); NULL = open
  PRIMARY KEY (todo_id, workspace, slug)
);
CREATE INDEX todo_tickets_by_ticket ON todo_tickets(workspace, slug);

CREATE TABLE todo_followups (        -- no workspace column
  id INTEGER PRIMARY KEY,
  todo_id TEXT NOT NULL,
  channel TEXT NOT NULL, msg_id TEXT NOT NULL, permalink TEXT, sender TEXT, msg_ts REAL, chat TEXT,
  kind TEXT NOT NULL CHECK (kind IN ('decision','calendar','commitment','done')),
  op TEXT CHECK (op IN ('create','update','delete')),
  spec TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'open'
    CHECK (state IN ('open','looking','ready','sending','done','failed','dismissed')),
  answer TEXT CHECK (answer IN ('yes','no')),
  draft TEXT, comment TEXT, event_id TEXT, current TEXT, scout TEXT, token TEXT,
  dispatched_ts REAL, result TEXT, error TEXT,
  created_ts REAL NOT NULL, updated_ts REAL NOT NULL,
  CHECK ((kind = 'calendar') = (op IS NOT NULL))
);
CREATE INDEX todo_followups_todo ON todo_followups(todo_id);

CREATE TABLE reply_drafts (
  id INTEGER PRIMARY KEY,
  todo_id TEXT NOT NULL, channel TEXT NOT NULL, msg_id TEXT NOT NULL, recipient TEXT NOT NULL,
  version INTEGER NOT NULL, option INTEGER NOT NULL,
  parent_id INTEGER REFERENCES reply_drafts(id),
  instruction TEXT, body TEXT NOT NULL, model TEXT NOT NULL, created_ts REAL NOT NULL,
  decision TEXT CHECK (decision IN ('sending','sent','copied','declined','failed')),
  decided_ts REAL, sent_id TEXT, error TEXT
);
CREATE UNIQUE INDEX reply_drafts_by_message ON reply_drafts(todo_id, channel, msg_id, version, option);

CREATE VIRTUAL TABLE todos_fts USING fts5(title, text, ident, senders, channels,
  tokenize="unicode61 remove_diacritics 2");
-- Triggers: `todos_fts` stays true on every write of a title, a
-- text or a citation, so no writer has to remember it.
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

CREATE TABLE scout_scans (source TEXT PRIMARY KEY, created_ts REAL NOT NULL,
  scan_start_ts REAL, scan_end_ts REAL) WITHOUT ROWID;   -- a row means the source is switched on
CREATE TABLE scout_cursors (source TEXT NOT NULL, scope TEXT NOT NULL, cursor TEXT NOT NULL,
  updated_ts REAL NOT NULL, PRIMARY KEY (source, scope));
CREATE TABLE scout_seen (source TEXT NOT NULL, msg_id TEXT NOT NULL, seen_ts REAL NOT NULL,
  PRIMARY KEY (source, msg_id));
CREATE TABLE scout_pauses (reason TEXT PRIMARY KEY CHECK (reason IN ('section','stopped','backend','cutover')),
  since_ts REAL NOT NULL);           -- scans start only while this table is empty
CREATE TABLE source_icons (source TEXT PRIMARY KEY, mime TEXT NOT NULL, bytes BLOB NOT NULL,
  sha TEXT NOT NULL, set_ts REAL NOT NULL) WITHOUT ROWID;

CREATE TABLE prompt_overrides (id TEXT NOT NULL PRIMARY KEY, text TEXT NOT NULL,
  default_sha TEXT NOT NULL, set_ts REAL NOT NULL) WITHOUT ROWID;
CREATE TABLE settings (id TEXT PRIMARY KEY, value TEXT NOT NULL, updated_ts REAL NOT NULL);

CREATE TABLE id_seq (one INTEGER PRIMARY KEY CHECK (one = 1), last INTEGER NOT NULL);

CREATE TABLE schedules (             -- rows scout-scan:<source>, notify-sync, vigie-backup
  name TEXT PRIMARY KEY,             -- scout-scan:<source> | notify-sync | vigie-backup
  action TEXT NOT NULL CHECK (action IN ('scout.scan','notify.sync','vigie.backup')),
  arg TEXT,                          -- the source for scout.scan
  schedule TEXT NOT NULL,            -- a croner expression (`;`-separated alternatives allowed)
  tz TEXT NOT NULL DEFAULT 'Europe/Paris',
  enabled INTEGER NOT NULL DEFAULT 1,
  next_run REAL, last_fire_ts REAL, last_result TEXT
);

CREATE TABLE secrets (               -- sealed framing (§2.2)
  scope TEXT NOT NULL CHECK (scope IN ('perso','work')), name TEXT NOT NULL,
  sealed BLOB NOT NULL, hint TEXT, set_ts INTEGER NOT NULL, rotated_ts INTEGER NOT NULL, last_read_ts INTEGER,
  PRIMARY KEY (scope, name)
);

CREATE TABLE outbox (                -- webhooks to a receiver (§3.3)
  id TEXT PRIMARY KEY,               -- ULID, the idempotency id
  type TEXT NOT NULL, payload TEXT NOT NULL,
  coalesce_key TEXT,                 -- todos.changed: a newer row replaces an undelivered older one
  created_ts REAL NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, next_ts REAL NOT NULL,
  delivered_ts REAL, last_status INTEGER, last_error TEXT
);
CREATE INDEX outbox_due ON outbox(delivered_ts, next_ts);
CREATE TABLE inbox_events (id TEXT PRIMARY KEY, type TEXT NOT NULL, received_ts REAL NOT NULL);  -- the host's events, deduped

CREATE TABLE generation (one INTEGER PRIMARY KEY CHECK (one = 1), n INTEGER NOT NULL);  -- bumped by every to-do write
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);  -- import provenance: source path, sha256, counts

-- Step 1 only: migration 4 rebuilds `scout_pauses` without this row and its reason; a new Vigie scans from first boot.
INSERT INTO scout_pauses (reason, since_ts) VALUES ('backend', unixepoch('subsec'));
