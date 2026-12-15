-- The host's tables the import reads, at user_version 37: `PRAGMA table_info` of each is
-- what `vigie-import`'s shape check expects.
CREATE TABLE todos (
        workspace TEXT NOT NULL REFERENCES "workspaces"(key),
        id TEXT NOT NULL,
        text TEXT NOT NULL,
        source TEXT NOT NULL,
        state TEXT NOT NULL CHECK (state IN
            ('new','postponed','in_progress','delegating','done','stale','ask','error','cancelled','noise')),
        postponed_until REAL,
        note TEXT NOT NULL DEFAULT '',
        created_ts REAL NOT NULL,
        updated_ts REAL NOT NULL, recorded_by TEXT, title TEXT NOT NULL DEFAULT '', level TEXT NOT NULL DEFAULT 'NONE'
      CHECK (level IN ('CRITICAL','HIGH','MEDIUM','LOW','NONE')), old_id TEXT, seen_ts REAL, state_ts REAL, channel TEXT, cited_ts REAL, commitment INTEGER NOT NULL DEFAULT 0 CHECK (commitment IN (0,1,2)), due_ts REAL,
        PRIMARY KEY (workspace, id)
    );
CREATE TABLE "todo_events" (
        id INTEGER PRIMARY KEY,
        workspace TEXT NOT NULL,
        todo_id TEXT NOT NULL,
        ts REAL NOT NULL,
        state TEXT NOT NULL,
        postponed_until REAL,
        note TEXT NOT NULL DEFAULT '',
        source TEXT NOT NULL DEFAULT 'main' CHECK (source IN ('main','sync')),
        level TEXT NOT NULL DEFAULT 'NONE' CHECK (level IN ('CRITICAL','HIGH','MEDIUM','LOW','NONE')),
        FOREIGN KEY (workspace, todo_id) REFERENCES todos(workspace, id)
    );
CREATE TABLE todo_proposals (
        seq INTEGER PRIMARY KEY AUTOINCREMENT,
        workspace TEXT NOT NULL,
        id TEXT NOT NULL,
        level TEXT NOT NULL,
        title TEXT NOT NULL,
        source TEXT NOT NULL,
        evidence TEXT NOT NULL,
        proposer TEXT,
        ts REAL NOT NULL, msg_ts REAL, unsure_ts REAL,
        UNIQUE (workspace, id)
    );
CREATE TABLE todo_sources (
        workspace TEXT NOT NULL,
        todo_id TEXT NOT NULL,
        channel TEXT NOT NULL,
        msg_id TEXT NOT NULL,
        permalink TEXT,
        sender TEXT,
        msg_ts REAL, chat TEXT,
        PRIMARY KEY (workspace, todo_id, channel, msg_id),
        FOREIGN KEY (workspace, todo_id) REFERENCES todos(workspace, id) ON DELETE CASCADE
    );
CREATE TABLE todo_subjects (
        workspace TEXT NOT NULL,
        todo_id TEXT NOT NULL,
        subject_slug TEXT NOT NULL,
        created_ts REAL NOT NULL,
        PRIMARY KEY (workspace, todo_id, subject_slug),
        FOREIGN KEY (workspace, todo_id) REFERENCES todos(workspace, id) ON DELETE CASCADE,
        FOREIGN KEY (workspace, subject_slug) REFERENCES subjects(workspace, slug) ON DELETE CASCADE
    );
CREATE TABLE todo_followups (
        id INTEGER PRIMARY KEY,
        workspace TEXT NOT NULL REFERENCES "workspaces"(key),
        todo_id TEXT NOT NULL,
        channel TEXT NOT NULL,
        msg_id TEXT NOT NULL,
        permalink TEXT,
        sender TEXT,
        msg_ts REAL,
        chat TEXT,
        kind TEXT NOT NULL CHECK (kind IN ('decision','calendar','commitment','done')),
        op TEXT CHECK (op IN ('create','update','delete')),
        spec TEXT NOT NULL,
        state TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open','looking','ready','sending','done','failed','dismissed')),
        answer TEXT CHECK (answer IN ('yes','no')),
        draft TEXT,
        comment TEXT,
        event_id TEXT,
        current TEXT,
        scout TEXT,
        token TEXT,
        dispatched_ts REAL,
        result TEXT,
        error TEXT,
        created_ts REAL NOT NULL,
        updated_ts REAL NOT NULL,
        CHECK ((kind = 'calendar') = (op IS NOT NULL))
    );
CREATE TABLE reply_drafts (
        id INTEGER PRIMARY KEY,
        workspace TEXT NOT NULL REFERENCES "workspaces"(key),
        todo_id TEXT NOT NULL,
        channel TEXT NOT NULL,
        msg_id TEXT NOT NULL,
        recipient TEXT NOT NULL,
        version INTEGER NOT NULL,
        option INTEGER NOT NULL,
        parent_id INTEGER REFERENCES reply_drafts(id),
        instruction TEXT,
        body TEXT NOT NULL,
        model TEXT NOT NULL,
        created_ts REAL NOT NULL,
        decision TEXT CHECK (decision IN ('sending', 'sent', 'copied', 'declined', 'failed')),
        decided_ts REAL,
        sent_id TEXT,
        error TEXT
    );
CREATE TABLE scout_scans (
        workspace TEXT NOT NULL REFERENCES "workspaces"(key) ON DELETE CASCADE,
        source TEXT NOT NULL,
        created_ts REAL NOT NULL,
        scan_start_ts REAL,
        scan_end_ts REAL,
        PRIMARY KEY (workspace, source)
    ) WITHOUT ROWID;
CREATE TABLE scout_cursors (
        workspace TEXT NOT NULL REFERENCES "workspaces"(key),
        source TEXT NOT NULL,
        scope TEXT NOT NULL,
        cursor TEXT NOT NULL,
        updated_ts REAL NOT NULL,
        PRIMARY KEY (workspace, source, scope)
    );
CREATE TABLE scout_seen (
        workspace TEXT NOT NULL REFERENCES "workspaces"(key),
        source TEXT NOT NULL,
        msg_id TEXT NOT NULL,
        seen_ts REAL NOT NULL,
        PRIMARY KEY (workspace, source, msg_id)
    );
CREATE TABLE source_icons (workspace TEXT NOT NULL REFERENCES "workspaces"(key) ON DELETE CASCADE, source TEXT NOT NULL, mime TEXT NOT NULL, bytes BLOB NOT NULL, sha TEXT NOT NULL, set_ts REAL NOT NULL, PRIMARY KEY (workspace, source)) WITHOUT ROWID;
CREATE TABLE prompt_overrides (id TEXT NOT NULL PRIMARY KEY, text TEXT NOT NULL, default_sha TEXT NOT NULL, set_ts REAL NOT NULL) WITHOUT ROWID;
CREATE TABLE settings (
        workspace TEXT NOT NULL REFERENCES "workspaces"(key),
        id TEXT NOT NULL,
        value TEXT NOT NULL,
        updated_ts REAL NOT NULL,
        PRIMARY KEY (workspace, id)
    );
CREATE TABLE secrets (
        scope TEXT NOT NULL CHECK (scope IN ('perso', 'work')),
        name TEXT NOT NULL,
        sealed BLOB NOT NULL,
        hint TEXT,
        set_ts INTEGER NOT NULL,
        rotated_ts INTEGER NOT NULL,
        last_read_ts INTEGER,
        PRIMARY KEY (scope, name)
    );
CREATE TABLE id_seq (workspace TEXT PRIMARY KEY REFERENCES "workspaces"(key), last INTEGER NOT NULL);
CREATE TABLE crons (
        workspace TEXT NOT NULL REFERENCES "workspaces"(key),
        name TEXT NOT NULL,
        schedule TEXT NOT NULL,
        action TEXT NOT NULL,
        args TEXT NOT NULL DEFAULT '{}',
        enabled INTEGER NOT NULL DEFAULT 1,
        created_ts REAL NOT NULL,
        updated_ts REAL NOT NULL,
        last_run_ts REAL,
        last_status TEXT, last_result TEXT, last_result_ts REAL,
        PRIMARY KEY (workspace, name)
    );
CREATE TABLE cron_schedule (job_id TEXT PRIMARY KEY, schedule TEXT NOT NULL, next_run REAL);
CREATE TABLE "subjects" (
        workspace TEXT NOT NULL REFERENCES "workspaces"(key),
        slug TEXT NOT NULL,
        id TEXT,
        old_id TEXT,
        title TEXT NOT NULL DEFAULT '',
        body TEXT NOT NULL DEFAULT '',
        session TEXT,
        repo TEXT,
        worktree TEXT,
        branch TEXT,
        level TEXT NOT NULL DEFAULT 'NONE' CHECK (level IN ('CRITICAL','HIGH','MEDIUM','LOW','NONE')),
        opened_by TEXT,
        created_ts REAL NOT NULL,
        closed_ts REAL,
        pr_number INTEGER,
        pr_url TEXT,
        pending_brief TEXT, started_ts REAL, pr_checks TEXT,
        PRIMARY KEY (workspace, slug)
    );
CREATE TABLE "workspaces" (
        key TEXT PRIMARY KEY,
        created_ts REAL NOT NULL,
        updated_ts REAL NOT NULL,
        model TEXT,
        cwd TEXT,
        name TEXT,
        brief_version INTEGER NOT NULL DEFAULT 1,
        stopped_ts REAL
    );
CREATE UNIQUE INDEX reply_drafts_by_message
        ON reply_drafts(workspace, todo_id, channel, msg_id, version, option);
CREATE INDEX todo_sources_by_todo ON todo_sources (workspace, todo_id);
CREATE INDEX todo_subjects_by_subject ON todo_subjects (workspace, subject_slug);
CREATE INDEX todos_by_state ON todos(workspace, state);
CREATE INDEX todo_followups_todo ON todo_followups(workspace, todo_id);
CREATE UNIQUE INDEX workspaces_by_name ON workspaces(name) WHERE name IS NOT NULL;
CREATE UNIQUE INDEX subjects_by_id ON subjects(workspace, id);
CREATE INDEX todo_events_by_todo ON todo_events(workspace, todo_id, ts);
CREATE VIRTUAL TABLE todos_fts USING fts5(title, text, ident, senders, channels, tokenize="unicode61 remove_diacritics 2");
